//! Removes dead Joomla / plugin runtime artifacts from static HTML pages.
//!
//! Used both during live crawling (via predicates shared with [`crate::rewriter`]) and in
//! standalone offline mode (`--clean-joomla`) for already-downloaded output directories:
//! - Weeblr **4SEO** backend cron & Web Vitals probe blocks (`<script class="4SEO_cron">`,
//!   `<noscript class="4SEO_cron">`, `<script class="4SEO_performance_probe">`) and any
//!   `/_wblapi` / `/forseo/v1/cron/` beacon `<img>` tags, while preserving valid SEO meta/link
//!   tags (`4SEO_ogp_tag`, `4SEO_tcards_tag`, `4SEO_auto_canonical`, `4SEO_robots_tag`).
//! - Joomla session keepalive scripts (`keepalive.js`, `keepalive.min.js`, `keepalive-es5.min.js`).
//! - Joomla `<meta name="generator">` tags and hidden 32-hex CSRF token `<input>` fields.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, bail};
use lol_html::{HtmlRewriter, Settings, element};

use crate::error::{AppError, AppResult};
use crate::parser::{is_joomla_csrf_token_name, is_joomla_generator};
use crate::redirects::is_redirect_stub_bytes;
use crate::reporter::html_report_path_for;

/// Configuration for [`clean_joomla_artifacts_in_site`].
#[derive(Debug, Clone)]
pub struct CleanJoomlaConfig {
    pub output_dir: PathBuf,
    pub report_path: Option<PathBuf>,
}

/// Summary statistics returned by [`clean_joomla_artifacts_in_site`].
#[derive(Debug, Clone, Default)]
pub struct CleanJoomlaSummary {
    pub html_files_scanned: usize,
    pub html_files_updated: usize,
    pub fourseo_elements_removed: usize,
    pub keepalive_scripts_removed: usize,
    pub generators_removed: usize,
    pub csrf_inputs_removed: usize,
}

impl CleanJoomlaSummary {
    pub fn total_removed(&self) -> usize {
        self.fourseo_elements_removed
            + self.keepalive_scripts_removed
            + self.generators_removed
            + self.csrf_inputs_removed
    }
}

/// Returns `true` if a `class` attribute belongs to a dead 4SEO/Weeblr runtime `<script>` or
/// `<noscript>` block (never matches valid SEO `<meta>`/`<link>` classes like `4SEO_ogp_tag`).
pub fn is_joomla_runtime_junk_class(class_attr: &str) -> bool {
    class_attr.split_whitespace().any(|tok| {
        tok.eq_ignore_ascii_case("4seo_cron")
            || tok.eq_ignore_ascii_case("4seo_performance_probe")
    })
}

/// Returns `true` if an image/beacon URL targets a Weeblr 4SEO runtime endpoint (`_wblapi` /
/// `/forseo/v1/cron/`).
pub fn is_wblapi_runtime_url(raw_url: &str) -> bool {
    let lower = raw_url.to_ascii_lowercase();
    lower.contains("_wblapi") || lower.contains("/forseo/v1/cron/") || lower.contains("/forseo/v1/perf/")
}

/// Returns `true` if a `<script src="...">` points to Joomla's session keepalive script
/// (e.g. `media/system/js/keepalive.min.js`, `keepalive-es5.min.js`), which only pings PHP
/// to keep a Joomla session alive.
pub fn is_joomla_keepalive_script_src(raw_src: &str) -> bool {
    let without_frag = raw_src.split('#').next().unwrap_or(raw_src);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let file_name = without_query
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    matches!(
        file_name.as_str(),
        "keepalive.js" | "keepalive.min.js" | "keepalive-es5.js" | "keepalive-es5.min.js"
    )
}

/// Per-document removal counts returned by [`clean_joomla_html`].
#[derive(Debug, Clone, Default)]
pub struct CleanHtmlCounts {
    pub fourseo_elements_removed: usize,
    pub keepalive_scripts_removed: usize,
    pub generators_removed: usize,
    pub csrf_inputs_removed: usize,
}

impl CleanHtmlCounts {
    pub fn total(&self) -> usize {
        self.fourseo_elements_removed
            + self.keepalive_scripts_removed
            + self.generators_removed
            + self.csrf_inputs_removed
    }
}

