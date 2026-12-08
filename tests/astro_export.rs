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
    assert!(sveltia_cfg.contains("file: src/data/menu.json"));
    assert!(sveltia_cfg.contains("folder: src/content/pagine"));
    assert!(sveltia_cfg.contains("folder: src/data/pages"));

    assert!(dst.join("src/data/menu.json").is_file());
    assert!(dst.join("src/content/pagine/esempio-nuova-pagina.md").is_file());
    let content_cfg = fs::read_to_string(dst.join("src/content.config.ts")).unwrap();
    assert!(content_cfg.contains("pagine"));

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

#[tokio::test]
async fn exports_overlay_homepage_and_horizontal_article_blog_preserving_section_palette() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("zeta-site");
    let dst = tmp.path().join("zeta-astro");

    fs::create_dir_all(src.join("novita-elevatori-piattaforme-traslochi-milano")).unwrap();
    fs::create_dir_all(src.join("noleggio-piattaforme-milano-sicurezza-e-affidabilita")).unwrap();
    fs::create_dir_all(src.join("traslocare-a-milano-consigli-utili-per-evitare-lo-stress"))
        .unwrap();
    fs::create_dir_all(src.join("contatti")).unwrap();
    fs::create_dir_all(src.join("images/contenuti/blog")).unwrap();

    fs::write(
        src.join("images/contenuti/blog/piattaforme.jpg"),
        b"jpg1",
    )
    .unwrap();
    fs::write(src.join("images/contenuti/blog/traslochi.jpg"), b"jpg2").unwrap();

    // Homepage uses tm-header-overlay + <footer><!-- Builder #footer -->
    fs::write(
        src.join("index.html"),
        r#"<!doctype html><html><head><title>Zeta Effe</title></head><body><div class="tm-page">
<header class="tm-header-mobile uk-hidden@m tm-header-overlay"><nav>Mob</nav></header>
<header class="tm-header uk-visible@m tm-header-overlay"><nav>HomeNav</nav></header>
<div class="uk-section-primary uk-section"><p>Hero</p></div>
<footer>
<!-- Builder #footer --><div class="uk-section-primary"><p>Footer</p></div>
</footer>
</div></body></html>"#,
    )
    .unwrap();

    // Inner blog page uses solid header (NO tm-header-overlay), uk-section-muted + uk-section-secondary,
    // horizontal <article class="el-item"> cards, and a Contattaci CTA section below.
    fs::write(
        src.join("novita-elevatori-piattaforme-traslochi-milano/index.html"),
        r#"<!doctype html><html><head><title>News</title></head><body><div class="tm-page">
<header class="tm-header-mobile uk-hidden@m"><nav>MobSolid</nav></header>
<header class="tm-header uk-visible@m"><nav>InnerSolid</nav></header>
<div class="uk-section-muted uk-section"><div class="uk-container"><h1>Novità elevatori, piattaforme, traslochi Milano</h1></div></div>
<div class="uk-section-secondary uk-section uk-padding-remove-top uk-section-medium-bottom"><div class="uk-container">
<article class="el-item uk-flex uk-flex-column">
  <a class="uk-flex-1 uk-panel uk-link-toggle" href="/noleggio-piattaforme-milano-sicurezza-e-affidabilita/">
    <div class="uk-flex-middle" uk-grid>
      <div class="uk-width-2-5@l"><picture><img class="el-image" src="/images/contenuti/blog/piattaforme.jpg"></picture></div>
      <div class="uk-width-expand"><h2 class="el-title uk-h4">Noleggio piattaforme Milano: sicurezza e affidabilità</h2><div class="el-content"><p>Estratto piattaforme.</p></div><div class="el-link uk-button uk-button-primary">Leggi di più</div></div>
    </div>
  </a>
</article>
<article class="el-item uk-flex uk-flex-column">
  <a class="uk-flex-1 uk-panel uk-link-toggle" href="/traslocare-a-milano-consigli-utili-per-evitare-lo-stress/">
    <div class="uk-flex-middle" uk-grid>
      <div class="uk-width-2-5@l"><picture><img class="el-image" src="/images/contenuti/blog/traslochi.jpg"></picture></div>
      <div class="uk-width-expand"><h2 class="el-title uk-h4">Traslocare a Milano: consigli utili per evitare lo stress</h2><div class="el-content"><p>Estratto traslochi.</p></div><div class="el-link uk-button uk-button-primary">Leggi di più</div></div>
    </div>
  </a>
</article>
</div></div>
<div class="uk-section-default uk-section"><a href="/contatti/"><h2>Contattaci</h2></a></div>
<footer>
<!-- Builder #footer --><div class="uk-section-primary"><p>Footer</p></div>
</footer>
</div></body></html>"#,
    )
    .unwrap();

    fs::write(
        src.join("noleggio-piattaforme-milano-sicurezza-e-affidabilita/index.html"),
        r#"<!doctype html><html><head><title>Piattaforme</title></head><body><div class="tm-page">
<header class="tm-header uk-visible@m"><nav>InnerSolid</nav></header>
<div class="uk-section-secondary uk-section"><div class="uk-panel uk-margin"><p>Articolo piattaforme completo.</p></div></div>
<footer><!-- Builder #footer --><div>Footer</div></footer>
</div></body></html>"#,
    )
    .unwrap();

    fs::write(
        src.join("traslocare-a-milano-consigli-utili-per-evitare-lo-stress/index.html"),
        r#"<!doctype html><html><head><title>Traslochi</title></head><body><div class="tm-page">
<header class="tm-header uk-visible@m"><nav>InnerSolid</nav></header>
<div class="uk-section-secondary uk-section"><div class="uk-panel uk-margin"><p>Articolo traslochi completo.</p></div></div>
<footer><!-- Builder #footer --><div>Footer</div></footer>
</div></body></html>"#,
    )
    .unwrap();

    fs::write(
        src.join("contatti/index.html"),
        r#"<!doctype html><html><head><title>Contatti</title></head><body><div class="tm-page">
<header class="tm-header uk-visible@m"><nav>InnerSolid</nav></header>
<div class="uk-section-secondary uk-section"><p>Contatti page</p></div>
<footer><!-- Builder #footer --><div>Footer</div></footer>
</div></body></html>"#,
    )
    .unwrap();

    let cfg = AstroExportConfig {
        output_dir: src,
        target_dir: dst.clone(),
        blog_index: Some("/novita-elevatori-piattaforme-traslochi-milano/".to_string()),
        report_path: None,
    };

    let summary = export_astro_project(&cfg).await.unwrap();
    assert_eq!(summary.url_format, AstroUrlFormat::Directory);
    assert_eq!(summary.news_posts_extracted, 2);
    assert_eq!(summary.static_pages_exported, 2); // index + contatti

    // Dual header: solid Header.astro for inner pages, overlay HeaderHome.astro for index.astro.
    let inner_hdr = fs::read_to_string(dst.join("src/components/Header.astro")).unwrap();
    assert!(inner_hdr.contains("InnerSolid"));
    assert!(!inner_hdr.contains("tm-header-overlay"));

    let home_hdr = fs::read_to_string(dst.join("src/components/HeaderHome.astro")).unwrap();
    assert!(home_hdr.contains("tm-header-overlay"));

    let index_astro = fs::read_to_string(dst.join("src/pages/index.astro")).unwrap();
    assert!(index_astro.contains("useHomeHeader={true}"));

    // Footer includes balanced <footer>...</footer>.
    let footer_astro = fs::read_to_string(dst.join("src/components/Footer.astro")).unwrap();
    assert!(footer_astro.contains("<footer>"));
    assert!(footer_astro.contains("</footer>"));

    // Extracted blog posts preserve images, titles, excerpts, and skip /contatti/.
    assert!(!dst.join("src/content/news/contatti.md").exists());
    let art1 = fs::read_to_string(
        dst.join("src/content/news/noleggio-piattaforme-milano-sicurezza-e-affidabilita.md"),
    )
    .unwrap();
    assert!(art1.contains("title: \"Noleggio piattaforme Milano: sicurezza e affidabilità\""));
    assert!(art1.contains("image: \"/images/contenuti/blog/piattaforme.jpg\""));
    assert!(art1.contains("excerpt: \"Estratto piattaforme.\""));

    // Generated blog index preserves uk-section-muted, uk-section-secondary, horizontal <article>, and "Leggi di più".
    let blog_astro = fs::read_to_string(
        dst.join("src/pages/novita-elevatori-piattaforme-traslochi-milano.astro"),
    )
    .unwrap();
    assert!(blog_astro.contains("uk-section-muted uk-section"));
    assert!(blog_astro.contains("uk-section-secondary uk-section"));
    assert!(blog_astro.contains("<article class=\"el-item uk-flex uk-flex-column\">"));
    assert!(blog_astro.contains("Leggi di più"));
    assert!(!blog_astro.contains("uk-card-primary"));
}
