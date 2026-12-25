//! Parallel filesystem scan. Nodes go into a shared append-only arena; a
//! background thread periodically builds [`FsTree`] snapshots for progressive
//! rendering. Cancellation via `AtomicBool`.

#[cfg(unix)]
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use futures::Stream;
use futures::channel::mpsc;
use rayon::prelude::*;

use crate::fs_tree::{FsTree, ScanNode};

/// Oversubscription factor for the scan pool. Traversal is I/O-bound (workers
/// block in `stat`/`read_dir`), so more threads than cores keeps the disk busy.
const SCAN_THREADS_PER_CORE: usize = 4;

/// Logical cores x [`SCAN_THREADS_PER_CORE`], falling back to the factor itself.
fn scan_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        * SCAN_THREADS_PER_CORE
}

pub const PROGRESS_INTERVAL_MS: u64 = 100;
/// Snapshot interval, paced to the map's spring (settles in ~0.35 s). Much
/// shorter churns the layout: children re-sort by size on every snapshot, so
/// bricks would swap places faster than the eye can follow.
pub const SNAPSHOT_INTERVAL_MS: u64 = 250;

#[derive(Debug, Clone)]
pub enum ScanEvent {
    Progress {
        current: String,
        files: u64,
        /// Directories in flight right now: rises and falls, unlike the monotonic file counter.
        dirs: u64,
    },
    /// Intermediate snapshot. The arena is append-only, so its `NodeId`s stay
    /// valid in later snapshots and the final tree.
    Snapshot(Arc<FsTree>),
    /// Final tree; partial on cancellation.
    Finished(Arc<FsTree>),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOptions {
    pub skip_hidden: bool,
}

impl ScanOptions {
    fn skips(&self, file_name: &std::ffi::OsStr) -> bool {
        self.skip_hidden && file_name.as_encoded_bytes().starts_with(b".")
    }
}

type EventSink = Arc<dyn Fn(ScanEvent) + Send + Sync>;

/// Starts the scan on a background thread, returns a stream of events for `iced::Task::run`.
pub fn start_scan(root: PathBuf, cancel: Arc<AtomicBool>) -> impl Stream<Item = ScanEvent> {
    start_scan_with_options(root, cancel, ScanOptions::default())
}

pub fn start_scan_with_options(
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    opts: ScanOptions,
) -> impl Stream<Item = ScanEvent> {
    let (tx, rx) = mpsc::unbounded();
    let sink: EventSink = Arc::new(move |event| {
        let _ = tx.unbounded_send(event);
    });
    spawn_scan(root, cancel, opts, sink);
    rx
}

/// Background scan over a standard channel, for consumers outside the iced runtime (TUI).
pub fn start_scan_channel(
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    opts: ScanOptions,
) -> std_mpsc::Receiver<ScanEvent> {
    let (tx, rx) = std_mpsc::channel();
    let sink: EventSink = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    spawn_scan(root, cancel, opts, sink);
    rx
}

/// Blocking scan for one-off reports. `on_progress` is called at most every 100 ms.
pub fn scan_blocking(
    root: &Path,
    cancel: &AtomicBool,
    opts: &ScanOptions,
    on_progress: &(dyn Fn(u64, &Path) + Send + Sync),
) -> FsTree {
    let arena = Mutex::new(root_arena(root));
    let progress = Progress {
        sink: ProgressSink::Callback(on_progress),
        files: AtomicU64::new(0),
        active_dirs: AtomicU64::new(0),
        last_sent: Mutex::new(Instant::now()),
    };
    run_pool(root, &arena, cancel, opts, &progress);
    FsTree::from_arena(&arena.lock().unwrap())
}

fn root_arena(root: &Path) -> Vec<ScanNode> {
    let name: Arc<str> = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| root.display().to_string())
        .into();
    vec![ScanNode {
        name,
        path: root.into(),
        size: 0,
        is_dir: true,
        parent: 0,
    }]
}

fn run_pool(
    root: &Path,
    arena: &Mutex<Vec<ScanNode>>,
    cancel: &AtomicBool,
    opts: &ScanOptions,
    progress: &Progress,
) {
    let visited = VisitedDirs::new();
    visited.first_visit(root);
    match rayon::ThreadPoolBuilder::new()
        .num_threads(scan_thread_count())
        .build()
    {
        Ok(pool) => {
            pool.install(|| scan_dir(root, 0, arena, cancel, opts, progress, &visited))
        }
        Err(_) => scan_dir(root, 0, arena, cancel, opts, progress, &visited),
    }
}

