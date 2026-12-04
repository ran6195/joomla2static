//! Asynchronous HTTP fetcher with concurrency limits, same-site redirect guard, and disk storage.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mime::Mime;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use reqwest::{Client, redirect};
use tokio::sync::Semaphore;
use tracing::{debug, warn};
use url::Url;

use crate::cli::Config;
use crate::error::{AppError, AppResult};
use crate::url_utils::is_same_site;

const MAX_REDIRECTS: usize = 10;
const MAX_RETRIES: u32 = 2;

/// High-level classification of a fetched HTTP resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Html,
    Css,
    Asset,
}

/// Result of a successful HTTP fetch.
#[derive(Debug, Clone)]
pub struct FetchedResource {
    pub requested_url: Url,
    pub final_url: Url,
    pub status: u16,
    pub content_type: Option<String>,
    pub redirect_location: Option<String>,
    pub kind: ResourceKind,
    pub body: Vec<u8>,
}

/// Reusable async HTTP downloader bounded by a concurrency semaphore.
#[derive(Debug, Clone)]
pub struct Downloader {
    client: Client,
    semaphore: Arc<Semaphore>,
    delay: Duration,
}

impl Downloader {
    /// Creates a new [`Downloader`] from the validated [`Config`].
    pub fn new(config: &Config) -> AppResult<Self> {
        let base_url = config.start_url.clone();

        let redirect_policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            if !is_same_site(&base_url, attempt.url()) {
                return attempt.stop();
            }
            attempt.follow()
        });

        let mut builder = Client::builder()
            .user_agent(&config.user_agent)
            .timeout(config.timeout)
            .redirect(redirect_policy);

        if is_loopback_url(&config.start_url) {
            builder = builder.no_proxy();
        }

        let client = builder.build().map_err(AppError::HttpClientInit)?;

        Ok(Self {
            client,
            semaphore: Arc::new(Semaphore::new(config.concurrency)),
            delay: config.delay,
        })
    }

    /// Fetches a single URL respecting the concurrency semaphore and bounded retries
    /// on transient errors (network errors or HTTP 429/502/503/504).
    pub async fn fetch(&self, url: &Url) -> AppResult<FetchedResource> {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| AppError::InvalidConcurrency { value: 0 })?;

        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }

        let mut attempt = 0;
        loop {
            debug!(url = %url, attempt, "fetching URL");
            let response = match self.client.get(url.clone()).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    if attempt < MAX_RETRIES && is_retryable_reqwest_error(&err) {
                        attempt += 1;
                        let backoff = Duration::from_millis(250 * u64::from(attempt));
                        warn!(url = %url, attempt, error = %err, "transient HTTP error, retrying");
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(AppError::HttpRequest {
                        url: url.to_string(),
                        source: err,
                    });
                }
            };

            let status = response.status().as_u16();
            if attempt < MAX_RETRIES && is_retryable_status(status) {
                attempt += 1;
                let backoff = Duration::from_millis(300 * u64::from(attempt));
                warn!(url = %url, status, attempt, "retryable HTTP status, retrying");
                tokio::time::sleep(backoff).await;
                continue;
            }

            let final_url = response.url().clone();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);
            let redirect_location = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);

            let kind = classify_content_type(content_type.as_deref(), &final_url);

            let bytes = response
                .bytes()
                .await
                .map_err(|source| AppError::HttpRequest {
                    url: url.to_string(),
                    source,
                })?;

            return Ok(FetchedResource {
                requested_url: url.clone(),
                final_url,
                status,
                content_type,
                redirect_location,
                kind,
                body: bytes.to_vec(),
            });
        }
    }
}

/// Classifies a resource based on its `Content-Type` header, with a URL-extension fallback.
pub fn classify_content_type(content_type: Option<&str>, url: &Url) -> ResourceKind {
    if let Some(raw) = content_type
        && let Ok(parsed) = raw.parse::<Mime>()
    {
        return match (parsed.type_().as_str(), parsed.subtype().as_str()) {
            ("text", "html") | ("application", "xhtml+xml") => ResourceKind::Html,
            ("text", "css") => ResourceKind::Css,
            _ => ResourceKind::Asset,
        };
    }

    let path_lower = url.path().to_ascii_lowercase();
    if path_lower.ends_with(".css") {
        ResourceKind::Css
    } else if path_lower.ends_with(".html") || path_lower.ends_with(".htm") {
        ResourceKind::Html
    } else {
        ResourceKind::Asset
    }
}

/// Writes `bytes` to `output_dir.join(relative_path)`, creating parent directories safely.
pub async fn save_to_disk(
    output_dir: &Path,
    relative_path: &Path,
    bytes: &[u8],
) -> AppResult<PathBuf> {
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(AppError::PathTraversal {
            path: relative_path.display().to_string(),
        });
    }

    let full_path = output_dir.join(relative_path);
    if let Some(parent) = full_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| AppError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
    }

    tokio::fs::write(&full_path, bytes)
        .await
        .map_err(|source| AppError::Io {
            path: full_path.clone(),
            source,
        })?;

    Ok(full_path)
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

fn is_retryable_reqwest_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect()
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}
