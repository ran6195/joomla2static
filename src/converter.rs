//! Offline link-mode converter for an already-downloaded static site.
//!
//! Converts all local HTML and CSS references inside `--output` between `relative`
//! (`../chi-siamo/index.html`, `../fonts/icon.woff2`) and `root-relative`
//! (`/chi-siamo/`, `/templates/yootheme/fonts/icon.woff2`) without re-crawling:
//! - HTML links & assets: `<a href>`, `<area href>`, `<link href>`, `<script src>`,
//!   `<img>`/`<source>`/`<video>`/`<audio>`/`<embed>`/`<object>` (`src`, `srcset`, `poster`, `data`),
//!   lazy/YOOtheme attributes (`data-src`, `data-srcset`, `data-sources`, `data-attrs`, etc.),
//!   inline `style="...url(...)..."`, and `<style>` blocks.
//! - External `.css` stylesheets: `url(...)` and `@import`.
//! - Redirect stubs (`<!-- joomla2static-redirect-stub -->`): regenerated cleanly with the
//!   converted target URL across canonical, meta refresh, JS redirect, and fallback `<a>`.
//! - `migration-report.json` (and companion `.html` if present): updates `link_mode` so future
//!   `--add-url` or `--fix-redirects` invocations stay consistent.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, bail};
use lol_html::html_content::ContentType;
use lol_html::{HtmlRewriter, Settings, element, text};
use tracing::warn;

use crate::cli::LinkMode;
use crate::error::{AppError, AppResult};
use crate::parser::{
    decode_html_entities, format_srcset, parse_srcset, rewrite_css_tokens,
    rewrite_inline_style_urls,
};
use crate::redirects::{is_redirect_stub_bytes, render_redirect_stub};
use crate::reporter::{
    MigrationReport, html_report_path_for, write_html_report, write_json_report,
};
use crate::url_utils::{LocalRef, resolve_local_ref, to_rewritten_url};

/// Configuration for [`convert_site_links`].
#[derive(Debug, Clone)]
pub struct ConvertLinksConfig {
    pub output_dir: PathBuf,
    pub target_mode: LinkMode,
    pub report_path: Option<PathBuf>,
}

/// Summary statistics returned by [`convert_site_links`].
#[derive(Debug, Clone, Default)]
pub struct ConvertLinksSummary {
    pub target_mode: Option<LinkMode>,
    pub html_files_scanned: usize,
    pub html_files_updated: usize,
    pub stubs_updated: usize,
    pub css_files_scanned: usize,
    pub css_files_updated: usize,
    pub links_converted: usize,
    pub report_updated: bool,
}

