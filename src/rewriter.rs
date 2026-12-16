//! Streaming HTML rewriter and Joomla sanitizer powered by `lol_html`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;

use lol_html::html_content::ContentType;
use lol_html::{HtmlRewriter, Settings, element, text};
use regex::Regex;
use url::Url;

use crate::cleaner::{
    is_joomla_keepalive_script_src, is_joomla_runtime_junk_class, is_wblapi_runtime_url,
};
use crate::cli::{DynamicPageMapping, LinkMode, SiteProfile};
use crate::error::{AppError, AppResult};
use crate::parser::{
    DynamicFinding, FormFinding, HtmlAnalysis, decode_html_entities, detect_dynamic_patterns,
    detect_generic_dynamic_patterns, format_srcset, is_asset_link_rel, is_generic_csrf_token_name,
    is_joomla_csrf_token_name, is_joomla_generator, parse_srcset, rewrite_css_tokens,
    rewrite_inline_style_urls,
};
use crate::url_utils::{
    is_excluded, is_same_site, looks_like_asset_path, resolve_same_site_url, to_rewritten_url,
    url_to_local_path, url_to_local_path_with_mapping,
};

/// Context required to analyze and rewrite a single HTML document.
#[derive(Debug)]
pub struct HtmlRewriteContext<'a> {
    pub base_url: &'a Url,
    pub current_url: &'a Url,
    pub current_doc_path: &'a Path,
    pub exclude_patterns: &'a [Regex],
    pub link_mode: LinkMode,
    pub profile: SiteProfile,
    pub dynamic_page_mapping: DynamicPageMapping,
}

/// Output of rewriting an HTML document: rewritten bytes plus extracted links and findings.
#[derive(Debug)]
pub struct HtmlRewriteOutput {
    pub html: Vec<u8>,
    pub analysis: HtmlAnalysis,
}

/// Context required to analyze and rewrite a CSS stylesheet (or `<style>` block).
#[derive(Debug)]
pub struct CssRewriteContext<'a> {
    pub base_url: &'a Url,
    pub current_url: &'a Url,
    pub current_doc_path: &'a Path,
    pub exclude_patterns: &'a [Regex],
    pub link_mode: LinkMode,
}

/// Output of rewriting a CSS stylesheet: rewritten text and deduplicated same-site assets.
#[derive(Debug)]
pub struct CssRewriteOutput {
    pub css: String,
    pub asset_links: Vec<Url>,
    pub changed: bool,
}

/// Rewrites `url(...)` and `@import` references inside a CSS document, collecting all
/// same-site non-excluded asset URLs (fonts, background images, imported stylesheets).
pub fn rewrite_css(css: &str, ctx: &CssRewriteContext<'_>) -> CssRewriteOutput {
    let mut seen: HashSet<Url> = HashSet::new();
    let mut asset_links: Vec<Url> = Vec::new();

    let (rewritten, changed) = rewrite_css_tokens(css, |raw_url| {
        let (normalized, fragment) = resolve_same_site_url(ctx.base_url, ctx.current_url, raw_url)?;
        if is_excluded(&normalized, ctx.exclude_patterns) {
            return None;
        }
        let target_path = url_to_local_path(&normalized, false).ok()?;
        if seen.insert(normalized.clone()) {
            asset_links.push(normalized);
        }
        Some(to_rewritten_url(
            &target_path,
            ctx.current_doc_path,
            ctx.link_mode,
            fragment.as_deref(),
        ))
    });

    CssRewriteOutput {
        css: rewritten,
        asset_links,
        changed,
    }
}

