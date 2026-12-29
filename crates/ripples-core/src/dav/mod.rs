pub mod pace;
pub mod path;
mod rate;
mod xml;

use pace::Pace;
pub use rate::RateLimit;

use std::cell::Cell;
use std::io::{Read, Seek, SeekFrom};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gio::prelude::*;
use soup::prelude::*;
use zeroize::Zeroizing;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub path: String,
    pub is_dir: bool,
    pub etag: Option<String>,
    pub size: u64,
    pub mtime: Option<i64>,
    pub fileid: Option<String>,
    pub permissions: Option<String>,
}

/// OC-FileId carries the oc:id form, the zero-padded number followed by the instance id;
/// PROPFIND reports oc:fileid as the bare number.
fn header_fileid(raw: &str) -> String {
    let digits = raw.bytes().take_while(u8::is_ascii_digit).count();
    match raw[..digits].trim_start_matches('0') {
        "" if digits == 0 => raw.to_string(),
        "" => "0".to_string(),
        n => n.to_string(),
    }
}

/// Strong ETags lose their quotes so PROPFIND and response-header values compare equal.
/// Weak ETags are kept verbatim. Caddy and Apache add the encoding to the ETag of a compressed response.
pub fn normalize_etag(raw: &str) -> Option<String> {
    let s = raw.trim();
    let s = if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') { without_encoding(&s[1..s.len() - 1]) } else { s };
    (!s.is_empty()).then(|| s.to_string())
}

fn without_encoding(etag: &str) -> &str {
    ["-gzip", "-zstd", "-br", "-deflate"].iter().find_map(|e| etag.strip_suffix(e)).unwrap_or(etag)
}

/// Whether two ETags mean the same contents. nginx makes the ETag of a compressed response weak.
pub fn same_version(a: &str, b: &str) -> bool {
    fn core(e: &str) -> &str {
        without_encoding(e.strip_prefix("W/").unwrap_or(e).trim_matches('"'))
    }
    core(a) == core(b)
}

fn quote_etag(etag: &str) -> String {
    if etag.starts_with("W/") { etag.to_string() } else { format!("\"{etag}\"") }
}

pub struct Endpoint {
    /// e.g. https://host/remote.php/dav/files/<user-id>, no trailing '/'.
    pub files_url: String,
    /// Nextcloud chunking v2 root, e.g. https://host/remote.php/dav/uploads/<user-id>.
    pub uploads_url: Option<String>,
    pub login: String,
    pub password: Zeroizing<String>,
}

