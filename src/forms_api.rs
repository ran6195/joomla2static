//! Integration with the ECF (Edysma Centralized Forms) REST API to extract `<form>` elements
//! from crawled static HTML pages, recreate them via `POST /api/v1/forms` (with deduplication
//! and `Idempotency-Key`), and replace the original `<form>` markup with the ECF embed snippet.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, bail};
use lol_html::html_content::{ContentType, Element, EndTag};
use lol_html::{HtmlRewriter, Settings, element, text};
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use url::Url;

use crate::cli::{EcfFormStatus, LinkMode};
use crate::error::{AppError, AppResult};
use crate::parser::decode_html_entities;
use crate::redirects::is_redirect_stub_bytes;
use crate::reporter::MigrationReport;
use crate::theme_extractor::extract_site_theme;
use crate::url_utils::{LocalRef, is_same_site, resolve_local_ref, to_rewritten_url};

/// Default base URL for the ECF REST API.
pub const DEFAULT_ECF_API_URL: &str = "https://ecf.edysma.com";

/// Default filename used to persist form fingerprint -> remote ECF form mappings.
pub const FORMS_MAP_FILENAME: &str = "forms-map.json";

/// Runtime options for `--replace-forms`.
#[derive(Debug, Clone)]
pub struct ReplaceFormsConfig {
    pub output_dir: PathBuf,
    pub report_path: Option<PathBuf>,
    pub api_url: String,
    pub api_key: Option<String>,
    pub status: EcfFormStatus,
    pub notify_recipients: Vec<String>,
    pub privacy_url: Option<String>,
    pub auto_style: bool,
    pub dry_run: bool,
    pub timeout: Duration,
}

/// Option item accepted by ECF for `select`, `radio`, and `checkbox` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcfFieldOption {
    pub value: String,
    pub label: String,
}

/// Validation & presentation metadata for an ECF field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcfFieldValidation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    #[serde(rename = "minLength", skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u32>,
    #[serde(rename = "maxLength", skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl EcfFieldValidation {
    fn is_empty(&self) -> bool {
        self.min.is_none()
            && self.max.is_none()
            && self.min_length.is_none()
            && self.max_length.is_none()
            && self.regex.is_none()
            && self.link_url.is_none()
            && self.link_text.is_none()
            && self.icon.is_none()
    }
}

/// Single field in an ECF `FormCreateRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcfFieldInput {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub field_type: String,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<EcfFieldOption>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation: Option<EcfFieldValidation>,
    pub sort_order: usize,
}

/// Visual theme tokens accepted by ECF `FormStyleInput.theme` (OpenAPI 3.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcfThemeInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(rename = "primaryHover", skip_serializing_if = "Option::is_none")]
    pub primary_hover: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius: Option<String>,
    #[serde(rename = "fontFamily", skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(rename = "buttonText", skip_serializing_if = "Option::is_none")]
    pub button_text: Option<String>,
    #[serde(rename = "maxWidth", skip_serializing_if = "Option::is_none")]
    pub max_width: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub align: Option<String>,
    #[serde(rename = "submitLabel", skip_serializing_if = "Option::is_none")]
    pub submit_label: Option<String>,
    #[serde(rename = "submitBg", skip_serializing_if = "Option::is_none")]
    pub submit_bg: Option<String>,
    #[serde(rename = "googleFont", skip_serializing_if = "Option::is_none")]
    pub google_font: Option<String>,
}

impl EcfThemeInput {
    /// Returns `true` when no theme tokens are populated.
    pub fn is_empty(&self) -> bool {
        self.primary.is_none()
            && self.primary_hover.is_none()
            && self.text.is_none()
            && self.background.is_none()
            && self.border.is_none()
            && self.radius.is_none()
            && self.font_family.is_none()
            && self.button_text.is_none()
            && self.max_width.is_none()
            && self.align.is_none()
            && self.submit_label.is_none()
            && self.submit_bg.is_none()
            && self.google_font.is_none()
    }
}

/// Style wrapper for an ECF `FormCreateRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcfStyleInput {
    pub theme: EcfThemeInput,
    #[serde(rename = "customCss", skip_serializing_if = "Option::is_none")]
    pub custom_css: Option<String>,
}

/// Request body for `POST /api/v1/forms` and `POST /api/v1/forms/preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcfFormCreateRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<EcfStyleInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_recipients: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_reply_to_field: Option<String>,
    pub fields: Vec<EcfFieldInput>,
}

/// Response payload from ECF form creation (`POST /api/v1/forms`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcfFormCreatedData {
    pub id: u64,
    pub uuid: String,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub embed_url: Option<String>,
    #[serde(default)]
    pub embed_snippet: Option<String>,
    #[serde(default)]
    pub admin_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EcfApiEnvelope<T> {
    success: bool,
    data: Option<T>,
    message: Option<String>,
    errors: Option<serde_json::Value>,
}

/// Persisted entry inside `forms-map.json` (never stores credentials).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MappedFormRecord {
    pub id: u64,
    pub uuid: String,
    pub name: String,
    pub status: String,
    pub embed_url: String,
    pub embed_snippet: String,
    pub admin_url: Option<String>,
    pub pages: Vec<String>,
}

/// Manifest written to `<output>/forms-map.json` for idempotency across runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FormsManifest {
    pub api_url: String,
    pub forms: BTreeMap<String, MappedFormRecord>,
}

/// Summary of a skipped `<form>` encountered during scanning.
#[derive(Debug, Clone)]
pub struct SkippedFormInfo {
    pub page: String,
    pub form_id: Option<String>,
    pub reason: String,
}

/// Summary of a detected unique migrable form (for both `--dry-run` and live runs).
#[derive(Debug, Clone)]
pub struct MigratedFormSummary {
    pub fingerprint: String,
    pub pages: Vec<String>,
    pub payload: EcfFormCreateRequest,
    pub remote: Option<MappedFormRecord>,
    pub reused_from_cache: bool,
    pub preview_validated: bool,
}

/// Overall result of [`replace_forms_in_site`].
#[derive(Debug, Clone)]
pub struct ReplaceFormsSummary {
    pub output_dir: PathBuf,
    pub dry_run: bool,
    pub html_files_scanned: usize,
    pub html_files_updated: usize,
    pub forms_replaced: usize,
    pub unique_forms: Vec<MigratedFormSummary>,
    pub skipped_forms: Vec<SkippedFormInfo>,
    pub detected_theme: Option<EcfThemeInput>,
    pub manifest_path: Option<PathBuf>,
}

/// Scans `output_dir` for HTML `<form>` elements, deduplicates them, creates (or previews)
/// matching forms via the ECF REST API, and replaces the `<form>` tags in-place with the
/// returned ECF embed snippet.
pub async fn replace_forms_in_site(
    config: &ReplaceFormsConfig,
) -> anyhow::Result<ReplaceFormsSummary> {
    if !config.output_dir.exists() || !config.output_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            config.output_dir.display()
        );
    }

    if !config.dry_run && config.api_key.as_deref().unwrap_or("").trim().is_empty() {
        bail!(
            "chiave API ECF mancante: passa --forms-api-key <KEY> oppure imposta la variabile d'ambiente ECF_API_KEY (oppure usa --dry-run per vedere l'anteprima locale)"
        );
    }

    let base_api_url = normalize_api_base_url(&config.api_url)?;
    let site_ctx = load_site_context(&config.output_dir, config.report_path.as_deref()).await;
    let default_privacy_url = resolve_default_privacy_url(config.privacy_url.as_deref(), &site_ctx);
    let site_theme = if config.auto_style {
        let extracted = extract_site_theme(&config.output_dir);
        if extracted.is_empty() {
            None
        } else {
            Some(extracted)
        }
    } else {
        None
    };

    let html_files = collect_html_files(&config.output_dir).with_context(|| {
        format!(
            "impossibile scansionare la directory '{}'",
            config.output_dir.display()
        )
    })?;

    let mut html_files_scanned = 0usize;
    let mut skipped_forms: Vec<SkippedFormInfo> = Vec::new();

    // fingerprint -> (payload, list of (rel_path, form_index))
    let mut unique_order: Vec<String> = Vec::new();
    let mut unique_payloads: HashMap<String, EcfFormCreateRequest> = HashMap::new();
    let mut unique_occurrences: HashMap<String, Vec<(PathBuf, usize)>> = HashMap::new();

    for rel_path in &html_files {
        let full_path = config.output_dir.join(rel_path);
        let bytes = tokio::fs::read(&full_path)
            .await
            .with_context(|| format!("impossibile leggere '{}'", full_path.display()))?;

        if is_redirect_stub_bytes(&bytes) {
            continue;
        }
        html_files_scanned += 1;

        let extracted = extract_forms_from_html(&bytes, rel_path)?;
        let page_str = rel_path.to_string_lossy().into_owned();

        for raw_form in extracted.forms {
            if let Some(reason) = classify_skip_reason(&raw_form) {
                skipped_forms.push(SkippedFormInfo {
                    page: page_str.clone(),
                    form_id: raw_form.id.clone(),
                    reason,
                });
                continue;
            }

            let Some(payload) = build_ecf_payload(
                &raw_form,
                &extracted.page_title,
                rel_path,
                &site_ctx,
                default_privacy_url.as_deref(),
                site_theme.as_ref(),
                config,
            ) else {
                skipped_forms.push(SkippedFormInfo {
                    page: page_str.clone(),
                    form_id: raw_form.id.clone(),
                    reason: "nessun campo compilabile dopo il filtraggio".to_string(),
                });
                continue;
            };

            let fp = compute_form_fingerprint(&payload);
            if !unique_payloads.contains_key(&fp) {
                unique_order.push(fp.clone());
                unique_payloads.insert(fp.clone(), payload);
            }
            unique_occurrences
                .entry(fp)
                .or_default()
                .push((rel_path.clone(), raw_form.form_index));
        }
    }

    let manifest_path = config.output_dir.join(FORMS_MAP_FILENAME);
    let mut manifest = load_manifest(&manifest_path, &base_api_url).await;

    let http_client = build_api_client(config.timeout)?;
    let api_key_opt = config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut unique_summaries: Vec<MigratedFormSummary> = Vec::new();
    // rel_path -> map of form_index -> MappedFormRecord
    let mut page_replacements: BTreeMap<PathBuf, HashMap<usize, MappedFormRecord>> =
        BTreeMap::new();

    for fp in unique_order {
        let payload = unique_payloads.remove(&fp).expect("fingerprint exists");
        let occurrences = unique_occurrences.remove(&fp).unwrap_or_default();
        let pages: Vec<String> = {
            let mut set = Vec::new();
            let mut seen = HashSet::new();
            for (p, _) in &occurrences {
                let s = p.to_string_lossy().into_owned();
                if seen.insert(s.clone()) {
                    set.push(s);
                }
            }
            set
        };

        if config.dry_run {
            let mut preview_validated = false;
            if let Some(api_key) = api_key_opt {
                validate_via_preview(&http_client, &base_api_url, api_key, &payload)
                    .await
                    .with_context(|| {
                        format!(
                            "validazione preview ECF fallita per il form '{}' (pagine: {})",
                            payload.name,
                            pages.join(", ")
                        )
                    })?;
                preview_validated = true;
            }
            unique_summaries.push(MigratedFormSummary {
                fingerprint: fp,
                pages,
                payload,
                remote: None,
                reused_from_cache: false,
                preview_validated,
            });
            continue;
        }

        let api_key = api_key_opt.expect("validated non-empty api key");

        let (record, reused) = if let Some(existing) = manifest.forms.get(&fp) {
            debug!(fingerprint = %fp, uuid = %existing.uuid, "reusing cached ECF form from forms-map.json");
            let mut rec = existing.clone();
            for p in &pages {
                if !rec.pages.contains(p) {
                    rec.pages.push(p.clone());
                }
            }
            (rec, true)
        } else {
            let idempotency_key = build_idempotency_key(&site_ctx.site_slug, &payload);
            let created =
                create_remote_form(&http_client, &base_api_url, api_key, &idempotency_key, &payload)
                    .await
                    .with_context(|| {
                        format!(
                            "errore creazione form ECF '{}' (pagine: {})",
                            payload.name,
                            pages.join(", ")
                        )
                    })?;

            let embed_url = created
                .embed_url
                .unwrap_or_else(|| format!("{base_api_url}/embed.js"));
            let embed_snippet = created.embed_snippet.unwrap_or_else(|| {
                format!(
                    r#"<div data-ecf-form="{}"></div>\n<script src="{}" async></script>"#,
                    created.uuid, embed_url
                )
            });

            let rec = MappedFormRecord {
                id: created.id,
                uuid: created.uuid,
                name: created.name,
                status: created.status,
                embed_url,
                embed_snippet,
                admin_url: created.admin_url,
                pages: pages.clone(),
            };
            (rec, false)
        };

        manifest.forms.insert(fp.clone(), record.clone());

        for (rel_path, form_index) in occurrences {
            page_replacements
                .entry(rel_path)
                .or_default()
                .insert(form_index, record.clone());
        }

        unique_summaries.push(MigratedFormSummary {
            fingerprint: fp,
            pages,
            payload,
            remote: Some(record),
            reused_from_cache: reused,
            preview_validated: false,
        });
    }

    let mut html_files_updated = 0usize;
    let mut forms_replaced = 0usize;

    if !config.dry_run {
        for (rel_path, replacements) in &page_replacements {
            let full_path = config.output_dir.join(rel_path);
            let bytes = tokio::fs::read(&full_path)
                .await
                .with_context(|| format!("impossibile leggere '{}'", full_path.display()))?;

            let (updated, count) = replace_forms_in_html(&bytes, rel_path, replacements)?;
            if count > 0 {
                tokio::fs::write(&full_path, &updated)
                    .await
                    .with_context(|| format!("impossibile scrivere '{}'", full_path.display()))?;
                html_files_updated += 1;
                forms_replaced += count;
            }
        }

        if !manifest.forms.is_empty() {
            save_manifest(&manifest_path, &manifest).await?;
        }
    }

    info!(
        dry_run = config.dry_run,
        unique = unique_summaries.len(),
        replaced = forms_replaced,
        files_updated = html_files_updated,
        skipped = skipped_forms.len(),
        "completed --replace-forms pass"
    );

    Ok(ReplaceFormsSummary {
        output_dir: config.output_dir.clone(),
        dry_run: config.dry_run,
        html_files_scanned,
        html_files_updated,
        forms_replaced,
        unique_forms: unique_summaries,
        skipped_forms,
        detected_theme: site_theme,
        manifest_path: if !config.dry_run && !manifest.forms.is_empty() {
            Some(manifest_path)
        } else {
            None
        },
    })
}

