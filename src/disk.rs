//! Volume capacity and mounted volume roots.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUsage {
    pub used: u64,
    pub total: u64,
}

impl DiskUsage {
    pub fn fraction(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.used as f64 / self.total as f64).min(1.0)
        }
    }

    pub fn free(&self) -> u64 {
        self.total.saturating_sub(self.used)
    }
}

/// Queries the volume containing `path`.
pub fn usage(path: &Path) -> Option<DiskUsage> {
    let total = fs4::total_space(path).ok()?;
    let available = fs4::available_space(path).ok()?;
    Some(DiskUsage {
        used: total.saturating_sub(available),
        total,
    })
}

#[cfg(windows)]
pub fn mounted_roots() -> Vec<PathBuf> {
    ('A'..='Z')
        .map(|letter| PathBuf::from(format!("{letter}:\\")))
        .filter(|path| usage(path).is_some())
        .collect()
}

#[cfg(target_os = "linux")]
pub fn mounted_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/")];
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let mut fields = line.split_whitespace();
            let (Some(_dev), Some(mount), Some(fstype)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if is_pseudo_fs(fstype) {
                continue;
            }
            let path = PathBuf::from(unescape_mount(mount));
            if !roots.contains(&path) && path.is_dir() {
                roots.push(path);
            }
        }
    }
    roots.sort_by(|a, b| {
        if a == Path::new("/") {
            std::cmp::Ordering::Less
        } else if b == Path::new("/") {
            std::cmp::Ordering::Greater
        } else {
            a.cmp(b)
        }
    });
    roots
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn mounted_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/")];
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                roots.push(path);
            }
        }
    }
    roots
}

#[cfg(target_os = "linux")]
fn is_pseudo_fs(fstype: &str) -> bool {
    matches!(
        fstype,
        "autofs"
            | "bpf"
            | "binfmt_misc"
            | "cgroup"
            | "cgroup2"
            | "configfs"
            | "debugfs"
            | "devpts"
            | "devtmpfs"
            | "fusectl"
            | "hugetlbfs"
            | "mqueue"
            | "proc"
            | "pstore"
            | "securityfs"
            | "sysfs"
            | "tmpfs"
            | "tracefs"
    )
}

#[cfg(target_os = "linux")]
fn unescape_mount(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let octal: String = chars.by_ref().take(3).collect();
            if let Ok(byte) = u8::from_str_radix(&octal, 8) {
                out.push(byte as char);
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_dir_has_volume_usage() {
        let u = usage(Path::new(".")).unwrap();
        assert!(u.total > 0);
        assert!(u.free() <= u.total);
        assert!((0.0..=1.0).contains(&u.fraction()));
    }

    #[test]
    fn finds_at_least_one_mount() {
        assert!(!mounted_roots().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_unescape_decodes_spaces() {
        assert_eq!(unescape_mount("/mnt/My\\040Disk"), "/mnt/My Disk");
    }
}