/// Converts all local HTML and CSS links inside `cfg.output_dir` to `cfg.target_mode`.
pub async fn convert_site_links(cfg: &ConvertLinksConfig) -> anyhow::Result<ConvertLinksSummary> {
    if !cfg.output_dir.exists() || !cfg.output_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            cfg.output_dir.display()
        );
    }

    let report_json_path = cfg
        .report_path
        .clone()
        .unwrap_or_else(|| cfg.output_dir.join("migration-report.json"));
    let report_html_path = html_report_path_for(&report_json_path);

    let (html_files, css_files) =
        collect_site_files(&cfg.output_dir, &report_html_path)?;

    let mut summary = ConvertLinksSummary {
        target_mode: Some(cfg.target_mode),
        ..Default::default()
    };

    for rel_path in html_files {
        let full_path = cfg.output_dir.join(&rel_path);
        let bytes = tokio::fs::read(&full_path)
            .await
            .with_context(|| format!("failed to read HTML file '{}'", full_path.display()))?;
        summary.html_files_scanned += 1;

        if is_redirect_stub_bytes(&bytes) {
            if let Some(new_stub) =
                convert_redirect_stub(&cfg.output_dir, &rel_path, &bytes, cfg.target_mode)
                && new_stub.as_bytes() != bytes.as_slice()
            {
                tokio::fs::write(&full_path, new_stub.as_bytes())
                    .await
                    .with_context(|| {
                        format!("failed to write redirect stub '{}'", full_path.display())
                    })?;
                summary.html_files_updated += 1;
                summary.stubs_updated += 1;
                summary.links_converted += 1;
            }
            continue;
        }

        let (rewritten, count) =
            convert_links_in_html(&cfg.output_dir, &rel_path, &bytes, cfg.target_mode)?;
        if count > 0 && rewritten != bytes {
            tokio::fs::write(&full_path, &rewritten)
                .await
                .with_context(|| {
                    format!("failed to write converted HTML '{}'", full_path.display())
                })?;
            summary.html_files_updated += 1;
            summary.links_converted += count;
        }
    }

    for rel_path in css_files {
        let full_path = cfg.output_dir.join(&rel_path);
        let raw_css = tokio::fs::read_to_string(&full_path)
            .await
            .with_context(|| format!("failed to read CSS file '{}'", full_path.display()))?;
        summary.css_files_scanned += 1;

        let (rewritten, count) =
            convert_links_in_css(&cfg.output_dir, &rel_path, &raw_css, cfg.target_mode);
        if count > 0 && rewritten != raw_css {
            tokio::fs::write(&full_path, rewritten.as_bytes())
                .await
                .with_context(|| {
                    format!("failed to write converted CSS '{}'", full_path.display())
                })?;
            summary.css_files_updated += 1;
            summary.links_converted += count;
        }
    }

    // Keep migration-report.json (and .html if present) aligned with the new link_mode.
    if report_json_path.is_file() {
        let mode_str = match cfg.target_mode {
            LinkMode::RootRelative => "root-relative",
            LinkMode::Relative => "relative",
        };
        match tokio::fs::read_to_string(&report_json_path).await {
            Ok(raw) => match serde_json::from_str::<MigrationReport>(&raw) {
                Ok(mut report) => {
                    if report.link_mode != mode_str {
                        report.link_mode = mode_str.to_string();
                        write_json_report(&report_json_path, &report)
                            .await
                            .with_context(|| {
                                format!(
                                    "failed to update link_mode in '{}'",
                                    report_json_path.display()
                                )
                            })?;
                        if report_html_path.is_file() {
                            let _ = write_html_report(&report_html_path, &report).await;
                        }
                        summary.report_updated = true;
                    }
                }
                Err(err) => {
                    warn!(
                        path = %report_json_path.display(),
                        error = %err,
                        "could not parse migration-report.json while updating link_mode"
                    );
                }
            },
            Err(err) => {
                warn!(
                    path = %report_json_path.display(),
                    error = %err,
                    "could not read migration-report.json while updating link_mode"
                );
            }
        }
    }

    Ok(summary)
}

/// Prints a concise Italian terminal summary for `--convert-links`.
pub fn print_convert_links_summary(summary: &ConvertLinksSummary, output_dir: &Path) {
    let mode_label = match summary.target_mode.unwrap_or(LinkMode::RootRelative) {
        LinkMode::RootRelative => "root-relative (/pagina/, /assets/...)",
        LinkMode::Relative => "relative (../pagina/index.html)",
    };

    println!("\n=== Conversione Link Offline ===");
    println!("Cartella:            {}", output_dir.display());
    println!("Formato target:      {mode_label}");
    println!(
        "HTML scansionati:    {} ({} aggiornati, di cui {} stub redirect)",
        summary.html_files_scanned, summary.html_files_updated, summary.stubs_updated
    );
    println!(
        "CSS scansionati:     {} ({} aggiornati)",
        summary.css_files_scanned, summary.css_files_updated
    );
    println!("Riferimenti riscritti: {}", summary.links_converted);
    if summary.report_updated {
        println!("Report aggiornato:   link_mode sincronizzato in migration-report.json");
    }
}

