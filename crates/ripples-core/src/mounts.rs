//! Separate disks mounted inside synced folders.

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

pub const MOUNTINFO: &str = "/proc/self/mountinfo";

/// Why nothing in a folder can be trusted to show what was deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Away {
    NotMounted,
    DifferentDisk,
    NoAccess,
}

struct Mount {
    path: PathBuf,
    device: String,
    /// Changes with every mount, even of the same disk.
    id: String,
}

fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = (b[i] == b'\\').then(|| s.get(i + 1..i + 4).and_then(|o| u8::from_str_radix(o, 8).ok())).flatten();
        out.push(octal.unwrap_or(b[i]));
        i += if octal.is_some() { 4 } else { 1 };
    }
    std::ffi::OsString::from_vec(out).into()
}

fn parse(mountinfo: &str) -> Vec<Mount> {
    let one = |l: &str| {
        let mut f = l.split(' ');
        let (id, _, device, _, path) = (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
        Some(Mount { path: unescape(path), device: device.into(), id: format!("{id} {device}") })
    };
    mountinfo.lines().filter_map(one).collect()
}

/// Later mounts cover earlier ones at the same path.
fn holding<'a>(mounts: &'a [Mount], p: &Path) -> Option<&'a Mount> {
    mounts.iter().filter(|m| p.starts_with(&m.path)).max_by_key(|m| m.path.as_os_str().len())
}

fn separate_in(mounts: &[Mount], root: &Path, home: &Path) -> BTreeMap<String, String> {
    let home = holding(mounts, home).map(|m| m.device.as_str());
    let mut out = BTreeMap::new();
    if let Some(m) = holding(mounts, root).filter(|m| Some(m.device.as_str()) != home) {
        out.insert(String::new(), m.id.clone());
    }
    for m in mounts.iter().filter(|m| m.path != root) {
        let Some(rel) = m.path.strip_prefix(root).ok().and_then(|r| r.to_str()) else { continue };
        if Some(m.device.as_str()) == home {
            out.remove(rel);
        } else {
            out.insert(rel.to_string(), m.id.clone());
        }
    }
    out
}

/// Folders at or under `root` where a disk other than the home folder's is mounted, by path
/// relative to `root`, each with a value that changes when it is mounted again.
pub fn separate_disks(root: &Path) -> BTreeMap<String, String> {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let info = std::fs::read_to_string(MOUNTINFO).unwrap_or_default();
    separate_in(&parse(&info), &real(root), &real(&glib::home_dir()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "\
20 1 8:1 / / rw - ext4 /dev/sda1 rw
30 20 8:2 / /home rw - ext4 /dev/sda2 rw
31 30 8:2 /x /home/u/bind rw - ext4 /dev/sda2 rw
40 30 8:17 / /home/u/External\\040Disk rw - exfat /dev/sdb1 rw
41 30 0:50 / /home/u/auto rw - autofs systemd-1 rw
42 41 8:33 / /home/u/auto rw - ext4 /dev/sdc1 rw";

    fn at(root: &str) -> Vec<(String, String)> {
        separate_in(&parse(INFO), Path::new(root), Path::new("/home/u")).into_iter().collect()
    }

    #[test]
    fn finds_other_disks() {
        assert_eq!(at("/home/u"), [("External Disk".into(), "40 8:17".into()), ("auto".into(), "42 8:33".into())]);
        assert!(at("/home/u/Documents").is_empty() && at("/home/u/bind").is_empty());
        for inside in ["/home/u/External Disk", "/home/u/External Disk/Photos"] {
            assert_eq!(at(inside), [(String::new(), "40 8:17".into())]);
        }
    }
}
