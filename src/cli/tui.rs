//! Interactive ncdu-style terminal UI built on ratatui + crossterm.

use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph};

use crate::cli::bricks::{BrickCell, BricksWidget, brick_rects};
use crate::cli::report::{SortMode, bar_string, display_name, sorted_children};
use crate::disk::{DiskUsage, usage};
use crate::format::{human_size, shorten_path};
use crate::fs_tree::{FsTree, NodeId};
use crate::scanner::{ScanEvent, ScanOptions, start_scan_channel};

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

struct ActiveScan {
    rx: mpsc::Receiver<ScanEvent>,
    cancel: Arc<AtomicBool>,
}

impl Drop for ActiveScan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    List,
    Bricks,
}

struct App {
    tree: Arc<FsTree>,
    stack: Vec<(NodeId, String)>,
    selected: usize,
    view_mode: ViewMode,
    map_inner_area: Rect,
    sort: SortMode,
    show_hidden: bool,
    scanning: bool,
    files_seen: u64,
    active_dirs: u64,
    progress_path: PathBuf,
    started: Instant,
    finished_ms: Option<u128>,
    volume_usage: Option<DiskUsage>,
    volume_checked: Instant,
    list_state: ListState,
}

impl App {
    fn current_id(&self) -> NodeId {
        self.stack
            .last()
            .map(|(id, _)| *id)
            .unwrap_or(self.tree.root)
    }

    fn current_node(&self) -> &crate::fs_tree::FsNode {
        self.tree.node(self.current_id())
    }

    fn visible_children(&self) -> Vec<NodeId> {
        sorted_children(&self.tree, self.current_id(), self.sort, self.show_hidden)
    }

    fn row_count(&self) -> usize {
        let has_parent = self.view_mode == ViewMode::List && self.stack.len() > 1;
        has_parent as usize + self.visible_children().len()
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.select_index(0);
            return;
        }
        let next = (self.selected as isize + delta).clamp(0, count as isize - 1) as usize;
        self.select_index(next);
    }

    fn select_index(&mut self, index: usize) {
        self.selected = index;
        if self.view_mode == ViewMode::List && self.row_count() > 0 {
            self.list_state.select(Some(index));
        } else {
            self.list_state.select(None);
        }
    }

    /// Resolves selection to (is_parent_row, Option<child NodeId>).
    /// Bricks mode has no parent row; its `selected` is a child index.
    fn selected_target(&self) -> Option<(bool, Option<NodeId>)> {
        let kids = self.visible_children();
        if self.view_mode == ViewMode::Bricks {
            return kids.get(self.selected).map(|&id| (false, Some(id)));
        }
        if self.stack.len() > 1 {
            if self.selected == 0 {
                return Some((true, None));
            }
            kids.get(self.selected - 1).map(|&id| (false, Some(id)))
        } else {
            kids.get(self.selected).map(|&id| (false, Some(id)))
        }
    }

    fn enter_selected(&mut self) {
        match self.selected_target() {
            Some((true, None)) => self.go_up(),
            Some((false, Some(id))) if self.tree.node(id).is_dir => {
                let name = self.tree.node(id).name.to_string();
                self.stack.push((id, name));
                let next = if self.view_mode == ViewMode::List {
                    1
                } else {
                    0
                };
                self.select_index(next);
            }
            _ => {}
        }
    }

    fn go_up(&mut self) {
        if self.stack.len() > 1 {
            let (left_id, _) = self.stack.pop().unwrap();
            let kids = self.visible_children();
            if let Some(pos) = kids.iter().position(|&id| id == left_id) {
                let index = if self.view_mode == ViewMode::List && self.stack.len() > 1 {
                    pos + 1
                } else {
                    pos
                };
                self.select_index(index);
            }
        }
    }

    fn toggle_view(&mut self) {
        let selected_child = self
            .selected_target()
            .and_then(|(is_parent, id)| if is_parent { None } else { id });
        self.view_mode = match self.view_mode {
            ViewMode::List => ViewMode::Bricks,
            ViewMode::Bricks => ViewMode::List,
        };
        let kids = self.visible_children();
        match self.view_mode {
            ViewMode::Bricks => {
                let pos = selected_child
                    .and_then(|id| kids.iter().position(|&k| k == id))
                    .unwrap_or(0);
                self.select_index(pos);
            }
            ViewMode::List => {
                let offset = if self.stack.len() > 1 { 1 } else { 0 };
                let row = match selected_child {
                    Some(id) => kids
                        .iter()
                        .position(|&k| k == id)
                        .map(|p| p + offset)
                        .unwrap_or(0),
                    None => 0,
                };
                self.select_index(row);
            }
        }
    }

    fn move_spatial(&mut self, dx: i32, dy: i32) {
        let kids = self.visible_children();
        if kids.is_empty() {
            self.select_index(0);
            return;
        }
        let rects = brick_rects(&self.tree, &kids, self.map_inner_area);
        let Some(cur) = rects
            .get(self.selected)
            .copied()
            .filter(|r| r.width > 0 && r.height > 0)
            .or_else(|| rects.iter().copied().find(|r| r.width > 0 && r.height > 0))
        else {
            return;
        };
        let cx = cur.x as f32 + cur.width as f32 / 2.0;
        let cy = cur.y as f32 + cur.height as f32 / 2.0;
        let mut best: Option<(usize, f32)> = None;
        for (i, r) in rects.iter().enumerate() {
            if r.width == 0 || r.height == 0 {
                continue;
            }
            let nx = r.x as f32 + r.width as f32 / 2.0;
            let ny = r.y as f32 + r.height as f32 / 2.0;
            let vx = nx - cx;
            let vy = ny - cy;
            let score = if dx != 0 && vx * dx as f32 > 0.01 {
                Some(vx.abs() + 1.5 * vy.abs())
            } else if dy != 0 && vy * dy as f32 > 0.01 {
                Some(vy.abs() + 1.5 * vx.abs())
            } else {
                None
            };
            if let Some(score) = score
                && best.map(|(_, b)| score < b).unwrap_or(true)
            {
                best = Some((i, score));
            }
        }
        if let Some((i, _)) = best {
            self.select_index(i);
        }
    }
}