/// Prints a clean Italian summary for `--replace-forms` (supporting both dry-run and live runs).
pub fn print_replace_forms_summary(summary: &ReplaceFormsSummary) {
    println!();
    if summary.dry_run {
        println!("=== Anteprima sostituzione form ECF (--replace-forms --dry-run) ===");
    } else {
        println!("=== Sostituzione form ECF completata (--replace-forms) ===");
    }
    println!("Directory:              {}", summary.output_dir.display());
    println!("File HTML analizzati:   {}", summary.html_files_scanned);
    println!("Form unici rilevati:    {}", summary.unique_forms.len());
    if !summary.dry_run {
        println!("File HTML aggiornati:   {}", summary.html_files_updated);
        println!("Tag <form> sostituiti:  {}", summary.forms_replaced);
    }
    if !summary.skipped_forms.is_empty() {
        println!("Form ignorati:          {}", summary.skipped_forms.len());
    }
    if let Some(ref theme) = summary.detected_theme {
        let mut parts = Vec::new();
        if let Some(ref p) = theme.primary {
            parts.push(format!("primary={p}"));
        }
        if let Some(ref bg) = theme.submit_bg {
            parts.push(format!("submitBg={bg}"));
        }
        if let Some(ref t) = theme.text {
            parts.push(format!("text={t}"));
        }
        if let Some(ref b) = theme.background {
            parts.push(format!("bg={b}"));
        }
        if let Some(ref r) = theme.radius {
            parts.push(format!("radius={r}"));
        }
        if let Some(ref f) = theme.google_font {
            parts.push(format!("font={f}"));
        }
        if !parts.is_empty() {
            println!("Tema sito rilevato:     {}", parts.join(", "));
        }
    }

    if summary.unique_forms.is_empty() {
        println!("\nNessun form migrabile rilevato.");
    } else {
        println!();
        for (idx, item) in summary.unique_forms.iter().enumerate() {
            println!(
                "  {}. \"{}\" ({} campi) — pagine: {}",
                idx + 1,
                item.payload.name,
                item.payload.fields.len(),
                item.pages.join(", ")
            );
            for field in &item.payload.fields {
                let req = if field.required { "*" } else { "" };
                println!(
                    "       - [{}] {} (key: `{}`){}",
                    field.field_type, field.label, field.key, req
                );
            }
            if summary.dry_run {
                if item.preview_validated {
                    println!("       Validazione API /preview: OK");
                }
                if let Ok(pretty) = serde_json::to_string_pretty(&item.payload) {
                    println!("       Payload JSON:\n{}", indent_lines(&pretty, "         "));
                }
            } else if let Some(ref remote) = item.remote {
                let origin_tag = if item.reused_from_cache {
                    "riutilizzato da forms-map.json"
                } else {
                    "creato su ECF"
                };
                println!(
                    "       ECF: id={} uuid={} stato={} ({})",
                    remote.id, remote.uuid, remote.status, origin_tag
                );
                if let Some(ref admin) = remote.admin_url {
                    println!("       Admin URL: {admin}");
                }
            }
        }
    }

    if !summary.skipped_forms.is_empty() {
        println!("\nForm ignorati:");
        for skip in &summary.skipped_forms {
            let id_str = skip
                .form_id
                .as_deref()
                .map(|s| format!(" (id={s})"))
                .unwrap_or_default();
            println!("  - {}{} -> {}", skip.page, id_str, skip.reason);
        }
    }

    if let Some(ref path) = summary.manifest_path {
        println!("\nMappa salvata in: {}", path.display());
    }
    println!();
}

