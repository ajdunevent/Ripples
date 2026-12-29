//! What this user may do with files and folders of other owners.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use crate::exclude::TEMP_FILE_PREFIX;

const STICKY: u32 = 0o1000;

fn allowed(p: &Path, mode: libc::c_int) -> bool {
    let Ok(c) = CString::new(p.as_os_str().as_bytes()) else { return false };
    unsafe { libc::access(c.as_ptr(), mode) == 0 }
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn readable(p: &Path, is_dir: bool) -> bool {
    allowed(p, if is_dir { libc::R_OK | libc::X_OK } else { libc::R_OK })
}

/// Whether entries can be added to and removed from the folder `p`.
pub fn changeable(p: &Path) -> bool {
    allowed(p, libc::W_OK | libc::X_OK)
}

/// Whether `p` can be taken out of its folder. A folder with anything in it also has to be
/// writable itself to be moved elsewhere.
pub fn removable(p: &Path, is_dir: bool) -> bool {
    let Some(parent) = p.parent().filter(|d| changeable(d)) else { return false };
    let (Ok(at), Ok(md)) = (parent.metadata(), p.symlink_metadata()) else { return true };
    if at.mode() & STICKY != 0 && ![at.uid(), md.uid(), 0].contains(&uid()) {
        return false;
    }
    !is_dir || changeable(p) || md.uid() == uid() || is_empty(p)
}

pub type ChangeTime = (i64, i64);

/// Also moves with a new mode or owner.
pub fn changed_at(p: &Path) -> Option<ChangeTime> {
    p.symlink_metadata().ok().map(|m| (m.ctime(), m.ctime_nsec()))
}

pub fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none())
}

/// Makes `p` writable for its owner, or replaces another owner's file with a copy of it.
/// False if there was nothing to change.
pub fn make_writable(p: &Path, is_dir: bool) -> std::io::Result<bool> {
    let need = if is_dir { 0o700 } else { 0o600 };
    let md = p.symlink_metadata()?;
    if md.uid() == uid() {
        let mode = md.permissions().mode();
        if mode & need == need {
            return Ok(false);
        }
        std::fs::set_permissions(p, PermissionsExt::from_mode(mode | need))?;
        return Ok(true);
    }
    if is_dir || allowed(p, libc::W_OK) {
        return Ok(false);
    }
    let name = format!("{TEMP_FILE_PREFIX}{:016x}-own", xxhash_rust::xxh3::xxh3_64(p.as_os_str().as_bytes()));
    let copy = p.with_file_name(name);
    let done = copy_over(p, &copy, &md, need);
    if done.is_err() {
        let _ = std::fs::remove_file(&copy);
    }
    done.map(|_| true)
}

fn copy_over(p: &Path, copy: &Path, was: &std::fs::Metadata, need: u32) -> std::io::Result<()> {
    std::fs::copy(p, copy)?;
    std::fs::set_permissions(copy, PermissionsExt::from_mode(was.permissions().mode() | need))?;
    std::fs::File::options().write(true).open(copy)?.set_modified(was.modified()?)?;
    let now = p.symlink_metadata()?;
    if (now.ino(), now.len(), now.mtime(), now.mtime_nsec()) != (was.ino(), was.len(), was.mtime(), was.mtime_nsec()) {
        return Err(std::io::Error::other("changed while it was copied"));
    }
    std::fs::rename(copy, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_read_only_items_become_writable() {
        let d = std::env::temp_dir().join(format!("ripples-access-{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let f = d.join("f");
        std::fs::write(&f, "x").unwrap();
        std::fs::set_permissions(&f, PermissionsExt::from_mode(0o444)).unwrap();
        std::fs::set_permissions(d.join("sub"), PermissionsExt::from_mode(0o555)).unwrap();
        assert!(removable(&f, false) && removable(&d.join("sub"), true) && readable(&f, false) && is_empty(&d.join("sub")));
        assert!(make_writable(&f, false).unwrap() && make_writable(&d.join("sub"), true).unwrap());
        assert!(!make_writable(&f, false).unwrap());
        assert_eq!(f.metadata().unwrap().mode() & 0o777, 0o644);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