#[derive(Debug)]
pub enum DavError {
    Status { method: &'static str, path: String, code: u32 },
    Transport { method: &'static str, path: String, error: glib::Error },
    Parse { path: String, detail: String },
    Local(glib::Error),
    /// Resumed download returned a different ETag than the partial file was started from.
    Changed { path: String },
    Cancelled,
}

impl DavError {
    pub fn status(&self) -> Option<u32> {
        match self { DavError::Status { code, .. } => Some(*code), _ => None }
    }
    pub fn is_not_found(&self) -> bool { self.status() == Some(404) }
    pub fn is_precondition_failed(&self) -> bool { self.status() == Some(412) }
    pub fn is_auth(&self) -> bool { self.status() == Some(401) }
    pub fn is_transient(&self) -> bool {
        match self {
            DavError::Status { code, .. } => matches!(code, 408 | 423 | 425 | 429 | 500 | 502 | 503 | 504),
            DavError::Transport { .. } => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for DavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DavError::Status { method, path, code } => {
                write!(f, "{method} {path}: HTTP {code}")
            }
            DavError::Transport { method, path, error } => write!(f, "{method} {path}: {error}"),
            DavError::Parse { path, detail } => write!(f, "{path}: bad response: {detail}"),
            DavError::Local(e) => write!(f, "local I/O: {e}"),
            DavError::Changed { path } => write!(f, "{path}: changed on server during transfer"),
            DavError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for DavError {}

fn is_cancelled(e: &glib::Error) -> bool {
    e.matches(gio::IOErrorEnum::Cancelled)
}

fn local_err(e: glib::Error) -> DavError {
    if is_cancelled(&e) { DavError::Cancelled } else { DavError::Local(e) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Precondition {
    None,
    /// Overwrite only if the server copy has this ETag.
    IfMatch(String),
    /// Create only; fail with 412 if something now exists at the path.
    IfNoneMatch,
}

#[derive(Debug, Clone, Default)]
pub struct PutResult {
    pub etag: Option<String>,
    pub fileid: Option<String>,
    /// Server applied X-OC-Mtime.
    pub mtime_accepted: bool,
}

#[derive(Debug, Clone)]
pub struct GetResult {
    pub etag: Option<String>,
    pub mtime: Option<i64>,
    pub total_len: u64,
    /// Bytes from an earlier partial download were kept.
    pub resumed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeHash {
    Hashed(u64),
    /// Server answered 200 with the whole body.
    RangeIgnored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mkcol {
    /// With the new folder's file id, if the server told it.
    Created(Option<String>),
    Exists,
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const READ_BUF: usize = 64 * 1024;

/// Rate-limits a byte-count callback; `done()` skips a count that was the last one reported.
struct Progress<'a> {
    f: &'a dyn Fn(u64),
    last: Cell<Option<Instant>>,
    reported: Cell<Option<u64>>,
    bytes: Cell<u64>,
}

impl<'a> Progress<'a> {
    fn new(f: &'a dyn Fn(u64), start: u64) -> Self {
        Self { f, last: Cell::new(None), reported: Cell::new(None), bytes: Cell::new(start) }
    }
    fn emit(&self) {
        let b = self.bytes.get();
        if self.reported.get() != Some(b) {
            self.reported.set(Some(b));
            (self.f)(b);
        }
    }
    fn add(&self, n: u64) {
        self.bytes.set(self.bytes.get() + n);
        if self.last.get().is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL) {
            self.last.set(Some(Instant::now()));
            self.emit();
        }
    }
    fn done(&self) { self.emit() }
}

struct FileRange { file: std::fs::File, remaining: u64, limit: RateLimit }

impl Read for FileRange {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 { return Ok(0); }
        let cap = buf.len().min(self.remaining.min(usize::MAX as u64) as usize).min(READ_BUF);
        let n = self.file.read(&mut buf[..cap])?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "file shrank during upload"));
        }
        self.remaining -= n as u64;
        let wait = self.limit.take(n);
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        Ok(n)
    }
}

fn file_range_stream(src: &std::path::Path, offset: u64, len: u64, limit: &RateLimit) -> Result<gio::ReadInputStream, DavError> {
    let mut file = std::fs::File::open(src).map_err(|e| DavError::Local(io_to_glib(e)))?;
    file.seek(SeekFrom::Start(offset)).map_err(|e| DavError::Local(io_to_glib(e)))?;
    Ok(gio::ReadInputStream::new(FileRange { file, remaining: len, limit: limit.clone() }))
}

fn io_to_glib(e: std::io::Error) -> glib::Error {
    glib::Error::new(gio::IOErrorEnum::Failed, &e.to_string())
}

pub struct DavClient {
    session: soup::Session,
    files_url: String,
    files_root: String,
    uploads_url: Option<String>,
    auth: Zeroizing<String>,
    limit: RateLimit,
    pace: Rc<Pace>,
    peer: std::cell::Cell<Option<std::net::IpAddr>>,
}

impl DavClient {
    pub fn new(ep: Endpoint) -> Self {
        let session = soup::Session::builder()
            .max_conns(2 * pace::MAX as i32)
            .max_conns_per_host(pace::MAX as i32 + 4)
            .user_agent(concat!("Mozilla/5.0 (Linux) Ripples/", env!("CARGO_PKG_VERSION")))
            .build();
        // Socket I/O timeout; bounds stalled connections.
        session.set_timeout(120);
        let auth = Zeroizing::new(format!(
            "Basic {}",
            glib::base64_encode(format!("{}:{}", ep.login, ep.password.as_str()).as_bytes())
        ));
        let files_url = ep.files_url.trim_end_matches('/').to_string();
        let files_root = path::decode(path::url_path(&files_url)).trim_end_matches('/').to_string();
        let pace = Pace::of_server(&files_url);
        Self {
            session,
            files_url,
            files_root,
            uploads_url: ep.uploads_url.map(|u| u.trim_end_matches('/').to_string()),
            auth,
            limit: RateLimit::default(),
            pace,
            peer: Default::default(),
        }
    }

    pub fn rate_limit(&self) -> &RateLimit { &self.limit }

    pub fn pace(&self) -> &Rc<Pace> { &self.pace }

    async fn read_chunk(&self, s: &gio::InputStream, method: &'static str, rel: &str) -> Result<glib::Bytes, DavError> {
        let b = s.read_bytes_future(READ_BUF, glib::Priority::DEFAULT).await.map_err(|error| {
            if is_cancelled(&error) { DavError::Cancelled } else { DavError::Transport { method, path: rel.to_string(), error } }
        })?;
        let wait = self.limit.take(b.len());
        if !wait.is_zero() {
            glib::timeout_future(wait).await;
        }
        Ok(b)
    }

    pub fn supports_chunking(&self) -> bool { self.uploads_url.is_some() }

    pub fn url(&self, rel: &str) -> String { path::url(&self.files_url, rel) }

    fn message(&self, method: &str, url: &str) -> soup::Message {
        let m = soup::Message::new(method, url).expect("URL built from a validated base");
        m.request_headers().unwrap().replace("Authorization", &self.auth);
        m
    }

    async fn send(&self, m: &soup::Message, method: &'static str, rel: &str) -> Result<gio::InputStream, DavError> {
        m.add_flags(soup::MessageFlags::COLLECT_METRICS);
        let sent = Instant::now();
        let s = self.session.send_future(m, glib::Priority::DEFAULT).await.map_err(|error| {
            if error.matches(gio::IOErrorEnum::TimedOut) {
                self.pace.overloaded();
            }
            if is_cancelled(&error) { DavError::Cancelled } else { DavError::Transport { method, path: rel.to_string(), error } }
        })?;
        if let Some(ip) = m.remote_address().and_downcast::<gio::InetSocketAddress>().and_then(|a| a.address().to_string().parse().ok()) {
            self.peer.set(Some(ip));
        }
        if matches!(status(m), 429 | 503) {
            self.pace.overloaded();
        } else if let Some(mut t) = m.metrics() {
            // Sending a larger body measures the network.
            if t.request_body_size() <= 64 * 1024 && t.response_start() > t.request_start() && t.request_start() > 0 {
                self.pace.answered(sent, Duration::from_micros(t.response_start() - t.request_start()));
            }
        }
        Ok(s)
    }

    /// The server address the last request reached.
    pub fn peer(&self) -> Option<std::net::IpAddr> {
        self.peer.get()
    }

    async fn read_all(&self, s: &gio::InputStream, method: &'static str, rel: &str) -> Result<Vec<u8>, DavError> {
        let mut out = Vec::new();
        loop {
            let b = self.read_chunk(s, method, rel).await?;
            if b.is_empty() { return Ok(out); }
            out.extend_from_slice(&b);
        }
    }

    async fn exchange(&self, m: &soup::Message, method: &'static str, rel: &str, ok: &[u32]) -> Result<(u32, Vec<u8>), DavError> {
        let s = self.send(m, method, rel).await?;
        let body = self.read_all(&s, method, rel).await?;
        let code = status(m);
        if ok.contains(&code) { Ok((code, body)) } else { Err(DavError::Status { method, path: rel.to_string(), code }) }
    }

    async fn propfind_url(&self, url: &str, root: &str, depth1: bool, rel: &str) -> Result<Vec<RemoteEntry>, DavError> {
        let m = self.message("PROPFIND", url);
        m.request_headers().unwrap().replace("Depth", if depth1 { "1" } else { "0" });
        m.set_request_body_from_bytes(Some("application/xml; charset=utf-8"), Some(&glib::Bytes::from_static(xml::PROPFIND_BODY.as_bytes())));
        let (_, body) = self.exchange(&m, "PROPFIND", rel, &[207]).await?;
        let text = String::from_utf8_lossy(&body);
        xml::parse_multistatus(&text, root).map_err(|detail| DavError::Parse { path: rel.to_string(), detail })
    }

    /// Depth 1: the collection itself (path == `rel`) plus its children.
    pub async fn list(&self, rel: &str) -> Result<Vec<RemoteEntry>, DavError> {
        self.propfind_url(&path::collection_url(&self.files_url, rel), &self.files_root, true, rel).await
    }

    pub async fn stat(&self, rel: &str) -> Result<Option<RemoteEntry>, DavError> {
        match self.propfind_url(&self.url(rel), &self.files_root, false, rel).await {
            Ok(v) => Ok(v.into_iter().find(|e| e.path == rel)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn mkcol(&self, rel: &str) -> Result<Mkcol, DavError> {
        let m = self.message("MKCOL", &path::collection_url(&self.files_url, rel));
        match self.exchange(&m, "MKCOL", rel, &[201]).await {
            Ok(_) => Ok(Mkcol::Created(m.response_headers().and_then(|h| h.one("OC-FileId")).map(|s| header_fileid(&s)))),
            Err(e) if e.status() == Some(405) => Ok(Mkcol::Exists),
            Err(e) => Err(e),
        }
    }

    /// Returns false if nothing existed at `rel`.
    pub async fn delete(&self, rel: &str, if_match: Option<&str>) -> Result<bool, DavError> {
        let m = self.message("DELETE", &self.url(rel));
        if let Some(t) = if_match { m.request_headers().unwrap().replace("If-Match", &quote_etag(t)); }
        match self.exchange(&m, "DELETE", rel, &[200, 204]).await {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn move_to(&self, from: &str, to: &str, overwrite: bool) -> Result<(), DavError> {
        let m = self.message("MOVE", &self.url(from));
        let h = m.request_headers().unwrap();
        h.replace("Destination", &self.url(to));
        h.replace("Overwrite", if overwrite { "T" } else { "F" });
        self.exchange(&m, "MOVE", from, &[201, 204]).await.map(|_| ())
    }

    pub async fn put(
        &self,
        rel: &str,
        src: &std::path::Path,
        size: u64,
        mtime: Option<i64>,
        cond: &Precondition,
        progress: &dyn Fn(u64),
    ) -> Result<PutResult, DavError> {
        let m = self.message("PUT", &self.url(rel));
        let h = m.request_headers().unwrap();
        if let Some(t) = mtime.filter(|t| *t > 0) { h.replace("X-OC-Mtime", &t.to_string()); }
        match cond {
            Precondition::IfMatch(t) => h.replace("If-Match", &quote_etag(t)),
            Precondition::IfNoneMatch => h.replace("If-None-Match", "*"),
            Precondition::None => {}
        }
        let stream = file_range_stream(src, 0, size, &self.limit)?;
        m.set_request_body(Some("application/octet-stream"), Some(&stream), size as isize);
        // Complete only once the server has answered.
        let unanswered = |n: u64| progress(n.min(size.saturating_sub(1)));
        let p = Progress::new(&unanswered, 0);
        p.done();
        let sent = Rc::new(Cell::new(0u64));
        let id = { let sent = sent.clone(); m.connect_wrote_body_data(move |_, n| sent.set(sent.get() + n as u64)) };
        let poll = watch_counter(&sent, &p);
        let r = futures_select(self.exchange(&m, "PUT", rel, &[200, 201, 204]), poll).await;
        m.disconnect(id);
        r?;
        progress(size);
        Ok(put_result(&m))
    }

    /// Nextcloud chunking v2. Chunks on the server under `transfer_id` are kept,
    /// so a repeated call with the same id resumes. The caller owns `transfer_id` validity
    /// (same file content as when it was started).
    #[allow(clippy::too_many_arguments)]
    pub async fn put_chunked(
        &self,
        rel: &str,
        src: &std::path::Path,
        size: u64,
        mtime: Option<i64>,
        cond: &Precondition,
        transfer_id: &str,
        chunk_size: u64,
        progress: &dyn Fn(u64),
    ) -> Result<PutResult, DavError> {
        let uploads = self.uploads_url.as_deref().ok_or_else(|| DavError::Parse { path: rel.into(), detail: "server has no chunking endpoint".into() })?;
        let folder = path::url(uploads, transfer_id);
        let folder_root = path::decode(path::url_path(&folder)).trim_end_matches('/').to_string();
        let dest = self.url(rel);

        let existing = match self.propfind_url(&format!("{folder}/"), &folder_root, true, rel).await {
            Ok(v) => Some(v),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e),
        };
        let mut offset = 0u64;
        let mut next = 1u32;
        match existing {
            Some(entries) => {
                let mut sizes: std::collections::HashMap<u32, u64> = entries.iter()
                    .filter(|e| !e.is_dir)
                    .filter_map(|e| e.path.parse::<u32>().ok().map(|n| (n, e.size)))
                    .collect();
                while let Some(s) = sizes.remove(&next) {
                    offset += s;
                    next += 1;
                }
                if offset > size {
                    return Err(DavError::Parse { path: rel.into(), detail: "server holds more chunk data than the file size".into() });
                }
            }
            None => {
                let m = self.message("MKCOL", &format!("{folder}/"));
                let h = m.request_headers().unwrap();
                h.replace("Destination", &dest);
                h.replace("OC-Total-Length", &size.to_string());
                self.exchange(&m, "MKCOL", rel, &[201]).await?;
            }
        }

        let p = Progress::new(progress, offset);
        p.done();
        while offset < size {
            let len = chunk_size.min(size - offset);
            let m = self.message("PUT", &format!("{folder}/{next:05}"));
            let h = m.request_headers().unwrap();
            h.replace("Destination", &dest);
            h.replace("OC-Total-Length", &size.to_string());
            h.replace("OC-Chunk-Offset", &offset.to_string());
            let stream = file_range_stream(src, offset, len, &self.limit)?;
            m.set_request_body(Some("application/octet-stream"), Some(&stream), len as isize);
            let sent = Rc::new(Cell::new(0u64));
            let id = { let sent = sent.clone(); m.connect_wrote_body_data(move |_, n| sent.set(sent.get() + n as u64)) };
            let before = p.bytes.get();
            let r = futures_select(self.exchange(&m, "PUT", rel, &[201, 204]), watch_counter(&sent, &p)).await;
            m.disconnect(id);
            r?;
            p.bytes.set(before + len);
            p.done();
            offset += len;
            next += 1;
        }

        let m = self.message("MOVE", &format!("{folder}/.file"));
        let h = m.request_headers().unwrap();
        h.replace("Destination", &dest);
        h.replace("OC-Total-Length", &size.to_string());
        if let Some(t) = mtime.filter(|t| *t > 0) { h.replace("X-OC-Mtime", &t.to_string()); }
        match cond {
            // If-Match on MOVE applies to the source; the If header targets the destination.
            Precondition::IfMatch(t) => h.replace("If", &format!("<{}> ([{}])", path::url_path(&dest), quote_etag(t))),
            // "If: <dest> (Not [*])" gets 404 from Nextcloud 35.
            Precondition::IfNoneMatch => h.replace("Overwrite", "F"),
            Precondition::None => {}
        }
        self.exchange(&m, "MOVE", rel, &[201, 204]).await?;
        p.done();
        Ok(put_result(&m))
    }

    pub async fn discard_chunks(&self, transfer_id: &str) -> Result<(), DavError> {
        let Some(uploads) = &self.uploads_url else { return Ok(()) };
        let m = self.message("DELETE", &format!("{}/", path::url(uploads, transfer_id)));
        match self.exchange(&m, "DELETE", transfer_id, &[200, 204]).await {
            Err(e) if !e.is_not_found() => Err(e),
            _ => Ok(()),
        }
    }

    /// Downloads into `dest`. When `resume_etag` is set and `dest` is non-empty, appends
    /// from its length if the server copy has that ETag; otherwise rewrites from zero.
    pub async fn get(
        &self,
        rel: &str,
        dest: &gio::File,
        resume_etag: Option<&str>,
        progress: &dyn Fn(u64),
    ) -> Result<GetResult, DavError> {
        let have = if resume_etag.is_some() {
            match dest.query_info_future("standard::size", gio::FileQueryInfoFlags::NONE, glib::Priority::DEFAULT).await {
                Ok(i) => i.size().max(0) as u64,
                Err(_) => 0,
            }
        } else { 0 };
        let m = self.message("GET", &self.url(rel));
        if have > 0 {
            let h = m.request_headers().unwrap();
            h.set_range(have as i64, -1);
            h.replace("If-Range", &quote_etag(resume_etag.unwrap()));
        }
        let s = self.send(&m, "GET", rel).await?;
        let code = status(&m);
        if code != 200 && code != 206 {
            let _ = s.close_future(glib::Priority::DEFAULT).await;
            if code == 416 && have > 0 {
                return Err(DavError::Changed { path: rel.into() });
            }
            return Err(DavError::Status { method: "GET", path: rel.into(), code });
        }
        let rh = m.response_headers().unwrap();
        let etag = rh.one("OC-ETag").or_else(|| rh.one("ETag")).and_then(|e| normalize_etag(&e));
        let mtime = rh.one("Last-Modified").and_then(|d| soup::date_time_new_from_http_string(&d)).map(|d| d.to_unix());
        let resumed = code == 206 && have > 0;
        if resumed && etag.as_deref() != resume_etag {
            let _ = s.close_future(glib::Priority::DEFAULT).await;
            return Err(DavError::Changed { path: rel.into() });
        }
        let out: gio::OutputStream = if resumed {
            dest.append_to_future(gio::FileCreateFlags::NONE, glib::Priority::DEFAULT).await.map_err(local_err)?.upcast()
        } else {
            dest.replace_future(None, false, gio::FileCreateFlags::NONE, glib::Priority::DEFAULT).await.map_err(local_err)?.upcast()
        };
        let p = Progress::new(progress, if resumed { have } else { 0 });
        loop {
            let b = self.read_chunk(&s, "GET", rel).await?;
            if b.is_empty() { break; }
            out.write_all_future(b.clone(), glib::Priority::DEFAULT).await.map_err(|(_, e)| local_err(e))?;
            p.add(b.len() as u64);
        }
        out.close_future(glib::Priority::DEFAULT).await.map_err(local_err)?;
        p.done();
        Ok(GetResult { etag, mtime, total_len: p.bytes.get(), resumed })
    }

    /// GET of an absolute URL on the same server (OCS endpoints), with the account's credentials.
    pub async fn get_url(&self, url: &str, headers: &[(&str, &str)]) -> Result<(u32, Vec<u8>), DavError> {
        self.request_url("GET", url, headers).await
    }

    pub async fn request_url(&self, method: &'static str, url: &str, headers: &[(&str, &str)]) -> Result<(u32, Vec<u8>), DavError> {
        let m = soup::Message::new(method, url).map_err(|e| DavError::Parse { path: url.into(), detail: e.to_string() })?;
        let h = m.request_headers().unwrap();
        h.replace("Authorization", &self.auth);
        for (k, v) in headers {
            h.replace(k, v);
        }
        let s = self.send(&m, method, url).await?;
        let body = self.read_all(&s, method, url).await?;
        Ok((status(&m), body))
    }

    /// Small files only; fails past `max` bytes.
    pub async fn get_bytes(&self, rel: &str, max: usize) -> Result<Vec<u8>, DavError> {
        let m = self.message("GET", &self.url(rel));
        let s = self.send(&m, "GET", rel).await?;
        let code = status(&m);
        if code != 200 {
            let _ = s.close_future(glib::Priority::DEFAULT).await;
            return Err(DavError::Status { method: "GET", path: rel.into(), code });
        }
        let mut out = Vec::new();
        loop {
            let b = self.read_chunk(&s, "GET", rel).await?;
            if b.is_empty() { return Ok(out); }
            out.extend_from_slice(&b);
            if out.len() > max {
                let _ = s.close_future(glib::Priority::DEFAULT).await;
                return Err(DavError::Parse { path: rel.into(), detail: format!("larger than {max} bytes") });
            }
        }
    }

    /// xxh3 of bytes `start..=end`.
    pub async fn hash_range(&self, rel: &str, start: u64, end: u64) -> Result<RangeHash, DavError> {
        let m = self.message("GET", &self.url(rel));
        m.request_headers().unwrap().set_range(start as i64, end as i64);
        let s = self.send(&m, "GET", rel).await?;
        match status(&m) {
            206 => {}
            200 => {
                let _ = s.close_future(glib::Priority::DEFAULT).await;
                return Ok(RangeHash::RangeIgnored);
            }
            code => return Err(DavError::Status { method: "GET", path: rel.into(), code }),
        }
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        loop {
            let b = self.read_chunk(&s, "GET", rel).await?;
            if b.is_empty() { break; }
            h.update(&b);
        }
        Ok(RangeHash::Hashed(h.digest()))
    }
}

/// Feeds `sent` into `p` until dropped. Signal handlers need 'static, `p` borrows the caller's callback.
async fn watch_counter(sent: &Cell<u64>, p: &Progress<'_>) {
    let mut reported = 0;
    loop {
        glib::timeout_future(PROGRESS_INTERVAL).await;
        let now = sent.get();
        if now != reported { p.add(now - reported); reported = now; }
    }
}

fn status(m: &soup::Message) -> u32 {
    use glib::translate::IntoGlib;
    m.status().into_glib() as u32
}

fn put_result(m: &soup::Message) -> PutResult {
    let rh = m.response_headers().unwrap();
    PutResult {
        etag: rh.one("OC-ETag").or_else(|| rh.one("ETag")).and_then(|e| normalize_etag(&e)),
        fileid: rh.one("OC-FileId").map(|s| header_fileid(&s)),
        mtime_accepted: rh.one("X-OC-MTime").is_some_and(|v| v.eq_ignore_ascii_case("accepted")),
    }
}

/// Runs `main` to completion while `side` makes progress; `side` is dropped afterwards.
async fn futures_select<T>(main: impl std::future::Future<Output = T>, side: impl std::future::Future<Output = ()>) -> T {
    use std::pin::pin;
    use std::task::Poll;
    let mut main = pin!(main);
    let mut side = pin!(side);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(v) = main.as_mut().poll(cx) { return Poll::Ready(v); }
        let _ = side.as_mut().poll(cx);
        Poll::Pending
    }).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn header_fileid_matches_propfind_form() {
        assert_eq!(super::header_fileid("00621528ociewnqoegv7"), "621528");
        assert_eq!(super::header_fileid("621528"), "621528");
        assert_eq!(super::header_fileid("abc"), "abc");
    }

    use super::*;

    #[test]
    fn etags() {
        assert_eq!(normalize_etag("\"abc\"").as_deref(), Some("abc"));
        assert_eq!(normalize_etag(" abc ").as_deref(), Some("abc"));
        assert_eq!(normalize_etag("W/\"abc\"").as_deref(), Some("W/\"abc\""));
        assert_eq!(normalize_etag("\"\""), None);
        assert_eq!(normalize_etag("\"abc-gzip\"").as_deref(), Some("abc"));
        assert!(same_version("abc", "abc-gzip") && same_version("abc", "W/\"abc\""));
        assert!(!same_version("abc", "abd-gzip"));
        assert_eq!(quote_etag("abc"), "\"abc\"");
        assert_eq!(quote_etag("W/\"abc\""), "W/\"abc\"");
    }
}
