//! Concurrent BFS website crawler with deduplication, sitemap seeding, and asset harvesting.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use anyhow::{Context, bail};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};
use url::Url;

use crate::cli::{Config, DynamicPageMapping, LinkMode, SiteProfile};
use crate::downloader::{Downloader, FetchedResource, ResourceKind, save_to_disk};
use crate::error::{AppError, AppResult};
use crate::parser::{DynamicFinding, FormFinding};
use crate::redirects::{RedirectFixSummary, apply_html_redirects_with_mapping};
use crate::reporter::{MigrationReport, ProgressTracker};
use crate::rewriter::{CssRewriteContext, HtmlRewriteContext, rewrite_css, rewrite_html};
use crate::sitemap::load_sitemap_urls;
use crate::url_utils::{
    is_excluded, looks_like_asset_path, normalize_url, url_to_local_path,
    url_to_local_path_with_mapping,
};

#[derive(Debug, Clone)]
struct CrawlJob {
    url: Url,
    is_start_url: bool,
}

struct FetchOutcome {
    job: CrawlJob,
    result: AppResult<FetchedResource>,
}

/// Summary of a crawled and saved HTML page.
#[derive(Debug, Clone)]
pub struct PageRecord {
    pub requested_url: Url,
    pub final_url: Url,
    pub status: u16,
    pub relative_path: PathBuf,
    pub saved_path: PathBuf,
    pub bytes_written: usize,
    pub removed_generator: bool,
    pub removed_base_tag: bool,
    pub removed_csrf_inputs: usize,
    pub forms: Vec<FormFinding>,
    pub dynamic_findings: Vec<DynamicFinding>,
}

/// Summary of a downloaded and saved static asset (CSS, JS, image, font, etc.).
#[derive(Debug, Clone)]
pub struct AssetRecord {
    pub requested_url: Url,
    pub final_url: Url,
    pub status: u16,
    pub kind: ResourceKind,
    pub relative_path: PathBuf,
    pub saved_path: PathBuf,
    pub bytes_written: usize,
}

/// Record of a broken URL (HTTP 4xx/5xx or transport failure) encountered during crawling.
#[derive(Debug, Clone)]
pub struct BrokenLinkRecord {
    pub url: Url,
    pub status: Option<u16>,
    pub reason: String,
    pub referrers: Vec<String>,
}

/// Record of an HTTP redirect observed during crawling.
#[derive(Debug, Clone)]
pub struct RedirectRecord {
    pub from: Url,
    pub to: String,
    pub status: u16,
    pub external: bool,
}

/// Aggregated result of a full site crawl.
#[derive(Debug, Clone, Default)]
pub struct CrawlSummary {
    pub pages: Vec<PageRecord>,
    pub assets: Vec<AssetRecord>,
    pub broken_links: Vec<BrokenLinkRecord>,
    pub redirects: Vec<RedirectRecord>,
    pub redirect_fix: RedirectFixSummary,
    pub sitemap_urls_loaded: usize,
    pub interrupted: bool,
}

/// Executes a concurrent BFS crawl of the target site starting from `config.start_url`
/// (and optionally seeded by `config.sitemap_url`).
pub async fn crawl_site(config: &Config) -> anyhow::Result<CrawlSummary> {
    crawl_site_with_shutdown(config, None).await
}

