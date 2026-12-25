//! Model Context Protocol (MCP) stdio server (`filegram --mcp`).
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout. Stdout carries only
//! protocol frames; GUI telemetry, windows and one-off report printing are not
//! initialized in this mode. Exposes Filegram's scanning, treemap bricks,
//! filtering, disk usage, open/reveal, trash and settings capabilities so AI
//! agents and functional tests can drive them without a window.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crate::settings_mode::Mode;
use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::report::{SortMode, sorted_children};
use crate::format::human_size;
use crate::fs_tree::{FsTree, NodeId};
use crate::i18n::Lang;
use crate::scanner::{self, ScanOptions};
use crate::{disk, settings, trashing, treemap};

const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] =
    ["2024-11-05", "2025-03-26", DEFAULT_PROTOCOL_VERSION];

const TOOL_NAMES: [&str; 8] = [
    "scan",
    "rescan",
    "bricks",
    "largest_files",
    "disks",
    "open",
    "trash",
    "settings",
];

pub fn run_stdio() -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    match serve(stdin.lock(), stdout.lock(), settings::default_file()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("filegram: MCP server I/O error: {error}");
            ExitCode::FAILURE
        }
    }
}

struct Cached {
    tree: FsTree,
    elapsed_ms: u128,
    exclude_hidden: bool,
    sort: SortMode,
}

struct McpServer {
    cached: Option<Cached>,
    settings_file: Option<PathBuf>,
}

impl McpServer {
    fn new(settings_file: Option<PathBuf>) -> Self {
        Self {
            cached: None,
            settings_file,
        }
    }

