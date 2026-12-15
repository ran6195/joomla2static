//! Streaming `sitemap.xml` / `sitemapindex` parser (for crawl seeding) and
//! Google Search Console–compliant `sitemap.xml` generator (`--generate-sitemap`).

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use lol_html::{HtmlRewriter, Settings, element};
use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use tracing::{debug, info, warn};
use url::Url;

use crate::cli::LinkMode;
use crate::downloader::Downloader;
use crate::error::{AppError, AppResult};
use crate::parser::decode_html_entities;
use crate::redirects::is_redirect_stub_bytes;
use crate::reporter::{MigrationReport, html_report_path_for};
use crate::url_utils::{is_excluded, is_same_site, normalize_url, to_rewritten_url};

const MAX_SITEMAP_DEPTH: usize = 3;
const STAGING_SUFFIX: &str = ".j2s-tmp";

/// Default filename written inside `--output` for Google Search Console.
pub const SITEMAP_FILENAME: &str = "sitemap.xml";

/// Sitemaps.org / Google Search Console hard limit of URLs per single `<urlset>` file.
pub const MAX_URLS_PER_SITEMAP: usize = 50_000;

/// Sitemaps.org / Google Search Console hard uncompressed size limit per single sitemap file (50 MB).
pub const MAX_BYTES_PER_SITEMAP: usize = 50 * 1024 * 1024;

/// Parsed contents of a single XML sitemap document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSitemap {
    /// Page URLs extracted from `<urlset><url><loc>...</loc></url></urlset>`.
    pub urls: Vec<String>,
    /// Child sitemap URLs extracted from `<sitemapindex><sitemap><loc>...</loc></sitemap></sitemapindex>`.
    pub child_sitemaps: Vec<String>,
}