fn spawn_scan(root: PathBuf, cancel: Arc<AtomicBool>, opts: ScanOptions, sink: EventSink) {
    let arena = Arc::new(Mutex::new(root_arena(&root)));
    // Condvar so the snapshot thread wakes immediately when the scan finishes,
    // instead of hanging out the rest of the interval.
    let done = Arc::new((Mutex::new(false), Condvar::new()));

    std::thread::spawn({
        let arena = arena.clone();
        let done = done.clone();
        let sink = sink.clone();
        move || {
            let progress = Progress {
                sink: ProgressSink::Channel(sink.clone()),
                files: AtomicU64::new(0),
                active_dirs: AtomicU64::new(0),
                last_sent: Mutex::new(Instant::now()),
            };
            run_pool(&root, &arena, &cancel, &opts, &progress);
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
            let tree = FsTree::from_arena(&arena.lock().unwrap());
            sink(ScanEvent::Finished(Arc::new(tree)));
        }
    });

    // Snapshot thread: take only the new tail under the lock, build the tree outside it.
    std::thread::spawn(move || {
        let mut mirror: Vec<ScanNode> = Vec::new();
        let (done_flag, done_signal) = &*done;
        loop {
            let (finished, _) = done_signal
                .wait_timeout_while(
                    done_flag.lock().unwrap(),
                    Duration::from_millis(SNAPSHOT_INTERVAL_MS),
                    |done| !*done,
                )
                .unwrap();
            if *finished {
                return;
            }
            drop(finished);
            {
                let nodes = arena.lock().unwrap();
                mirror.extend_from_slice(&nodes[mirror.len()..]);
            }
            let tree = FsTree::from_arena(&mirror);
            sink(ScanEvent::Snapshot(Arc::new(tree)));
        }
    });
}

/// Dedups directories by (device, inode). APFS firmlinks (/Users, /Library)
/// look like plain directories but lead into the Data volume, so a scan of "/"
/// would count them twice. Comparing parent/child device isn't enough: /Users
/// legally lives on another volume; only a second path to the same dir is skipped.
struct VisitedDirs {
    #[cfg(unix)]
    seen: Mutex<HashSet<(u64, u64)>>,
}

impl VisitedDirs {
    fn new() -> Self {
        Self {
            #[cfg(unix)]
            seen: Mutex::new(HashSet::new()),
        }
    }

    /// Records the directory; `false` means its (device, inode) was already
    /// seen via another path. Unix-only; other platforms always return `true`.
    fn first_visit(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(meta) = fs::metadata(path) else {
                return true;
            };
            self.seen.lock().unwrap().insert((meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            true
        }
    }
}

/// Atomic file counter; updates reach the UI no more often than
/// [`PROGRESS_INTERVAL_MS`]; `try_lock` keeps workers from waiting on each other.
enum ProgressSink<'a> {
    Channel(EventSink),
    Callback(&'a (dyn Fn(u64, &Path) + Send + Sync)),
}

struct Progress<'a> {
    sink: ProgressSink<'a>,
    files: AtomicU64,
    /// `scan_dir` calls currently in flight; see [`ScanEvent::Progress`].
    active_dirs: AtomicU64,
    last_sent: Mutex<Instant>,
}

impl Progress<'_> {
    fn file_seen(&self, path: &Path) {
        let files = self.files.fetch_add(1, Ordering::Relaxed) + 1;
        let Ok(mut last_sent) = self.last_sent.try_lock() else {
            return;
        };
        if last_sent.elapsed() < Duration::from_millis(PROGRESS_INTERVAL_MS) {
            return;
        }
        *last_sent = Instant::now();
        match &self.sink {
            ProgressSink::Channel(sink) => sink(ScanEvent::Progress {
                current: path.display().to_string(),
                files,
                dirs: self.active_dirs.load(Ordering::Relaxed),
            }),
            ProgressSink::Callback(cb) => cb(files, path),
        }
    }
}

