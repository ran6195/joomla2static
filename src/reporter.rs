//! Live progress tracking (`indicatif`), terminal summaries, and `migration-report.json` export.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::{Deserialize, Serialize};

use crate::cli::{Config, LinkMode, SiteProfile};
use crate::crawler::CrawlSummary;
use crate::downloader::ResourceKind;
use crate::error::{AppError, AppResult};
use crate::parser::{DynamicFinding, FormFinding};

/// Thin wrapper around an optional `indicatif` progress bar rendered on `stderr`.
/// Automatically hidden when `enabled` is `false` or when `stderr` is not a TTY.
pub struct ProgressTracker {
    bar: Option<ProgressBar>,
}

impl ProgressTracker {
    /// Creates a new [`ProgressTracker`].
    pub fn new(enabled: bool) -> Self {
        if !enabled {
            return Self { bar: None };
        }

        let bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr_with_hz(10));
        let style = ProgressStyle::with_template(
            "{spinner:.cyan} [{elapsed_precise}] {msg}",
        )
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
        .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", "✓"]);

        bar.set_style(style);
        bar.enable_steady_tick(Duration::from_millis(120));
        bar.set_message("Avvio crawling...");

        Self { bar: Some(bar) }
    }

    /// Updates the displayed live progress counters and active path.
    pub fn update(
        &self,
        pages: usize,
        assets: usize,
        broken: usize,
        queued: usize,
        in_flight: usize,
        current_path: &str,
    ) {
        if let Some(ref bar) = self.bar {
            let short_path = truncate_middle(current_path, 48);
            bar.set_message(format!(
                "Pagine: {pages} | Asset: {assets} | Errori: {broken} | Coda: {queued} (+{in_flight}) | {short_path}"
            ));
        }
    }

    /// Stops and clears or finalizes the progress bar cleanly.
    pub fn finish(&self, interrupted: bool, pages: usize, assets: usize, broken: usize) {
        if let Some(ref bar) = self.bar {
            let status = if interrupted {
                "Interrotto (report parziale salvato)"
            } else {
                "Completato"
            };
            bar.finish_with_message(format!(
                "{status} — Pagine: {pages} | Asset: {assets} | Errori: {broken}"
            ));
        }
    }
}

/// Top-level JSON migration report exported to `migration-report.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationReport {
    #[serde(default)]
    pub tool_name: String,
    #[serde(default)]
    pub site_profile: String,
    #[serde(default)]
    pub dynamic_page_mapping: String,
    pub start_url: String,
    pub output_dir: String,
    pub link_mode: String,
    pub duration_ms: u64,
    pub interrupted: bool,
    pub stats: MigrationStats,
    pub pages: Vec<ReportedPage>,
    pub broken_links: Vec<ReportedBrokenLink>,
    pub redirects: Vec<ReportedRedirect>,
    pub pages_requiring_manual_review: Vec<ManualReviewPage>,
}

impl MigrationReport {
    /// Returns the display CLI name for this report (`joomla2static` or `site2static`).
    pub fn display_tool_name(&self) -> &str {
        if self.tool_name.trim().is_empty() {
            "joomla2static"
        } else {
            self.tool_name.as_str()
        }
    }

    /// Returns `true` when this report was generated under the CMS-agnostic generic profile.
    pub fn is_generic_profile(&self) -> bool {
        SiteProfile::from_report_str(&self.site_profile) == SiteProfile::Generic
    }
}

/// Aggregate numeric statistics for the migration run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationStats {
    pub pages_downloaded: usize,
    pub assets_downloaded: usize,
    pub assets_by_type: BTreeMap<String, usize>,
    pub total_bytes_written: usize,
    pub sitemap_urls_loaded: usize,
    pub broken_links_count: usize,
    pub redirects_count: usize,
    #[serde(default)]
    pub redirect_links_rewritten: usize,
    #[serde(default)]
    pub redirect_stubs_created: usize,
    pub pages_with_forms_count: usize,
    pub pages_with_dynamic_findings_count: usize,
    pub generators_removed: usize,
    pub base_tags_removed: usize,
    pub csrf_tokens_removed: usize,
}

/// Per-page entry included in [`MigrationReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportedPage {
    pub requested_url: String,
    pub final_url: String,
    pub status: u16,
    pub relative_path: String,
    pub bytes_written: usize,
    pub removed_generator: bool,
    pub removed_base_tag: bool,
    pub removed_csrf_inputs: usize,
    pub forms_count: usize,
    pub dynamic_findings_count: usize,
}

/// Broken link / fetch error entry with full referrer attribution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportedBrokenLink {
    pub url: String,
    pub status: Option<u16>,
    pub reason: String,
    pub referrers: Vec<String>,
}

/// Redirect observed during crawling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportedRedirect {
    pub from: String,
    pub to: String,
    pub status: u16,
    pub external: bool,
}

/// Page containing `<form>` elements or Joomla dynamic endpoints requiring post-migration work.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualReviewPage {
    pub url: String,
    pub relative_path: String,
    pub removed_csrf_inputs: usize,
    pub forms: Vec<FormFinding>,
    pub dynamic_findings: Vec<DynamicFinding>,
}

