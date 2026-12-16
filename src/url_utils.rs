//! URL normalization, same-site validation, exclusion filtering, and local path mapping.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use regex::Regex;
use url::Url;

use crate::cli::{DynamicPageMapping, LinkMode};
use crate::error::{AppError, AppResult};

/// Query parameters stripped during URL normalization (tracking / session noise).
const STRIPPED_QUERY_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "msclkid",
    "yclid",
    "mc_cid",
    "mc_eid",
    "_ga",
    "_gl",
];

/// Dynamic server-side script extensions whose query strings identify distinct generated assets
/// or whose HTML pages can be rewritten cleanly to `.html` / directory paths in generic mode.
const DYNAMIC_SCRIPT_EXTENSIONS: &[&str] = &[
    "php", "phtml", "asp", "aspx", "jsp", "cfm", "cgi", "do", "action",
];

/// Filenames treated as directory index documents in generic dynamic-page mapping modes.
const DIRECTORY_INDEX_FILENAMES: &[&str] = &[
    "index.php",
    "index.phtml",
    "index.asp",
    "index.aspx",
    "index.jsp",
    "index.cfm",
    "index.html",
    "index.htm",
    "default.asp",
    "default.aspx",
    "default.html",
    "default.htm",
];

/// File extensions treated as static assets rather than SEF HTML routes.
const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    "css", "js", "mjs", "cjs", "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "avif", "bmp",
    "tif", "tiff", "woff", "woff2", "ttf", "otf", "eot", "pdf", "doc", "docx", "xls", "xlsx",
    "ppt", "pptx", "zip", "tar", "gz", "mp4", "webm", "ogg", "mp3", "wav", "m4a", "json", "xml",
    "txt", "csv", "map", "webmanifest",
];

/// Returns a canonicalized host string where an optional leading `www.` is stripped.
///
/// This ensures `www.example.com` and `example.com` are treated as the same host.
pub fn canonical_host(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    match lower.strip_prefix("www.") {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => lower,
    }
}

/// Checks whether `candidate` belongs to the same site as `base`.
///
/// - Only `http` and `https` schemes are accepted.
/// - `www.example.com` and `example.com` are treated as identical.
/// - Standard ports (80 for http, 443 for https) are considered equivalent across http/https;
///   non-standard ports (e.g. local test servers) must match exactly.
pub fn is_same_site(base: &Url, candidate: &Url) -> bool {
    if !matches!(candidate.scheme(), "http" | "https") {
        return false;
    }

    let (Some(base_host), Some(cand_host)) = (base.host_str(), candidate.host_str()) else {
        return false;
    };

    if canonical_host(base_host) != canonical_host(cand_host) {
        return false;
    }

    // If either uses a custom (non-default) port, ports must match exactly.
    match (base.port(), candidate.port()) {
        (None, None) => true,
        (Some(p1), Some(p2)) => p1 == p2,
        _ => false,
    }
}