    fn handle_request(&mut self, id: Value, method: &str, params: Value) -> Value {
        match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                ok_response(
                    id,
                    json!({
                        "protocolVersion": negotiate_protocol(requested),
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": "filegram",
                            "title": "Filegram",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                    }),
                )
            }
            "ping" => ok_response(id, json!({})),
            "tools/list" => ok_response(id, json!({ "tools": tool_definitions() })),
            "shutdown" => ok_response(id, Value::Null),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                if !TOOL_NAMES.contains(&name) {
                    return error_response(id, -32602, format!("Unknown tool: {name}"));
                }
                let args = params
                    .get("arguments")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = match self.call_tool(name, &args) {
                    Ok(structured) => {
                        let text = tool_text(name, &structured);
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "structuredContent": structured,
                        })
                    }
                    Err(message) => json!({
                        "content": [{ "type": "text", "text": message }],
                        "isError": true,
                    }),
                };
                ok_response(id, result)
            }
            _ => error_response(id, -32601, format!("Method not found: {method}")),
        }
    }

    fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "scan" => self.scan_tool(args, false),
            "rescan" => self.scan_tool(args, true),
            "bricks" => self.bricks_tool(args),
            "largest_files" => self.largest_files_tool(args),
            "disks" => Ok(disks_payload()),
            "open" => self.open_tool(args),
            "trash" => self.trash_tool(args),
            "settings" => self.settings_tool(args),
            _ => Err(format!("Unknown tool: {name}")),
        }
    }

    fn scan_tool(&mut self, args: &Value, rescan: bool) -> Result<Value, String> {
        let path_arg = args.get("path").and_then(Value::as_str).map(str::to_string);
        let (root, default_sort, default_hidden) = if rescan {
            let cached = self
                .cached
                .as_ref()
                .ok_or("No cached scan yet; run scan first")?;
            let dir = match path_arg {
                Some(p) => PathBuf::from(p),
                None => cached.tree.node(cached.tree.root).path.to_path_buf(),
            };
            (dir, cached.sort, cached.exclude_hidden)
        } else {
            (
                PathBuf::from(path_arg.as_deref().unwrap_or(".")),
                SortMode::Size,
                false,
            )
        };

        let root = absolute_dir(&root)?;
        let exclude_hidden = optional_bool(args, "exclude_hidden").unwrap_or(default_hidden);
        let sort = match optional_str(args, "sort") {
            Some(s) => parse_sort(Some(s))?,
            None => default_sort,
        };
        let opts = ScanOptions {
            skip_hidden: exclude_hidden,
        };
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let tree = scanner::scan_blocking(&root, &cancel, &opts, &|_, _| {});
        let elapsed_ms = start.elapsed().as_millis();
        self.cached = Some(Cached {
            tree,
            elapsed_ms,
            exclude_hidden,
            sort,
        });
        let view = ViewOpts {
            sort,
            show_hidden: !exclude_hidden,
            top: optional_usize(args, "top", 30, 1, 2000)?,
            depth: optional_usize(args, "depth", 1, 0, 8)?,
        };
        self.bricks_payload(args, tree_root_id(&self.cached), view, true)
    }

    fn bricks_tool(&self, args: &Value) -> Result<Value, String> {
        let cached = self
            .cached
            .as_ref()
            .ok_or("No cached scan yet; run scan first")?;
        let node = resolve_cached_node(&cached.tree, args)?;
        let view = ViewOpts {
            sort: parse_sort(optional_str(args, "sort"))?,
            show_hidden: optional_bool(args, "show_hidden").unwrap_or(true),
            top: optional_usize(args, "top", 30, 1, 2000)?,
            depth: optional_usize(args, "depth", 1, 0, 8)?,
        };
        self.bricks_payload(args, Some(node), view, true)
    }

    fn bricks_payload(
        &self,
        args: &Value,
        node: Option<NodeId>,
        view: ViewOpts,
        allow_layout: bool,
    ) -> Result<Value, String> {
        let cached = self
            .cached
            .as_ref()
            .ok_or("No cached scan yet; run scan first")?;
        let tree = &cached.tree;
        let node = node.unwrap_or(tree.root);
        let parents = parent_index(tree);
        let parent_size = parents[node.0]
            .map(|p| tree.node(NodeId(p)).size)
            .unwrap_or_else(|| tree.node(node).size);
        let kids = sorted_children(tree, node, view.sort, view.show_hidden);
        let offset = optional_usize(args, "offset", 0, 0, usize::MAX / 2)?;
        let total_children = kids.len();
        let page: Vec<NodeId> = kids.into_iter().skip(offset).take(view.top).collect();
        let truncated = offset.saturating_add(page.len()) < total_children;
        let child_view = ViewOpts {
            depth: view.depth.saturating_sub(1),
            ..view
        };
        let mut bricks: Vec<BrickOut> = page
            .iter()
            .map(|&id| make_brick(tree, id, tree.node(node).size, &parents, child_view))
            .collect();

        if let Some(layout_arg) = args.get("layout").filter(|v| !v.is_null()) {
            if !allow_layout {
                return Err("layout is not supported for this tool".into());
            }
            let width = layout_arg
                .get("width")
                .and_then(Value::as_f64)
                .filter(|w| *w > 0.0 && *w <= 100_000.0)
                .ok_or("layout.width must be a positive number")?;
            let height = layout_arg
                .get("height")
                .and_then(Value::as_f64)
                .filter(|h| *h > 0.0 && *h <= 100_000.0)
                .ok_or("layout.height must be a positive number")?;
            let area = treemap::Rect::new(0.0, 0.0, width as f32, height as f32);
            let weights: Vec<f32> = bricks
                .iter()
                .map(|b| treemap::normalize_weight(b.size_bytes))
                .collect();
            let rects = match layout_arg.get("min_row_height").and_then(Value::as_f64) {
                Some(min_h) => {
                    treemap::layout_with_min_height(&weights, area, min_h.max(0.0) as f32)
                }
                None => treemap::layout(&weights, area),
            };
            for (brick, r) in bricks.iter_mut().zip(rects) {
                brick.rect = Some(RectOut {
                    x: round2(r.x as f64),
                    y: round2(r.y as f64),
                    width: round2(r.width as f64),
                    height: round2(r.height as f64),
                });
            }
        }

        let summary = summary_of(tree, node, cached.elapsed_ms, true);
        Ok(json!({
            "path": tree.node(node).path.display().to_string(),
            "parent_size_bytes": parent_size,
            "summary": summary,
            "total_children": total_children,
            "offset": offset,
            "truncated": truncated,
            "bricks": bricks,
        }))
    }

    fn largest_files_tool(&self, args: &Value) -> Result<Value, String> {
        let cached = self
            .cached
            .as_ref()
            .ok_or("No cached scan yet; run scan first")?;
        let tree = &cached.tree;
        let subtree = resolve_cached_node(tree, args)?;
        let parents = parent_index(tree);
        let show_hidden = optional_bool(args, "show_hidden").unwrap_or(true);
        let min_size = optional_u64(args, "min_size_bytes")?.unwrap_or(0);
        let top = optional_usize(args, "top", 50, 1, 2000)?;

        let mut stack = vec![subtree];
        let mut found: Vec<NodeId> = Vec::new();
        while let Some(id) = stack.pop() {
            for &kid in &tree.node(id).children {
                if !show_hidden && tree.node(kid).name.starts_with('.') {
                    continue;
                }
                if tree.node(kid).is_dir {
                    stack.push(kid);
                } else if tree.node(kid).size >= min_size {
                    found.push(kid);
                }
            }
        }
        found.sort_by(|&a, &b| {
            tree.node(b)
                .size
                .cmp(&tree.node(a).size)
                .then_with(|| tree.node(a).name.cmp(&tree.node(b).name))
        });
        found.truncate(top);
        let view = ViewOpts {
            sort: SortMode::Size,
            show_hidden,
            top: 0,
            depth: 0,
        };
        let root_size = tree.node(subtree).size;
        let files: Vec<BrickOut> = found
            .into_iter()
            .map(|id| make_brick(tree, id, root_size, &parents, view))
            .collect();
        Ok(json!({
            "path": tree.node(subtree).path.display().to_string(),
            "summary": summary_of(tree, subtree, cached.elapsed_ms, false),
            "files": files,
        }))
    }

    fn open_tool(&self, args: &Value) -> Result<Value, String> {
        let target = resolve_fs_target(self.cached.as_ref(), args)?;
        if !target.exists() {
            return Err(format!(
                "filegram: path '{}' does not exist",
                target.display()
            ));
        }
        let reveal = optional_bool(args, "reveal").unwrap_or(false);
        let dry_run = optional_bool(args, "dry_run").unwrap_or(false);
        let action = if reveal { "reveal" } else { "open" };
        if !dry_run {
            let result: Result<(), String> = if reveal {
                opener::reveal(&target).map_err(|e| e.to_string())
            } else {
                open::that_detached(target.as_os_str()).map_err(|e| e.to_string())
            };
            result.map_err(|e| format!("Failed to {action} '{}': {e}", target.display()))?;
        }
        Ok(json!({
            "ok": true,
            "dry_run": dry_run,
            "action": action,
            "path": target.display().to_string(),
        }))
    }

    fn trash_tool(&mut self, args: &Value) -> Result<Value, String> {
        let node_id = args
            .get("node_id")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let cached = self.cached.as_ref();
        if node_id.is_some() && cached.is_none() {
            return Err("No cached scan yet; run scan first".into());
        }

        let target = resolve_fs_target(cached, args)?;
        if !target.exists() {
            return Err(format!(
                "filegram: path '{}' does not exist",
                target.display()
            ));
        }

        let mut matched: Option<(NodeId, usize, Vec<NodeId>)> = None;
        if let Some(c) = cached {
            let tree = &c.tree;
            let parents = parent_index(tree);
            let found = match node_id {
                Some(n) => {
                    if n >= tree.nodes.len() || !(n == tree.root.0 || parents[n].is_some()) {
                        return Err(format!("node_id {n} is not a live node in the cached scan"));
                    }
                    Some(NodeId(n))
                }
                None => reachable_nodes(tree).into_iter().find(|&id| {
                    tree.node(id).path.as_ref() == target.as_path()
                        || std::fs::canonicalize(tree.node(id).path.as_ref())
                            .ok()
                            .zip(std::fs::canonicalize(&target).ok())
                            .is_some_and(|(a, b)| a == b)
                }),
            };
            if let Some(id) = found {
                if id == tree.root {
                    return Err("Cannot trash the scan root itself".into());
                }
                let parent = parents[id.0].ok_or("node has no parent in cached tree")?;
                let mut ancestors = Vec::new();
                let mut cur = parents[parent];
                while let Some(p) = cur {
                    ancestors.push(NodeId(p));
                    cur = parents[p];
                }
                ancestors.reverse();
                matched = Some((id, parent, ancestors));
            }
        }

        let confirm = optional_bool(args, "confirm").unwrap_or(false);
        if !confirm {
            return Ok(json!({
                "trashed": false,
                "requires_confirmation": true,
                "target": { "path": target.display().to_string(), "node_id": matched.as_ref().map(|(id, _, _)| id.0) },
                "hint": "Pass confirm: true to move this item to the OS trash.",
            }));
        }

        trashing::delete(&target)
            .map_err(|e| format!("Failed to move '{}' to trash: {e}", target.display()))?;

        let mut summary_value = Value::Null;
        if let Some(c) = self.cached.as_mut()
            && let Some((id, parent, ancestors)) = matched
        {
            c.tree.remove_child(NodeId(parent), id, &ancestors);
            summary_value =
                serde_json::to_value(summary_of(&c.tree, c.tree.root, c.elapsed_ms, true))
                    .unwrap_or(Value::Null);
        }
        Ok(json!({
            "trashed": true,
            "requires_confirmation": false,
            "path": target.display().to_string(),
            "summary": summary_value,
        }))
    }

    fn settings_tool(&self, args: &Value) -> Result<Value, String> {
        let mut saved = self
            .settings_file
            .as_ref()
            .map(|p| settings::load(p).unwrap_or_default())
            .unwrap_or_default();
        let mut dirty = false;

        if let Some(v) = args.get("theme") {
            saved.theme = match v {
                Value::Null => None,
                Value::String(s) => match s.as_str() {
                    "light" => Some(Mode::Light),
                    "dark" => Some(Mode::Dark),
                    "system" => None,
                    _ => return Err("theme must be 'light', 'dark' or 'system'".into()),
                },
                _ => return Err("theme must be a string or null".into()),
            };
            dirty = true;
        }
        if let Some(v) = args.get("lang") {
            saved.lang = match v {
                Value::Null => None,
                Value::String(s) if s == "system" => None,
                Value::String(tag) => Some(Lang::from_tag(tag).ok_or_else(|| {
                    format!(
                        "Unknown language tag '{tag}'; use a tag like 'en-US', 'ru-RU' or 'system'"
                    )
                })?),
                _ => return Err("lang must be a language tag string, 'system' or null".into()),
            };
            dirty = true;
        }

        if dirty {
            let file = self
                .settings_file
                .as_ref()
                .ok_or("Settings file location is unavailable")?;
            settings::save(file, saved)
                .map_err(|e| format!("Failed to save settings to '{}': {e}", file.display()))?;
        }

        Ok(json!({
            "theme": theme_word(saved.theme),
            "lang": saved.lang.map(Lang::tag),
            "system_lang": Lang::system().tag(),
        }))
    }
}

