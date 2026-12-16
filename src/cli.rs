//! Command-line interface definition and validated runtime configuration.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use regex::Regex;
use url::Url;

use crate::error::{AppError, AppResult};

/// Default Joomla URL exclusion patterns applied unless `--no-default-excludes` is set.
pub const DEFAULT_JOOMLA_EXCLUDES: &[&str] = &[
    r"(?i)^/administrator(?:/|$)",
    r"(?i)^/component(?:/|$)",
    r"(?i)(?:[?&])tmpl=component(?:&|$)",
    r"(?i)(?:[?&])format=(?:feed|raw|json|pdf)(?:&|$)",
    r"(?i)(?:[?&])print=1(?:&|$)",
    r"(?i)(?:[?&])type=(?:rss|atom)(?:&|$)",
    r"(?i)^/index\.php/component(?:/|$)",
    r"(?i)(?:^|/)(?:index\.php/)?_wblapi(?:[/?]|$)",
];

/// Target website profile controlling default excludes, HTML sanitization,
/// dynamic-endpoint diagnostics, and report wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum SiteProfile {
    /// Joomla-tuned profile (default for `joomla2static`).
    #[default]
    Joomla,
    /// CMS-agnostic vanilla profile (default for `site2static`).
    Generic,
}

impl SiteProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Joomla => "joomla",
            Self::Generic => "generic",
        }
    }

    pub fn from_report_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("generic") || raw.eq_ignore_ascii_case("vanilla") {
            Self::Generic
        } else {
            Self::Joomla
        }
    }
}

/// How server-side dynamic HTML page URLs (`.php`, `.asp`, `.aspx`, `.jsp`, `.cfm`, `.cgi`)
/// are mapped to local static files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum DynamicPageMapping {
    /// Keep original extension as a directory (e.g. `/page.php` -> `page.php/index.html`,
    /// `/index.php` -> `index.html`). Default for `joomla2static`.
    #[default]
    Preserve,
    /// Convert dynamic page extensions to `.html` (e.g. `/contatti.php` -> `contatti.html`,
    /// `/blog/index.php` -> `blog/index.html`). Default for `site2static`.
    Html,
    /// Convert dynamic page extensions to clean extensionless directories
    /// (e.g. `/contatti.php` -> `contatti/index.html`, URL `/contatti/`).
    Dir,
}

impl DynamicPageMapping {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::Html => "html",
            Self::Dir => "dir",
        }
    }

    pub fn from_report_str(raw: &str) -> Self {
        match raw.to_ascii_lowercase().as_str() {
            "html" => Self::Html,
            "dir" | "directory" => Self::Dir,
            _ => Self::Preserve,
        }
    }
}

/// How rewritten internal links and asset paths should be formatted in output HTML/CSS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LinkMode {
    /// Root-relative paths starting with `/` (e.g. `/servizi/consulenza/`).
    RootRelative,
    /// Relative paths calculated from the current document (e.g. `../assets/app.css`).
    Relative,
}

/// Status assigned to forms created via the ECF REST API (`--replace-forms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EcfFormStatus {
    /// Publish forms immediately upon creation (default; requires `forms:publish` API scope).
    Active,
    /// Create forms in draft status for manual review before publishing.
    Draft,
}

/// CLI arguments for `joomla2static`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "joomla2static",
    version,
    about = "Crawl a Joomla website and rebuild it locally as a pure static site"
)]
pub struct CliArgs {
    /// Starting URL of the Joomla site to mirror (e.g. https://example.com).
    #[arg(short, long, required_unless_present_any = ["serve", "render_report", "check", "fix_redirects", "convert_links", "clean_joomla", "replace_forms", "extra_urls", "inject_head", "inject_body_start", "inject_body_end", "generate_sitemap", "sitemap_base_url", "zip", "zip_name", "export_astro"])]
    pub url: Option<String>,

    /// Convert an existing migration-report.json file into a human-readable HTML report and exit.
    #[arg(long, value_name = "JSON_PATH")]
    pub render_report: Option<PathBuf>,

    /// Verify local links and assets inside `--output` for broken references (404s).
    #[arg(long, default_value_t = false)]
    pub check: bool,

