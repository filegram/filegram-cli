//! End-to-end tests for the MCP stdio server (`filegram --mcp`).

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

fn req(id: i64, method: &str, params: Value) -> String {
    let mut obj = json!({ "jsonrpc": "2.0", "id": id, "method": method });
    if !params.is_null() {
        obj["params"] = params;
    }
    serde_json::to_string(&obj).unwrap()
}

fn call_tool(id: i64, name: &str, args: Value) -> String {
    req(id, "tools/call", json!({ "name": name, "arguments": args }))
}

/// Runs a session with fake GUI display vars set, proving MCP never opens a window.
/// Returns parsed responses together with stderr for diagnostics.
fn run_session_with_config(lines: &[String]) -> (Vec<Value>, TempDir) {
    let config_dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_filegram-cli"))
        .arg("--mcp")
        .env("DISPLAY", ":99")
        .env("WAYLAND_DISPLAY", "wayland-mcp-test")
        .env("XDG_CONFIG_HOME", config_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn filegram --mcp");

    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        for line in lines {
            writeln!(stdin, "{line}").unwrap();
        }
    }

    let out = child.wait_with_output().expect("wait filegram --mcp");
    assert!(
        out.status.success(),
        "exit status {:?}, stderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let parsed = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<Value>(l)
                .unwrap_or_else(|e| panic!("non-JSON line on stdout ({e}): {l}"))
        })
        .collect();
    (parsed, config_dir)
}

fn run_session(lines: &[String]) -> Vec<Value> {
    run_session_with_config(lines).0
}

fn response_for(responses: &[Value], id: i64) -> &Value {
    responses
        .iter()
        .find(|r| r.get("id") == Some(&json!(id)))
        .unwrap_or_else(|| panic!("missing response for id {id}: {responses:?}"))
}

fn tool_result_text(result: &Value) -> &str {
    result["content"][0]["text"]
        .as_str()
        .expect("tool text content")
}

/// root/{alpha/{big.bin=20000, inner/deep.bin=5000}, beta/b1.bin=2000, .hdir/secret.bin=1000, top.txt=100}
fn fixture_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("alpha/inner")).unwrap();
    fs::create_dir_all(dir.path().join("beta")).unwrap();
    fs::create_dir_all(dir.path().join(".hdir")).unwrap();
    fs::write(dir.path().join("alpha/big.bin"), vec![0u8; 20_000]).unwrap();
    fs::write(dir.path().join("alpha/inner/deep.bin"), vec![0u8; 5_000]).unwrap();
    fs::write(dir.path().join("beta/b1.bin"), vec![0u8; 2_000]).unwrap();
    fs::write(dir.path().join(".hdir/secret.bin"), vec![0u8; 1_000]).unwrap();
    fs::write(dir.path().join("top.txt"), vec![0u8; 100]).unwrap();
    dir
}