fn indent_lines(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|l| format!("{prefix}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================================================================
// HTTP client for ECF REST API
// ============================================================================

fn normalize_api_base_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let stripped = trimmed
        .strip_suffix("/api/v1/forms/preview")
        .or_else(|| trimmed.strip_suffix("/api/v1/forms"))
        .or_else(|| trimmed.strip_suffix("/api/v1"))
        .unwrap_or(trimmed);

    let parsed = Url::parse(stripped)
        .with_context(|| format!("URL API ECF non valido: '{raw}'"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("URL API ECF deve usare http o https: '{raw}'");
    }
    Ok(stripped.to_string())
}

fn build_api_client(timeout: Duration) -> anyhow::Result<Client> {
    Client::builder()
        .user_agent(concat!("joomla2static/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .context("impossibile inizializzare il client HTTP per ECF")
}

async fn validate_via_preview(
    client: &Client,
    base_url: &str,
    api_key: &str,
    payload: &EcfFormCreateRequest,
) -> anyhow::Result<()> {
    let endpoint = format!("{base_url}/api/v1/forms/preview");
    let headers = auth_headers(api_key, None)?;
    let body_bytes = serde_json::to_vec(payload)?;

    let resp = client
        .post(&endpoint)
        .headers(headers)
        .body(body_bytes)
        .send()
        .await
        .with_context(|| format!("richiesta POST {endpoint} fallita"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = extract_api_error_detail(&body);
        if status.as_u16() == 403 && payload.status == "active" {
            bail!(
                "HTTP 403 da {endpoint}: {detail} (suggerimento: aggiungi lo scope 'forms:publish' alla chiave API su ECF oppure usa --forms-status draft)"
            );
        }
        bail!("HTTP {} da {endpoint}: {detail}", status.as_u16());
    }
    Ok(())
}

async fn create_remote_form(
    client: &Client,
    base_url: &str,
    api_key: &str,
    idempotency_key: &str,
    payload: &EcfFormCreateRequest,
) -> anyhow::Result<EcfFormCreatedData> {
    let endpoint = format!("{base_url}/api/v1/forms");
    let headers = auth_headers(api_key, Some(idempotency_key))?;
    let body_bytes = serde_json::to_vec(payload)?;

    let resp = client
        .post(&endpoint)
        .headers(headers)
        .body(body_bytes)
        .send()
        .await
        .with_context(|| format!("richiesta POST {endpoint} fallita"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = extract_api_error_detail(&body);
        if status.as_u16() == 403 && payload.status == "active" {
            bail!(
                "HTTP 403 da {endpoint}: {detail} (suggerimento: aggiungi lo scope 'forms:publish' alla chiave API su ECF oppure usa --forms-status draft)"
            );
        }
        bail!("HTTP {} da {endpoint}: {detail}", status.as_u16());
    }

    let envelope: EcfApiEnvelope<EcfFormCreatedData> = serde_json::from_str(&body)
        .with_context(|| format!("risposta JSON inattesa da {endpoint}: {body}"))?;

    if !envelope.success {
        bail!(
            "API ECF ha risposto con success=false: {}",
            envelope.message.unwrap_or_else(|| body.clone())
        );
    }

    envelope
        .data
        .ok_or_else(|| anyhow::anyhow!("risposta ECF priva del campo `data`"))
}

fn auth_headers(api_key: &str, idempotency_key: Option<&str>) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let bearer = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .context("API key contiene caratteri non validi per header HTTP")?;
    headers.insert(AUTHORIZATION, bearer);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(idem) = idempotency_key {
        let val = HeaderValue::from_str(idem).context("Idempotency-Key non valido")?;
        headers.insert("Idempotency-Key", val);
    }
    Ok(headers)
}

fn extract_api_error_detail(body: &str) -> String {
    if let Ok(env) = serde_json::from_str::<EcfApiEnvelope<serde_json::Value>>(body) {
        let mut parts = Vec::new();
        if let Some(msg) = env.message {
            parts.push(msg);
        }
        if let Some(errs) = env.errors {
            parts.push(errs.to_string());
        }
        if !parts.is_empty() {
            return parts.join(" — ");
        }
    }
    let trimmed = body.trim();
    if trimmed.len() > 300 {
        format!("{}...", &trimmed[..300])
    } else {
        trimmed.to_string()
    }
}

// ============================================================================
// HTML Form Extraction (lol_html DOM streaming)
// ============================================================================

#[derive(Debug, Default)]
struct ExtractedPageForms {
    page_title: String,
    forms: Vec<RawExtractedForm>,
}

#[derive(Debug, Default, Clone)]
struct RawExtractedForm {
    form_index: usize,
    id: Option<String>,
    name: Option<String>,
    form_class: Option<String>,
    action: Option<String>,
    method: String,
    labels_by_for: HashMap<String, LabelInfo>,
    controls: Vec<RawControl>,
    submit_label: Option<String>,
    submit_class: Option<String>,
    has_heading: bool,
    has_input_icons: bool,
    privacy_links: Vec<(String, String)>,
}

#[derive(Debug, Default, Clone)]
struct LabelInfo {
    text: String,
    link_href: Option<String>,
    link_text: Option<String>,
}

#[derive(Debug, Clone)]
enum RawControlKind {
    Input {
        input_type: String,
        value: Option<String>,
        min: Option<String>,
        max: Option<String>,
        minlength: Option<u32>,
        maxlength: Option<u32>,
        pattern: Option<String>,
    },
    Textarea {
        minlength: Option<u32>,
        maxlength: Option<u32>,
    },
    Select {
        options: Vec<RawSelectOption>,
    },
}

#[derive(Debug, Clone)]
struct RawSelectOption {
    value: Option<String>,
    label: String,
    disabled: bool,
}

#[derive(Debug, Clone)]
struct RawControl {
    name: Option<String>,
    id: Option<String>,
    placeholder: Option<String>,
    aria_label: Option<String>,
    title: Option<String>,
    required: bool,
    disabled: bool,
    implicit_label: Option<LabelInfo>,
    kind: RawControlKind,
}

#[derive(Default)]
struct ActiveLabel {
    for_attr: Option<String>,
    text: String,
    link_href: Option<String>,
    link_text: Option<String>,
    control_indices: Vec<usize>,
}

#[derive(Default)]
struct ActiveOption {
    value: Option<String>,
    disabled: bool,
    text: String,
}

#[derive(Default)]
struct ActiveLink {
    href: String,
    text: String,
}

#[derive(Default, Clone)]
struct ValidationHints {
    required: bool,
    is_email: bool,
    min_length: Option<u32>,
    max_length: Option<u32>,
}

impl ValidationHints {
    fn merge_from(&mut self, other: &Self) {
        self.required |= other.required;
        self.is_email |= other.is_email;
        if self.min_length.is_none() {
            self.min_length = other.min_length;
        }
        if self.max_length.is_none() {
            self.max_length = other.max_length;
        }
    }
}

#[derive(Default)]
struct ExtractionState {
    page_title: String,
    next_form_index: usize,
    forms: Vec<RawExtractedForm>,
    current_form: Option<RawExtractedForm>,
    active_label: Option<ActiveLabel>,
    active_select_control_idx: Option<usize>,
    active_option: Option<ActiveOption>,
    active_submit_button: Option<String>,
    active_link: Option<ActiveLink>,
    wrapper_stack: Vec<ValidationHints>,
}

fn on_end<F>(el: &mut Element<'_, '_>, f: F)
where
    F: FnOnce(&mut EndTag<'_>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let _ = el.on_end_tag(Box::new(f));
}

fn has_class_token(class_attr: Option<&str>, target: &str) -> bool {
    class_attr.is_some_and(|cls| {
        cls.split_ascii_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case(target))
    })
}

fn extract_control_validation(
    el: &Element<'_, '_>,
    wrapper_stack: &[ValidationHints],
) -> ValidationHints {
    let mut hints = ValidationHints::default();

    for w in wrapper_stack {
        hints.merge_from(w);
    }

    if el.has_attribute("required")
        || el
            .get_attribute("aria-required")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        || el.get_attribute("data-required").is_some_and(|v| {
            let l = v.trim().to_ascii_lowercase();
            matches!(l.as_str(), "true" | "1" | "yes")
        })
        || has_class_token(el.get_attribute("class").as_deref(), "required")
    {
        hints.required = true;
    }

    if let Some(raw_rules) = el.get_attribute("data-validationrules") {
        hints.merge_from(&parse_chronoforms_validation_rules(&raw_rules));
    }

    hints
}

/// Parses ChronoForms / Semantic UI `data-validationrules` JSON payloads such as:
/// `{"identifier":"phone","rules":[{"type":"minLength[6]"},{"type":"maxLength[18]"},{"type":"required"}]}`.
fn parse_chronoforms_validation_rules(raw: &str) -> ValidationHints {
    let mut hints = ValidationHints::default();
    let decoded = decode_html_entities(raw);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&decoded) else {
        return hints;
    };
    let Some(rules) = value.get("rules").and_then(serde_json::Value::as_array) else {
        return hints;
    };

    for rule in rules {
        let Some(rule_type) = rule.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let lower = rule_type.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "required" | "empty" | "checked")
            || lower.starts_with("mincount[")
        {
            hints.required = true;
        } else if lower == "email" {
            hints.is_email = true;
        } else if let Some(num) = lower
            .strip_prefix("minlength[")
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            hints.min_length = Some(num);
        } else if let Some(num) = lower
            .strip_prefix("maxlength[")
            .and_then(|s| s.strip_suffix(']'))
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            hints.max_length = Some(num);
        }
    }

    hints
}

fn has_required_asterisk(ctrl: &RawControl, label_info: Option<&LabelInfo>) -> bool {
    if let Some(info) = label_info
        && info.text.trim().ends_with('*')
    {
        return true;
    }
    if let Some(ref ph) = ctrl.placeholder
        && ph.trim().ends_with('*')
    {
        return true;
    }
    false
}