/// Parses raw XML bytes of a sitemap or sitemap index into page URLs and child sitemap URLs.
pub fn parse_sitemap_xml(xml: &[u8], source_url: &Url) -> AppResult<ParsedSitemap> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut result = ParsedSitemap::default();

    let mut in_url = false;
    let mut in_sitemap = false;
    let mut in_loc = false;
    let mut loc_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"url" => in_url = true,
                b"sitemap" => in_sitemap = true,
                b"loc" if in_url || in_sitemap => {
                    in_loc = true;
                    loc_buf.clear();
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"url" => {
                    in_url = false;
                    in_loc = false;
                }
                b"sitemap" => {
                    in_sitemap = false;
                    in_loc = false;
                }
                b"loc" if in_loc => {
                    let trimmed = loc_buf.trim();
                    if !trimmed.is_empty() {
                        if in_sitemap {
                            result.child_sitemaps.push(trimmed.to_string());
                        } else if in_url {
                            result.urls.push(trimmed.to_string());
                        }
                    }
                    loc_buf.clear();
                    in_loc = false;
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_loc => {
                let text = e.unescape().map_err(|err| AppError::SitemapParse {
                    url: source_url.to_string(),
                    message: err.to_string(),
                })?;
                loc_buf.push_str(&text);
            }
            Ok(Event::CData(e)) if in_loc => {
                let text = String::from_utf8_lossy(e.as_ref());
                loc_buf.push_str(&text);
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(AppError::SitemapParse {
                    url: source_url.to_string(),
                    message: err.to_string(),
                });
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(result)
}

/// Fetches a sitemap (and recursively any nested child sitemaps in a `<sitemapindex>`),
/// returning deduplicated, normalized, same-site, non-excluded seed URLs.
pub async fn load_sitemap_urls(
    downloader: &Downloader,
    base_url: &Url,
    sitemap_url: &Url,
    exclude_patterns: &[Regex],
) -> AppResult<Vec<Url>> {
    let mut queue: VecDeque<(Url, usize)> = VecDeque::new();
    let mut visited_sitemaps: HashSet<Url> = HashSet::new();
    let mut seen_urls: HashSet<Url> = HashSet::new();
    let mut discovered: Vec<Url> = Vec::new();

    visited_sitemaps.insert(sitemap_url.clone());
    queue.push_back((sitemap_url.clone(), 0));

    while let Some((current_sitemap, depth)) = queue.pop_front() {
        info!(sitemap = %current_sitemap, depth, "loading sitemap");
        let resource = downloader.fetch(&current_sitemap).await?;
        if resource.status >= 400 {
            return Err(AppError::HttpStatus {
                url: resource.final_url.to_string(),
                status: resource.status,
            });
        }

        let parsed = parse_sitemap_xml(&resource.body, &resource.final_url)?;
        debug!(
            sitemap = %resource.final_url,
            urls = parsed.urls.len(),
            child_sitemaps = parsed.child_sitemaps.len(),
            "parsed sitemap XML"
        );

        for raw_url in parsed.urls {
            match Url::parse(&raw_url) {
                Ok(url) => {
                    if let Some(normalized) = normalize_url(base_url, &url)
                        && !is_excluded(&normalized, exclude_patterns)
                        && seen_urls.insert(normalized.clone())
                    {
                        discovered.push(normalized);
                    }
                }
                Err(err) => {
                    warn!(url = %raw_url, error = %err, "ignoring invalid URL in sitemap");
                }
            }
        }

        if depth < MAX_SITEMAP_DEPTH {
            for raw_child in parsed.child_sitemaps {
                match Url::parse(&raw_child) {
                    Ok(child_url) => {
                        if let Some(normalized_child) = normalize_url(base_url, &child_url)
                            && visited_sitemaps.insert(normalized_child.clone())
                        {
                            queue.push_back((normalized_child, depth + 1));
                        }
                    }
                    Err(err) => {
                        warn!(url = %raw_child, error = %err, "ignoring invalid child sitemap URL");
                    }
                }
            }
        }
    }

    Ok(discovered)
}

/// Configuration for generating a Google Search Console–ready `sitemap.xml` inside `--output`.
#[derive(Debug, Clone)]
pub struct GenerateSitemapConfig {
    /// Local static site directory (`--output`).
    pub output_dir: PathBuf,
    /// Optional explicit public base URL (`--sitemap-base-url`), preserving any intentional
    /// subdirectory path prefix (e.g. `https://example.com/subpath`).
    pub base_url_override: Option<String>,
    /// Optional fallback site URL (e.g. `--url` during a crawl); only its origin
    /// (`scheme://host[:port]`) is used.
    pub fallback_site_url: Option<String>,
    /// Optional explicit `--report` path for reading `start_url` and excluding custom HTML reports.
    pub report_path: Option<PathBuf>,
    /// Optional user `--exclude` regex patterns matched against site-relative paths
    /// (e.g. `/grazie.html`, `/area-riservata/`).
    pub exclude_patterns: Vec<Regex>,
}

/// Summary statistics returned by [`generate_sitemap`].
#[derive(Debug, Clone)]
pub struct GenerateSitemapSummary {
    pub output_dir: PathBuf,
    pub base_url: String,
    pub sitemap_path: PathBuf,
    /// Populated with `sitemap-1.xml`, `sitemap-2.xml`, ... only when split into a `<sitemapindex>`.
    pub part_files: Vec<PathBuf>,
    pub urls_included: usize,
    pub html_files_scanned: usize,
    pub skipped_redirect_stubs: usize,
    pub skipped_noindex: usize,
    pub skipped_non_canonical: usize,
    pub skipped_query_snapshots: usize,
    pub skipped_excluded: usize,
    pub total_bytes_written: usize,
}

impl GenerateSitemapSummary {
    /// Total number of HTML files skipped across all quality/filter rules.
    pub fn total_skipped(&self) -> usize {
        self.skipped_redirect_stubs
            + self.skipped_noindex
            + self.skipped_non_canonical
            + self.skipped_query_snapshots
            + self.skipped_excluded
    }
}

#[derive(Debug, Clone)]
struct SitemapEntry {
    is_home: bool,
    loc: String,
    lastmod: Option<String>,
}

#[derive(Debug, Default)]
struct HtmlSeoMetadata {
    noindex: bool,
    canonical_href: Option<String>,
}

#[derive(Debug, Clone)]
struct ResolvedBaseUrl {
    /// Normalized prefix with no trailing slash (e.g. `https://www.example.com` or `https://example.com/blog`).
    prefix: String,
    /// Parsed base URL used for same-site comparisons and joining.
    base_url: Url,
    /// Optional `start_url` loaded from `migration-report.json` (used to still recognize
    /// same-site canonical links when the user overrides `--sitemap-base-url` to a new domain).
    report_start_url: Option<Url>,
}

/// Scans `cfg.output_dir` and writes a clean, Search Console–ready `sitemap.xml`
/// (or `<sitemapindex>` + `sitemap-N.xml` parts if > 50,000 URLs or > 50 MB).
pub async fn generate_sitemap(cfg: &GenerateSitemapConfig) -> anyhow::Result<GenerateSitemapSummary> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        generate_sitemap_sync_with_limits(&cfg, MAX_URLS_PER_SITEMAP, MAX_BYTES_PER_SITEMAP)
    })
    .await
    .context("sitemap generation task panicked")?
}