impl MigrationReport {
    /// Builds a structured [`MigrationReport`] from the completed [`CrawlSummary`].
    pub fn from_crawl(config: &Config, summary: &CrawlSummary, duration: Duration) -> Self {
        let mut assets_by_type: BTreeMap<String, usize> = BTreeMap::new();
        let mut asset_bytes: usize = 0;

        for asset in &summary.assets {
            asset_bytes += asset.bytes_written;
            let category = classify_asset_category(&asset.relative_path, asset.kind);
            *assets_by_type.entry(category.to_string()).or_insert(0) += 1;
        }

        let mut page_bytes: usize = 0;
        let mut generators_removed = 0;
        let mut base_tags_removed = 0;
        let mut csrf_tokens_removed = 0;
        let mut pages_with_forms_count = 0;
        let mut pages_with_dynamic_findings_count = 0;

        let mut pages = Vec::with_capacity(summary.pages.len());
        let mut pages_requiring_manual_review = Vec::new();

        for page in &summary.pages {
            page_bytes += page.bytes_written;
            if page.removed_generator {
                generators_removed += 1;
            }
            if page.removed_base_tag {
                base_tags_removed += 1;
            }
            csrf_tokens_removed += page.removed_csrf_inputs;
            if !page.forms.is_empty() {
                pages_with_forms_count += 1;
            }
            if !page.dynamic_findings.is_empty() {
                pages_with_dynamic_findings_count += 1;
            }

            let rel_path_str = page.relative_path.to_string_lossy().into_owned();
            pages.push(ReportedPage {
                requested_url: page.requested_url.to_string(),
                final_url: page.final_url.to_string(),
                status: page.status,
                relative_path: rel_path_str.clone(),
                bytes_written: page.bytes_written,
                removed_generator: page.removed_generator,
                removed_base_tag: page.removed_base_tag,
                removed_csrf_inputs: page.removed_csrf_inputs,
                forms_count: page.forms.len(),
                dynamic_findings_count: page.dynamic_findings.len(),
            });

            if !page.forms.is_empty() || !page.dynamic_findings.is_empty() {
                pages_requiring_manual_review.push(ManualReviewPage {
                    url: page.final_url.to_string(),
                    relative_path: rel_path_str,
                    removed_csrf_inputs: page.removed_csrf_inputs,
                    forms: page.forms.clone(),
                    dynamic_findings: page.dynamic_findings.clone(),
                });
            }
        }

        let broken_links: Vec<ReportedBrokenLink> = summary
            .broken_links
            .iter()
            .map(|b| ReportedBrokenLink {
                url: b.url.to_string(),
                status: b.status,
                reason: b.reason.clone(),
                referrers: b.referrers.clone(),
            })
            .collect();

        let redirects: Vec<ReportedRedirect> = summary
            .redirects
            .iter()
            .map(|r| ReportedRedirect {
                from: r.from.to_string(),
                to: r.to.clone(),
                status: r.status,
                external: r.external,
            })
            .collect();

        let link_mode = match config.link_mode {
            LinkMode::RootRelative => "root-relative",
            LinkMode::Relative => "relative",
        }
        .to_string();

        Self {
            tool_name: config.tool_name.clone(),
            site_profile: config.profile.as_str().to_string(),
            dynamic_page_mapping: config.dynamic_page_mapping.as_str().to_string(),
            start_url: config.start_url.to_string(),
            output_dir: config.output_dir.to_string_lossy().into_owned(),
            link_mode,
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            interrupted: summary.interrupted,
            stats: MigrationStats {
                pages_downloaded: summary.pages.len(),
                assets_downloaded: summary.assets.len(),
                assets_by_type,
                total_bytes_written: page_bytes + asset_bytes,
                sitemap_urls_loaded: summary.sitemap_urls_loaded,
                broken_links_count: broken_links.len(),
                redirects_count: redirects.len(),
                redirect_links_rewritten: summary.redirect_fix.links_rewritten,
                redirect_stubs_created: summary.redirect_fix.stubs_created,
                pages_with_forms_count,
                pages_with_dynamic_findings_count,
                generators_removed,
                base_tags_removed,
                csrf_tokens_removed,
            },
            pages,
            broken_links,
            redirects,
            pages_requiring_manual_review,
        }
    }
}

/// Serializes `report` as pretty-printed JSON and writes it to `path`.
pub async fn write_json_report(path: &Path, report: &MigrationReport) -> AppResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| AppError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
    }

    let json = serde_json::to_vec_pretty(report)?;
    tokio::fs::write(path, json)
        .await
        .map_err(|source| AppError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    Ok(())
}

/// Derives the sibling `.html` report path from a JSON report path
/// (e.g. `dist/migration-report.json` -> `dist/migration-report.html`).
pub fn html_report_path_for(json_path: &Path) -> std::path::PathBuf {
    json_path.with_extension("html")
}

