//! Integration tests for automatic HTML redirect resolution (in-place link rewriting +
//! redirect stubs), offline `--fix-redirects`, and offline `--check` local link verification.

use clap::Parser;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::checker::{LocalRefKind, check_static_site};
use joomla2static::cli::{CliArgs, Config, LinkMode};
use joomla2static::redirects::{REDIRECT_STUB_MARKER, fix_redirects_from_report};

#[tokio::test]
async fn crawl_automatically_rewrites_redirected_html_links_creates_stubs_and_passes_check() {
    let server = MockServer::start().await;
    let origin = server.uri();

    // Home links directly to the canonical page AND to a secondary page.
    let home_html = r#"<!doctype html>
<html>
<body>
    <a href="/condizionamento-e-climatizzatori-a-bologna.html">Canonical Condizionamento</a>
    <a href="/tubazioni.html">Tubazioni</a>
</body>
</html>"#;

    // Secondary page links to old redirected URLs (exact arredobagnomira scenario).
    let tubazioni_html = r#"<!doctype html>
<html>
<body>
    <a href="/condizionamento.html#preventivo">Old Condizionamento</a>
    <a href="/home.html">Old Home</a>
</body>
</html>"#;

    let condizionamento_html = r#"<!doctype html>
<html>
<body>
    <h1>Condizionamento e climatizzatori</h1>
    <a href="/">Home</a>
</body>
</html>"#;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(home_html, "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/tubazioni.html"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(tubazioni_html, "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/condizionamento-e-climatizzatori-a-bologna.html"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(condizionamento_html, "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/condizionamento.html"))
        .respond_with(
            ResponseTemplate::new(301)
                .insert_header("location", "/condizionamento-e-climatizzatori-a-bologna.html"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/home.html"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("config");
    config.link_mode = LinkMode::Relative;

    let (summary, report) = joomla2static::run_with_report(&config, None)
        .await
        .expect("crawl should succeed");

    assert_eq!(summary.pages.len(), 3);
    assert_eq!(summary.redirect_fix.redirects_mapped, 2);
    assert_eq!(summary.redirect_fix.links_rewritten, 2);
    assert_eq!(summary.redirect_fix.stubs_created, 2);
    assert_eq!(report.stats.redirect_links_rewritten, 2);
    assert_eq!(report.stats.redirect_stubs_created, 2);

    // Internal links in tubazioni.html were rewritten directly to canonical destinations.
    let tubazioni_saved = tokio::fs::read_to_string(temp_dir.path().join("tubazioni.html"))
        .await
        .expect("read tubazioni.html");
    assert!(
        tubazioni_saved
            .contains(r#"href="condizionamento-e-climatizzatori-a-bologna.html#preventivo""#)
    );
    assert!(tubazioni_saved.contains(r#"href="index.html""#));

    // Redirect stub files exist at the old URLs for bookmarks/external visits.
    let cond_stub = tokio::fs::read_to_string(temp_dir.path().join("condizionamento.html"))
        .await
        .expect("read condizionamento.html stub");
    assert!(cond_stub.contains(REDIRECT_STUB_MARKER));
    assert!(cond_stub.contains("condizionamento-e-climatizzatori-a-bologna.html"));

    let home_stub = tokio::fs::read_to_string(temp_dir.path().join("home.html"))
        .await
        .expect("read home.html stub");
    assert!(home_stub.contains(REDIRECT_STUB_MARKER));
    assert!(home_stub.contains(r#"url=index.html"#));

    // Offline --check verifies zero broken local links or assets.
    let check_report = check_static_site(temp_dir.path(), None)
        .await
        .expect("check should succeed");
    assert!(
        check_report.is_clean(),
        "expected clean site, found missing: {:?}",
        check_report.missing_targets
    );
}

#[tokio::test]
async fn crawl_respects_no_redirect_stubs_while_still_rewriting_links() {
    let server = MockServer::start().await;
    let origin = server.uri();

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<html><body><a href="/vecchia.html">Vecchia</a></body></html>"#,
            "text/html",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/vecchia.html"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/nuova.html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/nuova.html"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<html><body><h1>Nuova</h1></body></html>", "text/html"),
        )
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let mut config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("config");
    config.create_redirect_stubs = false;

    let summary = joomla2static::run(&config).await.expect("crawl ok");
    assert_eq!(summary.redirect_fix.links_rewritten, 1);
    assert_eq!(summary.redirect_fix.stubs_created, 0);

    let index_html = tokio::fs::read_to_string(temp_dir.path().join("index.html"))
        .await
        .expect("read index");
    assert!(index_html.contains(r#"href="/nuova.html""#));
    assert!(!temp_dir.path().join("vecchia.html").exists());

    let check_report = check_static_site(temp_dir.path(), None)
        .await
        .expect("check ok");
    assert!(check_report.is_clean());
}

#[tokio::test]
async fn offline_check_detects_fixable_redirects_and_fix_redirects_repairs_them() {
    let temp_dir = TempDir::new().expect("temp dir");
    let root = temp_dir.path();

    // Simulate an already-crawled site before redirect fixing was implemented.
    tokio::fs::write(
        root.join("index.html"),
        r#"<html><body><a href="condizionamento.html">Cond</a><a href="mancante.html">Broken</a></body></html>"#,
    )
    .await
    .expect("write index");
    tokio::fs::write(
        root.join("condizionamento-e-climatizzatori-a-bologna.html"),
        r#"<html><body><h1>Condizionamento</h1></body></html>"#,
    )
    .await
    .expect("write dest");

    let report_json = r#"{
  "start_url": "https://www.example.it/",
  "output_dir": "./dist",
  "link_mode": "relative",
  "duration_ms": 1000,
  "interrupted": false,
  "stats": {
    "pages_downloaded": 2,
    "assets_downloaded": 0,
    "assets_by_type": {},
    "total_bytes_written": 200,
    "sitemap_urls_loaded": 0,
    "broken_links_count": 1,
    "redirects_count": 1,
    "pages_with_forms_count": 0,
    "pages_with_dynamic_findings_count": 0,
    "generators_removed": 0,
    "base_tags_removed": 0,
    "csrf_tokens_removed": 0
  },
  "pages": [],
  "broken_links": [
    {
      "url": "https://www.example.it/mancante.html",
      "status": 404,
      "reason": "HTTP 404",
      "referrers": ["https://www.example.it/"]
    }
  ],
  "redirects": [
    {
      "from": "https://www.example.it/condizionamento.html",
      "to": "https://www.example.it/condizionamento-e-climatizzatori-a-bologna.html",
      "status": 200,
      "external": false
    }
  ],
  "pages_requiring_manual_review": []
}"#;
    tokio::fs::write(root.join("migration-report.json"), report_json)
        .await
        .expect("write report");

    // 1. Check before fix: detects both the fixable redirect and the genuine 404.
    let before = check_static_site(root, None).await.expect("check before");
    assert_eq!(before.missing_targets.len(), 2);
    assert_eq!(before.fixable_redirect_count(), 1);

    let cond = before
        .missing_targets
        .iter()
        .find(|m| m.target == "condizionamento.html")
        .expect("condizionamento missing");
    assert_eq!(cond.kind, LocalRefKind::PageLink);
    assert_eq!(
        cond.fixable_redirect_to.as_deref(),
        Some("condizionamento-e-climatizzatori-a-bologna.html")
    );

    let missing_404 = before
        .missing_targets
        .iter()
        .find(|m| m.target == "mancante.html")
        .expect("mancante missing");
    assert_eq!(missing_404.source_broken_status, Some(404));

    // 2. Run --fix-redirects offline (auto-detecting relative link_mode from JSON).
    let fix = fix_redirects_from_report(root, None, None, true)
        .await
        .expect("fix redirects");
    assert_eq!(fix.redirects_mapped, 1);
    assert_eq!(fix.links_rewritten, 1);
    assert_eq!(fix.stubs_created, 1);

    // 3. Check after fix: only the genuine source 404 remains.
    let after = check_static_site(root, None).await.expect("check after");
    assert_eq!(after.missing_targets.len(), 1);
    assert_eq!(after.missing_targets[0].target, "mancante.html");
    assert_eq!(after.fixable_redirect_count(), 0);
}

#[test]
fn cli_allows_check_and_fix_redirects_without_url() {
    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--fix-redirects",
        "--check",
        "--output",
        "./arredobagnomira",
    ])
    .expect("should parse --fix-redirects --check without --url");

    assert!(args.url.is_none());
    assert!(args.fix_redirects);
    assert!(args.check);
    assert!(!args.no_redirect_stubs);
    assert!(args.link_mode.is_none());
}
