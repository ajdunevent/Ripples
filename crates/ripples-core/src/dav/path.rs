//! Relative paths are '/'-separated, without leading or trailing '/'; "" is the root.

pub fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn encode_path(rel: &str) -> String {
    rel.split('/').filter(|s| !s.is_empty()).map(encode_segment).collect::<Vec<_>>().join("/")
}

pub fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `base` must not end in '/'.
pub fn url(base: &str, rel: &str) -> String {
    let enc = encode_path(rel);
    if enc.is_empty() { base.to_string() } else { format!("{base}/{enc}") }
}

pub fn collection_url(base: &str, rel: &str) -> String {
    format!("{}/", url(base, rel))
}

pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

pub fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

pub fn file_name(rel: &str) -> &str {
    rel.rsplit_once('/').map_or(rel, |(_, n)| n)
}

pub fn url_path(u: &str) -> &str {
    match u.find("://") {
        Some(i) => {
            let rest = &u[i + 3..];
            rest.find('/').map_or("/", |j| &rest[j..])
        }
        None => u,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let names = ["FLX1s Helpers", "ümlaut ünïcode", "a%b#c?d&e+f", "日本語.txt", "semi;colon=eq"];
        for n in names {
            let e = encode_segment(n);
            assert_eq!(decode(&e), n);
            assert!(!e.contains(['/', ' ', '#', '?', '&', ';', '=']));
        }
    }

    #[test]
    fn urls() {
        assert_eq!(url("https://h/dav", ""), "https://h/dav");
        assert_eq!(url("https://h/dav", "a b/c"), "https://h/dav/a%20b/c");
        assert_eq!(collection_url("https://h/dav", ""), "https://h/dav/");
        assert_eq!(url_path("https://h:443/remote.php/dav/x"), "/remote.php/dav/x");
        assert_eq!(url_path("https://h"), "/");
        assert_eq!(url_path("/remote.php/dav/x"), "/remote.php/dav/x");
    }

    #[test]
    fn decode_edges() {
        assert_eq!(decode("a%2"), "a%2");
        assert_eq!(decode("a%zz"), "a%zz");
        assert_eq!(decode("%41%42"), "AB");
        assert_eq!(decode("x%"), "x%");
        assert_eq!(decode("%é1"), "%é1");
    }

    #[test]
    fn parents() {
        assert_eq!(parent("a/b/c"), "a/b");
        assert_eq!(parent("a"), "");
        assert_eq!(file_name("a/b/c"), "c");
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("a", "b"), "a/b");
    }
}
