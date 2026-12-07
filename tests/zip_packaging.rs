use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;

use clap::Parser;
use tempfile::TempDir;
use zip::ZipArchive;

use joomla2static::cli::CliArgs;
use joomla2static::packager::{ZipConfig, package_site_zip};
use joomla2static::redirects::REDIRECT_STUB_MARKER;

#[test]
fn cli_allows_standalone_zip_flags_without_url() {
    let args = CliArgs::try_parse_from(["joomla2static", "--output", "./dist", "--zip"])
        .expect("standalone --zip should parse without --url");
    assert!(args.url.is_none());
    assert!(args.zip);
    assert!(args.zip_name.is_none());

    let args_named = CliArgs::try_parse_from([
        "joomla2static",
        "--output",
        "./dist",
        "--zip-name",
        "deploy-prod.zip",
    ])
    .expect("standalone --zip-name should parse without --url");
    assert!(args_named.url.is_none());
    assert!(!args_named.zip);
    assert_eq!(args_named.zip_name, Some(PathBuf::from("deploy-prod.zip")));
}

#[tokio::test]
async fn packages_production_zip_excluding_custom_reports_and_keeping_redirect_stubs() {
    let tmp = TempDir::new().unwrap();
    let out_dir = tmp.path().join("arredobagnomira");
    fs::create_dir_all(out_dir.join("prodotti")).unwrap();
    fs::create_dir_all(out_dir.join("vecchia-pagina")).unwrap();
    fs::create_dir_all(out_dir.join("templates/css")).unwrap();

    fs::write(out_dir.join("index.html"), "<!doctype html><h1>Home</h1>").unwrap();
    fs::write(
        out_dir.join("prodotti/index.html"),
        "<!doctype html><h1>Prodotti</h1>",
    )
    .unwrap();
    // Redirect stubs must remain in the production ZIP so old URLs keep working on the server.
    fs::write(
        out_dir.join("vecchia-pagina/index.html"),
        format!("{REDIRECT_STUB_MARKER}\n<!doctype html><meta http-equiv=\"refresh\" content=\"0;url=/prodotti/\">"),
    )
    .unwrap();
    fs::write(out_dir.join("templates/css/app.css"), "body{margin:0}").unwrap();

    // Non-production files: custom report JSON + sibling HTML, default report, forms-map, OS junk.
    let custom_report = out_dir.join("custom-report.json");
    fs::write(&custom_report, r#"{"ok":true}"#).unwrap();
    fs::write(out_dir.join("custom-report.html"), "<html>Custom Report</html>").unwrap();
    fs::write(out_dir.join("migration-report.json"), r#"{"ok":true}"#).unwrap();
    fs::write(out_dir.join("migration-report.html"), "<html>Report</html>").unwrap();
    fs::write(out_dir.join("forms-map.json"), r#"{"forms":{}}"#).unwrap();
    fs::write(out_dir.join(".DS_Store"), b"mac-junk").unwrap();

    let cfg = ZipConfig {
        output_dir: out_dir.clone(),
        zip_name: Some(PathBuf::from("produzione")),
        report_path: Some(custom_report),
    };

    let summary = package_site_zip(&cfg).await.unwrap();
    assert_eq!(summary.zip_path, out_dir.join("produzione.zip"));
    assert_eq!(summary.files_added, 4);
    assert_eq!(summary.files_skipped, 6);
    assert!(summary.compressed_bytes > 0);

    let file = File::open(&summary.zip_path).unwrap();
    let mut archive = ZipArchive::new(file).unwrap();
    let mut entry_names: Vec<String> = (0..archive.len())
        .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
        .collect();
    entry_names.sort();

    assert_eq!(
        entry_names,
        vec![
            "index.html",
            "prodotti/index.html",
            "templates/css/app.css",
            "vecchia-pagina/index.html",
        ]
    );

    let mut css = archive.by_name("templates/css/app.css").unwrap();
    assert_eq!(css.unix_mode(), Some(0o100644));
    let mut css_body = String::new();
    css.read_to_string(&mut css_body).unwrap();
    assert_eq!(css_body, "body{margin:0}");
}