fn tree_root_id(cached: &Option<Cached>) -> Option<NodeId> {
    cached.as_ref().map(|c| c.tree.root)
}

fn serve<R: io::Read, W: Write>(
    reader: R,
    mut writer: W,
    settings_file: Option<PathBuf>,
) -> io::Result<()> {
    let mut reader = io::BufReader::new(reader);
    let mut server = McpServer::new(settings_file);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "exit" {
                    break;
                }
                let id = msg.get("id").cloned().filter(|v| !v.is_null());
                match id {
                    Some(id) => server.handle_request(
                        id,
                        method,
                        msg.get("params").cloned().unwrap_or(Value::Null),
                    ),
                    // Notifications (notifications/initialized, etc.) get no response.
                    None => continue,
                }
            }
            Err(_) => error_response(Value::Null, -32700, "Parse error".to_string()),
        };
        let encoded = serde_json::to_string(&response).unwrap_or_else(|_| {
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"Serialization error\"}}"
                .to_string()
        });
        writer.write_all(encoded.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    Ok(())
}

fn negotiate_protocol(requested: &str) -> &'static str {
    SUPPORTED_PROTOCOL_VERSIONS
        .into_iter()
        .find(|&v| v == requested)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION)
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn absolute_dir(path: &Path) -> Result<PathBuf, String> {
    let abs = std::path::absolute(path)
        .map_err(|e| format!("filegram: cannot resolve '{}': {e}", path.display()))?;
    if !abs.exists() {
        return Err(format!("filegram: path '{}' does not exist", abs.display()));
    }
    if !abs.is_dir() {
        return Err(format!("filegram: '{}' is not a directory", abs.display()));
    }
    Ok(abs)
}

