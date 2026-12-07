use std::fs;
use std::path::PathBuf;

use clap::Parser;
use tempfile::TempDir;

use joomla2static::astro_exporter::{AstroExportConfig, AstroUrlFormat, export_astro_project};
use joomla2static::cli::CliArgs;
use joomla2static::redirects::REDIRECT_STUB_MARKER;

#[test]
fn cli_allows_standalone_export_astro_without_url() {
    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--output",
        "./dist",
        "--export-astro",
        "./sito-astro",
        "--astro-blog",
        "/novita.html",
    ])
    .expect("standalone --export-astro should parse without --url");

    assert!(args.url.is_none());
    assert_eq!(args.export_astro, Some(PathBuf::from("./sito-astro")));
    assert_eq!(args.astro_blog.as_deref(), Some("/novita.html"));
}

#[tokio::test]
async fn exports_html_site_with_blog_ecf_and_sveltia_cms() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("site");
    let dst = tmp.path().join("site-astro");

    fs::create_dir_all(src.join("templates/css")).unwrap();
    fs::create_dir_all(src.join("images/news")).unwrap();
    fs::write(src.join("templates/css/theme.css"), "body{margin:0}").unwrap();
    fs::write(src.join("images/news/art1.jpg"), b"jpg").unwrap();

    fs::write(
        src.join("index.html"),
        r#"<!doctype html><html><head>
<title>Mira Home</title>
<meta name="description" content="Arredo bagno Bologna">
<link rel="icon" href="/images/logo.png">
<link rel="stylesheet" href="/templates/css/theme.css">
</head><body><div class="tm-page">
<header class="tm-header"><nav><a href="/">Home</a><a href="/news.html">News</a></nav></header>
<div class="uk-section"><p>Benvenuti</p></div>
<!-- Builder #footer --><div class="uk-section-primary"><p>Footer</p></div>
</div>
<script class="4SEO_cron">alert(1)</script>
</body></html>"#,
    )
    .unwrap();

    fs::write(
        src.join("contatti.html"),
        r#"<!doctype html><html><head>
<title>Contatti</title>
<style>.contact{color:red}</style>
<link rel="stylesheet" href="/templates/css/theme.css">
</head><body><div class="tm-page">
<header class="tm-header"><nav><a href="/">Home</a></nav></header>
<div class="uk-section"><div data-ecf-form="abc-123"></div></div>
<script src="https://ecf.edysma.com/embed.js" async></script>
<!-- Builder #footer --><div class="uk-section-primary"><p>Footer</p></div>
</div></body></html>"#,
    )
    .unwrap();

    fs::write(
        src.join("news.html"),
        r#"<!doctype html><html><head><title>News</title></head><body><div class="tm-page">
<header class="tm-header"><nav></nav></header>
<h1>Novità dal Blog</h1>
<div class="uk-card uk-card-primary">
  <img src="/images/news/art1.jpg">
  <h2><a href="/articolo-uno.html">Articolo Uno</a></h2>
  <p>Estratto del primo articolo.</p>
</div>
<!-- Builder #footer --><div>Footer</div>
</div></body></html>"#,
    )
    .unwrap();

    fs::write(
        src.join("articolo-uno.html"),
        r#"<!doctype html><html><head><title>Articolo Uno SEO</title><meta name="description" content="Desc art 1"></head><body><div class="tm-page">
<header class="tm-header"><nav></nav></header>
<div class="uk-section"><div class="uk-container"><div class="uk-panel uk-margin"><p>Corpo dell'articolo <strong>uno</strong>.</p></div></div></div>
<!-- Builder #footer --><div>Footer</div>
</div></body></html>"#,
    )
    .unwrap();

    // Redirect stub must be copied straight to public/.
    fs::write(
        src.join("vecchio.html"),
        format!("{REDIRECT_STUB_MARKER}\n<html><head><link rel=\"canonical\" href=\"/contatti.html\"></head></html>"),
    )
    .unwrap();

    // Non-production files must NOT be copied into public/.
    fs::write(src.join("migration-report.json"), r#"{"start_url":"https://www.mira.it/","output_dir":"./dist","link_mode":"root-relative","duration_ms":1,"interrupted":false,"stats":{"pages_downloaded":1,"assets_downloaded":0,"assets_by_type":{},"total_bytes_written":0,"sitemap_urls_loaded":0,"broken_links_count":0,"redirects_count":0,"pages_with_forms_count":0,"pages_with_dynamic_findings_count":0,"generators_removed":0,"base_tags_removed":0,"csrf_tokens_removed":0},"pages":[],"broken_links":[],"redirects":[],"pages_requiring_manual_review":[]}"#).unwrap();
    fs::write(src.join("migration-report.html"), "<html>report</html>").unwrap();
    fs::write(src.join("forms-map.json"), "{}").unwrap();
    fs::write(src.join("site.zip"), b"zip").unwrap();

    let cfg = AstroExportConfig {
        output_dir: src.clone(),
        target_dir: dst.clone(),
        blog_index: Some("/news.html".to_string()),
        report_path: None,
    };

    let summary = export_astro_project(&cfg).await.unwrap();
    assert_eq!(summary.url_format, AstroUrlFormat::File);
    assert_eq!(summary.site_url, "https://www.mira.it");
    assert_eq!(summary.news_posts_extracted, 1);
    assert_eq!(summary.static_pages_exported, 2); // index + contatti
    assert_eq!(summary.redirect_stubs_copied, 1);
    assert_eq!(summary.blog_route, "/news.html");

    // Verify Sveltia CMS + Astro scaffolding.
    assert!(dst.join("public/admin/index.html").is_file());
    let sveltia_cfg = fs::read_to_string(dst.join("public/admin/config.yml")).unwrap();
    assert!(sveltia_cfg.contains("local_backend: true"));
    assert!(sveltia_cfg.contains("locale: it"));
    assert!(sveltia_cfg.contains("site_url: https://www.mira.it"));
    assert!(sveltia_cfg.contains("media_folder: public/images/news"));

    let astro_cfg = fs::read_to_string(dst.join("astro.config.mjs")).unwrap();
    assert!(astro_cfg.contains("format: 'file'"));
    assert!(astro_cfg.contains("serve-sveltia-static-admin"));

    // Extracted news article Markdown.
    let md = fs::read_to_string(dst.join("src/content/news/articolo-uno.md")).unwrap();
    assert!(md.contains("title: \"Articolo Uno\""));
    assert!(md.contains("seoTitle: \"Articolo Uno SEO\""));
    assert!(md.contains("Corpo dell'articolo **uno**."));

    // Contact page preserves ECF embed.js and page-specific <style>.
    let contatti_json = fs::read_to_string(dst.join("src/data/pages/contatti.json")).unwrap();
    assert!(contatti_json.contains("https://ecf.edysma.com/embed.js"));
    assert!(contatti_json.contains(".contact{color:red}"));
    assert!(!contatti_json.contains("4SEO_cron"));

    // Redirect stub preserved, reports/zips excluded from public/.
    assert!(dst.join("public/vecchio.html").is_file());
    assert!(!dst.join("public/migration-report.json").exists());
    assert!(!dst.join("public/forms-map.json").exists());
    assert!(!dst.join("public/site.zip").exists());

    // Safety guard: exporting again into non-empty target directory must fail.
    let second = export_astro_project(&cfg).await;
    assert!(second.is_err());
}