pub fn run_tui(
    root: PathBuf,
    opts: ScanOptions,
    initial_sort: SortMode,
    show_hidden: bool,
) -> io::Result<()> {
    let mut guard = TerminalGuard::enter()?;
    let cancel = Arc::new(AtomicBool::new(false));
    let rx = start_scan_channel(root.clone(), cancel.clone(), opts);

    let initial_tree = Arc::new(FsTree::from_arena(&[crate::fs_tree::ScanNode {
        name: root.display().to_string().into(),
        path: root.clone().into(),
        size: 0,
        is_dir: true,
        parent: 0,
    }]));
    let root_label = initial_tree.node(initial_tree.root).name.to_string();
    let mut app = App {
        tree: initial_tree,
        stack: vec![(NodeId(0), root_label)],
        selected: 0,
        view_mode: ViewMode::List,
        map_inner_area: Rect::new(0, 0, 100, 24),
        sort: initial_sort,
        show_hidden,
        scanning: true,
        files_seen: 0,
        active_dirs: 0,
        progress_path: root.clone(),
        started: Instant::now(),
        finished_ms: None,
        volume_usage: usage(&root),
        volume_checked: Instant::now(),
        list_state: ListState::default(),
    };
    app.select_index(0);

    let mut active = Some(ActiveScan { rx, cancel });
    let mut needs_rescan: Option<PathBuf> = None;

    loop {
        if let Some(new_root) = needs_rescan.take() {
            let cur = active.take().unwrap();
            cur.cancel.store(true, Ordering::Relaxed);
            drop(cur);
            let cancel = Arc::new(AtomicBool::new(false));
            let rx = start_scan_channel(new_root.clone(), cancel.clone(), opts);
            active = Some(ActiveScan { rx, cancel });
            app.scanning = true;
            app.started = Instant::now();
            app.finished_ms = None;
            app.files_seen = 0;
            // Keep stack ids valid for the new arena: reset to root index 0.
            let label = new_root
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| new_root.display().to_string());
            app.stack = vec![(NodeId(0), label)];
            app.select_index(0);
        }

        if let Some(scan) = &active {
            for ev in scan.rx.try_iter() {
                match ev {
                    ScanEvent::Progress {
                        current,
                        files,
                        dirs,
                    } => {
                        app.files_seen = files;
                        app.active_dirs = dirs;
                        app.progress_path = PathBuf::from(current);
                    }
                    ScanEvent::Snapshot(tree) => {
                        app.tree = tree;
                    }
                    ScanEvent::Finished(tree) => {
                        app.scanning = false;
                        app.finished_ms = Some(app.started.elapsed().as_millis());
                        app.files_seen = tree.node(tree.root).files;
                        app.tree = tree;
                    }
                }
            }
            if !app.scanning {
                active = None;
            }
        }

        if app.volume_checked.elapsed() > Duration::from_secs(2) {
            app.volume_usage = usage(&app.current_node().path);
            app.volume_checked = Instant::now();
        }

        let max_idx = app.row_count().saturating_sub(1);
        app.select_index(app.selected.min(max_idx));

        guard.terminal.draw(|f| draw(f, &mut app))?;

        if event::poll(Duration::from_millis(60))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && handle_key(&mut app, key, &mut needs_rescan)
        {
            break;
        }
    }

    if let Some(scan) = active.take() {
        scan.cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
}

