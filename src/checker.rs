//! Offline local link and asset verifier (`--check`) for generated static sites.
//!
//! Scans all local HTML and CSS files in an output directory and verifies that every
//! internal page link, stylesheet, script, image, font, and media reference resolves
//! to an existing file on disk.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, bail};
use lol_html::{HtmlRewriter, Settings, element, text};
use url::Url;

use crate::cli::DynamicPageMapping;
use crate::error::{AppError, AppResult};
use crate::parser::{
    decode_html_entities, is_asset_link_rel, parse_srcset, rewrite_css_tokens,
    rewrite_inline_style_urls,
};
use crate::redirects::build_html_redirect_map_with_mapping;
use crate::reporter::MigrationReport;
use crate::url_utils::{
    LocalRef, looks_like_asset_path, resolve_local_ref, url_to_local_path_with_mapping,
};

/// Category of a checked local reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LocalRefKind {
    PageLink,
    Asset,
}

/// A missing local file referenced by one or more HTML/CSS documents in the output directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingLocalRef {
    pub kind: LocalRefKind,
    pub target: String,
    pub referrers: Vec<String>,
    /// Populated when `migration-report.json` shows this path redirected to an existing local page.
    pub fixable_redirect_to: Option<String>,
    /// Populated when `migration-report.json` shows this URL already failed on the live site.
    pub source_broken_status: Option<u16>,
    /// `true` when `migration-report.json` recorded a transport/unknown error on the live site.
    pub source_broken_unknown: bool,
}

/// Aggregated result of an offline local static-site verification pass.
#[derive(Debug, Clone)]
pub struct CheckReport {
    pub output_dir: PathBuf,
    pub html_files_checked: usize,
    pub css_files_checked: usize,
    pub page_links_checked: usize,
    pub asset_refs_checked: usize,
    pub missing_targets: Vec<MissingLocalRef>,
}

impl CheckReport {
    /// Returns `true` when no broken local links or missing assets were detected.
    pub fn is_clean(&self) -> bool {
        self.missing_targets.is_empty()
    }

    /// Number of distinct missing local targets that correspond to known internal redirects.
    pub fn fixable_redirect_count(&self) -> usize {
        self.missing_targets
            .iter()
            .filter(|m| m.fixable_redirect_to.is_some())
            .count()
    }
}

#[derive(Default)]
struct ReportHints {
    redirect_map: BTreeMap<PathBuf, PathBuf>,
    source_broken: HashMap<PathBuf, Option<u16>>,
}

#[derive(Default)]
struct MissingAccumulator {
    referrers: BTreeSet<String>,
    fixable_redirect_to: Option<String>,
    source_broken_status: Option<u16>,
    source_broken_unknown: bool,
}

/// Verifies every local HTML and CSS file inside `output_dir`, reporting any internal
/// page links or static asset references that would result in a local 404.
pub async fn check_static_site(
    output_dir: &Path,
    report_path: Option<&Path>,
) -> anyhow::Result<CheckReport> {
    if !output_dir.exists() || !output_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            output_dir.display()
        );
    }

    let hints = load_report_hints(output_dir, report_path).await;
    let (html_files, css_files) = collect_checkable_files(output_dir).with_context(|| {
        format!(
            "impossibile scansionare la directory '{}'",
            output_dir.display()
        )
    })?;

    let mut page_links_checked: usize = 0;
    let mut asset_refs_checked: usize = 0;
    let mut missing: BTreeMap<(LocalRefKind, String), MissingAccumulator> = BTreeMap::new();

    for rel_path in &html_files {
        let full_path = output_dir.join(rel_path);
        let bytes = tokio::fs::read(&full_path)
            .await
            .with_context(|| format!("impossibile leggere '{}'", full_path.display()))?;

        let extracted = extract_html_refs(&bytes, rel_path)?;
        let referrer_str = rel_path.to_string_lossy().into_owned();

        for (raw_ref, kind) in extracted {
            check_single_ref(
                output_dir,
                rel_path,
                &referrer_str,
                &raw_ref,
                kind,
                &hints,
                &mut page_links_checked,
                &mut asset_refs_checked,
                &mut missing,
            );
        }
    }

    for rel_path in &css_files {
        let full_path = output_dir.join(rel_path);
        let css_text = tokio::fs::read_to_string(&full_path)
            .await
            .with_context(|| format!("impossibile leggere '{}'", full_path.display()))?;

        let referrer_str = rel_path.to_string_lossy().into_owned();
        let mut css_refs = Vec::new();
        let _ = rewrite_css_tokens(&css_text, |raw_url| {
            css_refs.push(raw_url.to_string());
            None
        });

        for raw_ref in css_refs {
            check_single_ref(
                output_dir,
                rel_path,
                &referrer_str,
                &raw_ref,
                LocalRefKind::Asset,
                &hints,
                &mut page_links_checked,
                &mut asset_refs_checked,
                &mut missing,
            );
        }
    }

    let missing_targets: Vec<MissingLocalRef> = missing
        .into_iter()
        .map(|((kind, target), acc)| MissingLocalRef {
            kind,
            target,
            referrers: acc.referrers.into_iter().collect(),
            fixable_redirect_to: acc.fixable_redirect_to,
            source_broken_status: acc.source_broken_status,
            source_broken_unknown: acc.source_broken_unknown,
        })
        .collect();

    Ok(CheckReport {
        output_dir: output_dir.to_path_buf(),
        html_files_checked: html_files.len(),
        css_files_checked: css_files.len(),
        page_links_checked,
        asset_refs_checked,
        missing_targets,
    })
}