/// Synchronous implementation of [`generate_sitemap`].
pub fn generate_sitemap_sync(cfg: &GenerateSitemapConfig) -> anyhow::Result<GenerateSitemapSummary> {
    generate_sitemap_sync_with_limits(cfg, MAX_URLS_PER_SITEMAP, MAX_BYTES_PER_SITEMAP)
}

fn generate_sitemap_sync_with_limits(
    cfg: &GenerateSitemapConfig,
    max_urls_per_file: usize,
    max_bytes_per_file: usize,
) -> anyhow::Result<GenerateSitemapSummary> {
    if !cfg.output_dir.exists() {
        bail!(
            "output directory '{}' does not exist",
            cfg.output_dir.display()
        );
    }
    if !cfg.output_dir.is_dir() {
        bail!(
            "output path '{}' is not a directory",
            cfg.output_dir.display()
        );
    }

    let resolved_base = resolve_sitemap_base_url(cfg)?;
    let canon_root = fs::canonicalize(&cfg.output_dir).with_context(|| {
        format!(
            "failed to canonicalize output directory '{}'",
            cfg.output_dir.display()
        )
    })?;
    let excluded_reports =
        build_excluded_report_html_paths(&canon_root, cfg.report_path.as_deref());

    let mut html_files = Vec::new();
    collect_html_files_recursive(&canon_root, &canon_root, &excluded_reports, &mut html_files)?;
    html_files.sort();

    let mut entries: Vec<SitemapEntry> = Vec::new();
    let mut seen_locs: HashSet<String> = HashSet::new();
    let mut html_files_scanned = 0usize;
    let mut skipped_redirect_stubs = 0usize;
    let mut skipped_noindex = 0usize;
    let mut skipped_non_canonical = 0usize;
    let mut skipped_query_snapshots = 0usize;
    let mut skipped_excluded = 0usize;

    for rel_path in html_files {
        if is_query_snapshot_path(&rel_path) {
            skipped_query_snapshots += 1;
            continue;
        }

        let root_rel = to_rewritten_url(&rel_path, Path::new("index.html"), LinkMode::RootRelative, None);
        let decoded_site_path = format_decoded_site_path(&rel_path);
        if !cfg.exclude_patterns.is_empty()
            && cfg
                .exclude_patterns
                .iter()
                .any(|re| re.is_match(&decoded_site_path) || re.is_match(&root_rel))
        {
            skipped_excluded += 1;
            continue;
        }

        let full_path = cfg.output_dir.join(&rel_path);
        let bytes = fs::read(&full_path)
            .with_context(|| format!("failed to read '{}'", full_path.display()))?;

        if is_redirect_stub_bytes(&bytes) {
            skipped_redirect_stubs += 1;
            continue;
        }

        html_files_scanned += 1;

        let seo = extract_html_seo_metadata(&bytes, &rel_path)?;
        if seo.noindex {
            skipped_noindex += 1;
            continue;
        }

        let loc = format!("{}{}", resolved_base.prefix, root_rel);
        let page_url = Url::parse(&loc)
            .with_context(|| format!("failed to construct valid sitemap URL '{loc}'"))?;

        if let Some(ref canonical_href) = seo.canonical_href
            && !is_self_canonical(
                canonical_href,
                &page_url,
                &root_rel,
                &resolved_base.base_url,
                resolved_base.report_start_url.as_ref(),
            )
        {
            debug!(
                file = %rel_path.display(),
                canonical = %canonical_href,
                "skipping non-canonical HTML page from sitemap"
            );
            skipped_non_canonical += 1;
            continue;
        }

        if !seen_locs.insert(loc.clone()) {
            continue;
        }

        let lastmod = fs::metadata(&full_path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(format_utc_date);

        entries.push(SitemapEntry {
            is_home: root_rel == "/",
            loc,
            lastmod,
        });
    }

    // Deterministic order: homepage first, then alphabetical by `<loc>`.
    entries.sort_by(|a, b| b.is_home.cmp(&a.is_home).then_with(|| a.loc.cmp(&b.loc)));

    let (sitemap_path, part_files, total_bytes_written) = write_sitemap_files(
        &cfg.output_dir,
        &resolved_base.prefix,
        &entries,
        max_urls_per_file.max(1),
        max_bytes_per_file.max(512),
    )?;

    info!(
        sitemap = %sitemap_path.display(),
        urls = entries.len(),
        parts = part_files.len(),
        skipped_redirect_stubs,
        skipped_noindex,
        skipped_non_canonical,
        skipped_query_snapshots,
        skipped_excluded,
        "generated Search Console sitemap.xml"
    );

    Ok(GenerateSitemapSummary {
        output_dir: cfg.output_dir.clone(),
        base_url: resolved_base.prefix,
        sitemap_path,
        part_files,
        urls_included: entries.len(),
        html_files_scanned,
        skipped_redirect_stubs,
        skipped_noindex,
        skipped_non_canonical,
        skipped_query_snapshots,
        skipped_excluded,
        total_bytes_written,
    })
}

/// Prints a concise Italian terminal summary of the generated `sitemap.xml`.
pub fn print_sitemap_summary(summary: &GenerateSitemapSummary) {
    println!("\n=== Sitemap XML (Google Search Console) ===");
    println!("File generato:      {}", summary.sitemap_path.display());
    if !summary.part_files.is_empty() {
        println!(
            "Sitemap indice:     {} file partizionati (sitemap-1.xml .. sitemap-{}.xml)",
            summary.part_files.len(),
            summary.part_files.len()
        );
    }
    println!("Base URL:           {}", summary.base_url);
    println!("URL inclusi:        {}", summary.urls_included);
    println!("Pagine analizzate:  {}", summary.html_files_scanned);

    let mut skip_reasons = Vec::new();
    if summary.skipped_redirect_stubs > 0 {
        skip_reasons.push(format!("{} redirect stub", summary.skipped_redirect_stubs));
    }
    if summary.skipped_noindex > 0 {
        skip_reasons.push(format!("{} noindex", summary.skipped_noindex));
    }
    if summary.skipped_non_canonical > 0 {
        skip_reasons.push(format!("{} non-canonical", summary.skipped_non_canonical));
    }
    if summary.skipped_query_snapshots > 0 {
        skip_reasons.push(format!(
            "{} snapshot query (_q_*)",
            summary.skipped_query_snapshots
        ));
    }
    if summary.skipped_excluded > 0 {
        skip_reasons.push(format!("{} --exclude", summary.skipped_excluded));
    }
    if !skip_reasons.is_empty() {
        println!(
            "Pagine escluse:     {} ({})",
            summary.total_skipped(),
            skip_reasons.join(", ")
        );
    }

    println!(
        "Search Console:     invia {}/{} in Google Search Console -> Sitemap",
        summary.base_url, SITEMAP_FILENAME
    );
}

fn resolve_sitemap_base_url(cfg: &GenerateSitemapConfig) -> anyhow::Result<ResolvedBaseUrl> {
    let report_start_url = load_report_start_url(&cfg.output_dir, cfg.report_path.as_deref());

    if let Some(raw_override) = cfg
        .base_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let parsed = parse_http_url_checked(raw_override, "--sitemap-base-url")?;
        let prefix = format_base_prefix_with_path(&parsed)?;
        let base_url = Url::parse(&format!("{prefix}/"))
            .with_context(|| format!("invalid normalized --sitemap-base-url '{prefix}'"))?;
        return Ok(ResolvedBaseUrl {
            prefix,
            base_url,
            report_start_url,
        });
    }

    if let Some(raw_fallback) = cfg
        .fallback_site_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let parsed = parse_http_url_checked(raw_fallback, "--url")?;
        let prefix = format_origin(&parsed)?;
        let base_url = Url::parse(&format!("{prefix}/"))
            .with_context(|| format!("invalid normalized site origin '{prefix}'"))?;
        return Ok(ResolvedBaseUrl {
            prefix,
            base_url,
            report_start_url,
        });
    }

    if let Some(ref start_url) = report_start_url {
        let prefix = format_origin(start_url)?;
        let base_url = Url::parse(&format!("{prefix}/"))
            .with_context(|| format!("invalid normalized report start_url origin '{prefix}'"))?;
        return Ok(ResolvedBaseUrl {
            prefix,
            base_url,
            report_start_url,
        });
    }

    if let Some(canonical_origin) = detect_origin_from_index_html(&cfg.output_dir) {
        let prefix = format_origin(&canonical_origin)?;
        let base_url = Url::parse(&format!("{prefix}/"))
            .with_context(|| format!("invalid canonical origin '{prefix}'"))?;
        return Ok(ResolvedBaseUrl {
            prefix,
            base_url,
            report_start_url,
        });
    }

    bail!(
        "impossibile determinare l'URL pubblico del sito per sitemap.xml (manca migration-report.json e nessun <link rel=\"canonical\"> assoluto in index.html): specifica --sitemap-base-url https://tuodominio.it"
    );
}

