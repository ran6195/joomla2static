//! Integration tests for ECF REST API form replacement (`--replace-forms`),
//! deduplication, `Idempotency-Key`, `forms-map.json` caching, and `--dry-run` preview.

use std::time::Duration;

use clap::Parser;
use tempfile::TempDir;
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use joomla2static::cli::{CliArgs, EcfFormStatus};
use joomla2static::forms_api::{FORMS_MAP_FILENAME, ReplaceFormsConfig, replace_forms_in_site};

#[tokio::test]
async fn deduplicates_identical_forms_calls_ecf_once_and_replaces_html_idempotently() {
    let server = MockServer::start().await;
    let origin = server.uri();

    let created_resp = serde_json::json!({
        "success": true,
        "data": {
            "id": 99,
            "uuid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "name": "Contatti",
            "status": "draft",
            "embed_url": format!("{origin}/embed.js"),
            "embed_snippet": format!("<div data-ecf-form=\"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\"></div>\n<script src=\"{origin}/embed.js\" async></script>"),
            "admin_url": format!("{origin}/#/forms/99")
        },
        "message": "Form creato."
    });

    // Must be called EXACTLY ONCE even though the same form appears on 2 pages and we run twice!
    Mock::given(method("POST"))
        .and(path("/api/v1/forms"))
        .and(header("authorization", "Bearer ecf_test_secret_key"))
        .and(header_exists("idempotency-key"))
        .respond_with(ResponseTemplate::new(201).set_body_json(created_resp))
        .expect(1)
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let root = temp_dir.path();

    let shared_form = r#"<form id="newsletter" action="/index.php?option=com_contact" method="post">
        <input type="hidden" name="option" value="com_contact">
        <label for="f_email">La tua Email</label>
        <input id="f_email" name="jform[contact_email]" type="email" required placeholder="nome@dominio.it">
        <label for="f_msg">Messaggio</label>
        <textarea id="f_msg" name="jform[contact_message]" required></textarea>
        <button type="submit">Invia richiesta</button>
    </form>"#;

    tokio::fs::write(
        root.join("index.html"),
        format!("<!doctype html><html><head><title>Home</title></head><body><h1>Home</h1>{shared_form}</body></html>"),
    )
    .await
    .expect("write index");

    tokio::fs::write(
        root.join("contatti.html"),
        format!("<!doctype html><html><head><title>Contatti</title></head><body><h1>Contatti</h1>{shared_form}</body></html>"),
    )
    .await
    .expect("write contatti");

    let cfg = ReplaceFormsConfig {
        output_dir: root.to_path_buf(),
        report_path: None,
        api_url: origin.clone(),
        api_key: Some("ecf_test_secret_key".to_string()),
        status: EcfFormStatus::Active,
        notify_recipients: vec!["staff@example.it".to_string()],
        privacy_url: None,
        auto_style: true,
        dry_run: false,
        timeout: Duration::from_secs(10),
    };

    let summary = replace_forms_in_site(&cfg).await.expect("replace ok");
    assert_eq!(summary.unique_forms.len(), 1);
    assert_eq!(summary.unique_forms[0].pages.len(), 2);
    assert_eq!(summary.html_files_updated, 2);
    assert_eq!(summary.forms_replaced, 2);

    // Both pages got the ECF div and exactly one embed.js script tag.
    for file in ["index.html", "contatti.html"] {
        let html = tokio::fs::read_to_string(root.join(file))
            .await
            .expect("read html");
        assert!(!html.contains("<form"));
        assert!(html.contains(r#"<div data-ecf-form="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"></div>"#));
        assert_eq!(
            html.matches(&format!(r#"<script src="{origin}/embed.js" async></script>"#))
                .count(),
            1
        );
    }

    // Manifest saved cleanly and NEVER contains the API key.
    let manifest_raw = tokio::fs::read_to_string(root.join(FORMS_MAP_FILENAME))
        .await
        .expect("read manifest");
    assert!(manifest_raw.contains("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
    assert!(!manifest_raw.contains("ecf_test_secret_key"));

    // Second run is a clean no-op with 0 additional API calls.
    let second = replace_forms_in_site(&cfg).await.expect("second run ok");
    assert_eq!(second.unique_forms.len(), 0);
    assert_eq!(second.forms_replaced, 0);
}

#[tokio::test]
async fn dry_run_validates_against_preview_endpoint_without_modifying_files() {
    let server = MockServer::start().await;
    let origin = server.uri();

    Mock::given(method("POST"))
        .and(path("/api/v1/forms/preview"))
        .and(header("authorization", "Bearer ecf_preview_key"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "success": true, "data": { "html": "<div>ok</div>" } })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let temp_dir = TempDir::new().expect("temp dir");
    let root = temp_dir.path();

    let original_html = r#"<!doctype html>
<html>
<head><title>Preventivo</title></head>
<body>
  <form method="post" action="/preventivo">
    <label for="servizio">Servizio</label>
    <select id="servizio" name="servizio" required>
      <option value="">Scegli un servizio</option>
      <option value="bagno">Arredo Bagno</option>
      <option value="clima">Climatizzazione</option>
    </select>
    <label><input type="radio" name="urgenza" value="alta"> Alta</label>
    <label><input type="radio" name="urgenza" value="normale"> Normale</label>
    <label for="data_app">Data preferita</label>
    <input id="data_app" type="date" name="data_app">
    <label><input type="checkbox" name="extra[]" value="sopralluogo"> Richiedo sopralluogo</label>
    <button type="submit">Richiedi preventivo</button>
  </form>
</body>
</html>"#;

    tokio::fs::write(root.join("preventivo.html"), original_html)
        .await
        .expect("write");

    tokio::fs::create_dir_all(root.join("templates/site/css"))
        .await
        .expect("mkdir css");
    tokio::fs::write(
        root.join("templates/site/css/theme.css"),
        r#"
        html { font-family: 'Montserrat', sans-serif; background: #fff; color: #3c3c3c; }
        .uk-button-primary { background-color: #bfa279; color: #fff; }
        .uk-input { border-radius: 4px; border: 1px solid #d9d9d9; }
        "#,
    )
    .await
    .expect("write css");

    let cfg = ReplaceFormsConfig {
        output_dir: root.to_path_buf(),
        report_path: None,
        api_url: origin.clone(),
        api_key: Some("ecf_preview_key".to_string()),
        status: EcfFormStatus::Active,
        notify_recipients: Vec::new(),
        privacy_url: None,
        auto_style: true,
        dry_run: true,
        timeout: Duration::from_secs(10),
    };

    let summary = replace_forms_in_site(&cfg).await.expect("dry run ok");
    assert!(summary.dry_run);
    assert_eq!(summary.unique_forms.len(), 1);
    assert!(summary.unique_forms[0].preview_validated);
    assert_eq!(summary.unique_forms[0].payload.status, "active");
    let theme = &summary.unique_forms[0]
        .payload
        .style
        .as_ref()
        .expect("auto style present")
        .theme;
    assert_eq!(theme.primary.as_deref(), Some("#bfa279"));
    assert_eq!(theme.text.as_deref(), Some("#3c3c3c"));
    assert_eq!(theme.background.as_deref(), Some("#ffffff"));
    assert_eq!(theme.border.as_deref(), Some("#d9d9d9"));
    assert_eq!(theme.radius.as_deref(), Some("4px"));
    assert_eq!(theme.google_font.as_deref(), Some("Montserrat"));
    assert_eq!(theme.submit_label.as_deref(), Some("Richiedi preventivo"));
    assert_eq!(summary.html_files_updated, 0);
    assert_eq!(summary.forms_replaced, 0);

    let fields = &summary.unique_forms[0].payload.fields;
    assert_eq!(fields.len(), 4);
    assert_eq!(fields[0].field_type, "select");
    assert_eq!(fields[0].placeholder.as_deref(), Some("Scegli un servizio"));
    assert_eq!(fields[0].options.as_ref().map(Vec::len), Some(2));
    assert_eq!(fields[1].field_type, "radio");
    assert_eq!(fields[1].options.as_ref().map(Vec::len), Some(2));
    assert_eq!(fields[2].field_type, "date");
    assert_eq!(fields[3].field_type, "checkbox");
    assert_eq!(fields[3].options.as_ref().map(Vec::len), Some(1));

    // HTML file untouched and no forms-map.json created during dry-run.
    let after = tokio::fs::read_to_string(root.join("preventivo.html"))
        .await
        .expect("read");
    assert_eq!(after, original_html);
    assert!(!root.join(FORMS_MAP_FILENAME).exists());
}

#[test]
fn cli_parses_replace_forms_flags_without_url_and_defaults_to_active() {
    let default_args = CliArgs::try_parse_from([
        "joomla2static",
        "--replace-forms",
        "--output",
        "./arredobagnomira",
    ])
    .expect("should parse minimal --replace-forms");
    assert_eq!(default_args.forms_status, EcfFormStatus::Active);
    assert!(!default_args.no_auto_style);

    let args = CliArgs::try_parse_from([
        "joomla2static",
        "--replace-forms",
        "--dry-run",
        "--no-auto-style",
        "--output",
        "./arredobagnomira",
        "--forms-status",
        "draft",
        "--forms-notify",
        "info@example.it",
        "--forms-privacy-url",
        "https://example.it/privacy",
    ])
    .expect("should parse --replace-forms flags");

    assert!(args.url.is_none());
    assert!(args.replace_forms);
    assert!(args.dry_run);
    assert!(args.no_auto_style);
    assert_eq!(args.forms_status, EcfFormStatus::Draft);
    assert_eq!(args.forms_notify, vec!["info@example.it"]);
    assert_eq!(
        args.forms_privacy_url.as_deref(),
        Some("https://example.it/privacy")
    );
}
