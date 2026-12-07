//! Exports an already-crawled static site (`--output`) into a ready-to-run
//! **Astro 5 + Sveltia CMS** project (`--export-astro <DIR>`).
//!
//! Designed to preserve 100% of the original design, CSS/JS assets, ECF forms, redirect stubs,
//! and SEO URLs (`.html` or `/directory/`) while giving non-technical editors:
//! - A shared `Layout.astro` (`Header.astro`, `Footer.astro`, `NoticeBanner.astro`).
//! - Timed site-wide notices managed via `src/data/avvisi.json` (auto-expiring after `endDate`).
//! - A Markdown blog collection (`src/content/news/*.md`) with optional automatic extraction
//!   from an existing blog/news listing page (`--astro-blog <PATH>`).
//! - Pre-configured Italian **Sveltia CMS** at `/admin/` with `local_backend: true` and a
//!   standalone Vite static middleware (no HMR reload warnings).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use regex::Regex;
use serde::Serialize;
use tracing::warn;

use crate::cleaner::clean_joomla_html;
use crate::forms_api::FORMS_MAP_FILENAME;
use crate::parser::decode_html_entities;
use crate::redirects::is_redirect_stub_bytes;
use crate::reporter::{MigrationReport, html_report_path_for};

/// Configuration for [`export_astro_project`].
#[derive(Debug, Clone)]
pub struct AstroExportConfig {
    /// Source static site directory (`--output`).
    pub output_dir: PathBuf,
    /// Destination directory where the Astro + Sveltia CMS project will be created.
    pub target_dir: PathBuf,
    /// Optional site-relative path to an existing blog/news listing page to extract articles from
    /// (e.g. `/novita-arredo-bagno-a-bologna.html` or `/blog/`).
    pub blog_index: Option<String>,
    /// Optional explicit `--report` path for reading `start_url` and excluding custom reports.
    pub report_path: Option<PathBuf>,
}

/// URL build format auto-detected for the exported Astro project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstroUrlFormat {
    /// Generates `/<slug>.html` files (`build.format: 'file'`).
    File,
    /// Generates `/<slug>/index.html` directories (`build.format: 'directory'`).
    Directory,
}

/// Summary statistics returned by [`export_astro_project`].
#[derive(Debug, Clone)]
pub struct AstroExportSummary {
    pub target_dir: PathBuf,
    pub site_url: String,
    pub url_format: AstroUrlFormat,
    pub static_pages_exported: usize,
    pub news_posts_extracted: usize,
    pub redirect_stubs_copied: usize,
    pub asset_files_copied: usize,
    pub blog_route: String,
    pub git_initialized: bool,
}

#[derive(Debug, Serialize)]
struct ExportedPageData {
    slug: String,
    route_key: String,
    title: String,
    description: String,
    #[serde(rename = "extraHead")]
    extra_head: String,
    #[serde(rename = "bodyHtml")]
    body_html: String,
    #[serde(rename = "useChrome")]
    use_chrome: bool,
}

#[derive(Debug, Clone)]
struct ExtractedNewsCard {
    rel_html_path: PathBuf,
    slug: String,
    title: String,
    image: String,
    excerpt: String,
}

/// Exports `cfg.output_dir` into a complete Astro 5 + Sveltia CMS project in `cfg.target_dir`.
pub async fn export_astro_project(cfg: &AstroExportConfig) -> anyhow::Result<AstroExportSummary> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || export_astro_project_sync(&cfg))
        .await
        .context("Astro export task panicked")?
}

