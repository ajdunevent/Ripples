//! Exclusion pattern matching, shared so the UI can mark excluded folders.

use std::collections::HashSet;

pub fn parse_no_sync(contents: &str) -> HashSet<String> {
    contents.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect()
}

/// Catches patterns that can never match anything.
pub fn validate_pattern(text: &str) -> Result<(), &'static str> {
    let body = text.strip_suffix('/').unwrap_or(text);
    let anchored = body.starts_with('/');
    let core = body.strip_prefix('/').unwrap_or(body);
    if core.is_empty() {
        return Err("Matches nothing. There's nothing left after the leading and trailing “/”.");
    }
    if !anchored && core.contains('/') {
        return Err("Contains “/” but doesn't start with one, so it can never match a name. Start it with “/” to match a path from the top of a sync connection.");
    }
    Ok(())
}

/// Leading '/' anchors to the connection root, trailing '/' limits to directories.
/// '*' and '?' never cross '/'.
pub fn matches_pattern(pattern: &str, rel: &str, name: &str, is_dir: bool) -> bool {
    let (pattern, dir_only) = match pattern.strip_suffix('/') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    if dir_only && !is_dir {
        return false;
    }
    match pattern.strip_prefix('/') {
        Some(anchored) => glob(anchored.as_bytes(), rel.as_bytes()),
        None => glob(pattern.as_bytes(), name.as_bytes()),
    }
}

fn glob(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob(&pattern[1..], name) || (name.first().is_some_and(|&n| n != b'/') && glob(pattern, &name[1..])),
        (Some(b'?'), Some(&n)) if n != b'/' => glob(&pattern[1..], &name[1..]),
        (Some(&p), Some(&n)) if p == n => glob(&pattern[1..], &name[1..]),
        _ => false,
    }
}