    /// Rewrite internal redirected HTML links and generate redirect stubs in `--output`
    /// using `migration-report.json` (can be combined with `--check`).
    #[arg(long, default_value_t = false)]
    pub fix_redirects: bool,

    /// Disable generating HTML redirect stub files at old redirected paths (still rewrites internal links).
    #[arg(long, default_value_t = false)]
    pub no_redirect_stubs: bool,

    /// Convert all local HTML and CSS links in `--output` offline to `--link-mode`
    /// (default: `root-relative`, e.g. `../contatti/index.html` -> `/contatti/`).
    #[arg(long, default_value_t = false)]
    pub convert_links: bool,

    /// Strip dead Joomla / 4SEO runtime artifacts (`4SEO_cron`, `4SEO_performance_probe`,
    /// `_wblapi` pixels, `keepalive*.js`, generator meta, CSRF inputs) offline in `--output`.
    #[arg(long, default_value_t = false)]
    pub clean_joomla: bool,

    /// Extract HTML `<form>` elements in `--output`, recreate them via the ECF REST API,
    /// and replace them with the ECF embed snippet.
    #[arg(long, default_value_t = false)]
    pub replace_forms: bool,

    /// Base URL of the ECF REST API used by `--replace-forms`.
    #[arg(long, default_value = "https://ecf.edysma.com")]
    pub forms_api_url: String,

    /// Bearer API key for the ECF REST API (falls back to the `ECF_API_KEY` environment variable).
    #[arg(long)]
    pub forms_api_key: Option<String>,

    /// Status for newly created ECF forms (`active` or `draft`; default: `active`).
    #[arg(long, value_enum, default_value_t = EcfFormStatus::Active)]
    pub forms_status: EcfFormStatus,

    /// Disable automatic extraction of site CSS colors/fonts for ECF form styling.
    #[arg(long, default_value_t = false)]
    pub no_auto_style: bool,

    /// Notification recipient email(s) to enable on created ECF forms. Can be repeated.
    #[arg(long = "forms-notify")]
    pub forms_notify: Vec<String>,

    /// Explicit Privacy Policy URL for `privacy_consent` fields (auto-detected if omitted).
    #[arg(long)]
    pub forms_privacy_url: Option<String>,

    /// Preview mode for `--replace-forms`: extract forms and validate without creating or modifying files.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,

    /// Inject an HTML/JS snippet file before `</head>` on every HTML page in `--output`. Can be repeated.
    #[arg(long = "inject-head", value_name = "FILE")]
    pub inject_head: Vec<PathBuf>,

    /// Inject an HTML/JS snippet file right after `<body>` on every HTML page in `--output`. Can be repeated.
    #[arg(long = "inject-body-start", value_name = "FILE")]
    pub inject_body_start: Vec<PathBuf>,

    /// Inject an HTML/JS snippet file before `</body>` on every HTML page in `--output`. Can be repeated.
    #[arg(long = "inject-body-end", value_name = "FILE")]
    pub inject_body_end: Vec<PathBuf>,

    /// Generate (or recreate) a Google Search Console–ready `sitemap.xml` inside `--output`
    /// from all indexable HTML pages (skipping redirect stubs, `noindex`, non-canonical, and `_q_*` pages).
    #[arg(long, default_value_t = false)]
    pub generate_sitemap: bool,

    /// Public base URL for `<loc>` entries in the generated `sitemap.xml` (e.g. `https://www.example.com`).
    /// Implies `--generate-sitemap`; defaults to `--url` or `start_url` from `migration-report.json`.
    #[arg(long = "sitemap-base-url", value_name = "URL")]
    pub sitemap_base_url: Option<String>,

    /// Create a production-ready `.zip` archive inside `--output` (default: `<output>/<folder>.zip`),
    /// excluding internal reports, `forms-map.json`, and OS metadata files.
    #[arg(long, default_value_t = false)]
    pub zip: bool,

    /// Custom filename (inside `--output`) or path for the `.zip` archive (implies `--zip`).
    #[arg(long = "zip-name", value_name = "FILE")]
    pub zip_name: Option<PathBuf>,

