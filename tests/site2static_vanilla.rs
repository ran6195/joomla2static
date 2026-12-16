use std::fs;

use clap::Parser;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::checker::check_static_site;
use joomla2static::cli::{Config, DynamicPageMapping, SiteCliArgs, SiteProfile};
use joomla2static::sitemap::{GenerateSitemapConfig, generate_sitemap, parse_sitemap_xml};

#[test]
fn site2static_cli_uses_vanilla_defaults_and_omits_joomla_only_flags() {
    let args = SiteCliArgs::try_parse_from([
        "site2static",
        "--url",
        "https://example.com",
        "--output",
        "./dist",
        "--generate-sitemap",
        "--zip",
    ])
    .expect("site2static args should parse");

    assert_eq!(args.dynamic_pages, DynamicPageMapping::Html);
    assert!(args.user_agent.starts_with("site2static/"));
    assert!(args.generate_sitemap);
    assert!(args.zip);

    let cfg = Config::try_from(args).expect("valid config");
    assert_eq!(cfg.tool_name, "site2static");
    assert_eq!(cfg.profile, SiteProfile::Generic);
    assert_eq!(cfg.dynamic_page_mapping, DynamicPageMapping::Html);
    assert!(
        cfg.exclude_patterns.is_empty(),
        "site2static must not apply Joomla default excludes"
    );

    // Joomla-only flags must not exist on site2static CLI.
    assert!(
        SiteCliArgs::try_parse_from(["site2static", "--clean-joomla", "--output", "./dist"])
            .is_err()
    );
    assert!(
        SiteCliArgs::try_parse_from([
            "site2static",
            "--url",
            "https://example.com",
            "--no-default-excludes"
        ])
        .is_err()
    );

    // Standalone maintenance flags work without --url.
    let standalone = SiteCliArgs::try_parse_from([
        "site2static",
        "--generate-sitemap",
        "--check",
        "--zip",
        "--output",
        "./dist",
    ])
    .expect("standalone flags should parse without --url");
    assert!(standalone.url.is_none());
}

#[tokio::test]
async fn crawls_generic_php_asp_site_rewrites_extensions_checks_and_builds_sitemap() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"<!doctype html>
<html lang="it">
<head>
  <meta charset="utf-8">
  <base href="{}/">
  <meta name="generator" content="Custom Static Builder 1.0">
  <link rel="stylesheet" href="/css/main.css">
</head>
<body>
  <nav>
    <a href="/chi-siamo.php">Chi siamo</a>
    <a href="/servizi/index.php">Servizi</a>
    <a href="/prodotti.aspx">Prodotti</a>
    <a href="/component/gallery">Galleria</a>
    <a href="/vecchia.php">Vecchia pagina</a>
  </nav>
  <form action="/invia.php" method="post">
    <input type="text" name="email" required>
    <input type="hidden" name="_token" value="laravel-secret-token">
    <input type="hidden" name="csrfmiddlewaretoken" value="django-secret-token">
    <input type="hidden" name="source" value="homepage">
    <button type="submit">Invia</button>
  </form>
  <script>fetch('/api/newsletter');</script>