fn parent_index(tree: &FsTree) -> Vec<Option<usize>> {
    let mut parents = vec![None; tree.nodes.len()];
    let mut stack = vec![tree.root.0];
    while let Some(idx) = stack.pop() {
        for &kid in &tree.node(NodeId(idx)).children {
            if parents[kid.0].is_none() {
                parents[kid.0] = Some(idx);
                stack.push(kid.0);
            }
        }
    }
    parents
}

fn reachable_nodes(tree: &FsTree) -> Vec<NodeId> {
    reachable_from(tree, tree.root)
}

fn reachable_from(tree: &FsTree, root: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        out.push(id);
        stack.extend(tree.node(id).children.iter().copied());
    }
    out
}

fn resolve_cached_node(tree: &FsTree, args: &Value) -> Result<NodeId, String> {
    let parents = parent_index(tree);
    if let Some(n) = args.get("node_id").filter(|v| !v.is_null()) {
        let raw = n.as_u64().ok_or("node_id must be a non-negative integer")? as usize;
        if raw >= tree.nodes.len() || !(raw == tree.root.0 || parents[raw].is_some()) {
            return Err(format!("node_id {raw} was not found in the cached scan"));
        }
        return Ok(NodeId(raw));
    }
    if let Some(p) = args.get("path").and_then(Value::as_str) {
        return find_cached_by_path(tree, &PathBuf::from(p)).ok_or_else(|| {
            format!("path '{p}' is not inside the cached scan; run scan on it first")
        });
    }
    Ok(tree.root)
}