    /// Export `--output` into a ready-to-run Astro 5 + Sveltia CMS project in `<ASTRO_DIR>`
    /// (shared Header/Footer/Layout, timed NoticeBanner, Markdown blog collection, `/admin/`).
    #[arg(long = "export-astro", value_name = "ASTRO_DIR")]
    pub export_astro: Option<PathBuf>,

    /// Optional site-relative blog/news listing page to automatically extract into Markdown posts
    /// when using `--export-astro` (e.g. `/novita-arredo-bagno-a-bologna.html` or `/blog/`).
    #[arg(long = "astro-blog", value_name = "BLOG_PATH")]
    pub astro_blog: Option<String>,

    /// Start a local static preview web server for `--output` instead of crawling.
    #[arg(long, default_value_t = false)]
    pub serve: bool,

    /// Port used by the local preview web server when `--serve` is enabled.
    #[arg(long, default_value_t = 8080)]
    pub port: u16,

    /// Optional sitemap.xml URL used to seed the crawl queue.
    #[arg(short, long)]
    pub sitemap: Option<String>,

    /// Additional same-site page URL or path to fetch (e.g. `/grazie.html` for orphan thank-you pages).
    /// Can be repeated. Usable during a crawl or standalone on an existing `--output` directory.
    #[arg(long = "add-url", value_name = "URL_OR_PATH")]
    pub extra_urls: Vec<String>,

    /// Local output directory where the static site will be written.
    #[arg(short, long, default_value = "./dist")]
    pub output: PathBuf,

    /// Maximum number of concurrent HTTP requests.
    #[arg(short, long, default_value_t = 4)]
    pub concurrency: usize,

    /// Regex pattern(s) for URLs to exclude (matched against path and query). Can be repeated.
    #[arg(short, long = "exclude")]
    pub excludes: Vec<String>,

    /// Disable the built-in Joomla exclusion preset (/administrator/, /component/, tmpl=component, etc.).
    #[arg(long, default_value_t = false)]
    pub no_default_excludes: bool,

    /// How server-side page extensions (`.php`, `.asp`, `.aspx`, `.jsp`) are mapped to local files
    /// (`preserve`, `html`, or `dir`; default: `preserve` for `joomla2static`).
    #[arg(long = "dynamic-pages", value_enum)]
    pub dynamic_pages: Option<DynamicPageMapping>,

    /// Link rewriting style for HTML and CSS outputs (defaults to root-relative; in --fix-redirects
    /// mode defaults to the link_mode recorded in migration-report.json).
    #[arg(long, value_enum)]
    pub link_mode: Option<LinkMode>,

    /// Per-request HTTP timeout in seconds.
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,

    /// Custom User-Agent header sent with HTTP requests.
    #[arg(long, default_value = concat!("joomla2static/", env!("CARGO_PKG_VERSION")))]
    pub user_agent: String,

    /// Optional polite delay in milliseconds between HTTP requests.
    #[arg(long, default_value_t = 0)]
    pub delay_ms: u64,

    /// Optional maximum number of HTML pages to crawl (useful for testing).
    #[arg(long)]
    pub max_pages: Option<usize>,

    /// Path where the JSON migration report will be written (default: `<output>/migration-report.json`).
    #[arg(long)]
    pub report: Option<PathBuf>,

    /// Disable writing the JSON migration report file.
    #[arg(long, default_value_t = false)]
    pub no_report: bool,

    /// Disable the interactive terminal progress bar.
    #[arg(long, default_value_t = false)]
    pub no_progress: bool,

    /// Enable verbose debug logging.
    #[arg(short, long, default_value_t = false)]
    pub verbose: bool,
}

/// Validated runtime configuration derived from CLI arguments.
#[derive(Debug, Clone)]
pub struct Config {
    pub tool_name: String,
    pub profile: SiteProfile,
    pub dynamic_page_mapping: DynamicPageMapping,
    pub start_url: Url,
    pub sitemap_url: Option<Url>,
    pub extra_urls: Vec<Url>,
    pub output_dir: PathBuf,
    pub concurrency: usize,
    pub exclude_patterns: Vec<Regex>,
    pub link_mode: LinkMode,
    pub timeout: Duration,
    pub user_agent: String,
    pub delay: Duration,
    pub max_pages: Option<usize>,
    pub report_path: Option<PathBuf>,
    pub show_progress: bool,
    pub create_redirect_stubs: bool,
}