/// Executes a concurrent BFS crawl that stops gracefully when `shutdown` receives `true`
/// (e.g. from a `Ctrl+C` handler), returning all pages/assets collected so far.
pub async fn crawl_site_with_shutdown(
    config: &Config,
    mut shutdown: Option<watch::Receiver<bool>>,
) -> anyhow::Result<CrawlSummary> {
    let downloader = Downloader::new(config).context("failed to initialize HTTP downloader")?;
    let base_url = &config.start_url;
    let progress = ProgressTracker::new(config.show_progress);

    let start_url = normalize_url(base_url, base_url).unwrap_or_else(|| base_url.clone());
    if is_excluded(&start_url, &config.exclude_patterns) {
        warn!(
            url = %start_url,
            "start URL matches an active exclusion rule; crawling it anyway because it was explicitly requested"
        );
    }

    let mut queue: VecDeque<CrawlJob> = VecDeque::new();
    let mut enqueued: HashSet<Url> = HashSet::new();
    let mut saved_finals: HashSet<Url> = HashSet::new();
    let mut referrers: HashMap<Url, BTreeSet<String>> = HashMap::new();
    let mut html_redirects: Vec<(Url, Url)> = Vec::new();
    let mut pages_enqueued: usize = 0;

    let mut summary = CrawlSummary::default();

    // 1. Seed queue with start URL.
    enqueued.insert(start_url.clone());
    pages_enqueued += 1;
    queue.push_back(CrawlJob {
        url: start_url.clone(),
        is_start_url: true,
    });

    // 2. Optionally seed queue from sitemap.xml / sitemapindex.
    if let Some(ref sitemap_url) = config.sitemap_url {
        match load_sitemap_urls(&downloader, base_url, sitemap_url, &config.exclude_patterns).await
        {
            Ok(seed_urls) => {
                summary.sitemap_urls_loaded = seed_urls.len();
                info!(
                    sitemap = %sitemap_url,
                    urls = seed_urls.len(),
                    "seeded crawl queue from sitemap"
                );
                for seed in seed_urls {
                    let is_asset = looks_like_asset_path(&seed);
                    if !is_asset && config.max_pages.is_some_and(|max| pages_enqueued >= max) {
                        continue;
                    }
                    if enqueued.insert(seed.clone()) {
                        if !is_asset {
                            pages_enqueued += 1;
                        }
                        queue.push_back(CrawlJob {
                            url: seed,
                            is_start_url: false,
                        });
                    }
                }
            }
            Err(err) => {
                warn!(sitemap = %sitemap_url, error = %err, "failed to load sitemap; continuing with start URL only");
            }
        }
    }

    // 2b. Seed queue with any explicitly requested --add-url pages (e.g. orphan thank-you pages).
    for raw_extra in &config.extra_urls {
        let Some(extra) = normalize_url(base_url, raw_extra) else {
            warn!(url = %raw_extra, "skipping off-site --add-url entry");
            continue;
        };
        if enqueued.insert(extra.clone()) {
            if !looks_like_asset_path(&extra) {
                pages_enqueued += 1;
            }
            info!(url = %extra, "seeded crawl queue with explicit --add-url");
            queue.push_back(CrawlJob {
                url: extra,
                is_start_url: false,
            });
        }
    }

    info!(
        start_url = %start_url,
        output = %config.output_dir.display(),
        concurrency = config.concurrency,
        "starting crawl"
    );

    let mut in_flight: JoinSet<FetchOutcome> = JoinSet::new();
    let mut start_url_error: Option<AppError> = None;

    // 3. Concurrent BFS worker loop with optional graceful shutdown.
    loop {
        if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
            warn!("shutdown signal received; stopping crawl gracefully");
            summary.interrupted = true;
            in_flight.abort_all();
            break;
        }

        while in_flight.len() < config.concurrency {
            let Some(job) = queue.pop_front() else {
                break;
            };
            let dl = downloader.clone();
            in_flight.spawn(async move {
                let result = dl.fetch(&job.url).await;
                FetchOutcome { job, result }
            });
        }

        if in_flight.is_empty() {
            break;
        }

        let joined = match shutdown.as_mut() {
            Some(rx) => {
                tokio::select! {
                    res = in_flight.join_next() => res,
                    _ = wait_for_shutdown(rx) => {
                        warn!("shutdown signal received; cancelling pending requests and saving partial report");
                        summary.interrupted = true;
                        in_flight.abort_all();
                        break;
                    }
                }
            }
            None => in_flight.join_next().await,
        };

        let Some(joined) = joined else {
            break;
        };

        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(join_err) => {
                if !join_err.is_cancelled() {
                    warn!(error = %join_err, "crawl worker task failed unexpectedly");
                }
                continue;
            }
        };

        let active_path = outcome.job.url.path().to_string();
        match outcome.result {
            Ok(resource) => {
                handle_fetched_resource(
                    config,
                    base_url,
                    outcome.job,
                    resource,
                    &mut queue,
                    &mut enqueued,
                    &mut saved_finals,
                    &mut referrers,
                    &mut html_redirects,
                    &mut pages_enqueued,
                    &mut summary,
                    &mut start_url_error,
                )
                .await;
            }
            Err(err) => {
                warn!(url = %outcome.job.url, error = %err, "failed to fetch URL");
                summary.broken_links.push(BrokenLinkRecord {
                    url: outcome.job.url.clone(),
                    status: None,
                    reason: err.to_string(),
                    referrers: Vec::new(),
                });
                if outcome.job.is_start_url {
                    start_url_error = Some(err);
                }
            }
        }

        progress.update(
            summary.pages.len(),
            summary.assets.len(),
            summary.broken_links.len(),
            queue.len(),
            in_flight.len(),
            &active_path,
        );
    }

    progress.finish(
        summary.interrupted,
        summary.pages.len(),
        summary.assets.len(),
        summary.broken_links.len(),
    );

    // 4. Populate complete referrer lists on all broken links.
    for broken in &mut summary.broken_links {
        if let Some(refs) = referrers.get(&broken.url) {
            broken.referrers = refs.iter().cloned().collect();
        }
    }

    // 5. Post-process same-site HTML redirects: rewrite internal links to canonical destinations
    //    and optionally create lightweight redirect stub pages at old URLs.
    if !html_redirects.is_empty() {
        match apply_html_redirects_with_mapping(
            &config.output_dir,
            &html_redirects,
            config.link_mode,
            config.create_redirect_stubs,
            config.dynamic_page_mapping,
        )
        .await
        {
            Ok(fix_summary) => {
                summary.redirect_fix = fix_summary;
            }
            Err(err) => {
                warn!(error = %err, "failed to apply post-crawl HTML redirect fixes");
            }
        }
    }

    // If the start URL failed and nothing was migrated at all (and not interrupted), surface the error.
    if !summary.interrupted
        && summary.pages.is_empty()
        && summary.assets.is_empty()
        && let Some(err) = start_url_error
    {
        return Err(err.into());
    }

    info!(
        pages = summary.pages.len(),
        assets = summary.assets.len(),
        broken = summary.broken_links.len(),
        redirects = summary.redirects.len(),
        interrupted = summary.interrupted,
        "crawl completed"
    );

    Ok(summary)
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_fetched_resource(
    config: &Config,
    base_url: &Url,
    job: CrawlJob,
    resource: FetchedResource,
    queue: &mut VecDeque<CrawlJob>,
    enqueued: &mut HashSet<Url>,
    saved_finals: &mut HashSet<Url>,
    referrers: &mut HashMap<Url, BTreeSet<String>>,
    html_redirects: &mut Vec<(Url, Url)>,
    pages_enqueued: &mut usize,
    summary: &mut CrawlSummary,
    start_url_error: &mut Option<AppError>,
) {
    // External redirect stopped by Downloader's same-site policy.
    if (300..400).contains(&resource.status) {
        let target = resource
            .redirect_location
            .clone()
            .unwrap_or_else(|| resource.final_url.to_string());
        debug!(
            from = %job.url,
            to = %target,
            status = resource.status,
            "skipping off-site redirect"
        );
        summary.redirects.push(RedirectRecord {
            from: job.url,
            to: target,
            status: resource.status,
            external: true,
        });
        return;
    }

    // Broken HTTP status (4xx / 5xx).
    if resource.status >= 400 {
        warn!(url = %job.url, status = resource.status, "broken URL detected");
        summary.broken_links.push(BrokenLinkRecord {
            url: job.url.clone(),
            status: Some(resource.status),
            reason: format!("HTTP {}", resource.status),
            referrers: Vec::new(),
        });
        if job.is_start_url {
            *start_url_error = Some(AppError::HttpStatus {
                url: resource.final_url.to_string(),
                status: resource.status,
            });
        }
        return;
    }

    let normalized_final =
        normalize_url(base_url, &resource.final_url).unwrap_or_else(|| resource.final_url.clone());

    let is_html = resource.kind == ResourceKind::Html;

    // Record same-site redirect if final canonical URL differs from requested URL.
    let redirected_same_site = normalized_final != job.url;
    if redirected_same_site {
        debug!(from = %job.url, to = %normalized_final, "followed same-site redirect");
        summary.redirects.push(RedirectRecord {
            from: job.url.clone(),
            to: normalized_final.to_string(),
            status: resource.status,
            external: false,
        });
        if is_html {
            html_redirects.push((job.url.clone(), normalized_final.clone()));
        }
    }

    // If a non-HTML asset redirected same-site (e.g. dynamic PHP image cache -> static cache),
    // also write the bytes at the requested URL's local path so rewritten HTML/CSS references resolve.
    if redirected_same_site
        && !is_html
        && let Ok(requested_rel_path) = url_to_local_path(&job.url, false)
        && let Ok(final_rel_path) = url_to_local_path(&normalized_final, false)
        && requested_rel_path != final_rel_path
    {
        let alias_bytes = if resource.kind == ResourceKind::Css {
            let css_text = String::from_utf8_lossy(&resource.body);
            let css_ctx = CssRewriteContext {
                base_url,
                current_url: &resource.final_url,
                current_doc_path: &requested_rel_path,
                exclude_patterns: &config.exclude_patterns,
                link_mode: config.link_mode,
            };
            rewrite_css(&css_text, &css_ctx).css.into_bytes()
        } else {
            resource.body.clone()
        };
        if let Err(err) = save_to_disk(&config.output_dir, &requested_rel_path, &alias_bytes).await
        {
            warn!(
                path = %requested_rel_path.display(),
                error = %err,
                "failed to write redirected asset alias"
            );
        }
    }

    // Deduplicate on final canonical URL so two URLs redirecting to the same page
    // are not written or counted twice.
    enqueued.insert(normalized_final.clone());
    if !saved_finals.insert(normalized_final.clone()) {
        debug!(url = %normalized_final, "final URL already saved, skipping duplicate");
        return;
    }

    let relative_path =
        match url_to_local_path_with_mapping(&normalized_final, is_html, config.dynamic_page_mapping)
        {
            Ok(path) => path,
            Err(err) => {
                warn!(url = %normalized_final, error = %err, "skipping unsafe local path");
                summary.broken_links.push(BrokenLinkRecord {
                    url: job.url,
                    status: Some(resource.status),
                    reason: err.to_string(),
                    referrers: Vec::new(),
                });
                return;
            }
        };

    if is_html {
        let ctx = HtmlRewriteContext {
            base_url,
            current_url: &resource.final_url,
            current_doc_path: &relative_path,
            exclude_patterns: &config.exclude_patterns,
            link_mode: config.link_mode,
            profile: config.profile,
            dynamic_page_mapping: config.dynamic_page_mapping,
        };

        let rewritten = match rewrite_html(&resource.body, &ctx) {
            Ok(out) => out,
            Err(err) => {
                warn!(url = %normalized_final, error = %err, "HTML rewrite failed");
                summary.broken_links.push(BrokenLinkRecord {
                    url: job.url,
                    status: Some(resource.status),
                    reason: err.to_string(),
                    referrers: Vec::new(),
                });
                return;
            }
        };

        let saved_path = match save_to_disk(&config.output_dir, &relative_path, &rewritten.html)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                warn!(path = %relative_path.display(), error = %err, "failed to save HTML file");
                summary.broken_links.push(BrokenLinkRecord {
                    url: job.url,
                    status: Some(resource.status),
                    reason: err.to_string(),
                    referrers: Vec::new(),
                });
                return;
            }
        };

        let referrer_str = normalized_final.to_string();

        // Enqueue newly discovered HTML pages (subject to --max-pages).
        for page_url in &rewritten.analysis.page_links {
            referrers
                .entry(page_url.clone())
                .or_default()
                .insert(referrer_str.clone());

            if config.max_pages.is_some_and(|max| *pages_enqueued >= max) {
                continue;
            }
            if enqueued.insert(page_url.clone()) {
                *pages_enqueued += 1;
                queue.push_back(CrawlJob {
                    url: page_url.clone(),
                    is_start_url: false,
                });
            }
        }

        // Always enqueue assets required by already-crawled pages.
        for asset_url in &rewritten.analysis.asset_links {
            referrers
                .entry(asset_url.clone())
                .or_default()
                .insert(referrer_str.clone());

            if enqueued.insert(asset_url.clone()) {
                queue.push_back(CrawlJob {
                    url: asset_url.clone(),
                    is_start_url: false,
                });
            }
        }

        if !rewritten.analysis.forms.is_empty() {
            warn!(
                url = %normalized_final,
                forms = rewritten.analysis.forms.len(),
                csrf_removed = rewritten.analysis.removed_csrf_inputs,
                "detected <form> element(s) requiring manual review"
            );
        }

        summary.pages.push(PageRecord {
            requested_url: job.url,
            final_url: normalized_final,
            status: resource.status,
            relative_path,
            saved_path,
            bytes_written: rewritten.html.len(),
            removed_generator: rewritten.analysis.removed_generator,
            removed_base_tag: rewritten.analysis.removed_base_tag,
            removed_csrf_inputs: rewritten.analysis.removed_csrf_inputs,
            forms: rewritten.analysis.forms,
            dynamic_findings: rewritten.analysis.dynamic_findings,
        });
    } else if resource.kind == ResourceKind::Css {
        let css_text = String::from_utf8_lossy(&resource.body);
        let css_ctx = CssRewriteContext {
            base_url,
            current_url: &resource.final_url,
            current_doc_path: &relative_path,
            exclude_patterns: &config.exclude_patterns,
            link_mode: config.link_mode,
        };
        let css_out = rewrite_css(&css_text, &css_ctx);
        let bytes_to_write = css_out.css.as_bytes();

        let saved_path = match save_to_disk(&config.output_dir, &relative_path, bytes_to_write)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                warn!(path = %relative_path.display(), error = %err, "failed to save CSS file");
                summary.broken_links.push(BrokenLinkRecord {
                    url: job.url,
                    status: Some(resource.status),
                    reason: err.to_string(),
                    referrers: Vec::new(),
                });
                return;
            }
        };

        let referrer_str = normalized_final.to_string();
        for asset_url in &css_out.asset_links {
            referrers
                .entry(asset_url.clone())
                .or_default()
                .insert(referrer_str.clone());

            if enqueued.insert(asset_url.clone()) {
                queue.push_back(CrawlJob {
                    url: asset_url.clone(),
                    is_start_url: false,
                });
            }
        }

        debug!(
            url = %normalized_final,
            path = %saved_path.display(),
            bytes = bytes_to_write.len(),
            discovered_assets = css_out.asset_links.len(),
            "saved rewritten CSS stylesheet"
        );

        summary.assets.push(AssetRecord {
            requested_url: job.url,
            final_url: normalized_final,
            status: resource.status,
            kind: resource.kind,
            relative_path,
            saved_path,
            bytes_written: bytes_to_write.len(),
        });
    } else {
        // Binary / non-CSS static asset.
        let saved_path = match save_to_disk(&config.output_dir, &relative_path, &resource.body)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                warn!(path = %relative_path.display(), error = %err, "failed to save asset file");
                summary.broken_links.push(BrokenLinkRecord {
                    url: job.url,
                    status: Some(resource.status),
                    reason: err.to_string(),
                    referrers: Vec::new(),
                });
                return;
            }
        };

        debug!(
            url = %normalized_final,
            kind = ?resource.kind,
            path = %saved_path.display(),
            bytes = resource.body.len(),
            "saved static asset"
        );

        summary.assets.push(AssetRecord {
            requested_url: job.url,
            final_url: normalized_final,
            status: resource.status,
            kind: resource.kind,
            relative_path,
            saved_path,
            bytes_written: resource.body.len(),
        });
    }
}

