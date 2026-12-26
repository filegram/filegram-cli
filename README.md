# filegram-cli

Standalone **terminal-only** build of [Filegram](https://github.com/filegram/filegram-desktop) — a fast, parallel disk space analyzer written in Rust. No GUI toolkit, no `iced`/`wgpu` — a small stripped binary (~4.5 MB vs ~22 MB for the full desktop binary) and a fast build, for machines and containers that only need the terminal interface.

Includes:

- interactive `ncdu`-style **TUI** with two views (**List** and **Bricks** treemap);
- scriptable **table, tree and JSON reports** and a **`disks`** volume listing;
- an **MCP server** (`--mcp`) over stdio for AI agents and headless functional tests.

The terminal and MCP source files are **synchronized directly from `filegram/filegram-desktop`** — they are not independently forked or reimplemented (see [Keeping in sync with filegram-desktop](#keeping-in-sync-with-filegram-desktop)).

## Build

Requires Rust 1.88+ (edition 2024):

```sh
cargo build --release
# Binary: target/release/filegram-cli (filegram-cli.exe on Windows)
```

On Windows the MSVC CRT is statically linked via `.cargo/config.toml`, and the executable uses the normal console subsystem.

## Usage

Running `filegram-cli` in an interactive terminal opens the TUI — **even when run inside a desktop session** with `DISPLAY`/`WAYLAND_DISPLAY` set (unlike the full `filegram` binary, which opens a window unless `--cli` is passed). When stdin/stdout are not terminals (pipes, scripts), it prints a one-off report automatically.

```sh
# Interactive TUI for current directory (or any directory passed)
filegram-cli
filegram-cli /path/to/dir

# --cli is accepted too (same terminal mode as in the full binary)
filegram-cli --cli /path/to/dir

# One-off summary table (top 30 entries, sorted by size)
filegram-cli --no-tui /path/to/dir
filegram-cli /path/to/dir | cat

# Recursive tree and JSON output
filegram-cli --tree --depth 2 -n 10 /path/to/dir
filegram-cli --json --depth 2 /path/to/dir

# Sort order, hidden files, colors
filegram-cli --sort name --exclude-hidden --no-color

# Mounted volumes and free space
filegram-cli disks
filegram-cli disks --json
```

### Options

| Flag | Description |
|------|-------------|
| `--cli` | Terminal mode (accepted for parity with the full `filegram` binary; standalone is always terminal) |
| `--mcp` | Run the MCP stdio server (JSON-RPC 2.0 on stdin/stdout) for AI agents |
| `-n, --top <N>` | Maximum entries shown per directory in reports (default: 30) |
| `-d, --depth <N>` | Maximum child depth in report/JSON (implies non-TUI) |
| `--tree` | Hierarchical tree report (implies non-TUI) |
| `--json` | JSON report (implies non-TUI) |
| `--no-tui` | One-off text table instead of TUI |
| `-s, --sort <size\|name\|files>` | Sort order (default: `size`) |
| `--exclude-hidden` | Skip dot-files and dot-directories during scan |
| `--no-color` | Disable ANSI colors in text reports |

Exit codes: `0` success, `1` missing path / I/O error, `2` not a directory or invalid flags.

### TUI keys

Press `Tab` to switch between **List** and **Bricks** views (selection is preserved):

| Key | Action |
|-----|--------|
| `Tab` | Switch view mode: list ↔ bricks |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `g`/`G` | Move selection (spatial movement between bricks in Bricks view) |
| `Enter` (or `→`/`l` in List) | Open selected directory (or `../` in List) |
| `←`, `Backspace`, `Ctrl+H`, `u` | Go to parent directory (`Ctrl+H` also covers terminals sending `0x08` for Backspace) |
| `s` | Cycle sort: size → name → files |
| `.` | Toggle hidden dot-files in view |
| `r` | Rescan current directory |
| `o` | Reveal selected item in OS file manager |
| `q`, `Esc`, `Ctrl+C` | Quit |

## MCP server (`filegram-cli --mcp`)

[![Filegram CLI MCP server – quality and maintenance score on Glama](https://glama.ai/mcp/servers/filegram/filegram-cli/badges/score.svg)](https://glama.ai/mcp/servers/filegram/filegram-cli)

Prebuilt binaries are published on [GitHub Releases](https://github.com/filegram/filegram-cli/releases).
The MCP server is listed on the **Official MCP Registry** as **`io.github.filegram/filegram-cli`** (distributed
as a cross-platform `filegram-cli-<version>.mcpb` bundle attached to each GitHub Release) and on
[Glama](https://glama.ai/mcp/servers/filegram/filegram-cli).

`filegram-cli` embeds the exact same MCP stdio server as `filegram --mcp` in `filegram-desktop`:

```json
{
  "mcpServers": {
    "filegram": {
      "command": "filegram-cli",
      "args": ["--mcp"]
    }
  }
}
```

It speaks newline-delimited JSON-RPC 2.0 over stdio, never opens a window, and sends no telemetry or update requests. Exposes **8 tools**: `scan`, `rescan`, `bricks` (with optional treemap `layout` rectangles and pagination), `largest_files`, `disks`, `open` (`dry_run` supported), `trash` (preview by default, `confirm: true` to trash) and `settings`. For full tool parameters, JSON-RPC wire examples and a Python functional-test script see [`docs/cli-and-mcp.md` in `filegram-desktop`](https://github.com/filegram/filegram-desktop/blob/master/docs/cli-and-mcp.md).

## Keeping in sync with `filegram-desktop`

`filegram/filegram-desktop` is the **single source of truth** for shared code. Do not edit synced files directly in this repository — CI rejects drift.

### Synced files (managed by `scripts/sync-from-desktop.py`)

Copied **byte-identically** from upstream:

- `src/disk.rs`, `src/format.rs`, `src/fs_tree.rs`, `src/treemap.rs`, `src/scanner.rs`, `src/i18n.rs`
- `src/cli/mod.rs`, `src/cli/report.rs`, `src/cli/bricks.rs`, `src/cli/tui.rs`

Copied with a checked one-line import rewrite (`use iced::theme::Mode;` → `use crate::settings_mode::Mode;` with exact occurrence count asserted):

- `src/settings.rs`, `src/mcp.rs`

The pinned upstream commit SHA is recorded in [`.desktop-rev`](.desktop-rev).

### Files owned locally by `filegram-cli` (not synced)

- `src/main.rs` — thin standalone entry: TUI-first on tty, MCP when `--mcp`, report otherwise.
- `src/trashing.rs` — wraps `trash` crate directly without the desktop custom portal wrapper.
- `src/settings_mode.rs` — tiny iced-free `Mode` enum mirror (`Light`/`Dark`/`None`).
- `Cargo.toml`, `tests/*.rs`, workflows.

### How synchronization runs

1. **Guard against drift** — CI (`ci.yml` → `sync-check` job) runs on every push/PR:

   ```sh
   python3 scripts/sync-from-desktop.py --check
   ```

   It downloads the exact pinned commit tarball from GitHub, applies the same rules and verifies the 12 files match byte-for-byte.

2. **Automatic updates** — `.github/workflows/sync-desktop.yml` runs daily (04:17 UTC) and on manual `workflow_dispatch`. It syncs from `filegram-desktop` `master` (or a chosen ref), updates `.desktop-rev`, runs `cargo test` and `cargo clippy` locally in the job, and only then opens or updates a pull request on branch `sync/filegram-desktop`.

3. **Manual sync** from your machine:

   ```sh
   # Sync latest upstream master (downloads archive)
   python3 scripts/sync-from-desktop.py --ref master

   # Sync a specific commit from a local checkout (uses git show, ignores dirty tree)
   python3 scripts/sync-from-desktop.py --desktop-dir /path/to/filegram-desktop --sha <commit>
   ```

If upstream changes the `Mode` import line, the script **fails loudly** with the expected vs found count instead of producing a half-migrated file; update `PATCHED_FILES` in the script deliberately.

## Notes on scanning

- Directory sizes include a nominal **4096-byte** directory entry size per directory (matching Filegram desktop).
- Symlinks and non-regular files are skipped; on Unix duplicate directories (device + inode) are deduplicated.
- Scans run on a dedicated oversubscribed Rayon pool (4 threads per logical core) for parallel I/O.

## Tests

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

- Unit tests are in the synced modules (`fs_tree`, `scanner`, `treemap`, `disk`, `format`, `i18n`, `settings`, `cli/*`, `mcp`).
- `tests/cli.rs` runs the compiled binary end-to-end against temporary directory fixtures (table, tree, JSON, sorting, hidden filtering, error exit codes, `disks`).
- `tests/tui_pty.rs` runs the real TUI inside a pseudo-terminal and sends key sequences (navigation, hidden toggle, sort, Esc/q, forced `--cli` with GUI display, default TUI with GUI display, auto TUI without GUI display).
- `tests/mcp.rs` drives `filegram-cli --mcp` over stdio across all 8 tools and error paths with a fake `DISPLAY` set.

## License

MIT — same license as Filegram; see `LICENSE`.