</body>
</html>"#,
                server.uri()
            ),
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/chi-siamo.php"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><h1>Chi siamo</h1><a href="/index.php">Home</a></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/servizi/index.php"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><h1>Servizi</h1></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/prodotti.aspx"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><h1>Prodotti</h1></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    // On Joomla this path is excluded by default, on site2static it must be crawled normally!
    Mock::given(method("GET"))
        .and(path("/component/gallery"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><h1>Galleria</h1></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    // Redirect from old .php URL to new .php URL.
    Mock::given(method("GET"))
        .and(path("/vecchia.php"))
        .respond_with(
            ResponseTemplate::new(301).insert_header("location", "/chi-siamo.php"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/css/main.css"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("body { color: #222; }", "text/css"))
        .mount(&server)
        .await;

    let out_dir = TempDir::new().unwrap();
    let start_url = Url::parse(&server.uri()).unwrap();
    let cfg = Config::new_generic(start_url, out_dir.path().to_path_buf()).unwrap();

    let (_summary, report) = joomla2static::run_with_report(&cfg, None).await.unwrap();

    // 1. Dynamic extensions cleanly mapped to `.html` / clean index files.
    assert!(out_dir.path().join("index.html").is_file());
    assert!(out_dir.path().join("chi-siamo.html").is_file());
    assert!(out_dir.path().join("servizi/index.html").is_file());
    assert!(out_dir.path().join("prodotti.html").is_file());
    assert!(out_dir.path().join("component/gallery/index.html").is_file());
    assert!(out_dir.path().join("vecchia.html").is_file()); // redirect stub!

    // 2. HTML rewriting & generic cleanup assertions.
    let index_html = fs::read_to_string(out_dir.path().join("index.html")).unwrap();
    assert!(index_html.contains(r#"href="/chi-siamo.html""#));
    assert!(index_html.contains(r#"href="/servizi/""#));
    assert!(index_html.contains(r#"href="/prodotti.html""#));
    assert!(index_html.contains(r#"href="/component/gallery/""#));
    assert!(!index_html.contains("<base "));
    assert!(
        index_html.contains("Custom Static Builder 1.0"),
        "generic profile should preserve non-Joomla generator meta"
    );
    assert!(!index_html.contains("_token"));
    assert!(!index_html.contains("csrfmiddlewaretoken"));
    assert!(index_html.contains(r#"name="source" value="homepage""#));

    // Redirect link on homepage was rewritten to `/chi-siamo.html`.
    assert!(!index_html.contains("/vecchia.html"));
    assert!(!index_html.contains("/vecchia.php"));

    // 3. Report metadata & neutral branding.
    assert_eq!(report.tool_name, "site2static");
    assert_eq!(report.site_profile, "generic");
    assert_eq!(report.dynamic_page_mapping, "html");
    assert_eq!(report.stats.csrf_tokens_removed, 2);
    assert_eq!(report.stats.base_tags_removed, 1);

    let index_review = report
        .pages_requiring_manual_review
        .iter()
        .find(|p| p.relative_path == "index.html")
        .expect("homepage should appear in manual review");
    assert!(
        index_review
            .dynamic_findings
            .iter()
            .any(|f| f.kind == "dynamic-form-handler")
    );
    assert!(
        index_review
            .dynamic_findings
            .iter()
            .any(|f| f.kind == "api-endpoint")
    );
    assert!(
        index_review
            .dynamic_findings
            .iter()
            .any(|f| f.kind == "ajax-call")
    );

    let report_html = fs::read_to_string(out_dir.path().join("migration-report.html")).unwrap();
    assert!(report_html.contains("<code>site2static</code>"));
    assert!(report_html.contains("Pulizia HTML"));
    assert!(!report_html.contains("Pulizia Joomla"));

    // 4. Offline --check passes with 0 broken links.
    let check = check_static_site(out_dir.path(), None).await.unwrap();
    assert!(
        check.is_clean(),
        "expected clean static site check, got missing: {:?}",
        check.missing_targets
    );

    // 5. Generated Search Console sitemap.xml includes all 5 real pages and skips the redirect stub.
    let sitemap_summary = generate_sitemap(&GenerateSitemapConfig {
        output_dir: out_dir.path().to_path_buf(),
        base_url_override: Some("https://www.esempio-vanilla.it".to_string()),
        fallback_site_url: None,
        report_path: None,
        exclude_patterns: Vec::new(),
    })
    .await
    .unwrap();
    assert_eq!(sitemap_summary.urls_included, 5);
    assert_eq!(sitemap_summary.skipped_redirect_stubs, 1);

    let source = Url::parse("https://www.esempio-vanilla.it/sitemap.xml").unwrap();
    let parsed = parse_sitemap_xml(&fs::read(&sitemap_summary.sitemap_path).unwrap(), &source).unwrap();
    assert_eq!(
        parsed.urls,
        vec![
            "https://www.esempio-vanilla.it/",
            "https://www.esempio-vanilla.it/chi-siamo.html",
            "https://www.esempio-vanilla.it/component/gallery/",
            "https://www.esempio-vanilla.it/prodotti.html",
            "https://www.esempio-vanilla.it/servizi/",
        ]
    );
}

#[tokio::test]
async fn supports_directory_dynamic_page_mapping_for_extensionless_urls() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><a href="/contatti.php">Contatti</a></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/contatti.php"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!doctype html><html><body><h1>Contatti</h1></body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    let out_dir = TempDir::new().unwrap();
    let mut cfg =
        Config::new_generic(Url::parse(&server.uri()).unwrap(), out_dir.path().to_path_buf())
            .unwrap();
    cfg.dynamic_page_mapping = DynamicPageMapping::Dir;

    joomla2static::run_with_report(&cfg, None).await.unwrap();

    assert!(out_dir.path().join("contatti/index.html").is_file());
    let index_html = fs::read_to_string(out_dir.path().join("index.html")).unwrap();
    assert!(index_html.contains(r#"href="/contatti/""#));

    let check = check_static_site(out_dir.path(), None).await.unwrap();
    assert!(check.is_clean());
}