fn extract_forms_from_html(html_bytes: &[u8], doc_rel_path: &Path) -> AppResult<ExtractedPageForms> {
    let state = Rc::new(RefCell::new(ExtractionState::default()));

    let st_title = Rc::clone(&state);
    let st_form = Rc::clone(&state);
    let st_label = Rc::clone(&state);
    let st_label_txt = Rc::clone(&state);
    let st_input = Rc::clone(&state);
    let st_textarea = Rc::clone(&state);
    let st_select = Rc::clone(&state);
    let st_option = Rc::clone(&state);
    let st_option_txt = Rc::clone(&state);
    let st_button = Rc::clone(&state);
    let st_button_txt = Rc::clone(&state);
    let st_link = Rc::clone(&state);
    let st_link_txt = Rc::clone(&state);
    let st_heading = Rc::clone(&state);
    let st_icon = Rc::clone(&state);
    let st_wrapper = Rc::clone(&state);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                text!("title", move |chunk| {
                    let mut st = st_title.borrow_mut();
                    st.page_title.push_str(chunk.as_str());
                    Ok(())
                }),
                element!("form", move |el| {
                    let mut st = st_form.borrow_mut();
                    let form_index = st.next_form_index;
                    st.next_form_index += 1;

                    let form = RawExtractedForm {
                        form_index,
                        id: clean_attr(el.get_attribute("id")),
                        name: clean_attr(el.get_attribute("name")),
                        form_class: clean_attr(el.get_attribute("class")),
                        action: clean_attr(el.get_attribute("action")),
                        method: el
                            .get_attribute("method")
                            .unwrap_or_else(|| "GET".to_string())
                            .trim()
                            .to_ascii_uppercase(),
                        ..RawExtractedForm::default()
                    };
                    st.current_form = Some(form);

                    let st_end = Rc::clone(&st_form);
                    on_end(el, move |_| {
                        let mut st = st_end.borrow_mut();
                        st.active_label = None;
                        st.active_select_control_idx = None;
                        st.active_option = None;
                        st.active_submit_button = None;
                        st.active_link = None;
                        st.wrapper_stack.clear();
                        if let Some(finished) = st.current_form.take() {
                            st.forms.push(finished);
                        }
                        Ok(())
                    });
                    Ok(())
                }),
                element!("form label", move |el| {
                    let mut st = st_label.borrow_mut();
                    if st.current_form.is_none() {
                        return Ok(());
                    }
                    st.active_label = Some(ActiveLabel {
                        for_attr: clean_attr(el.get_attribute("for")),
                        ..ActiveLabel::default()
                    });

                    let st_end = Rc::clone(&st_label);
                    on_end(el, move |_| {
                        let mut st = st_end.borrow_mut();
                        if let Some(lbl) = st.active_label.take() {
                            let text_clean = collapse_whitespace(&decode_html_entities(&lbl.text));
                            let info = LabelInfo {
                                text: text_clean,
                                link_href: lbl.link_href,
                                link_text: lbl.link_text,
                            };
                            if let Some(ref mut form) = st.current_form {
                                if let Some(ref for_id) = lbl.for_attr {
                                    form.labels_by_for.insert(for_id.clone(), info.clone());
                                }
                                for ctrl_idx in lbl.control_indices {
                                    if let Some(ctrl) = form.controls.get_mut(ctrl_idx)
                                        && ctrl.implicit_label.is_none()
                                    {
                                        ctrl.implicit_label = Some(info.clone());
                                    }
                                }
                            }
                        }
                        Ok(())
                    });
                    Ok(())
                }),
                text!("form label", move |chunk| {
                    let mut st = st_label_txt.borrow_mut();
                    if let Some(ref mut lbl) = st.active_label {
                        lbl.text.push_str(chunk.as_str());
                    }
                    Ok(())
                }),
                element!("form a[href]", move |el| {
                    let mut st = st_link.borrow_mut();
                    if st.current_form.is_none() {
                        return Ok(());
                    }
                    if let Some(href) = clean_attr(el.get_attribute("href")) {
                        st.active_link = Some(ActiveLink {
                            href,
                            text: String::new(),
                        });
                        let st_end = Rc::clone(&st_link);
                        on_end(el, move |_| {
                            let mut st = st_end.borrow_mut();
                            if let Some(link) = st.active_link.take() {
                                let link_text =
                                    collapse_whitespace(&decode_html_entities(&link.text));
                                if let Some(ref mut lbl) = st.active_label
                                    && lbl.link_href.is_none()
                                {
                                    lbl.link_href = Some(link.href.clone());
                                    if !link_text.is_empty() {
                                        lbl.link_text = Some(link_text.clone());
                                    }
                                }
                                if let Some(ref mut form) = st.current_form {
                                    form.privacy_links.push((link.href, link_text));
                                }
                            }
                            Ok(())
                        });
                    }
                    Ok(())
                }),
                text!("form a[href]", move |chunk| {
                    let mut st = st_link_txt.borrow_mut();
                    if let Some(ref mut link) = st.active_link {
                        link.text.push_str(chunk.as_str());
                    }
                    Ok(())
                }),
                element!("form input", move |el| {
                    let mut st = st_input.borrow_mut();
                    if st.current_form.is_none() {
                        return Ok(());
                    }
                    let input_type = el
                        .get_attribute("type")
                        .unwrap_or_else(|| "text".to_string())
                        .trim()
                        .to_ascii_lowercase();

                    if input_type == "submit" {
                        if let Some(ref mut form) = st.current_form {
                            if let Some(val) = clean_attr(el.get_attribute("value"))
                                && form.submit_label.is_none()
                            {
                                form.submit_label = Some(val);
                            }
                            if let Some(cls) = clean_attr(el.get_attribute("class"))
                                && form.submit_class.is_none()
                            {
                                form.submit_class = Some(cls);
                            }
                        }
                        return Ok(());
                    }

                    let hints = extract_control_validation(el, &st.wrapper_stack);
                    let effective_type = if hints.is_email && input_type == "text" {
                        "email".to_string()
                    } else {
                        input_type
                    };

                    let ctrl = RawControl {
                        name: clean_attr(el.get_attribute("name")),
                        id: clean_attr(el.get_attribute("id")),
                        placeholder: clean_attr(el.get_attribute("placeholder")),
                        aria_label: clean_attr(el.get_attribute("aria-label")),
                        title: clean_attr(el.get_attribute("title")),
                        required: hints.required,
                        disabled: el.has_attribute("disabled"),
                        implicit_label: None,
                        kind: RawControlKind::Input {
                            input_type: effective_type,
                            value: clean_attr(el.get_attribute("value")),
                            min: clean_attr(el.get_attribute("min")),
                            max: clean_attr(el.get_attribute("max")),
                            minlength: parse_u32_attr(el.get_attribute("minlength"))
                                .or(hints.min_length),
                            maxlength: parse_u32_attr(el.get_attribute("maxlength"))
                                .or(hints.max_length),
                            pattern: clean_attr(el.get_attribute("pattern")),
                        },
                    };

                    if let Some(ref mut form) = st.current_form {
                        let idx = form.controls.len();
                        form.controls.push(ctrl);
                        if let Some(ref mut lbl) = st.active_label {
                            lbl.control_indices.push(idx);
                        }
                    }
                    Ok(())
                }),
                element!("form textarea", move |el| {
                    let mut st = st_textarea.borrow_mut();
                    if st.current_form.is_none() {
                        return Ok(());
                    }
                    let hints = extract_control_validation(el, &st.wrapper_stack);
                    let ctrl = RawControl {
                        name: clean_attr(el.get_attribute("name")),
                        id: clean_attr(el.get_attribute("id")),
                        placeholder: clean_attr(el.get_attribute("placeholder")),
                        aria_label: clean_attr(el.get_attribute("aria-label")),
                        title: clean_attr(el.get_attribute("title")),
                        required: hints.required,
                        disabled: el.has_attribute("disabled") || el.has_attribute("readonly"),
                        implicit_label: None,
                        kind: RawControlKind::Textarea {
                            minlength: parse_u32_attr(el.get_attribute("minlength"))
                                .or(hints.min_length),
                            maxlength: parse_u32_attr(el.get_attribute("maxlength"))
                                .or(hints.max_length),
                        },
                    };
                    if let Some(ref mut form) = st.current_form {
                        let idx = form.controls.len();
                        form.controls.push(ctrl);
                        if let Some(ref mut lbl) = st.active_label {
                            lbl.control_indices.push(idx);
                        }
                    }
                    Ok(())
                }),
                element!("form select", move |el| {
                    let mut st = st_select.borrow_mut();
                    if st.current_form.is_none() {
                        return Ok(());
                    }
                    let hints = extract_control_validation(el, &st.wrapper_stack);
                    let ctrl = RawControl {
                        name: clean_attr(el.get_attribute("name")),
                        id: clean_attr(el.get_attribute("id")),
                        placeholder: clean_attr(el.get_attribute("placeholder")),
                        aria_label: clean_attr(el.get_attribute("aria-label")),
                        title: clean_attr(el.get_attribute("title")),
                        required: hints.required,
                        disabled: el.has_attribute("disabled"),
                        implicit_label: None,
                        kind: RawControlKind::Select {
                            options: Vec::new(),
                        },
                    };
                    if let Some(ref mut form) = st.current_form {
                        let idx = form.controls.len();
                        form.controls.push(ctrl);
                        st.active_select_control_idx = Some(idx);
                        if let Some(ref mut lbl) = st.active_label {
                            lbl.control_indices.push(idx);
                        }
                    }
                    let st_end = Rc::clone(&st_select);
                    on_end(el, move |_| {
                        st_end.borrow_mut().active_select_control_idx = None;
                        Ok(())
                    });
                    Ok(())
                }),
                element!("form select option", move |el| {
                    let mut st = st_option.borrow_mut();
                    if st.active_select_control_idx.is_none() {
                        return Ok(());
                    }
                    st.active_option = Some(ActiveOption {
                        value: el
                            .get_attribute("value")
                            .map(|v| decode_html_entities(v.trim())),
                        disabled: el.has_attribute("disabled"),
                        text: String::new(),
                    });
                    let st_end = Rc::clone(&st_option);
                    on_end(el, move |_| {
                        let mut st = st_end.borrow_mut();
                        if let (Some(sel_idx), Some(opt)) =
                            (st.active_select_control_idx, st.active_option.take())
                            && let Some(ref mut form) = st.current_form
                            && let Some(ctrl) = form.controls.get_mut(sel_idx)
                            && let RawControlKind::Select { ref mut options } = ctrl.kind
                        {
                            let label = collapse_whitespace(&decode_html_entities(&opt.text));
                            options.push(RawSelectOption {
                                value: opt.value,
                                label,
                                disabled: opt.disabled,
                            });
                        }
                        Ok(())
                    });
                    Ok(())
                }),
                text!("form select option", move |chunk| {
                    let mut st = st_option_txt.borrow_mut();
                    if let Some(ref mut opt) = st.active_option {
                        opt.text.push_str(chunk.as_str());
                    }
                    Ok(())
                }),
                element!("form button", move |el| {
                    let mut st = st_button.borrow_mut();
                    if st.current_form.is_none() {
                        return Ok(());
                    }
                    let btn_type = el
                        .get_attribute("type")
                        .unwrap_or_else(|| "submit".to_string())
                        .trim()
                        .to_ascii_lowercase();
                    if btn_type == "submit" {
                        if let Some(cls) = clean_attr(el.get_attribute("class"))
                            && let Some(ref mut form) = st.current_form
                            && form.submit_class.is_none()
                        {
                            form.submit_class = Some(cls);
                        }
                        st.active_submit_button = Some(String::new());
                        let st_end = Rc::clone(&st_button);
                        on_end(el, move |_| {
                            let mut st = st_end.borrow_mut();
                            if let Some(raw_text) = st.active_submit_button.take() {
                                let clean = collapse_whitespace(&decode_html_entities(&raw_text));
                                if !clean.is_empty()
                                    && let Some(ref mut form) = st.current_form
                                    && form.submit_label.is_none()
                                {
                                    form.submit_label = Some(clean);
                                }
                            }
                            Ok(())
                        });
                    }
                    Ok(())
                }),
                text!("form button", move |chunk| {
                    let mut st = st_button_txt.borrow_mut();
                    if let Some(ref mut buf) = st.active_submit_button {
                        buf.push_str(chunk.as_str());
                    }
                    Ok(())
                }),
                element!("form h1, form h2, form h3, form h4, form legend", move |_| {
                    if let Some(ref mut form) = st_heading.borrow_mut().current_form {
                        form.has_heading = true;
                    }
                    Ok(())
                }),
                element!(
                    "form .uk-form-icon, form [uk-icon], form .input-group-text",
                    move |_| {
                        if let Some(ref mut form) = st_icon.borrow_mut().current_form {
                            form.has_input_icons = true;
                        }
                        Ok(())
                    }
                ),
                element!(
                    "form div[data-validationrules], form p[data-validationrules], form li[data-validationrules], form fieldset[data-validationrules], form div.required, form p.required, form li.required, form fieldset.required",
                    move |el| {
                        let mut st = st_wrapper.borrow_mut();
                        if st.current_form.is_none() {
                            return Ok(());
                        }
                        let mut hints = ValidationHints::default();
                        if let Some(raw_rules) = el.get_attribute("data-validationrules") {
                            hints.merge_from(&parse_chronoforms_validation_rules(&raw_rules));
                        }
                        if has_class_token(el.get_attribute("class").as_deref(), "required") {
                            hints.required = true;
                        }
                        st.wrapper_stack.push(hints);

                        let st_end = Rc::clone(&st_wrapper);
                        on_end(el, move |_| {
                            st_end.borrow_mut().wrapper_stack.pop();
                            Ok(())
                        });
                        Ok(())
                    }
                ),
            ],
            ..Settings::new()
        },
        |_chunk: &[u8]| {},
    );

    rewriter
        .write(html_bytes)
        .and_then(|()| rewriter.end())
        .map_err(|err| AppError::HtmlRewrite {
            url: doc_rel_path.display().to_string(),
            message: err.to_string(),
        })?;

    let final_state = state.take();
    Ok(ExtractedPageForms {
        page_title: collapse_whitespace(&decode_html_entities(&final_state.page_title)),
        forms: final_state.forms,
    })
}

// ============================================================================
// Form filtering & conversion to ECF OpenAPI 3.1 schema
// ============================================================================

fn classify_skip_reason(form: &RawExtractedForm) -> Option<String> {
    let action_lower = form
        .action
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();

    // 1. Login / authentication forms.
    let has_password = form.controls.iter().any(|c| {
        matches!(
            &c.kind,
            RawControlKind::Input { input_type, .. } if input_type == "password"
        )
    });
    if has_password || action_lower.contains("com_users") {
        return Some("form di login/autenticazione".to_string());
    }

    // 2. Search forms.
    let visible_controls: Vec<&RawControl> = form
        .controls
        .iter()
        .filter(|c| is_visible_usable_control(c))
        .collect();

    if visible_controls.is_empty() {
        return Some("nessun campo compilabile".to_string());
    }

    if form.method == "GET" {
        let is_search_action =
            action_lower.contains("com_search") || action_lower.contains("com_finder");
        let is_single_search_input = visible_controls.len() == 1 && {
            let c = visible_controls[0];
            let is_search_type = matches!(
                &c.kind,
                RawControlKind::Input { input_type, .. } if input_type == "search"
            );
            let name_l = c.name.as_deref().unwrap_or("").to_ascii_lowercase();
            is_search_type
                || matches!(
                    name_l.as_str(),
                    "q" | "s" | "search" | "searchword" | "query" | "cerca"
                )
        };
        if is_search_action || is_single_search_input {
            return Some("form di ricerca (GET)".to_string());
        }
    }

    None
}

fn is_visible_usable_control(ctrl: &RawControl) -> bool {
    if ctrl.disabled {
        return false;
    }
    match &ctrl.kind {
        RawControlKind::Input { input_type, .. } => !matches!(
            input_type.as_str(),
            "hidden" | "submit" | "button" | "reset" | "image" | "file"
        ),
        RawControlKind::Textarea { .. } => {
            // Skip nameless, id-less, placeholder-less textareas (commonly legal blurbs).
            ctrl.name.is_some() || ctrl.id.is_some() || ctrl.placeholder.is_some()
        }
        RawControlKind::Select { .. } => true,
    }
}

