// Standalone terminal-only binary. Core modules are synced from filegram/filegram-desktop
// by scripts/sync-from-desktop.py — edit canonical code there, not in synced files here.

#[allow(dead_code)] // shared with desktop GUI helpers that a terminal-only build does not call
mod cli;
mod disk;
mod format;
#[allow(dead_code)] // GUI canvas cache uses FsTree.generation; terminal views do not
mod fs_tree;
#[allow(dead_code)] // localized GUI strings are synced together with the Lang enum
mod i18n;
mod mcp;
#[allow(dead_code)] // GUI iced Stream entry point is kept in the synced scanner
mod scanner;
mod settings;
mod settings_mode;
mod trashing;
mod treemap;

use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches};

fn main() -> ExitCode {
    // Standalone filegram-cli is always a terminal program (TUI on a tty, report otherwise),
    // even when run from a desktop terminal with DISPLAY/WAYLAND_DISPLAY set.
    let matches = cli::Cli::command()
        .name("filegram-cli")
        .about("Filegram disk space analyzer for terminals (TUI, reports and MCP server)")
        .get_matches();
    let args = cli::Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    if args.mcp {
        return mcp::run_stdio();
    }
    cli::run_cli(args)
}
