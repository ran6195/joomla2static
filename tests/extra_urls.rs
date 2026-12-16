//! Integration tests for `--add-url` (both during a full crawl and standalone on an
//! already-downloaded output directory for orphan pages such as thank-you pages).

use std::time::Duration;

use clap::Parser;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::checker::check_static_site;
use joomla2static::cli::{CliArgs, Config, LinkMode, SiteProfile};
use joomla2static::crawler::{AddPagesConfig, add_pages_to_existing_site};

#[tokio::test]
async fn crawl_seeds_orphan_thank_you_page_via_extra_urls() {
    let server = MockServer::start().await;
    let origin = server.uri();

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><body><h1>Home</h1><a href="/contatti.html">Contatti</a></body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/contatti.html"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<html><body><h1>Contatti</h1></body></html>", "text/html"),
        )
        .mount(&server)
        .await;

    // Orphan page not linked anywhere on the site.
    Mock::given(method("GET"))
        .and(path("/grazie.html"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><body><h1>Grazie!</h1><img src="/images/check.png"><a href="/">Torna alla home</a></body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/images/check.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"PNG".to_vec(), "image/png"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut config = Config::new(start_url.clone(), temp_dir.path().to_path_buf()).expect("config");
    config.extra_urls =
        Config::parse_extra_urls(&start_url, &["/grazie.html".to_string()]).expect("extra urls");

    let summary = joomla2static::run(&config).await.expect("crawl ok");
    assert_eq!(summary.pages.len(), 3);
    assert!(temp_dir.path().join("grazie.html").is_file());
    assert!(temp_dir.path().join("images/check.png").is_file());

    let check = check_static_site(temp_dir.path(), None)
        .await
        .expect("check ok");
    assert!(check.is_clean());
}

#[tokio::test]
async fn standalone_add_url_fetches_only_orphan_page_and_missing_assets_and_applies_redirects() {
    let server = MockServer::start().await;
    let origin = server.uri();

    // Existing site crawl: home + shared style.css + redirect home.html -> /
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><head><link rel="stylesheet" href="/css/site.css"></head><body><a href="/home.html">Home</a></body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/home.html"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/"))
        .mount(&server)
        .await;

    // Shared CSS should only be fetched ONCE (during initial crawl, reused by --add-url).
    Mock::given(method("GET"))
        .and(path("/css/site.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("body{margin:0;}", "text/css"))
        .expect(1)
        .mount(&server)
        .await;

    // Orphan thank-you page added later: references existing CSS, one new image, a redirected link,
    // and another unlinked page that must NOT be crawled in standalone mode.
    Mock::given(method("GET"))
        .and(path("/grazie.html"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><head><link rel="stylesheet" href="/css/site.css"></head><body>
                <h1>Grazie per averci contattato</h1>
                <img src="/images/thanks-badge.png">
                <a href="/home.html">Torna alla Home</a>
                <a href="/non-seguire.html">Non seguire</a>
            </body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/images/thanks-badge.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"PNGDATA".to_vec(), "image/png"))
        .expect(1)
        .mount(&server)
        .await;

    // Must NEVER be requested by standalone --add-url.
    Mock::given(method("GET"))
        .and(path("/non-seguire.html"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<html></html>", "text/html"))
        .expect(0)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/inesistente.html"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut crawl_cfg = Config::new(start_url, temp_dir.path().to_path_buf()).expect("config");
    crawl_cfg.link_mode = LinkMode::Relative;

    joomla2static::run_with_report(&crawl_cfg, None)
        .await
        .expect("initial crawl ok");
    assert!(!temp_dir.path().join("grazie.html").exists());

    // Now add the orphan thank-you page standalone (plus a 404 URL to test failure reporting).
    let add_cfg = AddPagesConfig {
        output_dir: temp_dir.path().to_path_buf(),
        report_path: None,
        raw_urls: vec!["/grazie.html".to_string(), "/inesistente.html".to_string()],
        link_mode_override: None,
        exclude_patterns: Config::compile_excludes(&[], true).expect("excludes"),
        concurrency: 2,
        timeout: Duration::from_secs(10),
        user_agent: "joomla2static-test".to_string(),
        delay: Duration::from_millis(0),
        create_redirect_stubs: true,
        default_profile: SiteProfile::Joomla,
        dynamic_page_mapping_override: None,
    };

    let summary = add_pages_to_existing_site(&add_cfg)
        .await
        .expect("standalone add ok");

    assert_eq!(summary.pages_added.len(), 1);
    assert_eq!(summary.failed.len(), 1);
    assert_eq!(summary.assets_downloaded, 1);
    assert_eq!(summary.assets_reused, 1);
    assert_eq!(summary.redirect_links_rewritten, 1);

    let grazie_html = tokio::fs::read_to_string(temp_dir.path().join("grazie.html"))
        .await
        .expect("read grazie.html");
    // Auto-detected relative link_mode from migration-report.json AND rewrote home.html -> index.html!
    assert!(grazie_html.contains(r#"href="css/site.css""#));
    assert!(grazie_html.contains(r#"src="images/thanks-badge.png""#));
    assert!(grazie_html.contains(r#"href="index.html""#));
    assert!(temp_dir.path().join("images/thanks-badge.png").is_file());
    assert!(!temp_dir.path().join("non-seguire.html").exists());
}

#[test]
fn cli_allows_standalone_add_url_without_url() {
    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--add-url",
        "/grazie.html",
        "--add-url",
        "/contatti/grazie",
        "--output",
        "./arredobagnomira",
        "--check",
    ])
    .expect("should parse standalone --add-url");

    assert!(args.url.is_none());
    assert_eq!(args.extra_urls, vec!["/grazie.html", "/contatti/grazie"]);
    assert!(args.check);
}