fn build_ecf_payload(
    form: &RawExtractedForm,
    page_title: &str,
    rel_path: &Path,
    site_ctx: &SiteContext,
    default_privacy_url: Option<&str>,
    site_theme: Option<&EcfThemeInput>,
    config: &ReplaceFormsConfig,
) -> Option<EcfFormCreateRequest> {
    let mut fields: Vec<EcfFieldInput> = Vec::new();
    let mut used_keys: HashSet<String> = HashSet::new();

    // Pre-group radio and non-privacy checkbox inputs that share the same `name`.
    let mut grouped_handled: HashSet<String> = HashSet::new();

    let form_privacy_fallback =
        find_form_privacy_link(form, site_ctx.start_url.as_ref(), rel_path);

    for (idx, ctrl) in form.controls.iter().enumerate() {
        if !is_visible_usable_control(ctrl) {
            continue;
        }

        let label_info = resolve_label_info(form, ctrl);
        let raw_name = ctrl
            .name
            .as_deref()
            .or(ctrl.id.as_deref())
            .unwrap_or("");
        let clean_group_name = raw_name.trim_end_matches("[]").to_string();

        match &ctrl.kind {
            RawControlKind::Input {
                input_type,
                value,
                min,
                max,
                minlength,
                maxlength,
                pattern,
            } => {
                if input_type == "radio" {
                    let group_key = format!("radio:{clean_group_name}");
                    if !clean_group_name.is_empty() && !grouped_handled.insert(group_key) {
                        continue;
                    }
                    let mut options = Vec::new();
                    let mut any_required = ctrl.required;
                    for peer in &form.controls[idx..] {
                        if !is_visible_usable_control(peer) {
                            continue;
                        }
                        if let RawControlKind::Input {
                            input_type: peer_type,
                            value: peer_val,
                            ..
                        } = &peer.kind
                            && peer_type == "radio"
                            && peer
                                .name
                                .as_deref()
                                .unwrap_or("")
                                .trim_end_matches("[]")
                                == clean_group_name
                        {
                            any_required |= peer.required;
                            let peer_lbl = resolve_label_info(form, peer);
                            let opt_val = peer_val
                                .clone()
                                .or_else(|| peer_lbl.as_ref().map(|l| l.text.clone()))
                                .unwrap_or_else(|| format!("opzione_{}", options.len() + 1));
                            let opt_label = peer_lbl
                                .map(|l| l.text)
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| opt_val.clone());
                            options.push(EcfFieldOption {
                                value: truncate_chars(&opt_val, 120),
                                label: truncate_chars(&opt_label, 190),
                            });
                        }
                    }
                    if options.is_empty() {
                        continue;
                    }
                    let label = derive_group_label(&clean_group_name, ctrl, label_info.as_ref());
                    let key = unique_snake_key(&clean_group_name, &label, &mut used_keys);
                    fields.push(EcfFieldInput {
                        key,
                        label: truncate_chars(&label, 190),
                        field_type: "radio".to_string(),
                        required: any_required,
                        placeholder: None,
                        options: Some(options),
                        validation: None,
                        sort_order: fields.len(),
                    });
                    continue;
                }

                if input_type == "checkbox" {
                    let lbl_text = derive_control_label(ctrl, label_info.as_ref());
                    if is_privacy_checkbox(raw_name, ctrl.id.as_deref(), &lbl_text) {
                        let resolved_privacy_url = resolve_privacy_url_for_field(
                            label_info.as_ref(),
                            form_privacy_fallback.as_ref(),
                            default_privacy_url,
                            site_ctx.start_url.as_ref(),
                            rel_path,
                        );
                        let key = unique_snake_key(raw_name, &lbl_text, &mut used_keys);
                        if let Some((link_url, link_text)) = resolved_privacy_url {
                            fields.push(EcfFieldInput {
                                key,
                                label: truncate_chars(&lbl_text, 190),
                                field_type: "privacy_consent".to_string(),
                                required: true,
                                placeholder: None,
                                options: None,
                                validation: Some(EcfFieldValidation {
                                    link_url: Some(link_url),
                                    link_text: Some(link_text),
                                    ..EcfFieldValidation::default()
                                }),
                                sort_order: fields.len(),
                            });
                        } else {
                            // Fallback to standard checkbox when no valid URI is available for link_url.
                            fields.push(EcfFieldInput {
                                key,
                                label: truncate_chars(&lbl_text, 190),
                                field_type: "checkbox".to_string(),
                                required: true,
                                placeholder: None,
                                options: Some(vec![EcfFieldOption {
                                    value: value.clone().unwrap_or_else(|| "1".to_string()),
                                    label: truncate_chars(&lbl_text, 190),
                                }]),
                                validation: None,
                                sort_order: fields.len(),
                            });
                        }
                        continue;
                    }

                    let group_key = format!("checkbox:{clean_group_name}");
                    if !clean_group_name.is_empty() && !grouped_handled.insert(group_key) {
                        continue;
                    }

                    let mut options = Vec::new();
                    let mut any_required = ctrl.required;
                    for peer in &form.controls[idx..] {
                        if !is_visible_usable_control(peer) {
                            continue;
                        }
                        if let RawControlKind::Input {
                            input_type: peer_type,
                            value: peer_val,
                            ..
                        } = &peer.kind
                            && peer_type == "checkbox"
                            && peer
                                .name
                                .as_deref()
                                .unwrap_or("")
                                .trim_end_matches("[]")
                                == clean_group_name
                        {
                            any_required |= peer.required;
                            let peer_lbl = resolve_label_info(form, peer);
                            let peer_text = derive_control_label(peer, peer_lbl.as_ref());
                            let opt_val = peer_val.clone().unwrap_or_else(|| "1".to_string());
                            options.push(EcfFieldOption {
                                value: truncate_chars(&opt_val, 120),
                                label: truncate_chars(&peer_text, 190),
                            });
                        }
                    }
                    if options.is_empty() {
                        options.push(EcfFieldOption {
                            value: value.clone().unwrap_or_else(|| "1".to_string()),
                            label: truncate_chars(&lbl_text, 190),
                        });
                    }
                    let label = if options.len() > 1 {
                        derive_group_label(&clean_group_name, ctrl, label_info.as_ref())
                    } else {
                        lbl_text
                    };
                    let key = unique_snake_key(&clean_group_name, &label, &mut used_keys);
                    fields.push(EcfFieldInput {
                        key,
                        label: truncate_chars(&label, 190),
                        field_type: "checkbox".to_string(),
                        required: any_required,
                        placeholder: None,
                        options: Some(options),
                        validation: None,
                        sort_order: fields.len(),
                    });
                    continue;
                }

                // Scalar input types mapped strictly onto ECF's enum.
                let label = derive_control_label(ctrl, label_info.as_ref());
                let key = unique_snake_key(raw_name, &label, &mut used_keys);
                let (ecf_type, inferred_icon) =
                    infer_input_type_and_icon(input_type, &key, &label, ctrl.placeholder.as_deref());
                let is_required = ctrl.required || has_required_asterisk(ctrl, label_info.as_ref());

                let mut validation = EcfFieldValidation {
                    min: min.clone(),
                    max: max.clone(),
                    min_length: *minlength,
                    max_length: *maxlength,
                    regex: pattern.clone(),
                    icon: if form.has_input_icons {
                        inferred_icon.map(ToOwned::to_owned)
                    } else {
                        None
                    },
                    ..EcfFieldValidation::default()
                };
                if ecf_type != "number" && ecf_type != "date" {
                    validation.min = None;
                    validation.max = None;
                }

                fields.push(EcfFieldInput {
                    key,
                    label: truncate_chars(&label, 190),
                    field_type: ecf_type.to_string(),
                    required: is_required,
                    placeholder: ctrl.placeholder.as_deref().map(|p| truncate_chars(p, 190)),
                    options: None,
                    validation: if validation.is_empty() {
                        None
                    } else {
                        Some(validation)
                    },
                    sort_order: fields.len(),
                });
            }
            RawControlKind::Textarea {
                minlength,
                maxlength,
            } => {
                let label = derive_control_label(ctrl, label_info.as_ref());
                let key = unique_snake_key(raw_name, &label, &mut used_keys);
                let is_required = ctrl.required || has_required_asterisk(ctrl, label_info.as_ref());
                let validation = EcfFieldValidation {
                    min_length: *minlength,
                    max_length: *maxlength,
                    ..EcfFieldValidation::default()
                };
                fields.push(EcfFieldInput {
                    key,
                    label: truncate_chars(&label, 190),
                    field_type: "textarea".to_string(),
                    required: is_required,
                    placeholder: ctrl.placeholder.as_deref().map(|p| truncate_chars(p, 190)),
                    options: None,
                    validation: if validation.is_empty() {
                        None
                    } else {
                        Some(validation)
                    },
                    sort_order: fields.len(),
                });
            }
            RawControlKind::Select { options } => {
                let mut ecf_options = Vec::new();
                let mut select_placeholder = ctrl.placeholder.clone();
                for (opt_idx, opt) in options.iter().enumerate() {
                    if opt.disabled && opt.value.as_deref().unwrap_or("").is_empty() {
                        if select_placeholder.is_none() && !opt.label.is_empty() {
                            select_placeholder = Some(opt.label.clone());
                        }
                        continue;
                    }
                    let val = opt.value.as_deref().unwrap_or(&opt.label).trim();
                    if opt_idx == 0 && val.is_empty() {
                        if select_placeholder.is_none() && !opt.label.is_empty() {
                            select_placeholder = Some(opt.label.clone());
                        }
                        continue;
                    }
                    if val.is_empty() && opt.label.is_empty() {
                        continue;
                    }
                    let final_label = if opt.label.is_empty() {
                        val.to_string()
                    } else {
                        opt.label.clone()
                    };
                    let final_val = if val.is_empty() {
                        final_label.clone()
                    } else {
                        val.to_string()
                    };
                    ecf_options.push(EcfFieldOption {
                        value: truncate_chars(&final_val, 120),
                        label: truncate_chars(&final_label, 190),
                    });
                }
                if ecf_options.is_empty() {
                    continue;
                }
                let label = derive_control_label(ctrl, label_info.as_ref());
                let key = unique_snake_key(raw_name, &label, &mut used_keys);
                let is_required = ctrl.required || has_required_asterisk(ctrl, label_info.as_ref());
                fields.push(EcfFieldInput {
                    key,
                    label: truncate_chars(&label, 190),
                    field_type: "select".to_string(),
                    required: is_required,
                    placeholder: select_placeholder.as_deref().map(|p| truncate_chars(p, 190)),
                    options: Some(ecf_options),
                    validation: None,
                    sort_order: fields.len(),
                });
            }
        }
    }

    if fields.is_empty() {
        return None;
    }

    let form_name = derive_form_name(form, page_title, rel_path, site_ctx.site_host.as_deref());
    let layout = detect_form_layout(form);

    let mut merged_theme = site_theme.cloned().unwrap_or_default();
    if let Some(ref lbl) = form.submit_label {
        let sanitized = collapse_whitespace(
            &lbl.replace([';', '{', '}', '<', '>'], ""),
        );
        if !sanitized.is_empty() {
            merged_theme.submit_label = Some(truncate_chars(&sanitized, 60));
        }
    }
    if config.auto_style
        && layout.is_semantic_ui
        && merged_theme.radius.as_deref().is_none_or(|r| r == "0px")
    {
        merged_theme.radius = Some("4px".to_string());
    }

    let custom_css = if config.auto_style {
        Some(build_matching_custom_css(&layout, !form.has_heading))
    } else {
        None
    };

    let style = if merged_theme.is_empty() && custom_css.is_none() {
        None
    } else {
        Some(EcfStyleInput {
            theme: merged_theme,
            custom_css,
        })
    };

    let (notify_enabled, notify_recipients, notify_reply_to_field) =
        if !config.notify_recipients.is_empty() {
            let reply_to = fields
                .iter()
                .find(|f| f.field_type == "email")
                .map(|f| f.key.clone());
            (Some(true), Some(config.notify_recipients.clone()), reply_to)
        } else {
            (None, None, None)
        };

    let status_str = match config.status {
        EcfFormStatus::Draft => "draft",
        EcfFormStatus::Active => "active",
    }
    .to_string();

    Some(EcfFormCreateRequest {
        name: truncate_chars(&form_name, 190),
        description: None,
        status: status_str,
        style,
        notify_enabled,
        notify_recipients,
        notify_reply_to_field,
        fields,
    })
}

#[derive(Debug, Default)]
struct DetectedFormLayout {
    placeholder_only_inputs: bool,
    full_width_submit: bool,
    large_submit: bool,
    is_semantic_ui: bool,
}