fn handle_key(
    app: &mut App,
    key: crossterm::event::KeyEvent,
    needs_rescan: &mut Option<PathBuf>,
) -> bool {
    if app.view_mode == ViewMode::Bricks {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.move_spatial(0, -1);
                return false;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.move_spatial(0, 1);
                return false;
            }
            KeyCode::Left => {
                app.move_spatial(-1, 0);
                return false;
            }
            KeyCode::Right => {
                app.move_spatial(1, 0);
                return false;
            }
            KeyCode::Enter | KeyCode::Char('l') => {
                app.enter_selected();
                return false;
            }
            KeyCode::Backspace | KeyCode::Char('u') => {
                app.go_up();
                return false;
            }
            KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.go_up();
                return false;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
        KeyCode::Tab => app.toggle_view(),
        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
        KeyCode::PageUp => app.move_selection(-10),
        KeyCode::PageDown => app.move_selection(10),
        KeyCode::Home | KeyCode::Char('g') => app.select_index(0),
        KeyCode::End | KeyCode::Char('G') => app.select_index(app.row_count().saturating_sub(1)),
        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => app.enter_selected(),
        KeyCode::Left | KeyCode::Backspace | KeyCode::Char('u') => app.go_up(),
        KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => app.go_up(),
        KeyCode::Char('s') => app.sort = app.sort.next(),
        KeyCode::Char('.') => app.show_hidden = !app.show_hidden,
        KeyCode::Char('r') => *needs_rescan = Some(app.current_node().path.to_path_buf()),
        KeyCode::Char('o') => {
            let node = app.current_node();
            let target = app
                .selected_target()
                .and_then(|(_, id)| id.map(|id| app.tree.node(id)))
                .unwrap_or(node);
            let _ = reveal_in_file_manager(&target.path, target.is_dir);
        }
        _ => {}
    }
    false
}