/// Strips dead Joomla/plugin runtime artifacts from a single HTML document in memory.
pub fn clean_joomla_html(html_bytes: &[u8], doc_label: &str) -> AppResult<(Vec<u8>, CleanHtmlCounts)> {
    let counts = Rc::new(RefCell::new(CleanHtmlCounts::default()));
    let mut output = Vec::with_capacity(html_bytes.len());

    let c_script = Rc::clone(&counts);
    let c_noscript = Rc::clone(&counts);
    let c_img = Rc::clone(&counts);
    let c_meta = Rc::clone(&counts);
    let c_csrf = Rc::clone(&counts);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                // 1. Remove 4SEO cron/probe scripts and Joomla keepalive scripts.
                element!("script", move |el| {
                    if let Some(cls) = el.get_attribute("class")
                        && is_joomla_runtime_junk_class(&cls)
                    {
                        el.remove();
                        c_script.borrow_mut().fourseo_elements_removed += 1;
                        return Ok(());
                    }
                    if let Some(src) = el.get_attribute("src") {
                        if is_wblapi_runtime_url(&src) {
                            el.remove();
                            c_script.borrow_mut().fourseo_elements_removed += 1;
                            return Ok(());
                        }
                        if is_joomla_keepalive_script_src(&src) {
                            el.remove();
                            c_script.borrow_mut().keepalive_scripts_removed += 1;
                            return Ok(());
                        }
                    }
                    Ok(())
                }),
                // 2. Remove 4SEO cron <noscript> wrapper.
                element!("noscript[class]", move |el| {
                    if let Some(cls) = el.get_attribute("class")
                        && is_joomla_runtime_junk_class(&cls)
                    {
                        el.remove();
                        c_noscript.borrow_mut().fourseo_elements_removed += 1;
                    }
                    Ok(())
                }),
                // 3. Remove standalone 4SEO/Weeblr cron pixel <img> tags if present outside <noscript>.
                element!("img[src]", move |el| {
                    if let Some(src) = el.get_attribute("src")
                        && is_wblapi_runtime_url(&src)
                    {
                        el.remove();
                        c_img.borrow_mut().fourseo_elements_removed += 1;
                    }
                    Ok(())
                }),
                // 4. Remove Joomla <meta name="generator"> tags.
                element!("meta[name]", move |el| {
                    let is_gen = el
                        .get_attribute("name")
                        .is_some_and(|n| n.eq_ignore_ascii_case("generator"));
                    let is_joomla = el
                        .get_attribute("content")
                        .is_some_and(|c| is_joomla_generator(&c));
                    if is_gen && is_joomla {
                        el.remove();
                        c_meta.borrow_mut().generators_removed += 1;
                    }
                    Ok(())
                }),
                // 5. Remove hidden Joomla CSRF token inputs.
                element!("input[type]", move |el| {
                    let is_hidden = el
                        .get_attribute("type")
                        .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
                    if !is_hidden {
                        return Ok(());
                    }
                    let has_csrf_name = el
                        .get_attribute("name")
                        .is_some_and(|n| is_joomla_csrf_token_name(n.trim()));
                    let has_csrf_value = el
                        .get_attribute("value")
                        .is_some_and(|v| v.trim() == "1");
                    if has_csrf_name && has_csrf_value {
                        el.remove();
                        c_csrf.borrow_mut().csrf_inputs_removed += 1;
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
            url: doc_label.to_string(),
            message: err.to_string(),
        })?;

    let final_counts = counts.take();
    Ok((output, final_counts))
}

/// Cleans dead Joomla / 4SEO runtime artifacts across all HTML files in `cfg.output_dir`.
///
/// Skips `migration-report.html` (or custom report HTML) and redirect stubs.
pub async fn clean_joomla_artifacts_in_site(
    cfg: &CleanJoomlaConfig,
) -> anyhow::Result<CleanJoomlaSummary> {
    if !cfg.output_dir.exists() || !cfg.output_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            cfg.output_dir.display()
        );
    }

    let report_json = cfg
        .report_path
        .clone()
        .unwrap_or_else(|| cfg.output_dir.join("migration-report.json"));
    let report_html = html_report_path_for(&report_json);

    let html_files = collect_html_files(&cfg.output_dir, &report_html)?;
    let mut summary = CleanJoomlaSummary::default();

    for rel_path in html_files {
        let full_path = cfg.output_dir.join(&rel_path);
        let bytes = tokio::fs::read(&full_path)
            .await
            .with_context(|| format!("failed to read HTML file '{}'", full_path.display()))?;

        if is_redirect_stub_bytes(&bytes) {
            continue;
        }
        summary.html_files_scanned += 1;

        let (cleaned, counts) = clean_joomla_html(&bytes, &rel_path.display().to_string())?;
        if counts.total() > 0 && cleaned != bytes {
            tokio::fs::write(&full_path, &cleaned)
                .await
                .with_context(|| format!("failed to write cleaned HTML '{}'", full_path.display()))?;
            summary.html_files_updated += 1;
            summary.fourseo_elements_removed += counts.fourseo_elements_removed;
            summary.keepalive_scripts_removed += counts.keepalive_scripts_removed;
            summary.generators_removed += counts.generators_removed;
            summary.csrf_inputs_removed += counts.csrf_inputs_removed;
        }
    }

    Ok(summary)
}

