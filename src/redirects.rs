//! Post-crawl and standalone resolution of same-site HTML redirects:
//! rewrites internal `<a href>` / `<area href>` links to their canonical destination
//! and optionally generates lightweight HTML redirect stubs at the old paths.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, bail};
use lol_html::{HtmlRewriter, Settings, element};
use tracing::{debug, info, warn};
use url::Url;

use crate::cli::{DynamicPageMapping, LinkMode};
use crate::downloader::save_to_disk;
use crate::error::{AppError, AppResult};
use crate::parser::decode_html_entities;
use crate::reporter::MigrationReport;
use crate::url_utils::{
    LocalRef, looks_like_asset_path, resolve_local_ref, to_rewritten_url,
    url_to_local_path_with_mapping,
};

/// Marker embedded in generated HTML redirect stub files so repeated runs remain idempotent
/// and never confuse a stub with a real crawled page.
pub const REDIRECT_STUB_MARKER: &str = "<!-- joomla2static-redirect-stub -->";

/// Summary of actions performed by [`apply_html_redirects`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedirectFixSummary {
    pub redirects_mapped: usize,
    pub html_files_scanned: usize,
    pub html_files_updated: usize,
    pub links_rewritten: usize,
    pub stubs_created: usize,
    pub stubs_skipped_existing: usize,
}

/// Applies same-site HTML redirect fixes to `output_dir`:
/// 1. Rewrites internal `<a href>` and `<area href>` links in all saved HTML pages so they
///    point directly to the canonical final destination (eliminating redirect hops and 404s).
/// 2. If `create_stubs` is `true`, writes lightweight HTML redirect stub pages at each old
///    redirected path so direct visits, bookmarks, external backlinks, and JS links also work.
pub async fn apply_html_redirects(
    output_dir: &Path,
    redirects: &[(Url, Url)],
    link_mode: LinkMode,
    create_stubs: bool,
) -> AppResult<RedirectFixSummary> {
    apply_html_redirects_with_mapping(
        output_dir,
        redirects,
        link_mode,
        create_stubs,
        DynamicPageMapping::Preserve,
    )
    .await
}

/// Variant of [`apply_html_redirects`] honoring a specific [`DynamicPageMapping`]
/// (e.g. `Html` or `Dir` for `site2static`).
pub async fn apply_html_redirects_with_mapping(
    output_dir: &Path,
    redirects: &[(Url, Url)],
    link_mode: LinkMode,
    create_stubs: bool,
    dynamic_mapping: DynamicPageMapping,
) -> AppResult<RedirectFixSummary> {
    let mut summary = RedirectFixSummary::default();
    if redirects.is_empty() || !output_dir.is_dir() {
        return Ok(summary);
    }

    let redirect_map = build_html_redirect_map_with_mapping(output_dir, redirects, dynamic_mapping);
    if redirect_map.is_empty() {
        return Ok(summary);
    }
    summary.redirects_mapped = redirect_map.len();

    let html_files = collect_html_files(output_dir)?;

    for rel_path in html_files {
        let full_path = output_dir.join(&rel_path);
        let bytes = tokio::fs::read(&full_path)
            .await
            .map_err(|source| AppError::Io {
                path: full_path.clone(),
                source,
            })?;

        // Do not rewrite previously generated redirect stubs; they are regenerated below if needed.
        if is_redirect_stub_bytes(&bytes) {
            continue;
        }

        summary.html_files_scanned += 1;

        let (rewritten, count) =
            rewrite_redirected_links_in_html(&bytes, &rel_path, &redirect_map, link_mode)?;
        if count > 0 {
            tokio::fs::write(&full_path, &rewritten)
                .await
                .map_err(|source| AppError::Io {
                    path: full_path,
                    source,
                })?;
            summary.html_files_updated += 1;
            summary.links_rewritten += count;
            debug!(
                file = %rel_path.display(),
                links = count,
                "rewrote redirected internal links"
            );
        }
    }

    if create_stubs {
        for (from_path, to_path) in &redirect_map {
            let full_from = output_dir.join(from_path);

            if has_path_collision(output_dir, from_path) {
                warn!(
                    path = %from_path.display(),
                    "skipping redirect stub due to filesystem path collision"
                );
                summary.stubs_skipped_existing += 1;
                continue;
            }

            if full_from.is_file() {
                let existing = tokio::fs::read(&full_from)
                    .await
                    .map_err(|source| AppError::Io {
                        path: full_from.clone(),
                        source,
                    })?;
                if !is_redirect_stub_bytes(&existing) {
                    debug!(
                        path = %from_path.display(),
                        "skipping redirect stub because a real page already exists at this path"
                    );
                    summary.stubs_skipped_existing += 1;
                    continue;
                }
            }

            let target_href = to_rewritten_url(to_path, from_path, link_mode, None);
            let stub_html = render_redirect_stub(&target_href);
            save_to_disk(output_dir, from_path, stub_html.as_bytes()).await?;
            summary.stubs_created += 1;
        }
    }

    info!(
        mapped = summary.redirects_mapped,
        files_updated = summary.html_files_updated,
        links_rewritten = summary.links_rewritten,
        stubs_created = summary.stubs_created,
        "applied HTML redirect fixes"
    );

    Ok(summary)
}