impl Config {
    /// Parses and validates an HTTP(S) URL string.
    pub fn parse_http_url(raw: &str) -> AppResult<Url> {
        let parsed = Url::parse(raw).map_err(|source| AppError::InvalidUrl {
            input: raw.to_string(),
            source,
        })?;

        match parsed.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(AppError::UnsupportedScheme {
                    url: raw.to_string(),
                    scheme: scheme.to_string(),
                });
            }
        }

        if parsed.host_str().is_none() {
            return Err(AppError::MissingHost {
                url: raw.to_string(),
            });
        }

        Ok(parsed)
    }

    /// Resolves user-supplied `--add-url` entries (full HTTP(S) URLs or site-relative paths
    /// such as `/grazie.html`) against `base_url`.
    pub fn parse_extra_urls(base_url: &Url, raw_entries: &[String]) -> AppResult<Vec<Url>> {
        let mut resolved = Vec::with_capacity(raw_entries.len());
        for raw in raw_entries {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                Self::parse_http_url(trimmed)?
            } else {
                base_url
                    .join(trimmed)
                    .map_err(|source| AppError::InvalidUrl {
                        input: trimmed.to_string(),
                        source,
                    })?
            };
            resolved.push(url);
        }
        Ok(resolved)
    }

    /// Compiles default (if enabled) and user-provided exclusion regexes.
    pub fn compile_excludes(
        user_patterns: &[String],
        include_defaults: bool,
    ) -> AppResult<Vec<Regex>> {
        let mut compiled = Vec::new();

        if include_defaults {
            for &pattern in DEFAULT_JOOMLA_EXCLUDES {
                let re = Regex::new(pattern).map_err(|source| AppError::InvalidExcludePattern {
                    pattern: pattern.to_string(),
                    source,
                })?;
                compiled.push(re);
            }
        }

        for pattern in user_patterns {
            let re = Regex::new(pattern).map_err(|source| AppError::InvalidExcludePattern {
                pattern: pattern.clone(),
                source,
            })?;
            compiled.push(re);
        }

        Ok(compiled)
    }

    /// Builds a minimal Joomla-profile configuration for programmatic usage and integration tests.
    pub fn new(start_url: Url, output_dir: PathBuf) -> AppResult<Self> {
        let exclude_patterns = Self::compile_excludes(&[], true)?;
        let report_path = Some(output_dir.join("migration-report.json"));
        Ok(Self {
            tool_name: "joomla2static".to_string(),
            profile: SiteProfile::Joomla,
            dynamic_page_mapping: DynamicPageMapping::Preserve,
            start_url,
            sitemap_url: None,
            extra_urls: Vec::new(),
            output_dir,
            concurrency: 4,
            exclude_patterns,
            link_mode: LinkMode::RootRelative,
            timeout: Duration::from_secs(30),
            user_agent: concat!("joomla2static/", env!("CARGO_PKG_VERSION")).to_string(),
            delay: Duration::from_millis(0),
            max_pages: None,
            report_path,
            show_progress: false,
            create_redirect_stubs: true,
        })
    }

    /// Builds a minimal CMS-agnostic (`site2static`) configuration for programmatic usage and tests.
    pub fn new_generic(start_url: Url, output_dir: PathBuf) -> AppResult<Self> {
        let report_path = Some(output_dir.join("migration-report.json"));
        Ok(Self {
            tool_name: "site2static".to_string(),
            profile: SiteProfile::Generic,
            dynamic_page_mapping: DynamicPageMapping::Html,
            start_url,
            sitemap_url: None,
            extra_urls: Vec::new(),
            output_dir,
            concurrency: 4,
            exclude_patterns: Vec::new(),
            link_mode: LinkMode::RootRelative,
            timeout: Duration::from_secs(30),
            user_agent: concat!("site2static/", env!("CARGO_PKG_VERSION")).to_string(),
            delay: Duration::from_millis(0),
            max_pages: None,
            report_path,
            show_progress: false,
            create_redirect_stubs: true,
        })
    }
}