/// Normalizes a same-site URL for deduplication and canonical storage.
///
/// - Aligns scheme, host, and port to `base` (so `http://www.example.com/a` and
///   `https://example.com/a` resolve to the same canonical URL).
/// - Removes URL fragments (`#...`).
/// - Collapses repeated slashes in the path and trims trailing slashes on non-root paths.
/// - Drops tracking query parameters (`utm_*`, `fbclid`, `gclid`, etc.) and sorts remaining
///   parameters deterministically.
pub fn normalize_url(base: &Url, candidate: &Url) -> Option<Url> {
    if !is_same_site(base, candidate) {
        return None;
    }

    let mut normalized = candidate.clone();
    normalized.set_fragment(None);

    // Canonicalize scheme, host, and port to match `base`.
    if normalized.set_scheme(base.scheme()).is_err() {
        return None;
    }
    if let Some(host) = base.host_str()
        && normalized.set_host(Some(host)).is_err()
    {
        return None;
    }
    if normalized.set_port(base.port()).is_err() {
        return None;
    }

    // Normalize path: collapse multiple slashes, remove trailing slash (except root "/").
    let collapsed = collapse_slashes(normalized.path());
    let clean_path = if collapsed.len() > 1 {
        collapsed.trim_end_matches('/')
    } else {
        collapsed.as_str()
    };
    normalized.set_path(clean_path);

    // Filter and sort query parameters deterministically, while preserving verbatim
    // query strings on signed/dynamic endpoints (e.g. YOOtheme `com_ajax` with `hash=`)
    // that may fail signature validation if reordered or re-encoded.
    if normalized.query().is_some() {
        let is_signed_endpoint = normalized.query_pairs().any(|(k, _)| {
            let kl = k.to_ascii_lowercase();
            matches!(kl.as_str(), "hash" | "sig" | "signature" | "hmac")
        });

        if !is_signed_endpoint {
            let mut params: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (k, v) in normalized.query_pairs() {
                let key_lower = k.to_ascii_lowercase();
                if key_lower.starts_with("utm_")
                    || STRIPPED_QUERY_PARAMS.contains(&key_lower.as_str())
                {
                    continue;
                }
                params
                    .entry(k.into_owned())
                    .or_default()
                    .push(v.into_owned());
            }

            if params.is_empty() {
                normalized.set_query(None);
            } else {
                let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                for (k, mut values) in params {
                    values.sort();
                    for v in values {
                        if v.is_empty() {
                            serializer.append_key_only(&k);
                        } else {
                            serializer.append_pair(&k, &v);
                        }
                    }
                }
                let encoded = serializer.finish();
                normalized.set_query(Some(&encoded));
            }
        }
    }

    Some(normalized)
}

/// Resolves a raw `href` / `src` reference against `current_url` and normalizes it if same-site.
///
/// Returns `Ok(Some((normalized_url, fragment)))` for valid same-site HTTP(S) links,
/// or `Ok(None)` for external links, `mailto:`, `tel:`, `javascript:`, `data:`, or fragment-only links.
pub fn resolve_same_site_url(
    base: &Url,
    current_url: &Url,
    raw_ref: &str,
) -> Option<(Url, Option<String>)> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
    {
        return None;
    }

    let joined = current_url.join(trimmed).ok()?;
    let fragment = joined.fragment().map(ToOwned::to_owned);
    let normalized = normalize_url(base, &joined)?;
    Some((normalized, fragment))
}

/// Checks whether a URL matches any configured exclusion regex (tested against `path` or `path?query`).
pub fn is_excluded(url: &Url, exclude_patterns: &[Regex]) -> bool {
    if exclude_patterns.is_empty() {
        return false;
    }

    let target = match url.query() {
        Some(q) if !q.is_empty() => format!("{}?{}", url.path(), q),
        _ => url.path().to_string(),
    };

    exclude_patterns.iter().any(|re| re.is_match(&target))
}

