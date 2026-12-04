//! Integration tests for single-page fetch, redirects, 404 handling, and CLI config validation.

use std::path::PathBuf;

use clap::Parser;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cli::{CliArgs, Config, LinkMode};

#[tokio::test]
async fn fetches_joomla_sef_url_and_saves_as_index_html() {
    let server = MockServer::start().await;
    let html_body = "<!doctype html><html><head><title>Consulenza</title></head><body><h1>Servizi</h1></body></html>";

    Mock::given(method("GET"))
        .and(path("/servizi/consulenza"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(html_body, "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let target_url =
        Url::parse(&format!("{}/servizi/consulenza", server.uri())).expect("valid mock url");
    let config = Config::new(target_url, temp_dir.path().to_path_buf()).expect("valid config");

    let summary = joomla2static::run(&config)
        .await
        .expect("single-page fetch should succeed");

    assert_eq!(summary.pages.len(), 1);
    let page = &summary.pages[0];
    assert_eq!(page.status, 200);
    assert_eq!(
        page.relative_path,
        PathBuf::from("servizi/consulenza/index.html")
    );
    assert!(page.saved_path.exists());

    let saved_content = tokio::fs::read_to_string(&page.saved_path)
        .await
        .expect("saved file should be readable");
    assert_eq!(saved_content, html_body);
}

#[tokio::test]
async fn follows_same_site_redirect_and_saves_at_final_sef_path() {
    let server = MockServer::start().await;
    let target_body = "<html><body>Nuova pagina</body></html>";

    Mock::given(method("GET"))
        .and(path("/vecchio-percorso"))
        .respond_with(
            ResponseTemplate::new(301)
                .insert_header("location", format!("{}/servizi/nuovo", server.uri())),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/servizi/nuovo"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(target_body, "text/html"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let start_url =
        Url::parse(&format!("{}/vecchio-percorso", server.uri())).expect("valid mock url");
    let config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("valid config");

    let summary = joomla2static::run(&config)
        .await
        .expect("redirected fetch should succeed");

    assert_eq!(summary.pages.len(), 1);
    assert_eq!(summary.redirects.len(), 1);
    let page = &summary.pages[0];
    assert_eq!(page.status, 200);
    assert_eq!(
        page.relative_path,
        PathBuf::from("servizi/nuovo/index.html")
    );
    assert!(page.saved_path.exists());
}

#[tokio::test]
async fn returns_error_on_404_without_creating_output_file() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/non-esiste"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir should be created");
    let start_url = Url::parse(&format!("{}/non-esiste", server.uri())).expect("valid mock url");
    let config = Config::new(start_url, temp_dir.path().to_path_buf()).expect("valid config");

    let err = joomla2static::run(&config)
        .await
        .expect_err("404 response on start URL must return an error");
    assert!(err.to_string().contains("404"));
    assert!(!temp_dir.path().join("non-esiste/index.html").exists());
}

#[test]
fn parses_cli_arguments_and_validates_config() {
    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--url",
        "https://example.com",
        "--output",
        "./out",
        "--concurrency",
        "8",
        "--exclude",
        r"/private/.*",
        "--link-mode",
        "relative",
    ])
    .expect("CLI args should parse");

    let config = Config::try_from(args).expect("config should validate");
    assert_eq!(config.concurrency, 8);
    assert_eq!(config.link_mode, LinkMode::Relative);
    assert_eq!(config.output_dir, PathBuf::from("./out"));
    // Built-in Joomla defaults + 1 custom exclude
    assert!(config.exclude_patterns.len() > 1);

    let bad_args = CliArgs::try_parse_from([
        "joomla2static",
        "--url",
        "https://example.com",
        "--concurrency",
        "0",
    ])
    .expect("CLI parses 0 before validation");
    assert!(Config::try_from(bad_args).is_err());
}