/// Converts local references inside a single HTML document in-memory.
pub fn convert_links_in_html(
    output_dir: &Path,
    doc_rel_path: &Path,
    html_bytes: &[u8],
    target_mode: LinkMode,
) -> AppResult<(Vec<u8>, usize)> {
    let converted_count = Rc::new(RefCell::new(0usize));
    let style_buffer = Rc::new(RefCell::new(String::new()));
    let mut output = Vec::with_capacity(html_bytes.len());

    let c_href = Rc::clone(&converted_count);
    let c_script = Rc::clone(&converted_count);
    let c_media = Rc::clone(&converted_count);
    let c_data = Rc::clone(&converted_count);
    let c_inline_style = Rc::clone(&converted_count);
    let c_style_tag = Rc::clone(&converted_count);
    let style_buf_tag = Rc::clone(&style_buffer);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                // 1. Links (<a href>, <area href>, <link href>).
                element!("a[href], area[href], link[href]", move |el| {
                    if let Some(raw_href) = el.get_attribute("href") {
                        let is_page_link = matches!(el.tag_name().as_str(), "a" | "area");
                        if let Some(rewritten) = convert_single_ref(
                            output_dir,
                            doc_rel_path,
                            &raw_href,
                            target_mode,
                            is_page_link,
                        ) {
                            let _ = el.set_attribute("href", &rewritten);
                            *c_href.borrow_mut() += 1;
                        }
                    }
                    Ok(())
                }),
                // 2. Scripts (<script src>).
                element!("script[src]", move |el| {
                    if let Some(raw_src) = el.get_attribute("src")
                        && let Some(rewritten) = convert_single_ref(
                            output_dir,
                            doc_rel_path,
                            &raw_src,
                            target_mode,
                            false,
                        )
                    {
                        let _ = el.set_attribute("src", &rewritten);
                        *c_script.borrow_mut() += 1;
                    }
                    Ok(())
                }),
                // 3. Media elements (src, poster, data, srcset).
                element!("img, source, video, audio, embed, object", move |el| {
                    let tag = el.tag_name();
                    let single_attrs: &[&str] = match tag.as_str() {
                        "img" | "source" | "audio" | "embed" => &["src"],
                        "video" => &["src", "poster"],
                        "object" => &["data"],
                        _ => &[],
                    };

                    for &attr in single_attrs {
                        if let Some(raw_val) = el.get_attribute(attr)
                            && let Some(rewritten) = convert_single_ref(
                                output_dir,
                                doc_rel_path,
                                &raw_val,
                                target_mode,
                                false,
                            )
                        {
                            let _ = el.set_attribute(attr, &rewritten);
                            *c_media.borrow_mut() += 1;
                        }
                    }

                    if matches!(tag.as_str(), "img" | "source")
                        && let Some(raw_srcset) = el.get_attribute("srcset")
                        && let Some((rewritten, n)) =
                            convert_srcset(output_dir, doc_rel_path, &raw_srcset, target_mode)
                    {
                        let _ = el.set_attribute("srcset", &rewritten);
                        *c_media.borrow_mut() += n;
                    }

                    Ok(())
                }),
                // 4. Lazy-loading and YOOtheme / UIkit data-* media attributes.
                element!(
                    "[data-src], [data-lazy-src], [data-original], [data-bg], [data-background], [data-srcset], [data-lazy-srcset], [data-sources], [data-attrs]",
                    move |el| {
                        for attr in [
                            "data-src",
                            "data-lazy-src",
                            "data-original",
                            "data-bg",
                            "data-background",
                        ] {
                            if let Some(raw_val) = el.get_attribute(attr)
                                && let Some(rewritten) = convert_single_ref(
                                    output_dir,
                                    doc_rel_path,
                                    &raw_val,
                                    target_mode,
                                    false,
                                )
                            {
                                let _ = el.set_attribute(attr, &rewritten);
                                *c_data.borrow_mut() += 1;
                            }
                        }

                        for attr in ["data-srcset", "data-lazy-srcset"] {
                            if let Some(raw_srcset) = el.get_attribute(attr)
                                && let Some((rewritten, n)) = convert_srcset(
                                    output_dir,
                                    doc_rel_path,
                                    &raw_srcset,
                                    target_mode,
                                )
                            {
                                let _ = el.set_attribute(attr, &rewritten);
                                *c_data.borrow_mut() += n;
                            }
                        }

                        for json_attr in ["data-sources", "data-attrs"] {
                            if let Some(raw_json) = el.get_attribute(json_attr)
                                && let Some((rewritten, n)) = convert_json_media_attr(
                                    output_dir,
                                    doc_rel_path,
                                    &raw_json,
                                    target_mode,
                                )
                            {
                                let _ = el.set_attribute(json_attr, &rewritten);
                                *c_data.borrow_mut() += n;
                            }
                        }

                        Ok(())
                    }
                ),
                // 5. Inline style="...url(...)..." attributes.
                element!("[style]", move |el| {
                    if let Some(raw_style) = el.get_attribute("style") {
                        let mut local_changes = 0usize;
                        let (rewritten, changed) =
                            rewrite_inline_style_urls(&raw_style, |raw_url| {
                                let res = convert_single_ref(
                                    output_dir,
                                    doc_rel_path,
                                    raw_url,
                                    target_mode,
                                    false,
                                );
                                if res.is_some() {
                                    local_changes += 1;
                                }
                                res
                            });
                        if changed && local_changes > 0 {
                            let _ = el.set_attribute("style", &rewritten);
                            *c_inline_style.borrow_mut() += local_changes;
                        }
                    }
                    Ok(())
                }),
                // 6. Inline <style>...</style> blocks.
                text!("style", move |chunk| {
                    let mut buf = style_buf_tag.borrow_mut();
                    buf.push_str(chunk.as_str());
                    if chunk.last_in_text_node() {
                        if !buf.trim().is_empty() {
                            let (rewritten, count) =
                                convert_links_in_css(output_dir, doc_rel_path, &buf, target_mode);
                            if count > 0 {
                                *c_style_tag.borrow_mut() += count;
                                chunk.replace(&rewritten, ContentType::Text);
                            } else {
                                chunk.replace(&buf, ContentType::Text);
                            }
                        }
                        buf.clear();
                    } else {
                        chunk.replace("", ContentType::Text);
                    }
                    Ok(())
                }),
            ],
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

    let total = *converted_count.borrow();
    Ok((output, total))
}