/// Prints a concise Italian terminal summary for `--clean-joomla`.
pub fn print_clean_joomla_summary(summary: &CleanJoomlaSummary, output_dir: &Path) {
    println!("\n=== Pulizia Residui Joomla / 4SEO ===");
    println!("Cartella:               {}", output_dir.display());
    println!(
        "HTML scansionati:       {} ({} aggiornati)",
        summary.html_files_scanned, summary.html_files_updated
    );
    println!("Elementi 4SEO rimossi:  {}", summary.fourseo_elements_removed);
    if summary.keepalive_scripts_removed > 0 {
        println!(
            "Script keepalive rimossi: {}",
            summary.keepalive_scripts_removed
        );
    }
    if summary.generators_removed > 0 {
        println!("Meta generator rimossi: {}", summary.generators_removed);
    }
    if summary.csrf_inputs_removed > 0 {
        println!("Token CSRF rimossi:     {}", summary.csrf_inputs_removed);
    }
}

fn collect_html_files(root: &Path, report_html_path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let canon_root = std::fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize '{}'", root.display()))?;
    let skip_report_rel = std::fs::canonicalize(report_html_path)
        .ok()
        .and_then(|p| p.strip_prefix(&canon_root).ok().map(Path::to_path_buf));

    let mut files = Vec::new();
    walk_html_dir(&canon_root, &canon_root, skip_report_rel.as_deref(), &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_html_dir(
    root: &Path,
    dir: &Path,
    skip_report_rel: Option<&Path>,
    out: &mut Vec<PathBuf>,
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
            walk_html_dir(root, &path, skip_report_rel, out)?;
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

        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
        {
            out.push(rel);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_4seo_cron_probe_and_keepalive_while_preserving_seo_meta_tags() {
        let html = br#"<!doctype html>
<html>
<head>
  <meta name="generator" content="Joomla! - Open Source Content Management">
  <meta property="og:title" content="Mira Arredo Bagno" class="4SEO_ogp_tag">
  <meta name="twitter:card" content="summary" class="4SEO_tcards_tag">
  <link rel="canonical" href="https://www.arredobagnomira.it/" class="4SEO_auto_canonical">
  <script src="/media/system/js/keepalive.min.js?v=1"></script>
  <script src="/templates/yootheme/js/theme.js"></script>
</head>
<body>
  <main><h1>Contenuto</h1></main>
  <form><input type="hidden" name="0123456789abcdef0123456789abcdef" value="1"></form>
  <noscript class="4SEO_cron">
    <img aria-hidden="true" alt="" src="https://www.arredobagnomira.it/index.php/_wblapi?nolangfilter=1&_wblapi=/forseo/v1/cron/image/" />
  </noscript>
  <script class="4SEO_cron" data-speed-no-transform>setTimeout(function(){}, 3000);</script>
  <script class="4SEO_performance_probe" data-speed-no-transform>var forseoPerfProbeEndpoint = '...';</script>
</body>
</html>"#;

        let (cleaned, counts) = clean_joomla_html(html, "index.html").unwrap();
        let out = String::from_utf8(cleaned.clone()).unwrap();

        assert_eq!(counts.fourseo_elements_removed, 3);
        assert_eq!(counts.keepalive_scripts_removed, 1);
        assert_eq!(counts.generators_removed, 1);
        assert_eq!(counts.csrf_inputs_removed, 1);

        // Dead runtime elements must be gone.
        assert!(!out.contains("4SEO_cron"));
        assert!(!out.contains("4SEO_performance_probe"));
        assert!(!out.contains("_wblapi"));
        assert!(!out.contains("keepalive.min.js"));
        assert!(!out.contains("Joomla! - Open Source"));
        assert!(!out.contains("0123456789abcdef0123456789abcdef"));

        // Good SEO tags and site scripts must remain intact.
        assert!(out.contains(r#"class="4SEO_ogp_tag""#));
        assert!(out.contains(r#"class="4SEO_tcards_tag""#));
        assert!(out.contains(r#"class="4SEO_auto_canonical""#));
        assert!(out.contains(r#"/templates/yootheme/js/theme.js"#));
        assert!(out.contains("<h1>Contenuto</h1>"));

        // Idempotent second pass removes nothing.
        let (again, counts2) = clean_joomla_html(&cleaned, "index.html").unwrap();
        assert_eq!(counts2.total(), 0);
        assert_eq!(again, cleaned);
    }
}
