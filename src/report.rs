//! Non-interactive reports: flat table, recursive tree and JSON.

use std::path::PathBuf;

use serde::Serialize;

use crate::format::{human_size, shorten_path};
use crate::fs_tree::{FsNode, FsTree, NodeId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Size,
    Name,
    Files,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            SortMode::Size => SortMode::Name,
            SortMode::Name => SortMode::Files,
            SortMode::Files => SortMode::Size,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Size => "size",
            SortMode::Name => "name",
            SortMode::Files => "files",
        }
    }
}

pub fn display_name(node: &FsNode) -> String {
    if node.is_dir {
        format!("{}/", node.name)
    } else {
        node.name.to_string()
    }
}

pub fn sorted_children(
    tree: &FsTree,
    id: NodeId,
    sort: SortMode,
    show_hidden: bool,
) -> Vec<NodeId> {
    let mut kids: Vec<NodeId> = tree
        .node(id)
        .children
        .iter()
        .copied()
        .filter(|&c| show_hidden || !tree.node(c).name.starts_with('.'))
        .collect();
    match sort {
        SortMode::Size => kids.sort_by(|&a, &b| {
            tree.node(b)
                .size
                .cmp(&tree.node(a).size)
                .then_with(|| tree.node(a).name.cmp(&tree.node(b).name))
        }),
        SortMode::Name => kids.sort_by(|&a, &b| {
            let na = &tree.node(a).name;
            let nb = &tree.node(b).name;
            na.to_lowercase()
                .cmp(&nb.to_lowercase())
                .then_with(|| na.cmp(nb))
        }),
        SortMode::Files => kids.sort_by(|&a, &b| {
            tree.node(b)
                .files
                .cmp(&tree.node(a).files)
                .then_with(|| tree.node(b).size.cmp(&tree.node(a).size))
        }),
    }
    kids
}

pub fn bar_string(fraction: f64, width: usize) -> String {
    let filled = (fraction.clamp(0.0, 1.0) * width as f64).round() as usize;
    format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(width.saturating_sub(filled))
    )
}

#[derive(Debug, Clone)]
pub struct ReportOptions {
    pub top: usize,
    pub depth: Option<usize>,
    pub tree: bool,
    pub sort: SortMode,
    pub show_hidden: bool,
    pub color: bool,
}

#[derive(Debug, Serialize)]
pub struct JsonSummary {
    pub path: String,
    pub size_bytes: u64,
    pub size_human: String,
    pub files: u64,
    pub directories: usize,
    pub elapsed_ms: u128,
    pub partial: bool,
}

#[derive(Debug, Serialize)]
pub struct JsonNode {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub size_human: String,
    pub percent_of_parent: f64,
    pub is_dir: bool,
    pub files: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<JsonNode>,
}

fn to_json_node(
    tree: &FsTree,
    id: NodeId,
    parent_size: u64,
    sort: SortMode,
    show_hidden: bool,
    depth_left: Option<usize>,
    top: usize,
) -> JsonNode {
    let node = tree.node(id);
    let children = if node.is_dir && depth_left != Some(0) {
        let kids = sorted_children(tree, id, sort, show_hidden);
        let next_depth = depth_left.map(|d| d - 1);
        kids.into_iter()
            .take(top)
            .map(|kid| to_json_node(tree, kid, node.size, sort, show_hidden, next_depth, top))
            .collect()
    } else {
        Vec::new()
    };
    let percent = if parent_size == 0 {
        0.0
    } else {
        node.size as f64 * 100.0 / parent_size as f64
    };
    JsonNode {
        name: node.name.to_string(),
        path: node.path.to_path_buf(),
        size_bytes: node.size,
        size_human: human_size(node.size),
        percent_of_parent: (percent * 10.0).round() / 10.0,
        is_dir: node.is_dir,
        files: node.files,
        children,
    }
}

