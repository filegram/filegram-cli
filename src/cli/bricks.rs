//! Terminal brick (treemap) rendering with colors and layout matching filegram-desktop.

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect as CellRect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};

use crate::fs_tree::{FsTree, NodeId};
use crate::treemap::{layout_with_min_height, normalize_weight};

// Dark palette colors from filegram-desktop (`src/diskmap.rs` DARK_PALETTE).
const MAP_BG: Color = Color::Rgb(0x1C, 0x1C, 0x1C);
const FOLDER_FILL: Color = Color::Rgb(0xF9, 0xA8, 0x25);
const FOLDER_STROKE: Color = Color::Rgb(0x58, 0x2B, 0x04);
const FILE_FILL: Color = Color::Rgb(0x4D, 0xB6, 0xAC);
const FILE_STROKE: Color = Color::Rgb(0x00, 0x4D, 0x40);

/// Minimum row height in terminal rows before thin rows are merged.
/// Desktop uses 20 pixels; in terminal cells that would collapse all rows into one or two.
pub const MIN_BRICK_ROW_HEIGHT_CELLS: f32 = 2.0;

/// A character cell is roughly twice as tall as it is wide; scale Y so aspect targets
/// correspond to visual proportions on screen rather than raw cell counts.
pub const CELL_ASPECT: f32 = 2.0;

