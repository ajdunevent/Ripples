use std::collections::HashSet;

pub const NO_SYNC_FILENAME: &str = ".no-sync";
pub const TEMP_FILE_PREFIX: &str = ".ripples-partial-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalPattern {
    pub pattern: String,
    /// Matching leftovers don't keep an otherwise deleted directory alive.
    pub auto_removable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    TempFile,
    NoSyncFile,
    OwnFiles,
    GlobalPattern { auto_removable: bool },
    ConnectionPath,
}

impl Reason {
    pub fn auto_removable(self) -> bool {
        matches!(self, Reason::TempFile | Reason::GlobalPattern { auto_removable: true })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub global: Vec<GlobalPattern>,
    pub connection: Vec<String>,
    /// Folders Ripples keeps its own files in. Each sync changes them, so syncing them never ends.
    pub own: Vec<String>,
}

impl Rules {
    /// `no_sync` holds the names listed by `.no-sync` in the entry's parent, from either side.
    pub fn reason(&self, no_sync: &HashSet<String>, rel: &str, is_dir: bool) -> Option<Reason> {
        let name = crate::dav::path::file_name(rel);
        if self.own.iter().any(|o| o.is_empty() || rel.strip_prefix(o.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/'))) {
            return Some(Reason::OwnFiles);
        }
        if name.starts_with(TEMP_FILE_PREFIX) {
            return Some(Reason::TempFile);
        }
        if name == NO_SYNC_FILENAME || no_sync.contains(name) {
            return Some(Reason::NoSyncFile);
        }
        if let Some(p) = self.global.iter().find(|p| matches_pattern(&p.pattern, rel, name, is_dir)) {
            return Some(Reason::GlobalPattern { auto_removable: p.auto_removable });
        }
        if self.connection.iter().any(|p| matches_pattern(p, rel, name, is_dir)) {
            return Some(Reason::ConnectionPath);
        }
        None
    }
}

pub use ripples_ipc::pattern::parse_no_sync;

pub use ripples_ipc::pattern::{matches_pattern, validate_pattern};

/// Rewrites root-anchored patterns at or under `from` to point under `to`.
/// Returns true if any pattern changed.
pub fn rewrite_prefix(patterns: &mut [String], from: &str, to: &str) -> bool {
    let mut changed = false;
    for p in patterns.iter_mut() {
        let Some(anchored) = p.strip_prefix('/') else { continue };
        let (body, slash) = match anchored.strip_suffix('/') {
            Some(b) => (b, "/"),
            None => (anchored, ""),
        };
        let rest = if body == from {
            Some("")
        } else {
            body.strip_prefix(from).filter(|r| r.starts_with('/'))
        };
        if let Some(rest) = rest {
            *p = format!("/{to}{rest}{slash}");
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_files_never_sync() {
        let r = Rules { own: vec![".var/app/net.dunevent.Ripples".into()], ..Rules::default() };
        let none = HashSet::new();
        assert_eq!(r.reason(&none, ".var/app/net.dunevent.Ripples", true), Some(Reason::OwnFiles));
        assert_eq!(r.reason(&none, ".var/app/net.dunevent.Ripples/data/x", false), Some(Reason::OwnFiles));
        assert_eq!(r.reason(&none, ".var/app", true), None);
        assert_eq!(r.reason(&none, ".var/app/net.dunevent.Ripples2", true), None);
    }

    #[test]
    fn whole_name_only() {
        assert!(matches_pattern("temp", "temp", "temp", true));
        assert!(!matches_pattern("temp", "first-temp", "first-temp", true));
        assert!(matches_pattern("*temp", "first-temp", "first-temp", true));
    }

    #[test]
    fn trailing_slash_is_directory_only() {
        assert!(matches_pattern("temp/", "temp", "temp", true));
        assert!(!matches_pattern("temp/", "temp", "temp", false));
        assert!(matches_pattern("temp", "temp", "temp", false));
    }

    #[test]
    fn star_and_question_mark() {
        assert!(matches_pattern("*.tmp", "foo.tmp", "foo.tmp", false));
        assert!(!matches_pattern("*.tmp", "foo.tmpx", "foo.tmpx", false));
        assert!(matches_pattern(".*.sw?", ".file.swp", ".file.swp", false));
    }

    #[test]
    fn root_anchored() {
        assert!(matches_pattern("/stuff/secrets/plotting", "stuff/secrets/plotting", "plotting", true));
        assert!(!matches_pattern("/stuff/secrets/plotting", "stuff/sharable/plotting", "plotting", true));
        assert!(matches_pattern("/stuff/secrets/", "stuff/secrets", "secrets", true));
        assert!(!matches_pattern("/stuff/secrets/", "stuff/secrets", "secrets", false));
    }

    #[test]
    fn wildcards_stay_within_one_component() {
        assert!(matches_pattern("/ca*e", "cache", "cache", true));
        assert!(!matches_pattern("/ca*e", "cats/must-have", "must-have", false));
        assert!(!matches_pattern("/ca?e", "ca/e", "e", false));
        assert!(matches_pattern("/stuff/*", "stuff/secrets", "secrets", true));
        assert!(!matches_pattern("/stuff/*", "stuff/secrets/plotting", "plotting", false));
        assert!(!matches_pattern("/backup/*.zip", "backup/old/a.zip", "a.zip", false));
    }

    #[test]
    fn validation() {
        for ok in ["*.tmp", "node_modules/", "/stuff/secrets/plotting", "/stuff/secrets/"] {
            assert!(validate_pattern(ok).is_ok(), "{ok}");
        }
        for bad in ["stuff/secrets", "stuff/secrets/", "/", ""] {
            assert!(validate_pattern(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reasons() {
        let r = Rules {
            global: vec![GlobalPattern { pattern: ".DS_Store".into(), auto_removable: true }, GlobalPattern { pattern: "*.iso".into(), auto_removable: false }],
            connection: vec!["/private/".into()],
            ..Rules::default()
        };
        let ns: HashSet<String> = parse_no_sync("# keys\nsigning.key\n\n");
        assert_eq!(r.reason(&ns, "a/.ripples-partial-x", false), Some(Reason::TempFile));
        assert_eq!(r.reason(&ns, "a/signing.key", false), Some(Reason::NoSyncFile));
        assert_eq!(r.reason(&ns, "a/.no-sync", false), Some(Reason::NoSyncFile));
        assert_eq!(r.reason(&ns, "a/.DS_Store", false), Some(Reason::GlobalPattern { auto_removable: true }));
        assert_eq!(r.reason(&ns, "x.iso", false), Some(Reason::GlobalPattern { auto_removable: false }));
        assert_eq!(r.reason(&ns, "private", true), Some(Reason::ConnectionPath));
        assert_eq!(r.reason(&ns, "private", false), None);
        assert_eq!(r.reason(&ns, "a/b.txt", false), None);
        assert!(Reason::TempFile.auto_removable() && !Reason::NoSyncFile.auto_removable());
    }

    #[test]
    fn prefix_rewrite() {
        let mut p = vec!["/a/b".to_string(), "/a/b/".into(), "/a/b/c/*.tmp".into(), "/a/bc".into(), "a".into(), "/x".into()];
        assert!(rewrite_prefix(&mut p, "a/b", "z"));
        assert_eq!(p, ["/z", "/z/", "/z/c/*.tmp", "/a/bc", "a", "/x"]);
        assert!(!rewrite_prefix(&mut p, "q", "r"));
    }
}