fn parse_http_url_checked(raw: &str, flag_name: &str) -> anyhow::Result<Url> {
    let parsed = Url::parse(raw)
        .with_context(|| format!("invalid URL '{raw}' passed to {flag_name}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => bail!(
            "unsupported URL scheme '{scheme}' in {flag_name} '{raw}' (expected http or https)"
        ),
    }
    if parsed.host_str().is_none() {
        bail!("URL '{raw}' in {flag_name} does not contain a valid host");
    }
    Ok(parsed)
}

fn format_origin(url: &Url) -> anyhow::Result<String> {
    let host = url
        .host_str()
        .with_context(|| format!("URL '{url}' does not contain a valid host"))?;
    Ok(match url.port() {
        Some(port) => format!("{}://{}:{}", url.scheme(), host, port),
        None => format!("{}://{}", url.scheme(), host),
    })
}

fn format_base_prefix_with_path(url: &Url) -> anyhow::Result<String> {
    let origin = format_origin(url)?;
    let trimmed_path = url.path().trim_end_matches('/');
    if trimmed_path.is_empty() {
        Ok(origin)
    } else {
        Ok(format!("{origin}{trimmed_path}"))
    }
}

fn load_report_start_url(output_dir: &Path, custom_report_path: Option<&Path>) -> Option<Url> {
    let path = custom_report_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output_dir.join("migration-report.json"));
    let content = fs::read_to_string(&path).ok()?;
    let report: MigrationReport = serde_json::from_str(&content).ok()?;
    let parsed = Url::parse(report.start_url.trim()).ok()?;
    if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() {
        Some(parsed)
    } else {
        None
    }
}