fn draw(f: &mut ratatui::Frame, app: &mut App) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(area);

    // Header: breadcrumb + volume gauge.
    let crumb = app
        .stack
        .iter()
        .map(|(_, name)| name.as_str())
        .collect::<Vec<_>>()
        .join(" / ");
    let status = if app.scanning {
        format!(
            "SCANNING  {} files · {} active dirs…",
            app.files_seen, app.active_dirs
        )
    } else {
        format!(
            "{} files  ·  {:.2}s",
            app.files_seen,
            app.finished_ms.unwrap_or(0) as f64 / 1000.0
        )
    };
    let header_block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Filegram  —  {} ", crumb));
    let inner = header_block.inner(chunks[0]);
    f.render_widget(header_block, chunks[0]);

    let header_lines = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(inner);

    let crumb_line = Line::from(vec![
        Span::styled("Current: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            app.current_node().path.display().to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("   ({status})"),
            Style::default().fg(if app.scanning {
                Color::Yellow
            } else {
                Color::Green
            }),
        ),
    ]);
    f.render_widget(Paragraph::new(crumb_line), header_lines[0]);

    if let Some(u) = app.volume_usage {
        let label = format!(
            "Disk usage: {} / {} ({:.1}%)  ·  {} free",
            human_size(u.used),
            human_size(u.total),
            u.fraction() * 100.0,
            human_size(u.free())
        );
        let gauge = Gauge::default()
            .gauge_style(Style::default().fg(if u.fraction() > 0.9 {
                Color::Red
            } else {
                Color::Cyan
            }))
            .ratio(f64::from(u.fraction()))
            .label(label);
        f.render_widget(gauge, header_lines[1]);
    }

    let hidden_label = if app.show_hidden { "shown" } else { "hidden" };
    let tip = match app.view_mode {
        ViewMode::List => "Tip: directories aggregate file sizes; symlinks are skipped.".to_string(),
        ViewMode::Bricks => {
            "Amber = folders, teal = files. Brick area scales with sqrt(size) like Filegram desktop."
                .to_string()
        }
    };
    let footer_keys = match app.view_mode {
        ViewMode::List => {
            "Tab view · ↑/↓ move · Enter open · ←/⌫ up · s sort · . hidden · r rescan · q quit"
        }
        ViewMode::Bricks => {
            "Tab view · arrows move · Enter open · ⌫/u up · s sort · . hidden · r rescan · q quit"
        }
    };

    match app.view_mode {
        ViewMode::List => {
            // Directory entries list.
            let root_size = app.current_node().size.max(1);
            let width = chunks[1].width as usize;
            let bar_w = 20usize;
            let fixed_w = bar_w + 10 + 10 + 8 + 6;
            let name_budget = width.saturating_sub(fixed_w + 6).max(12);

            let mut items: Vec<ListItem> = Vec::new();
            if app.stack.len() > 1 {
                items.push(ListItem::new(Line::from(vec![
                    Span::styled(
                        "../",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("  (parent directory)", Style::default().fg(Color::DarkGray)),
                ])));
            }

            for &id in &app.visible_children() {
                let node = app.tree.node(id);
                let frac = node.size as f64 / root_size as f64;
                let name = display_name(node);
                let name = shorten_path(&name, name_budget);
                let pct = format!("{:>5.1}%", frac * 100.0);
                let size = format!("{:>10}", human_size(node.size));
                let name_style = if node.is_dir {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let row = Line::from(vec![
                    Span::styled(format!("{name:<name_budget$}"), name_style),
                    Span::raw("  "),
                    Span::styled(size, Style::default().fg(Color::White)),
                    Span::raw("  "),
                    Span::styled(pct, Style::default().fg(Color::Gray)),
                    Span::raw(" "),
                    Span::styled(bar_string(frac, bar_w), Style::default().fg(Color::Blue)),
                ]);
                items.push(ListItem::new(row));
            }

            let sort_info = format!(
                " size={} files={}  ",
                app.current_node().size,
                app.current_node().files
            );
            let list_block = Block::default().borders(Borders::ALL).title(format!(
                " Contents (list) — sort: {} · hidden: {} ",
                app.sort.label(),
                hidden_label
            ));
            let footer_of_block = Line::from(Span::styled(
                sort_info,
                Style::default().fg(Color::DarkGray),
            ));

            let list = List::new(items)
                .block(list_block.title_bottom(footer_of_block))
                .highlight_style(
                    Style::default()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▶ ");
            f.render_stateful_widget(list, chunks[1], &mut app.list_state);
        }
        ViewMode::Bricks => {
            let kids = app.visible_children();
            let sel_info = app
                .selected_target()
                .and_then(|(_, id)| id)
                .map(|id| {
                    let n = app.tree.node(id);
                    let pct = n.size as f64 * 100.0 / app.current_node().size.max(1) as f64;
                    format!(" {} — {} ({pct:.1}%) ", n.name, human_size(n.size))
                })
                .unwrap_or_else(|| " (empty) ".to_string());
            let map_block = Block::default()
                .borders(Borders::ALL)
                .title(format!(
                    " Bricks — sort: {} · hidden: {} · Tab: list ",
                    app.sort.label(),
                    hidden_label
                ))
                .title_bottom(Line::from(Span::styled(
                    sel_info,
                    Style::default().fg(Color::White),
                )));
            let inner = map_block.inner(chunks[1]);
            f.render_widget(map_block, chunks[1]);
            app.map_inner_area = inner;

            let rects = brick_rects(&app.tree, &kids, inner);
            let cells: Vec<BrickCell> = kids
                .iter()
                .zip(rects)
                .enumerate()
                .map(|(i, (&id, rect))| {
                    let node = app.tree.node(id);
                    BrickCell {
                        rect,
                        name: display_name(node),
                        size_label: human_size(node.size),
                        is_dir: node.is_dir,
                        selected: i == app.selected,
                    }
                })
                .collect();
            f.render_widget(BricksWidget { cells }, inner);
        }
    }

    let footer_text = if app.scanning {
        let short = shorten_path(
            &app.progress_path.display().to_string(),
            (area.width as usize).saturating_sub(6).max(20),
        );
        Line::from(Span::styled(
            format!("Scanning: {short}"),
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Line::from(footer_keys)
    };
    let footer = Paragraph::new(vec![
        footer_text,
        Line::from(Span::styled(tip, Style::default().fg(Color::DarkGray))),
    ])
    .block(Block::default().borders(Borders::ALL));
    f.render_widget(footer, chunks[2]);
}

fn reveal_in_file_manager(path: &Path, is_dir: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("explorer");
        if !is_dir {
            cmd.arg("/select,");
        }
        cmd.arg(path).spawn().map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if !is_dir {
            cmd.arg("-R");
        }
        cmd.arg(path).spawn().map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if is_dir {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_tree::{FsTree, ScanNode};
    use std::path::Path;

    fn make_app() -> App {
        let tree = FsTree::from_arena(&[
            ScanNode {
                name: "root".into(),
                path: Path::new("/r").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "a".into(),
                path: Path::new("/r/a").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "f1".into(),
                path: Path::new("/r/a/f1").into(),
                size: 500,
                is_dir: false,
                parent: 1,
            },
            ScanNode {
                name: "b".into(),
                path: Path::new("/r/b").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "f2".into(),
                path: Path::new("/r/b/f2").into(),
                size: 200,
                is_dir: false,
                parent: 3,
            },
            ScanNode {
                name: "top.txt".into(),
                path: Path::new("/r/top.txt").into(),
                size: 10,
                is_dir: false,
                parent: 0,
            },
        ]);
        App {
            tree: Arc::new(tree),
            stack: vec![(NodeId(0), "root".into())],
            selected: 0,
            view_mode: ViewMode::List,
            map_inner_area: Rect::new(0, 0, 100, 24),
            sort: SortMode::Size,
            show_hidden: true,
            scanning: false,
            files_seen: 0,
            active_dirs: 0,
            progress_path: PathBuf::new(),
            started: Instant::now(),
            finished_ms: Some(0),
            volume_usage: None,
            volume_checked: Instant::now(),
            list_state: ListState::default(),
        }
    }

    #[test]
    fn navigation_restores_cursor_on_parent_list() {
        let mut app = make_app();
        // Root children by size: a (4596), b (4296), top.txt (10). Cursor on index 1 = b.
        app.select_index(1);
        assert_eq!(
            app.tree
                .node(
                    app.visible_children()
                        [app.selected - (if app.stack.len() > 1 { 1 } else { 0 })]
                )
                .name
                .as_ref(),
            "b"
        );

        app.enter_selected();
        assert_eq!(app.stack.len(), 2);
        assert_eq!(app.selected, 1);

        app.go_up();
        assert_eq!(app.stack.len(), 1);
        assert_eq!(
            app.selected, 1,
            "in root (no ../ row) cursor must land on b, index 1"
        );
        assert_eq!(
            app.tree
                .node(app.visible_children()[app.selected])
                .name
                .as_ref(),
            "b"
        );

        // Enter b again and go up from a non-root parent.
        app.enter_selected();
        assert_eq!(app.current_node().name.as_ref(), "b");
        app.go_up();
        assert_eq!(app.current_id(), NodeId(0));
    }

    #[test]
    fn enter_on_parent_row_goes_up() {
        let mut app = make_app();
        app.select_index(0);
        app.enter_selected();
        assert_eq!(app.stack.len(), 2, "entered directory a");
        app.select_index(0);
        assert!(matches!(app.selected_target(), Some((true, None))));
        app.enter_selected();
        assert_eq!(app.stack.len(), 1, "enter on ../ row must go up to root");
        assert_eq!(
            app.tree
                .node(app.visible_children()[app.selected])
                .name
                .as_ref(),
            "a"
        );
    }

    #[test]
    fn go_up_in_nested_dir_accounts_for_parent_row() {
        let fs_tree = FsTree::from_arena(&[
            ScanNode {
                name: "root".into(),
                path: Path::new("/r").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "sub".into(),
                path: Path::new("/r/sub").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "inner".into(),
                path: Path::new("/r/sub/inner").into(),
                size: 0,
                is_dir: true,
                parent: 1,
            },
            ScanNode {
                name: "z.txt".into(),
                path: Path::new("/r/sub/z.txt").into(),
                size: 50,
                is_dir: false,
                parent: 1,
            },
        ]);
        let mut app = App {
            tree: Arc::new(fs_tree),
            stack: vec![(NodeId(0), "root".into()), (NodeId(1), "sub".into())],
            selected: 1,
            view_mode: ViewMode::List,
            map_inner_area: Rect::new(0, 0, 100, 24),
            sort: SortMode::Size,
            show_hidden: true,
            scanning: false,
            files_seen: 0,
            active_dirs: 0,
            progress_path: PathBuf::new(),
            started: Instant::now(),
            finished_ms: Some(0),
            volume_usage: None,
            volume_checked: Instant::now(),
            list_state: ListState::default(),
        };
        assert_eq!(
            app.tree.node(app.visible_children()[0]).name.as_ref(),
            "inner"
        );
        app.enter_selected();
        assert_eq!(app.stack.len(), 3);
        app.go_up();
        assert_eq!(
            app.selected, 1,
            "nested parent has ../ row at index 0, so inner must be selected at index 1"
        );
        assert_eq!(app.visible_children()[app.selected - 1], NodeId(2));
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use crate::fs_tree::ScanNode;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use std::path::Path;

    fn app_with_nested_and_hidden() -> App {
        let tree = FsTree::from_arena(&[
            ScanNode {
                name: "root".into(),
                path: Path::new("/r").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "alpha".into(),
                path: Path::new("/r/alpha").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "inner".into(),
                path: Path::new("/r/alpha/inner").into(),
                size: 0,
                is_dir: true,
                parent: 1,
            },
            ScanNode {
                name: "deep.txt".into(),
                path: Path::new("/r/alpha/inner/deep.txt").into(),
                size: 1000,
                is_dir: false,
                parent: 2,
            },
            ScanNode {
                name: "a.txt".into(),
                path: Path::new("/r/alpha/a.txt").into(),
                size: 10,
                is_dir: false,
                parent: 1,
            },
            ScanNode {
                name: "beta".into(),
                path: Path::new("/r/beta").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "b.txt".into(),
                path: Path::new("/r/beta/b.txt").into(),
                size: 20,
                is_dir: false,
                parent: 5,
            },
            ScanNode {
                name: ".secret".into(),
                path: Path::new("/r/.secret").into(),
                size: 50,
                is_dir: false,
                parent: 0,
            },
            ScanNode {
                name: "z.txt".into(),
                path: Path::new("/r/z.txt").into(),
                size: 5,
                is_dir: false,
                parent: 0,
            },
        ]);
        let mut app = App {
            tree: Arc::new(tree),
            stack: vec![(NodeId(0), "root".into())],
            selected: 0,
            view_mode: ViewMode::List,
            map_inner_area: Rect::new(0, 0, 100, 24),
            sort: SortMode::Size,
            show_hidden: true,
            scanning: false,
            files_seen: 0,
            active_dirs: 0,
            progress_path: PathBuf::new(),
            started: Instant::now(),
            finished_ms: Some(0),
            volume_usage: None,
            volume_checked: Instant::now(),
            list_state: ListState::default(),
        };
        app.select_index(0);
        app
    }

    fn press(app: &mut App, code: KeyCode) -> bool {
        handle_key(app, KeyEvent::new(code, KeyModifiers::empty()), &mut None)
    }

    fn selected_name(app: &App) -> String {
        match app.selected_target() {
            Some((true, None)) => "../".into(),
            Some((false, Some(id))) => app.tree.node(id).name.to_string(),
            _ => String::new(),
        }
    }

    #[test]
    fn quit_keys_return_true_and_others_do_not() {
        for code in [KeyCode::Char('q'), KeyCode::Esc] {
            assert!(press(&mut app_with_nested_and_hidden(), code));
        }
        let mut app = app_with_nested_and_hidden();
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut None
        ));
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::empty()),
            &mut None
        ));
        assert!(!press(&mut app, KeyCode::Char('j')));
    }

    #[test]
    fn enter_on_dotdot_row_goes_back_up_via_handle_key() {
        let mut app = app_with_nested_and_hidden();
        // Largest entry at root is alpha.
        assert_eq!(selected_name(&app), "alpha");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.current_node().name.as_ref(), "alpha");
        press(&mut app, KeyCode::Char('g')); // move cursor onto ../ row
        assert_eq!(selected_name(&app), "../");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.current_id(),
            NodeId(0),
            "Enter on ../ must return to root"
        );
        assert_eq!(
            selected_name(&app),
            "alpha",
            "cursor stays on exited folder"
        );
    }

    #[test]
    fn backspace_left_and_u_go_up_and_enter_on_file_is_noop() {
        for code in [KeyCode::Backspace, KeyCode::Left, KeyCode::Char('u')] {
            let mut app = app_with_nested_and_hidden();
            press(&mut app, KeyCode::Right);
            press(&mut app, KeyCode::Down); // skip first item if needed; land on inner or a.txt
            press(&mut app, code);
            assert_eq!(app.current_id(), NodeId(0), "{code:?} must go up");
        }
        // Enter on a file must not push stack.
        let mut app = app_with_nested_and_hidden();
        press(&mut app, KeyCode::End); // last item in size sort (z.txt, 5 bytes)
        let before = app.current_id();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.current_id(), before);
        assert_eq!(app.stack.len(), 1);
    }

    #[test]
    fn navigation_clamps_to_bounds_and_supports_home_end_pages() {
        let mut app = app_with_nested_and_hidden();
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.selected, 0, "Up at top stays at 0");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.selected, app.row_count() - 1);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.selected,
            app.row_count() - 1,
            "Down at bottom stays at last"
        );
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::End);
        assert_eq!(app.selected, app.row_count() - 1);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.selected, 0);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn sort_key_cycles_size_name_files_and_dot_toggles_hidden() {
        let mut app = app_with_nested_and_hidden();
        assert_eq!(app.sort, SortMode::Size);
        assert!(
            app.visible_children()
                .iter()
                .any(|&id| app.tree.node(id).name.as_ref() == ".secret")
        );

        press(&mut app, KeyCode::Char('.'));
        assert!(!app.show_hidden);
        assert!(
            app.visible_children()
                .iter()
                .all(|&id| app.tree.node(id).name.as_ref() != ".secret")
        );
        press(&mut app, KeyCode::Char('.'));
        assert!(app.show_hidden);

        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.sort, SortMode::Name);
        let names: Vec<&str> = app
            .visible_children()
            .iter()
            .map(|&id| app.tree.node(id).name.as_ref())
            .collect();
        assert_eq!(names, vec![".secret", "alpha", "beta", "z.txt"]);

        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.sort, SortMode::Files);
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.sort, SortMode::Size);
    }

    #[test]
    fn r_key_sets_rescan_to_current_directory() {
        let mut app = app_with_nested_and_hidden();
        press(&mut app, KeyCode::Char('r'));
        let mut pending = None;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()),
            &mut pending,
        );
        assert_eq!(pending, Some(PathBuf::from("/r")));

        press(&mut app, KeyCode::Enter); // enter alpha
        let mut pending_sub = None;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()),
            &mut pending_sub,
        );
        assert_eq!(pending_sub, Some(PathBuf::from("/r/alpha")));
    }
}