/// Synchronous implementation of [`export_astro_project`].
pub fn export_astro_project_sync(cfg: &AstroExportConfig) -> anyhow::Result<AstroExportSummary> {
    if !cfg.output_dir.exists() || !cfg.output_dir.is_dir() {
        bail!(
            "source directory '{}' does not exist or is not a directory",
            cfg.output_dir.display()
        );
    }

    let index_path = cfg.output_dir.join("index.html");
    if !index_path.is_file() {
        bail!(
            "source directory '{}' does not contain an index.html file",
            cfg.output_dir.display()
        );
    }

    let canon_src = fs::canonicalize(&cfg.output_dir)
        .with_context(|| format!("failed to canonicalize '{}'", cfg.output_dir.display()))?;

    // Prevent writing the Astro project inside the source directory or overwriting non-empty targets.
    if cfg.target_dir.exists() {
        let canon_dst = fs::canonicalize(&cfg.target_dir)
            .with_context(|| format!("failed to canonicalize '{}'", cfg.target_dir.display()))?;
        if canon_dst.starts_with(&canon_src) {
            bail!(
                "Astro export directory '{}' cannot be inside '--output' ('{}')",
                cfg.target_dir.display(),
                cfg.output_dir.display()
            );
        }
        let has_entries = fs::read_dir(&cfg.target_dir)
            .with_context(|| format!("failed to read '{}'", cfg.target_dir.display()))?
            .next()
            .is_some();
        if has_entries {
            bail!(
                "target directory '{}' already exists and is not empty; choose a new directory or remove it first",
                cfg.target_dir.display()
            );
        }
    } else if let Some(parent) = cfg.target_dir.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && canon_parent.starts_with(&canon_src)
    {
        bail!(
            "Astro export directory '{}' cannot be inside '--output' ('{}')",
            cfg.target_dir.display(),
            cfg.output_dir.display()
        );
    }

    let report_json_path = cfg
        .report_path
        .clone()
        .unwrap_or_else(|| cfg.output_dir.join("migration-report.json"));
    let report_html_path = html_report_path_for(&report_json_path);

    let site_url = read_site_url_from_report(&report_json_path)
        .unwrap_or_else(|| "https://example.com".to_string());

    // Build directory skeleton.
    let dst = &cfg.target_dir;
    for sub in [
        "public",
        "public/admin",
        "src/components",
        "src/content/news",
        "src/data/pages",
        "src/layouts",
        "src/pages",
    ] {
        fs::create_dir_all(dst.join(sub))
            .with_context(|| format!("failed to create '{}'", dst.join(sub).display()))?;
    }

    // Collect all files in source directory.
    let skip_report_json_rel = relative_if_inside(&canon_src, &report_json_path);
    let skip_report_html_rel = relative_if_inside(&canon_src, &report_html_path);

    let mut html_files: Vec<PathBuf> = Vec::new();
    let mut non_html_files: Vec<PathBuf> = Vec::new();
    collect_source_files(
        &canon_src,
        &canon_src,
        skip_report_json_rel.as_deref(),
        skip_report_html_rel.as_deref(),
        &mut html_files,
        &mut non_html_files,
    )?;
    html_files.sort();
    non_html_files.sort();

    // Copy static assets to public/.
    let mut asset_files_copied = 0usize;
    for rel in &non_html_files {
        let src_file = canon_src.join(rel);
        let dst_file = dst.join("public").join(rel);
        if let Some(parent) = dst_file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src_file, &dst_file).with_context(|| {
            format!(
                "failed to copy asset '{}' -> '{}'",
                src_file.display(),
                dst_file.display()
            )
        })?;
        asset_files_copied += 1;
    }

    // Separate redirect stubs from real HTML pages.
    let mut real_html_pages: Vec<PathBuf> = Vec::new();
    let mut redirect_stubs_copied = 0usize;
    for rel in &html_files {
        let bytes = fs::read(canon_src.join(rel))?;
        if is_redirect_stub_bytes(&bytes) {
            let dst_file = dst.join("public").join(rel);
            if let Some(parent) = dst_file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst_file, &bytes)?;
            redirect_stubs_copied += 1;
        } else {
            real_html_pages.push(rel.clone());
        }
    }

    // Auto-detect URL format: File (*.html) vs Directory (*/index.html).
    let url_format = detect_url_format(&real_html_pages);

    // Read and sanitize index.html to extract shared chrome (<head>, Header, Footer, logo).
    let raw_home_bytes = fs::read(&index_path)?;
    let (cleaned_home_bytes, _) = clean_joomla_html(&raw_home_bytes, "index.html")?;
    let home_html = String::from_utf8_lossy(&cleaned_home_bytes).into_owned();

    let site_title = extract_title(&home_html).unwrap_or_else(|| "Sito Statico".to_string());
    let site_description = extract_meta_description(&home_html).unwrap_or_default();
    let is_uikit = home_html.contains("uk-section") || home_html.contains("yootheme");
    let logo_url = detect_logo_url(&home_html);
    let media_folder = detect_media_folder(&canon_src);
    let public_media_folder = format!("/{media_folder}");

    let shared_head = extract_shared_head_tags(&home_html);
    let (header_html, footer_html, has_tm_page) = extract_header_and_footer(&home_html);

    // Write shared components & Layout.astro.
    fs::write(
        dst.join("src/components/Header.astro"),
        format!("---\n// Header condiviso estratto automaticamente da index.html\n---\n{header_html}\n"),
    )?;
    fs::write(
        dst.join("src/components/Footer.astro"),
        format!("---\n// Footer condiviso estratto automaticamente da index.html\n---\n{footer_html}\n"),
    )?;
    fs::write(
        dst.join("src/data/avvisi.json"),
        render_default_avvisi_json(),
    )?;
    fs::write(
        dst.join("src/components/NoticeBanner.astro"),
        render_notice_banner_astro(is_uikit),
    )?;
    fs::write(
        dst.join("src/layouts/Layout.astro"),
        render_layout_astro(&site_description, &shared_head, has_tm_page),
    )?;
    fs::write(dst.join("src/content.config.ts"), render_content_config_ts())?;

    // Optional automatic blog extraction (--astro-blog).
    let mut extracted_news_paths: HashSet<PathBuf> = HashSet::new();
    let mut blog_index_rel: Option<PathBuf> = None;
    let mut blog_title = "News & Articoli".to_string();
    let mut news_posts_extracted = 0usize;

    if let Some(ref raw_blog) = cfg.blog_index {
        let resolved_blog = resolve_blog_index_file(&canon_src, raw_blog).with_context(|| {
            format!(
                "could not find --astro-blog page '{raw_blog}' inside '{}'",
                cfg.output_dir.display()
            )
        })?;
        let blog_bytes = fs::read(canon_src.join(&resolved_blog))?;
        let (cleaned_blog, _) =
            clean_joomla_html(&blog_bytes, &resolved_blog.display().to_string())?;
        let blog_html = String::from_utf8_lossy(&cleaned_blog);
        if let Some(h1) = extract_h1(&blog_html).or_else(|| extract_title(&blog_html)) {
            blog_title = h1;
        }

        let real_set: HashSet<PathBuf> = real_html_pages.iter().cloned().collect();
        let cards = extract_blog_cards(&blog_html, &resolved_blog, &real_set);
        blog_index_rel = Some(resolved_blog);

        for (idx, card) in cards.iter().enumerate() {
            let art_full = canon_src.join(&card.rel_html_path);
            let Ok(art_bytes) = fs::read(&art_full) else {
                continue;
            };
            let (cleaned_art, _) =
                clean_joomla_html(&art_bytes, &card.rel_html_path.display().to_string())?;
            let art_html = String::from_utf8_lossy(&cleaned_art);

            let seo_title = extract_title(&art_html).unwrap_or_else(|| card.title.clone());
            let description =
                extract_meta_description(&art_html).unwrap_or_else(|| card.excerpt.clone());
            let body_inner = extract_article_body_html(&art_html);
            let body_md = html_to_markdown(&body_inner);
            let final_body = if body_md.is_empty() {
                card.excerpt.clone()
            } else {
                body_md
            };

            let date_str = synthetic_descending_date(idx);
            let md = render_news_markdown(
                &card.title,
                &seo_title,
                &description,
                &date_str,
                &card.image,
                &card.excerpt,
                &final_body,
            );
            let file_name = format!("{}.md", sanitize_filename_slug(&card.slug));
            fs::write(dst.join("src/content/news").join(file_name), md)?;
            extracted_news_paths.insert(card.rel_html_path.clone());
            news_posts_extracted += 1;
        }
    }

    // If no articles were extracted, seed a single unpublished draft so Astro content collections
    // and Sveltia CMS work out of the box without exposing dummy content on the live site.
    if news_posts_extracted == 0 {
        fs::write(
            dst.join("src/content/news/bozza-esempio.md"),
            render_draft_sample_markdown(&logo_url),
        )?;
    }

    // Export all remaining fixed catalog/institutional pages into src/data/pages/*.json.
    let shared_head_urls = extract_head_resource_urls(&shared_head);
    let mut used_page_keys: BTreeSet<String> = BTreeSet::new();
    let mut static_pages_exported = 0usize;
    let mut home_exported = false;

    for rel in &real_html_pages {
        if extracted_news_paths.contains(rel) {
            continue;
        }
        if blog_index_rel.as_ref().is_some_and(|b| b == rel) {
            continue;
        }

        let raw_bytes = fs::read(canon_src.join(rel))?;
        let (cleaned_bytes, _) = clean_joomla_html(&raw_bytes, &rel.display().to_string())?;
        let html = String::from_utf8_lossy(&cleaned_bytes);

        let title = extract_title(&html).unwrap_or_else(|| site_title.clone());
        let description = extract_meta_description(&html).unwrap_or_default();
        let extra_head = extract_page_extra_head(&html, &shared_head_urls);
        let (body_html, use_chrome) = extract_main_body_html(&html, !header_html.is_empty());

        let is_home = rel == Path::new("index.html");
        let route_slug = rel_path_to_astro_slug(rel, url_format);
        let route_key = if is_home {
            "index".to_string()
        } else {
            let mut key = route_slug.replace('/', "__");
            if key.is_empty() {
                key = "page".to_string();
            }
            let base = key.clone();
            let mut n = 2usize;
            while !used_page_keys.insert(key.clone()) {
                key = format!("{base}_{n}");
                n += 1;
            }
            key
        };

        let page_data = ExportedPageData {
            slug: route_slug,
            route_key: route_key.clone(),
            title,
            description,
            extra_head,
            body_html,
            use_chrome,
        };

        let json_path = dst.join("src/data/pages").join(format!("{route_key}.json"));
        fs::write(&json_path, serde_json::to_string_pretty(&page_data)?)?;

        if is_home {
            home_exported = true;
        }
        static_pages_exported += 1;
    }

    if !home_exported {
        bail!("failed to export index.html into Astro project");
    }

    // Determine blog route and Astro page path.
    let (blog_route, blog_astro_file) = match &blog_index_rel {
        Some(rel) => {
            let slug = rel_path_to_astro_slug(rel, url_format);
            let route = match url_format {
                AstroUrlFormat::File => format!("/{slug}.html"),
                AstroUrlFormat::Directory => format!("/{slug}/"),
            };
            let astro_file = format!("src/pages/{slug}.astro");
            (route, astro_file)
        }
        None => {
            let route = match url_format {
                AstroUrlFormat::File => "/news.html".to_string(),
                AstroUrlFormat::Directory => "/news/".to_string(),
            };
            (route, "src/pages/news.astro".to_string())
        }
    };

    // Write Astro pages: index.astro, blog index, and [...slug].astro.
    fs::write(dst.join("src/pages/index.astro"), render_index_astro())?;

    let blog_page_path = dst.join(&blog_astro_file);
    if let Some(parent) = blog_page_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(
        &blog_page_path,
        render_blog_index_astro(&blog_title, &site_title, url_format, is_uikit),
    )?;

    fs::write(
        dst.join("src/pages/[...slug].astro"),
        render_catchall_slug_astro(&blog_route, url_format, is_uikit),
    )?;

    // Write Astro & Sveltia CMS config files.
    let project_name = derive_project_slug(dst);
    fs::write(
        dst.join("package.json"),
        render_package_json(&project_name),
    )?;
    fs::write(
        dst.join("astro.config.mjs"),
        render_astro_config_mjs(&site_url, url_format),
    )?;
    fs::write(
        dst.join(".gitignore"),
        "node_modules/\ndist/\n.astro/\n.DS_Store\n",
    )?;
    fs::write(
        dst.join("public/admin/index.html"),
        render_sveltia_index_html(&site_title, &logo_url),
    )?;
    fs::write(
        dst.join("public/admin/config.yml"),
        render_sveltia_config_yml(
            &project_name,
            &site_url,
            &logo_url,
            &media_folder,
            &public_media_folder,
        ),
    )?;
    fs::write(
        dst.join("README.md"),
        render_project_readme(
            &site_title,
            &project_name,
            &blog_route,
            static_pages_exported,
            news_posts_extracted,
        ),
    )?;

    // Initialize local .git repository so Sveltia CMS "Work with Local Repository" works immediately.
    let git_initialized = init_local_git_repo(dst);

    Ok(AstroExportSummary {
        target_dir: dst.clone(),
        site_url,
        url_format,
        static_pages_exported,
        news_posts_extracted,
        redirect_stubs_copied,
        asset_files_copied,
        blog_route,
        git_initialized,
    })
}

