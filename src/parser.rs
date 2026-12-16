//! HTML (and later CSS) parsing helpers, Joomla cleanup heuristics, and extracted metadata types.

use std::collections::HashSet;
use std::ops::Range;

use cssparser::{ParseError, Parser, ParserInput, Token};
use serde::{Deserialize, Serialize};
use url::Url;

/// Metadata about a `<form>` element detected on a page (requires manual post-migration review).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormFinding {
    pub action: Option<String>,
    pub method: String,
    pub id: Option<String>,
}

/// Suspicious Joomla dynamic endpoint or script pattern found in a page.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DynamicFinding {
    pub kind: String,
    pub source: String,
    pub snippet: String,
}

/// Aggregated discoveries and cleanup actions recorded while parsing/rewriting an HTML document.
#[derive(Debug, Clone, Default)]
pub struct HtmlAnalysis {
    pub page_links: Vec<Url>,
    pub asset_links: Vec<Url>,
    pub forms: Vec<FormFinding>,
    pub dynamic_findings: Vec<DynamicFinding>,
    pub removed_generator: bool,
    pub removed_base_tag: bool,
    pub removed_csrf_inputs: usize,
    seen_pages: HashSet<Url>,
    seen_assets: HashSet<Url>,
    seen_dynamics: HashSet<DynamicFinding>,
}

impl HtmlAnalysis {
    /// Records an internal page URL if not already seen on this page.
    pub fn record_page_link(&mut self, url: Url) {
        if self.seen_pages.insert(url.clone()) {
            self.page_links.push(url);
        }
    }

    /// Records an internal asset URL if not already seen on this page.
    pub fn record_asset_link(&mut self, url: Url) {
        if self.seen_assets.insert(url.clone()) {
            self.asset_links.push(url);
        }
    }

    /// Records a dynamic endpoint / script finding if not already seen on this page.
    pub fn record_dynamic(&mut self, finding: DynamicFinding) {
        if self.seen_dynamics.insert(finding.clone()) {
            self.dynamic_findings.push(finding);
        }
    }
}

/// A single entry inside an HTML `srcset` / `data-srcset` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrcsetEntry {
    pub url: String,
    pub descriptor: Option<String>,
}

/// Parses an HTML `srcset` attribute following the HTML5 candidate splitting rules.
///
/// Correctly handles both standard entries (`a.jpg 1x, b.jpg 2x`) and URLs that
/// contain internal commas (e.g. `/img/w_400,q_80/hero.jpg 400w`).
pub fn parse_srcset(input: &str) -> Vec<SrcsetEntry> {
    let mut entries = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Skip leading whitespace and stray commas.
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Read URL token up to whitespace.
        let url_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let raw_url = &input[url_start..i];

        // If the URL token ends with ',', that comma terminates the candidate (no descriptor).
        if let Some(trimmed_url) = raw_url.strip_suffix(',') {
            let clean = trimmed_url.trim_end_matches(',');
            if !clean.is_empty() {
                entries.push(SrcsetEntry {
                    url: clean.to_string(),
                    descriptor: None,
                });
            }
            continue;
        }

        // Otherwise read optional descriptor until the next top-level comma.
        let desc_start = i;
        let mut paren_depth: usize = 0;
        while i < len {
            match bytes[i] {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b',' if paren_depth == 0 => break,
                _ => {}
            }
            i += 1;
        }

        let desc = input[desc_start..i].trim();
        let descriptor = if desc.is_empty() {
            None
        } else {
            Some(desc.to_string())
        };

        entries.push(SrcsetEntry {
            url: raw_url.to_string(),
            descriptor,
        });

        // Advance past the terminating comma if present.
        if i < len && bytes[i] == b',' {
            i += 1;
        }
    }

    entries
}

