# filegram-cli

Terminal version of [Filegram](https://github.com/filegram/filegram-desktop) — a fast, parallel disk space analyzer written in Rust. Includes an interactive `ncdu`-style TUI for terminals and scriptable table, tree and JSON outputs.

The parallel scanner, filesystem tree arena and size formatting are adapted from `filegram/filegram-desktop` (MIT), with the `iced` GUI dependency replaced by `ratatui` + `crossterm`.

## Build

Requires Rust 1.88+ (edition 2024):

```sh
cargo build --release
# Binary: target/release/filegram-cli (filegram-cli.exe on Windows)
```

On Windows the MSVC CRT is statically linked via `.cargo/config.toml`.

## Usage

Running `filegram-cli` in an interactive terminal opens the TUI; piping output or passing report flags prints a one-off report instead.

```sh
# Interactive TUI for current directory
filegram-cli

# Interactive TUI for a specific directory
filegram-cli /path/to/dir

# One-off summary table (top 30 entries, sorted by size)
filegram-cli --no-tui /path/to/dir
filegram-cli /path/to/dir | cat

# Recursive tree (default depth 3, override with --depth)
filegram-cli --tree --depth 2 -n 10 /path/to/dir

# JSON output for scripts
filegram-cli --json --depth 2 /path/to/dir

# Sort by name or file count; skip dot-files such as .git
filegram-cli --sort name --exclude-hidden

# List mounted volumes and free space
filegram-cli disks
filegram-cli disks --json
```

### Options

| Flag | Description |
|------|-------------|
| `-n, --top <N>` | Maximum entries shown per directory in reports (default: 30) |
| `-d, --depth <N>` | Maximum child depth in report/JSON (implies non-TUI) |
| `--tree` | Hierarchical tree report (implies non-TUI) |
| `--json` | JSON report (implies non-TUI) |
| `--no-tui` | One-off text table instead of TUI |
| `-s, --sort <size\|name\|files>` | Sort order (default: `size`) |
| `--exclude-hidden` | Skip dot-files and dot-directories during scan |
| `--no-color` | Disable ANSI colors in text reports |

### TUI view modes

Press `Tab` to switch between two views (the selected item is preserved):

1. **List** (default): rows with size, share bar and file counts, plus a `../` parent row.
2. **Bricks**: interactive treemap matching Filegram desktop — same strip layout and sqrt weighting, amber folders and teal files with rounded borders and name/size captions. There is no `../` row in Bricks mode: use `Backspace`/`u` to go up and arrow keys to move spatially between bricks.

### TUI keys

| Key | Action |
|-----|--------|
| `Tab` | Switch view mode: list ↔ bricks |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `g`/`G` | Move selection (arrow keys move spatially between bricks in Bricks mode) |
| `Enter` (or `→`/`l` in List mode) | Open selected directory (or `../` in List mode) |
| `←`, `Backspace`, `u` (List) / `Backspace`, `u` (Bricks) | Go to parent directory |
| `s` | Cycle sort: size → name → files |
| `.` | Toggle hidden dot-files in view |
| `r` | Rescan current directory |
| `o` | Reveal selected item in OS file manager |
| `q`, `Esc`, `Ctrl+C` | Quit |

## Notes

- Directory sizes include a nominal 4096-byte directory entry size (matching Filegram desktop) plus file sizes in the subtree.
- Symlinks and non-regular files are skipped; on Unix duplicate directories (by device + inode) are skipped to avoid double-counting firmlinks.
- Scans run on a dedicated oversubscribed Rayon pool (4 threads per logical core) for parallel I/O.

## Tests

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

- Unit tests cover tree aggregation, parallel scanner, formatting, JSON/table reports and the TUI `handle_key` handler.
- `tests/cli.rs` runs the compiled binary end-to-end against temporary directory fixtures (table, tree, JSON, sorting, hidden filtering, error exit codes, `disks`).
- `tests/tui_pty.rs` runs the real TUI inside a pseudo-terminal (`portable-pty` + `vt100`) and sends actual key sequences (`Enter` on `../`, `Backspace`/`Left`/`u`, `.`, `s`, `Esc`, `q`) to verify navigation and clean exit.

## License

MIT — same license as Filegram; see `LICENSE`.