/// Heuristic check: returns `true` if the URL path ends with a known static asset extension.
pub fn looks_like_asset_path(url: &Url) -> bool {
    let path = url.path();
    let Some(last_segment) = path.rsplit('/').next() else {
        return false;
    };
    let Some((_, ext)) = last_segment.rsplit_once('.') else {
        return false;
    };
    STATIC_ASSET_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

/// Maps a URL to a safe, relative filesystem path inside the output directory.
///
/// Rules:
/// - For HTML pages (`is_html = true`):
///   - `/` or `/index.php` -> `index.html`
///   - `/servizi/consulenza` -> `servizi/consulenza/index.html` (Joomla SEF URL)
///   - `/chi-siamo.html` -> `chi-siamo.html`
///   - Query strings (e.g. `?start=10`) are isolated under a deterministic `_q_<hash>` directory
///     so paginated or filtered views do not overwrite the base page.
/// - For non-HTML assets (`is_html = false`):
///   - Preserves path structure (e.g. `templates/site/css/style.css`).
///   - Strips cache-busting query strings when a file extension is present; otherwise encodes
///     a deterministic hash suffix so dynamically served assets remain unique.
pub fn url_to_local_path(url: &Url, is_html: bool) -> AppResult<PathBuf> {
    url_to_local_path_with_mapping(url, is_html, DynamicPageMapping::Preserve)
}

/// Maps a URL to a safe, relative filesystem path inside the output directory, honoring
/// `dynamic_mapping` for server-side HTML extensions (`.php`, `.asp`, `.aspx`, `.jsp`, etc.).
pub fn url_to_local_path_with_mapping(
    url: &Url,
    is_html: bool,
    dynamic_mapping: DynamicPageMapping,
) -> AppResult<PathBuf> {
    let raw_segments = extract_safe_segments(url.path())?;
    let query = url.query().filter(|q| !q.is_empty());

    let rel_path = if is_html {
        map_html_path(raw_segments, query, dynamic_mapping)
    } else {
        map_asset_path(raw_segments, query)
    };

    validate_relative_path(&rel_path)?;
    Ok(rel_path)
}

/// Result of resolving a local HTML/CSS reference relative to a document inside the output directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRef {
    /// External URL, non-file URI scheme (`mailto:`, `tel:`, `javascript:`, `data:`, ...),
    /// empty reference, or same-document fragment/query-only reference.
    Ignored,
    /// Path escaped above the output directory root or contained illegal path characters.
    Invalid,
    /// Valid local path inside the static output directory.
    Local {
        /// Relative path inside the output directory (trailing `/` resolved to `.../index.html`).
        path: PathBuf,
        /// `true` if the raw reference ended with `/` (or resolved to site root `/`).
        trailing_slash: bool,
        /// Optional query string without leading `?`.
        query: Option<String>,
        /// Optional URL fragment without leading `#`.
        fragment: Option<String>,
    },
}

/// Resolves an already-rewritten (or static) local `href` / `src` / CSS `url(...)` reference
/// relative to `doc_rel_path` inside the static output directory.
pub fn resolve_local_ref(doc_rel_path: &Path, raw_ref: &str) -> LocalRef {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return LocalRef::Ignored;
    }

    // Ignore any RFC 3986 URI scheme (http:, https:, mailto:, tel:, javascript:, data:, etc.).
    if has_uri_scheme(trimmed) {
        return LocalRef::Ignored;
    }

    let (before_frag, fragment) = match trimmed.split_once('#') {
        Some((before, frag)) => (
            before,
            if frag.is_empty() {
                None
            } else {
                Some(frag.to_string())
            },
        ),
        None => (trimmed, None),
    };

    let (path_part, query) = match before_frag.split_once('?') {
        Some((p, q)) => (
            p,
            if q.is_empty() {
                None
            } else {
                Some(q.to_string())
            },
        ),
        None => (before_frag, None),
    };

    if path_part.is_empty() {
        return LocalRef::Ignored;
    }

    let is_root_relative = path_part.starts_with('/');
    let trailing_slash = path_part.ends_with('/');

    let mut parts: Vec<String> = if is_root_relative {
        Vec::new()
    } else {
        doc_rel_path
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|c| match c {
                Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect()
    };

    for raw_seg in path_part.split('/') {
        if raw_seg.is_empty() || raw_seg == "." {
            continue;
        }
        let decoded = percent_decode_segment(raw_seg).unwrap_or_else(|| raw_seg.to_string());
        if decoded == ".." {
            if parts.pop().is_none() {
                return LocalRef::Invalid;
            }
            continue;
        }
        if decoded == "." {
            continue;
        }
        if decoded.contains('\0') || decoded.contains('/') || decoded.contains('\\') {
            return LocalRef::Invalid;
        }
        parts.push(decoded);
    }

    let mut path: PathBuf = parts.into_iter().collect();
    if path.as_os_str().is_empty() || trailing_slash {
        path.push("index.html");
    }

    LocalRef::Local {
        path,
        trailing_slash,
        query,
        fragment,
    }
}