fn detect_form_layout(form: &RawExtractedForm) -> DetectedFormLayout {
    let mut text_like_total = 0usize;
    let mut placeholder_without_label = 0usize;

    for ctrl in &form.controls {
        if !is_visible_usable_control(ctrl) {
            continue;
        }
        let is_text_like = match &ctrl.kind {
            RawControlKind::Textarea { .. } => true,
            RawControlKind::Input { input_type, .. } => {
                !matches!(input_type.as_str(), "checkbox" | "radio")
            }
            RawControlKind::Select { .. } => false,
        };
        if is_text_like {
            text_like_total += 1;
            let has_label = resolve_label_info(form, ctrl).is_some();
            if !has_label && ctrl.placeholder.is_some() {
                placeholder_without_label += 1;
            }
        }
    }

    let placeholder_only_inputs =
        text_like_total >= 2 && placeholder_without_label * 4 >= text_like_total * 3;

    let submit_tokens: Vec<String> = form
        .submit_class
        .as_deref()
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let full_width_submit = submit_tokens.iter().any(|t| {
        matches!(
            t.as_str(),
            "uk-width-1-1" | "w-100" | "btn-block" | "fluid" | "full-width" | "width-full" | "col-12"
        )
    });
    let large_submit = submit_tokens
        .iter()
        .any(|t| matches!(t.as_str(), "uk-button-large" | "btn-lg" | "large"));

    let form_tokens: Vec<String> = form
        .form_class
        .as_deref()
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let is_semantic_ui = form_tokens.iter().any(|t| t == "g3-form")
        || (form_tokens.iter().any(|t| t == "ui") && form_tokens.iter().any(|t| t == "form"));

    DetectedFormLayout {
        placeholder_only_inputs,
        full_width_submit,
        large_submit,
        is_semantic_ui,
    }
}

fn build_matching_custom_css(layout: &DetectedFormLayout, hide_title: bool) -> String {
    let mut rules: Vec<&str> = Vec::new();

    // Integrate cleanly into the host page without an extra outer card/frame.
    rules.push(".ecf-form{border:0;box-shadow:none;padding:0;background:transparent;}");

    if hide_title {
        rules.push(".ecf-title,.ecf-description{display:none;}");
    } else {
        rules.push(".ecf-description{display:none;}");
    }

    rules.push(".ecf-fields{gap:14px;}");
    rules.push(".ecf-input,.ecf-textarea,.ecf-select{padding:11px 14px;font-size:0.95rem;}");
    rules.push(".ecf-textarea{min-height:115px;}");

    if layout.placeholder_only_inputs {
        rules.push(
            ".ecf-field-text .ecf-label,.ecf-field-email .ecf-label,.ecf-field-textarea .ecf-label,.ecf-field-number .ecf-label{position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;}",
        );
    }

    // Keep privacy link aligned with the site typography instead of raw browser #0000ee blue.
    rules.push(".ecf-field-privacy_consent{margin-top:6px;}");
    rules.push(".ecf-field-privacy_consent a{color:inherit;text-decoration:underline;}");

    if layout.full_width_submit {
        rules.push(".ecf-actions{display:flex;justify-content:center;margin-top:16px;}");
        if layout.large_submit {
            rules.push(
                ".ecf-submit{width:100%;padding:15px 24px;letter-spacing:0.06em;font-weight:500;}",
            );
        } else {
            rules.push(".ecf-submit{width:100%;padding:12px 24px;font-weight:500;}");
        }
    } else if layout.large_submit {
        rules.push(".ecf-submit{padding:14px 28px;font-weight:500;}");
    }

    rules.join("\n")
}

fn infer_input_type_and_icon(
    html_type: &str,
    key: &str,
    label: &str,
    placeholder: Option<&str>,
) -> (&'static str, Option<&'static str>) {
    let hay = format!(
        "{} {} {}",
        key.to_ascii_lowercase(),
        label.to_ascii_lowercase(),
        placeholder.unwrap_or("").to_ascii_lowercase()
    );

    match html_type {
        "email" => ("email", Some("mail")),
        "number" | "range" => ("number", Some("hash")),
        "date" => ("date", Some("calendar")),
        "tel" => ("text", Some("phone")),
        "url" => ("text", Some("link")),
        _ => {
            if hay.contains("email") || hay.contains("e-mail") || hay.contains("posta elettronica") {
                ("email", Some("mail"))
            } else if hay.contains("tel")
                || hay.contains("phone")
                || hay.contains("cell")
                || hay.contains("mobile")
            {
                ("text", Some("phone"))
            } else if hay.contains("nome")
                || hay.contains("cognome")
                || hay.contains("name")
                || hay.contains("referente")
            {
                ("text", Some("user"))
            } else if hay.contains("indirizzo") || hay.contains("address") || hay.contains("via ") {
                ("text", Some("home"))
            } else if hay.contains("citt")
                || hay.contains("city")
                || hay.contains("cap")
                || hay.contains("provincia")
                || hay.contains("localit")
            {
                ("text", Some("map-pin"))
            } else if hay.contains("aziend")
                || hay.contains("company")
                || hay.contains("ditta")
                || hay.contains("ragione")
            {
                ("text", Some("briefcase"))
            } else if hay.contains("sito") || hay.contains("website") || hay.contains("url") {
                ("text", Some("globe"))
            } else {
                ("text", None)
            }
        }
    }
}

fn is_privacy_checkbox(name: &str, id: Option<&str>, label: &str) -> bool {
    let hay = format!(
        "{} {} {}",
        name.to_ascii_lowercase(),
        id.unwrap_or("").to_ascii_lowercase(),
        label.to_ascii_lowercase()
    );
    hay.contains("privacy")
        || hay.contains("gdpr")
        || hay.contains("trattamento")
        || hay.contains("consenso")
        || hay.contains("informativa")
}

fn resolve_label_info(form: &RawExtractedForm, ctrl: &RawControl) -> Option<LabelInfo> {
    if let Some(ref id) = ctrl.id
        && let Some(info) = form.labels_by_for.get(id)
        && !info.text.is_empty()
    {
        return Some(info.clone());
    }
    if let Some(ref info) = ctrl.implicit_label
        && !info.text.is_empty()
    {
        return Some(info.clone());
    }
    None
}

fn derive_control_label(ctrl: &RawControl, label_info: Option<&LabelInfo>) -> String {
    if let Some(info) = label_info {
        let clean = info.text.trim().trim_end_matches('*').trim();
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    if let Some(ref aria) = ctrl.aria_label
        && !aria.is_empty()
    {
        return aria.clone();
    }
    if let Some(ref ph) = ctrl.placeholder
        && !ph.is_empty()
    {
        return ph.trim_end_matches('*').trim().to_string();
    }
    if let Some(ref title) = ctrl.title
        && !title.is_empty()
    {
        return title.clone();
    }
    if let Some(ref name) = ctrl.name {
        return humanize_key(name);
    }
    if let Some(ref id) = ctrl.id {
        return humanize_key(id);
    }
    "Campo".to_string()
}

fn derive_group_label(group_name: &str, ctrl: &RawControl, label_info: Option<&LabelInfo>) -> String {
    if !group_name.is_empty() {
        return humanize_key(group_name);
    }
    derive_control_label(ctrl, label_info)
}

fn derive_form_name(
    form: &RawExtractedForm,
    page_title: &str,
    rel_path: &Path,
    site_host: Option<&str>,
) -> String {
    let page_part = if !page_title.is_empty() {
        page_title.to_string()
    } else {
        let stem = rel_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("form");
        if stem == "index" {
            rel_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .map(humanize_key)
                .unwrap_or_else(|| "Home".to_string())
        } else {
            humanize_key(stem)
        }
    };

    match site_host {
        Some(host) if !page_part.to_ascii_lowercase().contains(&host.to_ascii_lowercase()) => {
            format!("{host} — {page_part}")
        }
        _ => {
            if let Some(id_or_name) = form.name.as_deref().or(form.id.as_deref())
                && page_part == "Home"
            {
                format!("{page_part} ({id_or_name})")
            } else {
                page_part
            }
        }
    }
}

fn find_form_privacy_link(
    form: &RawExtractedForm,
    base_url: Option<&Url>,
    doc_rel_path: &Path,
) -> Option<(String, String)> {
    for (href, text) in &form.privacy_links {
        let hay = format!("{} {}", href.to_ascii_lowercase(), text.to_ascii_lowercase());
        if (hay.contains("privacy") || hay.contains("informativa") || hay.contains("cookie"))
            && let Some(norm) = normalize_privacy_link_url(href, base_url, doc_rel_path)
        {
            let label = if text.is_empty() {
                "Informativa Privacy".to_string()
            } else {
                text.clone()
            };
            return Some((norm, label));
        }
    }
    None
}

fn resolve_privacy_url_for_field(
    label_info: Option<&LabelInfo>,
    form_fallback: Option<&(String, String)>,
    default_privacy_url: Option<&str>,
    base_url: Option<&Url>,
    doc_rel_path: &Path,
) -> Option<(String, String)> {
    if let Some(info) = label_info
        && let Some(ref href) = info.link_href
        && let Some(norm) = normalize_privacy_link_url(href, base_url, doc_rel_path)
    {
        let text = info
            .link_text
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Informativa Privacy".to_string());
        return Some((norm, text));
    }
    if let Some(found) = form_fallback {
        return Some(found.clone());
    }
    default_privacy_url.map(|u| (u.to_string(), "Informativa Privacy".to_string()))
}

/// Normalizes a privacy policy link for ECF `privacy_consent`:
/// - Same-site URLs and relative paths are normalized to a clean root-relative path (e.g. `/privacy.html`)
///   so the embedded form always links to the current site (localhost, staging, or new domain).
/// - External URLs (e.g. `https://www.iubenda.com/...`) are kept as absolute `http(s)` URLs.
fn normalize_privacy_link_url(
    raw: &str,
    base_url: Option<&Url>,
    doc_rel_path: &Path,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("//")
        || trimmed.contains(['<', '>', '"', '\'', '\\'])
        || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }

    if let Ok(parsed) = Url::parse(trimmed) {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        if let Some(base) = base_url
            && is_same_site(base, &parsed)
        {
            let mut root_rel = parsed.path().to_string();
            if !root_rel.starts_with('/') {
                root_rel.insert(0, '/');
            }
            if let Some(q) = parsed.query() {
                root_rel.push('?');
                root_rel.push_str(q);
            }
            if let Some(f) = parsed.fragment() {
                root_rel.push('#');
                root_rel.push_str(f);
            }
            return Some(root_rel);
        }
        return Some(parsed.to_string());
    }

    match resolve_local_ref(doc_rel_path, trimmed) {
        LocalRef::Local {
            path,
            query,
            fragment,
            ..
        } => {
            let mut out = to_rewritten_url(
                &path,
                Path::new("index.html"),
                LinkMode::RootRelative,
                None,
            );
            if let Some(q) = query {
                out.push('?');
                out.push_str(&q);
            }
            if let Some(f) = fragment {
                out.push('#');
                out.push_str(&f);
            }
            Some(out)
        }
        LocalRef::Ignored | LocalRef::Invalid => None,
    }
}