/// Reads an existing `migration-report.json` file and writes a human-readable HTML report
/// alongside it (or to `output_html_path` if provided).
pub async fn render_html_from_json_file(
    json_path: &Path,
    output_html_path: Option<&Path>,
) -> AppResult<std::path::PathBuf> {
    let raw = tokio::fs::read_to_string(json_path)
        .await
        .map_err(|source| AppError::Io {
            path: json_path.to_path_buf(),
            source,
        })?;
    let report: MigrationReport = serde_json::from_str(&raw)?;
    let target = output_html_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| html_report_path_for(json_path));
    write_html_report(&target, &report).await?;
    Ok(target)
}

/// Writes a self-contained, human-readable HTML report to `path`.
pub async fn write_html_report(path: &Path, report: &MigrationReport) -> AppResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| AppError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
    }

    let html = render_html_report(report);
    tokio::fs::write(path, html.as_bytes())
        .await
        .map_err(|source| AppError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    Ok(())
}

/// Renders a [`MigrationReport`] as a standalone, responsive, accessible HTML dashboard.
pub fn render_html_report(report: &MigrationReport) -> String {
    use std::fmt::Write;

    let mut html = String::with_capacity(16 * 1024);

    let status_badge = if report.interrupted {
        r#"<span class="badge badge-warn">Interrotto (parziale)</span>"#
    } else if report.stats.broken_links_count > 0 {
        r#"<span class="badge badge-warn">Completato con avvisi</span>"#
    } else {
        r#"<span class="badge badge-ok">Completato</span>"#
    };

    let duration_str = format!("{:.2}s", report.duration_ms as f64 / 1000.0);
    let size_str = format_bytes(report.stats.total_bytes_written);

    let form_pages: Vec<&ManualReviewPage> = report
        .pages_requiring_manual_review
        .iter()
        .filter(|p| !p.forms.is_empty())
        .collect();

    let dynamic_pages: Vec<&ManualReviewPage> = report
        .pages_requiring_manual_review
        .iter()
        .filter(|p| !p.dynamic_findings.is_empty())
        .collect();

    let mut asset_chips = String::new();
    for (kind, count) in &report.stats.assets_by_type {
        let _ = write!(
            asset_chips,
            r#"<span class="chip"><strong>{}</strong> {}</span>"#,
            count,
            escape_html(kind)
        );
    }

    let _ = write!(
        html,
        r#"<!DOCTYPE html>
<html lang="it">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>Report Migrazione — {title}</title>
<style>
:root {{
  --bg-light: #f6f8fa;
  --bg-dark: #0f1419;
  --surface-light: #ffffff;
  --surface-dark: #161d24;
  --surface-alt-light: #f0f3f6;
  --surface-alt-dark: #1d2630;
  --border-light: #d8dee4;
  --border-dark: #2c3845;
  --text-light: #1f2328;
  --text-dark: #e6edf3;
  --muted-light: #59636e;
  --muted-dark: #8b949e;
  --accent-light: #0969da;
  --accent-dark: #58a6ff;
  --ok-bg-light: #dafbe1;
  --ok-bg-dark: #123320;
  --ok-fg-light: #116329;
  --ok-fg-dark: #56d364;
  --warn-bg-light: #fff8c5;
  --warn-bg-dark: #3b2e0a;
  --warn-fg-light: #7d4e00;
  --warn-fg-dark: #e3b341;
  --err-bg-light: #ffebe9;
  --err-bg-dark: #3d1518;
  --err-fg-light: #cf222e;
  --err-fg-dark: #ff7b72;

  --bg: var(--bg-light);
  --surface: var(--surface-light);
  --surface-alt: var(--surface-alt-light);
  --border: var(--border-light);
  --text: var(--text-light);
  --muted: var(--muted-light);
  --accent: var(--accent-light);
  --ok-bg: var(--ok-bg-light);
  --ok-fg: var(--ok-fg-light);
  --warn-bg: var(--warn-bg-light);
  --warn-fg: var(--warn-fg-light);
  --err-bg: var(--err-bg-light);
  --err-fg: var(--err-fg-light);

  color-scheme: light dark;
}}

@media (prefers-color-scheme: dark) {{
  :root {{
    --bg: var(--bg-dark);
    --surface: var(--surface-dark);
    --surface-alt: var(--surface-alt-dark);
    --border: var(--border-dark);
    --text: var(--text-dark);
    --muted: var(--muted-dark);
    --accent: var(--accent-dark);
    --ok-bg: var(--ok-bg-dark);
    --ok-fg: var(--ok-fg-dark);
    --warn-bg: var(--warn-bg-dark);
    --warn-fg: var(--warn-fg-dark);
    --err-bg: var(--err-bg-dark);
    --err-fg: var(--err-fg-dark);
  }}
}}

@supports (color: light-dark(white, black)) {{
  :root {{
    --bg: light-dark(var(--bg-light), var(--bg-dark));
    --surface: light-dark(var(--surface-light), var(--surface-dark));
    --surface-alt: light-dark(var(--surface-alt-light), var(--surface-alt-dark));
    --border: light-dark(var(--border-light), var(--border-dark));
    --text: light-dark(var(--text-light), var(--text-dark));
    --muted: light-dark(var(--muted-light), var(--muted-dark));
    --accent: light-dark(var(--accent-light), var(--accent-dark));
    --ok-bg: light-dark(var(--ok-bg-light), var(--ok-bg-dark));
    --ok-fg: light-dark(var(--ok-fg-light), var(--ok-fg-dark));
    --warn-bg: light-dark(var(--warn-bg-light), var(--warn-bg-dark));
    --warn-fg: light-dark(var(--warn-fg-light), var(--warn-fg-dark));
    --err-bg: light-dark(var(--err-bg-light), var(--err-bg-dark));
    --err-fg: light-dark(var(--err-fg-light), var(--err-fg-dark));
  }}
}}

* {{ box-sizing: border-box; }}
body {{
  margin: 0;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  background: var(--bg);
  color: var(--text);
  line-height: 1.5;
}}
.container {{
  max-inline-size: 1200px;
  margin-inline: auto;
  padding: 1.5rem 1rem 3rem;
}}
header.hero {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 1.5rem;
  margin-block-end: 1.5rem;
}}
header.hero h1 {{
  margin: 0 0 0.5rem;
  font-size: 1.5rem;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.75rem;
}}
.meta-list {{
  display: flex;
  flex-wrap: wrap;
  gap: 0.75rem 1.5rem;
  font-size: 0.9rem;
  color: var(--muted);
}}
.meta-list code {{
  color: var(--text);
  background: var(--surface-alt);
  padding: 0.1rem 0.4rem;
  border-radius: 5px;
}}
.badge {{
  display: inline-block;
  font-size: 0.78rem;
  font-weight: 600;
  padding: 0.2rem 0.6rem;
  border-radius: 999px;
  vertical-align: middle;
}}
.badge-ok {{ background: var(--ok-bg); color: var(--ok-fg); }}
.badge-warn {{ background: var(--warn-bg); color: var(--warn-fg); }}
.badge-err {{ background: var(--err-bg); color: var(--err-fg); }}
.badge-neutral {{ background: var(--surface-alt); color: var(--muted); }}

.kpi-grid {{
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(170px, 1fr));
  gap: 0.9rem;
  margin-block-end: 1.5rem;
}}
.kpi {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 1rem 1.1rem;
}}
.kpi-label {{
  font-size: 0.8rem;
  color: var(--muted);
  text-transform: uppercase;
  letter-spacing: 0.04em;
}}
.kpi-value {{
  font-size: 1.7rem;
  font-weight: 700;
  margin-block: 0.2rem;
}}
.kpi-sub {{
  font-size: 0.82rem;
  color: var(--muted);
}}
.chips {{
  display: flex;
  flex-wrap: wrap;
  gap: 0.4rem;
  margin-block-start: 0.5rem;
}}
.chip {{
  font-size: 0.8rem;
  background: var(--surface-alt);
  border: 1px solid var(--border);
  padding: 0.15rem 0.55rem;
  border-radius: 999px;
}}