impl TryFrom<CliArgs> for Config {
    type Error = AppError;

    fn try_from(args: CliArgs) -> AppResult<Self> {
        if args.concurrency == 0 {
            return Err(AppError::InvalidConcurrency {
                value: args.concurrency,
            });
        }

        let raw_url = args.url.as_deref().ok_or(AppError::MissingUrl)?;
        let start_url = Self::parse_http_url(raw_url)?;
        let sitemap_url = match args.sitemap.as_deref() {
            Some(raw) => Some(Self::parse_http_url(raw)?),
            None => None,
        };
        let extra_urls = Self::parse_extra_urls(&start_url, &args.extra_urls)?;

        let exclude_patterns =
            Self::compile_excludes(&args.excludes, !args.no_default_excludes)?;

        let report_path = if args.no_report {
            None
        } else {
            Some(
                args.report
                    .unwrap_or_else(|| args.output.join("migration-report.json")),
            )
        };

        Ok(Self {
            tool_name: "joomla2static".to_string(),
            profile: SiteProfile::Joomla,
            dynamic_page_mapping: args.dynamic_pages.unwrap_or(DynamicPageMapping::Preserve),
            start_url,
            sitemap_url,
            extra_urls,
            output_dir: args.output,
            concurrency: args.concurrency,
            exclude_patterns,
            link_mode: args.link_mode.unwrap_or(LinkMode::RootRelative),
            timeout: Duration::from_secs(args.timeout.max(1)),
            user_agent: args.user_agent,
            delay: Duration::from_millis(args.delay_ms),
            max_pages: args.max_pages,
            report_path,
            show_progress: !args.no_progress,
            create_redirect_stubs: !args.no_redirect_stubs,
        })
    }
}

/// CLI arguments for the CMS-agnostic vanilla binary `site2static`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "site2static",
    version,
    about = "Crawl any website and rebuild it locally as a pure static site (CMS-agnostic)"
)]
pub struct SiteCliArgs {
    /// Starting URL of the website to mirror (e.g. https://example.com).
    #[arg(short, long, required_unless_present_any = ["serve", "render_report", "check", "fix_redirects", "convert_links", "replace_forms", "extra_urls", "inject_head", "inject_body_start", "inject_body_end", "generate_sitemap", "sitemap_base_url", "zip", "zip_name", "export_astro"])]
    pub url: Option<String>,

    /// Convert an existing migration-report.json file into a human-readable HTML report and exit.
    #[arg(long, value_name = "JSON_PATH")]
    pub render_report: Option<PathBuf>,

    /// Verify local links and assets inside `--output` for broken references (404s).
    #[arg(long, default_value_t = false)]
    pub check: bool,

    /// Rewrite internal redirected HTML links and generate redirect stubs in `--output`
    /// using `migration-report.json` (can be combined with `--check`).
    #[arg(long, default_value_t = false)]
    pub fix_redirects: bool,

    /// Disable generating HTML redirect stub files at old redirected paths (still rewrites internal links).
    #[arg(long, default_value_t = false)]
    pub no_redirect_stubs: bool,

    /// Convert all local HTML and CSS links in `--output` offline to `--link-mode`
    /// (default: `root-relative`, e.g. `../contatti/index.html` -> `/contatti/`).
    #[arg(long, default_value_t = false)]
    pub convert_links: bool,

    /// Extract HTML `<form>` elements in `--output`, recreate them via the ECF REST API,
    /// and replace them with the ECF embed snippet.
    #[arg(long, default_value_t = false)]
    pub replace_forms: bool,

    /// Base URL of the ECF REST API used by `--replace-forms`.
    #[arg(long, default_value = "https://ecf.edysma.com")]
    pub forms_api_url: String,

    /// Bearer API key for the ECF REST API (falls back to the `ECF_API_KEY` environment variable).
    #[arg(long)]
    pub forms_api_key: Option<String>,