fn unique_snake_key(raw_name: &str, fallback_label: &str, used: &mut HashSet<String>) -> String {
    let source = if !raw_name.trim().is_empty() {
        raw_name
    } else {
        fallback_label
    };
    let mut base = to_snake_case(source);
    if base.is_empty() {
        base = "campo".to_string();
    }
    if base.len() > 56 {
        base.truncate(56);
        base = base.trim_end_matches('_').to_string();
    }
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn to_snake_case(input: &str) -> String {
    // Strip Joomla array wrappers like `jform[contact_name]` -> `contact_name`.
    let cleaned = if let Some(start) = input.find('[')
        && let Some(end) = input[start + 1..].find(']')
    {
        let inner = &input[start + 1..start + 1 + end];
        if !inner.is_empty() { inner } else { input }
    } else {
        input
    };

    let mut out = String::new();
    let mut prev_underscore = true;
    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    out.trim_matches('_').to_string()
}

fn humanize_key(raw: &str) -> String {
    let snake = to_snake_case(raw);
    let spaced = snake.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Campo".to_string(),
    }
}

// ============================================================================
// HTML Form Replacement (lol_html streaming rewrite)
// ============================================================================

fn replace_forms_in_html(
    html_bytes: &[u8],
    doc_rel_path: &Path,
    replacements: &HashMap<usize, MappedFormRecord>,
) -> AppResult<(Vec<u8>, usize)> {
    if replacements.is_empty() {
        return Ok((html_bytes.to_vec(), 0));
    }

    // Collect distinct embed script URLs required by replaced forms on this page.
    let mut required_scripts: Vec<String> = Vec::new();
    for rec in replacements.values() {
        if !required_scripts.contains(&rec.embed_url) {
            required_scripts.push(rec.embed_url.clone());
        }
    }

    let form_counter = Rc::new(RefCell::new(0usize));
    let replaced_count = Rc::new(RefCell::new(0usize));
    let existing_scripts: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));
    let scripts_injected = Rc::new(RefCell::new(false));

    let counter_ref = Rc::clone(&form_counter);
    let replaced_ref = Rc::clone(&replaced_count);
    let existing_scripts_check = Rc::clone(&existing_scripts);
    let existing_scripts_body = Rc::clone(&existing_scripts);
    let replaced_body = Rc::clone(&replaced_count);
    let injected_body = Rc::clone(&scripts_injected);

    let required_scripts_body = required_scripts.clone();
    let mut output = Vec::with_capacity(html_bytes.len());

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("script[src]", move |el| {
                    if let Some(src) = el.get_attribute("src") {
                        existing_scripts_check
                            .borrow_mut()
                            .insert(src.trim().to_string());
                    }
                    Ok(())
                }),
                element!("form", move |el| {
                    let idx = {
                        let mut c = counter_ref.borrow_mut();
                        let cur = *c;
                        *c += 1;
                        cur
                    };
                    if let Some(rec) = replacements.get(&idx) {
                        let snippet = format!(
                            r#"<!-- joomla2static-ecf-form: {} --><div data-ecf-form="{}"></div>"#,
                            rec.uuid, rec.uuid
                        );
                        el.replace(&snippet, ContentType::Html);
                        *replaced_ref.borrow_mut() += 1;
                    }
                    Ok(())
                }),
                element!("body", move |el| {
                    let existing = Rc::clone(&existing_scripts_body);
                    let replaced = Rc::clone(&replaced_body);
                    let injected = Rc::clone(&injected_body);
                    let scripts = required_scripts_body.clone();
                    on_end(el, move |end| {
                        if *replaced.borrow() > 0 && !*injected.borrow() {
                            let already = existing.borrow();
                            let mut tags = String::new();
                            for url in &scripts {
                                if !already.contains(url) {
                                    tags.push_str(&format!(
                                        "\n<script src=\"{url}\" async></script>"
                                    ));
                                }
                            }
                            if !tags.is_empty() {
                                end.before(&tags, ContentType::Html);
                            }
                            *injected.borrow_mut() = true;
                        }
                        Ok(())
                    });
                    Ok(())
                }),
            ],
            ..Settings::new()
        },
        |chunk: &[u8]| {
            output.extend_from_slice(chunk);
        },
    );

    rewriter
        .write(html_bytes)
        .and_then(|()| rewriter.end())
        .map_err(|err| AppError::HtmlRewrite {
            url: doc_rel_path.display().to_string(),
            message: err.to_string(),
        })?;

    let count = *replaced_count.borrow();

    // Fallback when the HTML fragment has no `</body>` tag.
    if count > 0 && !*scripts_injected.borrow() {
        let already = existing_scripts.borrow();
        for url in &required_scripts {
            if !already.contains(url) {
                output.extend_from_slice(
                    format!("\n<script src=\"{url}\" async></script>\n").as_bytes(),
                );
            }
        }
    }

    Ok((output, count))
}

// ============================================================================
// Site context, manifest persistence & fingerprinting
// ============================================================================

#[derive(Default)]
struct SiteContext {
    start_url: Option<Url>,
    site_host: Option<String>,
    site_slug: String,
    detected_privacy_url: Option<String>,
}

async fn load_site_context(output_dir: &Path, report_path: Option<&Path>) -> SiteContext {
    let json_path = report_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| output_dir.join("migration-report.json"));

    let mut ctx = SiteContext {
        site_slug: output_dir
            .file_name()
            .and_then(|s| s.to_str())
            .map(to_snake_case)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "site".to_string()),
        ..SiteContext::default()
    };

    let Ok(raw) = tokio::fs::read_to_string(&json_path).await else {
        return ctx;
    };
    let Ok(report) = serde_json::from_str::<MigrationReport>(&raw) else {
        return ctx;
    };

    if let Ok(parsed) = Url::parse(&report.start_url) {
        if let Some(host) = parsed.host_str() {
            let clean_host = host.strip_prefix("www.").unwrap_or(host).to_string();
            ctx.site_slug = to_snake_case(&clean_host);
            ctx.site_host = Some(clean_host);
        }
        ctx.start_url = Some(parsed);
    }

    // Best-effort auto-discovery of a local root-relative privacy policy path from crawled pages.
    let mut best_privacy: Option<(u8, String)> = None;
    for page in &report.pages {
        let lower = page.relative_path.to_ascii_lowercase();
        let score = if lower.contains("privacy") {
            3
        } else if lower.contains("informativa-cookies") || lower.contains("cookie") {
            2
        } else if lower.contains("condizioni") || lower.contains("note-legali") {
            1
        } else {
            0
        };
        if score > 0 && best_privacy.as_ref().is_none_or(|(s, _)| score > *s) {
            let root_rel = to_rewritten_url(
                Path::new(&page.relative_path),
                Path::new("index.html"),
                LinkMode::RootRelative,
                None,
            );
            best_privacy = Some((score, root_rel));
        }
    }
    ctx.detected_privacy_url = best_privacy.map(|(_, u)| u);

    ctx
}

fn resolve_default_privacy_url(explicit: Option<&str>, site_ctx: &SiteContext) -> Option<String> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if let Ok(parsed) = Url::parse(trimmed)
                && matches!(parsed.scheme(), "http" | "https")
            {
                return Some(parsed.to_string());
            }
            if let Some(norm) =
                normalize_privacy_link_url(trimmed, None, Path::new("index.html"))
            {
                return Some(norm);
            }
        }
    }
    if let Some(ref detected) = site_ctx.detected_privacy_url {
        return Some(detected.clone());
    }
    Some("/privacy".to_string())
}

async fn load_manifest(path: &Path, api_url: &str) -> FormsManifest {
    match tokio::fs::read_to_string(path).await {
        Ok(raw) => match serde_json::from_str::<FormsManifest>(&raw) {
            Ok(mut m) => {
                if m.api_url.is_empty() {
                    m.api_url = api_url.to_string();
                }
                m
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "ignoring invalid existing forms-map.json");
                FormsManifest {
                    api_url: api_url.to_string(),
                    forms: BTreeMap::new(),
                }
            }
        },
        Err(_) => FormsManifest {
            api_url: api_url.to_string(),
            forms: BTreeMap::new(),
        },
    }
}

async fn save_manifest(path: &Path, manifest: &FormsManifest) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(manifest)?;
    tokio::fs::write(path, json)
        .await
        .with_context(|| format!("impossibile salvare '{}'", path.display()))?;
    Ok(())
}

/// Computes a deterministic 128-bit hex fingerprint over the form's structural fields + submit label
/// so identical forms repeated across multiple pages deduplicate cleanly.
fn compute_form_fingerprint(payload: &EcfFormCreateRequest) -> String {
    #[derive(Serialize)]
    struct StructuralKey<'a> {
        fields: &'a [EcfFieldInput],
        submit_label: Option<&'a str>,
    }

    let key = StructuralKey {
        fields: &payload.fields,
        submit_label: payload
            .style
            .as_ref()
            .and_then(|s| s.theme.submit_label.as_deref()),
    };
    let serialized = serde_json::to_string(&key).unwrap_or_default();
    let h1 = fnv1a_64(serialized.as_bytes(), 0xcbf29ce484222325);
    let h2 = fnv1a_64(serialized.as_bytes(), 0x84222325cbf29ce4);
    format!("{h1:016x}{h2:016x}")
}