/// Performs a single-pass streaming rewrite of an HTML document:
/// - Extracts internal page links and static assets (same-site only).
/// - Rewrites internal links, asset references (`src`, `srcset`, `data-src`, `poster`,
///   `<link>`, `<script>`, inline `style="...url(...)..."`) according to `ctx.link_mode`.
/// - Removes Joomla `<meta name="generator">` tags, same-site `<base href>` tags, and
///   hidden Joomla CSRF token `<input>` fields.
/// - Records `<form>` elements and suspicious Joomla dynamic endpoints for reporting.
pub fn rewrite_html(html_bytes: &[u8], ctx: &HtmlRewriteContext<'_>) -> AppResult<HtmlRewriteOutput> {
    let analysis = Rc::new(RefCell::new(HtmlAnalysis::default()));
    let effective_base = Rc::new(RefCell::new(ctx.current_url.clone()));
    let script_buffer = Rc::new(RefCell::new(String::new()));
    let style_buffer = Rc::new(RefCell::new(String::new()));

    let mut output = Vec::with_capacity(html_bytes.len());

    let analysis_meta = Rc::clone(&analysis);
    let analysis_base = Rc::clone(&analysis);
    let base_for_base_tag = Rc::clone(&effective_base);

    let analysis_a = Rc::clone(&analysis);
    let base_for_a = Rc::clone(&effective_base);

    let analysis_link = Rc::clone(&analysis);
    let base_for_link = Rc::clone(&effective_base);

    let analysis_script_src = Rc::clone(&analysis);
    let base_for_script_src = Rc::clone(&effective_base);

    let analysis_script_text = Rc::clone(&analysis);
    let script_buf_text = Rc::clone(&script_buffer);

    let analysis_media = Rc::clone(&analysis);
    let base_for_media = Rc::clone(&effective_base);

    let analysis_data_attrs = Rc::clone(&analysis);
    let base_for_data_attrs = Rc::clone(&effective_base);

    let analysis_style = Rc::clone(&analysis);
    let base_for_style = Rc::clone(&effective_base);

    let analysis_style_tag = Rc::clone(&analysis);
    let base_for_style_tag = Rc::clone(&effective_base);
    let style_buf_tag = Rc::clone(&style_buffer);

    let analysis_form = Rc::clone(&analysis);
    let analysis_csrf = Rc::clone(&analysis);

    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                // 1. Remove Joomla generator meta tag (Joomla profile only).
                element!("meta[name]", move |el| {
                    if ctx.profile != SiteProfile::Joomla {
                        return Ok(());
                    }
                    let is_generator = el
                        .get_attribute("name")
                        .is_some_and(|n| n.eq_ignore_ascii_case("generator"));
                    let is_joomla = el
                        .get_attribute("content")
                        .is_some_and(|c| is_joomla_generator(&c));
                    if is_generator && is_joomla {
                        el.remove();
                        analysis_meta.borrow_mut().removed_generator = true;
                    }
                    Ok(())
                }),
                // 2. Capture and strip same-site <base href="..."> (common in Joomla 3/4)
                //    so static files do not point relative URLs back to the live domain.
                element!("base[href]", move |el| {
                    if let Some(raw_href) = el.get_attribute("href") {
                        let resolved = {
                            let cur = base_for_base_tag.borrow();
                            cur.join(raw_href.trim()).ok()
                        };
                        if let Some(url) = resolved
                            && is_same_site(ctx.base_url, &url)
                        {
                            *base_for_base_tag.borrow_mut() = url;
                            el.remove();
                            analysis_base.borrow_mut().removed_base_tag = true;
                        }
                    }
                    Ok(())
                }),
                // 3. Rewrite internal page and downloadable asset links (<a href>, <area href>).
                element!("a[href], area[href]", move |el| {
                    if let Some(raw_href) = el.get_attribute("href") {
                        record_dynamic_findings(
                            ctx.profile,
                            &mut analysis_a.borrow_mut(),
                            "link-href",
                            &raw_href,
                        );

                        let cur_base = base_for_a.borrow().clone();
                        if let Some((normalized, fragment)) =
                            resolve_same_site_url(ctx.base_url, &cur_base, &raw_href)
                        {
                            if is_excluded(&normalized, ctx.exclude_patterns) {
                                return Ok(());
                            }

                            let is_asset = looks_like_asset_path(&normalized);
                            if let Ok(target_path) = url_to_local_path_with_mapping(
                                &normalized,
                                !is_asset,
                                ctx.dynamic_page_mapping,
                            ) {
                                {
                                    let mut guard = analysis_a.borrow_mut();
                                    if is_asset {
                                        guard.record_asset_link(normalized);
                                    } else {
                                        guard.record_page_link(normalized);
                                    }
                                }
                                let rewritten = to_rewritten_url(
                                    &target_path,
                                    ctx.current_doc_path,
                                    ctx.link_mode,
                                    fragment.as_deref(),
                                );
                                let _ = el.set_attribute("href", &rewritten);
                            }
                        }
                    }
                    Ok(())
                }),
                // 4. Rewrite <link rel="stylesheet|icon|preload|..."> assets.
                element!("link[href]", move |el| {
                    let is_asset_rel = el
                        .get_attribute("rel")
                        .is_some_and(|rel| is_asset_link_rel(&rel));
                    if !is_asset_rel {
                        return Ok(());
                    }

                    if let Some(raw_href) = el.get_attribute("href") {
                        let cur_base = base_for_link.borrow().clone();
                        if let Some(rewritten) = rewrite_single_asset_ref(
                            ctx,
                            &cur_base,
                            &raw_href,
                            &mut analysis_link.borrow_mut(),
                        ) {
                            let _ = el.set_attribute("href", &rewritten);
                        }
                    }
                    Ok(())
                }),
                // 5. Remove dead Joomla/4SEO runtime <script> tags (Joomla profile only);
                //    otherwise rewrite <script src="..."> and inspect dynamic endpoints.
                element!("script", move |el| {
                    if ctx.profile == SiteProfile::Joomla
                        && let Some(cls) = el.get_attribute("class")
                        && is_joomla_runtime_junk_class(&cls)
                    {
                        el.remove();
                        return Ok(());
                    }
                    if let Some(raw_src) = el.get_attribute("src") {
                        if ctx.profile == SiteProfile::Joomla
                            && (is_wblapi_runtime_url(&raw_src)
                                || is_joomla_keepalive_script_src(&raw_src))
                        {
                            el.remove();
                            return Ok(());
                        }
                        record_dynamic_findings(
                            ctx.profile,
                            &mut analysis_script_src.borrow_mut(),
                            "script-src",
                            &raw_src,
                        );
                        let cur_base = base_for_script_src.borrow().clone();
                        if let Some(rewritten) = rewrite_single_asset_ref(
                            ctx,
                            &cur_base,
                            &raw_src,
                            &mut analysis_script_src.borrow_mut(),
                        ) {
                            let _ = el.set_attribute("src", &rewritten);
                        }
                    }
                    Ok(())
                }),
                // 5b. Remove dead 4SEO cron <noscript class="4SEO_cron"> blocks (Joomla profile only).
                element!("noscript[class]", move |el| {
                    if ctx.profile == SiteProfile::Joomla
                        && let Some(cls) = el.get_attribute("class")
                        && is_joomla_runtime_junk_class(&cls)
                    {
                        el.remove();
                    }
                    Ok(())
                }),
                // 6. Inspect inline <script> blocks for dynamic AJAX / CSRF endpoints.
                text!("script", move |chunk| {
                    let mut buf = script_buf_text.borrow_mut();
                    buf.push_str(chunk.as_str());
                    if chunk.last_in_text_node() {
                        if !buf.trim().is_empty() {
                            record_dynamic_findings(
                                ctx.profile,
                                &mut analysis_script_text.borrow_mut(),
                                "inline-script",
                                &buf,
                            );
                        }
                        buf.clear();
                    }
                    Ok(())
                }),
                // 7. Rewrite media asset attributes (src, srcset, poster, data).
                element!("img, source, video, audio, embed, object", move |el| {
                    let cur_base = base_for_media.borrow().clone();
                    let tag = el.tag_name();

                    if ctx.profile == SiteProfile::Joomla
                        && tag == "img"
                        && let Some(raw_src) = el.get_attribute("src")
                        && is_wblapi_runtime_url(&raw_src)
                    {
                        el.remove();
                        return Ok(());
                    }

                    let single_attrs: &[&str] = match tag.as_str() {
                        "img" | "source" | "audio" | "embed" => &["src"],
                        "video" => &["src", "poster"],
                        "object" => &["data"],
                        _ => &[],
                    };

                    for &attr in single_attrs {
                        if let Some(raw_val) = el.get_attribute(attr)
                            && let Some(rewritten) = rewrite_single_asset_ref(
                                ctx,
                                &cur_base,
                                &raw_val,
                                &mut analysis_media.borrow_mut(),
                            )
                        {
                            let _ = el.set_attribute(attr, &rewritten);
                        }
                    }

                    if matches!(tag.as_str(), "img" | "source")
                        && let Some(raw_srcset) = el.get_attribute("srcset")
                    {
                        let mut guard = analysis_media.borrow_mut();
                        if let Some(rewritten) =
                            rewrite_srcset_value(ctx, &cur_base, &raw_srcset, &mut guard)
                        {
                            let _ = el.set_attribute("srcset", &rewritten);
                        }
                    }
                    Ok(())
                }),
                // 7b. Rewrite lazy-loading, background image, and YOOtheme/UIkit JSON attributes
                //     on ANY HTML element (e.g. <div uk-img data-src="..." data-sources="[...]">).
                element!(
                    "[data-src], [data-lazy-src], [data-original], [data-bg], [data-background], [data-srcset], [data-lazy-srcset], [data-sources], [data-attrs]",
                    move |el| {
                        let cur_base = base_for_data_attrs.borrow().clone();

                        for attr in [
                            "data-src",
                            "data-lazy-src",
                            "data-original",
                            "data-bg",
                            "data-background",
                        ] {
                            if let Some(raw_val) = el.get_attribute(attr)
                                && let Some(rewritten) = rewrite_single_asset_ref(
                                    ctx,
                                    &cur_base,
                                    &raw_val,
                                    &mut analysis_data_attrs.borrow_mut(),
                                )
                            {
                                let _ = el.set_attribute(attr, &rewritten);
                            }
                        }

                        for attr in ["data-srcset", "data-lazy-srcset"] {
                            if let Some(raw_srcset) = el.get_attribute(attr) {
                                let mut guard = analysis_data_attrs.borrow_mut();
                                if let Some(rewritten) =
                                    rewrite_srcset_value(ctx, &cur_base, &raw_srcset, &mut guard)
                                {
                                    let _ = el.set_attribute(attr, &rewritten);
                                }
                            }
                        }

                        for json_attr in ["data-sources", "data-attrs"] {
                            if let Some(raw_json_attr) = el.get_attribute(json_attr) {
                                let mut guard = analysis_data_attrs.borrow_mut();
                                if let Some(rewritten) = rewrite_json_media_attr(
                                    ctx,
                                    &cur_base,
                                    &raw_json_attr,
                                    &mut guard,
                                ) {
                                    let _ = el.set_attribute(json_attr, &rewritten);
                                }
                            }
                        }

                        Ok(())
                    }
                ),
                // 8. Rewrite url(...) references inside inline style="..." attributes.
                element!("[style]", move |el| {
                    if let Some(raw_style) = el.get_attribute("style") {
                        let cur_base = base_for_style.borrow().clone();
                        let (rewritten, changed) = rewrite_inline_style_urls(&raw_style, |raw_url| {
                            rewrite_single_asset_ref(
                                ctx,
                                &cur_base,
                                raw_url,
                                &mut analysis_style.borrow_mut(),
                            )
                        });
                        if changed {
                            let _ = el.set_attribute("style", &rewritten);
                        }
                    }
                    Ok(())
                }),
                // 8b. Rewrite url(...) and @import inside inline <style>...</style> blocks.
                text!("style", move |chunk| {
                    let mut buf = style_buf_tag.borrow_mut();
                    buf.push_str(chunk.as_str());
                    if chunk.last_in_text_node() {
                        if !buf.trim().is_empty() {
                            let cur_base = base_for_style_tag.borrow().clone();
                            let css_ctx = CssRewriteContext {
                                base_url: ctx.base_url,
                                current_url: &cur_base,
                                current_doc_path: ctx.current_doc_path,
                                exclude_patterns: ctx.exclude_patterns,
                                link_mode: ctx.link_mode,
                            };
                            let css_out = rewrite_css(&buf, &css_ctx);
                            {
                                let mut guard = analysis_style_tag.borrow_mut();
                                for asset in css_out.asset_links {
                                    guard.record_asset_link(asset);
                                }
                            }
                            chunk.replace(&css_out.css, ContentType::Text);
                        }
                        buf.clear();
                    } else {
                        chunk.replace("", ContentType::Text);
                    }
                    Ok(())
                }),
                // 9. Detect <form> elements for manual post-migration review.
                element!("form", move |el| {
                    let action = el.get_attribute("action");
                    let method = el
                        .get_attribute("method")
                        .unwrap_or_else(|| "GET".to_string())
                        .to_ascii_uppercase();
                    let id = el.get_attribute("id");

                    let mut guard = analysis_form.borrow_mut();
                    if let Some(ref act) = action {
                        record_dynamic_findings(ctx.profile, &mut guard, "form-action", act);
                    }
                    guard.forms.push(FormFinding { action, method, id });
                    Ok(())
                }),
                // 10. Remove hidden CSRF token inputs (Joomla 32-hex in Joomla mode;
                //     standard web framework CSRF token names in Generic mode).
                element!("input[type]", move |el| {
                    let is_hidden = el
                        .get_attribute("type")
                        .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
                    if !is_hidden {
                        return Ok(());
                    }

                    let should_remove = match ctx.profile {
                        SiteProfile::Joomla => {
                            let has_csrf_name = el
                                .get_attribute("name")
                                .is_some_and(|n| is_joomla_csrf_token_name(n.trim()));
                            let has_csrf_value = el
                                .get_attribute("value")
                                .is_some_and(|v| v.trim() == "1");
                            has_csrf_name && has_csrf_value
                        }
                        SiteProfile::Generic => el
                            .get_attribute("name")
                            .is_some_and(|n| is_generic_csrf_token_name(n.trim())),
                    };

                    if should_remove {
                        el.remove();
                        analysis_csrf.borrow_mut().removed_csrf_inputs += 1;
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
        .write(html_bytes)
        .and_then(|()| rewriter.end())
        .map_err(|err| AppError::HtmlRewrite {
            url: ctx.current_url.to_string(),
            message: err.to_string(),
        })?;

    let extracted = analysis.take();

    Ok(HtmlRewriteOutput {
        html: output,
        analysis: extracted,
    })
}

fn rewrite_single_asset_ref(
    ctx: &HtmlRewriteContext<'_>,
    current_base: &Url,
    raw_ref: &str,
    analysis: &mut HtmlAnalysis,
) -> Option<String> {
    let decoded_ref = decode_html_entities(raw_ref);
    let (normalized, fragment) = resolve_same_site_url(ctx.base_url, current_base, &decoded_ref)?;
    if is_excluded(&normalized, ctx.exclude_patterns) {
        return None;
    }

    let target_path = url_to_local_path(&normalized, false).ok()?;
    analysis.record_asset_link(normalized);
    Some(to_rewritten_url(
        &target_path,
        ctx.current_doc_path,
        ctx.link_mode,
        fragment.as_deref(),
    ))
}

fn rewrite_srcset_value(
    ctx: &HtmlRewriteContext<'_>,
    current_base: &Url,
    raw_srcset: &str,
    analysis: &mut HtmlAnalysis,
) -> Option<String> {
    let decoded = decode_html_entities(raw_srcset);
    let mut entries = parse_srcset(&decoded);
    let mut changed = false;
    for entry in &mut entries {
        if let Some(rewritten) = rewrite_single_asset_ref(ctx, current_base, &entry.url, analysis) {
            entry.url = rewritten;
            changed = true;
        }
    }
    if changed {
        Some(format_srcset(&entries))
    } else {
        None
    }
}

/// Rewrites UIkit / YOOtheme Pro JSON media attributes (`data-sources` array or `data-attrs` object)
/// containing responsive `"srcset"` / `"src"` fields.
fn rewrite_json_media_attr(
    ctx: &HtmlRewriteContext<'_>,
    current_base: &Url,
    raw_attr: &str,
    analysis: &mut HtmlAnalysis,
) -> Option<String> {
    let decoded = decode_html_entities(raw_attr);
    let mut value: serde_json::Value = serde_json::from_str(&decoded).ok()?;
    let mut changed = false;

    match &mut value {
        serde_json::Value::Array(items) => {
            for item in items {
                if rewrite_json_media_object(ctx, current_base, item, analysis) {
                    changed = true;
                }
            }
        }
        serde_json::Value::Object(_) => {
            if rewrite_json_media_object(ctx, current_base, &mut value, analysis) {
                changed = true;
            }
        }
        _ => return None,
    }

    if changed {
        serde_json::to_string(&value).ok()
    } else {
        None
    }
}

fn rewrite_json_media_object(
    ctx: &HtmlRewriteContext<'_>,
    current_base: &Url,
    value: &mut serde_json::Value,
    analysis: &mut HtmlAnalysis,
) -> bool {
    let Some(obj) = value.as_object_mut() else {
        return false;
    };
    let mut changed = false;

    if let Some(srcset_val) = obj.get("srcset").and_then(serde_json::Value::as_str)
        && let Some(rewritten) = rewrite_srcset_value(ctx, current_base, srcset_val, analysis)
    {
        obj.insert("srcset".to_string(), serde_json::Value::String(rewritten));
        changed = true;
    }

    if let Some(src_val) = obj.get("src").and_then(serde_json::Value::as_str)
        && let Some(rewritten) = rewrite_single_asset_ref(ctx, current_base, src_val, analysis)
    {
        obj.insert("src".to_string(), serde_json::Value::String(rewritten));
        changed = true;
    }

    changed
}

fn record_dynamic_findings(
    profile: SiteProfile,
    analysis: &mut HtmlAnalysis,
    source: &'static str,
    text: &str,
) {
    let kinds = match profile {
        SiteProfile::Joomla => detect_dynamic_patterns(text),
        SiteProfile::Generic => detect_generic_dynamic_patterns(source, text),
    };
    if kinds.is_empty() {
        return;
    }
    let snippet = compact_snippet(text, 120);
    for kind in kinds {
        analysis.record_dynamic(DynamicFinding {
            kind: kind.to_string(),
            source: source.to_string(),
            snippet: snippet.clone(),
        });
    }
}

fn compact_snippet(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Config;

    const JOOMLA_FIXTURE: &str = r#"<!DOCTYPE html>
<html lang="it">
<head>
    <meta charset="utf-8" />
    <base href="https://www.example.com/servizi/consulenza" />
    <meta name="generator" content="Joomla! - Open Source Content Management" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <link rel="stylesheet" href="/templates/cassiopeia/css/template.css?v=4.4" />
    <link rel="canonical" href="https://example.com/servizi/consulenza" />
    <link rel="shortcut icon" href="https://www.example.com/templates/cassiopeia/favicon.ico" />
    <script src="/media/system/js/core.min.js?abc123"></script>
</head>
<body>
    <nav>
        <a href="https://www.example.com/chi-siamo">Chi siamo</a>
        <a href="/servizi/audit#prezzi">Audit</a>
        <a href="/component/users/?view=login">Area riservata</a>
        <a href="https://external.org/partner">Partner</a>
        <a href="/docs/brochure.pdf">Brochure</a>
    </nav>
    <section style="background-image: url('/images/banners/hero-bg.jpg');">
        <img src="/images/foto.jpg"
             data-src="/images/foto-hq.jpg"
             srcset="/images/foto-400.jpg 400w, https://www.example.com/images/foto-800.jpg 800w" />
    </section>
    <form id="contact-form" action="/index.php?option=com_contact&task=contact.submit" method="post">
        <input type="text" name="jform[contact_name]" value="" />
        <input type="hidden" name="option" value="com_contact" />
        <input type="hidden" name="9f8e7d6c5b4a3210fedcba9876543210" value="1" />
        <button type="submit">Invia</button>
    </form>
    <script>
        var token = Joomla.getOptions('csrf.token');
        fetch('/index.php?option=com_ajax&module=live');
    </script>
</body>
</html>"#;

    #[test]
    fn rewrites_joomla_html_in_root_relative_mode() {
        let base_url = Url::parse("https://example.com").expect("valid base url");
        let current_url =
            Url::parse("https://example.com/servizi/consulenza").expect("valid current url");
        let current_doc_path = Path::new("servizi/consulenza/index.html");
        let excludes = Config::compile_excludes(&[], true).expect("valid default excludes");

        let ctx = HtmlRewriteContext {
            base_url: &base_url,
            current_url: &current_url,
            current_doc_path,
            exclude_patterns: &excludes,
            link_mode: LinkMode::RootRelative,
            profile: SiteProfile::Joomla,
            dynamic_page_mapping: DynamicPageMapping::Preserve,
        };

        let out = rewrite_html(JOOMLA_FIXTURE.as_bytes(), &ctx).expect("rewrite should succeed");
        let html = String::from_utf8(out.html).expect("valid utf8");

        // Joomla cleanup assertions
        assert!(out.analysis.removed_generator);
        assert!(out.analysis.removed_base_tag);
        assert_eq!(out.analysis.removed_csrf_inputs, 1);
        assert!(!html.contains("Joomla! - Open Source"));
        assert!(!html.contains("<base "));
        assert!(!html.contains("9f8e7d6c5b4a3210fedcba9876543210"));
        // Non-CSRF hidden input is preserved
        assert!(html.contains(r#"name="option" value="com_contact""#));

        // Link & asset rewriting assertions
        assert!(html.contains(r#"href="/chi-siamo/""#));
        assert!(html.contains(r#"href="/servizi/audit/#prezzi""#));
        assert!(html.contains(r#"href="/docs/brochure.pdf""#));
        assert!(html.contains(r#"href="https://external.org/partner""#));
        assert!(html.contains(r#"href="/templates/cassiopeia/css/template.css""#));
        assert!(html.contains(r#"href="/templates/cassiopeia/favicon.ico""#));
        assert!(html.contains(r#"src="/media/system/js/core.min.js""#));
        assert!(html.contains(r#"data-src="/images/foto-hq.jpg""#));
        assert!(html.contains(r#"srcset="/images/foto-400.jpg 400w, /images/foto-800.jpg 800w""#));
        assert!(html.contains("url('/images/banners/hero-bg.jpg')"));

        // Discovery assertions
        let page_urls: Vec<&str> = out.analysis.page_links.iter().map(Url::as_str).collect();
        assert_eq!(
            page_urls,
            vec![
                "https://example.com/chi-siamo",
                "https://example.com/servizi/audit",
            ]
        );
        // Excluded /component/users/ must NOT be enqueued
        assert!(!page_urls.iter().any(|u| u.contains("/component/")));

        // Assets discovered (including PDF, CSS, favicon, JS, img, data-src, srcset, inline style)
        let asset_urls: Vec<&str> = out.analysis.asset_links.iter().map(Url::as_str).collect();
        assert!(asset_urls.contains(&"https://example.com/templates/cassiopeia/css/template.css?v=4.4"));
        assert!(asset_urls.contains(&"https://example.com/templates/cassiopeia/favicon.ico"));
        assert!(asset_urls.contains(&"https://example.com/media/system/js/core.min.js?abc123"));
        assert!(asset_urls.contains(&"https://example.com/docs/brochure.pdf"));
        assert!(asset_urls.contains(&"https://example.com/images/banners/hero-bg.jpg"));
        assert!(asset_urls.contains(&"https://example.com/images/foto-800.jpg"));
        // rel="canonical" must NOT be treated as an asset
        assert!(!asset_urls.contains(&"https://example.com/servizi/consulenza"));

        // Form and dynamic findings
        assert_eq!(out.analysis.forms.len(), 1);
        assert_eq!(out.analysis.forms[0].method, "POST");
        assert_eq!(out.analysis.forms[0].id.as_deref(), Some("contact-form"));
        assert!(
            out.analysis
                .dynamic_findings
                .iter()
                .any(|f| f.kind == "joomla-com-ajax")
        );
        assert!(
            out.analysis
                .dynamic_findings
                .iter()
                .any(|f| f.kind == "joomla-contact")
        );
    }

    #[test]
    fn rewrites_joomla_html_in_relative_mode() {
        let base_url = Url::parse("https://example.com").expect("valid base url");
        let current_url =
            Url::parse("https://example.com/servizi/consulenza").expect("valid current url");
        let current_doc_path = Path::new("servizi/consulenza/index.html");
        let excludes = Config::compile_excludes(&[], true).expect("valid default excludes");

        let ctx = HtmlRewriteContext {
            base_url: &base_url,
            current_url: &current_url,
            current_doc_path,
            exclude_patterns: &excludes,
            link_mode: LinkMode::Relative,
            profile: SiteProfile::Joomla,
            dynamic_page_mapping: DynamicPageMapping::Preserve,
        };

        let out = rewrite_html(JOOMLA_FIXTURE.as_bytes(), &ctx).expect("rewrite should succeed");
        let html = String::from_utf8(out.html).expect("valid utf8");

        assert!(html.contains(r#"href="../../chi-siamo/index.html""#));
        assert!(html.contains(r#"href="../audit/index.html#prezzi""#));
        assert!(html.contains(r#"href="../../templates/cassiopeia/css/template.css""#));
        assert!(html.contains("url('../../images/banners/hero-bg.jpg')"));
    }

    const COMPLEX_CSS_FIXTURE: &str = r#"
/* Ignored comment: url('/images/fake.png') and @import "fake.css"; */
@import "sub/reset.css";
@import url('../common/grid.css?v=2') screen;

@font-face {
    font-family: 'FontAwesome';
    src: url('../fonts/fontawesome.woff2?v=4.7.0') format('woff2'),
         url('../fonts/fontawesome.svg?v=4.7.0#fontawesomeregular') format('svg'),
         url('https://fonts.gstatic.com/external.woff2') format('woff2');
}

@media (min-width: 768px) {
    .hero {
        background-image: url(../img/hero.jpg);
        mask-image: url("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=");
    }
}
"#;

    #[test]
    fn rewrites_css_urls_imports_fonts_and_ignores_comments_and_data_uris() {
        let base_url = Url::parse("https://example.com").expect("valid base url");
        let current_url =
            Url::parse("https://example.com/templates/site/css/template.css").expect("valid url");
        let current_doc_path = Path::new("templates/site/css/template.css");
        let excludes = Config::compile_excludes(&[], true).expect("valid excludes");

        let ctx = CssRewriteContext {
            base_url: &base_url,
            current_url: &current_url,
            current_doc_path,
            exclude_patterns: &excludes,
            link_mode: LinkMode::RootRelative,
        };

        let out = rewrite_css(COMPLEX_CSS_FIXTURE, &ctx);
        assert!(out.changed);

        // Commented fake URLs remain untouched and are NOT discovered
        assert!(out.css.contains("/* Ignored comment: url('/images/fake.png') and @import \"fake.css\"; */"));
        assert!(!out.asset_links.iter().any(|u| u.as_str().contains("fake")));

        // @import, @font-face, and nested @media URLs rewritten
        assert!(out.css.contains(r#"@import "/templates/site/css/sub/reset.css";"#));
        assert!(out.css.contains(r#"@import url('/templates/site/common/grid.css') screen;"#));
        assert!(out.css.contains(r#"url('/templates/site/fonts/fontawesome.woff2')"#));
        assert!(out.css.contains(r#"url('/templates/site/fonts/fontawesome.svg#fontawesomeregular')"#));
        assert!(out.css.contains(r#"background-image: url("/templates/site/img/hero.jpg");"#));

        // External URL and data: URI preserved untouched
        assert!(out.css.contains("https://fonts.gstatic.com/external.woff2"));
        assert!(out.css.contains("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4="));

        // Exactly 5 same-site assets extracted
        assert_eq!(out.asset_links.len(), 5);
    }

    #[test]
    fn rewrites_css_in_relative_mode() {
        let base_url = Url::parse("https://example.com").expect("valid base url");
        let current_url =
            Url::parse("https://example.com/templates/site/css/template.css").expect("valid url");
        let current_doc_path = Path::new("templates/site/css/template.css");
        let excludes = Config::compile_excludes(&[], true).expect("valid excludes");

        let ctx = CssRewriteContext {
            base_url: &base_url,
            current_url: &current_url,
            current_doc_path,
            exclude_patterns: &excludes,
            link_mode: LinkMode::Relative,
        };

        let out = rewrite_css(COMPLEX_CSS_FIXTURE, &ctx);
        assert!(out.changed);
        assert!(out.css.contains(r#"@import "sub/reset.css";"#));
        assert!(out.css.contains(r#"@import url('../common/grid.css') screen;"#));
        assert!(out.css.contains(r#"url('../fonts/fontawesome.woff2')"#));
        assert!(out.css.contains(r#"url('../fonts/fontawesome.svg#fontawesomeregular')"#));
        assert!(out.css.contains(r#"background-image: url("../img/hero.jpg");"#));
    }

    #[test]
    fn rewrites_inline_style_tag_in_html() {
        let base_url = Url::parse("https://example.com").expect("valid base url");
        let current_url = Url::parse("https://example.com/servizi").expect("valid url");
        let current_doc_path = Path::new("servizi/index.html");
        let excludes = Config::compile_excludes(&[], true).expect("valid excludes");

        let html = r#"<html><head><style>.banner { background: url('/images/banner.webp'); }</style></head><body></body></html>"#;

        let ctx = HtmlRewriteContext {
            base_url: &base_url,
            current_url: &current_url,
            current_doc_path,
            exclude_patterns: &excludes,
            link_mode: LinkMode::Relative,
            profile: SiteProfile::Joomla,
            dynamic_page_mapping: DynamicPageMapping::Preserve,
        };

        let out = rewrite_html(html.as_bytes(), &ctx).expect("rewrite should succeed");
        let rewritten = String::from_utf8(out.html).expect("valid utf8");
        assert!(rewritten.contains("url('../images/banner.webp')"));
        assert_eq!(out.analysis.asset_links.len(), 1);
        assert_eq!(out.analysis.asset_links[0].path(), "/images/banner.webp");
    }

    #[test]
    fn rewrites_yootheme_uk_img_div_data_src_data_sources_and_data_attrs() {
        let base_url = Url::parse("https://www.almangius.com/").expect("valid base url");
        let current_url = Url::parse("https://www.almangius.com/").expect("valid current url");
        let current_doc_path = Path::new("index.html");
        let excludes = Config::compile_excludes(&[], true).expect("valid excludes");

        let html = r#"<div class="uk-background-cover" data-sources="[{&quot;type&quot;:&quot;image\/webp&quot;,&quot;srcset&quot;:&quot;\/index.php?option=com_ajax&amp;p=cache\/41\/hero-41d4d24d.webp&amp;src=images\/hero.jpg&amp;thumbnail=768,320,&amp;type=webp,85&amp;hash=6a72616a 768w, \/media\/yootheme\/cache\/08\/hero-08c4f6c0.webp 1024w&quot;,&quot;sizes&quot;:&quot;100vw&quot;}]" data-src="/images/Corporate/hero.jpg" uk-img></div>
<a href="/images/gallery.jpg" data-attrs="{&quot;width&quot;:1536,&quot;srcset&quot;:&quot;\/index.php?option=com_ajax&amp;p=cache\/99\/gallery-9974ce63.jpg&amp;hash=17935202 768w, \/images\/gallery.jpg 1536w&quot;}"></a>"#;

        let ctx = HtmlRewriteContext {
            base_url: &base_url,
            current_url: &current_url,
            current_doc_path,
            exclude_patterns: &excludes,
            link_mode: LinkMode::RootRelative,
            profile: SiteProfile::Joomla,
            dynamic_page_mapping: DynamicPageMapping::Preserve,
        };

        let out = rewrite_html(html.as_bytes(), &ctx).expect("rewrite should succeed");
        let rewritten = String::from_utf8(out.html).expect("valid utf8");

        // All 5 unique assets discovered:
        // 1. /images/Corporate/hero.jpg (div data-src)
        // 2. /index.php?...p=cache/41/hero-41d4d24d.webp... (div data-sources)
        // 3. /media/yootheme/cache/08/hero-08c4f6c0.webp (div data-sources)
        // 4. /images/gallery.jpg (a href + data-attrs)
        // 5. /index.php?...p=cache/99/gallery-9974ce63.jpg... (a data-attrs)
        assert_eq!(out.analysis.asset_links.len(), 5);
        assert!(
            out.analysis
                .asset_links
                .iter()
                .any(|u| u.path() == "/images/Corporate/hero.jpg")
        );
        assert!(
            out.analysis
                .asset_links
                .iter()
                .any(|u| u.path() == "/media/yootheme/cache/08/hero-08c4f6c0.webp")
        );

        // Dynamic com_ajax cache URLs rewritten to clean static /_cache/... paths
        assert!(rewritten.contains("/_cache/41/hero-41d4d24d.webp 768w"));
        assert!(rewritten.contains("/media/yootheme/cache/08/hero-08c4f6c0.webp 1024w"));
        assert!(rewritten.contains("/_cache/99/gallery-9974ce63.jpg 768w"));
        // Make sure quotes inside double-quoted data-sources attribute are valid HTML!
        assert!(rewritten.contains("data-sources=\"[{&quot;"));
    }
}