section.card {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 1.25rem;
  margin-block-end: 1.25rem;
}}
section.card h2 {{
  margin: 0 0 0.85rem;
  font-size: 1.15rem;
  display: flex;
  align-items: center;
  gap: 0.5rem;
  flex-wrap: wrap;
}}
.empty-state {{
  color: var(--muted);
  font-size: 0.92rem;
  margin: 0;
}}
a {{ color: var(--accent); text-decoration: none; }}
a:hover {{ text-decoration: underline; }}
code {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 0.85em;
  word-break: break-all;
}}

.toolbar {{
  display: flex;
  flex-wrap: wrap;
  gap: 0.6rem;
  align-items: center;
  margin-block-end: 0.9rem;
}}
.toolbar input[type="search"] {{
  flex: 1 1 240px;
  padding: 0.45rem 0.75rem;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--bg);
  color: var(--text);
  font-size: 0.92rem;
}}
.filter-btn {{
  padding: 0.42rem 0.8rem;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--surface-alt);
  color: var(--text);
  font-size: 0.85rem;
  cursor: pointer;
}}
.filter-btn[aria-pressed="true"] {{
  background: var(--accent);
  border-color: var(--accent);
  color: #ffffff;
}}

.table-wrapper {{
  overflow: auto;
  max-inline-size: 100%;
  max-block-size: min(560px, 75vh);
  border: 1px solid var(--border);
  border-radius: 8px;
  container-type: inline-size;
}}
table {{
  inline-size: 100%;
  border-collapse: separate;
  border-spacing: 0;
  font-size: 0.88rem;
}}
caption {{
  position: absolute;
  inline-size: 1px;
  block-size: 1px;
  overflow: hidden;
  clip-path: inset(50%);
}}
thead th {{
  position: sticky;
  inset-block-start: 0;
  z-index: 1;
  background: var(--surface-alt);
  text-align: start;
  padding: 0.6rem 0.75rem;
  border-block-end: 1px solid var(--border);
  font-weight: 600;
  white-space: nowrap;
}}
tbody td, tbody th {{
  padding: 0.55rem 0.75rem;
  border-block-end: 1px solid var(--border);
  vertical-align: top;
  text-align: start;
}}
tbody tr:last-child td, tbody tr:last-child th {{ border-block-end: none; }}
tbody tr:hover {{ background: var(--surface-alt); }}
.num {{ text-align: end; font-variant-numeric: tabular-nums; white-space: nowrap; }}