/// Converts local `url(...)` and `@import` references inside a CSS document.
pub fn convert_links_in_css(
    output_dir: &Path,
    doc_rel_path: &Path,
    css: &str,
    target_mode: LinkMode,
) -> (String, usize) {
    let mut count = 0usize;
    let (rewritten, _changed) = rewrite_css_tokens(css, |raw_url| {
        let res = convert_single_ref(output_dir, doc_rel_path, raw_url, target_mode, false);
        if res.is_some() {
            count += 1;
        }
        res
    });
    (rewritten, count)
}

fn convert_redirect_stub(
    output_dir: &Path,
    doc_rel_path: &Path,
    html_bytes: &[u8],
    target_mode: LinkMode,
) -> Option<String> {
    let found_href: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let href_ref = Rc::clone(&found_href);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![element!("link[rel='canonical'][href], a[href]", move |el| {
                if href_ref.borrow().is_none()
                    && let Some(href) = el.get_attribute("href")
                {
                    *href_ref.borrow_mut() = Some(href);
                }
                Ok(())
            })],
            ..Settings::new()
        },
        |_: &[u8]| {},
    );

    rewriter.write(html_bytes).ok()?;
    rewriter.end().ok()?;

    let raw_href = found_href.borrow().clone()?;
    let new_href = convert_single_ref(output_dir, doc_rel_path, &raw_href, target_mode, true)?;
    Some(render_redirect_stub(&new_href))
}

