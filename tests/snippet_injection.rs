//! Integration tests for idempotent HTML snippet injection (`--inject-head`,
//! `--inject-body-start`, `--inject-body-end`), skipping reports and redirect stubs.

use clap::Parser;
use tempfile::TempDir;

use joomla2static::cli::CliArgs;
use joomla2static::injector::{InjectConfig, inject_snippets_in_site};
use joomla2static::redirects::REDIRECT_STUB_MARKER;

#[tokio::test]
async fn injects_gtm_and_footer_snippets_across_site_skipping_stubs_and_report() {
    let site_dir = TempDir::new().expect("site dir");
    let snip_dir = TempDir::new().expect("snippets dir");
    let root = site_dir.path();

    // Real pages (root + subdir)
    tokio::fs::write(
        root.join("index.html"),
        "<!doctype html><html><head><title>Home</title></head><body><h1>Home</h1></body></html>",
    )
    .await
    .unwrap();
    tokio::fs::create_dir_all(root.join("servizi")).await.unwrap();
    tokio::fs::write(
        root.join("servizi/index.html"),
        "<!doctype html><html><head><title>Servizi</title></head><body class=\"inner\"><h1>Servizi</h1></body></html>",
    )
    .await
    .unwrap();

    // Redirect stub (must be skipped)
    let stub_content = format!(
        "<!DOCTYPE html>\n{REDIRECT_STUB_MARKER}\n<html><head></head><body><a href=\"/\">Go</a></body></html>"
    );
    tokio::fs::write(root.join("old.html"), &stub_content)
        .await
        .unwrap();

    // migration-report.html (must be skipped)
    let report_content = "<!doctype html><html><head><title>Report</title></head><body>Report</body></html>";
    tokio::fs::write(root.join("migration-report.html"), report_content)
        .await
        .unwrap();

    // Snippet files
    let gtm_head = snip_dir.path().join("gtm-head.html");
    let gtm_body = snip_dir.path().join("gtm-body.html");
    let chat_footer = snip_dir.path().join("chat.html");

    tokio::fs::write(&gtm_head, "<script>/* GTM-TEST1 */</script>")
        .await
        .unwrap();
    tokio::fs::write(
        &gtm_body,
        "<noscript><iframe src=\"https://www.googletagmanager.com/ns.html?id=GTM-TEST1\"></iframe></noscript>",
    )
    .await
    .unwrap();
    tokio::fs::write(&chat_footer, "<script src=\"https://cdn.example/chat.js\" async></script>")
        .await
        .unwrap();

    let cfg = InjectConfig {
        output_dir: root.to_path_buf(),
        head_files: vec![gtm_head.clone()],
        body_start_files: vec![gtm_body.clone()],
        body_end_files: vec![chat_footer.clone()],
    };

    // Pass 1: injects into both real pages, skips stub and migration-report.html
    let summary1 = inject_snippets_in_site(&cfg).await.expect("inject pass 1");
    assert_eq!(summary1.html_files_scanned, 2);
    assert_eq!(summary1.html_files_updated, 2);
    assert_eq!(summary1.stubs_skipped, 1);

    for page in ["index.html", "servizi/index.html"] {
        let html = tokio::fs::read_to_string(root.join(page)).await.unwrap();
        assert!(html.contains("/* GTM-TEST1 */"));
        assert!(html.contains("ns.html?id=GTM-TEST1"));
        assert!(html.contains("cdn.example/chat.js"));
    }

    // Stub and report untouched
    assert_eq!(
        tokio::fs::read_to_string(root.join("old.html")).await.unwrap(),
        stub_content
    );
    assert_eq!(
        tokio::fs::read_to_string(root.join("migration-report.html"))
            .await
            .unwrap(),
        report_content
    );

    // Pass 2 (same files): 100% idempotent, 0 files rewritten
    let summary2 = inject_snippets_in_site(&cfg).await.expect("inject pass 2");
    assert_eq!(summary2.html_files_scanned, 2);
    assert_eq!(summary2.html_files_updated, 0);

    // Pass 3 (update GTM head only): replaces old head, preserves body snippets
    tokio::fs::write(&gtm_head, "<script>/* GTM-TEST2 */</script>")
        .await
        .unwrap();
    let update_cfg = InjectConfig {
        output_dir: root.to_path_buf(),
        head_files: vec![gtm_head.clone()],
        body_start_files: Vec::new(),
        body_end_files: Vec::new(),
    };
    let summary3 = inject_snippets_in_site(&update_cfg)
        .await
        .expect("inject pass 3");
    assert_eq!(summary3.html_files_updated, 2);

    let index_after = tokio::fs::read_to_string(root.join("index.html"))
        .await
        .unwrap();
    assert!(!index_after.contains("GTM-TEST1 */"));
    assert_eq!(index_after.matches("GTM-TEST2").count(), 1);
    assert!(index_after.contains("cdn.example/chat.js"));

    // Pass 4 (empty file for body-end): removes footer snippet cleanly
    let empty_file = snip_dir.path().join("empty.html");
    tokio::fs::write(&empty_file, "   \n").await.unwrap();
    let remove_cfg = InjectConfig {
        output_dir: root.to_path_buf(),
        head_files: Vec::new(),
        body_start_files: Vec::new(),
        body_end_files: vec![empty_file],
    };
    let summary4 = inject_snippets_in_site(&remove_cfg)
        .await
        .expect("inject pass 4");
    assert_eq!(summary4.html_files_updated, 2);

    let index_removed = tokio::fs::read_to_string(root.join("index.html"))
        .await
        .unwrap();
    assert!(!index_removed.contains("cdn.example/chat.js"));
    assert!(index_removed.contains("GTM-TEST2"));
}

#[test]
fn cli_allows_standalone_inject_flags_without_url() {
    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--inject-head",
        "./gtm-head.html",
        "--inject-body-start",
        "./gtm-body.html",
        "--inject-body-end",
        "./cookie.html",
        "--output",
        "./arredobagnomira",
    ])
    .expect("should parse --inject-* without --url");

    assert!(args.url.is_none());
    assert_eq!(args.inject_head.len(), 1);
    assert_eq!(args.inject_body_start.len(), 1);
    assert_eq!(args.inject_body_end.len(), 1);
}