fn has_uri_scheme(input: &str) -> bool {
    let Some(colon_idx) = input.find(':') else {
        return false;
    };
    let prefix = &input[..colon_idx];
    if prefix.is_empty() || prefix.contains(['/', '?', '#']) {
        return false;
    }
    let bytes = prefix.as_bytes();
    bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Computes the rewritten URL string pointing to `target_path` from `current_doc_path`.
pub fn to_rewritten_url(
    target_path: &Path,
    current_doc_path: &Path,
    link_mode: LinkMode,
    fragment: Option<&str>,
) -> String {
    let base_href = match link_mode {
        LinkMode::RootRelative => format_root_relative(target_path),
        LinkMode::Relative => format_relative(target_path, current_doc_path),
    };

    match fragment {
        Some(frag) if !frag.is_empty() => format!("{base_href}#{frag}"),
        _ => base_href,
    }
}

/// Formats a local relative path as a clean root-relative URL.
///
/// - `index.html` -> `/`
/// - `servizi/consulenza/index.html` -> `/servizi/consulenza/`
/// - `assets/app.css` -> `/assets/app.css`
fn format_root_relative(target_path: &Path) -> String {
    let encoded_segments = encode_path_segments(target_path);
    if encoded_segments.len() == 1 && encoded_segments[0] == "index.html" {
        return "/".to_string();
    }
    if encoded_segments.last().map(String::as_str) == Some("index.html") {
        let dir = encoded_segments[..encoded_segments.len() - 1].join("/");
        return format!("/{dir}/");
    }
    format!("/{}", encoded_segments.join("/"))
}

/// Computes a relative URL from `current_doc_path`'s directory to `target_path`.
fn format_relative(target_path: &Path, current_doc_path: &Path) -> String {
    let from_dir = current_doc_path.parent().unwrap_or_else(|| Path::new(""));
    let from_parts: Vec<&str> = from_dir
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();

    let to_parts: Vec<&str> = target_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();

    let common_len = from_parts
        .iter()
        .zip(to_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let mut rel_parts: Vec<String> = vec!["..".to_string(); from_parts.len() - common_len];
    for seg in &to_parts[common_len..] {
        rel_parts.push(percent_encode_segment(seg));
    }

    if rel_parts.is_empty() {
        return "index.html".to_string();
    }

    rel_parts.join("/")
}

fn is_directory_index_filename(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    DIRECTORY_INDEX_FILENAMES.contains(&lower.as_str())
}

fn strip_dynamic_page_extension(segment: &str) -> Option<&str> {
    let (stem, ext) = segment.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    if DYNAMIC_SCRIPT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) {
        Some(stem)
    } else {
        None
    }
}

fn map_html_path(
    mut segments: Vec<String>,
    query: Option<&str>,
    dynamic_mapping: DynamicPageMapping,
) -> PathBuf {
    let is_root_index = segments.is_empty()
        || (segments.len() == 1
            && if dynamic_mapping == DynamicPageMapping::Preserve {
                segments[0].eq_ignore_ascii_case("index.php")
            } else {
                is_directory_index_filename(&segments[0])
            });

    if is_root_index {
        return match query {
            Some(q) => PathBuf::from(format!("_q_{}", stable_short_hash(q))).join("index.html"),
            None => PathBuf::from("index.html"),
        };
    }

    // Strip front-controller `/index.php/...` prefix if present in SEF paths.
    if segments[0].eq_ignore_ascii_case("index.php") {
        segments.remove(0);
    }

    if dynamic_mapping != DynamicPageMapping::Preserve
        && segments
            .last()
            .is_some_and(|last| is_directory_index_filename(last))
    {
        segments.pop();
        if segments.is_empty() {
            return match query {
                Some(q) => {
                    PathBuf::from(format!("_q_{}", stable_short_hash(q))).join("index.html")
                }
                None => PathBuf::from("index.html"),
            };
        }
        let mut path: PathBuf = segments.into_iter().collect();
        if let Some(q) = query {
            path.push(format!("_q_{}", stable_short_hash(q)));
        }
        path.push("index.html");
        return path;
    }

    if let Some(q) = query {
        if dynamic_mapping != DynamicPageMapping::Preserve
            && let Some(last) = segments.last_mut()
            && let Some(stem) = strip_dynamic_page_extension(last)
        {
            *last = stem.to_string();
        }
        let mut path: PathBuf = segments.into_iter().collect();
        path.push(format!("_q_{}", stable_short_hash(q)));
        path.push("index.html");
        return path;
    }

    if let Some(last) = segments.last() {
        let lower = last.to_ascii_lowercase();
        if lower.ends_with(".html") || lower.ends_with(".htm") {
            return segments.into_iter().collect();
        }
    }

    if dynamic_mapping != DynamicPageMapping::Preserve
        && let Some(last) = segments.last_mut()
        && let Some(stem) = strip_dynamic_page_extension(last)
    {
        match dynamic_mapping {
            DynamicPageMapping::Html => {
                *last = format!("{stem}.html");
                return segments.into_iter().collect();
            }
            DynamicPageMapping::Dir => {
                *last = stem.to_string();
                let mut path: PathBuf = segments.into_iter().collect();
                path.push("index.html");
                return path;
            }
            DynamicPageMapping::Preserve => {}
        }
    }

    let mut path: PathBuf = segments.into_iter().collect();
    path.push("index.html");
    path
}

fn map_asset_path(mut segments: Vec<String>, query: Option<&str>) -> PathBuf {
    if segments.is_empty() {
        let name = match query {
            Some(q) => format!("asset_{}", stable_short_hash(q)),
            None => "asset".to_string(),
        };
        return PathBuf::from(name);
    }

    let last_ext = segments
        .last()
        .and_then(|s| s.rsplit_once('.'))
        .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase());

    let is_dynamic_script = last_ext
        .as_deref()
        .is_some_and(|ext| DYNAMIC_SCRIPT_EXTENSIONS.contains(&ext));

    if is_dynamic_script && let Some(q) = query {
        // Handle YOOtheme Pro & similar dynamic cache endpoints (e.g. `p=cache/41/img.webp`).
        if let Some(cache_path) = extract_dynamic_cache_asset_path(q) {
            return cache_path;
        }

        let ext = infer_asset_extension_from_query(q);
        if let Some(last) = segments.last_mut() {
            let stem = last
                .rsplit_once('.')
                .map_or(last.as_str(), |(s, _)| s)
                .to_string();
            *last = match ext {
                Some(e) => format!("{stem}_{}.{e}", stable_short_hash(q)),
                None => format!("{stem}_{}", stable_short_hash(q)),
            };
        }
        return segments.into_iter().collect();
    }

    if last_ext.is_none()
        && let Some(q) = query
        && let Some(last) = segments.last_mut()
    {
        last.push_str(&format!("_{}", stable_short_hash(q)));
    }

    segments.into_iter().collect()
}