#[cfg(test)]
mod brick_view_tests {
    use super::*;
    use crate::fs_tree::ScanNode;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use std::path::Path;

    fn bricks_app() -> App {
        let tree = FsTree::from_arena(&[
            ScanNode {
                name: "root".into(),
                path: Path::new("/r").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "alpha".into(),
                path: Path::new("/r/alpha").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "big.bin".into(),
                path: Path::new("/r/alpha/big.bin").into(),
                size: 20_000,
                is_dir: false,
                parent: 1,
            },
            ScanNode {
                name: "beta".into(),
                path: Path::new("/r/beta").into(),
                size: 2_000,
                is_dir: false,
                parent: 0,
            },
            ScanNode {
                name: "gamma".into(),
                path: Path::new("/r/gamma").into(),
                size: 500,
                is_dir: false,
                parent: 0,
            },
        ]);
        let mut app = App {
            tree: Arc::new(tree),
            stack: vec![(NodeId(0), "root".into())],
            selected: 0,
            view_mode: ViewMode::List,
            map_inner_area: Rect::new(0, 0, 120, 30),
            sort: SortMode::Size,
            show_hidden: true,
            scanning: false,
            files_seen: 0,
            active_dirs: 0,
            progress_path: PathBuf::new(),
            started: Instant::now(),
            finished_ms: Some(0),
            volume_usage: None,
            volume_checked: Instant::now(),
            list_state: ListState::default(),
        };
        app.select_index(0);
        app
    }

