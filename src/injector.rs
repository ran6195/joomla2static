//! Idempotent HTML snippet injector (`--inject-head`, `--inject-body-start`, `--inject-body-end`)
//! for inserting global template code (e.g. Google Tag Manager, analytics, cookie banners,
//! chat widgets) across all HTML pages in a static site directory.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, bail};
use lol_html::html_content::{ContentType, Element, EndTag};
use lol_html::{HtmlRewriter, Settings, element};
use tracing::info;

use crate::error::{AppError, AppResult};
use crate::redirects::is_redirect_stub_bytes;

const HEAD_START: &str = "<!-- joomla2static-inject:head:start -->";
const HEAD_END: &str = "<!-- joomla2static-inject:head:end -->";

const BODY_START_START: &str = "<!-- joomla2static-inject:body-start:start -->";
const BODY_START_END: &str = "<!-- joomla2static-inject:body-start:end -->";

const BODY_END_START: &str = "<!-- joomla2static-inject:body-end:start -->";
const BODY_END_END: &str = "<!-- joomla2static-inject:body-end:end -->";

/// Snippet files to inject into each HTML document slot.
#[derive(Debug, Clone, Default)]
pub struct InjectConfig {
    pub output_dir: PathBuf,
    pub head_files: Vec<PathBuf>,
    pub body_start_files: Vec<PathBuf>,
    pub body_end_files: Vec<PathBuf>,
}

impl InjectConfig {
    /// Returns `true` if at least one injection slot has been configured.
    pub fn has_any(&self) -> bool {
        !self.head_files.is_empty()
            || !self.body_start_files.is_empty()
            || !self.body_end_files.is_empty()
    }
}

/// Summary of an injection pass over a static output directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InjectSummary {
    pub output_dir: PathBuf,
    pub html_files_scanned: usize,
    pub html_files_updated: usize,
    pub stubs_skipped: usize,
    pub head_configured: bool,
    pub body_start_configured: bool,
    pub body_end_configured: bool,
}

/// Loads snippet files specified in `config` and idempotently injects (or updates/removes)
/// their contents across every real HTML page in `config.output_dir`.
///
/// - Skips `migration-report.html` and redirect stubs (`<!-- joomla2static-redirect-stub -->`).
/// - Wraps each slot in HTML comment markers so re-running with updated snippets replaces the
///   previous block instead of duplicating it.
/// - Passing an empty file for a slot cleanly removes any previously injected block for that slot.
pub async fn inject_snippets_in_site(config: &InjectConfig) -> anyhow::Result<InjectSummary> {
    if !config.output_dir.exists() || !config.output_dir.is_dir() {
        bail!(
            "output directory '{}' does not exist or is not a directory",
            config.output_dir.display()
        );
    }

    let head_snippet = load_combined_snippets(&config.head_files).await?;
    let body_start_snippet = load_combined_snippets(&config.body_start_files).await?;
    let body_end_snippet = load_combined_snippets(&config.body_end_files).await?;

    let mut summary = InjectSummary {
        output_dir: config.output_dir.clone(),
        html_files_scanned: 0,
        html_files_updated: 0,
        stubs_skipped: 0,
        head_configured: head_snippet.is_some(),
        body_start_configured: body_start_snippet.is_some(),
        body_end_configured: body_end_snippet.is_some(),
    };

    if head_snippet.is_none() && body_start_snippet.is_none() && body_end_snippet.is_none() {
        return Ok(summary);
    }

    let html_files = collect_html_files(&config.output_dir).with_context(|| {
        format!(
            "impossibile scansionare la directory '{}'",
            config.output_dir.display()
        )
    })?;

    for rel_path in html_files {
        let full_path = config.output_dir.join(&rel_path);
        let original = tokio::fs::read(&full_path)
            .await
            .with_context(|| format!("impossibile leggere '{}'", full_path.display()))?;

        if is_redirect_stub_bytes(&original) {
            summary.stubs_skipped += 1;
            continue;
        }

        summary.html_files_scanned += 1;

        let updated = inject_into_html(
            &original,
            &rel_path,
            head_snippet.as_deref(),
            body_start_snippet.as_deref(),
            body_end_snippet.as_deref(),
        )?;

        if updated != original {
            tokio::fs::write(&full_path, &updated)
                .await
                .with_context(|| format!("impossibile scrivere '{}'", full_path.display()))?;
            summary.html_files_updated += 1;
        }
    }

    info!(
        scanned = summary.html_files_scanned,
        updated = summary.html_files_updated,
        stubs_skipped = summary.stubs_skipped,
        "completed HTML snippet injection pass"
    );

    Ok(summary)
}

