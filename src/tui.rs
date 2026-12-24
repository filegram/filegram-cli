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
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph};

use crate::disk::{DiskUsage, usage};
use crate::format::{human_size, shorten_path};
use crate::fs_tree::{FsTree, NodeId};
use crate::report::{SortMode, bar_string, display_name, sorted_children};
use crate::scanner::{ScanEvent, ScanOptions, start_scan};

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

struct App {
    tree: Arc<FsTree>,
    stack: Vec<(NodeId, String)>,
    selected: usize,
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
        let has_parent = self.stack.len() > 1;
        has_parent as usize + self.visible_children().len()
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.selected = 0;
            self.list_state.select(None);
            return;
        }
        let next = (self.selected as isize + delta).clamp(0, count as isize - 1) as usize;
        self.selected = next;
        self.list_state.select(Some(next));
    }

    fn select_index(&mut self, index: usize) {
        self.selected = index;
        self.list_state.select(if self.row_count() == 0 {
            None
        } else {
            Some(index)
        });
    }

    /// Resolves selection to (is_parent_row, Option<child NodeId>).
    fn selected_target(&self) -> Option<(bool, Option<NodeId>)> {
        let kids = self.visible_children();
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
                self.select_index(if self.stack.len() > 1 { 1 } else { 0 });
            }
            _ => {}
        }
    }

    fn go_up(&mut self) {
        if self.stack.len() > 1 {
            let (left_id, _) = self.stack.pop().unwrap();
            let kids = self.visible_children();
            if let Some(pos) = kids.iter().position(|&id| id == left_id) {
                let index = if self.stack.len() > 1 { pos + 1 } else { pos };
                self.select_index(index);
            }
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
    let rx = start_scan(root.clone(), cancel.clone(), opts);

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
            let rx = start_scan(new_root.clone(), cancel.clone(), opts);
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
                        app.progress_path = current;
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
        if app.selected > max_idx {
            app.select_index(max_idx);
        } else {
            app.list_state.select(if app.row_count() == 0 {
                None
            } else {
                Some(app.selected)
            });
        }

        guard.terminal.draw(|f| draw(f, &mut app))?;

        if event::poll(Duration::from_millis(60))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                KeyCode::PageUp => app.move_selection(-10),
                KeyCode::PageDown => app.move_selection(10),
                KeyCode::Home | KeyCode::Char('g') => app.select_index(0),
                KeyCode::End | KeyCode::Char('G') => {
                    app.select_index(app.row_count().saturating_sub(1))
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => app.enter_selected(),
                KeyCode::Left | KeyCode::Backspace | KeyCode::Char('u') => app.go_up(),
                KeyCode::Char('s') => app.sort = app.sort.next(),
                KeyCode::Char('.') => app.show_hidden = !app.show_hidden,
                KeyCode::Char('r') => needs_rescan = Some(app.current_node().path.to_path_buf()),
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
        }
    }

    if let Some(scan) = active.take() {
        scan.cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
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
            .ratio(u.fraction())
            .label(label);
        f.render_widget(gauge, header_lines[1]);
    }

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
        " Contents — sort: {} · hidden: {} ",
        app.sort.label(),
        if app.show_hidden { "shown" } else { "hidden" }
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

    // Footer key hints + progress path while scanning.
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
        Line::from(
            "↑/↓ j/k move · Enter/→ open · ←/⌫ up · s sort · . hidden · r rescan · o reveal · q quit",
        )
    };
    let footer = Paragraph::new(vec![
        footer_text,
        Line::from(Span::styled(
            "Tip: directories aggregate file sizes; symlinks are skipped.",
            Style::default().fg(Color::DarkGray),
        )),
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