    fn key(app: &mut App, code: KeyCode) -> bool {
        handle_key(app, KeyEvent::new(code, KeyModifiers::empty()), &mut None)
    }

    #[test]
    fn tab_toggles_view_and_keeps_selected_item() {
        let mut app = bricks_app();
        assert_eq!(app.view_mode, ViewMode::List);
        assert!(!key(&mut app, KeyCode::Tab), "Tab must not quit");
        assert_eq!(app.view_mode, ViewMode::Bricks);
        assert_eq!(app.selected, 0);
        assert_eq!(app.selected_target(), Some((false, Some(NodeId(1)))));

        app.select_index(1); // beta child index 1 in Bricks mode (children: alpha, beta, gamma)
        assert_eq!(app.selected_target(), Some((false, Some(NodeId(3)))));
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.view_mode, ViewMode::List);
        assert_eq!(
            app.selected_target(),
            Some((false, Some(NodeId(3)))),
            "beta must stay selected after switching back to list"
        );
        assert!(
            app.list_state.selected().is_some(),
            "list_state highlight restored in list mode"
        );
    }

    #[test]
    fn bricks_mode_has_no_parent_row_and_backspace_returns_to_root() {
        let mut app = bricks_app();
        key(&mut app, KeyCode::Tab); // -> Bricks
        assert_eq!(app.view_mode, ViewMode::Bricks);
        key(&mut app, KeyCode::Enter); // enter alpha (child 0)
        assert_eq!(app.current_node().name.as_ref(), "alpha");
        assert_eq!(app.selected, 0, "first child brick selected");
        assert_eq!(
            app.row_count(),
            app.visible_children().len(),
            "no ../ row in Bricks mode"
        );

        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.current_id(), NodeId(0));
        assert_eq!(
            app.selected, 0,
            "alpha brick selected at index 0 in Bricks mode without ../ offset"
        );
        assert_eq!(app.selected_target(), Some((false, Some(NodeId(1)))));
    }

    #[test]
    fn spatial_navigation_moves_between_bricks_in_direction() {
        let mut app = bricks_app();
        app.view_mode = ViewMode::Bricks;
        app.select_index(0);
        let kids = app.visible_children();
        let rects = brick_rects(&app.tree, &kids, app.map_inner_area);
        assert_eq!(rects.len(), 3);
        // Find a pair with distinct horizontal centers and step from left to right.
        let (left_i, right_i) = if rects[0].x < rects[1].x {
            (0usize, 1usize)
        } else {
            (1usize, 0usize)
        };
        app.select_index(left_i);
        key(&mut app, KeyCode::Right);
        assert_eq!(
            app.selected, right_i,
            "Right arrow must move to the brick on the right"
        );
        key(&mut app, KeyCode::Left);
        assert_eq!(
            app.selected, left_i,
            "Left arrow must move back to the left brick"
        );

        // Left arrow in Bricks mode must not navigate up to parent directory.
        app.stack.push((NodeId(1), "alpha".into()));
        let stack_len = app.stack.len();
        key(&mut app, KeyCode::Left);
        assert_eq!(
            app.stack.len(),
            stack_len,
            "Left arrow is spatial in Bricks mode, not go-up"
        );
    }
}