    /// Status for newly created ECF forms (`active` or `draft`; default: `active`).
    #[arg(long, value_enum, default_value_t = EcfFormStatus::Active)]
    pub forms_status: EcfFormStatus,

    /// Disable automatic extraction of site CSS colors/fonts for ECF form styling.
    #[arg(long, default_value_t = false)]
    pub no_auto_style: bool,

    /// Notification recipient email(s) to enable on created ECF forms. Can be repeated.
    #[arg(long = "forms-notify")]
    pub forms_notify: Vec<String>,

    /// Explicit Privacy Policy URL for `privacy_consent` fields (auto-detected if omitted).
    #[arg(long)]
    pub forms_privacy_url: Option<String>,

    /// Preview mode for `--replace-forms`: extract forms and validate without creating or modifying files.
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,

    /// Inject an HTML/JS snippet file before `</head>` on every HTML page in `--output`. Can be repeated.
    #[arg(long = "inject-head", value_name = "FILE")]
    pub inject_head: Vec<PathBuf>,

    /// Inject an HTML/JS snippet file right after `<body>` on every HTML page in `--output`. Can be repeated.
    #[arg(long = "inject-body-start", value_name = "FILE")]
    pub inject_body_start: Vec<PathBuf>,

    /// Inject an HTML/JS snippet file before `</body>` on every HTML page in `--output`. Can be repeated.
    #[arg(long = "inject-body-end", value_name = "FILE")]
    pub inject_body_end: Vec<PathBuf>,

    /// Generate (or recreate) a Google Search Console–ready `sitemap.xml` inside `--output`
    /// from all indexable HTML pages (skipping redirect stubs, `noindex`, non-canonical, and `_q_*` pages).
    #[arg(long, default_value_t = false)]
    pub generate_sitemap: bool,

    /// Public base URL for `<loc>` entries in the generated `sitemap.xml` (e.g. `https://www.example.com`).
    /// Implies `--generate-sitemap`; defaults to `--url` or `start_url` from `migration-report.json`.
    #[arg(long = "sitemap-base-url", value_name = "URL")]
    pub sitemap_base_url: Option<String>,

    /// Create a production-ready `.zip` archive inside `--output` (default: `<output>/<folder>.zip`),
    /// excluding internal reports, `forms-map.json`, and OS metadata files.
    #[arg(long, default_value_t = false)]
    pub zip: bool,

    /// Custom filename (inside `--output`) or path for the `.zip` archive (implies `--zip`).
    #[arg(long = "zip-name", value_name = "FILE")]
    pub zip_name: Option<PathBuf>,

    /// Export `--output` into a ready-to-run Astro 5 + Sveltia CMS project in `<ASTRO_DIR>`
    /// (shared Header/Footer/Layout, timed NoticeBanner, Markdown blog collection, `/admin/`).
    #[arg(long = "export-astro", value_name = "ASTRO_DIR")]
    pub export_astro: Option<PathBuf>,

    /// Optional site-relative blog/news listing page to automatically extract into Markdown posts
    /// when using `--export-astro` (e.g. `/news.html` or `/blog/`).
    #[arg(long = "astro-blog", value_name = "BLOG_PATH")]
    pub astro_blog: Option<String>,

    /// Start a local static preview web server for `--output` instead of crawling.
    #[arg(long, default_value_t = false)]
    pub serve: bool,

    /// Port used by the local preview web server when `--serve` is enabled.
    #[arg(long, default_value_t = 8080)]
    pub port: u16,

    /// Optional sitemap.xml URL used to seed the crawl queue.
    #[arg(short, long)]
    pub sitemap: Option<String>,

    /// Additional same-site page URL or path to fetch (e.g. `/grazie.html` for orphan thank-you pages).
    /// Can be repeated. Usable during a crawl or standalone on an existing `--output` directory.
    #[arg(long = "add-url", value_name = "URL_OR_PATH")]
    pub extra_urls: Vec<String>,

    /// Local output directory where the static site will be written.
    #[arg(short, long, default_value = "./dist")]
    pub output: PathBuf,