/// Prints a concise, human-readable verification report to stdout.
pub fn print_check_report(report: &CheckReport) {
    println!();
    println!("=== Verifica locale sito statico (--check) ===");
    println!("Directory:              {}", report.output_dir.display());
    println!(
        "File analizzati:        {} HTML, {} CSS",
        report.html_files_checked, report.css_files_checked
    );
    println!(
        "Riferimenti controllati: {} link pagine, {} asset",
        report.page_links_checked, report.asset_refs_checked
    );

    if report.is_clean() {
        println!("Risultato:              OK — nessun 404 locale rilevato!");
        println!();
        return;
    }

    let page_missing = report
        .missing_targets
        .iter()
        .filter(|m| m.kind == LocalRefKind::PageLink)
        .count();
    let asset_missing = report
        .missing_targets
        .iter()
        .filter(|m| m.kind == LocalRefKind::Asset)
        .count();
    let fixable = report.fixable_redirect_count();

    println!(
        "Target locali mancanti: {} ({} pagine, {} asset; {} redirect risolvibili)",
        report.missing_targets.len(),
        page_missing,
        asset_missing,
        fixable
    );
    println!();

    for entry in &report.missing_targets {
        let badge = match entry.kind {
            LocalRefKind::PageLink => "[PAGINA]",
            LocalRefKind::Asset => "[ASSET ]",
        };
        let mut note = String::new();
        if let Some(ref dest) = entry.fixable_redirect_to {
            note = format!("  -> redirect noto verso {dest} (risolvibile con --fix-redirects)");
        } else if let Some(code) = entry.source_broken_status {
            note = format!("  (già HTTP {code} sul sito sorgente)");
        } else if entry.source_broken_unknown {
            note = "  (errore già presente sul sito sorgente)".to_string();
        }

        let refs_preview = format_referrers_preview(&entry.referrers, 3);
        println!(
            "  {badge} {}  ({} file: {}){note}",
            entry.target,
            entry.referrers.len(),
            refs_preview
        );
    }

    if fixable > 0 {
        println!();
        println!(
            "Suggerimento: esegui `joomla2static --fix-redirects --output {}` per risolvere automaticamente {} redirect interni.",
            report.output_dir.display(),
            fixable
        );
    }
    println!();
}

fn format_referrers_preview(referrers: &[String], max_shown: usize) -> String {
    if referrers.len() <= max_shown {
        referrers.join(", ")
    } else {
        let shown = referrers[..max_shown].join(", ");
        format!("{shown}, +{} altri", referrers.len() - max_shown)
    }
}

