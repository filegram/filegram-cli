//! End-to-end functional tests for the terminal CLI of the `filegram` binary.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn run<S: AsRef<OsStr>>(args: &[S]) -> Output {
    run_with_gui_env(args, false)
}

fn run_with_gui_env<S: AsRef<OsStr>>(args: &[S], gui_env: bool) -> Output {
    let config_dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_filegram-cli"));
    cmd.args(args)
        .env("XDG_CONFIG_HOME", config_dir.path())
        .env("APPDATA", config_dir.path());
    if gui_env {
        cmd.env("DISPLAY", ":99")
            .env("WAYLAND_DISPLAY", "wayland-test");
    } else {
        cmd.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    }
    cmd.output().expect("failed to run filegram binary")
}

/// Fixture layout (sizes chosen so ordering by size is deterministic):
/// root/
///   alpha/        big.bin (20000), inner/deep.bin (5000)
///   beta/         b1.bin (2000)
///   .hdir/        secret.bin (1000)
///   top.txt       100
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

fn json_of(dir: &Path, extra: &[&str]) -> Value {
    let mut args: Vec<&OsStr> = vec![OsStr::new("--cli"), dir.as_os_str(), OsStr::new("--json")];
    args.extend(extra.iter().map(OsStr::new));
    let out = run(&args);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON")
}

fn entry_names(v: &Value) -> Vec<String> {
    v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn table_report_works_and_pipe_auto_disables_tui() {
    let dir = fixture_dir();
    for extra in [
        &["--no-tui", "--no-color", "-n", "20"][..],
        &["--no-color"][..],
    ] {
        let mut args: Vec<&OsStr> = vec![OsStr::new("--cli"), dir.path().as_os_str()];
        args.extend(extra.iter().map(OsStr::new));
        let out = run_with_gui_env(&args, true);
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("Filegram"));
        assert!(text.contains("Path:"));
        assert!(text.contains("SIZE"));
        assert!(text.contains("alpha/"));
        assert!(text.contains("beta/"));
        assert!(text.contains("top.txt"));
        assert!(
            text.find("alpha/").unwrap() < text.find("beta/").unwrap(),
            "alpha must appear before beta in size sort"
        );
    }
}

#[test]
fn auto_cli_when_no_gui_shell_and_path_given() {
    let dir = fixture_dir();
    let out = run(&[dir.path().as_os_str(), OsStr::new("--no-color")]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("alpha/"), "expected report, got: {text}");
}

#[test]
fn report_flags_imply_cli_even_with_gui_display() {
    let dir = fixture_dir();
    let out = run_with_gui_env(
        &[
            dir.path().as_os_str(),
            OsStr::new("--json"),
            OsStr::new("-n"),
            OsStr::new("1"),
        ],
        true,
    );
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).expect("valid JSON without --cli");
    assert_eq!(v["entries"].as_array().unwrap().len(), 1);
}

#[test]
fn help_documents_cli_flag_and_version_flag_works() {
    let help = run(&["--help"]);
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("--cli"), "help must mention --cli: {text}");

    let version = run(&["--version"]);
    assert!(version.status.success());
    let text = String::from_utf8(version.stdout).unwrap();
    assert!(
        text.contains(env!("CARGO_PKG_VERSION")),
        "unexpected version: {text}"
    );
}

#[test]
fn tree_report_shows_nested_files_and_respects_depth() {
    let dir = fixture_dir();
    let root = dir.path().as_os_str();

    let out = run(&[
        root,
        OsStr::new("--tree"),
        OsStr::new("--depth"),
        OsStr::new("3"),
        OsStr::new("--no-color"),
        OsStr::new("-n"),
        OsStr::new("20"),
    ]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("alpha/"));
    assert!(
        text.contains("deep.bin"),
        "deep file must be shown at depth 3: {text}"
    );
    assert!(text.contains('└'));

    let shallow = run(&[
        root,
        OsStr::new("--tree"),
        OsStr::new("--depth"),
        OsStr::new("1"),
        OsStr::new("--no-color"),
        OsStr::new("-n"),
        OsStr::new("20"),
    ]);
    let shallow_text = String::from_utf8(shallow.stdout).unwrap();
    assert!(
        !shallow_text.contains("deep.bin"),
        "depth 1 must not descend into alpha"
    );
}

#[test]
fn json_report_respects_top_depth_sort_and_hidden_flags() {
    let dir = fixture_dir();

    let v = json_of(dir.path(), &["-n", "20", "-d", "1"]);
    let names = entry_names(&v);
    assert_eq!(
        names[0], "alpha",
        "largest subtree must be first: {names:?}"
    );
    assert_eq!(v["entries"].as_array().unwrap().len(), 4);
    for e in v["entries"].as_array().unwrap() {
        assert!(
            e.get("children").is_none(),
            "depth 1 entries must not have children"
        );
        assert!(e["size_bytes"].is_u64() && e["path"].is_string());
    }
    assert_eq!(v["summary"]["files"], 5);

    let deep = json_of(dir.path(), &["-n", "20", "-d", "2"]);
    let alpha = &deep["entries"].as_array().unwrap()[0];
    let alpha_children = alpha["children"]
        .as_array()
        .expect("alpha children at depth 2");
    assert!(alpha_children.iter().any(|c| c["name"] == "big.bin"));

    let top1 = json_of(dir.path(), &["-n", "1"]);
    assert_eq!(top1["entries"].as_array().unwrap().len(), 1);

    let by_name = json_of(dir.path(), &["-s", "name", "-n", "20"]);
    assert_eq!(
        entry_names(&by_name),
        vec![".hdir", "alpha", "beta", "top.txt"]
    );

    let by_files = json_of(dir.path(), &["-s", "files", "-n", "20"]);
    let counts: Vec<u64> = by_files["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["files"].as_u64().unwrap())
        .collect();
    for w in counts.windows(2) {
        assert!(
            w[0] >= w[1],
            "files count must be non-increasing: {counts:?}"
        );
    }
}

#[test]
fn exclude_hidden_skips_dot_directories_during_scan() {
    let dir = fixture_dir();
    let v = json_of(dir.path(), &["--exclude-hidden", "-n", "20"]);
    assert_eq!(v["summary"]["files"], 4);
    assert!(!entry_names(&v).contains(&".hdir".to_string()));
}

#[test]
fn invalid_paths_exit_with_clear_errors() {
    let dir = fixture_dir();
    let missing = dir.path().join("does-not-exist");
    let out = run(&[OsStr::new("--cli"), missing.as_os_str()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not exist"));

    let file = dir.path().join("top.txt");
    let out_file = run(&[OsStr::new("--cli"), file.as_os_str()]);
    assert_eq!(out_file.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out_file.stderr).contains("not a directory"));
}

#[test]
fn disks_command_outputs_table_and_valid_json() {
    let table = run_with_gui_env(&[OsStr::new("disks")], true);
    assert!(table.status.success());
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(text.contains("TOTAL") && text.contains("MOUNT"));

    let json_out = run_with_gui_env(&[OsStr::new("disks"), OsStr::new("--json")], true);
    assert!(json_out.status.success());
    let v: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let arr = v.as_array().expect("disks --json must return array");
    assert!(!arr.is_empty(), "at least one volume must be mounted");
    assert!(
        arr.iter()
            .all(|d| d["total_bytes"].as_u64().unwrap_or(0) > 0)
    );
}