#[tokio::test]
async fn exports_directory_sef_site_without_blog_option() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("sef-site");
    let dst = tmp.path().join("sef-astro");

    fs::create_dir_all(src.join("servizi/consulenza")).unwrap();
    fs::create_dir_all(src.join("contatti")).unwrap();

    fs::write(
        src.join("index.html"),
        "<!doctype html><html><head><title>SEF</title></head><body><header>H</header><main>Home</main><footer>F</footer></body></html>",
    )
    .unwrap();
    fs::write(
        src.join("servizi/consulenza/index.html"),
        "<!doctype html><html><head><title>Consulenza</title></head><body><header>H</header><main>Consulenza</main><footer>F</footer></body></html>",
    )
    .unwrap();
    fs::write(
        src.join("contatti/index.html"),
        "<!doctype html><html><head><title>Contatti</title></head><body><header>H</header><main>Contatti</main><footer>F</footer></body></html>",
    )
    .unwrap();

    let cfg = AstroExportConfig {
        output_dir: src,
        target_dir: dst.clone(),
        blog_index: None,
        report_path: None,
    };

    let summary = export_astro_project(&cfg).await.unwrap();
    assert_eq!(summary.url_format, AstroUrlFormat::Directory);
    assert_eq!(summary.static_pages_exported, 3);
    assert_eq!(summary.news_posts_extracted, 0);
    assert_eq!(summary.blog_route, "/news/");
    assert!(dst.join("src/content/news/bozza-esempio.md").is_file());

    let astro_cfg = fs::read_to_string(dst.join("astro.config.mjs")).unwrap();
    assert!(astro_cfg.contains("format: 'directory'"));
}
