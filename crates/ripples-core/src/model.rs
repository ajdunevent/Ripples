#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalState {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
}

/// Whether `a` is `b` or `b` cut to microseconds or seconds, as some copying tools do.
fn same_time(a: i64, b: i64) -> bool {
    [1, 1_000, 1_000_000_000].iter().any(|unit| a == b.div_euclid(*unit) * unit)
}

impl LocalState {
    /// Directory mtimes change with their contents, so only existence and type count.
    /// A new inode alone isn't an edit; moving files to other storage changes them all.
    pub fn same_as(&self, other: &LocalState) -> bool {
        if self.is_dir || other.is_dir {
            return self.is_dir == other.is_dir;
        }
        self.size == other.size && (same_time(self.mtime_ns, other.mtime_ns) || same_time(other.mtime_ns, self.mtime_ns))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteState {
    pub is_dir: bool,
    pub etag: Option<String>,
    pub fileid: Option<String>,
    pub size: u64,
    pub mtime: Option<i64>,
    pub permissions: Option<String>,
}

impl RemoteState {
    /// Directory ETags change with their contents, so only existence and type count.
    pub fn same_as(&self, other: &RemoteState) -> bool {
        if self.is_dir || other.is_dir {
            return self.is_dir == other.is_dir;
        }
        matches!((&self.etag, &other.etag), (Some(a), Some(b)) if crate::dav::same_version(a, b))
    }

    /// Like `same_as`, but also true for a file uploaded again without an edit, which gets a new ETag.
    pub fn unedited_since(&self, base: &RemoteState) -> bool {
        self.same_as(base) || (!self.is_dir && !base.is_dir && self.size == base.size && self.mtime.is_some() && self.mtime == base.mtime && self.fileid == base.fileid)
    }
}

impl From<&crate::dav::RemoteEntry> for RemoteState {
    fn from(e: &crate::dav::RemoteEntry) -> Self {
        RemoteState {
            is_dir: e.is_dir,
            etag: e.etag.clone(),
            fileid: e.fileid.clone(),
            size: e.size,
            mtime: e.mtime,
            permissions: e.permissions.clone(),
        }
    }
}

/// Both sides as they were when `path` was last in sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub path: String,
    pub local: LocalState,
    pub remote: RemoteState,
    pub hash: Option<u64>,
}

impl Row {
    pub fn is_dir(&self) -> bool {
        self.local.is_dir
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Both,
    UploadOnly,
    DownloadOnly,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_files_are_unchanged() {
        let a = LocalState { is_dir: false, size: 5, mtime_ns: 1_700_000_000_123_456_789, inode: 1 };
        for mtime_ns in [a.mtime_ns, 1_700_000_000_123_456_000, 1_700_000_000_000_000_000] {
            assert!(LocalState { inode: 2, mtime_ns, ..a.clone() }.same_as(&a));
        }
        assert!(!LocalState { mtime_ns: a.mtime_ns + 1, ..a.clone() }.same_as(&a));
        assert!(!LocalState { size: 6, ..a.clone() }.same_as(&a));
    }
}