@container (width < 600px) {{
  table, thead, tbody, tr, th, td {{ display: block; }}
  thead {{ display: none; }}
  tbody tr {{
    border-block-end: 2px solid var(--border);
    padding: 0.5rem 0;
  }}
  tbody td, tbody th {{
    border: none;
    padding: 0.25rem 0.75rem;
  }}
  tbody td::before {{
    content: attr(data-label) ": ";
    font-weight: 600;
    color: var(--muted);
  }}
  .num {{ text-align: start; }}
}}

details {{
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 0.65rem 0.9rem;
  background: var(--bg);
}}
details + details {{ margin-block-start: 0.5rem; }}
summary {{
  cursor: pointer;
  font-weight: 600;
  font-size: 0.92rem;
}}
.snippet {{
  margin-block-start: 0.4rem;
  padding: 0.45rem 0.65rem;
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 6px;
  font-size: 0.8rem;
  overflow-x: auto;
}}
.ref-list {{
  margin: 0.25rem 0 0;
  padding-inline-start: 1.1rem;
  font-size: 0.82rem;
}}
</style>
</head>
<body>
<div class="container">
  <header class="hero">
    <h1>Report Migrazione <code>{tool_name}</code> {status_badge}</h1>
    <div class="meta-list">
      <span>Sito: <a href="{start_url}" target="_blank" rel="noopener">{start_url}</a></span>
      <span>Output: <code>{output_dir}</code></span>
      <span>Link mode: <code>{link_mode}</code></span>
      <span>Durata: <strong>{duration_str}</strong></span>
      <span>Dimensione: <strong>{size_str}</strong></span>
    </div>
    <div class="chips">{asset_chips}</div>
  </header>

  <section class="kpi-grid" aria-label="Statistiche principali">
    <div class="kpi">
      <div class="kpi-label">Pagine HTML</div>
      <div class="kpi-value">{pages}</div>
      <div class="kpi-sub">Sitemap URL: {sitemap}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">Asset salvati</div>
      <div class="kpi-value">{assets}</div>
      <div class="kpi-sub">Totale: {size_str}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">Pagine con &lt;form&gt;</div>
      <div class="kpi-value">{forms_pages}</div>
      <div class="kpi-sub">CSRF rimossi: {csrf}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">Link rotti</div>
      <div class="kpi-value">{broken}</div>
      <div class="kpi-sub">Redirect: {redirects}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">{cleanup_label}</div>
      <div class="kpi-value">{cleanup_value}</div>
      <div class="kpi-sub">{cleanup_sub}</div>
    </div>
  </section>