pub fn brick_rects(tree: &FsTree, children: &[NodeId], area: CellRect) -> Vec<CellRect> {
    if area.width == 0 || area.height == 0 || children.is_empty() {
        return vec![CellRect::new(area.x, area.y, 0, 0); children.len()];
    }
    let weights: Vec<f32> = children
        .iter()
        .map(|&id| normalize_weight(tree.node(id).size))
        .collect();
    let virtual_area = crate::treemap::Rect::new(
        area.x as f32,
        area.y as f32 * CELL_ASPECT,
        area.width as f32,
        area.height as f32 * CELL_ASPECT,
    );
    let floats = layout_with_min_height(
        &weights,
        virtual_area,
        MIN_BRICK_ROW_HEIGHT_CELLS * CELL_ASPECT,
    );

    floats
        .iter()
        .map(|r| {
            let x0 = (r.x.round() as i32).clamp(area.x as i32, (area.x + area.width) as i32) as u16;
            let x1 = ((r.x + r.width).round() as i32).clamp(x0 as i32, (area.x + area.width) as i32)
                as u16;
            let y0 = ((r.y / CELL_ASPECT).round() as i32)
                .clamp(area.y as i32, (area.y + area.height) as i32) as u16;
            let y1 = (((r.y + r.height) / CELL_ASPECT).round() as i32)
                .clamp(y0 as i32, (area.y + area.height) as i32) as u16;
            CellRect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct BrickCell {
    pub rect: CellRect,
    pub name: String,
    pub size_label: String,
    pub is_dir: bool,
    pub selected: bool,
}

pub struct BricksWidget {
    pub cells: Vec<BrickCell>,
}

impl Widget for BricksWidget {
    fn render(self, area: CellRect, buf: &mut Buffer) {
        buf.set_style(area, Style::default().bg(MAP_BG));
        for cell in &self.cells {
            let r = cell.rect;
            if r.width == 0 || r.height == 0 {
                continue;
            }
            let (fill, stroke) = if cell.is_dir {
                (FOLDER_FILL, FOLDER_STROKE)
            } else {
                (FILE_FILL, FILE_STROKE)
            };
            let border_color = if cell.selected { Color::White } else { stroke };
            let base_style = Style::default().bg(fill).fg(Color::White);

            if r.width < 3 || r.height < 3 {
                buf.set_style(r, base_style);
                if r.width >= 4 && r.height >= 1 {
                    let label = truncate_chars(
                        &format!("{} {}", cell.name, cell.size_label),
                        r.width as usize - 2,
                    );
                    let inner = CellRect {
                        x: r.x + 1,
                        y: r.y,
                        width: r.width - 2,
                        height: 1,
                    };
                    buf.set_stringn(inner.x, inner.y, label, inner.width as usize, base_style);
                }
                continue;
            }

            let border_type = if r.width >= 3 && r.height >= 3 {
                BorderType::Rounded
            } else {
                BorderType::Plain
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(border_type)
                .style(Style::default().bg(fill).fg(border_color));
            let inner = block.inner(r);
            block.render(r, buf);
            if inner.width < 2 || inner.height == 0 {
                continue;
            }
            let text_style = if cell.selected {
                base_style.add_modifier(Modifier::BOLD)
            } else {
                base_style
            };

            if inner.height >= 2 && inner.width >= 6 {
                let name_budget = inner.width.saturating_sub(2) as usize;
                let name = truncate_chars(&cell.name, name_budget);
                let size_str = truncate_chars(&cell.size_label, name_budget);
                let lines = vec![
                    Line::from(Span::styled(name, text_style)),
                    Line::from(Span::styled(size_str, text_style)),
                ];
                let top_pad = if inner.height >= 3 {
                    (inner.height - 2) / 2
                } else {
                    0
                };
                let p_area = CellRect {
                    x: inner.x,
                    y: inner.y + top_pad,
                    width: inner.width,
                    height: 2,
                };
                Paragraph::new(lines)
                    .alignment(Alignment::Center)
                    .style(base_style)
                    .render(p_area, buf);
            } else {
                let label = truncate_chars(&cell.name, inner.width as usize);
                let pad_y = inner.y;
                let p = Paragraph::new(label)
                    .alignment(Alignment::Center)
                    .style(base_style);
                p.render(
                    CellRect {
                        x: inner.x,
                        y: pad_y,
                        width: inner.width,
                        height: 1,
                    },
                    buf,
                );
            }
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return "…".chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::human_size;
    use crate::fs_tree::ScanNode;
    use std::path::Path;

    fn sample_tree() -> FsTree {
        FsTree::from_arena(&[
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
                size: 20000,
                is_dir: false,
                parent: 1,
            },
            ScanNode {
                name: "beta".into(),
                path: Path::new("/r/beta").into(),
                size: 2000,
                is_dir: false,
                parent: 0,
            },
        ])
    }

    #[test]
    fn brick_rects_partition_area_without_overlap() {
        let tree = sample_tree();
        let kids = vec![NodeId(1), NodeId(3)];
        let area = CellRect::new(0, 0, 80, 24);
        let rects = brick_rects(&tree, &kids, area);
        assert_eq!(rects.len(), 2);
        for r in &rects {
            assert!(r.width > 0 && r.height > 0);
            assert!(r.x >= area.x && r.y >= area.y);
            assert!(r.right() <= area.right() && r.bottom() <= area.bottom());
        }
        let overlap_x = (rects[0].right())
            .min(rects[1].right())
            .saturating_sub(rects[0].x.max(rects[1].x));
        let overlap_y = (rects[0].bottom())
            .min(rects[1].bottom())
            .saturating_sub(rects[0].y.max(rects[1].y));
        assert!(overlap_x == 0 || overlap_y == 0, "rects overlap: {rects:?}");
    }

    #[test]
    fn widget_draws_folders_files_labels_and_selection() {
        let tree = sample_tree();
        let kids = vec![NodeId(1), NodeId(3)];
        let area = CellRect::new(0, 0, 80, 24);
        let rects = brick_rects(&tree, &kids, area);
        let cells = vec![
            BrickCell {
                rect: rects[0],
                name: "alpha/".into(),
                size_label: human_size(tree.node(NodeId(1)).size),
                is_dir: true,
                selected: true,
            },
            BrickCell {
                rect: rects[1],
                name: "beta".into(),
                size_label: human_size(tree.node(NodeId(3)).size),
                is_dir: false,
                selected: false,
            },
        ];
        let mut buf = Buffer::empty(area);
        BricksWidget { cells }.render(area, &mut buf);

        let mut text = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                text.push_str(buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            text.push('\n');
        }
        assert!(text.contains("alpha/"), "folder label missing:\n{text}");
        assert!(text.contains("beta"), "file label missing:\n{text}");
        assert!(text.contains("╭"), "rounded border missing:\n{text}");
    }

    #[test]
    fn truncate_respects_char_budget() {
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
        assert_eq!(truncate_chars("abc", 10), "abc");
        assert_eq!(truncate_chars("abcdef", 1), "…");
    }

    #[test]
    fn terminal_row_threshold_creates_more_flatter_rows() {
        let weights: Vec<f32> = (0..15)
            .map(|i| normalize_weight((1_000_000u64 * (15 - i) * (15 - i)) / 4))
            .collect();
        let area = crate::treemap::Rect::new(0.0, 0.0, 100.0, 24.0 * CELL_ASPECT);
        let bands = |min_h: f32| {
            let mut ys: Vec<i32> = layout_with_min_height(&weights, area, min_h)
                .iter()
                .map(|r| (r.y / CELL_ASPECT).round() as i32)
                .collect();
            ys.sort();
            ys.dedup();
            ys.len()
        };
        let desktop_bands = bands(20.0);
        let terminal_bands = bands(MIN_BRICK_ROW_HEIGHT_CELLS * CELL_ASPECT);
        assert!(
            terminal_bands > desktop_bands,
            "terminal threshold should yield more rows: {terminal_bands} vs {desktop_bands}"
        );
        assert!(
            terminal_bands >= 3,
            "expected multiple brick rows on a 24-row map, got {terminal_bands}"
        );

        let tree = sample_tree();
        let kids = vec![NodeId(1), NodeId(3)];
        let rects = brick_rects(&tree, &kids, CellRect::new(0, 0, 100, 24));
        assert!(rects.iter().all(|r| r.width > 0 && r.height > 0));
    }
}
