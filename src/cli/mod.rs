mod bricks;
pub mod report;
mod tui;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use crate::scanner::ScanOptions;
use report::{ReportOptions, SortMode, bar_string, render_json, render_report};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliSort {
    Size,
    Name,
    Files,
}

impl From<CliSort> for SortMode {
    fn from(value: CliSort) -> Self {
        match value {
            CliSort::Size => SortMode::Size,
            CliSort::Name => SortMode::Name,
            CliSort::Files => SortMode::Files,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List mounted volumes and their capacity/usage
    Disks {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Parser, Debug)]
#[command(
    name = "filegram",
    version,
    about = "Filegram disk space analyzer (GUI on desktop, terminal without a graphical shell or with --cli)",
    long_about = None
)]
pub struct Cli {
    /// Subcommand to run (omit to scan a directory)
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Force terminal mode (interactive TUI on a tty, report otherwise) even when a GUI shell exists
    #[arg(long)]
    pub cli: bool,

    /// Run as a Model Context Protocol (MCP) stdio server for AI agents (JSON-RPC on stdin/stdout)
    #[arg(long)]
    pub mcp: bool,

    /// Directory to scan (defaults to the current directory in terminal mode)
    pub path: Option<PathBuf>,

    /// Print a one-off report instead of launching the interactive TUI
    #[arg(long)]
    pub no_tui: bool,

    /// Output JSON (implies terminal report mode)
    #[arg(long)]
    pub json: bool,

    /// Print a recursive tree of directories and files (implies terminal report mode)
    #[arg(long)]
    pub tree: bool,

    /// Maximum depth of children included in report/JSON (table default: all direct entries; tree default: 3)
    #[arg(short = 'd', long)]
    pub depth: Option<usize>,

    /// Maximum number of entries shown per directory in reports
    #[arg(short = 'n', long, default_value_t = 30)]
    pub top: usize,

    /// Sort order
    #[arg(short = 's', long, value_enum, default_value_t = CliSort::Size)]
    pub sort: CliSort,

    /// Skip dot-files and dot-directories such as .git or .cache
    #[arg(long)]
    pub exclude_hidden: bool,

    /// Disable ANSI colors in text reports
    #[arg(long)]
    pub no_color: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Gui,
    Cli,
}

pub fn cli_options_requested(cli: &Cli) -> bool {
    cli.no_tui
        || cli.json
        || cli.tree
        || cli.depth.is_some()
        || cli.command.is_some()
        || cli.exclude_hidden
        || cli.no_color
        || cli.top != 30
        || !matches!(cli.sort, CliSort::Size)
}

pub fn select_mode(force_cli: bool, cli_options: bool, gui_shell: bool) -> RunMode {
    if force_cli || cli_options || !gui_shell {
        RunMode::Cli
    } else {
        RunMode::Gui
    }
}

