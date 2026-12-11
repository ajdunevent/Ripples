use quick_xml::events::Event;
use quick_xml::Reader;

use super::path;
use super::RemoteEntry;

pub const PROPFIND_BODY: &str = concat!(
    r#"<?xml version="1.0" encoding="utf-8"?>"#,
    r#"<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop>"#,
    r#"<d:resourcetype/><d:getetag/><d:getcontentlength/><d:getlastmodified/>"#,
    r#"<oc:fileid/><oc:permissions/><oc:size/>"#,
    r#"</d:prop></d:propfind>"#,
);

#[derive(Default)]
struct Props {
    is_dir: bool,
    etag: Option<String>,
    length: Option<u64>,
    oc_size: Option<u64>,
    mtime: Option<i64>,
    fileid: Option<String>,
    permissions: Option<String>,
}

/// `root_path` is the decoded URL path of the files root (e.g. "/remote.php/dav/files/aj").
/// Entries outside it are dropped. Returned paths are relative to it.
pub fn parse_multistatus(xml: &str, root_path: &str) -> Result<Vec<RemoteEntry>, String> {
    let root = root_path.trim_end_matches('/');
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = Vec::new();
    let mut href: Option<String> = None;
    let mut ok_props: Props = Props::default();
    let mut cur: Props = Props::default();
    let mut propstat_ok = false;
    let mut in_resourcetype = false;
    let mut tag: Vec<u8> = Vec::new();
    let mut text = String::new();

    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Eof => break,
            Event::Start(e) => {
                let name = e.local_name().as_ref().to_vec();
                match name.as_slice() {
                    b"response" => { href = None; ok_props = Props::default(); }
                    b"propstat" => { cur = Props::default(); propstat_ok = false; }
                    b"resourcetype" => in_resourcetype = true,
                    b"collection" if in_resourcetype => cur.is_dir = true,
                    _ => {}
                }
                tag = name;
                text.clear();
            }
            Event::Empty(e) => {
                if in_resourcetype && e.local_name().as_ref() == b"collection" {
                    cur.is_dir = true;
                }
            }
            Event::Text(t) => text.push_str(&t.unescape().map_err(|e| e.to_string())?),
            Event::CData(t) => text.push_str(&String::from_utf8_lossy(&t)),
            Event::End(e) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"href" if tag == b"href" => href = Some(text.clone()),
                    b"status" => propstat_ok = text.split_whitespace().nth(1) == Some("200"),
                    b"getetag" => cur.etag = super::normalize_etag(&text),
                    b"getcontentlength" => cur.length = text.trim().parse().ok(),
                    b"size" => cur.oc_size = text.trim().parse().ok(),
                    b"getlastmodified" => {
                        cur.mtime = soup::date_time_new_from_http_string(text.trim()).map(|d| d.to_unix());
                    }
                    b"fileid" => cur.fileid = Some(text.trim().to_string()).filter(|s| !s.is_empty()),
                    b"permissions" => cur.permissions = Some(text.trim().to_string()),
                    b"resourcetype" => in_resourcetype = false,
                    b"propstat" if propstat_ok => merge(&mut ok_props, std::mem::take(&mut cur)),
                    b"response" => {
                        if let Some(h) = href.take() {
                            let p = path::decode(path::url_path(&h));
                            let p = p.trim_end_matches('/');
                            let rel = if p == root {
                                Some(String::new())
                            } else {
                                p.strip_prefix(root).and_then(|r| r.strip_prefix('/')).map(str::to_string)
                            };
                            if let Some(rel) = rel {
                                let pr = std::mem::take(&mut ok_props);
                                out.push(RemoteEntry {
                                    path: rel,
                                    is_dir: pr.is_dir,
                                    etag: pr.etag,
                                    size: if pr.is_dir { pr.oc_size.unwrap_or(0) } else { pr.length.or(pr.oc_size).unwrap_or(0) },
                                    mtime: pr.mtime,
                                    fileid: pr.fileid,
                                    permissions: pr.permissions,
                                });
                            }
                        }
                    }
                    _ => {}
                }
                text.clear();
                tag.clear();
            }
            _ => {}
        }
    }
    Ok(out)
}

fn merge(into: &mut Props, from: Props) {
    into.is_dir |= from.is_dir;
    into.etag = into.etag.take().or(from.etag);
    into.length = into.length.or(from.length);
    into.oc_size = into.oc_size.or(from.oc_size);
    into.mtime = into.mtime.or(from.mtime);
    into.fileid = into.fileid.take().or(from.fileid);
    into.permissions = into.permissions.take().or(from.permissions);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NC: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
 <d:response><d:href>/remote.php/dav/files/aj/Docs/</d:href>
  <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>&quot;abc&quot;</d:getetag>
   <d:getlastmodified>Sat, 03 Aug 2026 22:40:31 GMT</d:getlastmodified><oc:fileid>17</oc:fileid><oc:permissions>RGDNVCK</oc:permissions><oc:size>42</oc:size></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  <d:propstat><d:prop><d:getcontentlength/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
 </d:response>
 <d:response><d:href>/remote.php/dav/files/aj/Docs/A%20%26%20B.txt</d:href>
  <d:propstat><d:prop><d:resourcetype/><d:getetag>"def"</d:getetag><d:getcontentlength>42</d:getcontentlength>
   <d:getlastmodified>Sat, 03 Aug 2026 22:40:31 GMT</d:getlastmodified><oc:fileid>18</oc:fileid><oc:permissions>RGDNVW</oc:permissions></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
 <d:response><d:href>https://host/remote.php/dav/files/aj/Docs/sub/</d:href>
  <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>"ghi"</d:getetag></d:prop>
   <d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
 <d:response><d:href>/elsewhere/x</d:href>
  <d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
</d:multistatus>"#;

    #[test]
    fn nextcloud_listing() {
        let v = parse_multistatus(NC, "/remote.php/dav/files/aj").unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].path, "Docs");
        assert!(v[0].is_dir);
        assert_eq!(v[0].etag.as_deref(), Some("abc"));
        assert_eq!(v[0].size, 42);
        assert_eq!(v[0].mtime, Some(1785796831));
        assert_eq!(v[1].path, "Docs/A & B.txt");
        assert!(!v[1].is_dir);
        assert_eq!(v[1].size, 42);
        assert_eq!(v[1].fileid.as_deref(), Some("18"));
        assert_eq!(v[1].permissions.as_deref(), Some("RGDNVW"));
        assert_eq!(v[2].path, "Docs/sub");
        assert!(v[2].is_dir);
        assert_eq!(v[2].fileid, None);
    }

    #[test]
    fn root_and_unprefixed_namespaces() {
        let x = r#"<multistatus xmlns="DAV:"><response><href>/dav/</href><propstat><prop>
            <resourcetype><collection/></resourcetype><getetag>W/"1"</getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#;
        let v = parse_multistatus(x, "/dav").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].path, "");
        assert!(v[0].is_dir);
        assert_eq!(v[0].etag.as_deref(), Some("W/\"1\""));
    }
}
