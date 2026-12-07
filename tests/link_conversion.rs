use std::fs;

use clap::Parser;
use tempfile::TempDir;

use joomla2static::checker::check_static_site;
use joomla2static::cli::{CliArgs, LinkMode};
use joomla2static::converter::{ConvertLinksConfig, convert_site_links};
use joomla2static::redirects::REDIRECT_STUB_MARKER;

#[test]
fn cli_allows_standalone_convert_links_without_url() {
    let args = CliArgs::try_parse_from(["joomla2static", "--output", "./dist", "--convert-links"])
        .expect("standalone --convert-links should parse without --url");
    assert!(args.url.is_none());
    assert!(args.convert_links);
    assert!(args.link_mode.is_none());

    let args_rel = CliArgs::try_parse_from([
        "joomla2static",
        "--output",
        "./dist",
        "--convert-links",
        "--link-mode",
        "relative",
    ])
    .expect("standalone --convert-links --link-mode relative should parse");
    assert_eq!(args_rel.link_mode, Some(LinkMode::Relative));
}

#[tokio::test]
async fn converts_relative_site_to_root_relative_updates_stubs_and_report_and_passes_check() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    fs::create_dir_all(root.join("prodotti/bagno")).unwrap();
    fs::create_dir_all(root.join("contatti")).unwrap();
    fs::create_dir_all(root.join("vecchio")).unwrap();
    fs::create_dir_all(root.join("assets/css")).unwrap();
    fs::create_dir_all(root.join("assets/fonts")).unwrap();
    fs::create_dir_all(root.join("images")).unwrap();

    fs::write(
        root.join("index.html"),
        r#"<!doctype html><html><head><link rel="stylesheet" href="assets/css/site.css"></head><body><a href="prodotti/bagno/index.html">Bagno</a><img src="images/logo.png"></body></html>"#,
    )
    .unwrap();

    fs::write(
        root.join("prodotti/bagno/index.html"),
        r#"<!doctype html><html><head><link rel="stylesheet" href="../../assets/css/site.css"></head><body><a href="../../index.html">Home</a><a href="../../contatti/index.html#form">Contatti</a><img src="../../images/logo.png"></body></html>"#,
    )
    .unwrap();

    fs::write(
        root.join("contatti/index.html"),
        r#"<!doctype html><html><body><a href="../index.html">Home</a></body></html>"#,
    )
    .unwrap();

    // Redirect stub generated in relative mode.
    fs::write(
        root.join("vecchio/index.html"),
        format!(
            r#"<!DOCTYPE html>
{REDIRECT_STUB_MARKER}
<html lang="it">
<head>
<meta charset="utf-8">
<title>Reindirizzamento...</title>
<link rel="canonical" href="../contatti/index.html">
<meta http-equiv="refresh" content="0; url=../contatti/index.html">
<script>window.location.replace("../contatti/index.html" + window.location.hash);</script>
</head>
<body>
<p>Reindirizzamento in corso verso <a href="../contatti/index.html">../contatti/index.html</a>...</p>
</body>
</html>
"#
        ),
    )
    .unwrap();

    fs::write(
        root.join("assets/css/site.css"),
        "@font-face{src:url('../fonts/roboto.woff2');}\n.logo{background:url('../../images/logo.png');}",
    )
    .unwrap();
    fs::write(root.join("assets/fonts/roboto.woff2"), b"font").unwrap();
    fs::write(root.join("images/logo.png"), b"png").unwrap();

    // Valid MigrationReport JSON with link_mode = "relative".
    fs::write(
        root.join("migration-report.json"),
        r#"{
  "start_url": "https://example.com/",
  "output_dir": "./dist",
  "link_mode": "relative",
  "duration_ms": 100,
  "interrupted": false,
  "stats": {
    "pages_downloaded": 3,
    "assets_downloaded": 3,
    "assets_by_type": {},
    "total_bytes_written": 100,
    "sitemap_urls_loaded": 0,
    "broken_links_count": 0,
    "redirects_count": 0,
    "redirect_links_rewritten": 0,
    "redirect_stubs_created": 0,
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

    // 1. Convert relative -> root-relative.
    let cfg = ConvertLinksConfig {
        output_dir: root.to_path_buf(),
        target_mode: LinkMode::RootRelative,
        report_path: None,
    };
    let summary = convert_site_links(&cfg).await.unwrap();
    assert_eq!(summary.html_files_scanned, 4);
    assert_eq!(summary.html_files_updated, 4);
    assert_eq!(summary.stubs_updated, 1);
    assert_eq!(summary.css_files_scanned, 1);
    assert_eq!(summary.css_files_updated, 1);
    assert!(summary.report_updated);

    let bagno = fs::read_to_string(root.join("prodotti/bagno/index.html")).unwrap();
    assert!(bagno.contains(r#"href="/assets/css/site.css""#));
    assert!(bagno.contains(r#"href="/""#));
    assert!(bagno.contains(r#"href="/contatti/#form""#));
    assert!(bagno.contains(r#"src="/images/logo.png""#));

    let stub = fs::read_to_string(root.join("vecchio/index.html")).unwrap();
    assert!(stub.contains(r#"<link rel="canonical" href="/contatti/">"#));
    assert!(stub.contains(r#"window.location.replace("/contatti/" + window.location.hash);"#));

    let css = fs::read_to_string(root.join("assets/css/site.css")).unwrap();
    assert!(css.contains("/assets/fonts/roboto.woff2"));
    assert!(css.contains("/images/logo.png"));

    let report_json = fs::read_to_string(root.join("migration-report.json")).unwrap();
    assert!(report_json.contains(r#""link_mode": "root-relative""#));

    // Offline 404 check must be 100% clean after conversion.
    let check_root = check_static_site(root, None).await.unwrap();
    assert!(check_root.is_clean(), "expected clean check after root-relative conversion: {check_root:?}");

    // 2. Idempotency: re-running changes 0 files.
    let again = convert_site_links(&cfg).await.unwrap();
    assert_eq!(again.html_files_updated, 0);
    assert_eq!(again.css_files_updated, 0);
    assert!(!again.report_updated);

    // 3. Round-trip back to relative and verify check is still clean.
    let back_cfg = ConvertLinksConfig {
        output_dir: root.to_path_buf(),
        target_mode: LinkMode::Relative,
        report_path: None,
    };
    let back = convert_site_links(&back_cfg).await.unwrap();
    assert_eq!(back.html_files_updated, 4);
    assert_eq!(back.css_files_updated, 1);
    assert!(back.report_updated);

    let check_rel = check_static_site(root, None).await.unwrap();
    assert!(check_rel.is_clean(), "expected clean check after relative conversion: {check_rel:?}");
}