/// Decodes common HTML character entities inside extracted attribute values.
pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    input
        .replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&#x27;", "'")
        .replace("&#X27;", "'")
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Formats parsed [`SrcsetEntry`] values back into a valid `srcset` attribute string.
pub fn format_srcset(entries: &[SrcsetEntry]) -> String {
    entries
        .iter()
        .map(|entry| match &entry.descriptor {
            Some(desc) => format!("{} {}", entry.url, desc),
            None => entry.url.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Returns `true` if `content` identifies Joomla in a `<meta name="generator">` tag.
pub fn is_joomla_generator(content: &str) -> bool {
    content.to_ascii_lowercase().contains("joomla")
}

/// Returns `true` if `name` matches Joomla's 32-character hexadecimal CSRF token format
/// emitted by `JHtml::_('form.token')` / `HTMLHelper::_('form.token')`.
pub fn is_joomla_csrf_token_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` if `name` matches a well-known generic web framework CSRF token field name.
pub fn is_generic_csrf_token_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "_token"
            | "csrf_token"
            | "csrftoken"
            | "csrf"
            | "_csrf"
            | "_csrf_token"
            | "csrfmiddlewaretoken"
            | "__requestverificationtoken"
            | "authenticity_token"
            | "form_token"
            | "antiforgery"
            | "_wpnonce"
            | "xsrf_token"
            | "_xsrf"
    )
}

/// Returns `true` if `<link rel="...">` references a downloadable static asset.
pub fn is_asset_link_rel(rel: &str) -> bool {
    rel.split_ascii_whitespace().any(|token| {
        matches!(
            token.to_ascii_lowercase().as_str(),
            "stylesheet"
                | "icon"
                | "shortcut"
                | "apple-touch-icon"
                | "apple-touch-icon-precomposed"
                | "mask-icon"
                | "manifest"
                | "preload"
                | "modulepreload"
        )
    })
}

/// Scans a URL, attribute, or inline script snippet for Joomla dynamic endpoint indicators.
pub fn detect_dynamic_patterns(text: &str) -> Vec<&'static str> {
    let lower = text.to_ascii_lowercase();
    let mut kinds = Vec::new();

    if lower.contains("com_ajax") {
        kinds.push("joomla-com-ajax");
    }
    if lower.contains("com_users") {
        kinds.push("joomla-com-users");
    }
    if lower.contains("com_search") || lower.contains("com_finder") {
        kinds.push("joomla-search");
    }
    if lower.contains("com_contact") {
        kinds.push("joomla-contact");
    }
    if lower.contains("option=com_") && kinds.is_empty() {
        kinds.push("joomla-component-endpoint");
    }
    if lower.contains("csrf.token") || lower.contains("joomla.getoptions") {
        kinds.push("joomla-js-options");
    }
    if lower.contains("index.php?") && kinds.is_empty() {
        kinds.push("joomla-dynamic-query");
    }
    if lower.contains("task=") && kinds.is_empty() {
        kinds.push("joomla-task-endpoint");
    }

    kinds
}

/// Scans a URL, form action, or inline script snippet for generic (CMS-agnostic)
/// dynamic server-side endpoints that may need attention after static migration.
pub fn detect_generic_dynamic_patterns(context: &str, text: &str) -> Vec<&'static str> {
    let lower = text.to_ascii_lowercase();
    let mut kinds = Vec::new();

    if lower.contains("/api/")
        || lower.contains("/graphql")
        || lower.contains("/wp-json/")
        || lower.contains("admin-ajax.php")
        || lower.contains("/ajax/")
    {
        kinds.push("api-endpoint");
    }

    if context == "inline-script" {
        if lower.contains("fetch(")
            || lower.contains("xmlhttprequest")
            || lower.contains("$.ajax(")
            || lower.contains("$.post(")
            || lower.contains("axios.")
        {
            kinds.push("ajax-call");
        }
        return kinds;
    }

    let trimmed = lower.trim();
    let path_without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let path_only = path_without_frag.split('?').next().unwrap_or(path_without_frag);
    let has_query = path_without_frag.contains('?');

    let has_dynamic_ext = [
        ".php", ".phtml", ".asp", ".aspx", ".jsp", ".cfm", ".cgi",
    ]
    .iter()
    .any(|ext| path_only.ends_with(ext));

    if context == "form-action" {
        if has_dynamic_ext {
            kinds.push("dynamic-form-handler");
        }
    } else if has_dynamic_ext && has_query {
        kinds.push("dynamic-script-query");
    }

    if path_only.ends_with("/login")
        || path_only.ends_with("/signin")
        || path_only.ends_with("/sign-in")
        || path_only.ends_with("/logout")
        || path_only.ends_with("/register")
        || path_only.ends_with("/wp-login.php")
        || path_only.ends_with("/cart")
        || path_only.ends_with("/checkout")
    {
        kinds.push("auth-or-cart-endpoint");
    }

    if (path_only.ends_with("/search") && has_query)
        || (context == "form-action" && path_only.ends_with("/search"))
    {
        kinds.push("search-endpoint");
    }

    kinds
}

/// Rewrites CSS `url(...)` and `@import` URL references using the W3C-compliant `cssparser`
/// tokenizer, preserving surrounding bytes, comments, and legacy syntax untouched.
///
/// The closure receives each raw URL value and returns `Some(new_url)` to rewrite it,
/// or `None` to leave the original token untouched.
pub fn rewrite_css_tokens<F>(css: &str, mut rewrite_fn: F) -> (String, bool)
where
    F: FnMut(&str) -> Option<String>,
{
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();

    scan_css_tokens(&mut parser, css, &mut edits, &mut rewrite_fn);

    if edits.is_empty() {
        return (css.to_string(), false);
    }

    edits.sort_by_key(|(range, _)| range.start);

    let mut out = String::with_capacity(css.len());
    let mut cursor = 0;
    for (range, replacement) in edits {
        if range.start < cursor || range.end > css.len() {
            continue;
        }
        out.push_str(&css[cursor..range.start]);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(&css[cursor..]);

    (out, true)
}

/// Rewrites `url(...)` occurrences inside an inline HTML `style="..."` attribute
/// using the W3C CSS tokenizer.
pub fn rewrite_inline_style_urls<F>(style: &str, rewrite_fn: F) -> (String, bool)
where
    F: FnMut(&str) -> Option<String>,
{
    rewrite_css_tokens(style, rewrite_fn)
}

fn scan_css_tokens<'i, 't, F>(
    parser: &mut Parser<'i, 't>,
    source: &str,
    edits: &mut Vec<(Range<usize>, String)>,
    rewrite_fn: &mut F,
) where
    F: FnMut(&str) -> Option<String>,
{
    let mut expect_import_string = false;

    loop {
        parser.skip_whitespace();
        let token_start = parser.position().byte_index();

        let token = match parser.next() {
            Ok(tok) => tok.clone(),
            Err(_) => break,
        };
        let token_end = parser.position().byte_index();

        match token {
            Token::AtKeyword(ref kw) if kw.eq_ignore_ascii_case("import") => {
                expect_import_string = true;
            }
            Token::QuotedString(ref raw) if expect_import_string => {
                expect_import_string = false;
                if let Some(new_url) = rewrite_fn(raw.as_ref()) {
                    let quote = detect_quote_char(&source[token_start..token_end]);
                    edits.push((token_start..token_end, format_css_string(&new_url, quote)));
                }
            }
            Token::UnquotedUrl(ref raw) => {
                expect_import_string = false;
                if let Some(new_url) = rewrite_fn(raw.as_ref()) {
                    let quoted = format_css_string(&new_url, '"');
                    edits.push((token_start..token_end, format!("url({quoted})")));
                }
            }
            Token::Function(ref name) if name.eq_ignore_ascii_case("url") => {
                expect_import_string = false;
                let _ = parser.parse_nested_block(|nested| {
                    nested.skip_whitespace();
                    let arg_start = nested.position().byte_index();
                    let raw_opt = match nested.next() {
                        Ok(Token::QuotedString(raw)) => Some(raw.as_ref().to_string()),
                        _ => None,
                    };
                    if let Some(raw) = raw_opt {
                        let arg_end = nested.position().byte_index();
                        if let Some(new_url) = rewrite_fn(&raw) {
                            let quote = detect_quote_char(&source[arg_start..arg_end]);
                            edits.push((arg_start..arg_end, format_css_string(&new_url, quote)));
                        }
                    }
                    Ok::<(), ParseError<'i, ()>>(())
                });
            }
            Token::Function(_)
            | Token::CurlyBracketBlock
            | Token::ParenthesisBlock
            | Token::SquareBracketBlock => {
                expect_import_string = false;
                let _ = parser.parse_nested_block(|nested| {
                    scan_css_tokens(nested, source, edits, rewrite_fn);
                    Ok::<(), ParseError<'i, ()>>(())
                });
            }
            _ => {
                expect_import_string = false;
            }
        }
    }
}

fn detect_quote_char(token_slice: &str) -> char {
    if token_slice.starts_with('\'') {
        '\''
    } else {
        '"'
    }
}

fn format_css_string(value: &str, quote: char) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push(quote);
    for ch in value.chars() {
        if ch == '\\' || ch == quote {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push(quote);
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_comma_containing_srcsets() {
        let entries = parse_srcset(
            "/images/a.jpg 400w, /images/w_800,q_80/b.jpg 800w, /images/c.jpg, /images/d.jpg 2x",
        );

        assert_eq!(
            entries,
            vec![
                SrcsetEntry {
                    url: "/images/a.jpg".to_string(),
                    descriptor: Some("400w".to_string()),
                },
                SrcsetEntry {
                    url: "/images/w_800,q_80/b.jpg".to_string(),
                    descriptor: Some("800w".to_string()),
                },
                SrcsetEntry {
                    url: "/images/c.jpg".to_string(),
                    descriptor: None,
                },
                SrcsetEntry {
                    url: "/images/d.jpg".to_string(),
                    descriptor: Some("2x".to_string()),
                },
            ]
        );
    }

    #[test]
    fn recognizes_joomla_csrf_token_names() {
        assert!(is_joomla_csrf_token_name(
            "a1b2c3d4e5f60718293a4b5c6d7e8f90"
        ));
        assert!(!is_joomla_csrf_token_name("task"));
        assert!(!is_joomla_csrf_token_name("a1b2c3d4e5f60718293a4b5c6d7e8f9z"));
        assert!(!is_joomla_csrf_token_name("short"));
    }

    #[test]
    fn detects_joomla_dynamic_endpoints() {
        assert_eq!(
            detect_dynamic_patterns("/index.php?option=com_ajax&module=search"),
            vec!["joomla-com-ajax"]
        );
        assert_eq!(
            detect_dynamic_patterns("Joomla.getOptions('csrf.token')"),
            vec!["joomla-js-options"]
        );
        assert!(detect_dynamic_patterns("/servizi/consulenza").is_empty());
    }

    #[test]
    fn rewrites_inline_style_urls() {
        let style = "background: url('/images/hero.jpg') no-repeat; cursor: url(https://cdn.ext/c.png), auto;";
        let (out, changed) = rewrite_inline_style_urls(style, |raw| {
            if raw.starts_with('/') {
                Some("/assets/hero.jpg".to_string())
            } else {
                None
            }
        });
        assert!(changed);
        assert_eq!(
            out,
            "background: url('/assets/hero.jpg') no-repeat; cursor: url(https://cdn.ext/c.png), auto;"
        );
    }
}