/// Extracts a clean local path for dynamic image-cache query strings such as YOOtheme Pro's
/// `/index.php?option=com_ajax&p=cache/41/image-41d4d24d.webp&...`.
fn extract_dynamic_cache_asset_path(query: &str) -> Option<PathBuf> {
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == "p" {
            let mut segs = extract_safe_segments(&v).ok()?;
            let has_static_ext = segs
                .last()
                .and_then(|s| s.rsplit_once('.'))
                .is_some_and(|(_, ext)| {
                    STATIC_ASSET_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
                });
            if !has_static_ext {
                return None;
            }
            if segs.first().is_some_and(|s| s.eq_ignore_ascii_case("cache")) {
                segs.remove(0);
            }
            let mut path = PathBuf::from("_cache");
            for seg in segs {
                path.push(seg);
            }
            return Some(path);
        }
    }
    None
}

/// Best-effort static file extension inference for generic dynamic PHP asset endpoints.
fn infer_asset_extension_from_query(query: &str) -> Option<&'static str> {
    let mut from_src: Option<&'static str> = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let key = k.to_ascii_lowercase();
        let val = v.to_ascii_lowercase();
        if matches!(key.as_str(), "type" | "format" | "ext") {
            let first = val.split(',').next().unwrap_or("");
            if let Some(&ext) = STATIC_ASSET_EXTENSIONS.iter().find(|&&e| e == first) {
                return Some(ext);
            }
        }
        if key == "src"
            && let Some((_, ext)) = val.rsplit_once('.')
            && let Some(&matched) = STATIC_ASSET_EXTENSIONS.iter().find(|&&e| e == ext)
        {
            from_src = Some(matched);
        }
    }
    from_src
}