fn non_empty(value: Option<OsString>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

fn unix_gui_available(wayland_display: Option<OsString>, display: Option<OsString>) -> bool {
    non_empty(wayland_display) || non_empty(display)
}

/// Whether a graphical desktop session is available to open a window in.
pub fn gui_shell_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        // Native Cocoa windows do not need X11's DISPLAY.
        std::env::var_os("SSH_TTY").is_none() && std::env::var_os("SSH_CONNECTION").is_none()
    }
    #[cfg(windows)]
    {
        // SSH sessions into Windows land on a non-interactive console session.
        std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        unix_gui_available(
            std::env::var_os("WAYLAND_DISPLAY"),
            std::env::var_os("DISPLAY"),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

pub fn run_cli(cli: Cli) -> ExitCode {
    init_console_for_cli();

    if let Some(Commands::Disks { json }) = &cli.command {
        return run_disks(*json);
    }

    let path = cli.path.clone().unwrap_or_else(|| PathBuf::from("."));
    let root = match std::path::absolute(&path) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("filegram: cannot resolve '{}': {err}", path.display());
            return ExitCode::from(1);
        }
    };
    if !root.exists() {
        eprintln!("filegram: path '{}' does not exist", root.display());
        return ExitCode::from(1);
    }
    if !root.is_dir() {
        eprintln!("filegram: '{}' is not a directory", root.display());
        return ExitCode::from(2);
    }

    let stdout_tty = io::stdout().is_terminal();
    let stdin_tty = io::stdin().is_terminal();
    let stderr_tty = io::stderr().is_terminal();
    let interactive =
        !cli.no_tui && !cli.json && !cli.tree && cli.depth.is_none() && stdout_tty && stdin_tty;

    let opts = ScanOptions {
        skip_hidden: cli.exclude_hidden,
    };

    if interactive {
        if let Err(err) = tui::run_tui(root, opts, cli.sort.into(), !cli.exclude_hidden) {
            eprintln!("filegram: TUI error: {err}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let tree = crate::scanner::scan_blocking(&root, &cancel, &opts, &|files, current| {
        if stderr_tty {
            let text = format!("Scanning… {files} files  {}", current.display());
            let short: String = text.chars().take(100).collect();
            let mut err = io::stderr().lock();
            let _ = write!(err, "\r{short:<100}\r");
            let _ = err.flush();
        }
    });
    if stderr_tty {
        let _ = write!(io::stderr(), "\x1b[2K\r");
        let _ = io::stderr().flush();
    }
    let elapsed_ms = start.elapsed().as_millis();

    let report_opts = ReportOptions {
        top: cli.top.max(1),
        depth: cli.depth,
        tree: cli.tree,
        sort: cli.sort.into(),
        show_hidden: !cli.exclude_hidden,
        color: stdout_tty && !cli.no_color && std::env::var_os("NO_COLOR").is_none(),
    };

    if cli.json {
        println!("{}", render_json(&tree, &report_opts, elapsed_ms, false));
    } else {
        let width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(100);
        print!(
            "{}",
            render_report(&tree, &report_opts, elapsed_ms, false, width)
        );
    }
    ExitCode::SUCCESS
}

fn run_disks(as_json: bool) -> ExitCode {
    let entries: Vec<_> = crate::disk::mounted_roots()
        .into_iter()
        .map(|root| {
            let usage = crate::disk::usage(&root.path);
            (root.path, usage)
        })
        .collect();

    if as_json {
        let arr: Vec<_> = entries
            .iter()
            .map(|(path, u)| match u {
                Some(u) => json!({
                    "path": path.display().to_string(),
                    "total_bytes": u.total,
                    "used_bytes": u.used,
                    "free_bytes": u.free(),
                    "used_percent": (f64::from(u.fraction()) * 1000.0).round() / 10.0,
                }),
                None => json!({ "path": path.display().to_string() }),
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&arr).unwrap_or_else(|_| "[]".into())
        );
        return ExitCode::SUCCESS;
    }

    println!(
        "{:>10}  {:>10}  {:>10}  {:>6}  {:<24}  MOUNT",
        "TOTAL", "USED", "FREE", "%", "BAR"
    );
    for (path, u) in &entries {
        if let Some(u) = u {
            println!(
                "{:>10}  {:>10}  {:>10}  {:>5.1}%  {:<24}  {}",
                crate::format::human_size(u.total),
                crate::format::human_size(u.used),
                crate::format::human_size(u.free()),
                u.fraction() * 100.0,
                bar_string(f64::from(u.fraction()), 24),
                path.display()
            );
        } else {
            println!(
                "{:>10}  {:>10}  {:>10}  {:>6}  {:<24}  {}",
                "?",
                "?",
                "?",
                "-",
                "",
                path.display()
            );
        }
    }
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn init_console_for_cli() {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };

    fn open_console(name: &str, access: u32) -> HANDLE {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        }
    }

    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
        // GUI-subsystem processes launched from Explorer have null std handles; fill those
        // from the parent console without clobbering pipes/files the caller redirected.
        for (id, name, access) in [
            (STD_OUTPUT_HANDLE, "CONOUT$", FILE_GENERIC_WRITE),
            (STD_ERROR_HANDLE, "CONOUT$", FILE_GENERIC_WRITE),
            (STD_INPUT_HANDLE, "CONIN$", FILE_GENERIC_READ),
        ] {
            let current = GetStdHandle(id);
            if current.is_null() || current == INVALID_HANDLE_VALUE {
                let handle = open_console(name, access);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetStdHandle(id, handle);
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn init_console_for_cli() {}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn explicit_cli_flag_wins_over_gui_shell() {
        assert_eq!(select_mode(true, false, true), RunMode::Cli);
    }

    #[test]
    fn missing_gui_shell_selects_cli() {
        assert_eq!(select_mode(false, false, false), RunMode::Cli);
    }

    #[test]
    fn gui_shell_without_flags_selects_gui() {
        assert_eq!(select_mode(false, false, true), RunMode::Gui);
    }

    #[test]
    fn report_flags_select_cli_even_with_gui_shell() {
        assert_eq!(select_mode(false, true, true), RunMode::Cli);
    }

    #[test]
    fn unix_gui_requires_nonempty_wayland_or_display() {
        assert!(unix_gui_available(Some(":1".into()), None));
        assert!(unix_gui_available(None, Some(":0".into())));
        assert!(!unix_gui_available(None, None));
        assert!(!unix_gui_available(Some("".into()), Some("".into())));
    }

    #[test]
    fn cli_flag_and_default_path_parse() {
        let cli = Cli::try_parse_from(["filegram", "--cli", "/tmp"]).unwrap();
        assert!(cli.cli);
        assert_eq!(cli.path.as_deref(), Some(std::path::Path::new("/tmp")));
        assert!(!cli_options_requested(&cli));

        let default_cli = Cli::try_parse_from(["filegram"]).unwrap();
        assert!(!default_cli.cli);
        assert!(default_cli.path.is_none());
        assert!(!cli_options_requested(&default_cli));
    }

    #[test]
    fn report_flags_and_disks_imply_cli_options() {
        for args in [
            vec!["filegram", "--json"],
            vec!["filegram", "--tree"],
            vec!["filegram", "--no-tui"],
            vec!["filegram", "--depth", "2"],
            vec!["filegram", "disks"],
            vec!["filegram", "--exclude-hidden"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli_options_requested(&cli), "args: {cli:?}");
        }
    }
}