fn fnv1a_64(bytes: &[u8], offset: u64) -> u64 {
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = offset;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Computes a deterministic `Idempotency-Key` (<= 128 chars) derived from the full
/// serialized [`EcfFormCreateRequest`] payload so identical retries replay safely (`200 OK`)
/// while changing status, theme, or notification settings never triggers `HTTP 409`.
fn build_idempotency_key(site_slug: &str, payload: &EcfFormCreateRequest) -> String {
    let serialized = serde_json::to_vec(payload).unwrap_or_default();
    let h1 = fnv1a_64(&serialized, 0xcbf29ce484222325);
    let h2 = fnv1a_64(&serialized, 0x84222325cbf29ce4);
    let slug = truncate_chars(site_slug, 48);
    let key = format!("j2s-p-{slug}-{h1:016x}{h2:016x}");
    truncate_chars(&key, 128)
}

// ============================================================================
// General helpers
// ============================================================================

fn clean_attr(raw: Option<String>) -> Option<String> {
    raw.map(|v| collapse_whitespace(&decode_html_entities(&v)))
        .filter(|s| !s.is_empty())
}

fn parse_u32_attr(raw: Option<String>) -> Option<u32> {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

fn collect_html_files(root: &Path) -> AppResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk_html_dir(root, root, &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_html_dir(root: &Path, current: &Path, out: &mut Vec<PathBuf>) -> AppResult<()> {
    let entries = std::fs::read_dir(current).map_err(|source| AppError::Io {
        path: current.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| AppError::Io {
            path: current.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| AppError::Io {
            path: path.clone(),
            source,
        })?;

        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            walk_html_dir(root, &path, out)?;
        } else if file_type.is_file() {
            let ext_is_html = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
            if !ext_is_html {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                if rel == Path::new("migration-report.html") {
                    continue;
                }
                out.push(rel.to_path_buf());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHRONOFORMS_FIXTURE: &str = r#"<!doctype html>
<html>
<head>
  <title>Contatti — Arredo Bagno Mira</title>
  <script>var tpl = '<form><input name="fake"></form>';</script>
</head>
<body>
  <form id="search-box" action="/cerca" method="get">
    <input type="search" name="q" placeholder="Cerca...">
  </form>
  <form id="contatti" class="G3-dynamic ui form G3-form" action="/contatti.html?chronoform=contatti" method="post">
    <input type="hidden" name="user_id" value="0">
    <input type="hidden" name="__cf_token" value="abc">
    <input name="nomecognome" placeholder="Nome e Cognome" id="nomecognome" type="text" required>
    <input name="email" placeholder="Email" id="email" type="text" required>
    <input name="phone" placeholder="Telefono" id="phone" type="text">
    <textarea name="messaggio" placeholder="Indica la tua richiesta" id="messaggio"></textarea>
    <textarea rows="3" disabled>INFORMATIVA LEGALE...</textarea>
    <label for="accettazione_privacy">Accettazione <a href="/privacy.html">Privacy</a></label>
    <input name="accettazione_privacy" value="1" id="accettazione_privacy" type="checkbox">
    <button type="submit" class="uk-button uk-button-default uk-button-large uk-width-1-1">INVIA</button>
  </form>
</body>
</html>"#;

    #[test]
    fn extracts_real_form_ignores_script_and_search_and_maps_ecf_fields() {
        let extracted = extract_forms_from_html(
            CHRONOFORMS_FIXTURE.as_bytes(),
            Path::new("contatti.html"),
        )
        .expect("extract");

        assert_eq!(extracted.page_title, "Contatti — Arredo Bagno Mira");
        // Only the 2 real DOM forms (not the '<form>' inside <script>).
        assert_eq!(extracted.forms.len(), 2);

        // First form is skipped as GET search.
        assert!(classify_skip_reason(&extracted.forms[0]).is_some());
        // Second form is migrable.
        assert!(classify_skip_reason(&extracted.forms[1]).is_none());

        let site_ctx = SiteContext {
            start_url: Some(Url::parse("https://www.arredobagnomira.it/").unwrap()),
            site_host: Some("arredobagnomira.it".to_string()),
            site_slug: "arredobagnomira_it".to_string(),
            detected_privacy_url: None,
        };
        let cfg = ReplaceFormsConfig {
            output_dir: PathBuf::from("./dist"),
            report_path: None,
            api_url: DEFAULT_ECF_API_URL.to_string(),
            api_key: None,
            status: EcfFormStatus::Draft,
            notify_recipients: vec!["info@example.it".to_string()],
            privacy_url: None,
            auto_style: true,
            dry_run: true,
            timeout: Duration::from_secs(30),
        };

        let site_theme = EcfThemeInput {
            primary: Some("#346ba8".to_string()),
            radius: Some("0px".to_string()),
            ..EcfThemeInput::default()
        };

        let payload = build_ecf_payload(
            &extracted.forms[1],
            &extracted.page_title,
            Path::new("contatti.html"),
            &site_ctx,
            None,
            Some(&site_theme),
            &cfg,
        )
        .expect("payload");

        assert_eq!(payload.status, "draft");
        assert!(payload.description.is_none());
        assert_eq!(payload.fields.len(), 5);
        assert_eq!(payload.fields[0].key, "nomecognome");
        assert_eq!(payload.fields[0].field_type, "text");
        // Original ChronoForms had no input icons, so no uninvited icons are added.
        assert!(payload.fields[0].validation.is_none());

        // Email promoted from type="text" -> type="email"
        assert_eq!(payload.fields[1].key, "email");
        assert_eq!(payload.fields[1].field_type, "email");

        assert_eq!(payload.fields[2].key, "phone");

        // Disabled legal textarea ignored; real textarea kept
        assert_eq!(payload.fields[3].key, "messaggio");
        assert_eq!(payload.fields[3].field_type, "textarea");

        // Privacy checkbox mapped to privacy_consent with root-relative link_url
        assert_eq!(payload.fields[4].key, "accettazione_privacy");
        assert_eq!(payload.fields[4].field_type, "privacy_consent");
        assert!(payload.fields[4].required);
        assert_eq!(
            payload.fields[4]
                .validation
                .as_ref()
                .and_then(|v| v.link_url.as_deref()),
            Some("/privacy.html")
        );

        let style = payload.style.as_ref().expect("style present");
        assert_eq!(style.theme.submit_label.as_deref(), Some("INVIA"));
        // Semantic UI / ChronoForms overrides 0px to subtle 4px rounded corners.
        assert_eq!(style.theme.radius.as_deref(), Some("4px"));
        let css = style.custom_css.as_deref().expect("customCss present");
        assert!(css.contains(".ecf-form{border:0;"));
        assert!(css.contains(".ecf-title,.ecf-description{display:none;}"));
        assert!(css.contains(".ecf-field-text .ecf-label"));
        assert!(css.contains(".ecf-submit{width:100%;"));
        assert_eq!(payload.notify_enabled, Some(true));
        assert_eq!(payload.notify_reply_to_field.as_deref(), Some("email"));
    }

    #[test]
    fn replaces_only_targeted_form_and_injects_embed_script_once() {
        let mut replacements = HashMap::new();
        replacements.insert(
            1usize,
            MappedFormRecord {
                id: 42,
                uuid: "11111111-2222-3333-4444-555555555555".to_string(),
                name: "Contatti".to_string(),
                status: "draft".to_string(),
                embed_url: "https://ecf.edysma.com/embed.js".to_string(),
                embed_snippet: String::new(),
                admin_url: None,
                pages: vec!["contatti.html".to_string()],
            },
        );

        let (out, count) = replace_forms_in_html(
            CHRONOFORMS_FIXTURE.as_bytes(),
            Path::new("contatti.html"),
            &replacements,
        )
        .expect("replace ok");

        assert_eq!(count, 1);
        let html = String::from_utf8(out).expect("utf8");
        // Search form untouched
        assert!(html.contains(r#"id="search-box""#));
        // Script string untouched
        assert!(html.contains(r#"var tpl = '<form><input name="fake"></form>';"#));
        // Contact form replaced by ECF div
        assert!(!html.contains(r#"id="contatti""#));
        assert!(html.contains(r#"<div data-ecf-form="11111111-2222-3333-4444-555555555555"></div>"#));
        // Embed script injected exactly once before </body>
        assert_eq!(
            html.matches(r#"<script src="https://ecf.edysma.com/embed.js" async></script>"#)
                .count(),
            1
        );
    }

    #[test]
    fn idempotency_key_changes_when_status_or_style_changes_to_prevent_409() {
        let base_payload = EcfFormCreateRequest {
            name: "Contatti".to_string(),
            description: None,
            status: "draft".to_string(),
            style: None,
            notify_enabled: None,
            notify_recipients: None,
            notify_reply_to_field: None,
            fields: vec![EcfFieldInput {
                key: "email".to_string(),
                label: "Email".to_string(),
                field_type: "email".to_string(),
                required: true,
                placeholder: None,
                options: None,
                validation: None,
                sort_order: 0,
            }],
        };

        let mut active_payload = base_payload.clone();
        active_payload.status = "active".to_string();

        let mut styled_payload = active_payload.clone();
        styled_payload.style = Some(EcfStyleInput {
            theme: EcfThemeInput {
                primary: Some("#346ba8".to_string()),
                ..EcfThemeInput::default()
            },
            custom_css: None,
        });

        // Structural fingerprint stays identical for deduplication across pages...
        assert_eq!(
            compute_form_fingerprint(&base_payload),
            compute_form_fingerprint(&active_payload)
        );
        // ...while Idempotency-Key changes whenever any payload field changes.
        let k_draft = build_idempotency_key("example_it", &base_payload);
        let k_active = build_idempotency_key("example_it", &active_payload);
        let k_styled = build_idempotency_key("example_it", &styled_payload);

        assert_ne!(k_draft, k_active);
        assert_ne!(k_active, k_styled);
        assert_eq!(k_styled, build_idempotency_key("example_it", &styled_payload));
        assert!(k_styled.len() <= 128);
    }

    #[test]
    fn normalizes_same_site_privacy_urls_to_root_relative_and_preserves_external() {
        let base = Url::parse("https://www.example.it/").unwrap();
        let doc = Path::new("sezione/contatti.html");

        assert_eq!(
            normalize_privacy_link_url("https://www.example.it/privacy.html", Some(&base), doc)
                .as_deref(),
            Some("/privacy.html")
        );
        assert_eq!(
            normalize_privacy_link_url("../privacy-policy.html", Some(&base), doc).as_deref(),
            Some("/privacy-policy.html")
        );
        assert_eq!(
            normalize_privacy_link_url(
                "https://www.iubenda.com/privacy-policy/12345",
                Some(&base),
                doc
            )
            .as_deref(),
            Some("https://www.iubenda.com/privacy-policy/12345")
        );
        assert_eq!(
            normalize_privacy_link_url("javascript:alert(1)", Some(&base), doc),
            None
        );
        assert_eq!(
            normalize_privacy_link_url("//evil.example/x", Some(&base), doc),
            None
        );
    }

    #[test]
    fn detects_required_and_lengths_from_chronoforms_wrapper_class_and_asterisk() {
        let html = r#"<!doctype html>
<html>
<body>
  <form method="post" action="/contatti" class="G3-dynamic ui form G3-form">
    <div class="mainfield field required" data-validationrules='{"identifier":"phone","rules":[{"type":"minLength[6]"},{"type":"maxLength[18]"},{"type":"required"}]}'>
      <input name="phone" type="text" placeholder="Telefono">
    </div>
    <input name="azienda" type="text" class="inputbox required" placeholder="Azienda">
    <label for="citta">Città *</label>
    <input id="citta" name="citta" type="text">
    <div class="mainfield field required" data-validationrules='{"identifier":"messaggio","rules":[{"type":"minLength[3]"},{"type":"maxLength[255]"},{"type":"required"}]}'>
      <textarea name="messaggio" placeholder="Messaggio"></textarea>
    </div>
    <input name="note" type="text" placeholder="Note facoltative">
    <button type="submit">INVIA</button>
  </form>
</body>
</html>"#;

        let extracted =
            extract_forms_from_html(html.as_bytes(), Path::new("contatti.html")).expect("extract");
        assert_eq!(extracted.forms.len(), 1);

        let site_ctx = SiteContext::default();
        let cfg = ReplaceFormsConfig {
            output_dir: PathBuf::from("./dist"),
            report_path: None,
            api_url: DEFAULT_ECF_API_URL.to_string(),
            api_key: None,
            status: EcfFormStatus::Active,
            notify_recipients: Vec::new(),
            privacy_url: None,
            auto_style: false,
            dry_run: true,
            timeout: Duration::from_secs(10),
        };

        let payload = build_ecf_payload(
            &extracted.forms[0],
            "Contatti",
            Path::new("contatti.html"),
            &site_ctx,
            None,
            None,
            &cfg,
        )
        .expect("payload");

        assert_eq!(payload.fields.len(), 5);
        // ChronoForms wrapper + data-validationrules
        assert!(payload.fields[0].required);
        assert_eq!(
            payload.fields[0]
                .validation
                .as_ref()
                .and_then(|v| v.min_length),
            Some(6)
        );
        assert_eq!(
            payload.fields[0]
                .validation
                .as_ref()
                .and_then(|v| v.max_length),
            Some(18)
        );
        // class="required"
        assert!(payload.fields[1].required);
        // label trailing '*'
        assert!(payload.fields[2].required);
        assert_eq!(payload.fields[2].label, "Città");
        // ChronoForms textarea required + minLength/maxLength
        assert!(payload.fields[3].required);
        assert_eq!(
            payload.fields[3]
                .validation
                .as_ref()
                .and_then(|v| v.min_length),
            Some(3)
        );
        assert_eq!(
            payload.fields[3]
                .validation
                .as_ref()
                .and_then(|v| v.max_length),
            Some(255)
        );
        // Optional field stays false
        assert!(!payload.fields[4].required);
    }
}