/// Configuration for fetching one or more orphan pages (`--add-url`) into an already-crawled
/// static site directory without re-crawling the whole website.
#[derive(Debug, Clone)]
pub struct AddPagesConfig {
    pub output_dir: PathBuf,
    pub report_path: Option<PathBuf>,
    pub raw_urls: Vec<String>,
    pub link_mode_override: Option<LinkMode>,
    pub exclude_patterns: Vec<regex::Regex>,
    pub concurrency: usize,
    pub timeout: std::time::Duration,
    pub user_agent: String,
    pub delay: std::time::Duration,
    pub create_redirect_stubs: bool,
    pub default_profile: SiteProfile,
    pub dynamic_page_mapping_override: Option<DynamicPageMapping>,
}

/// Record of a page added to an existing static output directory.
#[derive(Debug, Clone)]
pub struct AddedPageRecord {
    pub requested_url: Url,
    pub final_url: Url,
    pub relative_path: PathBuf,
    pub bytes_written: usize,
}

/// Record of a failed `--add-url` attempt.
#[derive(Debug, Clone)]
pub struct AddPageFailure {
    pub url: String,
    pub reason: String,
}

/// Summary returned by [`add_pages_to_existing_site`].
#[derive(Debug, Clone)]
pub struct AddPagesSummary {
    pub output_dir: PathBuf,
    pub pages_added: Vec<AddedPageRecord>,
    pub assets_downloaded: usize,
    pub assets_reused: usize,
    pub redirect_links_rewritten: usize,
    pub redirect_stubs_created: usize,
    pub failed: Vec<AddPageFailure>,
}