/// Reads `migration-report.json` from an already-crawled `output_dir` (or explicit `report_path`)
/// and applies internal HTML redirect fixes offline without re-crawling.
pub async fn fix_redirects_from_report(
    output_dir: &Path,
    report_path: Option<&Path>,
    link_mode_override: Option<LinkMode>,
    create_stubs: bool,
) -> anyhow::Result<RedirectFixSummary> {
    if !output_dir.exists() || !output_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            output_dir.display()
        );
    }

    let json_path = report_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output_dir.join("migration-report.json"));

    let raw = tokio::fs::read_to_string(&json_path)
        .await
        .with_context(|| {
            format!(
                "impossibile leggere il report '{}': necessario per conoscere i redirect interni",
                json_path.display()
            )
        })?;

    let report: MigrationReport = serde_json::from_str(&raw)
        .with_context(|| format!("JSON non valido in '{}'", json_path.display()))?;

    let link_mode = link_mode_override.unwrap_or_else(|| {
        if report.link_mode.eq_ignore_ascii_case("relative") {
            LinkMode::Relative
        } else {
            LinkMode::RootRelative
        }
    });

    let mut pairs: Vec<(Url, Url)> = Vec::new();
    for entry in &report.redirects {
        if entry.external {
            continue;
        }
        let Ok(from_url) = Url::parse(&entry.from) else {
            continue;
        };
        let Ok(to_url) = Url::parse(&entry.to).or_else(|_| from_url.join(&entry.to)) else {
            continue;
        };
        pairs.push((from_url, to_url));
    }

    let dynamic_mapping = DynamicPageMapping::from_report_str(&report.dynamic_page_mapping);
    let summary = apply_html_redirects_with_mapping(
        output_dir,
        &pairs,
        link_mode,
        create_stubs,
        dynamic_mapping,
    )
    .await
    .with_context(|| {
            format!(
                "errore durante la riparazione dei redirect in '{}'",
                output_dir.display()
            )
        })?;

    Ok(summary)
}

/// Prints a concise human-readable terminal summary for `--fix-redirects`.
pub fn print_redirect_fix_summary(summary: &RedirectFixSummary, output_dir: &Path) {
    println!();
    println!("=== Riparazione redirect HTML completata ===");
    println!("Directory:              {}", output_dir.display());
    println!("Redirect HTML mappati:  {}", summary.redirects_mapped);
    println!("File HTML analizzati:   {}", summary.html_files_scanned);
    println!("File HTML aggiornati:   {}", summary.html_files_updated);
    println!("Link interni riscritti: {}", summary.links_rewritten);
    println!("Stub redirect creati:   {}", summary.stubs_created);
    if summary.stubs_skipped_existing > 0 {
        println!(
            "Stub saltati (già esistenti/collisioni): {}",
            summary.stubs_skipped_existing
        );
    }
    println!();
}

/// Builds a resolved `from_local_path -> final_local_path` map for internal HTML redirects
/// whose destination file exists on disk and whose source is not a real non-stub page.
pub(crate) fn build_html_redirect_map_with_mapping(
    output_dir: &Path,
    redirects: &[(Url, Url)],
    dynamic_mapping: DynamicPageMapping,
) -> BTreeMap<PathBuf, PathBuf> {
    let mut raw_map: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();

    for (from_url, to_url) in redirects {
        if looks_like_asset_path(from_url) || looks_like_asset_path(to_url) {
            continue;
        }
        let Ok(from_path) = url_to_local_path_with_mapping(from_url, true, dynamic_mapping) else {
            continue;
        };
        let Ok(to_path) = url_to_local_path_with_mapping(to_url, true, dynamic_mapping) else {
            continue;
        };
        if from_path == to_path {
            continue;
        }
        raw_map.insert(from_path, to_path);
    }

    let mut resolved_map: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for from_path in raw_map.keys() {
        // Never treat an existing real (non-stub) HTML page as a redirect source.
        if is_existing_real_page(output_dir, from_path) {
            continue;
        }

        // Follow transitive redirect chains (A -> B -> C) with cycle detection.
        let mut current = from_path.clone();
        let mut visited: HashSet<PathBuf> = HashSet::new();
        visited.insert(current.clone());
        while let Some(next) = raw_map.get(&current) {
            if !visited.insert(next.clone()) {
                break;
            }
            current = next.clone();
        }

        if current != *from_path && output_dir.join(&current).is_file() {
            resolved_map.insert(from_path.clone(), current);
        }
    }

    resolved_map
}