fn detect_origin_from_index_html(output_dir: &Path) -> Option<Url> {
    let index_path = output_dir.join("index.html");
    let bytes = fs::read(&index_path).ok()?;
    if is_redirect_stub_bytes(&bytes) {
        return None;
    }
    let seo = extract_html_seo_metadata(&bytes, Path::new("index.html")).ok()?;
    let canonical = seo.canonical_href?;
    let parsed = Url::parse(canonical.trim()).ok()?;
    if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some() {
        Some(parsed)
    } else {
        None
    }
}

fn build_excluded_report_html_paths(
    canon_root: &Path,
    custom_report_path: Option<&Path>,
) -> HashSet<PathBuf> {
    let mut excluded = HashSet::new();
    excluded.insert(PathBuf::from("migration-report.html"));

    if let Some(report_json) = custom_report_path {
        let report_html = html_report_path_for(report_json);
        if let Some(rel) = relative_path_inside_root(canon_root, &report_html) {
            excluded.insert(rel);
        }
    }

    excluded
}

fn relative_path_inside_root(canon_root: &Path, path: &Path) -> Option<PathBuf> {
    let resolved = if let Ok(canon) = fs::canonicalize(path) {
        canon
    } else {
        let file_name = path.file_name()?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let canon_parent = fs::canonicalize(parent).ok()?;
        canon_parent.join(file_name)
    };
    resolved.strip_prefix(canon_root).ok().map(Path::to_path_buf)
}