fn find_cached_by_path(tree: &FsTree, path: &Path) -> Option<NodeId> {
    let abs = std::path::absolute(path).ok()?;
    let canon = std::fs::canonicalize(&abs).ok();
    reachable_nodes(tree).into_iter().find(|&id| {
        let np = tree.node(id).path.as_ref();
        np == abs.as_path() || canon.as_deref().is_some_and(|c| np == c) || (np == path)
    })
}

fn resolve_fs_target(cached: Option<&Cached>, args: &Value) -> Result<PathBuf, String> {
    if args.get("node_id").filter(|v| !v.is_null()).is_some() {
        let tree = &cached.ok_or("No cached scan yet; run scan first")?.tree;
        let id = resolve_cached_node(tree, args)?;
        return Ok(tree.node(id).path.to_path_buf());
    }
    if let Some(p) = args.get("path").and_then(Value::as_str) {
        if let Some(c) = cached
            && let Some(id) = find_cached_by_path(&c.tree, &PathBuf::from(p))
        {
            return Ok(c.tree.node(id).path.to_path_buf());
        }
        return std::path::absolute(PathBuf::from(p))
            .map_err(|e| format!("filegram: cannot resolve '{p}': {e}"));
    }
    Err("Provide node_id (from scan/bricks) or path".into())
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn optional_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn optional_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a non-negative integer")),
    }
}

fn optional_usize(
    args: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    Ok(optional_u64(args, key)?
        .map_or(default, |v| (v.min(max as u64)) as usize)
        .clamp(min, max))
}

fn parse_sort(value: Option<&str>) -> Result<SortMode, String> {
    match value.unwrap_or("size") {
        "size" => Ok(SortMode::Size),
        "name" => Ok(SortMode::Name),
        "files" => Ok(SortMode::Files),
        other => Err(format!("sort must be size, name or files, got '{other}'")),
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        round2(part as f64 * 100.0 / whole as f64)
    }
}

#[derive(Clone, Copy)]
struct ViewOpts {
    sort: SortMode,
    show_hidden: bool,
    top: usize,
    depth: usize,
}

#[derive(Serialize)]
struct RectOut {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Serialize)]
struct BrickOut {
    node_id: usize,
    name: String,
    path: String,
    is_dir: bool,
    size_bytes: u64,
    size_human: String,
    files: u64,
    percent_of_parent: f64,
    percent_of_root: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    children: Option<Vec<BrickOut>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rect: Option<RectOut>,
}

