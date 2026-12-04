//! Integration tests for Step 5: `migration-report.json` export, asset breakdown,
//! graceful shutdown (partial report), and percent-encoded filename hardening.

use tempfile::TempDir;
use tokio::sync::watch;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cli::Config;
use joomla2static::reporter::MigrationReport;

#[tokio::test]
async fn generates_complete_migration_report_json_with_all_sections() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let home_html = format!(
        r#"<!doctype html>
<html>
<head>
    <base href="{origin}/">
    <meta name="generator" content="Joomla! - Open Source Content Management">
    <link rel="stylesheet" href="/templates/site/css/main.css">
</head>
<body>
    <img src="/images/foto%20team.jpg" alt="Team">
    <a href="/contatti">Contatti</a>
    <a href="/pagina-404">Broken 404</a>
    <a href="/errore-500">Broken 500</a>
    <a href="/go-external">External redirect</a>
</body>
</html>"#
    );

    let contatti_html = r#"<!doctype html>
<html>
<body>
    <a href="/pagina-404">Same broken 404</a>
    <form id="contatti" action="/index.php?option=com_contact" method="post">
        <input type="hidden" name="0123456789abcdef0123456789abcdef" value="1">
    </form>
    <script>fetch('/index.php?option=com_ajax&module=mailer');</script>
</body>
</html>"#;

    let main_css = r#"
@font-face {
    font-family: 'Brand';
    src: url('../fonts/brand.woff2') format('woff2');
}
"#;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(home_html, "text/html; charset=utf-8"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/contatti"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(contatti_html, "text/html"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/css/main.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(main_css, "text/css"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/templates/site/fonts/brand.woff2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"WOFF2".to_vec(), "font/woff2"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/images/foto%20team.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"JPGDATA".to_vec(), "image/jpeg"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/pagina-404"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/errore-500"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Server Error"))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/go-external"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "https://external.example.org/"),
        )
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("config");

    let (_summary, report) = joomla2static::run_with_report(&config, None)
        .await
        .expect("crawl with report should succeed");

    // Verify JSON file was written and round-trips cleanly
    let report_file = temp_dir.path().join("migration-report.json");
    assert!(report_file.exists());
    let raw_json = tokio::fs::read_to_string(&report_file)
        .await
        .expect("read report json");
    let parsed: MigrationReport =
        serde_json::from_str(&raw_json).expect("valid migration-report.json");

    assert!(!parsed.interrupted);
    assert_eq!(parsed.stats.pages_downloaded, 2);
    assert_eq!(parsed.stats.assets_downloaded, 3);
    assert_eq!(parsed.stats.assets_by_type.get("css"), Some(&1));
    assert_eq!(parsed.stats.assets_by_type.get("fonts"), Some(&1));
    assert_eq!(parsed.stats.assets_by_type.get("images"), Some(&1));
    assert_eq!(parsed.stats.generators_removed, 1);
    assert_eq!(parsed.stats.base_tags_removed, 1);
    assert_eq!(parsed.stats.csrf_tokens_removed, 1);
    assert_eq!(parsed.stats.broken_links_count, 2);
    assert_eq!(parsed.stats.redirects_count, 1);
    assert_eq!(parsed.stats.pages_with_forms_count, 1);
    assert_eq!(parsed.stats.pages_with_dynamic_findings_count, 1);
    assert_eq!(parsed.pages_requiring_manual_review.len(), 1);
    assert_eq!(report.stats.pages_downloaded, parsed.stats.pages_downloaded);

    // Check 404 has 2 referrers and 500 has 1 referrer
    let broken_404 = parsed
        .broken_links
        .iter()
        .find(|b| b.status == Some(404))
        .expect("404 entry");
    assert_eq!(broken_404.referrers.len(), 2);

    let broken_500 = parsed
        .broken_links
        .iter()
        .find(|b| b.status == Some(500))
        .expect("500 entry");
    assert_eq!(broken_500.referrers.len(), 1);

    // External redirect recorded as external = true
    assert!(parsed.redirects[0].external);
    assert_eq!(parsed.redirects[0].to, "https://external.example.org/");

    // Percent-encoded filename saved decoded on disk and encoded in HTML
    assert!(temp_dir.path().join("images/foto team.jpg").exists());
    let home_saved = tokio::fs::read_to_string(temp_dir.path().join("index.html"))
        .await
        .expect("read index.html");
    assert!(home_saved.contains(r#"src="/images/foto%20team.jpg""#));

    // Verify human-readable migration-report.html was also generated automatically
    let html_report_file = temp_dir.path().join("migration-report.html");
    assert!(html_report_file.exists());
    let html_report = tokio::fs::read_to_string(&html_report_file)
        .await
        .expect("read migration-report.html");
    assert!(html_report.contains("Report Migrazione"));
    assert!(html_report.contains("/index.php?option=com_contact"));
    assert!(html_report.contains("/pagina-404"));
    assert!(html_report.contains("/errore-500"));
}

#[tokio::test]
async fn writes_partial_report_on_graceful_shutdown() {
    let server = MockServer::start().await;
    let origin = server.uri();

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("<html><body>Home</body></html>", "text/html"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let start_url = Url::parse(&format!("{origin}/")).expect("valid url");
    let config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("config");

    // Pre-trigger shutdown before loop starts to deterministically test graceful interruption.
    let (tx, rx) = watch::channel(true);
    drop(tx);

    let (_summary, report) = joomla2static::run_with_report(&config, Some(rx))
        .await
        .expect("interrupted crawl should return partial report without error");

    assert!(report.interrupted);
    assert!(temp_dir.path().join("migration-report.json").exists());
}