    /// Maximum number of concurrent HTTP requests.
    #[arg(short, long, default_value_t = 4)]
    pub concurrency: usize,

    /// Regex pattern(s) for URLs to exclude (matched against path and query). Can be repeated.
    #[arg(short, long = "exclude")]
    pub excludes: Vec<String>,

    /// How server-side page extensions (`.php`, `.asp`, `.aspx`, `.jsp`) are mapped to local files:
    /// `html` (`/page.php` -> `page.html`, default), `dir` (`page/index.html`), or `preserve` (`page.php/index.html`).
    #[arg(long = "dynamic-pages", value_enum, default_value_t = DynamicPageMapping::Html)]
    pub dynamic_pages: DynamicPageMapping,

    /// Link rewriting style for HTML and CSS outputs (defaults to root-relative; in --fix-redirects
    /// mode defaults to the link_mode recorded in migration-report.json).
    #[arg(long, value_enum)]
    pub link_mode: Option<LinkMode>,

    /// Per-request HTTP timeout in seconds.
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,

    /// Custom User-Agent header sent with HTTP requests.
    #[arg(long, default_value = concat!("site2static/", env!("CARGO_PKG_VERSION")))]
    pub user_agent: String,

    /// Optional polite delay in milliseconds between HTTP requests.
    #[arg(long, default_value_t = 0)]
    pub delay_ms: u64,

    /// Optional maximum number of HTML pages to crawl (useful for testing).
    #[arg(long)]
    pub max_pages: Option<usize>,

    /// Path where the JSON migration report will be written (default: `<output>/migration-report.json`).
    #[arg(long)]
    pub report: Option<PathBuf>,

    /// Disable writing the JSON migration report file.
    #[arg(long, default_value_t = false)]
    pub no_report: bool,

    /// Disable the interactive terminal progress bar.
    #[arg(long, default_value_t = false)]
    pub no_progress: bool,

    /// Enable verbose debug logging.
    #[arg(short, long, default_value_t = false)]
    pub verbose: bool,
}

impl From<SiteCliArgs> for CliArgs {
    fn from(args: SiteCliArgs) -> Self {
        Self {
            url: args.url,
            render_report: args.render_report,
            check: args.check,
            fix_redirects: args.fix_redirects,
            no_redirect_stubs: args.no_redirect_stubs,
            convert_links: args.convert_links,
            clean_joomla: false,
            replace_forms: args.replace_forms,
            forms_api_url: args.forms_api_url,
            forms_api_key: args.forms_api_key,
            forms_status: args.forms_status,
            no_auto_style: args.no_auto_style,
            forms_notify: args.forms_notify,
            forms_privacy_url: args.forms_privacy_url,
            dry_run: args.dry_run,
            inject_head: args.inject_head,
            inject_body_start: args.inject_body_start,
            inject_body_end: args.inject_body_end,
            generate_sitemap: args.generate_sitemap,
            sitemap_base_url: args.sitemap_base_url,
            zip: args.zip,
            zip_name: args.zip_name,
            export_astro: args.export_astro,
            astro_blog: args.astro_blog,
            serve: args.serve,
            port: args.port,
            sitemap: args.sitemap,
            extra_urls: args.extra_urls,
            output: args.output,
            concurrency: args.concurrency,
            excludes: args.excludes,
            no_default_excludes: true,
            dynamic_pages: Some(args.dynamic_pages),
            link_mode: args.link_mode,
            timeout: args.timeout,
            user_agent: args.user_agent,
            delay_ms: args.delay_ms,
            max_pages: args.max_pages,
            report: args.report,
            no_report: args.no_report,
            no_progress: args.no_progress,
            verbose: args.verbose,
        }
    }
}

impl TryFrom<SiteCliArgs> for Config {
    type Error = AppError;

    fn try_from(args: SiteCliArgs) -> AppResult<Self> {
        let dynamic_mapping = args.dynamic_pages;
        let mut config = Config::try_from(CliArgs::from(args))?;
        config.tool_name = "site2static".to_string();
        config.profile = SiteProfile::Generic;
        config.dynamic_page_mapping = dynamic_mapping;
        Ok(config)
    }
}
