use std::fs::{self, File};
use std::path::PathBuf;

use clap::Parser;
use regex::Regex;
use tempfile::TempDir;
use url::Url;
use zip::ZipArchive;

use joomla2static::cli::CliArgs;
use joomla2static::packager::{ZipConfig, package_site_zip};
use joomla2static::redirects::REDIRECT_STUB_MARKER;
use joomla2static::sitemap::{
    GenerateSitemapConfig, SITEMAP_FILENAME, generate_sitemap, parse_sitemap_xml,
};

#[test]
fn cli_allows_standalone_sitemap_generation_flags_without_url() {
    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--output",
        "./dist",
        "--generate-sitemap",
    ])
    .expect("standalone --generate-sitemap should parse without --url");
    assert!(args.url.is_none());
    assert!(args.generate_sitemap);
    assert!(args.sitemap_base_url.is_none());

    let args_base = CliArgs::try_parse_from([
        "joomla2static",
        "--output",
        "./dist",
        "--sitemap-base-url",
        "https://www.esempio.it",
    ])
    .expect("standalone --sitemap-base-url should parse without --url");
    assert!(args_base.url.is_none());
    assert!(!args_base.generate_sitemap);
    assert_eq!(
        args_base.sitemap_base_url.as_deref(),
        Some("https://www.esempio.it")
    );
}