/// Converts a single local reference string to `target_mode`.
/// Returns `Some(new_ref)` only when the reference is local AND actually changes.
fn convert_single_ref(
    output_dir: &Path,
    doc_rel_path: &Path,
    raw_ref: &str,
    target_mode: LinkMode,
    allow_dir_index: bool,
) -> Option<String> {
    let decoded = decode_html_entities(raw_ref);
    let trimmed = decoded.trim();

    let LocalRef::Local {
        mut path,
        query,
        fragment,
        ..
    } = resolve_local_ref(doc_rel_path, trimmed)
    else {
        return None;
    };

    if allow_dir_index
        && output_dir.join(&path).is_dir()
        && output_dir.join(&path).join("index.html").is_file()
    {
        path.push("index.html");
    }

    let mut converted = to_rewritten_url(&path, doc_rel_path, target_mode, None);
    if let Some(q) = query
        && !q.is_empty()
    {
        converted.push('?');
        converted.push_str(&q);
    }
    if let Some(f) = fragment
        && !f.is_empty()
    {
        converted.push('#');
        converted.push_str(&f);
    }

    if converted == trimmed {
        None
    } else {
        Some(converted)
    }
}

fn convert_srcset(
    output_dir: &Path,
    doc_rel_path: &Path,
    raw_srcset: &str,
    target_mode: LinkMode,
) -> Option<(String, usize)> {
    let decoded = decode_html_entities(raw_srcset);
    let mut entries = parse_srcset(&decoded);
    let mut count = 0usize;

    for entry in &mut entries {
        if let Some(rewritten) =
            convert_single_ref(output_dir, doc_rel_path, &entry.url, target_mode, false)
        {
            entry.url = rewritten;
            count += 1;
        }
    }

    if count > 0 {
        Some((format_srcset(&entries), count))
    } else {
        None
    }
}

fn convert_json_media_attr(
    output_dir: &Path,
    doc_rel_path: &Path,
    raw_attr: &str,
    target_mode: LinkMode,
) -> Option<(String, usize)> {
    let decoded = decode_html_entities(raw_attr);
    let mut value: serde_json::Value = serde_json::from_str(&decoded).ok()?;
    let mut count = 0usize;

    match &mut value {
        serde_json::Value::Array(items) => {
            for item in items {
                count += convert_json_media_object(output_dir, doc_rel_path, item, target_mode);
            }
        }
        serde_json::Value::Object(_) => {
            count += convert_json_media_object(output_dir, doc_rel_path, &mut value, target_mode);
        }
        _ => return None,
    }

    if count > 0 {
        serde_json::to_string(&value).ok().map(|s| (s, count))
    } else {
        None
    }
}

fn convert_json_media_object(
    output_dir: &Path,
    doc_rel_path: &Path,
    value: &mut serde_json::Value,
    target_mode: LinkMode,
) -> usize {
    let Some(obj) = value.as_object_mut() else {
        return 0;
    };
    let mut count = 0usize;

    if let Some(srcset_val) = obj.get("srcset").and_then(serde_json::Value::as_str)
        && let Some((rewritten, n)) =
            convert_srcset(output_dir, doc_rel_path, srcset_val, target_mode)
    {
        obj.insert("srcset".to_string(), serde_json::Value::String(rewritten));
        count += n;
    }

    if let Some(src_val) = obj.get("src").and_then(serde_json::Value::as_str)
        && let Some(rewritten) =
            convert_single_ref(output_dir, doc_rel_path, src_val, target_mode, false)
    {
        obj.insert("src".to_string(), serde_json::Value::String(rewritten));
        count += 1;
    }

    count
}

fn collect_site_files(
    root: &Path,
    report_html_path: &Path,
) -> anyhow::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let canon_root = std::fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize '{}'", root.display()))?;
    let skip_report_rel = std::fs::canonicalize(report_html_path)
        .ok()
        .and_then(|p| p.strip_prefix(&canon_root).ok().map(Path::to_path_buf));

    let mut html_files = Vec::new();
    let mut css_files = Vec::new();
    walk_site_dir(
        &canon_root,
        &canon_root,
        skip_report_rel.as_deref(),
        &mut html_files,
        &mut css_files,
    )?;
    html_files.sort();
    css_files.sort();
    Ok((html_files, css_files))
}