fn collect_html_files_recursive(
    root: &Path,
    dir: &Path,
    excluded_reports: &HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    let entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?;

    for entry in entries {
        let entry = entry
            .with_context(|| format!("failed to read directory entry in '{}'", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect file type of '{}'", path.display()))?;

        if file_type.is_symlink() {
            continue;
        }

        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with('.')
        {
            continue;
        }

        if file_type.is_dir() {
            collect_html_files_recursive(root, &path, excluded_reports, out)?;
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        let is_html = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
        if !is_html {
            continue;
        }

        let rel = path.strip_prefix(root).with_context(|| {
            format!(
                "failed to compute relative path of '{}' inside '{}'",
                path.display(),
                root.display()
            )
        })?;

        if excluded_reports.contains(rel) {
            continue;
        }

        out.push(rel.to_path_buf());
    }

    Ok(())
}

/// Returns `true` when any path component is a synthetic query-string snapshot folder (`_q_<12hex>`).
fn is_query_snapshot_path(rel_path: &Path) -> bool {
    rel_path.components().any(|c| match c {
        Component::Normal(os) => os.to_str().is_some_and(|seg| {
            seg.strip_prefix("_q_")
                .is_some_and(|hex| hex.len() == 12 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        }),
        _ => false,
    })
}

/// Formats a relative path as a clean unencoded site-relative path for `--exclude` regex matching.
fn format_decoded_site_path(rel_path: &Path) -> String {
    let parts: Vec<String> = rel_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.len() == 1 && parts[0].eq_ignore_ascii_case("index.html") {
        return "/".to_string();
    }
    if parts
        .last()
        .is_some_and(|last| last.eq_ignore_ascii_case("index.html"))
    {
        return format!("/{}/", parts[..parts.len() - 1].join("/"));
    }
    format!("/{}", parts.join("/"))
}

fn extract_html_seo_metadata(bytes: &[u8], rel_path: &Path) -> anyhow::Result<HtmlSeoMetadata> {
    let state = Rc::new(RefCell::new(HtmlSeoMetadata::default()));
    let s_meta = Rc::clone(&state);
    let s_link = Rc::clone(&state);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("meta[name][content]", move |el| {
                    let Some(name) = el.get_attribute("name") else {
                        return Ok(());
                    };
                    let trimmed_name = name.trim();
                    if !(trimmed_name.eq_ignore_ascii_case("robots")
                        || trimmed_name.eq_ignore_ascii_case("googlebot"))
                    {
                        return Ok(());
                    }
                    if let Some(content) = el.get_attribute("content") {
                        let decoded = decode_html_entities(&content);
                        if has_noindex_directive(&decoded) {
                            s_meta.borrow_mut().noindex = true;
                        }
                    }
                    Ok(())
                }),
                element!("link[rel][href]", move |el| {
                    let Some(rel) = el.get_attribute("rel") else {
                        return Ok(());
                    };
                    let is_canonical = rel
                        .split_ascii_whitespace()
                        .any(|tok| tok.eq_ignore_ascii_case("canonical"));
                    if !is_canonical {
                        return Ok(());
                    }
                    if let Some(href) = el.get_attribute("href") {
                        let decoded = decode_html_entities(&href);
                        let trimmed = decoded.trim();
                        if !trimmed.is_empty() && s_link.borrow().canonical_href.is_none() {
                            s_link.borrow_mut().canonical_href = Some(trimmed.to_string());
                        }
                    }
                    Ok(())
                }),
            ],
            ..Settings::new()
        },
        |_chunk: &[u8]| {},
    );

    rewriter
        .write(bytes)
        .and_then(|()| rewriter.end())
        .map_err(|err| {
            anyhow::anyhow!(
                "failed to inspect HTML metadata in '{}': {err}",
                rel_path.display()
            )
        })?;

    Ok(Rc::try_unwrap(state)
        .expect("all handler clones dropped")
        .into_inner())
}

fn has_noindex_directive(content: &str) -> bool {
    content
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .any(|tok| tok.eq_ignore_ascii_case("noindex") || tok.eq_ignore_ascii_case("none"))
}

/// Checks whether a `<link rel="canonical">` target matches the current page itself.
///
/// Returns `false` when the page declares a canonical pointing to another page on the same site
/// or to an external domain (so non-canonical duplicate pages are omitted from `sitemap.xml`).
fn is_self_canonical(
    raw_canonical_href: &str,
    page_url: &Url,
    root_rel_path: &str,
    base_url: &Url,
    report_start_url: Option<&Url>,
) -> bool {
    let trimmed = raw_canonical_href.trim();
    if trimmed.is_empty() {
        return true;
    }

    let Ok(canonical_url) = page_url.join(trimmed) else {
        // Malformed canonical attribute: do not silently drop a real page.
        return true;
    };

    if !matches!(canonical_url.scheme(), "http" | "https") {
        return true;
    }

    let matches_base = is_same_site(base_url, &canonical_url);
    let matches_report = report_start_url.is_some_and(|u| is_same_site(u, &canonical_url));

    if !matches_base && !matches_report {
        // Explicit cross-domain canonical.
        return false;
    }

    // Any query string on the canonical URL means it points to a different parameterized resource.
    if canonical_url.query().is_some_and(|q| !q.is_empty()) {
        return false;
    }

    let canonical_norm = normalize_comparable_path(canonical_url.path());
    let page_norm = normalize_comparable_path(page_url.path());
    if canonical_norm == page_norm {
        return true;
    }

    // When `--sitemap-base-url` adds a subpath (e.g. `/shop`) on top of an existing crawl whose
    // HTML still holds canonical URLs from the original root (`https://old.it/chi-siamo.html`),
    // compare against the site-relative path without the base subpath as well.
    if matches_report {
        let root_rel_norm = normalize_comparable_path(root_rel_path);
        if canonical_norm == root_rel_norm {
            return true;
        }
    }

    false
}

fn normalize_comparable_path(path: &str) -> String {
    let mut collapsed = String::with_capacity(path.len().max(1));
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push(ch);
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    if collapsed.is_empty() {
        return "/".to_string();
    }

    // Treat `/index.html` and `/dir/index.html` as equivalent to `/` and `/dir`.
    let without_index = if collapsed.eq_ignore_ascii_case("/index.html") {
        "/"
    } else if collapsed.len() > "/index.html".len()
        && collapsed[collapsed.len() - "/index.html".len()..].eq_ignore_ascii_case("/index.html")
    {
        &collapsed[..collapsed.len() - "/index.html".len()]
    } else {
        collapsed.as_str()
    };

    if without_index.len() > 1 {
        without_index.trim_end_matches('/').to_string()
    } else {
        "/".to_string()
    }
}

fn write_sitemap_files(
    output_dir: &Path,
    base_prefix: &str,
    entries: &[SitemapEntry],
    max_urls_per_file: usize,
    max_bytes_per_file: usize,
) -> anyhow::Result<(PathBuf, Vec<PathBuf>, usize)> {
    const URLSET_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n";
    const URLSET_FOOTER: &str = "</urlset>\n";

    let mut chunks: Vec<(String, Option<String>)> = Vec::new();
    let mut current_xml = String::from(URLSET_HEADER);
    let mut current_count = 0usize;
    let mut current_max_lastmod: Option<String> = None;

    for entry in entries {
        let block = render_url_entry(entry);
        let projected_len = current_xml.len() + block.len() + URLSET_FOOTER.len();
        if current_count > 0
            && (current_count >= max_urls_per_file || projected_len > max_bytes_per_file)
        {
            current_xml.push_str(URLSET_FOOTER);
            chunks.push((current_xml, current_max_lastmod.take()));
            current_xml = String::from(URLSET_HEADER);
            current_count = 0;
        }

        current_xml.push_str(&block);
        current_count += 1;
        if let Some(ref lm) = entry.lastmod {
            match current_max_lastmod {
                Some(ref existing) if existing >= lm => {}
                _ => current_max_lastmod = Some(lm.clone()),
            }
        }
    }

    current_xml.push_str(URLSET_FOOTER);
    chunks.push((current_xml, current_max_lastmod));

    let sitemap_path = output_dir.join(SITEMAP_FILENAME);

    if chunks.len() == 1 {
        let xml = &chunks[0].0;
        write_file_atomic(&sitemap_path, xml.as_bytes())?;
        return Ok((sitemap_path, Vec::new(), xml.len()));
    }

    let mut part_files = Vec::with_capacity(chunks.len());
    let mut total_bytes = 0usize;
    let mut index_xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );

    for (idx, (chunk_xml, max_lastmod)) in chunks.iter().enumerate() {
        let part_name = format!("sitemap-{}.xml", idx + 1);
        let part_path = output_dir.join(&part_name);
        write_file_atomic(&part_path, chunk_xml.as_bytes())?;
        total_bytes += chunk_xml.len();
        part_files.push(part_path);

        let part_loc = format!("{base_prefix}/{part_name}");
        index_xml.push_str("  <sitemap>\n");
        index_xml.push_str(&format!("    <loc>{}</loc>\n", xml_escape(&part_loc)));
        if let Some(lm) = max_lastmod {
            index_xml.push_str(&format!("    <lastmod>{}</lastmod>\n", xml_escape(lm)));
        }
        index_xml.push_str("  </sitemap>\n");
    }

    index_xml.push_str("</sitemapindex>\n");
    write_file_atomic(&sitemap_path, index_xml.as_bytes())?;
    total_bytes += index_xml.len();

    Ok((sitemap_path, part_files, total_bytes))
}