#[allow(clippy::too_many_arguments)]
fn check_single_ref(
    output_dir: &Path,
    doc_rel_path: &Path,
    referrer_str: &str,
    raw_ref: &str,
    kind: LocalRefKind,
    hints: &ReportHints,
    page_links_checked: &mut usize,
    asset_refs_checked: &mut usize,
    missing: &mut BTreeMap<(LocalRefKind, String), MissingAccumulator>,
) {
    match resolve_local_ref(doc_rel_path, raw_ref) {
        LocalRef::Ignored => {}
        LocalRef::Invalid => {
            match kind {
                LocalRefKind::PageLink => *page_links_checked += 1,
                LocalRefKind::Asset => *asset_refs_checked += 1,
            }
            let key = (kind, format!("<percorso non valido: {}>", raw_ref.trim()));
            missing
                .entry(key)
                .or_default()
                .referrers
                .insert(referrer_str.to_string());
        }
        LocalRef::Local {
            path,
            trailing_slash,
            ..
        } => {
            match kind {
                LocalRefKind::PageLink => *page_links_checked += 1,
                LocalRefKind::Asset => *asset_refs_checked += 1,
            }

            if local_target_exists(output_dir, &path, trailing_slash) {
                return;
            }

            let target_str = path.to_string_lossy().into_owned();
            let entry = missing.entry((kind, target_str)).or_default();
            entry.referrers.insert(referrer_str.to_string());

            if entry.fixable_redirect_to.is_none()
                && let Some(dest) = hints
                    .redirect_map
                    .get(&path)
                    .or_else(|| hints.redirect_map.get(&path.join("index.html")))
            {
                entry.fixable_redirect_to = Some(dest.to_string_lossy().into_owned());
            }

            if entry.source_broken_status.is_none()
                && !entry.source_broken_unknown
                && let Some(status_opt) = hints
                    .source_broken
                    .get(&path)
                    .or_else(|| hints.source_broken.get(&path.join("index.html")))
            {
                match status_opt {
                    Some(code) => entry.source_broken_status = Some(*code),
                    None => entry.source_broken_unknown = true,
                }
            }
        }
    }
}

fn local_target_exists(output_dir: &Path, rel_target: &Path, trailing_slash: bool) -> bool {
    let full = output_dir.join(rel_target);
    if full.is_file() {
        return true;
    }
    if !trailing_slash && full.is_dir() && full.join("index.html").is_file() {
        return true;
    }
    false
}