"#,
        title = escape_html(&report.start_url),
        tool_name = escape_html(report.display_tool_name()),
        status_badge = status_badge,
        start_url = escape_html(&report.start_url),
        output_dir = escape_html(&report.output_dir),
        link_mode = escape_html(&report.link_mode),
        duration_str = duration_str,
        size_str = size_str,
        asset_chips = asset_chips,
        pages = report.stats.pages_downloaded,
        sitemap = report.stats.sitemap_urls_loaded,
        assets = report.stats.assets_downloaded,
        forms_pages = report.stats.pages_with_forms_count,
        csrf = report.stats.csrf_tokens_removed,
        broken = report.stats.broken_links_count,
        redirects = report.stats.redirects_count,
        cleanup_label = if report.is_generic_profile() {
            "Pulizia HTML"
        } else {
            "Pulizia Joomla"
        },
        cleanup_value = if report.is_generic_profile() {
            report.stats.base_tags_removed + report.stats.csrf_tokens_removed
        } else {
            report.stats.generators_removed
        },
        cleanup_sub = if report.is_generic_profile() {
            format!(
                "&lt;base&gt;: {} | CSRF: {}",
                report.stats.base_tags_removed, report.stats.csrf_tokens_removed
            )
        } else {
            format!("generator | &lt;base&gt;: {}", report.stats.base_tags_removed)
        },
    );

    // 1. Forms section (highlighted first for manual post-migration review)
    let _ = write!(
        html,
        r#"  <section class="card" id="forms">
    <h2>Pagine con &lt;form&gt; da gestire manualmente <span class="badge {badge_cls}">{count}</span></h2>
"#,
        badge_cls = if form_pages.is_empty() {
            "badge-ok"
        } else {
            "badge-warn"
        },
        count = form_pages.len(),
    );

    if form_pages.is_empty() {
        html.push_str(
            r#"    <p class="empty-state">Nessun &lt;form&gt; rilevato nelle pagine scaricate.</p>"#,
        );
    } else {
        html.push_str(
            r#"    <div tabindex="0" role="region" aria-labelledby="forms-caption" class="table-wrapper">
      <table>
        <caption id="forms-caption">Pagine contenenti form HTML</caption>
        <thead>
          <tr>
            <th>Pagina</th>
            <th>File locale</th>
            <th>Metodo</th>
            <th>Action</th>
            <th>ID / CSRF rimossi</th>
          </tr>
        </thead>
        <tbody>
"#,
        );
        for page in &form_pages {
            for form in &page.forms {
                let _ = write!(
                    html,
                    r#"          <tr>
            <th scope="row"><a href="{url}" target="_blank" rel="noopener">{url}</a></th>
            <td data-label="File locale"><code>{rel}</code></td>
            <td data-label="Metodo"><span class="badge badge-warn">{method}</span></td>
            <td data-label="Action"><code>{action}</code></td>
            <td data-label="ID / CSRF rimossi"><code>{id}</code> (CSRF: {csrf})</td>
          </tr>
"#,
                    url = escape_html(&page.url),
                    rel = escape_html(&page.relative_path),
                    method = escape_html(&form.method),
                    action = escape_html(form.action.as_deref().unwrap_or("<nessuna>")),
                    id = escape_html(form.id.as_deref().unwrap_or("-")),
                    csrf = page.removed_csrf_inputs,
                );
            }
        }
        html.push_str("        </tbody>\n      </table>\n    </div>\n");
    }
    html.push_str("  </section>\n");

    // 2. Broken links section
    let _ = write!(
        html,
        r#"  <section class="card" id="broken">
    <h2>Link rotti ed errori HTTP <span class="badge {badge_cls}">{count}</span></h2>
"#,
        badge_cls = if report.broken_links.is_empty() {
            "badge-ok"
        } else {
            "badge-err"
        },
        count = report.broken_links.len(),
    );
    if report.broken_links.is_empty() {
        html.push_str(r#"    <p class="empty-state">Nessun link rotto rilevato sul sito sorgente.</p>"#);
    } else {
        html.push_str(
            r#"    <div tabindex="0" role="region" aria-labelledby="broken-caption" class="table-wrapper">
      <table>
        <caption id="broken-caption">Link rotti ed errori HTTP</caption>
        <thead>
          <tr>
            <th>URL</th>
            <th>Esito</th>
            <th>Linkato da (referrer)</th>
          </tr>
        </thead>
        <tbody>
"#,
        );
        for broken in &report.broken_links {
            let mut refs_html = String::new();
            if broken.referrers.is_empty() {
                refs_html.push_str("<em>-</em>");
            } else {
                refs_html.push_str(r#"<ul class="ref-list">"#);
                for r in &broken.referrers {
                    let _ = write!(refs_html, "<li><code>{}</code></li>", escape_html(r));
                }
                refs_html.push_str("</ul>");
            }
            let _ = write!(
                html,
                r#"          <tr>
            <th scope="row"><code>{url}</code></th>
            <td data-label="Esito"><span class="badge badge-err">{reason}</span></td>
            <td data-label="Referrer">{refs_html}</td>
          </tr>
"#,
                url = escape_html(&broken.url),
                reason = escape_html(&broken.reason),
            );
        }
        html.push_str("        </tbody>\n      </table>\n    </div>\n");
    }
    html.push_str("  </section>\n");

    // 3. Redirects section (shown cleanly even when empty)
    if !report.redirects.is_empty() {
        let _ = write!(
            html,
            r#"  <section class="card" id="redirects">
    <h2>Redirect rilevati <span class="badge badge-neutral">{count}</span></h2>
    <div tabindex="0" role="region" aria-labelledby="redirects-caption" class="table-wrapper">
      <table>
        <caption id="redirects-caption">Redirect HTTP rilevati</caption>
        <thead>
          <tr>
            <th>Da</th>
            <th>Verso</th>
            <th>Status</th>
            <th>Tipo</th>
          </tr>
        </thead>
        <tbody>
"#,
            count = report.redirects.len()
        );
        for r in &report.redirects {
            let kind = if r.external {
                r#"<span class="badge badge-warn">Esterno</span>"#
            } else {
                r#"<span class="badge badge-neutral">Interno</span>"#
            };
            let _ = write!(
                html,
                r#"          <tr>
            <th scope="row"><code>{from}</code></th>
            <td data-label="Verso"><code>{to}</code></td>
            <td data-label="Status">{status}</td>
            <td data-label="Tipo">{kind}</td>
          </tr>
"#,
                from = escape_html(&r.from),
                to = escape_html(&r.to),
                status = r.status,
            );
        }
        html.push_str("        </tbody>\n      </table>\n    </div>\n  </section>\n");
    }

    // 4. All pages table with live search + quick filters
    let _ = write!(
        html,
        r#"  <section class="card" id="pages">
    <h2>Pagine scaricate <span class="badge badge-neutral">{count}</span></h2>
    <div class="toolbar">
      <input type="search" id="page-search" placeholder="Filtra per URL o percorso locale..." aria-label="Filtra pagine">
      <button type="button" class="filter-btn" data-filter="all" aria-pressed="true">Tutte ({count})</button>
      <button type="button" class="filter-btn" data-filter="forms" aria-pressed="false">Solo con &lt;form&gt; ({forms_count})</button>
      <button type="button" class="filter-btn" data-filter="dynamic" aria-pressed="false">Con avvisi dinamici ({dyn_count})</button>
    </div>
    <div tabindex="0" role="region" aria-labelledby="pages-caption" class="table-wrapper">
      <table id="pages-table">
        <caption id="pages-caption">Elenco completo delle pagine HTML scaricate</caption>
        <thead>
          <tr>
            <th>URL finale</th>
            <th>File locale</th>
            <th class="num">Dimensione</th>
            <th class="num">Form</th>
            <th class="num">Avvisi dinamici</th>
            <th>Pulizia</th>
          </tr>
        </thead>
        <tbody>
"#,
        count = report.pages.len(),
        forms_count = report.stats.pages_with_forms_count,
        dyn_count = report.stats.pages_with_dynamic_findings_count,
    );

    for page in &report.pages {
        let form_badge = if page.forms_count > 0 {
            format!(
                r#"<span class="badge badge-warn">{}</span>"#,
                page.forms_count
            )
        } else {
            r#"<span class="badge badge-neutral">0</span>"#.to_string()
        };
        let dyn_badge = if page.dynamic_findings_count > 0 {
            format!(
                r#"<span class="badge badge-neutral">{}</span>"#,
                page.dynamic_findings_count
            )
        } else {
            r#"<span class="badge badge-ok">0</span>"#.to_string()
        };
        let mut cleanups = Vec::new();
        if page.removed_generator {
            cleanups.push("generator".to_string());
        }
        if page.removed_base_tag {
            cleanups.push("&lt;base&gt;".to_string());
        }
        if page.removed_csrf_inputs > 0 {
            cleanups.push(format!("{} CSRF", page.removed_csrf_inputs));
        }
        let cleanup_str = if cleanups.is_empty() {
            "-".to_string()
        } else {
            cleanups.join(", ")
        };

        let _ = write!(
            html,
            r#"          <tr data-forms="{forms}" data-dynamic="{dyn_n}" data-search="{search}">
            <th scope="row"><a href="{url}" target="_blank" rel="noopener">{url}</a></th>
            <td data-label="File locale"><code>{rel}</code></td>
            <td data-label="Dimensione" class="num">{size}</td>
            <td data-label="Form" class="num">{form_badge}</td>
            <td data-label="Avvisi dinamici" class="num">{dyn_badge}</td>
            <td data-label="Pulizia">{cleanup_str}</td>
          </tr>
"#,
            forms = page.forms_count,
            dyn_n = page.dynamic_findings_count,
            search = escape_html(&format!(
                "{} {}",
                page.final_url.to_ascii_lowercase(),
                page.relative_path.to_ascii_lowercase()
            )),
            url = escape_html(&page.final_url),
            rel = escape_html(&page.relative_path),
            size = format_bytes(page.bytes_written),
        );
    }
    html.push_str("        </tbody>\n      </table>\n    </div>\n  </section>\n");

    // 5. Dynamic findings (collapsible so pages with common dynamic patterns stay tidy)
    let _ = write!(
        html,
        r#"  <section class="card" id="dynamic">
    <h2>{heading} <span class="badge badge-neutral">{count} pagine</span></h2>
"#,
        heading = if report.is_generic_profile() {
            "Script ed endpoint dinamici rilevati"
        } else {
            "Script ed endpoint dinamici Joomla rilevati"
        },
        count = dynamic_pages.len()
    );
    if dynamic_pages.is_empty() {
        html.push_str(
            r#"    <p class="empty-state">Nessuno script o endpoint dinamico sospetto rilevato.</p>"#,
        );
    } else {
        html.push_str(
            r#"    <details>
      <summary>Mostra dettagli per pagina (clicca per espandere)</summary>
      <div style="margin-block-start: 0.75rem;">
"#,
        );
        for page in &dynamic_pages {
            let _ = write!(
                html,
                r#"        <details>
          <summary><code>{}</code> — {} rilevamenti</summary>
"#,
                escape_html(&page.relative_path),
                page.dynamic_findings.len(),
            );
            for finding in &page.dynamic_findings {
                let _ = writeln!(
                    html,
                    r#"          <div class="snippet"><strong>[{} | {}]</strong> <code>{}</code></div>"#,
                    escape_html(&finding.kind),
                    escape_html(&finding.source),
                    escape_html(&finding.snippet),
                );
            }
            html.push_str("        </details>\n");
        }
        html.push_str("      </div>\n    </details>\n");
    }
    html.push_str("  </section>\n");

    // Inline minimal filter script
    html.push_str(
        r#"</div>
<script>
(() => {
  const input = document.getElementById('page-search');
  const buttons = Array.from(document.querySelectorAll('.filter-btn'));
  const rows = Array.from(document.querySelectorAll('#pages-table tbody tr'));
  let activeFilter = 'all';

  function applyFilters() {
    const q = (input.value || '').trim().toLowerCase();
    for (const row of rows) {
      const forms = Number(row.dataset.forms || '0');
      const dyn = Number(row.dataset.dynamic || '0');
      const hay = row.dataset.search || '';
      const matchFilter =
        activeFilter === 'all' ||
        (activeFilter === 'forms' && forms > 0) ||
        (activeFilter === 'dynamic' && dyn > 0);
      const matchQuery = !q || hay.includes(q);
      row.hidden = !(matchFilter && matchQuery);
    }
  }

  input.addEventListener('input', applyFilters);
  for (const btn of buttons) {
    btn.addEventListener('click', () => {
      activeFilter = btn.dataset.filter || 'all';
      for (const b of buttons) {
        b.setAttribute('aria-pressed', String(b === btn));
      }
      applyFilters();
    });
  }
})();
</script>
</body>
</html>
"#,
    );

    html
}

fn escape_html(input: &str) -> String {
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

/// Prints a clean human-readable migration summary to stdout.
pub fn print_terminal_summary(report: &MigrationReport, report_path: Option<&Path>) {
    println!("\n=== Riepilogo Migrazione {} ===", report.display_tool_name());
    if report.interrupted {
        println!("Stato               : INTERROTTO (Ctrl+C — output e report parziali)");
    }
    println!("Sito sorgente       : {}", report.start_url);
    println!("Output directory    : {}", report.output_dir);
    println!("Modalità link       : {}", report.link_mode);
    println!(
        "Durata              : {:.2}s",
        report.duration_ms as f64 / 1000.0
    );
    println!("Pagine HTML salvate : {}", report.stats.pages_downloaded);
    println!("Asset salvati       : {}", report.stats.assets_downloaded);
    if !report.stats.assets_by_type.is_empty() {
        let breakdown: Vec<String> = report
            .stats
            .assets_by_type
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        println!("  Dettaglio asset   : {}", breakdown.join(", "));
    }
    println!(
        "Dimensione totale   : {}",
        format_bytes(report.stats.total_bytes_written)
    );
    if report.stats.sitemap_urls_loaded > 0 {
        println!("URL da sitemap      : {}", report.stats.sitemap_urls_loaded);
    }
    println!("Redirect rilevati   : {}", report.stats.redirects_count);
    if report.stats.redirect_links_rewritten > 0 || report.stats.redirect_stubs_created > 0 {
        println!(
            "Redirect sistemati  : {} link riscritti, {} stub creati",
            report.stats.redirect_links_rewritten, report.stats.redirect_stubs_created
        );
    }
    println!("Link rotti/errori   : {}", report.stats.broken_links_count);
    if report.is_generic_profile() {
        println!(
            "Pulizia HTML        : {} <base> rimossi, {} token CSRF rimossi",
            report.stats.base_tags_removed, report.stats.csrf_tokens_removed
        );
    } else {
        println!(
            "Pulizia Joomla      : {} generator rimossi, {} <base> rimossi, {} token CSRF rimossi",
            report.stats.generators_removed,
            report.stats.base_tags_removed,
            report.stats.csrf_tokens_removed
        );
    }
    if let Some(path) = report_path {
        println!("Report JSON         : {}", path.display());
        println!(
            "Report HTML         : {}",
            html_report_path_for(path).display()
        );
    }

    if !report.broken_links.is_empty() {
        println!("\n[LINK ROTTI / ERRORI ({})]", report.broken_links.len());
        for broken in &report.broken_links {
            let refs = if broken.referrers.is_empty() {
                String::new()
            } else {
                format!(" (da: {})", broken.referrers.join(", "))
            };
            println!("  - {} -> {}{}", broken.url, broken.reason, refs);
        }
    }

    if !report.pages_requiring_manual_review.is_empty() {
        println!(
            "\n[PAGINE CHE RICHIEDONO VERIFICA MANUALE ({})]",
            report.pages_requiring_manual_review.len()
        );
        for item in &report.pages_requiring_manual_review {
            let mut notes = Vec::new();
            if !item.forms.is_empty() {
                notes.push(format!(
                    "{} <form> ({} CSRF rimossi)",
                    item.forms.len(),
                    item.removed_csrf_inputs
                ));
            }
            if !item.dynamic_findings.is_empty() {
                let kinds: Vec<&str> = item
                    .dynamic_findings
                    .iter()
                    .map(|d| d.kind.as_str())
                    .collect();
                notes.push(format!("dinamici: [{}]", kinds.join(", ")));
            }
            println!("  - {} -> {}", item.url, notes.join(" | "));
        }
    }
}

fn classify_asset_category(path: &Path, kind: ResourceKind) -> &'static str {
    if kind == ResourceKind::Css {
        return "css";
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("css") => "css",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "avif" | "bmp") => "images",
        Some("woff" | "woff2" | "ttf" | "otf" | "eot") => "fonts",
        Some("pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "csv") => {
            "documents"
        }
        Some("mp4" | "webm" | "ogg" | "mp3" | "wav" | "m4a") => "media",
        _ => "other",
    }
}

fn format_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn truncate_middle(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars || max_chars < 6 {
        return text.to_string();
    }
    let keep = (max_chars - 3) / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text
        .chars()
        .skip(char_count.saturating_sub(keep))
        .collect();
    format!("{head}...{tail}")
}
