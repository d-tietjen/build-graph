//! Loopback HTTP server for the bundled viewer, its capture data, and Rust
//! Network placement. One thread per connection with one layout job at a time.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

const FIELD_LAYOUT_PATH: &str = "/_build-graph/field-layout";
const MAX_LAYOUT_BODY: u64 = 64 * 1024 * 1024;
const MAX_CACHED_POSITIONS: usize = 8 * 1024 * 1024;

#[derive(Clone)]
struct LayoutResult {
    request_digest: [u8; 32],
    backend: &'static str,
    positions: Arc<Vec<u8>>,
}

// The layout job owns the cache slot while computing, but releases it before writing.
type LayoutCache = Mutex<Option<LayoutResult>>;

/// A "fetch-mode" `graph.html` (written for large graphs) carries an empty data
/// script and loads `graph.json` over HTTP. Detect it by that empty marker —
/// the script tag lives near the top of the document, so the first chunk is
/// enough.
pub fn needs_http(html_path: &Path) -> Result<bool> {
    let mut f =
        File::open(html_path).with_context(|| format!("opening {}", html_path.display()))?;
    let mut buf = [0u8; 64 * 1024];
    let n = f.read(&mut buf)?;
    let head = String::from_utf8_lossy(&buf[..n]);
    Ok(head.contains(r#"id="graph-data"></script>"#))
}

/// Serve `dir` on a free loopback port and open `page` in the browser.
pub fn serve_and_open(dir: &Path, page: &str) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").context("binding a loopback HTTP port")?;
    let authority = listener
        .local_addr()
        .context("reading the server address")?
        .to_string();
    let url = format!("http://{authority}/{page}?layout=rust");
    eprintln!("[build-graph] serving {} at {url}", dir.display());
    eprintln!("[build-graph] press Ctrl-C to stop the viewer server");
    if let Err(e) = crate::open_in_browser(&url) {
        eprintln!("[build-graph] could not open a browser ({e}); visit {url}");
    }
    let layouts = Arc::new(LayoutCache::default());
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let root = dir.to_path_buf();
                let authority = authority.clone();
                let layouts = Arc::clone(&layouts);
                std::thread::spawn(move || {
                    if let Err(e) = handle(s, &root, &authority, &layouts) {
                        eprintln!("[build-graph] request error: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[build-graph] connection error: {e}"),
        }
    }
    Ok(())
}

/// Handle one connection: read the request line, serve the file, close.
fn handle(
    mut stream: TcpStream,
    root: &Path,
    authority: &str,
    layouts: &LayoutCache,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    serve_request(&mut reader, &mut stream, root, authority, layouts)
}

fn serve_request(
    reader: &mut impl BufRead,
    stream: &mut impl Write,
    root: &Path,
    authority: &str,
    layouts: &LayoutCache,
) -> io::Result<()> {
    let mut headers = (&mut *reader).take(16 * 1024);
    let mut request_line = String::new();
    headers.read_line(&mut request_line)?;
    let mut request = request_line.split_whitespace();
    let method = request.next().unwrap_or("");
    let raw_path = request.next().unwrap_or("/");
    let mut length = None;
    let mut host_matches = None;
    let mut same_origin = false;
    let mut json = false;
    let mut transfer_encoding = false;
    let mut header = String::new();
    loop {
        header.clear();
        let n = headers.read_line(&mut header)?;
        if n == 0 {
            return write_status(stream, "400 Bad Request", b"incomplete request headers");
        }
        if header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.trim_end().split_once(':') {
            let value = value.trim_start();
            if name.eq_ignore_ascii_case("host") {
                if host_matches.replace(value == authority).is_some() {
                    return write_status(stream, "400 Bad Request", b"duplicate host header");
                }
            } else if name.eq_ignore_ascii_case("content-length") {
                if length.replace(value.parse::<u64>()).is_some() {
                    return write_status(stream, "400 Bad Request", b"duplicate content length");
                }
            } else if name.eq_ignore_ascii_case("origin") {
                same_origin = value.strip_prefix("http://") == Some(authority);
            } else if name.eq_ignore_ascii_case("content-type") {
                json = value.eq_ignore_ascii_case("application/json");
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                transfer_encoding = true;
            }
        }
    }
    // Apply the authority check to captures and viewer HTML as well as layout requests.
    match host_matches {
        None => return write_status(stream, "400 Bad Request", b"missing host header"),
        Some(false) => {
            return write_status(stream, "421 Misdirected Request", b"unexpected host");
        }
        Some(true) => {}
    }
    if raw_path == FIELD_LAYOUT_PATH && method == "POST" {
        if !same_origin {
            return write_status(stream, "403 Forbidden", b"same-origin requests only");
        }
        if !json || transfer_encoding {
            return write_status(
                stream,
                "415 Unsupported Media Type",
                b"expected a JSON body with a content length",
            );
        }
        let Some(Ok(length)) = length else {
            return write_status(stream, "411 Length Required", b"expected content length");
        };
        if length > MAX_LAYOUT_BODY {
            return write_status(
                stream,
                "413 Content Too Large",
                b"layout input exceeds 64 MiB",
            );
        }
        let Ok(mut job) = layouts.try_lock() else {
            // Consume the bounded upload so clients can read the busy response.
            io::copy(&mut reader.take(length), &mut io::sink())?;
            return write_status(
                stream,
                "503 Service Unavailable",
                b"another layout is running",
            );
        };
        let mut body = Vec::new();
        reader.take(length).read_to_end(&mut body)?;
        if body.len() as u64 != length {
            drop(job);
            return write_status(stream, "400 Bad Request", b"incomplete layout body");
        }
        let request_digest = Sha256::digest(&body).into();
        let layout = if let Some(cached) = job
            .as_ref()
            .filter(|cached| cached.request_digest == request_digest)
        {
            drop(body);
            cached.clone()
        } else {
            let field = match serde_json::from_slice::<crate::field_layout::Field>(&body) {
                Ok(field) if field.is_valid() => field,
                _ => {
                    drop(job);
                    return write_status(stream, "400 Bad Request", b"invalid Field topology");
                }
            };
            drop(body);
            let (backend, positions) = field.positions();
            let layout = LayoutResult {
                request_digest,
                backend,
                positions: Arc::new(positions),
            };
            // Let a Mac retry Metal on its next request if the GPU solve failed.
            if layout.positions.len() <= MAX_CACHED_POSITIONS
                && (!cfg!(target_os = "macos") || backend == "Metal")
            {
                *job = Some(layout.clone());
            }
            layout
        };
        // The client can submit its next request as soon as the response arrives.
        drop(job);
        let LayoutResult {
            backend, positions, ..
        } = layout;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nX-Build-Graph-Layout: {backend}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            positions.len()
        )?;
        return stream.write_all(&positions);
    }
    serve_path(stream, root, raw_path)
}

fn serve_path(stream: &mut impl Write, root: &Path, raw_path: &str) -> io::Result<()> {
    let without_query = raw_path.split('?').next().unwrap_or("");
    let rel = without_query.trim_start_matches('/');
    let rel = if rel.is_empty() { "graph.html" } else { rel };
    // Refuse path traversal — only files under `root` are served.
    if Path::new(rel)
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return write_status(stream, "403 Forbidden", b"forbidden");
    }
    let path = root.join(rel);
    match File::open(&path) {
        Ok(mut file) => {
            if raw_path == "/graph.html?layout=rust" {
                let mut head = [0; 4096];
                let length = file.read(&mut head)?;
                let marker = r#"<meta name="build-graph-layout" content="rust-v2" />"#;
                if !String::from_utf8_lossy(&head[..length]).contains(marker) {
                    if let Some(capture) = build_graph::output::find_graph(root) {
                        let compressed = capture.extension().is_some_and(|ext| ext == "gz");
                        let html =
                            build_graph::output::external_viewer_html("build-graph", compressed);
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            html.len()
                        )?;
                        return stream.write_all(html.as_bytes());
                    }
                }
                file.rewind()?;
            }
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
                content_type(&path)
            );
            stream.write_all(head.as_bytes())?;
            io::copy(&mut file, stream)?;
            Ok(())
        }
        Err(_) => write_status(stream, "404 Not Found", b"not found"),
    }
}