/// Extracts all local candidate references from an HTML file using streaming `lol_html`.
fn extract_html_refs(
    html_bytes: &[u8],
    doc_rel_path: &Path,
) -> AppResult<Vec<(String, LocalRefKind)>> {
    let refs: Rc<RefCell<Vec<(String, LocalRefKind)>>> = Rc::new(RefCell::new(Vec::new()));
    let style_buffer = Rc::new(RefCell::new(String::new()));

    let refs_a = Rc::clone(&refs);
    let refs_link = Rc::clone(&refs);
    let refs_script = Rc::clone(&refs);
    let refs_media = Rc::clone(&refs);
    let refs_data = Rc::clone(&refs);
    let refs_style = Rc::clone(&refs);
    let refs_style_tag = Rc::clone(&refs);
    let style_buf = Rc::clone(&style_buffer);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("a[href], area[href]", move |el| {
                    if let Some(raw_href) = el.get_attribute("href") {
                        let decoded = decode_html_entities(&raw_href);
                        let kind = classify_anchor_kind(&decoded);
                        refs_a.borrow_mut().push((decoded, kind));
                    }
                    Ok(())
                }),
                element!("link[href]", move |el| {
                    let is_asset_rel = el
                        .get_attribute("rel")
                        .is_some_and(|rel| is_asset_link_rel(&rel));
                    if is_asset_rel
                        && let Some(raw_href) = el.get_attribute("href")
                    {
                        refs_link
                            .borrow_mut()
                            .push((decode_html_entities(&raw_href), LocalRefKind::Asset));
                    }
                    Ok(())
                }),
                element!("script[src]", move |el| {
                    if let Some(raw_src) = el.get_attribute("src") {
                        refs_script
                            .borrow_mut()
                            .push((decode_html_entities(&raw_src), LocalRefKind::Asset));
                    }
                    Ok(())
                }),
                element!("img, source, video, audio, embed, object", move |el| {
                    let tag = el.tag_name();
                    let single_attrs: &[&str] = match tag.as_str() {
                        "img" | "source" | "audio" | "embed" => &["src"],
                        "video" => &["src", "poster"],
                        "object" => &["data"],
                        _ => &[],
                    };
                    let mut out = refs_media.borrow_mut();
                    for &attr in single_attrs {
                        if let Some(raw_val) = el.get_attribute(attr) {
                            out.push((decode_html_entities(&raw_val), LocalRefKind::Asset));
                        }
                    }
                    if matches!(tag.as_str(), "img" | "source")
                        && let Some(raw_srcset) = el.get_attribute("srcset")
                    {
                        let decoded = decode_html_entities(&raw_srcset);
                        for entry in parse_srcset(&decoded) {
                            out.push((entry.url, LocalRefKind::Asset));
                        }
                    }
                    Ok(())
                }),
                element!(
                    "[data-src], [data-lazy-src], [data-original], [data-bg], [data-background], [data-srcset], [data-lazy-srcset], [data-sources], [data-attrs]",
                    move |el| {
                        let mut out = refs_data.borrow_mut();
                        for attr in [
                            "data-src",
                            "data-lazy-src",
                            "data-original",
                            "data-bg",
                            "data-background",
                        ] {
                            if let Some(raw_val) = el.get_attribute(attr) {
                                out.push((decode_html_entities(&raw_val), LocalRefKind::Asset));
                            }
                        }
                        for attr in ["data-srcset", "data-lazy-srcset"] {
                            if let Some(raw_srcset) = el.get_attribute(attr) {
                                let decoded = decode_html_entities(&raw_srcset);
                                for entry in parse_srcset(&decoded) {
                                    out.push((entry.url, LocalRefKind::Asset));
                                }
                            }
                        }
                        for json_attr in ["data-sources", "data-attrs"] {
                            if let Some(raw_json) = el.get_attribute(json_attr) {
                                extract_json_media_refs(&raw_json, &mut out);
                            }
                        }
                        Ok(())
                    }
                ),
                element!("[style]", move |el| {
                    if let Some(raw_style) = el.get_attribute("style") {
                        let mut out = refs_style.borrow_mut();
                        let _ = rewrite_inline_style_urls(&raw_style, |raw_url| {
                            out.push((raw_url.to_string(), LocalRefKind::Asset));
                            None
                        });
                    }
                    Ok(())
                }),
                text!("style", move |chunk| {
                    let mut buf = style_buf.borrow_mut();
                    buf.push_str(chunk.as_str());
                    if chunk.last_in_text_node() {
                        if !buf.trim().is_empty() {
                            let mut out = refs_style_tag.borrow_mut();
                            let _ = rewrite_css_tokens(&buf, |raw_url| {
                                out.push((raw_url.to_string(), LocalRefKind::Asset));
                                None
                            });
                        }
                        buf.clear();
                    }
                    Ok(())
                }),
            ],
            ..Settings::new()
        },
        |_chunk: &[u8]| {},
    );

    rewriter
        .write(html_bytes)
        .and_then(|()| rewriter.end())
        .map_err(|err| AppError::HtmlRewrite {
            url: doc_rel_path.display().to_string(),
            message: err.to_string(),
        })?;

    Ok(refs.take())
}

fn classify_anchor_kind(raw_href: &str) -> LocalRefKind {
    let path_only = raw_href
        .split('#')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if let Ok(fake) = Url::parse("https://local.invalid/").and_then(|u| u.join(path_only))
        && looks_like_asset_path(&fake)
    {
        return LocalRefKind::Asset;
    }
    LocalRefKind::PageLink
}

fn extract_json_media_refs(raw_attr: &str, out: &mut Vec<(String, LocalRefKind)>) {
    let decoded = decode_html_entities(raw_attr);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&decoded) else {
        return;
    };

    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                extract_json_media_object(&item, out);
            }
        }
        serde_json::Value::Object(_) => {
            extract_json_media_object(&value, out);
        }
        _ => {}
    }
}

fn extract_json_media_object(value: &serde_json::Value, out: &mut Vec<(String, LocalRefKind)>) {
    let Some(obj) = value.as_object() else {
        return;
    };
    if let Some(srcset_val) = obj.get("srcset").and_then(serde_json::Value::as_str) {
        let decoded = decode_html_entities(srcset_val);
        for entry in parse_srcset(&decoded) {
            out.push((entry.url, LocalRefKind::Asset));
        }
    }
    if let Some(src_val) = obj.get("src").and_then(serde_json::Value::as_str) {
        out.push((decode_html_entities(src_val), LocalRefKind::Asset));
    }
}