fn is_existing_real_page(output_dir: &Path, rel_path: &Path) -> bool {
    let full = output_dir.join(rel_path);
    if !full.is_file() {
        return false;
    }
    match std::fs::read(&full) {
        Ok(bytes) => !is_redirect_stub_bytes(&bytes),
        Err(_) => true,
    }
}

/// Checks whether creating a file at `output_dir.join(rel_path)` would collide with an existing
/// directory at `rel_path` or a regular file along any parent prefix of `rel_path`.
fn has_path_collision(output_dir: &Path, rel_path: &Path) -> bool {
    let full = output_dir.join(rel_path);
    if full.is_dir() {
        return true;
    }
    let mut prefix = output_dir.to_path_buf();
    if let Some(parent) = rel_path.parent() {
        for comp in parent.components() {
            prefix.push(comp);
            if prefix.is_file() {
                return true;
            }
        }
    }
    false
}

/// Returns `true` if `bytes` belongs to a redirect stub previously generated by `joomla2static`.
pub fn is_redirect_stub_bytes(bytes: &[u8]) -> bool {
    let prefix_len = bytes.len().min(512);
    std::str::from_utf8(&bytes[..prefix_len])
        .is_ok_and(|head| head.contains(REDIRECT_STUB_MARKER))
}

/// Rewrites `<a href>` and `<area href>` links in a single HTML file whenever they resolve
/// to a redirected local path in `redirect_map`.
fn rewrite_redirected_links_in_html(
    html_bytes: &[u8],
    doc_rel_path: &Path,
    redirect_map: &BTreeMap<PathBuf, PathBuf>,
    link_mode: LinkMode,
) -> AppResult<(Vec<u8>, usize)> {
    let rewritten_count = Rc::new(RefCell::new(0usize));
    let count_ref = Rc::clone(&rewritten_count);

    let mut output = Vec::with_capacity(html_bytes.len());

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![element!("a[href], area[href]", move |el| {
                if let Some(raw_href) = el.get_attribute("href") {
                    let decoded = decode_html_entities(&raw_href);
                    if let LocalRef::Local {
                        path,
                        query: None,
                        fragment,
                        ..
                    } = resolve_local_ref(doc_rel_path, &decoded)
                    {
                        let dest = redirect_map
                            .get(&path)
                            .or_else(|| redirect_map.get(&path.join("index.html")));
                        if let Some(dest_path) = dest {
                            let new_href = to_rewritten_url(
                                dest_path,
                                doc_rel_path,
                                link_mode,
                                fragment.as_deref(),
                            );
                            if new_href != raw_href {
                                let _ = el.set_attribute("href", &new_href);
                                *count_ref.borrow_mut() += 1;
                            }
                        }
                    }
                }
                Ok(())
            })],
            ..Settings::new()
        },
        |chunk: &[u8]| {
            output.extend_from_slice(chunk);
        },
    );

    rewriter
        .write(html_bytes)
        .and_then(|()| rewriter.end())
        .map_err(|err| AppError::HtmlRewrite {
            url: doc_rel_path.display().to_string(),
            message: err.to_string(),
        })?;

    let count = *rewritten_count.borrow();
    Ok((output, count))
}

/// Generates a minimal, standards-compliant HTML redirect stub pointing to `target_href`.
pub(crate) fn render_redirect_stub(target_href: &str) -> String {
    let html_href = escape_html_attr(target_href);
    let js_href = serde_json::to_string(target_href).unwrap_or_else(|_| "\"/\"".to_string());

    format!(
        r#"<!DOCTYPE html>
{REDIRECT_STUB_MARKER}
<html lang="it">
<head>
<meta charset="utf-8">
<title>Reindirizzamento...</title>
<link rel="canonical" href="{html_href}">
<meta http-equiv="refresh" content="0; url={html_href}">
<script>window.location.replace({js_href} + window.location.hash);</script>
</head>
<body>
<p>Reindirizzamento in corso verso <a href="{html_href}">{html_href}</a>...</p>
</body>
</html>
"#
    )
}

