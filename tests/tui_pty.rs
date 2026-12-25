//! End-to-end functional tests for the interactive TUI running inside a real pseudo-terminal
//! (ConPTY on Windows, PTY on Unix), sending real key bytes and reading the rendered screen via vt100.

use std::fs;
use std::io::Write;
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tempfile::TempDir;

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

struct TuiSession {
    _master: Box<dyn MasterPty + Send>,
    writer: SharedWriter,
    child: Box<dyn Child + Send + Sync>,
    parser: Arc<Mutex<vt100::Parser>>,
    raw: Arc<Mutex<Vec<u8>>>,
    exited: bool,
}

impl TuiSession {
    fn spawn(dir: &Path) -> Self {
        Self::spawn_with_args(dir, &[])
    }

    fn spawn_with_args(dir: &Path, extra: &[&str]) -> Self {
        Self::spawn_inner(dir, extra, true, true)
    }

    fn spawn_auto_no_gui(dir: &Path) -> Self {
        Self::spawn_inner(dir, &[], false, false)
    }

    fn spawn_default_with_gui_env(dir: &Path) -> Self {
        Self::spawn_inner(dir, &[], false, true)
    }

    fn spawn_inner(dir: &Path, extra: &[&str], force_cli: bool, gui_env: bool) -> Self {
        let rows: u16 = 32;
        let cols: u16 = 100;
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty failed");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_filegram-cli"));
        if force_cli {
            cmd.arg("--cli");
        }
        if gui_env {
            cmd.env("DISPLAY", ":99");
            cmd.env("WAYLAND_DISPLAY", "wayland-test");
        } else {
            cmd.env_remove("DISPLAY");
            cmd.env_remove("WAYLAND_DISPLAY");
        }
        cmd.arg(dir.as_os_str());
        for a in extra {
            cmd.arg(a);
        }
        cmd.cwd(dir);

        let child = pair.slave.spawn_command(cmd).expect("spawn TUI failed");
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .expect("clone PTY reader failed");
        let writer: SharedWriter = Arc::new(Mutex::new(
            pair.master.take_writer().expect("take PTY writer failed"),
        ));
        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            0,
        )));
        let parser_bg = Arc::clone(&parser);
        let raw: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let raw_bg = Arc::clone(&raw);
        let writer_bg = Arc::clone(&writer);

        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut carry: Vec<u8> = Vec::new();
            loop {
                match std::io::Read::read(&mut reader, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut queries = 0usize;
                        let (row, col) = {
                            let mut p = parser_bg.lock().unwrap();
                            p.process(&buf[..n]);
                            p.screen().cursor_position()
                        };
                        let mut combined = carry.clone();
                        combined.extend_from_slice(&buf[..n]);
                        if combined.windows(4).any(|w| w == b"\x1b[6n") {
                            queries = combined.windows(4).filter(|w| *w == b"\x1b[6n").count();
                        }
                        carry = combined[combined.len().saturating_sub(3)..].to_vec();
                        raw_bg.lock().unwrap().extend_from_slice(&buf[..n]);
                        if queries > 0 {
                            let reply = format!("\x1b[{};{}R", row + 1, col + 1);
                            let mut w = writer_bg.lock().unwrap();
                            for _ in 0..queries {
                                let _ = w.write_all(reply.as_bytes());
                            }
                            let _ = w.flush();
                        }
                    }
                }
            }
        });

        Self {
            _master: pair.master,
            writer,
            child,
            parser,
            raw,
            exited: false,
        }
    }

    fn screen(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    fn send(&mut self, bytes: &[u8]) {
        let mut w = self.writer.lock().unwrap();
        w.write_all(bytes).expect("write to PTY failed");
        w.flush().expect("flush PTY writer failed");
    }

    fn wait_for<F: Fn(&str) -> bool>(&mut self, description: &str, predicate: F) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = self.screen();
            if predicate(&text) {
                return text;
            }
            if Instant::now() >= deadline {
                let raw = self.raw.lock().unwrap();
                let status = self.child.try_wait().ok().flatten();
                panic!(
                    "timed out waiting for {description}. Child status: {status:?}. Raw bytes ({}): {:?}\nLast screen:\n{text}",
                    raw.len(),
                    String::from_utf8_lossy(&raw)
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_until_exits(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.exited = true;
                    assert!(
                        status.success(),
                        "TUI exited with non-zero status: {status}"
                    );
                    return;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => {
                    let _ = self.child.kill();
                    panic!("TUI did not exit within timeout");
                }
            }
        }
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
    }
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
fn enter_on_parent_row_goes_up_and_restores_cursor_on_exited_dir() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn(dir.path());

    tui.wait_for("initial list with alpha/ selected", |s| {
        s.contains("▶ alpha/") && s.contains("beta/")
    });

    // Enter alpha/
    tui.send(b"\r");
    tui.wait_for("inside alpha/ showing its files and ../ row", |s| {
        s.contains("parent directory") && s.contains("big.bin") && s.contains("inner/")
    });

    // Move cursor onto the ../ row (g selects first row) and press Enter.
    tui.send(b"g");
    tui.wait_for("cursor on ../ row", |s| s.contains("▶ ../"));

    tui.send(b"\r");
    tui.wait_for("back at root with alpha/ selected again", |s| {
        !s.contains("parent directory") && s.contains("▶ alpha/") && s.contains("beta/")
    });

    // Quit cleanly.
    tui.send(b"q");
    tui.wait_until_exits();
}

