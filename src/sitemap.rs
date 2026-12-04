//! Streaming `sitemap.xml` and `sitemapindex` parser powered by `quick-xml`.

use std::collections::{HashSet, VecDeque};

use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use tracing::{debug, info, warn};
use url::Url;

use crate::downloader::Downloader;
use crate::error::{AppError, AppResult};
use crate::url_utils::{is_excluded, normalize_url};

const MAX_SITEMAP_DEPTH: usize = 3;

/// Parsed contents of a single XML sitemap document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSitemap {
    /// Page URLs extracted from `<urlset><url><loc>...</loc></url></urlset>`.
    pub urls: Vec<String>,
    /// Child sitemap URLs extracted from `<sitemapindex><sitemap><loc>...</loc></sitemap></sitemapindex>`.
    pub child_sitemaps: Vec<String>,
}

/// Parses raw XML bytes of a sitemap or sitemap index into page URLs and child sitemap URLs.
pub fn parse_sitemap_xml(xml: &[u8], source_url: &Url) -> AppResult<ParsedSitemap> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut result = ParsedSitemap::default();

    let mut in_url = false;
    let mut in_sitemap = false;
    let mut in_loc = false;
    let mut loc_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"url" => in_url = true,
                b"sitemap" => in_sitemap = true,
                b"loc" if in_url || in_sitemap => {
                    in_loc = true;
                    loc_buf.clear();
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"url" => {
                    in_url = false;
                    in_loc = false;
                }
                b"sitemap" => {
                    in_sitemap = false;
                    in_loc = false;
                }
                b"loc" if in_loc => {
                    let trimmed = loc_buf.trim();
                    if !trimmed.is_empty() {
                        if in_sitemap {
                            result.child_sitemaps.push(trimmed.to_string());
                        } else if in_url {
                            result.urls.push(trimmed.to_string());
                        }
                    }
                    loc_buf.clear();
                    in_loc = false;
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_loc => {
                let text = e.unescape().map_err(|err| AppError::SitemapParse {
                    url: source_url.to_string(),
                    message: err.to_string(),
                })?;
                loc_buf.push_str(&text);
            }
            Ok(Event::CData(e)) if in_loc => {
                let text = String::from_utf8_lossy(e.as_ref());
                loc_buf.push_str(&text);
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(AppError::SitemapParse {
                    url: source_url.to_string(),
                    message: err.to_string(),
                });
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(result)
}

/// Fetches a sitemap (and recursively any nested child sitemaps in a `<sitemapindex>`),
/// returning deduplicated, normalized, same-site, non-excluded seed URLs.
pub async fn load_sitemap_urls(
    downloader: &Downloader,
    base_url: &Url,
    sitemap_url: &Url,
    exclude_patterns: &[Regex],
) -> AppResult<Vec<Url>> {
    let mut queue: VecDeque<(Url, usize)> = VecDeque::new();
    let mut visited_sitemaps: HashSet<Url> = HashSet::new();
    let mut seen_urls: HashSet<Url> = HashSet::new();
    let mut discovered: Vec<Url> = Vec::new();

    visited_sitemaps.insert(sitemap_url.clone());
    queue.push_back((sitemap_url.clone(), 0));

    while let Some((current_sitemap, depth)) = queue.pop_front() {
        info!(sitemap = %current_sitemap, depth, "loading sitemap");
        let resource = downloader.fetch(&current_sitemap).await?;
        if resource.status >= 400 {
            return Err(AppError::HttpStatus {
                url: resource.final_url.to_string(),
                status: resource.status,
            });
        }

        let parsed = parse_sitemap_xml(&resource.body, &resource.final_url)?;
        debug!(
            sitemap = %resource.final_url,
            urls = parsed.urls.len(),
            child_sitemaps = parsed.child_sitemaps.len(),
            "parsed sitemap XML"
        );

        for raw_url in parsed.urls {
            match Url::parse(&raw_url) {
                Ok(url) => {
                    if let Some(normalized) = normalize_url(base_url, &url)
                        && !is_excluded(&normalized, exclude_patterns)
                        && seen_urls.insert(normalized.clone())
                    {
                        discovered.push(normalized);
                    }
                }
                Err(err) => {
                    warn!(url = %raw_url, error = %err, "ignoring invalid URL in sitemap");
                }
            }
        }

        if depth < MAX_SITEMAP_DEPTH {
            for raw_child in parsed.child_sitemaps {
                match Url::parse(&raw_child) {
                    Ok(child_url) => {
                        if let Some(normalized_child) = normalize_url(base_url, &child_url)
                            && visited_sitemaps.insert(normalized_child.clone())
                        {
                            queue.push_back((normalized_child, depth + 1));
                        }
                    }
                    Err(err) => {
                        warn!(url = %raw_child, error = %err, "ignoring invalid child sitemap URL");
                    }
                }
            }
        }
    }

    Ok(discovered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_urlset_with_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>https://example.com/</loc>
    <lastmod>2026-01-10</lastmod>
  </url>
  <url>
    <loc>https://www.example.com/servizi/consulenza?a=1&amp;b=2</loc>
  </url>
</urlset>"#;

        let source = Url::parse("https://example.com/sitemap.xml").expect("valid url");
        let parsed = parse_sitemap_xml(xml.as_bytes(), &source).expect("valid xml");

        assert_eq!(
            parsed.urls,
            vec![
                "https://example.com/".to_string(),
                "https://www.example.com/servizi/consulenza?a=1&b=2".to_string(),
            ]
        );
        assert!(parsed.child_sitemaps.is_empty());
    }

    #[test]
    fn parses_sitemapindex() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap>
    <loc>https://example.com/sitemap-pages.xml</loc>
  </sitemap>
  <sitemap>
    <loc>https://example.com/sitemap-articles.xml</loc>
  </sitemap>
</sitemapindex>"#;

        let source = Url::parse("https://example.com/sitemap.xml").expect("valid url");
        let parsed = parse_sitemap_xml(xml.as_bytes(), &source).expect("valid xml");

        assert!(parsed.urls.is_empty());
        assert_eq!(
            parsed.child_sitemaps,
            vec![
                "https://example.com/sitemap-pages.xml".to_string(),
                "https://example.com/sitemap-articles.xml".to_string(),
            ]
        );
    }
}