pub fn render_json(tree: &FsTree, opts: &ReportOptions, elapsed_ms: u128, partial: bool) -> String {
    let root = tree.node(tree.root);
    let dirs = tree.nodes.iter().filter(|n| n.is_dir).count();
    let doc = serde_json::json!({
        "summary": JsonSummary {
            path: root.path.display().to_string(),
            size_bytes: root.size,
            size_human: human_size(root.size),
            files: root.files,
            directories: dirs,
            elapsed_ms,
            partial,
        },
        "entries": sorted_children(tree, tree.root, opts.sort, opts.show_hidden)
            .into_iter()
            .take(opts.top)
            .map(|id| to_json_node(tree, id, root.size, opts.sort, opts.show_hidden, opts.depth.map(|d| d.saturating_sub(1)), opts.top))
            .collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string())
}

pub fn render_report(
    tree: &FsTree,
    opts: &ReportOptions,
    elapsed_ms: u128,
    partial: bool,
    width: usize,
) -> String {
    let root = tree.node(tree.root);
    let dirs = tree.nodes.iter().filter(|n| n.is_dir).count();
    let bar_len = 24usize.min(width.saturating_sub(40).max(10));
    let mut out = String::new();

    let (b, dim, reset) = if opts.color {
        ("\x1b[1m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "")
    };

    out.push_str(&format!(
        "{}Filegram{}{}\n",
        b,
        reset,
        if partial {
            " (partial scan — cancelled)"
        } else {
            ""
        }
    ));
    out.push_str(&format!("Path:   {}\n", root.path.display()));
    out.push_str(&format!(
        "Size:   {} in {} files, {} folders  (scanned in {:.2} s)\n\n",
        human_size(root.size),
        root.files,
        dirs,
        elapsed_ms as f64 / 1000.0
    ));
    out.push_str(&format!("{dim}Sort: {}{reset}\n\n", opts.sort.label()));

    if opts.tree {
        let max_depth = opts.depth.unwrap_or(3);
        render_tree_children(
            &mut out, tree, tree.root, root.size, opts, bar_len, "", 1, max_depth,
        );
    } else {
        out.push_str(&format!(
            "{:>10}  {:>6}  {:<width$}  {:>7}  {}\n",
            "SIZE",
            "%",
            "BAR",
            "FILES",
            "NAME",
            width = bar_len
        ));
        let kids = sorted_children(tree, tree.root, opts.sort, opts.show_hidden);
        for &id in kids.iter().take(opts.top) {
            let node = tree.node(id);
            let pct = if root.size == 0 {
                0.0
            } else {
                node.size as f64 / root.size as f64
            };
            let name = shorten_path(&display_name(node), width.saturating_sub(50).max(20));
            let files = if node.is_dir {
                node.files.to_string()
            } else {
                "-".to_string()
            };
            out.push_str(&format!(
                "{:>10}  {:>5.1}%  {:<width$}  {:>7}  {}\n",
                human_size(node.size),
                pct * 100.0,
                bar_string(pct, bar_len),
                files,
                name,
                width = bar_len
            ));
        }
        if kids.len() > opts.top {
            out.push_str(&format!(
                "\n… and {} more entries (increase with --top)\n",
                kids.len() - opts.top
            ));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_tree_children(
    out: &mut String,
    tree: &FsTree,
    id: NodeId,
    parent_size: u64,
    opts: &ReportOptions,
    _bar_len: usize,
    prefix: &str,
    depth: usize,
    max_depth: usize,
) {
    if depth > max_depth {
        return;
    }
    let kids = sorted_children(tree, id, opts.sort, opts.show_hidden);
    let total = kids.len();
    for (i, &kid) in kids.iter().take(opts.top).enumerate() {
        let node = tree.node(kid);
        let last = i + 1 == total.min(opts.top);
        let branch = if last { "└── " } else { "├── " };
        let pct = if parent_size == 0 {
            0.0
        } else {
            node.size as f64 * 100.0 / parent_size as f64
        };
        let count = if node.is_dir {
            format!("  {} files", node.files)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{prefix}{branch}{}  —  {} ({pct:.1}%{count})\n",
            display_name(node),
            human_size(node.size),
        ));
        if node.is_dir && depth < max_depth {
            let next_prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
            render_tree_children(
                out,
                tree,
                kid,
                node.size,
                opts,
                _bar_len,
                &next_prefix,
                depth + 1,
                max_depth,
            );
        }
    }
    if total > opts.top {
        out.push_str(&format!(
            "{prefix}    … {} more entries\n",
            total - opts.top
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                name: ".git".into(),
                path: Path::new("/r/.git").into(),
                size: 5000,
                is_dir: false,
                parent: 0,
            },
            ScanNode {
                name: "src".into(),
                path: Path::new("/r/src").into(),
                size: 0,
                is_dir: true,
                parent: 0,
            },
            ScanNode {
                name: "main.rs".into(),
                path: Path::new("/r/src/main.rs").into(),
                size: 200,
                is_dir: false,
                parent: 2,
            },
            ScanNode {
                name: "README.md".into(),
                path: Path::new("/r/README.md").into(),
                size: 100,
                is_dir: false,
                parent: 0,
            },
        ])
    }

    #[test]
    fn hidden_filtered_and_sorted_by_size() {
        let tree = sample_tree();
        let kids = sorted_children(&tree, tree.root, SortMode::Size, false);
        assert_eq!(kids.len(), 2);
        assert_eq!(tree.node(kids[0]).name.as_ref(), "src");
        let all = sorted_children(&tree, tree.root, SortMode::Size, true);
        assert_eq!(tree.node(all[0]).name.as_ref(), ".git");
    }

    #[test]
    fn json_output_is_valid_and_respects_depth() {
        let tree = sample_tree();
        let opts = ReportOptions {
            top: 10,
            depth: Some(1),
            tree: false,
            sort: SortMode::Size,
            show_hidden: false,
            color: false,
        };
        let s = render_json(&tree, &opts, 12, false);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["summary"]["files"], 3);
        assert_eq!(v["entries"].as_array().unwrap().len(), 2);
        assert!(v["entries"][0].get("children").is_none());
    }

    #[test]
    fn tree_report_renders_branches() {
        let tree = sample_tree();
        let opts = ReportOptions {
            top: 10,
            depth: Some(2),
            tree: true,
            sort: SortMode::Size,
            show_hidden: false,
            color: false,
        };
        let s = render_report(&tree, &opts, 5, false, 100);
        assert!(s.contains("├──") || s.contains("└──"));
        assert!(s.contains("src/"));
    }
}