#[tokio::test]
async fn generates_clean_search_console_sitemap_filtering_stubs_noindex_non_canonical_and_query_snapshots()
{
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("sito-statico");
    fs::create_dir_all(out_dir.join("servizi/consulenza")).unwrap();
    fs::create_dir_all(out_dir.join("vecchia-pagina")).unwrap();
    fs::create_dir_all(out_dir.join("_q_7c109a8ad10c")).unwrap();
    fs::create_dir_all(out_dir.join("blog/_q_a4b0d6ace345")).unwrap();
    fs::create_dir_all(out_dir.join("assets/css")).unwrap();

    // Minimal migration-report.json providing start_url (with a non-root path to verify origin extraction).
    fs::write(
        out_dir.join("migration-report.json"),
        r#"{
  "start_url": "https://www.esempio.it/index.php",
  "output_dir": "./sito-statico",
  "link_mode": "root-relative",
  "duration_ms": 100,
  "interrupted": false,
  "stats": {
    "pages_downloaded": 5,
    "assets_downloaded": 1,
    "assets_by_type": {},
    "total_bytes_written": 1000,
    "sitemap_urls_loaded": 0,
    "broken_links_count": 0,
    "redirects_count": 0,
    "pages_with_forms_count": 0,
    "pages_with_dynamic_findings_count": 0,
    "generators_removed": 0,
    "base_tags_removed": 0,
    "csrf_tokens_removed": 0
  },
  "pages": [],
  "broken_links": [],
  "redirects": [],
  "pages_requiring_manual_review": []
}"#,
    )
    .unwrap();
    fs::write(out_dir.join("migration-report.html"), "<html>Report</html>").unwrap();

    // Custom report pair inside output_dir must also be excluded.
    let custom_report = out_dir.join("custom-report.json");
    fs::write(&custom_report, fs::read(out_dir.join("migration-report.json")).unwrap()).unwrap();
    fs::write(out_dir.join("custom-report.html"), "<html>Custom</html>").unwrap();

    // 1. Homepage (self-canonical)
    fs::write(
        out_dir.join("index.html"),
        r#"<!doctype html><html><head><link rel="canonical" href="https://www.esempio.it/"></head><body>Home</body></html>"#,
    )
    .unwrap();

    // 2. Clean SEF directory page (self-canonical without trailing slash / without www -> still same page)
    fs::write(
        out_dir.join("servizi/consulenza/index.html"),
        r#"<!doctype html><html><head><link rel="canonical" href="https://esempio.it/servizi/consulenza"></head><body>Consulenza</body></html>"#,
    )
    .unwrap();

    // 3. Regular .html page with no canonical tag
    fs::write(
        out_dir.join("chi-siamo.html"),
        r#"<!doctype html><html><head><meta name="robots" content="index, follow"></head><body>Chi siamo</body></html>"#,
    )
    .unwrap();

    // 4. UTF-8 / special chars page (must be percent-encoded cleanly in <loc>)
    fs::write(
        out_dir.join("novità & offerte.html"),
        "<!doctype html><html><body>Novità</body></html>",
    )
    .unwrap();

    // 5. Excluded by user --exclude regex
    fs::write(
        out_dir.join("grazie.html"),
        "<!doctype html><html><body>Grazie</body></html>",
    )
    .unwrap();

    // 6. Redirect stub -> MUST BE SKIPPED
    fs::write(
        out_dir.join("vecchia-pagina/index.html"),
        format!(
            "{REDIRECT_STUB_MARKER}\n<!doctype html><meta http-equiv=\"refresh\" content=\"0; url=/chi-siamo.html\">"
        ),
    )
    .unwrap();

    // 7. noindex via robots -> MUST BE SKIPPED
    fs::write(
        out_dir.join("nascosta.html"),
        r#"<!doctype html><html><head><meta name="robots" content="noindex,nofollow"></head><body>Hidden</body></html>"#,
    )
    .unwrap();

    // 8. none via googlebot -> MUST BE SKIPPED
    fs::write(
        out_dir.join("privata.html"),
        r#"<!doctype html><html><head><meta name="googlebot" content="none"></head><body>Private</body></html>"#,
    )
    .unwrap();

    // 9. Duplicate page with canonical pointing elsewhere on same site -> MUST BE SKIPPED
    fs::write(
        out_dir.join("newsblog.html"),
        r#"<!doctype html><html><head><link rel="canonical" href="https://www.esempio.it/chi-siamo.html"></head><body>Dup</body></html>"#,
    )
    .unwrap();

    // 10. Cross-domain canonical -> MUST BE SKIPPED
    fs::write(
        out_dir.join("syndicated.html"),
        r#"<!doctype html><html><head><link rel="canonical" href="https://altro-dominio.org/originale"></head><body>Ext</body></html>"#,
    )
    .unwrap();

    // 11. Synthetic query-string snapshot folders -> MUST BE SKIPPED
    fs::write(
        out_dir.join("_q_7c109a8ad10c/index.html"),
        "<!doctype html><html><body>Query 1</body></html>",
    )
    .unwrap();
    fs::write(
        out_dir.join("blog/_q_a4b0d6ace345/index.html"),
        "<!doctype html><html><body>Query 2</body></html>",
    )
    .unwrap();

    // Non-HTML asset -> ignored
    fs::write(out_dir.join("assets/css/style.css"), "body{}").unwrap();

    let cfg = GenerateSitemapConfig {
        output_dir: out_dir.clone(),
        base_url_override: None,
        fallback_site_url: None,
        report_path: Some(custom_report),
        exclude_patterns: vec![Regex::new(r"^/grazie\.html$").unwrap()],
    };

    let summary = generate_sitemap(&cfg).await.unwrap();
    assert_eq!(summary.sitemap_path, out_dir.join(SITEMAP_FILENAME));
    assert_eq!(summary.base_url, "https://www.esempio.it");
    assert!(summary.part_files.is_empty());
    assert_eq!(summary.urls_included, 4);
    assert_eq!(summary.skipped_redirect_stubs, 1);
    assert_eq!(summary.skipped_noindex, 2);
    assert_eq!(summary.skipped_non_canonical, 2);
    assert_eq!(summary.skipped_query_snapshots, 2);
    assert_eq!(summary.skipped_excluded, 1);

    let xml_str = fs::read_to_string(&summary.sitemap_path).unwrap();
    assert!(xml_str.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml_str.contains("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">"));
    assert!(xml_str.contains("<lastmod>"));
    assert!(xml_str.contains("&amp;"));

    // Round-trip parse with our own XML parser.
    let source = Url::parse("https://www.esempio.it/sitemap.xml").unwrap();
    let parsed = parse_sitemap_xml(xml_str.as_bytes(), &source).unwrap();
    assert_eq!(
        parsed.urls,
        vec![
            "https://www.esempio.it/",
            "https://www.esempio.it/chi-siamo.html",
            "https://www.esempio.it/novit%C3%A0%20&%20offerte.html",
            "https://www.esempio.it/servizi/consulenza/",
        ]
    );

    // Packaging into production ZIP must include the newly generated sitemap.xml.
    let zip_summary = package_site_zip(&ZipConfig {
        output_dir: out_dir.clone(),
        zip_name: Some(PathBuf::from("deploy.zip")),
        report_path: None,
    })
    .await
    .unwrap();
    let mut archive = ZipArchive::new(File::open(&zip_summary.zip_path).unwrap()).unwrap();
    assert!(
        archive.by_name("sitemap.xml").is_ok(),
        "production ZIP should contain sitemap.xml at archive root"
    );
}

#[tokio::test]
async fn supports_sitemap_base_url_override_subpath_and_index_canonical_fallback() {
    // Case 1: domain migration with --sitemap-base-url including a subpath, while HTML still
    // carries canonical URLs from the old domain recorded in migration-report.json.
    let tmp = TempDir::new().unwrap();
    let site_dir = tmp.path().join("migrazione");
    fs::create_dir_all(&site_dir).unwrap();
    fs::write(
        site_dir.join("migration-report.json"),
        r#"{
  "start_url": "https://vecchio-sito.it/",
  "output_dir": "./migrazione",
  "link_mode": "root-relative",
  "duration_ms": 10,
  "interrupted": false,
  "stats": {
    "pages_downloaded": 2,
    "assets_downloaded": 0,
    "assets_by_type": {},
    "total_bytes_written": 100,
    "sitemap_urls_loaded": 0,
    "broken_links_count": 0,
    "redirects_count": 0,
    "pages_with_forms_count": 0,
    "pages_with_dynamic_findings_count": 0,
    "generators_removed": 0,
    "base_tags_removed": 0,
    "csrf_tokens_removed": 0
  },
  "pages": [],
  "broken_links": [],
  "redirects": [],
  "pages_requiring_manual_review": []
}"#,
    )
    .unwrap();
    fs::write(
        site_dir.join("index.html"),
        r#"<html><head><link rel="canonical" href="https://vecchio-sito.it/"></head><body>Home</body></html>"#,
    )
    .unwrap();
    fs::write(
        site_dir.join("contatti.html"),
        r#"<html><head><link rel="canonical" href="https://vecchio-sito.it/contatti.html"></head><body>Contatti</body></html>"#,
    )
    .unwrap();

    let summary = generate_sitemap(&GenerateSitemapConfig {
        output_dir: site_dir.clone(),
        base_url_override: Some("https://nuovo-sito.it/archivio/".to_string()),
        fallback_site_url: None,
        report_path: None,
        exclude_patterns: Vec::new(),
    })
    .await
    .unwrap();

    assert_eq!(summary.base_url, "https://nuovo-sito.it/archivio");
    let source = Url::parse("https://nuovo-sito.it/archivio/sitemap.xml").unwrap();
    let parsed = parse_sitemap_xml(&fs::read(&summary.sitemap_path).unwrap(), &source).unwrap();
    assert_eq!(
        parsed.urls,
        vec![
            "https://nuovo-sito.it/archivio/",
            "https://nuovo-sito.it/archivio/contatti.html",
        ]
    );

    // Case 2: no migration-report.json, falls back to canonical in index.html.
    let tmp_fallback = TempDir::new().unwrap();
    fs::write(
        tmp_fallback.path().join("index.html"),
        r#"<html><head><link rel="canonical" href="https://fallback.example.com/"></head><body>Home</body></html>"#,
    )
    .unwrap();
    let fallback_summary = generate_sitemap(&GenerateSitemapConfig {
        output_dir: tmp_fallback.path().to_path_buf(),
        base_url_override: None,
        fallback_site_url: None,
        report_path: None,
        exclude_patterns: Vec::new(),
    })
    .await
    .unwrap();
    assert_eq!(fallback_summary.base_url, "https://fallback.example.com");
    assert_eq!(fallback_summary.urls_included, 1);

    // Case 3: no migration-report.json, no base URL, no canonical in index.html -> clear error.
    let tmp_err = TempDir::new().unwrap();
    fs::write(tmp_err.path().join("index.html"), "<html><body>Home</body></html>").unwrap();
    let err = generate_sitemap(&GenerateSitemapConfig {
        output_dir: tmp_err.path().to_path_buf(),
        base_url_override: None,
        fallback_site_url: None,
        report_path: None,
        exclude_patterns: Vec::new(),
    })
    .await
    .expect_err("should fail cleanly when base URL cannot be determined");
    assert!(
        err.to_string().contains("--sitemap-base-url"),
        "error should guide user to pass --sitemap-base-url: {err}"
    );
}