fn collapse_slashes(path: &str) -> String {
    let mut out = String::with_capacity(path.len().max(1));
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
            }
            prev_slash = true;
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn extract_safe_segments(path: &str) -> AppResult<Vec<String>> {
    let mut segments = Vec::new();
    for raw in path.split('/') {
        if raw.is_empty() || raw == "." {
            continue;
        }
        let decoded = percent_decode_segment(raw).unwrap_or_else(|| raw.to_string());
        if decoded == ".."
            || decoded == "."
            || decoded.contains('\0')
            || decoded.contains('/')
            || decoded.contains('\\')
        {
            return Err(AppError::PathTraversal {
                path: path.to_string(),
            });
        }
        let sanitized = sanitize_segment(&decoded);
        if sanitized == ".." || sanitized == "." || sanitized.is_empty() {
            return Err(AppError::PathTraversal {
                path: path.to_string(),
            });
        }
        segments.push(sanitized);
    }
    Ok(segments)
}

fn percent_decode_segment(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_digit(bytes[i + 1])?;
            let lo = hex_digit(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_path_segments(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str().map(percent_encode_segment),
            _ => None,
        })
        .collect()
}

fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        let is_safe = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'@');
        if is_safe {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Replaces filesystem-unfriendly characters in a single path segment.
fn sanitize_segment(segment: &str) -> String {
    segment
        .chars()
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect()
}

fn validate_relative_path(path: &Path) -> AppResult<()> {
    if path.is_absolute() {
        return Err(AppError::PathTraversal {
            path: path.display().to_string(),
        });
    }
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(AppError::PathTraversal {
                    path: path.display().to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Deterministic FNV-1a 64-bit short hex hash (no extra crate needed, stable across runs).
fn stable_short_hash(input: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;

    let mut hash = FNV_OFFSET;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("{hash:012x}")[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Config;

    #[test]
    fn treats_www_and_apex_as_same_site() {
        let base = Url::parse("https://example.com").expect("valid base url");
        let www = Url::parse("https://www.example.com/servizi").expect("valid www url");
        let http_www = Url::parse("http://WWW.EXAMPLE.COM/contatti").expect("valid http url");
        let external = Url::parse("https://other.example.com/page").expect("valid ext url");

        assert!(is_same_site(&base, &www));
        assert!(is_same_site(&base, &http_www));
        assert!(!is_same_site(&base, &external));
    }

    #[test]
    fn normalizes_urls_for_deduplication() {
        let base = Url::parse("https://example.com").expect("valid base url");

        let a = Url::parse("http://www.example.com/servizi/consulenza/#top").expect("valid url");
        let b = Url::parse("https://example.com/servizi//consulenza?utm_source=google&fbclid=123")
            .expect("valid url");

        let norm_a = normalize_url(&base, &a).expect("should normalize");
        let norm_b = normalize_url(&base, &b).expect("should normalize");

        assert_eq!(norm_a.as_str(), "https://example.com/servizi/consulenza");
        assert_eq!(norm_a, norm_b);
    }

    #[test]
    fn maps_joomla_sef_urls_to_index_html() {
        let root = Url::parse("https://example.com/").expect("valid url");
        assert_eq!(
            url_to_local_path(&root, true).expect("valid path"),
            PathBuf::from("index.html")
        );

        let sef = Url::parse("https://example.com/servizi/consulenza").expect("valid url");
        assert_eq!(
            url_to_local_path(&sef, true).expect("valid path"),
            PathBuf::from("servizi/consulenza/index.html")
        );

        let html_ext = Url::parse("https://example.com/chi-siamo.html").expect("valid url");
        assert_eq!(
            url_to_local_path(&html_ext, true).expect("valid path"),
            PathBuf::from("chi-siamo.html")
        );

        let index_php_sef =
            Url::parse("https://example.com/index.php/servizi/audit").expect("valid url");
        assert_eq!(
            url_to_local_path(&index_php_sef, true).expect("valid path"),
            PathBuf::from("servizi/audit/index.html")
        );
    }

    #[test]
    fn maps_assets_and_strips_cache_busters() {
        let css = Url::parse("https://example.com/templates/cassiopeia/css/template.css?v=4.3.2")
            .expect("valid url");
        assert_eq!(
            url_to_local_path(&css, false).expect("valid path"),
            PathBuf::from("templates/cassiopeia/css/template.css")
        );
    }

    #[test]
    fn applies_default_joomla_excludes() {
        let excludes = Config::compile_excludes(&[], true).expect("default regexes valid");

        let admin = Url::parse("https://example.com/administrator/index.php").expect("valid url");
        let component =
            Url::parse("https://example.com/component/users/?view=login").expect("valid url");
        let tmpl =
            Url::parse("https://example.com/articoli/news?tmpl=component&print=1").expect("valid url");
        let normal = Url::parse("https://example.com/servizi/consulenza").expect("valid url");

        assert!(is_excluded(&admin, &excludes));
        assert!(is_excluded(&component, &excludes));
        assert!(is_excluded(&tmpl, &excludes));
        assert!(!is_excluded(&normal, &excludes));
    }

    #[test]
    fn rewrites_root_relative_and_relative_links() {
        let target_page = Path::new("servizi/consulenza/index.html");
        let current_page = Path::new("blog/articolo-1/index.html");
        let target_css = Path::new("templates/site/css/style.css");

        assert_eq!(
            to_rewritten_url(target_page, current_page, LinkMode::RootRelative, Some("faq")),
            "/servizi/consulenza/#faq"
        );
        assert_eq!(
            to_rewritten_url(target_css, current_page, LinkMode::RootRelative, None),
            "/templates/site/css/style.css"
        );
        assert_eq!(
            to_rewritten_url(target_css, current_page, LinkMode::Relative, None),
            "../../templates/site/css/style.css"
        );
    }

    #[test]
    fn decodes_percent_encoded_filenames_and_blocks_encoded_traversal() {
        let img = Url::parse("https://example.com/images/foto%20team%20caff%C3%A8.jpg")
            .expect("valid url");
        let local = url_to_local_path(&img, false).expect("valid path");
        assert_eq!(local, PathBuf::from("images/foto team caffè.jpg"));

        // Rewritten URL re-encodes spaces/UTF-8 safely (important for srcset & browsers)
        let rewritten = to_rewritten_url(&local, Path::new("index.html"), LinkMode::RootRelative, None);
        assert_eq!(rewritten, "/images/foto%20team%20caff%C3%A8.jpg");

        // Encoded traversal (%2e%2e, %2f, %5c) must be rejected by segment extractor
        assert!(extract_safe_segments("/images/%2e%2e/secret.txt").is_err());

        let encoded_slash =
            Url::parse("https://example.com/images/foo%2fbar.jpg").expect("valid url");
        assert!(url_to_local_path(&encoded_slash, false).is_err());

        let encoded_backslash =
            Url::parse("https://example.com/images/foo%5cbar.jpg").expect("valid url");
        assert!(url_to_local_path(&encoded_backslash, false).is_err());
    }
}
