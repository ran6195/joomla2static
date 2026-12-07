use std::fs;

use clap::Parser;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cleaner::{CleanJoomlaConfig, clean_joomla_artifacts_in_site};
use joomla2static::cli::{CliArgs, Config};
use joomla2static::redirects::REDIRECT_STUB_MARKER;

#[test]
fn cli_allows_standalone_clean_joomla_without_url() {
    let args = CliArgs::try_parse_from(["joomla2static", "--output", "./dist", "--clean-joomla"])
        .expect("standalone --clean-joomla should parse without --url");
    assert!(args.url.is_none());
    assert!(args.clean_joomla);
}

#[tokio::test]
async fn offline_clean_joomla_strips_4seo_and_keepalive_skipping_report_and_stubs() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("prodotti")).unwrap();
    fs::create_dir_all(root.join("vecchio")).unwrap();

    fs::write(
        root.join("index.html"),
        r#"<!doctype html><html><head>
<meta property="og:title" content="Home" class="4SEO_ogp_tag">
<script src="/media/system/js/keepalive.min.js"></script>
</head><body>
<h1>Home</h1>
<noscript class="4SEO_cron"><img src="https://example.com/index.php/_wblapi?nolangfilter=1&_wblapi=/forseo/v1/cron/image/"></noscript>
<script class="4SEO_cron">setTimeout(function(){},3000);</script>
<script class="4SEO_performance_probe">var forseoPerfProbeEndpoint='...';</script>
</body></html>"#,
    )
    .unwrap();

    fs::write(
        root.join("prodotti/index.html"),
        r#"<!doctype html><html><body><h1>Prodotti</h1>
<img src="https://example.com/index.php/_wblapi?_wblapi=/forseo/v1/cron/image/123.svg">
</body></html>"#,
    )
    .unwrap();

    // Must not touch migration-report.html or redirect stubs.
    let report_html = "<html><body><script class=\"4SEO_cron\">keep-in-report</script></body></html>";
    fs::write(root.join("migration-report.html"), report_html).unwrap();

    let stub_html = format!("{REDIRECT_STUB_MARKER}\n<html><head><link rel=\"canonical\" href=\"/prodotti/\"></head></html>");
    fs::write(root.join("vecchio/index.html"), &stub_html).unwrap();

    let cfg = CleanJoomlaConfig {
        output_dir: root.to_path_buf(),
        report_path: None,
    };

    let summary = clean_joomla_artifacts_in_site(&cfg).await.unwrap();
    assert_eq!(summary.html_files_scanned, 2);
    assert_eq!(summary.html_files_updated, 2);
    assert_eq!(summary.fourseo_elements_removed, 4);
    assert_eq!(summary.keepalive_scripts_removed, 1);

    let index_out = fs::read_to_string(root.join("index.html")).unwrap();
    assert!(!index_out.contains("4SEO_cron"));
    assert!(!index_out.contains("4SEO_performance_probe"));
    assert!(!index_out.contains("keepalive.min.js"));
    assert!(index_out.contains("4SEO_ogp_tag"));

    let prod_out = fs::read_to_string(root.join("prodotti/index.html")).unwrap();
    assert!(!prod_out.contains("_wblapi"));

    assert_eq!(fs::read_to_string(root.join("migration-report.html")).unwrap(), report_html);
    assert_eq!(fs::read_to_string(root.join("vecchio/index.html")).unwrap(), stub_html);

    // Idempotent on second run.
    let again = clean_joomla_artifacts_in_site(&cfg).await.unwrap();
    assert_eq!(again.html_files_updated, 0);
    assert_eq!(again.total_removed(), 0);
}

#[tokio::test]
async fn live_crawl_automatically_strips_4seo_cron_probe_and_keepalive() {
    let server = MockServer::start().await;

    let home_html = format!(
        r#"<!doctype html>
<html>
<head>
  <meta property="og:title" content="Test Site" class="4SEO_ogp_tag">
  <script src="/media/system/js/keepalive.min.js"></script>
  <script src="/assets/app.js"></script>
</head>
<body>
  <h1>Home</h1>
  <noscript class="4SEO_cron">
    <img src="{}/index.php/_wblapi?nolangfilter=1&_wblapi=/forseo/v1/cron/image/">
  </noscript>
  <script class="4SEO_cron">setTimeout(function(){{}}, 3000);</script>
  <script class="4SEO_performance_probe">var forseoPerfProbeEndpoint = '{}/index.php/_wblapi';</script>
</body>
</html>"#,
        server.uri(),
        server.uri()
    );

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(home_html, "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/assets/app.js"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("console.log('ok');", "application/javascript"),
        )
        .mount(&server)
        .await;

    // Ensure neither keepalive.min.js nor _wblapi are ever requested by the crawler.
    Mock::given(method("GET"))
        .and(path("/media/system/js/keepalive.min.js"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let cfg = Config::new(Url::parse(&server.uri()).unwrap(), tmp.path().to_path_buf()).unwrap();
    let summary = joomla2static::run(&cfg).await.unwrap();
    assert_eq!(summary.pages.len(), 1);
    assert_eq!(summary.broken_links.len(), 0);

    let saved = fs::read_to_string(tmp.path().join("index.html")).unwrap();
    assert!(!saved.contains("4SEO_cron"));
    assert!(!saved.contains("4SEO_performance_probe"));
    assert!(!saved.contains("_wblapi"));
    assert!(!saved.contains("keepalive.min.js"));
    assert!(saved.contains(r#"class="4SEO_ogp_tag""#));
    assert!(saved.contains(r#"src="/assets/app.js""#));
}