fn make_brick(
    tree: &FsTree,
    id: NodeId,
    root_size: u64,
    parents: &[Option<usize>],
    opts: ViewOpts,
) -> BrickOut {
    let node = tree.node(id);
    let parent_size = parents[id.0]
        .map(|p| tree.node(NodeId(p)).size)
        .unwrap_or(node.size);
    let children = if node.is_dir && opts.depth > 0 {
        let next = ViewOpts {
            depth: opts.depth - 1,
            ..opts
        };
        let kids: Vec<BrickOut> = sorted_children(tree, id, opts.sort, opts.show_hidden)
            .into_iter()
            .take(opts.top.max(1))
            .map(|kid| make_brick(tree, kid, root_size, parents, next))
            .collect();
        Some(kids)
    } else {
        None
    };
    BrickOut {
        node_id: id.0,
        name: node.name.to_string(),
        path: node.path.display().to_string(),
        is_dir: node.is_dir,
        size_bytes: node.size,
        size_human: human_size(node.size),
        files: node.files,
        percent_of_parent: percent(node.size, parent_size),
        percent_of_root: percent(node.size, root_size),
        children,
        rect: None,
    }
}

#[derive(Serialize)]
struct VolumeUsageOut {
    total_bytes: u64,
    used_bytes: u64,
    free_bytes: u64,
    used_percent: f64,
}

#[derive(Serialize)]
struct SummaryOut {
    path: String,
    size_bytes: u64,
    size_human: String,
    files: u64,
    directories: usize,
    elapsed_ms: u128,
    volume: Option<VolumeUsageOut>,
}

fn summary_of(tree: &FsTree, id: NodeId, elapsed_ms: u128, with_volume: bool) -> SummaryOut {
    let node = tree.node(id);
    let directories = reachable_from(tree, id)
        .into_iter()
        .filter(|&nid| tree.node(nid).is_dir)
        .count();
    SummaryOut {
        path: node.path.display().to_string(),
        size_bytes: node.size,
        size_human: human_size(node.size),
        files: node.files,
        directories,
        elapsed_ms,
        volume: if with_volume {
            disk::usage(&node.path).map(|u| VolumeUsageOut {
                total_bytes: u.total,
                used_bytes: u.used,
                free_bytes: u.free(),
                used_percent: round2(f64::from(u.fraction()) * 100.0),
            })
        } else {
            None
        },
    }
}

fn disks_payload() -> Value {
    let entries: Vec<Value> = disk::mounted_roots()
        .into_iter()
        .map(|root| {
            let kind = match root.kind {
                disk::DiskKind::Internal => "internal",
                disk::DiskKind::Removable => "removable",
                disk::DiskKind::Network => "network",
                disk::DiskKind::Optical => "optical",
            };
            match disk::usage(&root.path) {
                Some(u) => json!({
                    "path": root.path.display().to_string(),
                    "label": disk::root_label(&root.path),
                    "kind": kind,
                    "total_bytes": u.total,
                    "used_bytes": u.used,
                    "free_bytes": u.free(),
                    "used_percent": round2(f64::from(u.fraction()) * 100.0),
                }),
                None => json!({
                    "path": root.path.display().to_string(),
                    "label": disk::root_label(&root.path),
                    "kind": kind,
                }),
            }
        })
        .collect();
    json!({ "volumes": entries })
}

fn theme_word(mode: Option<Mode>) -> &'static str {
    match mode {
        None => "system",
        Some(Mode::Dark) => "dark",
        Some(_) => "light",
    }
}

