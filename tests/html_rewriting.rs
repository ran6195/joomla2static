//! Integration tests for Step 2: HTML parsing, asset/link rewriting, and Joomla cleanup.

use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cli::{Config, LinkMode};

#[tokio::test]
async fn rewrites_fetched_joomla_page_and_strips_generator_and_csrf() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let html = format!(
        r#"<!doctype html>
<html lang="it">
<head>
    <meta charset="utf-8">
    <base href="{origin}/servizi/consulenza">
    <meta name="generator" content="Joomla! - Open Source Content Management">
    <link rel="stylesheet" href="{origin}/templates/site/css/app.css?ver=2.1">
    <script src="/media/jui/js/jquery.min.js?1234"></script>
</head>
<body>
    <a href="{origin}/contatti#mappa">Contatti</a>
    <a href="/component/users/?view=login">Login</a>
    <img src="/images/team.jpg" data-src="/images/team-hd.jpg" srcset="/images/team-1x.jpg 1x, {origin}/images/team-2x.jpg 2x">
    <div style="background: url('/images/bg.webp');"></div>
    <form action="/index.php?option=com_contact" method="post">
        <input type="email" name="email" />
        <input type="hidden" name="abcdef0123456789abcdef0123456789" value="1" />
    </form>
</body>
</html>"#
    );

    Mock::given(method("GET"))
        .and(path("/servizi/consulenza"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(html, "text/html; charset=utf-8"))
        .mount(&server)
        .await;

    // Limit to 1 page so this test focuses on rewriting the fetched page itself.
    let temp_dir = TempDir::new().expect("temp dir should be created");
    let target_url = Url::parse(&format!("{origin}/servizi/consulenza")).expect("valid url");
    let mut config = Config::new(target_url, temp_dir.path().to_path_buf()).expect("valid config");
    config.max_pages = Some(1);

    let summary = joomla2static::run(&config)
        .await
        .expect("fetch & rewrite should succeed");

    assert_eq!(summary.pages.len(), 1);
    let page = &summary.pages[0];

    let saved = tokio::fs::read_to_string(&page.saved_path)
        .await
        .expect("saved html should be readable");

    assert!(!saved.contains("Joomla! - Open Source"));
    assert!(!saved.contains("<base "));
    assert!(!saved.contains("abcdef0123456789abcdef0123456789"));
    assert!(saved.contains(r#"href="/contatti/#mappa""#));
    assert!(saved.contains(r#"href="/templates/site/css/app.css""#));
    assert!(saved.contains(r#"src="/media/jui/js/jquery.min.js""#));
    assert!(saved.contains(r#"data-src="/images/team-hd.jpg""#));
    assert!(saved.contains(r#"srcset="/images/team-1x.jpg 1x, /images/team-2x.jpg 2x""#));
    assert!(saved.contains("url('/images/bg.webp')"));

    assert!(page.removed_generator);
    assert!(page.removed_base_tag);
    assert_eq!(page.removed_csrf_inputs, 1);
    assert_eq!(page.forms.len(), 1);
}

#[tokio::test]
async fn rewrites_fetched_page_with_relative_link_mode() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let html = format!(
        r#"<!doctype html>
<html>
<head>
    <link rel="stylesheet" href="/templates/site/css/app.css">
</head>
<body>
    <a href="{origin}/chi-siamo">Chi siamo</a>
    <img src="/images/logo.png">
</body>
</html>"#
    );

    Mock::given(method("GET"))
        .and(path("/servizi/consulenza"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(html, "text/html"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let target_url = Url::parse(&format!("{origin}/servizi/consulenza")).expect("valid url");
    let mut config = Config::new(target_url, temp_dir.path().to_path_buf()).expect("valid config");
    config.link_mode = LinkMode::Relative;
    config.max_pages = Some(1);

    let summary = joomla2static::run(&config)
        .await
        .expect("relative rewrite should succeed");

    let saved = tokio::fs::read_to_string(&summary.pages[0].saved_path)
        .await
        .expect("saved html should be readable");

    assert!(saved.contains(r#"href="../../templates/site/css/app.css""#));
    assert!(saved.contains(r#"href="../../chi-siamo/index.html""#));
    assert!(saved.contains(r#"src="../../images/logo.png""#));
}
