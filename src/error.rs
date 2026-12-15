//! Typed domain errors for `joomla2static`.

use std::path::PathBuf;
use thiserror::Error;

/// Core error type for crawling, URL handling, HTTP fetching, and storage.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("missing required --url argument (unless running with --serve, --render-report, --check, --fix-redirects, --convert-links, --clean-joomla, --replace-forms, --add-url, --inject-*, --generate-sitemap, --zip, or --export-astro)")]
    MissingUrl,

    #[error("invalid URL '{input}': {source}")]
    InvalidUrl {
        input: String,
        #[source]
        source: url::ParseError,
    },

    #[error("unsupported URL scheme '{scheme}' in '{url}' (expected http or https)")]
    UnsupportedScheme { url: String, scheme: String },

    #[error("URL '{url}' does not contain a valid host")]
    MissingHost { url: String },

    #[error("invalid exclude regex pattern '{pattern}': {source}")]
    InvalidExcludePattern {
        pattern: String,
        #[source]
        source: regex::Error,
    },

    #[error("invalid concurrency value {value}: must be at least 1")]
    InvalidConcurrency { value: usize },

    #[error("HTTP client initialization failed: {0}")]
    HttpClientInit(#[source] reqwest::Error),

    #[error("HTTP request failed for '{url}': {source}")]
    HttpRequest {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("HTTP {status} received for '{url}'")]
    HttpStatus { url: String, status: u16 },

    #[error("HTML rewrite failed for '{url}': {message}")]
    HtmlRewrite { url: String, message: String },

    #[error("failed to parse sitemap '{url}': {message}")]
    SitemapParse { url: String, message: String },

    #[error("unsafe local path detected (potential path traversal): '{path}'")]
    PathTraversal { path: String },

    #[error("failed to serialize migration report: {0}")]
    ReportSerialize(#[from] serde_json::Error),

    #[error("filesystem error at '{}': {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Convenience result alias using [`AppError`].
pub type AppResult<T> = Result<T, AppError>;