fn escape_html_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Recursively collects all `.html` / `.htm` files inside `root`, skipping `migration-report.html`.
fn collect_html_files(root: &Path) -> AppResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk_html_dir(root, root, &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_html_dir(root: &Path, current: &Path, out: &mut Vec<PathBuf>) -> AppResult<()> {
    let entries = std::fs::read_dir(current).map_err(|source| AppError::Io {
        path: current.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| AppError::Io {
            path: current.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| AppError::Io {
            path: path.clone(),
            source,
        })?;

        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            walk_html_dir(root, &path, out)?;
        } else if file_type.is_file() {
            let ext_is_html = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
            if !ext_is_html {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                if rel == Path::new("migration-report.html") {
                    continue;
                }
                out.push(rel.to_path_buf());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn rewrites_relative_and_subdir_links_creates_stubs_and_is_idempotent() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();

        tokio::fs::write(
            root.join("index.html"),
            r#"<html><body><a href="condizionamento.html#info">Cond</a><a href="home.html">Home</a></body></html>"#,
        )
        .await
        .expect("write index");
        tokio::fs::write(
            root.join("condizionamento-e-climatizzatori-a-bologna.html"),
            r#"<html><body><h1>Condizionamento</h1><a href="home.html">Home</a></body></html>"#,
        )
        .await
        .expect("write target");
        tokio::fs::create_dir_all(root.join("sub")).await.expect("mkdir");
        tokio::fs::write(
            root.join("sub/index.html"),
            r#"<html><body><a href="../condizionamento.html">Cond</a></body></html>"#,
        )
        .await
        .expect("write sub");

        let redirects = vec![
            (
                Url::parse("https://example.com/condizionamento.html").unwrap(),
                Url::parse("https://example.com/condizionamento-e-climatizzatori-a-bologna.html")
                    .unwrap(),
            ),
            (
                Url::parse("https://example.com/home.html").unwrap(),
                Url::parse("https://example.com/").unwrap(),
            ),
        ];

        let summary = apply_html_redirects(root, &redirects, LinkMode::Relative, true)
            .await
            .expect("apply redirects");

        assert_eq!(summary.redirects_mapped, 2);
        assert_eq!(summary.html_files_updated, 3);
        assert_eq!(summary.links_rewritten, 4);
        assert_eq!(summary.stubs_created, 2);

        let index_html = tokio::fs::read_to_string(root.join("index.html"))
            .await
            .expect("read index");
        assert!(index_html.contains(r#"href="condizionamento-e-climatizzatori-a-bologna.html#info""#));
        assert!(index_html.contains(r#"href="index.html""#));

        let sub_html = tokio::fs::read_to_string(root.join("sub/index.html"))
            .await
            .expect("read sub");
        assert!(sub_html.contains(r#"href="../condizionamento-e-climatizzatori-a-bologna.html""#));

        let stub = tokio::fs::read_to_string(root.join("condizionamento.html"))
            .await
            .expect("read stub");
        assert!(stub.contains(REDIRECT_STUB_MARKER));
        assert!(stub.contains(r#"url=condizionamento-e-climatizzatori-a-bologna.html"#));

        // Running a second time must be idempotent (0 links rewritten, stubs safely refreshed).
        let second = apply_html_redirects(root, &redirects, LinkMode::Relative, true)
            .await
            .expect("second apply");
        assert_eq!(second.html_files_updated, 0);
        assert_eq!(second.links_rewritten, 0);
        assert_eq!(second.stubs_created, 2);
    }

    #[tokio::test]
    async fn resolves_transitive_redirect_chains_and_sef_paths_in_root_relative_mode() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();

        tokio::fs::write(
            root.join("index.html"),
            r#"<html><body><a href="/vecchio/">Old</a><a href="/it">IT</a></body></html>"#,
        )
        .await
        .expect("write index");
        tokio::fs::create_dir_all(root.join("nuovo"))
            .await
            .expect("mkdir nuovo");
        tokio::fs::write(root.join("nuovo/index.html"), "<html><body>New</body></html>")
            .await
            .expect("write nuovo");

        let redirects = vec![
            (
                Url::parse("https://example.com/vecchio").unwrap(),
                Url::parse("https://example.com/intermedio").unwrap(),
            ),
            (
                Url::parse("https://example.com/intermedio").unwrap(),
                Url::parse("https://example.com/nuovo").unwrap(),
            ),
            (
                Url::parse("https://example.com/it").unwrap(),
                Url::parse("https://example.com/").unwrap(),
            ),
        ];

        let summary = apply_html_redirects(root, &redirects, LinkMode::RootRelative, true)
            .await
            .expect("apply redirects");

        assert_eq!(summary.redirects_mapped, 3);
        assert_eq!(summary.links_rewritten, 2);

        let index_html = tokio::fs::read_to_string(root.join("index.html"))
            .await
            .expect("read index");
        assert!(index_html.contains(r#"href="/nuovo/""#));
        assert!(index_html.contains(r#"href="/""#));

        let stub_it = tokio::fs::read_to_string(root.join("it/index.html"))
            .await
            .expect("read it stub");
        assert!(stub_it.contains(r#"url=/"#));
    }
}