fn walk_site_dir(
    root: &Path,
    dir: &Path,
    skip_report_rel: Option<&Path>,
    html_files: &mut Vec<PathBuf>,
    css_files: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?;

    for entry in entries {
        let entry = entry.with_context(|| format!("failed to read entry in '{}'", dir.display()))?;
        let path = entry.path();
        let ft = entry
            .file_type()
            .with_context(|| format!("failed to inspect '{}'", path.display()))?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk_site_dir(root, &path, skip_report_rel, html_files, css_files)?;
            continue;
        }
        if !ft.is_file() {
            continue;
        }

        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        if rel == Path::new("migration-report.html")
            || skip_report_rel.is_some_and(|s| s == rel.as_path())
        {
            continue;
        }

        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
            html_files.push(rel);
        } else if ext.eq_ignore_ascii_case("css") {
            css_files.push(rel);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn converts_html_and_css_from_relative_to_root_relative_and_back() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("servizi/bagno")).unwrap();
        fs::create_dir_all(root.join("contatti")).unwrap();
        fs::create_dir_all(root.join("templates/css")).unwrap();
        fs::create_dir_all(root.join("templates/fonts")).unwrap();
        fs::create_dir_all(root.join("images")).unwrap();
        fs::write(root.join("contatti/index.html"), "<html></html>").unwrap();

        let html = br##"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="../../templates/css/app.css">
  <style>.hero{background:url('../../images/bg.jpg')}</style>
</head>
<body>
  <a href="../../index.html">Home</a>
  <a href="../../contatti/index.html#mappa">Contatti</a>
  <a href="https://example.org/ext">Esterno</a>
  <a href="mailto:info@example.com">Mail</a>
  <a href="#top">Top</a>
  <img src="../../images/logo.png" srcset="../../images/logo.png 1x, ../../images/logo@2x.png 2x">
  <div data-src="../../images/hero.webp" data-sources='[{"type":"image/webp","srcset":"../../images/hero.webp 800w"}]' style="background-image:url('../../images/bg2.png')"></div>
  <script src="../../templates/app.js"></script>
</body>
</html>"##;

        let doc = Path::new("servizi/bagno/index.html");
        let (to_root, count) =
            convert_links_in_html(root, doc, html, LinkMode::RootRelative).unwrap();
        let to_root_str = String::from_utf8(to_root.clone()).unwrap();

        assert!(count >= 10, "expected >=10 converted refs, got {count}");
        assert!(to_root_str.contains(r#"href="/templates/css/app.css""#));
        assert!(to_root_str.contains("url('/images/bg.jpg')"));
        assert!(to_root_str.contains(r#"href="/""#));
        assert!(to_root_str.contains(r#"href="/contatti/#mappa""#));
        assert!(to_root_str.contains(r#"href="https://example.org/ext""#));
        assert!(to_root_str.contains(r#"href="mailto:info@example.com""#));
        assert!(to_root_str.contains(r##"href="#top""##));
        assert!(to_root_str.contains(r#"src="/images/logo.png""#));
        assert!(to_root_str.contains(r#"srcset="/images/logo.png 1x, /images/logo@2x.png 2x""#));
        assert!(to_root_str.contains(r#"data-src="/images/hero.webp""#));
        assert!(to_root_str.contains("/images/hero.webp 800w"));
        assert!(to_root_str.contains("url('/images/bg2.png')"));
        assert!(to_root_str.contains(r#"src="/templates/app.js""#));

        // Idempotency: converting again to RootRelative must change 0 references.
        let (again, count_again) =
            convert_links_in_html(root, doc, &to_root, LinkMode::RootRelative).unwrap();
        assert_eq!(count_again, 0);
        assert_eq!(again, to_root);

        // CSS file conversion preserving query & fragment.
        let css = "@import './reset.css';\n@font-face{src:url('../fonts/icon.woff2?v=2#iefix');}";
        let (css_out, css_count) = convert_links_in_css(
            root,
            Path::new("templates/css/app.css"),
            css,
            LinkMode::RootRelative,
        );
        assert_eq!(css_count, 2);
        assert!(css_out.contains("/templates/css/reset.css"));
        assert!(css_out.contains("/templates/fonts/icon.woff2?v=2#iefix"));
    }
}