/// Prints a concise Italian terminal summary for `--export-astro`.
pub fn print_astro_export_summary(summary: &AstroExportSummary) {
    let format_label = match summary.url_format {
        AstroUrlFormat::File => "file (/*.html)",
        AstroUrlFormat::Directory => "directory (/pagina/)",
    };

    println!("\n=== Esportazione Progetto Astro + Sveltia CMS ===");
    println!("Cartella progetto:   {}", summary.target_dir.display());
    println!("URL sito:            {}", summary.site_url);
    println!("Formato URL:         {format_label}");
    println!("Pagine statiche:     {}", summary.static_pages_exported);
    println!(
        "Articoli blog (.md): {} (indice: {})",
        summary.news_posts_extracted, summary.blog_route
    );
    println!("Stub redirect:       {}", summary.redirect_stubs_copied);
    println!("Asset copiati:       {}", summary.asset_files_copied);
    println!(
        "Repository Git:      {}",
        if summary.git_initialized {
            "inizializzato (pronto per Sveltia in locale)"
        } else {
            "non inizializzato (esegui `git init` prima di usare Sveltia in locale)"
        }
    );
    println!("\nProssimi passi:");
    println!("  cd {}", summary.target_dir.display());
    println!("  npm install");
    println!("  npm run dev");
    println!("  -> Sito:  http://localhost:4321/");
    println!("  -> CMS:   http://localhost:4321/admin/  (apri in Chrome/Edge/Brave)");
}

fn init_local_git_repo(dir: &Path) -> bool {
    if dir.join(".git").exists() {
        return true;
    }
    match Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(dir)
        .output()
    {
        Ok(out) if out.status.success() => true,
        Ok(_) => Command::new("git")
            .arg("init")
            .current_dir(dir)
            .output()
            .is_ok_and(|o| o.status.success()),
        Err(err) => {
            warn!(error = %err, "git not available while initializing Astro project");
            false
        }
    }
}

fn read_site_url_from_report(report_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(report_path).ok()?;
    let report: MigrationReport = serde_json::from_str(&raw).ok()?;
    let trimmed = report.start_url.trim().trim_end_matches('/').to_string();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed)
    } else {
        None
    }
}

fn detect_url_format(real_html_pages: &[PathBuf]) -> AstroUrlFormat {
    let mut html_file_count = 0usize;
    let mut dir_index_count = 0usize;

    for rel in real_html_pages {
        if rel == Path::new("index.html") {
            continue;
        }
        let is_nested_index = rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("index.html"))
            && rel.parent().is_some_and(|p| !p.as_os_str().is_empty());

        if is_nested_index {
            dir_index_count += 1;
        } else {
            html_file_count += 1;
        }
    }

    if dir_index_count > html_file_count {
        AstroUrlFormat::Directory
    } else {
        AstroUrlFormat::File
    }
}

fn rel_path_to_astro_slug(rel: &Path, format: AstroUrlFormat) -> String {
    let norm = normalize_rel_path(rel);
    if norm == "index.html" {
        return String::new();
    }
    if let Some(stripped) = norm.strip_suffix("/index.html") {
        return stripped.to_string();
    }
    if let Some(stripped) = norm
        .strip_suffix(".html")
        .or_else(|| norm.strip_suffix(".htm"))
    {
        return stripped.to_string();
    }
    match format {
        AstroUrlFormat::File | AstroUrlFormat::Directory => norm,
    }
}

fn resolve_blog_index_file(canon_src: &Path, raw: &str) -> anyhow::Result<PathBuf> {
    let cleaned = raw
        .trim()
        .trim_start_matches('/')
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');

    if cleaned.is_empty() {
        bail!("blog index path cannot be empty");
    }

    let candidates = [
        PathBuf::from(cleaned),
        PathBuf::from(format!("{cleaned}.html")),
        PathBuf::from(cleaned).join("index.html"),
    ];

    for cand in candidates {
        let full = canon_src.join(&cand);
        if full.is_file() {
            return Ok(cand);
        }
    }

    bail!("no matching HTML file found for '{raw}'")
}