/// Bumps [`Progress::active_dirs`] on construction, drops it on scope exit, so
/// every return path (cancel, read error, completion) balances the increment.
struct ActiveDirGuard<'a>(&'a AtomicU64);

impl<'a> ActiveDirGuard<'a> {
    fn enter(counter: &'a AtomicU64) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for ActiveDirGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Traverses `path`, already in the arena at `dir_index`. Entries are added
/// under a single mutex acquisition, then subfolders traversed in parallel via
/// rayon. Read errors yield an empty branch.
fn scan_dir(
    path: &Path,
    dir_index: usize,
    arena: &Mutex<Vec<ScanNode>>,
    cancel: &AtomicBool,
    opts: &ScanOptions,
    progress: &Progress,
    visited: &VisitedDirs,
) {
    let _active = ActiveDirGuard::enter(&progress.active_dirs);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        // Cancellation mid-enumeration keeps what's collected, skips stat'ing the rest.
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let file_name = entry.file_name();
        if opts.skips(&file_name) {
            continue;
        }
        let Ok(file_type) = entry
            .file_type()
            .or_else(|_| entry.metadata().map(|m| m.file_type()))
        else {
            continue;
        };
        // Only regular files and directories; symlinks/sockets/FIFOs are skipped.
        if file_type.is_symlink() {
            continue;
        }
        let name: Arc<str> = file_name.to_string_lossy().into_owned().into();
        let entry_path = entry.path();
        if file_type.is_dir() {
            if !visited.first_visit(&entry_path) {
                continue;
            }
            dirs.push((name, entry_path));
        } else if file_type.is_file() {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            progress.file_seen(&entry_path);
            files.push(ScanNode {
                name,
                path: entry_path.into(),
                size,
                is_dir: false,
                parent: dir_index,
            });
        }
    }

    let subdirs: Vec<(usize, PathBuf)> = {
        let mut nodes = arena.lock().unwrap();
        nodes.extend(files);
        dirs.into_iter()
            .map(|(name, dir_path)| {
                let id = nodes.len();
                nodes.push(ScanNode {
                    name,
                    path: dir_path.as_path().into(),
                    size: 0,
                    is_dir: true,
                    parent: dir_index,
                });
                (id, dir_path)
            })
            .collect()
    };

    subdirs.into_par_iter().for_each(|(id, dir_path)| {
        scan_dir(&dir_path, id, arena, cancel, opts, progress, visited)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_tree::DIR_ENTRY_SIZE;
    use futures::StreamExt;
    use futures::executor::block_on;
    use std::fs;
    use std::sync::atomic::Ordering;

    fn run_scan(root: PathBuf, canceled: bool) -> Vec<ScanEvent> {
        let cancel = Arc::new(AtomicBool::new(false));
        cancel.store(canceled, Ordering::Relaxed);
        block_on(start_scan(root, cancel).collect::<Vec<_>>())
    }

    #[test]
    fn scans_fixture_tree_with_correct_sizes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.bin"), vec![0u8; 100]).unwrap();
        fs::write(dir.path().join("b.bin"), vec![0u8; 200]).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/c.bin"), vec![0u8; 300]).unwrap();

        let events = run_scan(dir.path().to_path_buf(), false);
        let Some(ScanEvent::Finished(tree)) = events.last() else {
            panic!("expected Finished, got {:?}", events.last());
        };

        let root = tree.node(tree.root);
        assert!(root.is_dir);
        // root = 4096 (itself) + sub (4096 + 300) + 100 + 200
        assert_eq!(root.size, DIR_ENTRY_SIZE * 2 + 600);
        assert_eq!(root.children.len(), 3);
        let names: Vec<&str> = root
            .children
            .iter()
            .map(|&id| tree.node(id).name.as_ref())
            .collect();
        assert_eq!(names, vec!["sub", "b.bin", "a.bin"]);
    }

    #[test]
    fn scan_counts_files_and_dirs_recursively() {
        let dir = tempfile::tempdir().unwrap();
        // root/{a.bin=100, b.bin=200, sub/{c.bin=300, d.bin=50, deep/{e.bin=10}}}
        fs::write(dir.path().join("a.bin"), vec![0u8; 100]).unwrap();
        fs::write(dir.path().join("b.bin"), vec![0u8; 200]).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/c.bin"), vec![0u8; 300]).unwrap();
        fs::write(dir.path().join("sub/d.bin"), vec![0u8; 50]).unwrap();
        fs::create_dir(dir.path().join("sub/deep")).unwrap();
        fs::write(dir.path().join("sub/deep/e.bin"), vec![0u8; 10]).unwrap();

        let events = run_scan(dir.path().to_path_buf(), false);
        let Some(ScanEvent::Finished(tree)) = events.last() else {
            panic!("expected Finished, got {:?}", events.last());
        };

        let files = tree.nodes.iter().filter(|n| !n.is_dir).count();
        let dirs = tree.nodes.iter().filter(|n| n.is_dir).count();
        assert_eq!(files, 5, "a, b, c, d, e");
        assert_eq!(dirs, 3, "root, sub, deep");

        // file bytes (100+200+300+50+10) + one DIR_ENTRY_SIZE per dir (root, sub, deep)
        assert_eq!(tree.node(tree.root).size, 660 + DIR_ENTRY_SIZE * 3);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real.bin"), vec![0u8; 100]).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.bin"), dir.path().join("link"))
            .unwrap();

        let events = run_scan(dir.path().to_path_buf(), false);
        let Some(ScanEvent::Finished(tree)) = events.last() else {
            panic!("expected Finished");
        };
        assert_eq!(tree.node(tree.root).children.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn first_visit_is_false_when_inode_already_seen() {
        let dir = tempfile::tempdir().unwrap();
        let visited = VisitedDirs::new();
        assert!(visited.first_visit(dir.path()));
        assert!(!visited.first_visit(dir.path()));
    }

    /// A real firmlink can't be created in a test, so a second path to the same
    /// inode is simulated by pre-registering the directory in the set.
    #[cfg(unix)]
    #[test]
    fn already_visited_directory_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/c.bin"), vec![0u8; 300]).unwrap();

        let visited = VisitedDirs::new();
        assert!(visited.first_visit(&dir.path().join("sub")));

        let progress = Progress {
            sink: ProgressSink::Callback(&|_, _| {}),
            files: AtomicU64::new(0),
            active_dirs: AtomicU64::new(0),
            last_sent: Mutex::new(Instant::now()),
        };
        let arena = Mutex::new(vec![ScanNode {
            name: "root".into(),
            path: dir.path().into(),
            size: 0,
            is_dir: true,
            parent: 0,
        }]);
        let cancel = AtomicBool::new(false);
        let opts = ScanOptions::default();
        scan_dir(dir.path(), 0, &arena, &cancel, &opts, &progress, &visited);

        let nodes = arena.lock().unwrap();
        assert!(
            nodes.iter().all(|n| n.name.as_ref() != "sub"),
            "duplicate directory must not enter the arena: {nodes:?}"
        );
    }

    #[test]
    fn cancel_yields_partial_tree() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.bin"), vec![0u8; 100]).unwrap();

        let events = run_scan(dir.path().to_path_buf(), true);
        let Some(ScanEvent::Finished(tree)) = events.last() else {
            panic!("expected Finished, got {:?}", events.last());
        };
        let root = tree.node(tree.root);
        assert!(root.children.is_empty());
        assert_eq!(root.size, DIR_ENTRY_SIZE);
    }

    #[test]
    fn scan_blocking_with_skip_hidden_omits_dot_entries() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("visible.bin"), vec![0u8; 100]).unwrap();
        fs::create_dir(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join(".hidden/secret.bin"), vec![0u8; 500]).unwrap();
        fs::write(dir.path().join(".dotfile"), vec![0u8; 50]).unwrap();

        let cancel = AtomicBool::new(false);
        let tree = scan_blocking(
            dir.path(),
            &cancel,
            &ScanOptions { skip_hidden: true },
            &|_, _| {},
        );
        let names: Vec<&str> = tree
            .node(tree.root)
            .children
            .iter()
            .map(|&id| tree.node(id).name.as_ref())
            .collect();
        assert_eq!(names, vec!["visible.bin"]);

        let with_hidden = scan_blocking(dir.path(), &cancel, &ScanOptions::default(), &|_, _| {});
        assert_eq!(with_hidden.node(with_hidden.root).children.len(), 3);
    }
}
