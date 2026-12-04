//! End-to-end integration tests for Step 3: concurrent BFS crawling, asset harvesting,
//! sitemap seeding, exclusions, redirects, broken link tracking, and `--max-pages`.

use std::collections::HashSet;

use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cli::Config;

#[tokio::test]
async fn crawls_multi_page_joomla_site_with_cycles_assets_excludes_and_broken_links() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let home_html = r#"<!doctype html>
<html>
<head>
    <meta name="generator" content="Joomla! - Open Source Content Management">
    <link rel="stylesheet" href="/templates/site/css/style.css?v=1">
</head>
<body>
    <img src="/images/logo.png" alt="Logo">
    <a href="/servizi/consulenza">Consulenza</a>
    <a href="/chi-siamo/">Chi siamo</a>
    <a href="/rotta-404">Link rotto</a>
    <a href="/component/users/?view=login">Escluso Joomla</a>
    <a href="https://external.invalid/out">Link esterno</a>
</body>
</html>"#;

    let servizi_html = r#"<!doctype html>
<html>
<head>
    <script src="/media/system/js/app.js?abc123"></script>
</head>
<body>
    <a href="/">Torna alla home</a>
    <a href="/vecchio">Vecchio redirect</a>
    <a href="/rotta-404">Secondo riferimento rotto</a>
    <form action="/index.php?option=com_contact" method="post">
        <input type="hidden" name="0123456789abcdef0123456789abcdef" value="1">
    </form>
</body>
</html>"#;

    let chi_siamo_html = r#"<!doctype html>
<html>
<body>
    <a href="/servizi/consulenza">Consulenza</a>
    <a href="/docs/brochure.pdf">Scarica brochure</a>
</body>
</html>"#;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(home_html, "text/html; charset=utf-8"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/servizi/consulenza"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(servizi_html, "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/chi-siamo"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(chi_siamo_html, "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/vecchio"))
        .respond_with(
            ResponseTemplate::new(301).insert_header("location", format!("{origin}/chi-siamo")),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/rotta-404"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;

    // Static assets
    Mock::given(method("GET"))
        .and(path("/templates/site/css/style.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("body { color: #111; }", "text/css"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/images/logo.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"PNGDATA".to_vec(), "image/png"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/media/system/js/app.js"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("console.log('ok');", "application/javascript"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/docs/brochure.pdf"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(b"%PDF-1.7".to_vec(), "application/pdf"),
        )
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("valid config");
    config.concurrency = 4;

    let summary = joomla2static::run(&config)
        .await
        .expect("multi-page crawl should succeed");

    // 3 unique HTML pages saved
    assert_eq!(summary.pages.len(), 3);
    let page_paths: HashSet<_> = summary
        .pages
        .iter()
        .map(|p| p.relative_path.to_string_lossy().into_owned())
        .collect();
    assert!(page_paths.contains("index.html"));
    assert!(page_paths.contains("servizi/consulenza/index.html"));
    assert!(page_paths.contains("chi-siamo/index.html"));

    // 4 static assets saved on disk
    assert_eq!(summary.assets.len(), 4);
    assert!(temp_dir.path().join("templates/site/css/style.css").exists());
    assert!(temp_dir.path().join("images/logo.png").exists());
    assert!(temp_dir.path().join("media/system/js/app.js").exists());
    assert!(temp_dir.path().join("docs/brochure.pdf").exists());

    // Excluded Joomla /component/ route must not be saved
    assert!(!temp_dir.path().join("component").exists());

    // Redirect recorded and not duplicated
    assert_eq!(summary.redirects.len(), 1);
    assert!(!summary.redirects[0].external);
    assert_eq!(summary.redirects[0].from.path(), "/vecchio");

    // Broken link recorded with BOTH referrer pages!
    assert_eq!(summary.broken_links.len(), 1);
    let broken = &summary.broken_links[0];
    assert_eq!(broken.status, Some(404));
    assert_eq!(broken.url.path(), "/rotta-404");
    assert_eq!(broken.referrers.len(), 2);
}

#[tokio::test]
async fn seeds_orphan_pages_from_nested_sitemapindex() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let sitemap_index = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>{origin}/sitemap-pages.xml</loc></sitemap>
</sitemapindex>"#
    );

    let sitemap_pages = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>{origin}/</loc></url>
  <url><loc>{origin}/landing-segreta</loc></url>
  <url><loc>{origin}/administrator/index.php</loc></url>
</urlset>"#
    );

    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sitemap_index, "application/xml"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/sitemap-pages.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sitemap_pages, "application/xml"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<html><body>Home</body></html>", "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/landing-segreta"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<html><body>Orphan Landing</body></html>", "text/html"),
        )
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("valid config");
    config.sitemap_url = Some(Url::parse(&format!("{origin}/sitemap.xml")).expect("valid url"));

    let summary = joomla2static::run(&config)
        .await
        .expect("sitemap-seeded crawl should succeed");

    // /administrator/index.php excluded by default Joomla preset -> 2 valid URLs loaded
    assert_eq!(summary.sitemap_urls_loaded, 2);
    assert_eq!(summary.pages.len(), 2);
    assert!(temp_dir.path().join("index.html").exists());
    assert!(temp_dir.path().join("landing-segreta/index.html").exists());
    assert!(!temp_dir.path().join("administrator").exists());
}

#[tokio::test]
async fn enforces_max_pages_while_still_downloading_assets() {
    let server = MockServer::start().await;
    let origin = server.uri();

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><head><link rel="stylesheet" href="/style.css"></head><body><a href="/p2">P2</a><a href="/p3">P3</a></body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/p2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><body><img src="/pic.png"><a href="/p3">P3</a></body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/p3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<html><body>P3</body></html>", "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/style.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("body{}", "text/css"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/pic.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"PNG".to_vec(), "image/png"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("valid config");
    config.max_pages = Some(2);

    let summary = joomla2static::run(&config)
        .await
        .expect("max-pages crawl should succeed");

    assert_eq!(summary.pages.len(), 2);
    assert_eq!(summary.assets.len(), 2);
    assert!(temp_dir.path().join("style.css").exists());
    assert!(temp_dir.path().join("pic.png").exists());
    assert!(!temp_dir.path().join("p3/index.html").exists());
}
