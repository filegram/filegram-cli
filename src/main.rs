mod bricks;
mod disk;
mod format;
mod fs_tree;
mod report;
mod scanner;
mod treemap;
mod tui;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use report::{ReportOptions, SortMode, bar_string, render_json, render_report};
use scanner::ScanOptions;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSort {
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
enum Commands {
    /// List mounted volumes and their capacity/usage
    Disks {
        /// Output JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Parser, Debug)]
#[command(name = "filegram-cli", version, about = "Filegram disk space analyzer for terminals", long_about = None)]
struct Cli {
    /// Subcommand to run (omit to scan a directory)
    #[command(subcommand)]
    command: Option<Commands>,

    /// Directory to scan (defaults to the current directory; TUI opens when stdout is a terminal)
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Print a one-off report instead of launching the interactive TUI
    #[arg(long)]
    no_tui: bool,

    /// Output JSON (implies --no-tui)
    #[arg(long)]
    json: bool,

    /// Print a recursive tree of directories and files (implies --no-tui)
    #[arg(long)]
    tree: bool,

    /// Maximum depth of children included in report/JSON (table default: all direct entries; tree default: 3)
    #[arg(short = 'd', long)]
    depth: Option<usize>,

    /// Maximum number of entries shown per directory in reports
    #[arg(short = 'n', long, default_value_t = 30)]
    top: usize,

    /// Sort order
    #[arg(short = 's', long, value_enum, default_value_t = CliSort::Size)]
    sort: CliSort,

    /// Skip dot-files and dot-directories such as .git or .cache
    #[arg(long)]
    exclude_hidden: bool,

    /// Disable ANSI colors in text reports
    #[arg(long)]
    no_color: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Some(Commands::Disks { json }) = &cli.command {
        return run_disks(*json);
    }

    let root = match std::path::absolute(&cli.path) {
        Ok(p) => p,
        Err(err) => {
            eprintln!(
                "filegram-cli: cannot resolve '{}': {err}",
                cli.path.display()
            );
            return ExitCode::from(1);
        }
    };
    if !root.exists() {
        eprintln!("filegram-cli: path '{}' does not exist", root.display());
        return ExitCode::from(1);
    }
    if !root.is_dir() {
        eprintln!("filegram-cli: '{}' is not a directory", root.display());
        return ExitCode::from(2);
    }

    let stdout_tty = io::stdout().is_terminal();
    let stderr_tty = io::stderr().is_terminal();
    let interactive = !cli.no_tui && !cli.json && !cli.tree && cli.depth.is_none() && stdout_tty;

    if interactive {
        let opts = ScanOptions {
            skip_hidden: cli.exclude_hidden,
        };
        if let Err(err) = tui::run_tui(root, opts, cli.sort.into(), !cli.exclude_hidden) {
            eprintln!("filegram-cli: TUI error: {err}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let tree = scanner::scan_blocking(
        &root,
        &cancel,
        &ScanOptions {
            skip_hidden: cli.exclude_hidden,
        },
        |files, current| {
            if stderr_tty {
                let text = format!("Scanning… {files} files  {}", current.display());
                let short: String = text.chars().take(100).collect();
                let mut err = io::stderr().lock();
                let _ = write!(err, "\r{short:<100}\r");
                let _ = err.flush();
            }
        },
    );
    if stderr_tty {
        let _ = write!(io::stderr(), "\x1b[2K\r");
        let _ = io::stderr().flush();
    }
    let elapsed_ms = start.elapsed().as_millis();

    let opts = ReportOptions {
        top: cli.top.max(1),
        depth: cli.depth,
        tree: cli.tree,
        sort: cli.sort.into(),
        show_hidden: !cli.exclude_hidden,
        color: stdout_tty && !cli.no_color && std::env::var_os("NO_COLOR").is_none(),
    };

    if cli.json {
        println!("{}", render_json(&tree, &opts, elapsed_ms, false));
    } else {
        let width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(100);
        print!("{}", render_report(&tree, &opts, elapsed_ms, false, width));
    }
    ExitCode::SUCCESS
}

fn run_disks(as_json: bool) -> ExitCode {
    let entries: Vec<_> = disk::mounted_roots()
        .into_iter()
        .map(|path| {
            let usage = disk::usage(&path);
            (path, usage)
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
                    "used_percent": (u.fraction() * 1000.0).round() / 10.0,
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
                format::human_size(u.total),
                format::human_size(u.used),
                format::human_size(u.free()),
                u.fraction() * 100.0,
                bar_string(u.fraction(), 24),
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