fn render_url_entry(entry: &SitemapEntry) -> String {
    let mut out = String::with_capacity(entry.loc.len() + 80);
    out.push_str("  <url>\n");
    out.push_str(&format!("    <loc>{}</loc>\n", xml_escape(&entry.loc)));
    if let Some(ref lastmod) = entry.lastmod {
        out.push_str(&format!("    <lastmod>{}</lastmod>\n", xml_escape(lastmod)));
    }
    out.push_str("  </url>\n");
    out
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn write_file_atomic(target_path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut tmp_os = target_path.as_os_str().to_os_string();
    tmp_os.push(STAGING_SUFFIX);
    let tmp_path = PathBuf::from(tmp_os);

    if let Err(err) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to write staging sitemap file '{}'",
                tmp_path.display()
            )
        });
    }

    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to move staging sitemap '{}' to '{}'",
                tmp_path.display(),
                target_path.display()
            )
        });
    }

    Ok(())
}

fn format_utc_date(time: SystemTime) -> Option<String> {
    let secs = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let days = (secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Converts days since 1970-01-01 (Unix epoch) into UTC `(year, month, day)`.
/// Algorithm by Howard Hinnant (public domain).
fn civil_from_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn parses_standard_urlset_with_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>https://example.com/</loc>
    <lastmod>2026-01-10</lastmod>
  </url>
  <url>
    <loc>https://www.example.com/servizi/consulenza?a=1&amp;b=2</loc>
  </url>
</urlset>"#;

        let source = Url::parse("https://example.com/sitemap.xml").expect("valid url");
        let parsed = parse_sitemap_xml(xml.as_bytes(), &source).expect("valid xml");

        assert_eq!(
            parsed.urls,
            vec![
                "https://example.com/".to_string(),
                "https://www.example.com/servizi/consulenza?a=1&b=2".to_string(),
            ]
        );
        assert!(parsed.child_sitemaps.is_empty());
    }

    #[test]
    fn parses_sitemapindex() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap>
    <loc>https://example.com/sitemap-pages.xml</loc>
  </sitemap>
  <sitemap>
    <loc>https://example.com/sitemap-articles.xml</loc>
  </sitemap>
</sitemapindex>"#;

        let source = Url::parse("https://example.com/sitemap.xml").expect("valid url");
        let parsed = parse_sitemap_xml(xml.as_bytes(), &source).expect("valid xml");

        assert!(parsed.urls.is_empty());
        assert_eq!(
            parsed.child_sitemaps,
            vec![
                "https://example.com/sitemap-pages.xml".to_string(),
                "https://example.com/sitemap-articles.xml".to_string(),
            ]
        );
    }

    #[test]
    fn formats_utc_calendar_dates_accurately() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // leap day
        assert_eq!(civil_from_days(19_783), (2024, 3, 1));
        assert_eq!(
            format_utc_date(UNIX_EPOCH + Duration::from_secs(19_782 * 86_400 + 3600)),
            Some("2024-02-29".to_string())
        );
    }

    #[test]
    fn detects_noindex_and_canonical_metadata() {
        let html = br#"<!doctype html>
<html><head>
  <meta name="ROBOTS" content="noindex,nofollow">
  <link rel="canonical" href="https://www.example.com/target.html">
</head><body></body></html>"#;
        let meta = extract_html_seo_metadata(html, Path::new("dup.html")).unwrap();
        assert!(meta.noindex);
        assert_eq!(
            meta.canonical_href.as_deref(),
            Some("https://www.example.com/target.html")
        );

        assert!(has_noindex_directive("noindex, nofollow"));
        assert!(has_noindex_directive("none"));
        assert!(!has_noindex_directive("index, follow, max-snippet:-1"));
    }

    #[test]
    fn splits_large_sitemaps_into_sitemapindex_and_roundtrips() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("index.html"), "<html><body>Home</body></html>").unwrap();
        fs::write(tmp.path().join("a.html"), "<html><body>A</body></html>").unwrap();
        fs::write(tmp.path().join("b.html"), "<html><body>B</body></html>").unwrap();
        fs::write(tmp.path().join("c.html"), "<html><body>C</body></html>").unwrap();
        fs::write(tmp.path().join("d.html"), "<html><body>D</body></html>").unwrap();

        let cfg = GenerateSitemapConfig {
            output_dir: tmp.path().to_path_buf(),
            base_url_override: Some("https://www.example.com".to_string()),
            fallback_site_url: None,
            report_path: None,
            exclude_patterns: Vec::new(),
        };

        let summary = generate_sitemap_sync_with_limits(&cfg, 2, MAX_BYTES_PER_SITEMAP).unwrap();
        assert_eq!(summary.urls_included, 5);
        assert_eq!(summary.part_files.len(), 3);

        let index_bytes = fs::read(&summary.sitemap_path).unwrap();
        let source = Url::parse("https://www.example.com/sitemap.xml").unwrap();
        let parsed_index = parse_sitemap_xml(&index_bytes, &source).unwrap();
        assert!(parsed_index.urls.is_empty());
        assert_eq!(
            parsed_index.child_sitemaps,
            vec![
                "https://www.example.com/sitemap-1.xml",
                "https://www.example.com/sitemap-2.xml",
                "https://www.example.com/sitemap-3.xml",
            ]
        );

        let mut all_urls = Vec::new();
        for part in &summary.part_files {
            let parsed_part = parse_sitemap_xml(&fs::read(part).unwrap(), &source).unwrap();
            all_urls.extend(parsed_part.urls);
        }
        assert_eq!(
            all_urls,
            vec![
                "https://www.example.com/",
                "https://www.example.com/a.html",
                "https://www.example.com/b.html",
                "https://www.example.com/c.html",
                "https://www.example.com/d.html",
            ]
        );
    }
}