fn write_status(stream: &mut impl Write, status: &str, body: &[u8]) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        // Serve the gzip data as an opaque payload (no `Content-Encoding: gzip`):
        // the viewer inflates it itself, so we must not let the browser auto-
        // decode it first (that would leave the viewer decompressing plain JSON).
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "127.0.0.1:8080";
    const ORIGIN: &str = "http://127.0.0.1:8080";
    const EMPTY_FIELD: &str = r#"{"nodes":[],"edges":[]}"#;

    fn layout_request_text(body: &str, origin: &str) -> String {
        format!(
            "POST {FIELD_LAYOUT_PATH} HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nOrigin: {origin}\r\n\r\n{body}",
            body.len()
        )
    }

    fn layout_request(body: &str, origin: &str) -> Vec<u8> {
        let request = layout_request_text(body, origin);
        run_request(&request, Path::new("."))
    }

    fn run_request(request: &str, root: &Path) -> Vec<u8> {
        run_request_with_cache(request, root, &LayoutCache::default())
    }

    fn run_request_with_cache(request: &str, root: &Path, layouts: &LayoutCache) -> Vec<u8> {
        let mut response = Vec::new();
        serve_request(&mut request.as_bytes(), &mut response, root, HOST, layouts).unwrap();
        response
    }

    #[test]
    fn rejects_host_headers_that_do_not_match_the_loopback_listener() {
        for (headers, status) in [
            ("", "400 Bad Request"),
            ("Host: unexpected.invalid\r\n", "421 Misdirected Request"),
            ("Host: 127.0.0.1:8081\r\n", "421 Misdirected Request"),
            (
                "Host: 127.0.0.1:8080\r\nhOsT: unexpected.invalid\r\n",
                "400 Bad Request",
            ),
        ] {
            for path in ["/graph.html?layout=rust", "/graph.json.gz"] {
                let request = format!("GET {path} HTTP/1.1\r\n{headers}\r\n");
                let response = run_request(&request, Path::new("."));
                assert!(
                    response.starts_with(format!("HTTP/1.1 {status}").as_bytes()),
                    "{path} {headers:?}"
                );
            }
            let request = layout_request_text(EMPTY_FIELD, ORIGIN)
                .replace(&format!("Host: {HOST}\r\n"), headers);
            let response = run_request(&request, Path::new("."));
            assert!(
                response.starts_with(format!("HTTP/1.1 {status}").as_bytes()),
                "{headers:?}"
            );
        }
    }

    #[test]
    fn field_layout_releases_the_permit_before_the_response_can_be_read() {
        struct FollowupWriter<'a> {
            layouts: &'a LayoutCache,
            response: Vec<u8>,
            followup: Vec<u8>,
        }
        impl Write for FollowupWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.response.is_empty() {
                    serve_request(
                        &mut layout_request_text(EMPTY_FIELD, ORIGIN).as_bytes(),
                        &mut self.followup,
                        Path::new("."),
                        HOST,
                        self.layouts,
                    )?;
                }
                self.response.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let layouts = LayoutCache::default();
        let mut writer = FollowupWriter {
            layouts: &layouts,
            response: Vec::new(),
            followup: Vec::new(),
        };
        serve_request(
            &mut layout_request_text(EMPTY_FIELD, ORIGIN).as_bytes(),
            &mut writer,
            Path::new("."),
            HOST,
            &layouts,
        )
        .unwrap();
        assert!(writer.response.starts_with(b"HTTP/1.1 200 OK"));
        assert!(writer.followup.starts_with(b"HTTP/1.1 200 OK"));
    }

    #[test]
    fn busy_field_layout_consumes_the_body_before_rejecting_it() {
        let layouts = LayoutCache::default();
        let _job = layouts.lock().unwrap();
        let request = layout_request_text(EMPTY_FIELD, ORIGIN);
        let mut reader = request.as_bytes();
        let mut response = Vec::new();
        serve_request(&mut reader, &mut response, Path::new("."), HOST, &layouts).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 503"));
        assert!(reader.is_empty());
    }

    #[test]
    fn field_layout_reuses_only_a_complete_matching_request() {
        let body = r#"{"nodes":[{"group":"a"},{"group":"b"}],"edges":[{"source":0,"target":1}]}"#;
        let changed = body.replace("\"target\":1", "\"target\":0");
        let positions = Arc::new([123.0_f32.to_le_bytes(); 4].concat());
        let layouts = Mutex::new(Some(LayoutResult {
            request_digest: Sha256::digest(body.as_bytes()).into(),
            backend: "Metal",
            positions: Arc::clone(&positions),
        }));
        let send = |request: &str| run_request_with_cache(request, Path::new("."), &layouts);
        let request = layout_request_text(body, ORIGIN);
        let cached = send(&request);
        assert!(cached.starts_with(b"HTTP/1.1 200 OK"));
        assert!(cached.ends_with(&positions));

        let truncated = request.replace(
            &format!("Content-Length: {}\r\n", body.len()),
            &format!("Content-Length: {}\r\n", body.len() + 1),
        );
        assert!(send(&truncated).starts_with(b"HTTP/1.1 400"));
        assert!(
            send(&layout_request_text(body, "https://example.com")).starts_with(b"HTTP/1.1 403")
        );
        let changed_request = layout_request_text(&changed, ORIGIN);
        let fresh = send(&changed_request);
        assert!(fresh.starts_with(b"HTTP/1.1 200 OK"));
        assert_ne!(fresh, cached);
        assert_eq!(send(&changed_request), fresh);
    }

    #[test]
    fn field_layout_returns_float32_positions_for_the_full_graph() {
        let response = layout_request(
            r#"{"nodes":[{"group":"a"},{"group":"b"},{"group":"a"}],"edges":[{"source":0,"target":1}]}"#,
            "http://127.0.0.1:8080",
        );
        let end = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let header = std::str::from_utf8(&response[..end]).unwrap();
        assert!(header.starts_with("HTTP/1.1 200 OK"));
        assert!(header.contains("Content-Length: 24\r\n"));
        assert!(
            header.contains("X-Build-Graph-Layout: CPU")
                || header.contains("X-Build-Graph-Layout: Metal")
        );
        let points = &response[end + 4..];
        assert_eq!(points.len(), 24);
        assert!(points.chunks_exact(4).all(|bytes| {
            let value = f32::from_le_bytes(bytes.try_into().unwrap());
            (0.0..=8192.0).contains(&value)
        }));
    }

    #[test]
    fn field_layout_rejects_an_invalid_edge_or_another_origin() {
        let body = r#"{"nodes":[{"group":"a"}],"edges":[{"source":0,"target":1}]}"#;
        assert!(layout_request(body, "http://127.0.0.1:8080").starts_with(b"HTTP/1.1 400"));
        assert!(layout_request(body, "https://example.com").starts_with(b"HTTP/1.1 403"));
    }

    #[test]
    fn viewing_an_older_capture_uses_the_current_bundle() {
        let dir =
            std::env::temp_dir().join(format!("build-graph-legacy-view-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("graph.html"), "<title>Older capture</title>").unwrap();
        std::fs::write(dir.join("graph.json"), r#"{"nodes":[],"edges":[]}"#).unwrap();
        let response = run_request(
            &format!("GET /graph.html?layout=rust HTTP/1.1\r\nhOsT: {HOST}\r\n\r\n"),
            &dir,
        );
        let capture = run_request(
            &format!("GET /graph.json HTTP/1.1\r\nHost: {HOST}\r\n\r\n"),
            &dir,
        );
        std::fs::remove_file(dir.join("graph.html")).unwrap();
        std::fs::remove_file(dir.join("graph.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert!(capture.starts_with(b"HTTP/1.1 200 OK"));
        assert!(capture.ends_with(br#"{"nodes":[],"edges":[]}"#));
        let html = String::from_utf8(response).unwrap();
        assert!(html.starts_with("HTTP/1.1 200 OK"));
        assert!(html.contains("function requestRustFieldLayout"));
        assert!(html.contains(r#"id="graph-data"></script>"#));
        assert!(html.contains(r#"var GRAPH_SRC = "graph.json""#));
    }
}
