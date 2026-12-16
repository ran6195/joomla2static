//! Core library for `joomla2static`.

pub mod app;
pub mod astro_exporter;
pub mod checker;
pub mod cleaner;
pub mod cli;
pub mod converter;
pub mod crawler;
pub mod downloader;
pub mod error;
pub mod forms_api;
pub mod injector;
pub mod packager;
pub mod parser;
pub mod redirects;
pub mod reporter;
pub mod rewriter;
pub mod server;
pub mod sitemap;
pub mod theme_extractor;
pub mod url_utils;

use std::time::Instant;

use anyhow::Context;
use tokio::sync::watch;

use crate::cli::Config;
use crate::crawler::{CrawlSummary, crawl_site_with_shutdown};
use crate::reporter::{
    MigrationReport, html_report_path_for, write_html_report, write_json_report,
};

/// Runs the full concurrent crawl, writes `migration-report.json` and `migration-report.html`
/// (if configured), and returns the [`CrawlSummary`].
pub async fn run(config: &Config) -> anyhow::Result<CrawlSummary> {
    let (summary, _report) = run_with_report(config, None).await?;
    Ok(summary)
}

/// Runs the full concurrent crawl with an optional graceful-shutdown channel, writes
/// `migration-report.json` and `migration-report.html` (if configured), and returns
/// both [`CrawlSummary`] and [`MigrationReport`].
pub async fn run_with_report(
    config: &Config,
    shutdown: Option<watch::Receiver<bool>>,
) -> anyhow::Result<(CrawlSummary, MigrationReport)> {
    let started_at = Instant::now();
    let summary = crawl_site_with_shutdown(config, shutdown).await?;
    let report = MigrationReport::from_crawl(config, &summary, started_at.elapsed());

    if let Some(ref report_path) = config.report_path {
        write_json_report(report_path, &report).await.with_context(|| {
            format!(
                "failed to write migration report to '{}'",
                report_path.display()
            )
        })?;
        let html_path = html_report_path_for(report_path);
        write_html_report(&html_path, &report)
            .await
            .with_context(|| {
                format!("failed to write HTML report to '{}'", html_path.display())
            })?;
    }

    Ok((summary, report))
}