fn extract_blog_cards(
    blog_html: &str,
    blog_rel: &Path,
    real_pages: &HashSet<PathBuf>,
) -> Vec<ExtractedNewsCard> {
    let mut cards = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    // Limit scan to the main body (skip header/nav/footer links).
    let (body_html, _) = extract_main_body_html(blog_html, true);

    // Strategy 1: YOOtheme Pro card grid (`uk-card`).
    let card_split: Vec<&str> = body_html.split("uk-card").collect();
    if card_split.len() > 2 {
        let href_re = Regex::new(r#"(?i)<h[2-5][^>]*>[\s\S]*?<a[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#).unwrap();
        let any_a_re = Regex::new(r#"(?i)<a[^>]*href="([^"]+)"[^>]*>"#).unwrap();
        let img_re = Regex::new(r#"(?i)<img[^>]*src="([^"]+)"[^>]*>"#).unwrap();
        let p_re = Regex::new(r#"(?i)<p[^>]*>([\s\S]*?)</p>"#).unwrap();

        for chunk in card_split.iter().skip(1) {
            let block = &chunk[..chunk.len().min(3500)];
            let (raw_href, raw_title) = if let Some(caps) = href_re.captures(block) {
                (
                    caps[1].to_string(),
                    strip_tags(&caps[2]).trim().to_string(),
                )
            } else if let Some(caps) = any_a_re.captures(block) {
                (caps[1].to_string(), String::new())
            } else {
                continue;
            };

            let Some(target_rel) = resolve_internal_page_link(&raw_href, blog_rel, real_pages)
            else {
                continue;
            };
            if target_rel == *blog_rel || target_rel == Path::new("index.html") {
                continue;
            }
            if !seen.insert(target_rel.clone()) {
                continue;
            }

            let image = img_re
                .captures(block)
                .map(|c| decode_html_entities(&c[1]))
                .unwrap_or_else(|| "/images/contenuti/watermark-mira.png".to_string());
            let excerpt = p_re
                .captures(block)
                .map(|c| collapse_ws(&strip_tags(&c[1])))
                .unwrap_or_default();
            let slug = rel_path_to_astro_slug(&target_rel, AstroUrlFormat::File);
            let title = if raw_title.is_empty() {
                slug.replace(['-', '_'], " ")
            } else {
                collapse_ws(&raw_title)
            };

            cards.push(ExtractedNewsCard {
                rel_html_path: target_rel,
                slug,
                title,
                image,
                excerpt,
            });
        }
    }

    // Strategy 2: Generic <article> or heading-link list fallback.
    if cards.is_empty() {
        let heading_a_re =
            Regex::new(r#"(?i)<h[2-4][^>]*>[\s\S]*?<a[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#)
                .unwrap();
        for caps in heading_a_re.captures_iter(&body_html) {
            let raw_href = &caps[1];
            let Some(target_rel) = resolve_internal_page_link(raw_href, blog_rel, real_pages)
            else {
                continue;
            };
            if target_rel == *blog_rel || target_rel == Path::new("index.html") {
                continue;
            }
            if !seen.insert(target_rel.clone()) {
                continue;
            }
            let title = collapse_ws(&strip_tags(&caps[2]));
            let slug = rel_path_to_astro_slug(&target_rel, AstroUrlFormat::File);
            cards.push(ExtractedNewsCard {
                rel_html_path: target_rel,
                slug,
                title,
                image: String::new(),
                excerpt: String::new(),
            });
        }
    }

    cards
}

fn resolve_internal_page_link(
    raw_href: &str,
    from_doc: &Path,
    real_pages: &HashSet<PathBuf>,
) -> Option<PathBuf> {
    let decoded = decode_html_entities(raw_href);
    let trimmed = decoded.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with("tel:")
        || trimmed.starts_with("javascript:")
    {
        return None;
    }

    let path_only = trimmed.split(['?', '#']).next().unwrap_or("");
    let cleaned = if let Some(abs) = path_only.strip_prefix('/') {
        PathBuf::from(abs)
    } else {
        from_doc.parent().unwrap_or(Path::new("")).join(path_only)
    };

    let norm = normalize_rel_path(&cleaned);
    let norm_trimmed = norm.trim_end_matches('/');

    [
        PathBuf::from(norm_trimmed),
        PathBuf::from(format!("{norm_trimmed}.html")),
        PathBuf::from(norm_trimmed).join("index.html"),
    ]
    .into_iter()
    .find(|cand| real_pages.contains(cand))
}

fn extract_shared_head_tags(html: &str) -> String {
    let Some(head_inner) = extract_tag_inner(html, "head") else {
        return String::new();
    };

    let mut kept = Vec::new();
    let tag_re = Regex::new(
        r#"(?is)<link\b[^>]*>|<script\b[^>]*src="[^"]+"[^>]*>\s*</script>|<script\b[^>]*>[\s\S]*?</script>"#,
    )
    .unwrap();

    for m in tag_re.find_iter(&head_inner) {
        let tag = m.as_str().trim();
        let lower = tag.to_ascii_lowercase();

        // Skip page-specific SEO/canonical/alternate/JSON-LD/Joomla CSRF script options.
        if lower.contains("application/ld+json")
            || lower.contains("joomla-script-options")
            || lower.contains("rel=\"canonical\"")
            || lower.contains("rel='canonical'")
            || lower.contains("rel=\"alternate\"")
            || lower.contains("rel='alternate'")
            || lower.contains("keepalive")
            || lower.contains("4seo_")
            || lower.contains("ecf.edysma.com")
        {
            continue;
        }

        // Convert <script to <script is:inline so Astro preserves global scripts verbatim.
        if lower.starts_with("<script") && !lower.contains("is:inline") {
            let rewritten = format!("<script is:inline{}", &tag[7..]);
            kept.push(rewritten);
        } else {
            kept.push(tag.to_string());
        }
    }

    kept.join("\n    ")
}

fn extract_head_resource_urls(shared_head: &str) -> HashSet<String> {
    let attr_re = Regex::new(r#"(?i)(?:href|src)="([^"]+)""#).unwrap();
    attr_re
        .captures_iter(shared_head)
        .map(|c| c[1].to_string())
        .collect()
}

fn extract_page_extra_head(html: &str, shared_urls: &HashSet<String>) -> String {
    let Some(head_inner) = extract_tag_inner(html, "head") else {
        return String::new();
    };
    let mut extras = Vec::new();

    // Preserve page-specific <style> blocks.
    let style_re = Regex::new(r#"(?is)<style\b[^>]*>[\s\S]*?</style>"#).unwrap();
    for m in style_re.find_iter(&head_inner) {
        extras.push(m.as_str().to_string());
    }

    // Preserve page-specific stylesheets not already loaded in Layout.astro.
    let link_re = Regex::new(r#"(?is)<link\b[^>]*rel="stylesheet"[^>]*>"#).unwrap();
    let href_re = Regex::new(r#"(?i)href="([^"]+)""#).unwrap();
    for m in link_re.find_iter(&head_inner) {
        if let Some(href) = href_re.captures(m.as_str()).map(|c| c[1].to_string())
            && !shared_urls.contains(&href)
        {
            extras.push(m.as_str().to_string());
        }
    }

    // Preserve ECF embed script if present anywhere in the page.
    if html.contains("https://ecf.edysma.com/embed.js") {
        extras.push(r#"<script src="https://ecf.edysma.com/embed.js" async></script>"#.to_string());
    }

    extras.join("\n")
}

fn extract_header_and_footer(home_html: &str) -> (String, String, bool) {
    let Some(body_inner) = extract_tag_inner(home_html, "body") else {
        return (String::new(), String::new(), false);
    };

    let has_tm_page = body_inner.contains("class=\"tm-page\"") || body_inner.contains("class='tm-page'");

    // Header: from first <header (or <div class="tm-header) through last </header>.
    let header_html = if let Some(h_end_rel) = body_inner.rfind("</header>") {
        let h_end = h_end_rel + "</header>".len();
        let h_start = body_inner[..h_end]
            .find("<header")
            .unwrap_or(0);
        body_inner[h_start..h_end].trim().to_string()
    } else {
        String::new()
    };

    // Footer: prefer YOOtheme `<!-- Builder #footer -->`, fallback to last `<footer`.
    let footer_html = if let Some(f_start) = body_inner.find("<!-- Builder #footer -->") {
        let tail = &body_inner[f_start..];
        // Strip the outer closing `</div>` of `.tm-page` if present right before </body>.
        let trimmed = tail.trim_end();
        if has_tm_page && let Some(without_tm_close) = trimmed.strip_suffix("</div>") {
            without_tm_close.trim().to_string()
        } else {
            trimmed.to_string()
        }
    } else if let Some(f_start) = body_inner.rfind("<footer") {
        let tail = &body_inner[f_start..];
        let trimmed = tail.trim_end();
        if let Some(f_end) = trimmed.rfind("</footer>") {
            trimmed[..f_end + "</footer>".len()].trim().to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        String::new()
    };

    (header_html, footer_html, has_tm_page)
}

fn extract_main_body_html(html: &str, expect_chrome: bool) -> (String, bool) {
    let Some(body_inner) = extract_tag_inner(html, "body") else {
        return (html.to_string(), false);
    };

    if !expect_chrome {
        return (body_inner.trim().to_string(), false);
    }

    let Some(h_end_rel) = body_inner.rfind("</header>") else {
        return (body_inner.trim().to_string(), false);
    };
    let start = h_end_rel + "</header>".len();

    let end = body_inner[start..]
        .find("<!-- Builder #footer -->")
        .map(|i| start + i)
        .or_else(|| body_inner[start..].rfind("<footer").map(|i| start + i));

    let Some(end) = end else {
        return (body_inner.trim().to_string(), false);
    };

    let mut middle = body_inner[start..end].trim().to_string();
    // Remove ECF embed.js from body if we already hoisted it to extraHead to avoid duplicates.
    let ecf_script_re =
        Regex::new(r#"(?i)<script[^>]*src="https://ecf\.edysma\.com/embed\.js"[^>]*>\s*</script>"#)
            .unwrap();
    middle = ecf_script_re.replace_all(&middle, "").into_owned();

    (middle, true)
}

fn extract_article_body_html(art_html: &str) -> String {
    let (main_body, _) = extract_main_body_html(art_html, true);

    // YOOtheme article layout typically wraps prose in `<div class="uk-panel uk-margin">...`
    // right after the hero `</picture>` or `<h1>`.
    let panel_re =
        Regex::new(r#"(?is)<div class="uk-panel uk-margin"[^>]*>([\s\S]*?)</div>\s*</div>\s*</div>"#)
            .unwrap();
    if let Some(caps) = panel_re.captures(&main_body) {
        return caps[1].to_string();
    }

    // Fallback: collect all <p> elements inside main body.
    let p_re = Regex::new(r#"(?is)<p\b[^>]*>[\s\S]*?</p>"#).unwrap();
    let paragraphs: Vec<&str> = p_re
        .find_iter(&main_body)
        .map(|m| m.as_str())
        .filter(|p| !p.contains("LEGGI TUTTO"))
        .collect();
    paragraphs.join("\n")
}

fn html_to_markdown(html: &str) -> String {
    let mut s = html.to_string();

    // Unwrap YOOtheme "LEGGI TUTTO" toggles.
    let leggi_re = Regex::new(r#"(?is)<p[^>]*>\s*<button[^>]*>LEGGI TUTTO</button>\s*</p>"#).unwrap();
    s = leggi_re.replace_all(&s, "\n").into_owned();
    let div_open_re = Regex::new(r#"(?i)<div[^>]*>"#).unwrap();
    s = div_open_re.replace_all(&s, "\n").into_owned();
    s = s.replace("</div>", "\n");

    let h2_re = Regex::new(r#"(?is)<h2[^>]*>([\s\S]*?)</h2>"#).unwrap();
    s = h2_re
        .replace_all(&s, |c: &regex::Captures<'_>| {
            format!("\n## {}\n\n", collapse_ws(&strip_tags(&c[1])))
        })
        .into_owned();

    let h3_re = Regex::new(r#"(?is)<h3[^>]*>([\s\S]*?)</h3>"#).unwrap();
    s = h3_re
        .replace_all(&s, |c: &regex::Captures<'_>| {
            format!("\n### {}\n\n", collapse_ws(&strip_tags(&c[1])))
        })
        .into_owned();

    let a_re = Regex::new(r#"(?is)<a[^>]*href="([^"]+)"[^>]*>([\s\S]*?)</a>"#).unwrap();
    s = a_re
        .replace_all(&s, |c: &regex::Captures<'_>| {
            let text = collapse_ws(&strip_tags(&c[2]));
            if text.is_empty() {
                String::new()
            } else {
                format!("[{text}]({})", &c[1])
            }
        })
        .into_owned();

    let strong_re = Regex::new(r#"(?is)<(?:strong|b)(?:\s[^>]*)?>([\s\S]*?)</(?:strong|b)>"#).unwrap();
    s = strong_re
        .replace_all(&s, |c: &regex::Captures<'_>| {
            let inner = c[1].trim();
            if inner.is_empty() {
                String::new()
            } else {
                format!("**{inner}** ")
            }
        })
        .into_owned();

    let em_re = Regex::new(r#"(?is)<(?:em|i)(?:\s[^>]*)?>([\s\S]*?)</(?:em|i)>"#).unwrap();
    s = em_re
        .replace_all(&s, |c: &regex::Captures<'_>| {
            let inner = c[1].trim();
            if inner.is_empty() {
                String::new()
            } else {
                format!("*{inner}* ")
            }
        })
        .into_owned();

    let li_re = Regex::new(r#"(?is)<li[^>]*>([\s\S]*?)</li>"#).unwrap();
    s = li_re
        .replace_all(&s, |c: &regex::Captures<'_>| {
            format!("- {}\n", collapse_ws(&strip_tags(&c[1])))
        })
        .into_owned();

    let br_re = Regex::new(r#"(?i)<br\s*/?>"#).unwrap();
    s = br_re.replace_all(&s, "  \n").into_owned();

    let p_re = Regex::new(r#"(?is)<p[^>]*>([\s\S]*?)</p>"#).unwrap();
    s = p_re
        .replace_all(&s, |c: &regex::Captures<'_>| format!("{}\n\n", c[1].trim()))
        .into_owned();

    s = strip_tags(&s);
    s = decode_html_entities(&s);

    // Clean punctuation spacing created after bold/italic normalization.
    let punct_re = Regex::new(r#"\*\* ([,.;:!?])"#).unwrap();
    s = punct_re.replace_all(&s, "**$1").into_owned();
    let multi_space = Regex::new(r#"[ \t]{2,}"#).unwrap();
    s = multi_space.replace_all(&s, " ").into_owned();
    let multi_nl = Regex::new(r#"\n{3,}"#).unwrap();
    s = multi_nl.replace_all(&s.replace("\r\n", "\n"), "\n\n").into_owned();

    s.trim().to_string()
}

fn extract_tag_inner(html: &str, tag: &str) -> Option<String> {
    let open_re = Regex::new(&format!(r#"(?i)<{tag}\b[^>]*>"#)).ok()?;
    let open = open_re.find(html)?;
    let close_pat = format!("</{tag}>");
    let lower = html.to_ascii_lowercase();
    let close_idx = lower[open.end()..].rfind(&close_pat)? + open.end();
    Some(html[open.end()..close_idx].to_string())
}

fn extract_title(html: &str) -> Option<String> {
    let re = Regex::new(r#"(?is)<title[^>]*>([\s\S]*?)</title>"#).ok()?;
    let caps = re.captures(html)?;
    let t = collapse_ws(&decode_html_entities(&caps[1]));
    if t.is_empty() { None } else { Some(t) }
}

fn extract_h1(html: &str) -> Option<String> {
    let re = Regex::new(r#"(?is)<h1[^>]*>([\s\S]*?)</h1>"#).ok()?;
    let caps = re.captures(html)?;
    let t = collapse_ws(&decode_html_entities(&strip_tags(&caps[1])));
    if t.is_empty() { None } else { Some(t) }
}

fn extract_meta_description(html: &str) -> Option<String> {
    let re = Regex::new(r#"(?i)<meta\s+name="description"\s+content="([^"]*)""#).ok()?;
    let caps = re.captures(html)?;
    let d = collapse_ws(&decode_html_entities(&caps[1]));
    if d.is_empty() { None } else { Some(d) }
}

fn detect_logo_url(html: &str) -> String {
    let icon_re = Regex::new(r#"(?i)<link[^>]*rel="icon"[^>]*href="([^"]+)""#).unwrap();
    if let Some(caps) = icon_re.captures(html) {
        let href = caps[1].trim();
        if href.starts_with('/') {
            return href.to_string();
        }
    }
    "/favicon.ico".to_string()
}

fn detect_media_folder(canon_src: &Path) -> String {
    for candidate in ["images/contenuti/news", "images/news", "images/blog", "images"] {
        if canon_src.join(candidate).is_dir() {
            return candidate.to_string();
        }
    }
    "images".to_string()
}

fn strip_tags(input: &str) -> String {
    let re = Regex::new(r#"<[^>]+>"#).unwrap();
    re.replace_all(input, "").into_owned()
}

fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn synthetic_descending_date(idx: usize) -> String {
    // Stable descending dates for extracted legacy articles lacking explicit frontmatter dates.
    let base_day: i32 = 2026 * 365 + 11 * 30 + 25 - (idx as i32);
    let year = base_day / 365;
    let rem = (base_day % 365).max(1);
    let month = ((rem - 1) / 30 + 1).min(12);
    let day = ((rem - 1) % 28) + 1;
    format!("{year:04}-{month:02}-{day:02}")
}

fn sanitize_filename_slug(slug: &str) -> String {
    let mut out = String::with_capacity(slug.len());
    for ch in slug.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '/' || ch == ' ' {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "articolo".to_string()
    } else {
        trimmed
    }
}

fn derive_project_slug(target_dir: &Path) -> String {
    let raw = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sito-astro");
    sanitize_filename_slug(raw)
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    skip_report_json: Option<&Path>,
    skip_report_html: Option<&Path>,
    html_out: &mut Vec<PathBuf>,
    other_out: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    let entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory '{}'", dir.display()))?;

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            collect_source_files(
                root,
                &path,
                skip_report_json,
                skip_report_html,
                html_out,
                other_out,
            )?;
            continue;
        }
        if !ft.is_file() {
            continue;
        }

        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        // Exclude tool metadata, OS junk, and root-level generated ZIP archives.
        let is_root_file = rel.parent().is_none_or(|p| p.as_os_str().is_empty());
        if file_name == ".DS_Store"
            || file_name.starts_with("._")
            || file_name.eq_ignore_ascii_case("Thumbs.db")
            || file_name.eq_ignore_ascii_case("Desktop.ini")
            || (is_root_file
                && (file_name == "migration-report.json"
                    || file_name == "migration-report.html"
                    || file_name == FORMS_MAP_FILENAME
                    || file_name.to_ascii_lowercase().ends_with(".zip")))
            || skip_report_json.is_some_and(|s| s == rel.as_path())
            || skip_report_html.is_some_and(|s| s == rel.as_path())
        {
            continue;
        }

        let is_html = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
        if is_html {
            html_out.push(rel);
        } else {
            other_out.push(rel);
        }
    }

    Ok(())
}

fn relative_if_inside(canon_root: &Path, path: &Path) -> Option<PathBuf> {
    let canon = fs::canonicalize(path).ok()?;
    canon.strip_prefix(canon_root).ok().map(Path::to_path_buf)
}

fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn yaml_quote(s: &str) -> String {
    serde_json::to_string(&collapse_ws(s)).unwrap_or_else(|_| "\"\"".to_string())
}

fn render_news_markdown(
    title: &str,
    seo_title: &str,
    description: &str,
    date: &str,
    image: &str,
    excerpt: &str,
    body: &str,
) -> String {
    format!(
        "---\ntitle: {}\nseoTitle: {}\ndescription: {}\ndate: {}\nimage: {}\nexcerpt: {}\npublished: true\n---\n\n{}\n",
        yaml_quote(title),
        yaml_quote(seo_title),
        yaml_quote(description),
        yaml_quote(date),
        yaml_quote(image),
        yaml_quote(excerpt),
        body.trim()
    )
}

fn render_draft_sample_markdown(logo_url: &str) -> String {
    format!(
        "---\ntitle: \"Esempio articolo (bozza)\"\nseoTitle: \"Esempio articolo\"\ndescription: \"Bozza di esempio per testare il blog da Sveltia CMS.\"\ndate: \"2026-12-07\"\nimage: {}\nexcerpt: \"Puoi modificare o eliminare questa bozza dal pannello /admin/.\"\npublished: false\n---\n\nScrivi qui il testo del tuo articolo.\n",
        yaml_quote(logo_url)
    )
}

fn render_default_avvisi_json() -> String {
    let mut map = BTreeMap::new();
    map.insert("active", serde_json::json!(false));
    map.insert("message", serde_json::json!(""));
    map.insert("startDate", serde_json::json!(""));
    map.insert("endDate", serde_json::json!(""));
    map.insert("textColor", serde_json::json!("#d90429"));
    map.insert("backgroundColor", serde_json::json!("#fff5f5"));
    map.insert("linkText", serde_json::json!(""));
    map.insert("linkUrl", serde_json::json!(""));
    serde_json::to_string_pretty(&map).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

fn render_notice_banner_astro(is_uikit: bool) -> String {
    let section_class = if is_uikit {
        "uk-section-default uk-section uk-section-xsmall"
    } else {
        "j2s-notice-section"
    };
    let container_class = if is_uikit {
        "uk-container"
    } else {
        "j2s-notice-container"
    };

    format!(
        r#"---
import avviso from '../data/avvisi.json';

const hasMessage = Boolean(avviso.active && avviso.message && avviso.message.trim().length > 0);
const textColor = avviso.textColor || '#d90429';
const bgColor = avviso.backgroundColor || '#fff5f5';
const startDate = (avviso.startDate || '').trim();
const endDate = (avviso.endDate || '').trim();
const linkText = (avviso.linkText || '').trim();
const linkUrl = (avviso.linkUrl || '').trim();
---

{{hasMessage && (
  <div
    id="j2s-notice-banner"
    class="builder"
    data-notice-banner
    data-start={{startDate}}
    data-end={{endDate}}
  >
    <div
      class="{section_class}"
      style={{`background-color: ${{bgColor}}; padding: 14px 16px;`}}
    >
      <div class="{container_class}">
        <p style={{`text-align: center; margin: 0; color: ${{textColor}}; font-size: 18px; font-weight: 700;`}}>
          {{avviso.message}}
          {{linkText && linkUrl && (
            <>
              {{' '}}
              <a href={{linkUrl}} style={{`color: ${{textColor}}; text-decoration: underline;`}}>
                {{linkText}}
              </a>
            </>
          )}}
        </p>
      </div>
    </div>
  </div>
)}}

<script is:inline>
  // Valutazione sincrona immediata della finestra di date (supporta ?preview-date=YYYY-MM-DD).
  (function () {{
    var el = document.querySelector('[data-notice-banner]');
    if (!el) return;
    var start = (el.getAttribute('data-start') || '').trim();
    var end = (el.getAttribute('data-end') || '').trim();
    if (!start && !end) return;

    var params = new URLSearchParams(window.location.search);
    var preview = (params.get('preview-date') || '').trim();
    var today;
    if (/^\d{{4}}-\d{{2}}-\d{{2}}$/.test(preview)) {{
      today = preview;
    }} else {{
      var now = new Date();
      var y = now.getFullYear();
      var m = String(now.getMonth() + 1).padStart(2, '0');
      var d = String(now.getDate()).padStart(2, '0');
      today = y + '-' + m + '-' + d;
    }}

    if ((start && today < start) || (end && today > end)) {{
      el.style.display = 'none';
      el.setAttribute('hidden', 'hidden');
    }}
  }})();
</script>
"#
    )
}

fn render_layout_astro(default_desc: &str, shared_head: &str, has_tm_page: bool) -> String {
    let desc_lit = serde_json::to_string(default_desc).unwrap_or_else(|_| "\"\"".to_string());
    let wrapper_open = if has_tm_page {
        "    <div class=\"tm-page\">"
    } else {
        "    <div class=\"site-wrapper\">"
    };

    format!(
        r#"---
import Header from '../components/Header.astro';
import Footer from '../components/Footer.astro';
import NoticeBanner from '../components/NoticeBanner.astro';

export interface Props {{
  title: string;
  description?: string;
  ogImage?: string;
  extraHead?: string;
  useChrome?: boolean;
}}

const {{
  title,
  description = {desc_lit},
  ogImage = '',
  extraHead = '',
  useChrome = true,
}} = Astro.props;
---

<!DOCTYPE html>
<html lang="it-it" dir="ltr">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>{{title}}</title>
    {{description && <meta name="description" content={{description}} />}}
    <meta property="og:locale" content="it_IT" />
    <meta property="og:title" content={{title}} />
    {{description && <meta property="og:description" content={{description}} />}}
    {{ogImage && <meta property="og:image" content={{ogImage}} />}}
    {shared_head}
    {{extraHead && <Fragment set:html={{extraHead}} />}}
  </head>
  <body>
{wrapper_open}
      {{useChrome && <Header />}}
      <NoticeBanner />
      <slot />
      {{useChrome && <Footer />}}
    </div>
  </body>
</html>
"#
    )
}

fn render_content_config_ts() -> &'static str {
    r#"import { defineCollection, z } from 'astro:content';
import { glob } from 'astro/loaders';

const news = defineCollection({
  loader: glob({ pattern: '**/*.md', base: './src/content/news' }),
  schema: z.object({
    title: z.string(),
    seoTitle: z.string().optional(),
    description: z.string().optional(),
    date: z.coerce.date(),
    image: z.string().optional().default(''),
    excerpt: z.string().optional().default(''),
    published: z.boolean().default(true),
  }),
});

export const collections = { news };
"#
}

fn render_index_astro() -> &'static str {
    r#"---
import Layout from '../layouts/Layout.astro';
import homeData from '../data/pages/index.json';
---

<Layout
  title={homeData.title}
  description={homeData.description}
  extraHead={homeData.extraHead}
  useChrome={homeData.useChrome}
>
  <Fragment set:html={homeData.bodyHtml} />
</Layout>
"#
}

fn render_blog_index_astro(
    blog_title: &str,
    site_title: &str,
    url_format: AstroUrlFormat,
    is_uikit: bool,
) -> String {
    let title_lit = serde_json::to_string(&format!("{blog_title} | {site_title}"))
        .unwrap_or_else(|_| "\"News\"".to_string());
    let heading_lit = serde_json::to_string(blog_title).unwrap_or_else(|_| "\"News\"".to_string());
    let href_expr = match url_format {
        AstroUrlFormat::File => "`/${post.id}.html`",
        AstroUrlFormat::Directory => "`/${post.id}/`",
    };

    if is_uikit {
        format!(
            r#"---
import {{ getCollection }} from 'astro:content';
import Layout from '../layouts/Layout.astro';

const allPosts = (await getCollection('news', ({{ data }}) => data.published !== false))
  .sort((a, b) => b.data.date.getTime() - a.data.date.getTime());
---

<Layout title={title_lit}>
  <div class="uk-section-default uk-section uk-section-small">
    <div class="uk-container">
      <nav aria-label="Breadcrumb" class="uk-margin-remove-bottom uk-text-center">
        <ul class="uk-breadcrumb uk-margin-remove-bottom uk-flex-center">
          <li><a href="/">Home</a></li>
          <li><span aria-current="page">{{{heading_lit}}}</span></li>
        </ul>
      </nav>
      <hr class="uk-margin-small" />
      <h1 class="uk-margin-top uk-margin-remove-bottom uk-text-center">{{{heading_lit}}}</h1>
    </div>
  </div>

  <div class="uk-section-default uk-section uk-section-xsmall">
    <div class="uk-container">
      {{allPosts.length === 0 ? (
        <p class="uk-text-center">Nessun articolo pubblicato al momento.</p>
      ) : (
        <div
          class="uk-grid uk-child-width-1-1 uk-child-width-1-2@s uk-child-width-1-3@m uk-flex-center uk-grid-match"
          uk-grid
        >
          {{allPosts.map((post) => {{
            const href = {href_expr};
            return (
              <div>
                <div class="el-item uk-card uk-card-primary">
                  {{post.data.image && (
                    <div class="uk-card-media-top">
                      <a href={{href}}>
                        <img
                          class="el-image"
                          src={{post.data.image}}
                          alt={{post.data.title}}
                          loading="lazy"
                        />
                      </a>
                    </div>
                  )}}
                  <div class="uk-card-body uk-margin-remove-first-child">
                    <h2 class="el-title uk-h5 uk-link-reset uk-margin-small-top uk-margin-remove-bottom">
                      <a href={{href}}>{{post.data.title}}</a>
                    </h2>
                    {{post.data.excerpt && (
                      <div class="el-content uk-panel uk-margin-small-top">
                        <p style="text-align: justify;">{{post.data.excerpt}}</p>
                      </div>
                    )}}
                    <div class="uk-margin-top">
                      <a href={{href}} class="el-link uk-button uk-button-primary uk-width-1-1">
                        Scopri di più
                      </a>
                    </div>
                  </div>
                </div>
              </div>
            );
          }})}}
        </div>
      )}}
    </div>
  </div>
</Layout>
"#
        )
    } else {
        format!(
            r#"---
import {{ getCollection }} from 'astro:content';
import Layout from '../layouts/Layout.astro';

const allPosts = (await getCollection('news', ({{ data }}) => data.published !== false))
  .sort((a, b) => b.data.date.getTime() - a.data.date.getTime());
---

<Layout title={title_lit}>
  <main style="max-width: 1140px; margin: 2rem auto; padding: 0 1rem;">
    <h1 style="text-align: center; margin-bottom: 2rem;">{{{heading_lit}}}</h1>
    {{allPosts.length === 0 ? (
      <p style="text-align: center;">Nessun articolo pubblicato al momento.</p>
    ) : (
      <div style="display: grid; grid-template-columns: repeat(auto-fill, minmax(290px, 1fr)); gap: 1.5rem;">
        {{allPosts.map((post) => {{
          const href = {href_expr};
          return (
            <article style="border: 1px solid #e2e8f0; border-radius: 8px; overflow: hidden; display: flex; flex-direction: column;">
              {{post.data.image && (
                <a href={{href}}>
                  <img src={{post.data.image}} alt={{post.data.title}} loading="lazy" style="width: 100%; height: 200px; object-fit: cover;" />
                </a>
              )}}
              <div style="padding: 1rem; flex: 1; display: flex; flex-direction: column;">
                <h2 style="font-size: 1.1rem; margin: 0 0 0.5rem;"><a href={{href}}>{{post.data.title}}</a></h2>
                {{post.data.excerpt && <p style="flex: 1;">{{post.data.excerpt}}</p>}}
                <a href={{href}} style="margin-top: 0.75rem; font-weight: 600;">Scopri di più →</a>
              </div>
            </article>
          );
        }})}}
      </div>
    )}}
  </main>
</Layout>
"#
        )
    }
}

fn render_catchall_slug_astro(
    blog_route: &str,
    url_format: AstroUrlFormat,
    is_uikit: bool,
) -> String {
    let blog_route_lit = serde_json::to_string(blog_route).unwrap_or_else(|_| "\"/news.html\"".to_string());
    let related_href_expr = match url_format {
        AstroUrlFormat::File => "`/${item.id}.html`",
        AstroUrlFormat::Directory => "`/${item.id}/`",
    };

    let article_markup = if is_uikit {
        format!(
            r#"  <Layout
    title={{post.data.seoTitle || post.data.title}}
    description={{post.data.description || post.data.excerpt}}
    ogImage={{post.data.image}}
  >
    <div class="uk-section-default uk-section uk-section-small">
      <div class="uk-container">
        <nav aria-label="Breadcrumb" class="uk-margin-remove-bottom uk-text-center">
          <ul class="uk-breadcrumb uk-margin-remove-bottom uk-flex-center">
            <li><a href="/">Home</a></li>
            <li><a href={blog_route_lit}>News</a></li>
            <li><span aria-current="page">{{post.data.title}}</span></li>
          </ul>
        </nav>
        <hr class="uk-margin-small" />
        <h1 class="uk-margin-top uk-margin-remove-bottom uk-text-center">{{post.data.title}}</h1>
        {{post.data.image && (
          <div class="uk-margin uk-text-center">
            <img class="el-image" src={{post.data.image}} alt={{post.data.title}} loading="lazy" />
          </div>
        )}}
        <div class="uk-panel uk-margin" style="text-align: justify;">
          <Content />
        </div>
      </div>
    </div>

    {{related && related.length > 0 && (
      <div class="uk-section-muted uk-section uk-section-small">
        <div class="uk-container">
          <h3 class="uk-text-center uk-margin-medium-bottom">Altri articoli dal Blog</h3>
          <div class="uk-grid uk-child-width-1-1 uk-child-width-1-3@m uk-grid-match" uk-grid>
            {{related.map((item: any) => (
              <div>
                <div class="el-item uk-card uk-card-default uk-card-small">
                  {{item.data.image && (
                    <div class="uk-card-media-top">
                      <a href={{{related_href_expr}}}>
                        <img src={{item.data.image}} alt={{item.data.title}} loading="lazy" />
                      </a>
                    </div>
                  )}}
                  <div class="uk-card-body">
                    <h4 class="uk-h5 uk-margin-remove-bottom">
                      <a class="uk-link-reset" href={{{related_href_expr}}}>{{item.data.title}}</a>
                    </h4>
                  </div>
                </div>
              </div>
            ))}}
          </div>
        </div>
      </div>
    )}}
  </Layout>"#
        )
    } else {
        format!(
            r#"  <Layout
    title={{post.data.seoTitle || post.data.title}}
    description={{post.data.description || post.data.excerpt}}
    ogImage={{post.data.image}}
  >
    <article style="max-width: 860px; margin: 2rem auto; padding: 0 1rem;">
      <p><a href="/">Home</a> / <a href={blog_route_lit}>News</a></p>
      <h1>{{post.data.title}}</h1>
      {{post.data.image && <img src={{post.data.image}} alt={{post.data.title}} style="max-width: 100%; height: auto; margin: 1rem 0;" />}}
      <div><Content /></div>
    </article>
  </Layout>"#
        )
    };

    format!(
        r#"---
import fs from 'node:fs';
import path from 'node:path';
import {{ getCollection, render }} from 'astro:content';
import Layout from '../layouts/Layout.astro';

export async function getStaticPaths() {{
  const paths: Array<{{ params: {{ slug: string }}; props: Record<string, any> }}> = [];
  const seen = new Set<string>();

  // 1. Articoli dinamici del Blog / News (gestiti da Sveltia CMS in src/content/news/*.md)
  const posts = (await getCollection('news', ({{ data }}) => data.published !== false))
    .sort((a, b) => b.data.date.getTime() - a.data.date.getTime());

  for (const post of posts) {{
    if (!seen.has(post.id)) {{
      seen.add(post.id);
      const related = posts.filter((p) => p.id !== post.id).slice(0, 3);
      paths.push({{
        params: {{ slug: post.id }},
        props: {{ kind: 'news', post, related }},
      }});
    }}
  }}

  // 2. Pagine fisse del catalogo & istituzionali
  const pagesDir = path.resolve('./src/data/pages');
  if (fs.existsSync(pagesDir)) {{
    const files = fs.readdirSync(pagesDir).filter((f) => f.endsWith('.json'));
    for (const file of files) {{
      const data = JSON.parse(fs.readFileSync(path.join(pagesDir, file), 'utf8'));
      if (!data.slug || data.slug === 'index' || seen.has(data.slug)) continue;
      seen.add(data.slug);
      paths.push({{
        params: {{ slug: data.slug }},
        props: {{ kind: 'page', page: data }},
      }});
    }}
  }}

  return paths;
}}

const {{ kind, post, related, page }} = Astro.props;
const rendered = kind === 'news' ? await render(post) : null;
const Content = rendered?.Content;
---

{{kind === 'news' && Content ? (
{article_markup}
) : (
  <Layout
    title={{page.title}}
    description={{page.description}}
    extraHead={{page.extraHead}}
    useChrome={{page.useChrome}}
  >
    <Fragment set:html={{page.bodyHtml}} />
  </Layout>
)}}
"#
    )
}

fn render_package_json(project_name: &str) -> String {
    format!(
        r#"{{
  "name": {},
  "type": "module",
  "version": "0.1.0",
  "private": true,
  "scripts": {{
    "dev": "astro dev",
    "build": "astro build",
    "preview": "astro preview"
  }},
  "dependencies": {{
    "astro": "^5.7.0"
  }}
}}
"#,
        serde_json::to_string(project_name).unwrap_or_else(|_| "\"astro-site\"".to_string())
    )
}

fn render_astro_config_mjs(site_url: &str, url_format: AstroUrlFormat) -> String {
    let format_str = match url_format {
        AstroUrlFormat::File => "file",
        AstroUrlFormat::Directory => "directory",
    };

    format!(
        r#"import {{ defineConfig }} from 'astro/config';

export default defineConfig({{
  site: {},
  output: 'static',
  build: {{
    format: '{format_str}',
  }},
  trailingSlash: 'ignore',
  vite: {{
    plugins: [
      {{
        name: 'serve-sveltia-static-admin',
        configureServer(server) {{
          server.middlewares.use((req, _res, next) => {{
            if (req.url === '/admin' || req.url === '/admin/') {{
              req.url = '/admin/index.html';
            }}
            next();
          }});
        }},
      }},
    ],
  }},
}});
"#,
        serde_json::to_string(site_url).unwrap_or_else(|_| "\"https://example.com\"".to_string())
    )
}

fn render_sveltia_index_html(site_title: &str, logo_url: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="it">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <meta name="robots" content="noindex" />
    <title>Amministrazione — {site_title}</title>
    <link rel="icon" href="{logo_url}" sizes="any" />
    <link href="/admin/config.yml" type="text/yaml" rel="cms-config-url" />
  </head>
  <body>
    <script src="https://unpkg.com/@sveltia/cms/dist/sveltia-cms.js"></script>
  </body>
</html>
"#
    )
}

fn render_sveltia_config_yml(
    project_name: &str,
    site_url: &str,
    logo_url: &str,
    media_folder: &str,
    public_media_folder: &str,
) -> String {
    format!(
        r##"# Configurazione Sveltia CMS — generata da joomla2static
# In locale (http://localhost:4321/admin/) apri in Chrome, Edge o Brave e clicca
# "Lavora con il repository locale" selezionando questa cartella.

backend:
  name: github
  # Quando passerete online su GitHub, sostituite con il vostro repository reale:
  repo: owner/{project_name}
  branch: main

local_backend: true

locale: it
site_url: {site_url}
logo_url: {logo_url}

media_folder: public/{media_folder}
public_folder: {public_media_folder}

slug:
  encoding: ascii
  clean_accents: true
  sanitize_replacement: "-"

collections:
  - name: impostazioni
    label: Avvisi e Chiusure
    label_singular: Avviso
    icon: campaign
    files:
      - name: avvisi
        label: Banner Avvisi e Chiusure
        file: src/data/avvisi.json
        description: "Gestisci l'avviso in evidenza su tutto il sito. Impostando la data di fine, sparisce da solo dal giorno successivo."
        fields:
          - label: Mostra avviso sul sito
            name: active
            widget: boolean
            default: false
          - label: Testo dell'avviso
            name: message
            widget: string
            required: false
          - label: Data inizio visibilità (opzionale)
            name: startDate
            widget: datetime
            date_format: "YYYY-MM-DD"
            time_format: false
            format: "YYYY-MM-DD"
            required: false
          - label: Data fine visibilità (auto-scadenza)
            name: endDate
            widget: datetime
            date_format: "YYYY-MM-DD"
            time_format: false
            format: "YYYY-MM-DD"
            required: false
          - label: Colore testo
            name: textColor
            widget: color
            default: "#d90429"
            allowInput: true
          - label: Colore sfondo
            name: backgroundColor
            widget: color
            default: "#fff5f5"
            allowInput: true
          - label: Testo link (opzionale)
            name: linkText
            widget: string
            required: false
          - label: URL link (opzionale)
            name: linkUrl
            widget: string
            required: false

  - name: news
    label: Articoli News / Blog
    label_singular: Articolo
    icon: article
    folder: src/content/news
    create: true
    delete: true
    slug: "{{{{slug}}}}"
    summary: "{{{{title}}}} ({{{{date}}}})"
    sortable_fields:
      fields: ["date", "title", "published"]
      default:
        field: date
        direction: descending
    fields:
      - label: Titolo articolo
        name: title
        widget: string
        required: true
      - label: Pubblicato
        name: published
        widget: boolean
        default: true
      - label: Data pubblicazione
        name: date
        widget: datetime
        date_format: "YYYY-MM-DD"
        time_format: false
        format: "YYYY-MM-DD"
        required: true
      - label: Immagine di copertina
        name: image
        widget: image
        required: false
      - label: Riassunto
        name: excerpt
        widget: text
        required: false
      - label: Titolo SEO (<title>, opzionale)
        name: seoTitle
        widget: string
        required: false
      - label: Meta Description SEO (opzionale)
        name: description
        widget: text
        required: false
      - label: Testo completo articolo
        name: body
        widget: markdown
        required: true
"##
    )
}

fn render_project_readme(
    site_title: &str,
    project_name: &str,
    blog_route: &str,
    static_pages: usize,
    news_posts: usize,
) -> String {
    format!(
        r#"# {site_title} — Progetto Astro + Sveltia CMS

Generato automaticamente da `joomla2static --export-astro`:
- **Pagine fisse esportate:** {static_pages}
- **Articoli Blog / News estratti:** {news_posts} (indice su `{blog_route}`)
- **Banner avvisi a scadenza:** `src/data/avvisi.json`
- **Pannello CMS in italiano:** `/admin/` (Sveltia CMS)

## Avvio rapido in locale

```bash
npm install
npm run dev
```

- **Sito locale:** `http://localhost:4321/`
- **Pannello CMS (apri in Chrome / Edge / Brave):** `http://localhost:4321/admin/` → clicca **"Lavora con il repository locale"** e seleziona la cartella `{project_name}`.
- **Simulazione data futura per avvisi a scadenza:** aggiungi `?preview-date=YYYY-MM-DD` a qualsiasi URL.

## Build di produzione & ZIP pronto per il server

```bash
npm run build
joomla2static --output ./dist --check --zip
```
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_file_vs_directory_url_formats() {
        let html_files = vec![
            PathBuf::from("index.html"),
            PathBuf::from("contatti.html"),
            PathBuf::from("chi-siamo.html"),
        ];
        assert_eq!(detect_url_format(&html_files), AstroUrlFormat::File);

        let dir_files = vec![
            PathBuf::from("index.html"),
            PathBuf::from("contatti/index.html"),
            PathBuf::from("servizi/bagno/index.html"),
        ];
        assert_eq!(detect_url_format(&dir_files), AstroUrlFormat::Directory);
    }

    #[test]
    fn converts_joomla_article_html_to_clean_markdown() {
        let html = r#"<p>Testo <strong>in grassetto</strong>, con <a href="/contatti.html">link</a>.</p>
<p><button type="button">LEGGI TUTTO</button></p>
<div id="my-leggi"><p>Secondo <em>paragrafo</em>.</p></div>"#;
        let md = html_to_markdown(html);
        assert!(md.contains("Testo **in grassetto**, con [link](/contatti.html)."));
        assert!(md.contains("Secondo *paragrafo*"));
        assert!(!md.contains("LEGGI TUTTO"));
    }
}