fn tool_text(name: &str, data: &Value) -> String {
    match name {
        "scan" | "rescan" | "bricks" => {
            let mut out = format!(
                "Path: {}\nTotal: {} ({} bytes) · {} files, {} directories · {} children (offset {}, truncated: {})\n",
                data["path"].as_str().unwrap_or(""),
                data["summary"]["size_human"].as_str().unwrap_or(""),
                data["summary"]["size_bytes"],
                data["summary"]["files"],
                data["summary"]["directories"],
                data["total_children"],
                data["offset"],
                data["truncated"],
            );
            if let Some(bricks) = data["bricks"].as_array() {
                for b in bricks {
                    let slash = if b["is_dir"].as_bool() == Some(true) {
                        "/"
                    } else {
                        ""
                    };
                    out.push_str(&format!(
                        "  [{}] {}{} — {} · {}% of parent, {}% of root · {} files\n",
                        b["node_id"],
                        b["name"].as_str().unwrap_or(""),
                        slash,
                        b["size_human"].as_str().unwrap_or(""),
                        b["percent_of_parent"],
                        b["percent_of_root"],
                        b["files"],
                    ));
                }
            }
            out
        }
        "largest_files" => {
            let mut out = format!(
                "Largest files under {}\n",
                data["path"].as_str().unwrap_or("")
            );
            if let Some(files) = data["files"].as_array() {
                for f in files {
                    out.push_str(&format!(
                        "  [{}] {} — {} ({}% of subtree)\n",
                        f["node_id"],
                        f["path"].as_str().unwrap_or(""),
                        f["size_human"].as_str().unwrap_or(""),
                        f["percent_of_root"],
                    ));
                }
            }
            out
        }
        _ => serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string()),
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn tool_definitions() -> Vec<Value> {
    let node_selector = json!({
        "node_id": {
            "type": "integer",
            "minimum": 0,
            "description": "Brick/node id returned by scan, bricks or largest_files. Preferred way to address an item in the cached scan."
        },
        "path": {
            "type": "string",
            "description": "Path of a directory/item inside the cached scan (alternative to node_id). Omit both to use the cached scan root."
        },
    });
    let sort_schema = json!({
        "type": "string",
        "enum": ["size", "name", "files"],
        "default": "size",
        "description": "Sort order of child bricks (default: size)."
    });

    vec![
        json!({
            "name": "scan",
            "description": "Fast parallel disk scan of a directory. Caches the resulting tree in this MCP server for follow-up bricks/largest_files/trash calls without rescanning. Returns summary, volume usage and child bricks.",
            "inputSchema": schema(json!({
                "path": { "type": "string", "default": ".", "description": "Directory to scan (default: current directory)." },
                "top": { "type": "integer", "default": 30, "minimum": 1, "maximum": 2000, "description": "Maximum child bricks per directory (default 30)." },
                "depth": { "type": "integer", "default": 1, "minimum": 0, "maximum": 8, "description": "Brick nesting depth: 1 = direct children, 2 = include their children, etc. (default 1)." },
                "sort": sort_schema,
                "exclude_hidden": { "type": "boolean", "default": false, "description": "Skip dot-files and dot-directories during scanning (faster and cleaner)." }
            }), &[]),
        }),
        json!({
            "name": "rescan",
            "description": "Rescan the current cached root (or a new path if given) and refresh the cached tree after files change.",
            "inputSchema": schema(json!({
                "path": { "type": "string", "description": "Optional new directory to scan; defaults to the cached scan root." },
                "top": { "type": "integer", "default": 30, "minimum": 1, "maximum": 2000 },
                "depth": { "type": "integer", "default": 1, "minimum": 0, "maximum": 8 },
                "sort": sort_schema,
                "exclude_hidden": { "type": "boolean", "description": "Skip hidden entries; defaults to the previous scan setting." }
            }), &[]),
        }),
        json!({
            "name": "bricks",
            "description": "Get child bricks of a cached scan node (by node_id, path, or root) without rescanning. Supports sorting, hidden filtering, offset/top pagination, nested depth, and optional treemap rectangle layout.",
            "inputSchema": schema(merge_props(node_selector.clone(), json!({
                "top": { "type": "integer", "default": 30, "minimum": 1, "maximum": 2000 },
                "offset": { "type": "integer", "default": 0, "minimum": 0, "description": "Skip this many children before taking top (for paging large folders)." },
                "depth": { "type": "integer", "default": 1, "minimum": 0, "maximum": 8 },
                "sort": sort_schema,
                "show_hidden": { "type": "boolean", "default": true, "description": "Show or hide dot-files already present in the cached tree (default true)." },
                "layout": {
                    "type": "object",
                    "description": "Optional treemap layout: computes a rectangle {x,y,width,height} for each returned brick using Filegram's strip layout.",
                    "properties": {
                        "width": { "type": "number", "exclusiveMinimum": 0 },
                        "height": { "type": "number", "exclusiveMinimum": 0 },
                        "min_row_height": { "type": "number", "exclusiveMinimum": 0 }
                    },
                    "required": ["width", "height"]
                }
            })), &[]),
        }),
        json!({
            "name": "largest_files",
            "description": "List the largest individual files anywhere in the cached scan tree (or under a subtree), sorted by size descending. Ideal for finding space hogs quickly.",
            "inputSchema": schema(merge_props(node_selector, json!({
                "top": { "type": "integer", "default": 50, "minimum": 1, "maximum": 2000 },
                "min_size_bytes": { "type": "integer", "minimum": 0, "description": "Only include files at least this many bytes." },
                "show_hidden": { "type": "boolean", "default": true }
            })), &[]),
        }),
        json!({
            "name": "disks",
            "description": "List mounted volumes/drives with total, used and free capacity and usage percent.",
            "inputSchema": schema(json!({}), &[]),
        }),
        json!({
            "name": "open",
            "description": "Open a file/folder in the OS default app or reveal it in the file manager, like Filegram's GUI. Use dry_run=true to validate without launching anything (useful in tests/headless environments).",
            "inputSchema": schema(json!({
                "node_id": { "type": "integer", "minimum": 0, "description": "Node id from a cached scan (or pass path)." },
                "path": { "type": "string", "description": "Filesystem path of the item (alternative to node_id)." },
                "reveal": { "type": "boolean", "default": false, "description": "Reveal in file manager instead of opening (default false)." },
                "dry_run": { "type": "boolean", "default": false, "description": "Only verify the target exists and return the planned action without executing it." }
            }), &[]),
        }),
        json!({
            "name": "trash",
            "description": "Move an item to the OS trash with Filegram's confirmation flow. Without confirm=true returns a preview (requires_confirmation=true) and deletes nothing. With confirm=true trashes the item and updates the cached tree sizes. The scan root cannot be trashed.",
            "inputSchema": schema(json!({
                "node_id": { "type": "integer", "minimum": 0, "description": "Node id from the cached scan (or pass path)." },
                "path": { "type": "string", "description": "Filesystem path to trash (alternative to node_id)." },
                "confirm": { "type": "boolean", "default": false, "description": "Must be true to actually move to trash; false returns a preview only." }
            }), &[]),
        }),
        json!({
            "name": "settings",
            "description": "Read or update Filegram's persisted theme and language settings. Omit fields to just read current settings. theme: light|dark|system; lang: locale tag like en-US/ru-RU or system.",
            "inputSchema": schema(json!({
                "theme": { "type": ["string", "null"], "enum": ["light", "dark", "system", null], "description": "Set theme override or system to follow OS." },
                "lang": { "type": ["string", "null"], "description": "Language tag (e.g. en-US, ru-RU) or 'system' / null to follow OS locale." }
            }), &[]),
        }),
    ]
}

fn merge_props(mut a: Value, b: Value) -> Value {
    if let (Some(am), Some(bm)) = (a.as_object_mut(), b.as_object()) {
        for (k, v) in bm {
            am.insert(k.clone(), v.clone());
        }
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_negotiation_echoes_supported_and_falls_back() {
        assert_eq!(negotiate_protocol("2024-11-05"), "2024-11-05");
        assert_eq!(negotiate_protocol("2025-03-26"), "2025-03-26");
        assert_eq!(negotiate_protocol("unknown"), "2025-06-18");
        assert_eq!(negotiate_protocol(""), "2025-06-18");
    }

    #[test]
    fn serve_handles_in_memory_ndjson_session() {
        let dir = tempfile::tempdir().unwrap();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "not json\n",
            "{\"jsonrpc\":\"2.0\",\"id\":\"abc\",\"method\":\"ping\"}\n"
        );
        let mut out: Vec<u8> = Vec::new();
        serve(input.as_bytes(), &mut out, None).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(lines[1]["error"]["code"], -32700);
        assert_eq!(lines[2]["id"], "abc");
        assert_eq!(lines[2]["result"], json!({}));
        drop(dir);
    }
}
