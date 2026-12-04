//! End-to-end integration tests for Step 4: recursive CSS parsing, `@import`, `@font-face`,
//! background `url(...)`, and HTML `<style>` / inline `style="..."` asset harvesting.

use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cli::{Config, LinkMode};

#[tokio::test]
async fn crawls_and_rewrites_nested_css_imports_fonts_and_inline_styles() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let home_html = r#"<!doctype html>
<html>
<head>
    <link rel="stylesheet" href="/templates/site/css/template.css?v=3.1">
    <style>
        .hero { background-image: url('/images/inline-hero.webp'); }
    </style>
</head>
<body>
    <div style="background: url('/images/card.png');">Hello</div>
</body>
</html>"#;

    let template_css = r#"
/* Commented asset must not be downloaded: url('/images/commented-out.png') */
@import "sub/fonts.css";
.banner {
    background: url(../img/banner.jpg?v=9) no-repeat;
    mask-image: url("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=");
}
"#;

    let fonts_css = r#"
@font-face {
    font-family: 'SiteIcons';
    src: url('../../fonts/icons.woff2?v=4.7.0') format('woff2'),
         url('../../fonts/icons.svg?v=4.7.0#siteicons') format('svg');
}
"#;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(home_html, "text/html; charset=utf-8"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/css/template.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(template_css, "text/css"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/css/sub/fonts.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(fonts_css, "text/css"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/img/banner.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"JPG".to_vec(), "image/jpeg"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/fonts/icons.woff2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"WOFF2".to_vec(), "font/woff2"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/fonts/icons.svg"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("<svg></svg>", "image/svg+xml"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/images/inline-hero.webp"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"WEBP".to_vec(), "image/webp"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/images/card.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"PNG".to_vec(), "image/png"))
        .mount(&server)
        .await;

    // 1. Test RootRelative mode (default)
    let dir_root = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let config_root = Config::new(start_url.clone(), dir_root.path().to_path_buf()).expect("config");

    let summary = joomla2static::run(&config_root)
        .await
        .expect("CSS crawl should succeed");

    assert_eq!(summary.pages.len(), 1);
    assert_eq!(summary.assets.len(), 7);
    assert!(summary.broken_links.is_empty());

    assert!(dir_root.path().join("templates/site/css/template.css").exists());
    assert!(dir_root.path().join("templates/site/css/sub/fonts.css").exists());
    assert!(dir_root.path().join("templates/site/img/banner.jpg").exists());
    assert!(dir_root.path().join("templates/site/fonts/icons.woff2").exists());
    assert!(dir_root.path().join("templates/site/fonts/icons.svg").exists());
    assert!(dir_root.path().join("images/inline-hero.webp").exists());
    assert!(dir_root.path().join("images/card.png").exists());
    assert!(!dir_root.path().join("images/commented-out.png").exists());

    let saved_template = tokio::fs::read_to_string(
        dir_root.path().join("templates/site/css/template.css"),
    )
    .await
    .expect("read template.css");
    assert!(saved_template.contains(r#"@import "/templates/site/css/sub/fonts.css";"#));
    assert!(saved_template.contains(r#"url("/templates/site/img/banner.jpg")"#));
    assert!(saved_template.contains("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4="));

    let saved_fonts = tokio::fs::read_to_string(
        dir_root.path().join("templates/site/css/sub/fonts.css"),
    )
    .await
    .expect("read fonts.css");
    assert!(saved_fonts.contains("url('/templates/site/fonts/icons.woff2')"));
    assert!(saved_fonts.contains("url('/templates/site/fonts/icons.svg#siteicons')"));

    // 2. Test Relative mode
    let dir_rel = TempDir::new().expect("temp dir");
    let mut config_rel = Config::new(start_url, dir_rel.path().to_path_buf()).expect("config");
    config_rel.link_mode = LinkMode::Relative;

    let summary_rel = joomla2static::run(&config_rel)
        .await
        .expect("relative CSS crawl should succeed");
    assert_eq!(summary_rel.assets.len(), 7);

    let saved_fonts_rel = tokio::fs::read_to_string(
        dir_rel.path().join("templates/site/css/sub/fonts.css"),
    )
    .await
    .expect("read relative fonts.css");
    assert!(saved_fonts_rel.contains("url('../../fonts/icons.woff2')"));
    assert!(saved_fonts_rel.contains("url('../../fonts/icons.svg#siteicons')"));
}