async fn load_report_hints(output_dir: &Path, report_path: Option<&Path>) -> ReportHints {
    let json_path = report_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output_dir.join("migration-report.json"));

    let Ok(raw) = tokio::fs::read_to_string(&json_path).await else {
        return ReportHints::default();
    };
    let Ok(report) = serde_json::from_str::<MigrationReport>(&raw) else {
        return ReportHints::default();
    };

    let mut redirect_pairs = Vec::new();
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
        redirect_pairs.push((from_url, to_url));
    }
    let dynamic_mapping = DynamicPageMapping::from_report_str(&report.dynamic_page_mapping);
    let redirect_map =
        build_html_redirect_map_with_mapping(output_dir, &redirect_pairs, dynamic_mapping);

    let mut source_broken = HashMap::new();
    for broken in &report.broken_links {
        if let Ok(url) = Url::parse(&broken.url) {
            let is_asset = looks_like_asset_path(&url);
            if let Ok(local_path) =
                url_to_local_path_with_mapping(&url, !is_asset, dynamic_mapping)
            {
                source_broken.insert(local_path, broken.status);
            }
        }
    }

    ReportHints {
        redirect_map,
        source_broken,
    }
}

fn collect_checkable_files(root: &Path) -> AppResult<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut html_files = Vec::new();
    let mut css_files = Vec::new();
    walk_check_dir(root, root, &mut html_files, &mut css_files)?;
    html_files.sort();
    css_files.sort();
    Ok((html_files, css_files))
}

fn walk_check_dir(
    root: &Path,
    current: &Path,
    html_files: &mut Vec<PathBuf>,
    css_files: &mut Vec<PathBuf>,
) -> AppResult<()> {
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
            walk_check_dir(root, &path, html_files, css_files)?;
        } else if file_type.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase());
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            match ext.as_deref() {
                Some("html" | "htm") => {
                    if rel != Path::new("migration-report.html") {
                        html_files.push(rel.to_path_buf());
                    }
                }
                Some("css") => {
                    css_files.push(rel.to_path_buf());
                }
                _ => {}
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
    async fn detects_missing_pages_and_assets_and_passes_when_valid() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();

        tokio::fs::create_dir_all(root.join("css"))
            .await
            .expect("mkdir css");
        tokio::fs::create_dir_all(root.join("servizi"))
            .await
            .expect("mkdir servizi");
        tokio::fs::write(root.join("servizi/index.html"), "<html><body>OK</body></html>")
            .await
            .expect("write servizi");
        tokio::fs::write(
            root.join("css/site.css"),
            "body { background: url('../img/missing-bg.jpg'); }",
        )
        .await
        .expect("write css");
        tokio::fs::write(
            root.join("index.html"),
            r#"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="css/site.css?v=1">
  <link rel="canonical" href="https://example.com/">
</head>
<body>
  <a href="servizi/">Servizi OK</a>
  <a href="condizionamento.html#top">Missing Page</a>
  <a href="https://external.org/out">External</a>
  <img src="img/missing-hero.png" srcset="img/missing-hero.png 1x">
</body>
</html>"#,
        )
        .await
        .expect("write index");

        let report = check_static_site(root, None).await.expect("check");
        assert!(!report.is_clean());
        assert_eq!(report.html_files_checked, 2);
        assert_eq!(report.css_files_checked, 1);

        let targets: Vec<(&LocalRefKind, &str)> = report
            .missing_targets
            .iter()
            .map(|m| (&m.kind, m.target.as_str()))
            .collect();
        assert!(targets.contains(&(&LocalRefKind::PageLink, "condizionamento.html")));
        assert!(targets.contains(&(&LocalRefKind::Asset, "img/missing-hero.png")));
        assert!(targets.contains(&(&LocalRefKind::Asset, "img/missing-bg.jpg")));

        // Fix all missing targets and verify clean pass.
        tokio::fs::create_dir_all(root.join("img"))
            .await
            .expect("mkdir img");
        tokio::fs::write(root.join("condizionamento.html"), "<html></html>")
            .await
            .expect("write cond");
        tokio::fs::write(root.join("img/missing-hero.png"), b"PNG")
            .await
            .expect("write png");
        tokio::fs::write(root.join("img/missing-bg.jpg"), b"JPG")
            .await
            .expect("write jpg");

        let clean = check_static_site(root, None).await.expect("second check");
        assert!(clean.is_clean());
    }
}
