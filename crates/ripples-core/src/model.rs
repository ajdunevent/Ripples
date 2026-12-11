#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalState {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
}

impl LocalState {
    /// Directory mtimes change with their contents, so only existence and type count.
    pub fn same_as(&self, other: &LocalState) -> bool {
        if self.is_dir || other.is_dir {
            return self.is_dir == other.is_dir;
        }
        self.size == other.size && self.mtime_ns == other.mtime_ns && self.inode == other.inode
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
        self.etag.is_some() && self.etag == other.etag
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
