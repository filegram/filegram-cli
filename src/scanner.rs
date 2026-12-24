//! Parallel filesystem scan adapted from filegram-desktop (without iced).
//! Arena indices are stable, so [`NodeId`]s stay valid across snapshots.

#[cfg(unix)]
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::fs_tree::{FsTree, ScanNode};

const SCAN_THREADS_PER_CORE: usize = 4;
pub const PROGRESS_INTERVAL_MS: u64 = 100;
pub const SNAPSHOT_INTERVAL_MS: u64 = 250;

#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOptions {
    pub skip_hidden: bool,
}

impl ScanOptions {
    fn skips(&self, name: &str) -> bool {
        self.skip_hidden && name.starts_with('.')
    }
}

#[derive(Debug)]
pub enum ScanEvent {
    Progress {
        current: PathBuf,
        files: u64,
        dirs: u64,
    },
    Snapshot(Arc<FsTree>),
    Finished(Arc<FsTree>),
}

fn scan_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        * SCAN_THREADS_PER_CORE
}

fn root_name(root: &Path) -> Arc<str> {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| root.display().to_string())
        .into()
}

fn root_arena(root: &Path) -> Vec<ScanNode> {
    vec![ScanNode {
        name: root_name(root),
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
        Ok(pool) => pool.install(|| scan_dir(root, 0, arena, cancel, opts, progress, &visited)),
        Err(_) => scan_dir(root, 0, arena, cancel, opts, progress, &visited),
    }
}

/// Blocking scan for non-interactive output. `on_progress(files, path)` is called at most every 100 ms.
pub fn scan_blocking(
    root: &Path,
    cancel: &AtomicBool,
    opts: &ScanOptions,
    on_progress: impl Fn(u64, &Path) + Send + Sync,
) -> FsTree {
    let arena = Mutex::new(root_arena(root));
    let progress = Progress {
        files: AtomicU64::new(0),
        active_dirs: AtomicU64::new(0),
        last_sent: Mutex::new(Instant::now()),
        sink: ProgressSink::Callback(&on_progress),
    };
    run_pool(root, &arena, cancel, opts, &progress);
    FsTree::from_arena(&arena.lock().unwrap())
}

/// Background scan returning a channel of progress, periodic snapshots and the final tree.
pub fn start_scan(
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    opts: ScanOptions,
) -> mpsc::Receiver<ScanEvent> {
    let (tx, rx) = mpsc::channel();
    let arena = Arc::new(Mutex::new(root_arena(&root)));
    let done = Arc::new((Mutex::new(false), Condvar::new()));

    std::thread::spawn({
        let arena = arena.clone();
        let done = done.clone();
        let tx = tx.clone();
        move || {
            let progress = Progress {
                files: AtomicU64::new(0),
                active_dirs: AtomicU64::new(0),
                last_sent: Mutex::new(Instant::now()),
                sink: ProgressSink::Channel(tx.clone()),
            };
            run_pool(&root, &arena, &cancel, &opts, &progress);
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
            let tree = FsTree::from_arena(&arena.lock().unwrap());
            let _ = tx.send(ScanEvent::Finished(Arc::new(tree)));
        }
    });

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
            if tx
                .send(ScanEvent::Snapshot(Arc::new(FsTree::from_arena(&mirror))))
                .is_err()
            {
                return;
            }
        }
    });

    rx
}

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

enum ProgressSink<'a> {
    Channel(mpsc::Sender<ScanEvent>),
    Callback(&'a (dyn Fn(u64, &Path) + Send + Sync)),
}

struct Progress<'a> {
    files: AtomicU64,
    active_dirs: AtomicU64,
    last_sent: Mutex<Instant>,
    sink: ProgressSink<'a>,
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
            ProgressSink::Channel(tx) => {
                let _ = tx.send(ScanEvent::Progress {
                    current: path.to_path_buf(),
                    files,
                    dirs: self.active_dirs.load(Ordering::Relaxed),
                });
            }
            ProgressSink::Callback(cb) => cb(files, path),
        }
    }
}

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
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let name_os = entry.file_name();
        let name_str = name_os.to_string_lossy();
        if opts.skips(&name_str) {
            continue;
        }
        let Ok(file_type) = entry
            .file_type()
            .or_else(|_| entry.metadata().map(|m| m.file_type()))
        else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let name: Arc<str> = name_str.into_owned().into();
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

    subdirs
        .into_par_iter()
        .for_each(|(id, dir_path)| scan_dir(&dir_path, id, arena, cancel, opts, progress, visited));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_tree::DIR_ENTRY_SIZE;

    #[test]
    fn blocking_scan_sums_nested_sizes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.bin"), vec![0u8; 100]).unwrap();
        fs::write(dir.path().join("b.bin"), vec![0u8; 200]).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/c.bin"), vec![0u8; 300]).unwrap();

        let tree = scan_blocking(
            dir.path(),
            &AtomicBool::new(false),
            &ScanOptions::default(),
            |_, _| {},
        );
        let root = tree.node(tree.root);
        assert_eq!(root.size, DIR_ENTRY_SIZE * 2 + 600);
        assert_eq!(root.files, 3);
        let names: Vec<&str> = root
            .children
            .iter()
            .map(|&id| tree.node(id).name.as_ref())
            .collect();
        assert_eq!(names, vec!["sub", "b.bin", "a.bin"]);
    }

    #[test]
    fn background_scan_finishes_and_skips_hidden_when_requested() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("visible.txt"), b"1234").unwrap();
        fs::write(dir.path().join(".hidden"), b"12345678").unwrap();

        let rx = start_scan(
            dir.path().to_path_buf(),
            Arc::new(AtomicBool::new(false)),
            ScanOptions { skip_hidden: true },
        );
        let tree = loop {
            match rx.recv().unwrap() {
                ScanEvent::Finished(tree) => break tree,
                _ => continue,
            }
        };
        assert_eq!(tree.node(tree.root).files, 1);
        assert_eq!(tree.node(tree.root).children.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real.bin"), vec![0u8; 100]).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.bin"), dir.path().join("link")).unwrap();
        let tree = scan_blocking(
            dir.path(),
            &AtomicBool::new(false),
            &ScanOptions::default(),
            |_, _| {},
        );
        assert_eq!(tree.node(tree.root).children.len(), 1);
    }
}