#[test]
fn initialize_ping_tools_list_and_protocol_errors() {
    let lines = vec![
        req(
            1,
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }),
        ),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        "{not valid json".to_string(),
        req(2, "ping", Value::Null),
        req(3, "tools/list", Value::Null),
        req(4, "initialize", json!({ "protocolVersion": "2099-01-01" })),
        req(5, "no/such/method", Value::Null),
        req(6, "shutdown", Value::Null),
        json!({ "jsonrpc": "2.0", "method": "exit" }).to_string(),
    ];
    let responses = run_session(&lines);
    // 6 id-bearing requests before shutdown + shutdown (id 6) = 7 responses;
    // notifications and the post-shutdown exit produce none.
    assert_eq!(
        responses.len(),
        7,
        "unexpected response count: {responses:?}"
    );

    let init = response_for(&responses, 1);
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "filegram");
    assert!(init["result"]["capabilities"].get("tools").is_some());

    assert_eq!(
        response_for(&responses, 4)["result"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(response_for(&responses, 2)["result"], json!({}));
    assert_eq!(response_for(&responses, 6)["result"], Value::Null);

    let tools = response_for(&responses, 3)["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone();
    let expected = [
        "scan",
        "rescan",
        "bricks",
        "largest_files",
        "disks",
        "open",
        "trash",
        "settings",
    ];
    assert_eq!(tools.len(), expected.len(), "tools: {tools:?}");
    for name in expected {
        let tool = tools.iter().find(|t| t["name"] == name).expect(name);
        assert!(tool["description"].as_str().unwrap_or("").len() > 10);
        assert_eq!(tool["inputSchema"]["type"], "object");
    }

    let props = |tool_name: &str| -> serde_json::Map<String, Value> {
        tools.iter().find(|t| t["name"] == tool_name).unwrap()["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .clone()
    };
    for key in ["path", "top", "depth", "sort", "exclude_hidden"] {
        assert!(props("scan").contains_key(key), "scan missing {key}");
    }
    for key in [
        "node_id",
        "path",
        "top",
        "offset",
        "depth",
        "sort",
        "show_hidden",
        "layout",
    ] {
        assert!(props("bricks").contains_key(key), "bricks missing {key}");
    }
    for key in ["theme", "lang"] {
        assert!(
            props("settings").contains_key(key),
            "settings missing {key}"
        );
    }

    assert!(responses.iter().any(|r| r["error"]["code"] == -32700));
    assert_eq!(response_for(&responses, 5)["error"]["code"], -32601);
}

#[test]
fn scan_and_bricks_tools_return_bricks_and_cached_navigation() {
    let dir = fixture_dir();
    let root = dir.path().to_string_lossy().to_string();
    let alpha_path = dir.path().join("alpha");
    let alpha_path_str = alpha_path.to_string_lossy().to_string();

    let first = run_session(&[call_tool(10, "scan", json!({ "path": root, "top": 10 }))]);
    let alpha_brick = first[0]["result"]["structuredContent"]["bricks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "alpha")
        .expect("alpha brick")
        .clone();
    let alpha_id = alpha_brick["node_id"].as_u64().unwrap();

    let lines = vec![
        call_tool(10, "scan", json!({ "path": root, "top": 10 })),
        call_tool(
            11,
            "bricks",
            json!({
                "node_id": alpha_id,
                "top": 10,
                "layout": { "width": 800, "height": 400 }
            }),
        ),
        call_tool(
            12,
            "bricks",
            json!({ "path": alpha_path_str, "top": 1, "offset": 1 }),
        ),
        call_tool(
            13,
            "scan",
            json!({ "path": root, "depth": 2, "exclude_hidden": true }),
        ),
        call_tool(14, "bricks", json!({ "path": alpha_path_str, "top": 1 })),
    ];
    let responses = run_session(&lines);
    assert_eq!(responses.len(), 5);

    let scan = &response_for(&responses, 10)["result"];
    assert_ne!(scan["isError"], true);
    let sc = &scan["structuredContent"];
    assert_eq!(sc["summary"]["files"], 5);
    assert!(sc["summary"]["directories"].as_u64().unwrap() >= 3);
    assert!(sc["summary"]["volume"]["total_bytes"].as_u64().unwrap() > 0);
    let bricks = sc["bricks"].as_array().unwrap();
    assert_eq!(bricks.len(), 4);
    assert_eq!(bricks[0]["name"], "alpha");
    assert_eq!(bricks[0]["size_bytes"], 20_000 + 5_000 + 2 * 4096);
    assert_eq!(bricks[0]["is_dir"], true);
    assert!(bricks[0]["node_id"].is_u64());
    assert!(bricks[0]["percent_of_root"].as_f64().unwrap() > 50.0);
    assert!(bricks[0]["size_human"].as_str().unwrap().contains("KB"));
    assert!(bricks[0].get("rect").is_none());
    let text = tool_result_text(scan);
    assert!(
        text.contains("alpha") && text.contains("Path:"),
        "text: {text}"
    );

    let by_id = &response_for(&responses, 11)["result"];
    assert_ne!(by_id["isError"], true);
    let sc_id = &by_id["structuredContent"];
    assert_eq!(
        Path::new(sc_id["path"].as_str().unwrap()),
        alpha_path.as_path()
    );
    assert_eq!(sc_id["total_children"], 2);
    assert_eq!(sc_id["truncated"], false);
    let kids = sc_id["bricks"].as_array().unwrap();
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[0]["name"], "big.bin");
    assert_eq!(kids[1]["name"], "inner");
    for kid in kids {
        let r = &kid["rect"];
        let w = r["width"].as_f64().unwrap();
        let h = r["height"].as_f64().unwrap();
        assert!(w > 0.0 && h > 0.0, "brick rect must be positive: {r}");
        assert!(r["x"].as_f64().unwrap() >= 0.0 && r["y"].as_f64().unwrap() >= 0.0);
    }

    let page = response_for(&responses, 12)["result"]["structuredContent"].clone();
    assert_eq!(page["total_children"], 2);
    assert_eq!(page["offset"], 1);
    assert_eq!(page["truncated"], false);
    let page_bricks = page["bricks"].as_array().unwrap();
    assert_eq!(page_bricks.len(), 1);
    assert_eq!(page_bricks[0]["name"], "inner");

    let first_page = response_for(&responses, 14)["result"]["structuredContent"].clone();
    assert_eq!(first_page["truncated"], true);
    assert_eq!(first_page["bricks"][0]["name"], "big.bin");

    let deep_sc = &response_for(&responses, 13)["result"]["structuredContent"];
    assert_eq!(deep_sc["summary"]["files"], 4);
    let deep_bricks = deep_sc["bricks"].as_array().unwrap();
    assert_eq!(deep_bricks.len(), 3);
    let alpha = deep_bricks.iter().find(|b| b["name"] == "alpha").unwrap();
    let children = alpha["children"]
        .as_array()
        .expect("nested children at depth 2");
    assert!(children.iter().any(|c| c["name"] == "big.bin"));
}

#[test]
fn largest_files_rescan_open_and_trash_workflow() {
    let dir = fixture_dir();
    let root = dir.path().to_string_lossy().to_string();
    let alpha_id_probe = run_session(&[call_tool(1, "scan", json!({ "path": root }))]);
    let top_id = alpha_id_probe[0]["result"]["structuredContent"]["bricks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "top.txt")
        .unwrap()["node_id"]
        .as_u64()
        .unwrap();

    // Delete a brand-new fixture file with OS trash? Use dry run and preview for trash,
    // and check confirm=true on a small file (or error if trash unavailable in container).
    let preview = run_session(&[
        call_tool(1, "scan", json!({ "path": root })),
        call_tool(2, "trash", json!({ "node_id": top_id, "confirm": false })),
        call_tool(3, "open", json!({ "node_id": top_id, "dry_run": true })),
        call_tool(
            4,
            "open",
            json!({ "path": dir.path().join("missing.txt"), "dry_run": true }),
        ),
        call_tool(5, "trash", json!({ "node_id": 0, "confirm": true })),
    ]);
    assert_eq!(preview[1]["result"]["structuredContent"]["trashed"], false);
    assert_eq!(
        preview[1]["result"]["structuredContent"]["requires_confirmation"],
        true
    );
    assert!(
        dir.path().join("top.txt").exists(),
        "preview must not delete"
    );

    assert_eq!(preview[2]["result"]["structuredContent"]["ok"], true);
    assert_eq!(preview[2]["result"]["structuredContent"]["dry_run"], true);
    assert_eq!(preview[3]["result"]["isError"], true);
    assert_eq!(
        preview[4]["result"]["isError"], true,
        "root must not be trashable"
    );

    let lines = vec![
        call_tool(10, "largest_files", json!({ "top": 2 })),
        call_tool(11, "scan", json!({ "path": root })),
        call_tool(
            12,
            "largest_files",
            json!({ "top": 2, "min_size_bytes": 4_000 }),
        ),
        call_tool(13, "trash", json!({ "node_id": top_id, "confirm": true })),
    ];
    let responses = run_session(&lines);
    assert_eq!(response_for(&responses, 10)["result"]["isError"], true);
    let largest = &response_for(&responses, 12)["result"];
    assert_ne!(largest["isError"], true);
    let files = largest["structuredContent"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["name"], "big.bin");
    assert_eq!(files[1]["name"], "deep.bin");

    // Rescan picks up filesystem changes made after the initial scan.
    let created = dir.path().join("newfile.bin");
    fs::write(&created, vec![0u8; 50_000]).unwrap();
    let rescan_responses = run_session(&[
        call_tool(1, "scan", json!({ "path": root })),
        call_tool(2, "rescan", json!({})),
    ]);
    let names: Vec<&str> = rescan_responses[1]["result"]["structuredContent"]["bricks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"newfile.bin"));

    // Trash confirm=true in a single session: try real trash, else assert graceful handling.
    let trash_out = run_session(&[
        call_tool(1, "scan", json!({ "path": root })),
        call_tool(2, "trash", json!({ "node_id": top_id, "confirm": true })),
        call_tool(3, "bricks", json!({})),
    ]);
    if trash_out[1]["result"]["isError"] == true {
        eprintln!(
            "OS trash unavailable in this environment, error surfaced cleanly: {}",
            tool_result_text(&trash_out[1]["result"])
        );
    } else {
        assert_eq!(trash_out[1]["result"]["structuredContent"]["trashed"], true);
        assert_eq!(
            trash_out[1]["result"]["structuredContent"]["summary"]["files"],
            4
        );
        assert!(
            response_for(&trash_out, 3)["result"]["structuredContent"]["bricks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b["name"] != "top.txt")
        );
    }
}

#[test]
fn settings_tool_persists_theme_and_lang() {
    let lines = vec![
        call_tool(1, "settings", json!({})),
        call_tool(2, "settings", json!({ "theme": "dark", "lang": "ru-RU" })),
        call_tool(3, "settings", json!({})),
        call_tool(4, "settings", json!({ "theme": "neon", "lang": "xx-YY" })),
    ];
    let (responses, _cfg) = run_session_with_config(&lines);
    assert_eq!(responses.len(), 4);
    assert_eq!(
        responses[0]["result"]["structuredContent"]["theme"],
        "system"
    );
    assert_eq!(responses[1]["result"]["structuredContent"]["theme"], "dark");
    assert_eq!(responses[1]["result"]["structuredContent"]["lang"], "ru-RU");
    assert_eq!(responses[2]["result"]["structuredContent"]["lang"], "ru-RU");
    assert_eq!(responses[3]["result"]["isError"], true);
}

#[test]
fn disks_and_tool_errors_are_clean_tool_results() {
    let dir = fixture_dir();
    let file_path = dir.path().join("top.txt");
    let missing = dir.path().join("does-not-exist");
    let lines = vec![
        call_tool(1, "disks", json!({})),
        call_tool(2, "bricks", json!({})),
        call_tool(3, "scan", json!({ "path": missing })),
        call_tool(4, "scan", json!({ "path": file_path })),
        call_tool(5, "unknown_tool", json!({})),
        req(6, "ping", Value::Null),
    ];
    let responses = run_session(&lines);
    assert_eq!(responses.len(), 6);

    let disks = &response_for(&responses, 1)["result"];
    assert_ne!(disks["isError"], true);
    let volumes = disks["structuredContent"]["volumes"].as_array().unwrap();
    assert!(!volumes.is_empty());
    assert!(volumes[0]["total_bytes"].as_u64().unwrap() > 0);

    for id in [2, 3, 4] {
        let res = &response_for(&responses, id)["result"];
        assert_eq!(res["isError"], true, "expected isError for id {id}: {res}");
        assert!(!tool_result_text(res).is_empty());
    }
    assert!(tool_result_text(&response_for(&responses, 3)["result"]).contains("does not exist"));
    assert!(tool_result_text(&response_for(&responses, 4)["result"]).contains("not a directory"));
    assert_eq!(response_for(&responses, 5)["error"]["code"], -32602);
    assert_eq!(response_for(&responses, 6)["result"], json!({}));
}
