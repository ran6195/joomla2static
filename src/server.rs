//! Lightweight local HTTP/1.1 static preview server for verifying crawled output.

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tracing::{info, warn};

/// Starts a local HTTP preview server serving `root_dir` on `127.0.0.1:<port>`.
pub async fn serve_directory(root_dir: &Path, port: u16) -> anyhow::Result<()> {
    if !root_dir.exists() || !root_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            root_dir.display()
        );
    }

    let root = Arc::new(
        tokio::fs::canonicalize(root_dir)
            .await
            .with_context(|| format!("failed to resolve '{}'", root_dir.display()))?,
    );

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind preview server on http://{addr}"))?;

    let local_addr = listener
        .local_addr()
        .context("failed to read local bound address")?;

    println!("Preview server avviato su http://{local_addr}");
    println!("Directory servita: {}", root.display());
    println!("Premi Ctrl+C per fermare il server.\n");

    serve_listener(listener, root).await
}

/// Runs the accept loop on an already-bound [`TcpListener`] (also used by tests).
pub async fn serve_listener(listener: TcpListener, root: Arc<PathBuf>) -> anyhow::Result<()> {
    loop {
        let (stream, _peer) = listener
            .accept()
            .await
            .context("failed to accept incoming HTTP connection")?;
        let root_clone = Arc::clone(&root);
        tokio::spawn(async move {
            if let Err(err) = handle_connection(stream, &root_clone).await {
                warn!(error = %err, "preview server connection error");
            }
        });
    }
}

async fn handle_connection(stream: TcpStream, root: &Path) -> anyhow::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let bytes_read = reader.read_line(&mut request_line).await?;
    if bytes_read == 0 {
        return Ok(());
    }

    // Drain remaining HTTP request headers.
    let mut header_line = String::new();
    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
    }

    let mut stream = reader.into_inner();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");

    if !matches!(method, "GET" | "HEAD") {
        warn!(method, target = raw_target, status = 405, "method not allowed");
        write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
            method == "HEAD",
            None,
        )
        .await?;
        return Ok(());
    }

    let path_only = raw_target.split('?').next().unwrap_or("/");
    let decoded = match percent_decode(path_only) {
        Some(p) => p,
        None => {
            warn!(target = raw_target, status = 400, "invalid percent-encoding");
            write_response(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                b"Bad Request",
                method == "HEAD",
                None,
            )
            .await?;
            return Ok(());
        }
    };

    let Some(rel_path) = sanitize_url_path(&decoded) else {
        warn!(target = raw_target, status = 403, "blocked path traversal attempt");
        write_response(
            &mut stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            b"Forbidden",
            method == "HEAD",
            None,
        )
        .await?;
        return Ok(());
    };

    let candidate = root.join(&rel_path);

    // Redirect `/dir` -> `/dir/` when `dir/index.html` exists so relative URLs resolve properly.
    if !decoded.ends_with('/') && candidate.is_dir() && candidate.join("index.html").is_file() {
        let location = format!("{path_only}/");
        info!(method, path = path_only, status = 301, location = %location, "redirecting SEF directory");
        write_response(
            &mut stream,
            "301 Moved Permanently",
            "text/plain; charset=utf-8",
            b"",
            method == "HEAD",
            Some(&location),
        )
        .await?;
        return Ok(());
    }

    let file_path = if candidate.is_dir() {
        candidate.join("index.html")
    } else {
        candidate
    };

    if !file_path.is_file() {
        warn!(method, path = path_only, status = 404, "missing local resource");
        write_response(
            &mut stream,
            "404 Not Found",
            "text/html; charset=utf-8",
            b"<h1>404 Not Found</h1>",
            method == "HEAD",
            None,
        )
        .await?;
        return Ok(());
    }

    // Final canonical containment check against symlink escapes.
    let canonical_file = match tokio::fs::canonicalize(&file_path).await {
        Ok(p) if p.starts_with(root) => p,
        _ => {
            warn!(target = raw_target, status = 403, "blocked symlink escape");
            write_response(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                b"Forbidden",
                method == "HEAD",
                None,
            )
            .await?;
            return Ok(());
        }
    };

    let body = tokio::fs::read(&canonical_file).await?;
    let content_type = guess_content_type(&canonical_file);

    info!(
        method,
        path = path_only,
        status = 200,
        bytes = body.len(),
        "served file"
    );

    write_response(
        &mut stream,
        "200 OK",
        content_type,
        &body,
        method == "HEAD",
        None,
    )
    .await?;

    Ok(())
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
    location: Option<&str>,
) -> anyhow::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(loc) = location {
        header.push_str(&format!("Location: {loc}\r\n"));
    }
    header.push_str("\r\n");

    stream.write_all(header.as_bytes()).await?;
    if !head_only && !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

fn sanitize_url_path(decoded: &str) -> Option<PathBuf> {
    let trimmed = decoded.trim_start_matches('/');
    let mut out = PathBuf::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains('\\') || segment.contains('\0') {
            return None;
        }
        out.push(segment);
    }

    if out
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }

    Some(out)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn guess_content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("xml") => "application/xml; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("eot") => "application/vnd.ms-fontobject",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("txt") => "text/plain; charset=utf-8",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn serves_sef_pages_assets_and_blocks_traversal() {
        let dir = TempDir::new().expect("temp dir");
        tokio::fs::write(dir.path().join("index.html"), "<h1>Home</h1>")
            .await
            .expect("write home");
        tokio::fs::create_dir_all(dir.path().join("servizi/consulenza"))
            .await
            .expect("mkdir");
        tokio::fs::write(
            dir.path().join("servizi/consulenza/index.html"),
            "<h1>Consulenza</h1>",
        )
        .await
        .expect("write sef page");
        tokio::fs::write(dir.path().join("style.css"), "body{color:red;}")
            .await
            .expect("write css");

        let root = Arc::new(tokio::fs::canonicalize(dir.path()).await.expect("canon"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server_task = tokio::spawn(async move {
            let _ = serve_listener(listener, root).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");

        // Root index.html
        let resp = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("get root");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.expect("body"), "<h1>Home</h1>");

        // SEF path without trailing slash redirects to trailing slash
        let resp = client
            .get(format!("http://{addr}/servizi/consulenza"))
            .send()
            .await
            .expect("get sef no slash");
        assert_eq!(resp.status(), 301);
        assert_eq!(
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/servizi/consulenza/")
        );

        // SEF path with trailing slash serves index.html
        let resp = client
            .get(format!("http://{addr}/servizi/consulenza/"))
            .send()
            .await
            .expect("get sef");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.expect("body"), "<h1>Consulenza</h1>");

        // CSS asset with query string cache-buster
        let resp = client
            .get(format!("http://{addr}/style.css?v=123"))
            .send()
            .await
            .expect("get css");
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/css; charset=utf-8")
        );

        // Missing file -> 404
        let resp = client
            .get(format!("http://{addr}/missing.png"))
            .send()
            .await
            .expect("get missing");
        assert_eq!(resp.status(), 404);

        server_task.abort();
    }
}
