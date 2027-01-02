//! Lines of `.no-sync` files that every device follows. Locally they start with `/ `; the
//! server's file lists the bare names.

use std::collections::HashSet;
use std::path::Path;

use ripples_ipc::pattern::{no_sync_line, NoSyncLine};

type Names = HashSet<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalList {
    Missing,
    Text(String),
    /// A link, or not text.
    Unusable,
}

pub fn read_list(p: &Path) -> LocalList {
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalList::Missing,
        Ok(md) if md.is_file() => std::fs::read_to_string(p).map_or(LocalList::Unusable, LocalList::Text),
        _ => LocalList::Unusable,
    }
}

pub fn shared_names(text: &str) -> Names {
    text.lines().filter_map(no_sync_line).filter(|l| l.shared).map(|l| l.name.to_string()).collect()
}

/// Names added on either side since `base` are kept, and names dropped on either are dropped.
pub fn merge(base: &Names, here: &Names, server: &Names) -> Names {
    here.union(server).filter(|n| !base.contains(*n) || (here.contains(*n) && server.contains(*n))).cloned().collect()
}

/// `text` with exactly `names` shared. Every other line stays.
pub fn edit_local(text: &str, names: &Names) -> String {
    edit(text, names, |l| !l.shared, |n| format!("/ {n}"))
}

/// `text` listing exactly `names`. Comments stay.
pub fn edit_server(text: &str, names: &Names) -> String {
    edit(text, names, |_| false, |n| if n.starts_with('#') { format!("/ {n}") } else { n.to_string() })
}

fn edit(text: &str, names: &Names, private: impl Fn(&NoSyncLine) -> bool, line: impl Fn(&str) -> String) -> String {
    let mut listed = HashSet::new();
    let mut out = String::new();
    for l in text.split_inclusive('\n') {
        if let Some(n) = no_sync_line(l).filter(|n| !private(n)) {
            if !names.contains(n.name) {
                continue;
            }
            listed.insert(n.name);
        }
        out.push_str(l);
    }
    let mut missing: Vec<&String> = names.iter().filter(|n| !listed.contains(n.as_str())).collect();
    missing.sort_unstable();
    for n in missing {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&line(n));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(n: &[&str]) -> Names {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn merging() {
        let base = set(&["a", "b", "c"]);
        assert_eq!(merge(&base, &set(&["a", "b", "new here"]), &set(&["a", "c", "new there"])), set(&["a", "new here", "new there"]));
        assert_eq!(merge(&set(&[]), &set(&["a"]), &set(&["b"])), set(&["a", "b"]));
    }

    #[test]
    fn editing() {
        let text = "# mine\nkeys\n/ target\n  / old\nlast";
        assert_eq!(shared_names(text), set(&["target", "old"]));
        assert_eq!(edit_local(text, &set(&["target", "node_modules", "keys"])), "# mine\nkeys\n/ target\nlast\n/ keys\n/ node_modules\n");
        assert_eq!(edit_local(text, &shared_names(text)), text);
        assert_eq!(edit_server("# all\ntarget\nold\n", &set(&["target", "#x"])), "# all\ntarget\n/ #x\n");
        assert_eq!(shared_names(&edit_local("", &set(&["#x"]))), set(&["#x"]));
    }
}