/// Prints a concise Italian terminal summary for snippet injection.
pub fn print_inject_summary(summary: &InjectSummary) {
    let mut slots = Vec::new();
    if summary.head_configured {
        slots.push("</head>");
    }
    if summary.body_start_configured {
        slots.push("<body>");
    }
    if summary.body_end_configured {
        slots.push("</body>");
    }

    println!();
    println!("=== Iniezione snippet HTML completata ===");
    println!("Directory:              {}", summary.output_dir.display());
    println!("Slot configurati:       {}", slots.join(", "));
    println!("File HTML analizzati:   {}", summary.html_files_scanned);
    println!("File HTML aggiornati:   {}", summary.html_files_updated);
    if summary.stubs_skipped > 0 {
        println!("Stub redirect saltati:  {}", summary.stubs_skipped);
    }
    println!();
}

/// Reads and concatenates all snippet files for a slot.
/// Returns `Ok(None)` when `files` is empty (slot untouched), or `Ok(Some(content))` when configured
/// (where an empty `content` means "remove previously injected block for this slot").
async fn load_combined_snippets(files: &[PathBuf]) -> anyhow::Result<Option<String>> {
    if files.is_empty() {
        return Ok(None);
    }
    let mut parts = Vec::with_capacity(files.len());
    for path in files {
        let raw = tokio::fs::read_to_string(path).await.with_context(|| {
            format!(
                "impossibile leggere il file snippet '{}'",
                path.display()
            )
        })?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    Ok(Some(parts.join("\n")))
}

fn on_end<F>(el: &mut Element<'_, '_>, f: F)
where
    F: FnOnce(&mut EndTag<'_>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let _ = el.on_end_tag(Box::new(f));
}

/// Idempotently updates configured injection slots in a single HTML document.
pub fn inject_into_html(
    html_bytes: &[u8],
    doc_rel_path: &Path,
    head_snippet: Option<&str>,
    body_start_snippet: Option<&str>,
    body_end_snippet: Option<&str>,
) -> AppResult<Vec<u8>> {
    // 1. Strip any previous marker blocks ONLY for the slots configured in this run.
    let mut working = String::from_utf8_lossy(html_bytes).into_owned();
    if head_snippet.is_some() {
        working = strip_marker_block(&working, HEAD_START, HEAD_END);
    }
    if body_start_snippet.is_some() {
        working = strip_marker_block(&working, BODY_START_START, BODY_START_END);
    }
    if body_end_snippet.is_some() {
        working = strip_marker_block(&working, BODY_END_START, BODY_END_END);
    }

    let head_block = head_snippet
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n{HEAD_START}\n{s}\n{HEAD_END}\n"));
    let body_start_block = body_start_snippet
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n{BODY_START_START}\n{s}\n{BODY_START_END}\n"));
    let body_end_block = body_end_snippet
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n{BODY_END_START}\n{s}\n{BODY_END_END}\n"));

    if head_block.is_none() && body_start_block.is_none() && body_end_block.is_none() {
        return Ok(working.into_bytes());
    }

    // 2. Inject wrapped blocks via lol_html so <head>/<body> inside <script> strings are never touched.
    let head_done = Rc::new(Cell::new(false));
    let body_done = Rc::new(Cell::new(false));

    let head_done_ref = Rc::clone(&head_done);
    let body_done_ref = Rc::clone(&body_done);

    let mut output = Vec::with_capacity(working.len() + 512);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("head", move |el| {
                    if let Some(ref block) = head_block
                        && !head_done_ref.replace(true)
                    {
                        let block_owned = block.clone();
                        on_end(el, move |end| {
                            end.before(&block_owned, ContentType::Html);
                            Ok(())
                        });
                    }
                    Ok(())
                }),
                element!("body", move |el| {
                    if !body_done_ref.replace(true) {
                        if let Some(ref start_block) = body_start_block {
                            el.prepend(start_block, ContentType::Html);
                        }
                        if let Some(ref end_block) = body_end_block {
                            let end_owned = end_block.clone();
                            on_end(el, move |end| {
                                end.before(&end_owned, ContentType::Html);
                                Ok(())
                            });
                        }
                    }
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
        .write(working.as_bytes())
        .and_then(|()| rewriter.end())
        .map_err(|err| AppError::HtmlRewrite {
            url: doc_rel_path.display().to_string(),
            message: err.to_string(),
        })?;

    Ok(output)
}

/// Removes all occurrences of a previously injected marker block (`start_marker .. end_marker`)
/// along with the single leading/trailing newline added during injection.
fn strip_marker_block(html: &str, start_marker: &str, end_marker: &str) -> String {
    let mut current = html.to_string();
    while let Some(start_idx) = current.find(start_marker) {
        let search_from = start_idx + start_marker.len();
        let Some(rel_end) = current[search_from..].find(end_marker) else {
            break;
        };
        let mut cut_start = start_idx;
        if cut_start > 0 && current.as_bytes()[cut_start - 1] == b'\n' {
            cut_start -= 1;
            if cut_start > 0 && current.as_bytes()[cut_start - 1] == b'\r' {
                cut_start -= 1;
            }
        }
        let mut cut_end = search_from + rel_end + end_marker.len();
        if current[cut_end..].starts_with("\r\n") {
            cut_end += 2;
        } else if current[cut_end..].starts_with('\n') {
            cut_end += 1;
        }
        current.replace_range(cut_start..cut_end, "");
    }
    current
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

    const SAMPLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="it">
<head>
  <meta charset="utf-8">
  <title>Test</title>
  <script>var fake = "</head><body></body>";</script>
</head>
<body class="home">
  <h1>Ciao</h1>
</body>
</html>"#;

    #[test]
    fn injects_all_three_slots_updates_idempotently_and_removes_on_empty() {
        let head_v1 = r#"<script>console.log('GTM-OLD');</script>"#;
        let body_start_v1 = r#"<noscript><iframe src="https://gtm/GTM-OLD"></iframe></noscript>"#;
        let body_end_v1 = r#"<script src="/cookie.js"></script>"#;

        let pass1 = inject_into_html(
            SAMPLE_HTML.as_bytes(),
            Path::new("index.html"),
            Some(head_v1),
            Some(body_start_v1),
            Some(body_end_v1),
        )
        .expect("pass1");
        let s1 = String::from_utf8(pass1.clone()).expect("utf8");

        // Script string untouched
        assert!(s1.contains(r#"var fake = "</head><body></body>";"#));
        // Head injected before real </head>
        assert!(s1.contains(&format!("{HEAD_START}\n{head_v1}\n{HEAD_END}\n</head>")));
        // Body start injected right after <body class="home">
        assert!(s1.contains(&format!(
            "<body class=\"home\">\n{BODY_START_START}\n{body_start_v1}\n{BODY_START_END}\n"
        )));
        // Body end injected before </body>
        assert!(s1.contains(&format!(
            "{BODY_END_START}\n{body_end_v1}\n{BODY_END_END}\n</body>"
        )));

        // Re-running with identical snippets produces byte-identical output.
        let pass1_repeat = inject_into_html(
            &pass1,
            Path::new("index.html"),
            Some(head_v1),
            Some(body_start_v1),
            Some(body_end_v1),
        )
        .expect("repeat");
        assert_eq!(pass1, pass1_repeat);

        // Updating only head snippet replaces old head without touching body slots.
        let head_v2 = r#"<script>console.log('GTM-NEW');</script>"#;
        let pass2 = inject_into_html(
            &pass1,
            Path::new("index.html"),
            Some(head_v2),
            None,
            None,
        )
        .expect("pass2");
        let s2 = String::from_utf8(pass2.clone()).expect("utf8");
        assert!(!s2.contains("GTM-OLD</script>"));
        assert_eq!(s2.matches("GTM-NEW").count(), 1);
        assert!(s2.contains(body_start_v1));
        assert!(s2.contains(body_end_v1));

        // Passing empty string removes the head block cleanly.
        let pass3 = inject_into_html(&pass2, Path::new("index.html"), Some(""), None, None)
            .expect("pass3");
        let s3 = String::from_utf8(pass3).expect("utf8");
        assert!(!s3.contains(HEAD_START));
        assert!(!s3.contains("GTM-NEW"));
        assert!(s3.contains(body_start_v1));
    }
}
