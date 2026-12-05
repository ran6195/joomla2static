//! Concurrent BFS website crawler with deduplication, sitemap seeding, and asset harvesting.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use anyhow::Context;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};
use url::Url;

use crate::cli::Config;
use crate::downloader::{Downloader, FetchedResource, ResourceKind, save_to_disk};
use crate::error::{AppError, AppResult};
use crate::parser::{DynamicFinding, FormFinding};
use crate::redirects::{RedirectFixSummary, apply_html_redirects};
use crate::reporter::ProgressTracker;
use crate::rewriter::{CssRewriteContext, HtmlRewriteContext, rewrite_css, rewrite_html};
use crate::sitemap::load_sitemap_urls;
use crate::url_utils::{is_excluded, looks_like_asset_path, normalize_url, url_to_local_path};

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
        match apply_html_redirects(
            &config.output_dir,
            &html_redirects,
            config.link_mode,
            config.create_redirect_stubs,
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

    let relative_path = match url_to_local_path(&normalized_final, is_html) {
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