#[test]
fn go_up_via_backspace_left_and_u_keys_work_end_to_end() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn(dir.path());
    tui.wait_for("initial list", |s| s.contains("▶ alpha/"));

    for key_bytes in [&b"\x08"[..], b"\x1b[D", b"u"] {
        // Move cursor to beta/ (root items: alpha/, beta/, .hdir/, top.txt).
        tui.send(b"g");
        std::thread::sleep(Duration::from_millis(100));
        tui.send(b"j");
        tui.wait_for("cursor on beta/", |s| s.contains("▶ beta/"));
        tui.send(b"\r");
        tui.wait_for("inside beta/ showing b1.bin", |s| {
            s.contains("b1.bin") && s.contains("parent directory")
        });

        tui.send(key_bytes);
        tui.wait_for("returned to root on beta/ via go-up key", |s| {
            !s.contains("parent directory") && s.contains("▶ beta/") && !s.contains("▶ alpha/")
        });
    }

    tui.send(b"q");
    tui.wait_until_exits();
}

#[test]
fn hidden_toggle_sort_and_esc_quit_work_in_real_terminal() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn(dir.path());
    tui.wait_for("initial list with hidden dir", |s| {
        s.contains(".hdir/") && s.contains("sort: size")
    });

    // '.' hides dot-files.
    tui.send(b".");
    tui.wait_for("hidden entries hidden", |s| {
        s.contains("hidden: hidden") && !s.contains(".hdir/")
    });

    // '.' shows them again.
    tui.send(b".");
    tui.wait_for("hidden entries shown again", |s| s.contains(".hdir/"));

    // 's' switches sort to name.
    tui.send(b"s");
    tui.wait_for("sorted by name", |s| s.contains("sort: name"));

    // Esc quits cleanly.
    tui.send(b"\x1b");
    tui.wait_until_exits();
}

#[test]
fn exclude_hidden_flag_affects_initial_tui_view() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn_with_args(dir.path(), &["--exclude-hidden"]);
    tui.wait_for("initial TUI without hidden dirs", |s| {
        s.contains("alpha/") && !s.contains(".hdir/")
    });
    tui.send(b"q");
    tui.wait_until_exits();
}

#[test]
fn tab_switches_list_to_bricks_view_and_navigates() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn(dir.path());

    tui.wait_for("initial list view", |s| {
        s.contains("Contents (list)") && s.contains("▶ alpha/")
    });

    tui.send(b"\t");
    tui.wait_for("bricks treemap view", |s| {
        s.contains("Bricks — sort: size")
            && s.contains('╭')
            && s.contains("alpha/")
            && !s.contains("Contents (list)")
    });

    // Selected brick is alpha (largest dir); Enter opens it and renders inner file bricks.
    tui.send(b"\r");
    tui.wait_for("inside alpha/ bricks view", |s| {
        s.contains("Bricks — sort: size")
            && s.contains("big.bin")
            && !s.contains("parent directory")
    });

    // Backspace returns to root in bricks mode.
    tui.send(b"\x08");
    tui.wait_for("back at root in bricks mode", |s| {
        s.contains("Bricks — sort: size") && s.contains("beta/") && !s.contains("parent directory")
    });

    // Tab switches back to list mode.
    tui.send(b"\t");
    tui.wait_for("back to list view", |s| {
        s.contains("Contents (list)") && s.contains("▶ alpha/")
    });

    tui.send(b"q");
    tui.wait_until_exits();
}

#[test]
fn auto_opens_tui_when_no_gui_shell_and_no_cli_flag() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn_auto_no_gui(dir.path());
    tui.wait_for("auto TUI in headless environment", |s| {
        s.contains("Contents (list)") && s.contains("▶ alpha/")
    });
    tui.send(b"q");
    tui.wait_until_exits();
}


#[test]
fn standalone_opens_tui_with_gui_display_even_without_cli_flag() {
    let dir = fixture_dir();
    let mut tui = TuiSession::spawn_default_with_gui_env(dir.path());
    tui.wait_for("standalone TUI even with DISPLAY set and no --cli", |s| {
        s.contains("Contents (list)") && s.contains("▶ alpha/")
    });
    tui.send(b"q");
    tui.wait_until_exits();
}