/// Downloads one or more specific pages (`--add-url`, e.g. orphan thank-you pages) plus any
/// missing static assets they reference into an existing static output directory, reusing
/// `start_url`, `link_mode`, and known internal redirects from `migration-report.json`.
pub async fn add_pages_to_existing_site(
    cfg: &AddPagesConfig,
) -> anyhow::Result<AddPagesSummary> {
    if cfg.raw_urls.is_empty() {
        bail!("nessun URL specificato con --add-url");
    }

    let report_path = cfg
        .report_path
        .clone()
        .unwrap_or_else(|| cfg.output_dir.join("migration-report.json"));

    let existing_report: Option<MigrationReport> = match tokio::fs::read_to_string(&report_path)
        .await
    {
        Ok(raw) => serde_json::from_str(&raw).ok(),
        Err(_) => None,
    };

    let base_url: Url = if let Some(ref rep) = existing_report {
        Url::parse(&rep.start_url)
            .with_context(|| format!("start_url non valido in '{}'", report_path.display()))?
    } else {
        // Fallback when migration-report.json is absent: infer origin from first absolute --add-url.
        let abs = cfg
            .raw_urls
            .iter()
            .find_map(|raw| {
                let t = raw.trim();
                Url::parse(t)
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "impossibile determinare il dominio: '{}' non trovato; passa un URL completo (es. --add-url https://esempio.it/grazie.html)",
                    report_path.display()
                )
            })?;
        let mut origin = abs.clone();
        origin.set_path("/");
        origin.set_query(None);
        origin.set_fragment(None);
        origin
    };

    let link_mode = cfg.link_mode_override.unwrap_or_else(|| {
        if existing_report
            .as_ref()
            .is_some_and(|r| r.link_mode.eq_ignore_ascii_case("relative"))
        {
            LinkMode::Relative
        } else {
            LinkMode::RootRelative
        }
    });

    let profile = existing_report
        .as_ref()
        .filter(|r| !r.site_profile.is_empty())
        .map(|r| SiteProfile::from_report_str(&r.site_profile))
        .unwrap_or(cfg.default_profile);

    let dynamic_mapping = cfg.dynamic_page_mapping_override.unwrap_or_else(|| {
        existing_report
            .as_ref()
            .filter(|r| !r.dynamic_page_mapping.is_empty())
            .map(|r| DynamicPageMapping::from_report_str(&r.dynamic_page_mapping))
            .unwrap_or(match profile {
                SiteProfile::Generic => DynamicPageMapping::Html,
                SiteProfile::Joomla => DynamicPageMapping::Preserve,
            })
    });

    let mut all_redirects: Vec<(Url, Url)> = Vec::new();
    if let Some(ref rep) = existing_report {
        for r in &rep.redirects {
            if r.external {
                continue;
            }
            if let Ok(from_u) = Url::parse(&r.from)
                && let Ok(to_u) = Url::parse(&r.to).or_else(|_| from_u.join(&r.to))
            {
                all_redirects.push((from_u, to_u));
            }
        }
    }

    let resolved_targets = Config::parse_extra_urls(&base_url, &cfg.raw_urls)
        .context("URL --add-url non valido")?;

    let dl_config = Config {
        tool_name: match profile {
            SiteProfile::Generic => "site2static".to_string(),
            SiteProfile::Joomla => "joomla2static".to_string(),
        },
        profile,
        dynamic_page_mapping: dynamic_mapping,
        start_url: base_url.clone(),
        sitemap_url: None,
        extra_urls: Vec::new(),
        output_dir: cfg.output_dir.clone(),
        concurrency: cfg.concurrency.max(1),
        exclude_patterns: cfg.exclude_patterns.clone(),
        link_mode,
        timeout: cfg.timeout,
        user_agent: cfg.user_agent.clone(),
        delay: cfg.delay,
        max_pages: None,
        report_path: None,
        show_progress: false,
        create_redirect_stubs: cfg.create_redirect_stubs,
    };
    let downloader = Downloader::new(&dl_config).context("failed to initialize HTTP downloader")?;

    let mut summary = AddPagesSummary {
        output_dir: cfg.output_dir.clone(),
        pages_added: Vec::new(),
        assets_downloaded: 0,
        assets_reused: 0,
        redirect_links_rewritten: 0,
        redirect_stubs_created: 0,
        failed: Vec::new(),
    };

    let mut asset_queue: VecDeque<Url> = VecDeque::new();
    let mut assets_seen: HashSet<Url> = HashSet::new();

    // 1. Fetch each requested page/URL without following outgoing page links.
    for target in resolved_targets {
        let Some(norm_req) = normalize_url(&base_url, &target) else {
            summary.failed.push(AddPageFailure {
                url: target.to_string(),
                reason: format!("URL fuori dominio rispetto a {base_url}"),
            });
            continue;
        };

        let resource = match downloader.fetch(&norm_req).await {
            Ok(res) => res,
            Err(err) => {
                summary.failed.push(AddPageFailure {
                    url: norm_req.to_string(),
                    reason: err.to_string(),
                });
                continue;
            }
        };

        if (300..400).contains(&resource.status) {
            let loc = resource
                .redirect_location
                .unwrap_or_else(|| resource.final_url.to_string());
            summary.failed.push(AddPageFailure {
                url: norm_req.to_string(),
                reason: format!("redirect esterno ({}) verso {loc}", resource.status),
            });
            continue;
        }

        if resource.status >= 400 {
            summary.failed.push(AddPageFailure {
                url: norm_req.to_string(),
                reason: format!("HTTP {}", resource.status),
            });
            continue;
        }

        let norm_final = normalize_url(&base_url, &resource.final_url)
            .unwrap_or_else(|| resource.final_url.clone());
        let is_html = resource.kind == ResourceKind::Html;

        if norm_final != norm_req && is_html {
            all_redirects.push((norm_req.clone(), norm_final.clone()));
        }

        let rel_path = match url_to_local_path_with_mapping(&norm_final, is_html, dynamic_mapping) {
            Ok(p) => p,
            Err(err) => {
                summary.failed.push(AddPageFailure {
                    url: norm_req.to_string(),
                    reason: err.to_string(),
                });
                continue;
            }
        };

        if is_html {
            let ctx = HtmlRewriteContext {
                base_url: &base_url,
                current_url: &resource.final_url,
                current_doc_path: &rel_path,
                exclude_patterns: &cfg.exclude_patterns,
                link_mode,
                profile,
                dynamic_page_mapping: dynamic_mapping,
            };
            let rewritten = match rewrite_html(&resource.body, &ctx) {
                Ok(out) => out,
                Err(err) => {
                    summary.failed.push(AddPageFailure {
                        url: norm_req.to_string(),
                        reason: err.to_string(),
                    });
                    continue;
                }
            };

            save_to_disk(&cfg.output_dir, &rel_path, &rewritten.html).await?;

            for asset_url in rewritten.analysis.asset_links {
                if assets_seen.insert(asset_url.clone()) {
                    if let Ok(asset_rel) = url_to_local_path(&asset_url, false)
                        && cfg.output_dir.join(&asset_rel).is_file()
                    {
                        summary.assets_reused += 1;
                        continue;
                    }
                    asset_queue.push_back(asset_url);
                }
            }

            summary.pages_added.push(AddedPageRecord {
                requested_url: norm_req,
                final_url: norm_final,
                relative_path: rel_path,
                bytes_written: rewritten.html.len(),
            });
        } else {
            save_to_disk(&cfg.output_dir, &rel_path, &resource.body).await?;
            summary.pages_added.push(AddedPageRecord {
                requested_url: norm_req,
                final_url: norm_final,
                relative_path: rel_path,
                bytes_written: resource.body.len(),
            });
        }
    }

    // 2. Fetch ONLY missing static assets referenced by the newly added page(s) (and nested CSS).
    while let Some(asset_url) = asset_queue.pop_front() {
        let Ok(resource) = downloader.fetch(&asset_url).await else {
            warn!(url = %asset_url, "failed to fetch missing asset for --add-url page");
            continue;
        };
        if resource.status >= 300 {
            continue;
        }
        let norm_final = normalize_url(&base_url, &resource.final_url)
            .unwrap_or_else(|| resource.final_url.clone());
        let Ok(rel_path) = url_to_local_path(&norm_final, false) else {
            continue;
        };

        let bytes_to_save = if resource.kind == ResourceKind::Css {
            let css_text = String::from_utf8_lossy(&resource.body);
            let css_ctx = CssRewriteContext {
                base_url: &base_url,
                current_url: &resource.final_url,
                current_doc_path: &rel_path,
                exclude_patterns: &cfg.exclude_patterns,
                link_mode,
            };
            let css_out = rewrite_css(&css_text, &css_ctx);
            for nested in css_out.asset_links {
                if assets_seen.insert(nested.clone()) {
                    if let Ok(nested_rel) = url_to_local_path(&nested, false)
                        && cfg.output_dir.join(&nested_rel).is_file()
                    {
                        summary.assets_reused += 1;
                        continue;
                    }
                    asset_queue.push_back(nested);
                }
            }
            css_out.css.into_bytes()
        } else {
            resource.body.clone()
        };

        if save_to_disk(&cfg.output_dir, &rel_path, &bytes_to_save)
            .await
            .is_ok()
        {
            summary.assets_downloaded += 1;
            if norm_final != asset_url
                && let Ok(req_rel) = url_to_local_path(&asset_url, false)
                && req_rel != rel_path
            {
                let _ = save_to_disk(&cfg.output_dir, &req_rel, &bytes_to_save).await;
            }
        }
    }

    // 3. Apply known internal redirects so links inside the added page stay 404-free.
    if !all_redirects.is_empty() && !summary.pages_added.is_empty() {
        match apply_html_redirects_with_mapping(
            &cfg.output_dir,
            &all_redirects,
            link_mode,
            cfg.create_redirect_stubs,
            dynamic_mapping,
        )
        .await
        {
            Ok(fix) => {
                summary.redirect_links_rewritten = fix.links_rewritten;
                summary.redirect_stubs_created = fix.stubs_created;
            }
            Err(err) => {
                warn!(error = %err, "failed to apply redirect fixes after --add-url");
            }
        }
    }

    Ok(summary)
}

/// Prints a concise Italian terminal summary for standalone `--add-url`.
pub fn print_add_pages_summary(summary: &AddPagesSummary) {
    println!();
    println!("=== Aggiunta pagine extra (--add-url) ===");
    println!("Directory:              {}", summary.output_dir.display());
    println!("Pagine scaricate:       {}", summary.pages_added.len());
    println!(
        "Asset:                  {} scaricati, {} già presenti riutilizzati",
        summary.assets_downloaded, summary.assets_reused
    );
    if summary.redirect_links_rewritten > 0 || summary.redirect_stubs_created > 0 {
        println!(
            "Redirect sistemati:     {} link riscritti, {} stub creati",
            summary.redirect_links_rewritten, summary.redirect_stubs_created
        );
    }

    for page in &summary.pages_added {
        println!(
            "  + {} -> {} ({} B)",
            page.final_url,
            page.relative_path.display(),
            page.bytes_written
        );
    }

    if !summary.failed.is_empty() {
        println!("\nErrori ({}):", summary.failed.len());
        for err in &summary.failed {
            println!("  - {} -> {}", err.url, err.reason);
        }
    }
    println!();
}
