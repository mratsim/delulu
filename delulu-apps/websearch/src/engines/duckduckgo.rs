//!  Delulu Web Search
//!
//!  Copyright (C) 2026  Mamy Ratsimbazafy
//!
//!  This program is free software: you can redistribute it and/or modify
//!  it under the terms of the GNU Affero General Public License as published by
//!  the Free Software Foundation, either version 3 of the License, or
//!  (at your option) any later version.
//!
//!  This program is distributed in the hope that it will be useful,
//!  but WITHOUT ANY WARRANTY; without even the implied warranty of
//!  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
//!  GNU Affero General Public License for more details.
//!
//!  You should have received a copy of the GNU Affero General Public License
//!  along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! DuckDuckGo search engine backend.
//!
//! Implements a 2-step search flow:
//! 1. GET `https://duckduckgo.com/?q=...` to obtain the `deep_preload_link`
//!    (d.js URL) from the HTML response.
//! 2. GET `https://links.duckduckgo.com/d.js?...` to fetch the JSON-embedded
//!    JavaScript response and parse `DDG.pageLayout.load('d', ...)`.
//!

use async_trait::async_trait;
use delulu_rate_limited_crawler::RateLimitedCrawler;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, warn};

use crate::engine::{Continuation, Engine, SearchParams, SearchResponse, SearchResult};
use crate::error::WebsearchError;
use crate::sanitize_for_log;

/// DuckDuckGo search engine implementation.
///
/// # Precondition
/// - The internal `RateLimitedCrawler` must be configured with QPS 1,
///   10s timeout, and 5MB max response size.
///
/// # Postcondition
/// - Returns `Ok(SearchResponse)` with up to `max_results` results.
/// - Returns `Err(WebsearchError::AccessDenied)` if a JSA challenge or
///   captcha is detected.
/// - Returns `Err(WebsearchError::ParseFailed)` if the response cannot
///   be parsed.
///
/// # Panic-if
/// - This function MUST NOT panic. All error paths return Err.
pub struct DuckDuckGoEngine {
    crawler: Arc<RateLimitedCrawler>,
}

/// Continuation token for DuckDuckGo pagination.
///
/// DuckDuckGo uses an opaque "n" token extracted from the d.js response
/// items for pagination. The token is used as a direct URL path to
/// `https://links.duckduckgo.com/{n_token}`.
///
/// # Security
/// The n_token is validated to contain only safe URL path characters
/// (`[a-zA-Z0-9/?=._-]`) to prevent SSRF via path traversal or
/// protocol injection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuckDuckGoContinuation {
    /// The next-page token extracted from the d.js response "n" field.
    /// Must contain only safe URL path characters.
    pub n_token: String,
}

impl Continuation for DuckDuckGoContinuation {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Validate that n_token contains only safe URL path/query characters.
/// This prevents SSRF via path traversal (`..`), protocol injection
/// (`https://...`), protocol-relative URLs (`//...`), and host-suffix
/// attacks (`.attacker.example/d.js` -> `links.duckduckgo.com.attacker.example`).
/// Allowed: alphanumeric, `/`, `?`, `=`, `.`, `_`, `-`, `&`, and `%`
/// followed by exactly two ASCII hex digits.
/// `%` is required: DDG's real n_token contains percent-encoded query params
/// (e.g. `/d.js?q=kimi%20k3...&s=10`). Without `%`, every token is rejected
/// and `has_next_page` is always false.
pub(crate) fn validate_n_token(token: &str) -> bool {
    if token.is_empty()
        || !token.starts_with('/')
        || token.contains("..")
        || token.starts_with("//")
        || token.starts_with("https://")
        || token.starts_with("http://")
    {
        return false;
    }

    let bytes = token.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                // Percent-escapes must be complete: exactly two ASCII hex digits.
                if i + 2 >= bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit()
                {
                    return false;
                }
                i += 3;
            }
            c if c.is_ascii_alphanumeric()
                || matches!(c, b'/' | b'?' | b'=' | b'.' | b'_' | b'-' | b'&') =>
            {
                i += 1;
            }
            _ => return false,
        }
    }
    true
}

impl DuckDuckGoEngine {
    /// Create a new DuckDuckGo engine with the given crawler.
    ///
    /// Callers needing a shared crawler should use [`DuckDuckGoEngine::new_with_crawler`].
    pub fn new(crawler: RateLimitedCrawler) -> Self {
        Self {
            crawler: Arc::new(crawler),
        }
    }

    /// Construct a `DuckDuckGoEngine` sharing a caller-provided rate-limited crawler.
    ///
    /// Pre: `crawler` is a fully configured `RateLimitedCrawler` (rates/timeouts set by the caller).
    /// Post: the returned engine shares the given `crawler` with any other engine constructed from it.
    /// Panic-if: never (infallible constructor).
    pub fn new_with_crawler(crawler: Arc<RateLimitedCrawler>) -> Self {
        Self { crawler }
    }

    /// Build the initial search URL with query parameters.
    pub fn build_search_url(query: &str, params: &SearchParams) -> String {
        let query_pairs = build_query_params(query, params);
        format!(
            "https://duckduckgo.com/?{}",
            encode_query_params(&query_pairs)
        )
    }

    fn build_html_search_url(query: &str, params: &SearchParams) -> String {
        let query_pairs = build_query_params(query, params);
        format!(
            "https://html.duckduckgo.com/html/?{}",
            encode_query_params(&query_pairs)
        )
    }

    fn is_djs_unavailable(err: &WebsearchError) -> bool {
        matches!(err, WebsearchError::AccessDenied)
            || matches!(err, WebsearchError::ParseFailed { parser, .. } if matches!(*parser, "duckduckgo_deep_preload" | "duckduckgo_djs"))
            || matches!(err, WebsearchError::MissingField { field, .. } if *field == "href")
    }

    async fn fetch_html_fallback(
        &self,
        query: &str,
        params: &SearchParams,
        max_results: usize,
    ) -> Result<SearchResponse, WebsearchError> {
        let resp = self
            .crawler
            .get(Self::build_html_search_url(query, params))
            .merge_with_headers(vec![
                ("Accept-Language".into(), "en-US,en;q=0.9".into()),
                ("Referer".into(), "https://html.duckduckgo.com/".into()),
            ])
            .send()
            .await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(WebsearchError::HttpStatus {
                code: status,
                engine: "duckduckgo",
            });
        }
        let body = resp.text().await.map_err(|e| WebsearchError::ParseFailed {
            parser: "duckduckgo_response_body",
            source: Box::new(e),
        })?;
        Ok(SearchResponse {
            results: parse_html_response(&body, max_results)?,
            continuation: None,
        })
    }

    /// Build the d.js URL from the `deep_preload_link` href extracted from the
    /// initial HTML page.
    ///
    /// The preload link from DDG is always an absolute URL like
    /// `https://links.duckduckgo.com/d.js?q=...&dp=...`. It is a fully signed URL
    /// with a `dp` token — modifying it breaks the signature.
    /// # Errors
    /// Returns `WebsearchError::ContinuationInvalidValue` if `href` is not an
    /// absolute HTTP(S) URL, preventing SSRF and malformed URL injection.
    pub fn build_djs_url_from_preload(href: &str) -> Result<String, WebsearchError> {
        let parsed =
            url::Url::parse(href).map_err(|_| WebsearchError::ContinuationInvalidValue {
                reason: "deep_preload_link is not a valid URL",
            })?;
        if parsed.scheme() != "https" {
            return Err(WebsearchError::ContinuationInvalidValue {
                reason: "deep_preload_link must use HTTPS",
            });
        }
        let host = parsed.host_str().unwrap_or("");
        if host != "links.duckduckgo.com" && !host.ends_with(".duckduckgo.com") {
            return Err(WebsearchError::ContinuationInvalidValue {
                reason: "deep_preload_link must be from links.duckduckgo.com",
            });
        }
        Ok(href.to_string())
    }

    /// Build the d.js URL from a continuation n_token.
    ///
    /// The n_token from DDG's d.js response is always a relative path like
    /// `/d.js?q=...&s=20`. The n_token has already been validated by
    /// `validate_n_token()` before reaching this function (leading `/`
    /// required — a slashless token would concatenate onto the host and
    /// could redirect to an attacker-controlled origin),
    /// so the assert below only fires on programming errors.
    pub fn build_djs_url_from_token(n_token: &str) -> String {
        debug_assert!(
            n_token.starts_with('/')
                && !n_token.starts_with("https://")
                && !n_token.starts_with("http://"),
            "n_token should be a relative path starting with '/', got: {n_token}"
        );
        format!("https://links.duckduckgo.com{n_token}")
    }

    /// Extract the deep_preload_link (d.js URL) from the initial HTML page.
    pub fn extract_djs_url(html: &str) -> Result<String, WebsearchError> {
        let document = Html::parse_document(html);

        // Check for captcha first
        let challenge_selector = Selector::parse("form#challenge-form").expect("valid selector");
        if document.select(&challenge_selector).next().is_some() {
            return Err(WebsearchError::AccessDenied);
        }

        // Extract deep_preload_link href
        let link_selector = Selector::parse("link#deep_preload_link").expect("valid selector");
        let link =
            document
                .select(&link_selector)
                .next()
                .ok_or_else(|| WebsearchError::ParseFailed {
                    parser: "duckduckgo_deep_preload",
                    source: "no <link id='deep_preload_link'> found".into(),
                })?;

        let href = link
            .value()
            .attr("href")
            .ok_or_else(|| WebsearchError::MissingField {
                field: "href",
                engine: "duckduckgo",
            })?;

        Ok(href.to_string())
    }

    /// Fetch and parse a d.js response, returning results and an optional n_token.
    async fn fetch_and_parse_djs(
        &self,
        url: &str,
        max_results: usize,
    ) -> Result<(Vec<SearchResult>, Option<String>), WebsearchError> {
        let djs_response = self
            .crawler
            .get(url)
            .merge_with_headers(vec![
                ("Accept".into(), "*/*".into()),
                ("Referer".into(), "https://duckduckgo.com/".into()),
                ("DNT".into(), "1".into()),
                ("Sec-GPC".into(), "1".into()),
                ("Sec-Fetch-Dest".into(), "script".into()),
                ("Sec-Fetch-Mode".into(), "no-cors".into()),
                ("Sec-Fetch-Site".into(), "same-site".into()),
                ("Priority".into(), "u=1".into()),
            ])
            .with_exponential_retry(1)
            .send()
            .await?;

        let djs_status = djs_response.status().as_u16();

        if !(200..300).contains(&djs_status) {
            if djs_status == 429 {
                warn!(
                    "DuckDuckGo: rate limited on d.js (429) - retry after {:?}",
                    djs_response.headers().get("retry-after")
                );
            }
            return Err(WebsearchError::HttpStatus {
                code: djs_status,
                engine: "duckduckgo",
            });
        }

        let djs_body = djs_response
            .text()
            .await
            .map_err(|e| WebsearchError::ParseFailed {
                parser: "duckduckgo_djs_body",
                source: Box::new(e),
            })?;

        // Parse the d.js response
        match Self::parse_djs_response(&djs_body, max_results) {
            Ok((results, n_token)) => Ok((results, n_token)),
            Err(e) => {
                // Log first 2KB on parse failure
                let end = djs_body.floor_char_boundary(djs_body.len().min(2048));
                debug!(
                    "DuckDuckGo: d.js parse failure, first 2KB of response: {}",
                    sanitize_for_log(&djs_body[..end])
                );
                Err(e)
            }
        }
    }

    /// Parse the d.js response to extract search results and next page token.
    ///
    /// Returns a tuple of (results, optional n_token).
    /// The n_token is extracted from the "n" field of items in the response array.
    /// If no "n" field is found, returns None (last page).
    pub fn parse_djs_response(
        body: &str,
        max_results: usize,
    ) -> Result<(Vec<SearchResult>, Option<String>), WebsearchError> {
        // Check for JSA challenge (javascript challenge)
        if body.contains("DDG.deep.initialize(") {
            return Err(WebsearchError::AccessDenied);
        }

        // Check for anomaly detection block
        if body.contains("DDG.deep.anomalyDetectionBlock({") {
            return Err(WebsearchError::AccessDenied);
        }

        // Split on DDG.pageLayout.load('d',
        let split_marker = "DDG.pageLayout.load('d',";
        let parts: Vec<&str> = body.splitn(2, split_marker).collect();
        if parts.len() <= 1 {
            return Err(WebsearchError::ParseFailed {
                parser: "duckduckgo_djs",
                source: "no DDG.pageLayout.load('d', marker found".into(),
            });
        }

        // Extract JSON: it's everything after the marker until the closing paren + semicolon
        let json_str = extract_json_from_js(parts[1])?;

        // Parse as JSON array
        let items: Vec<serde_json::Value> =
            serde_json::from_str(&json_str).map_err(|e| WebsearchError::ParseFailed {
                parser: "duckduckgo_djs",
                source: Box::new(e),
            })?;

        let mut results = Vec::new();
        let mut n_token: Option<String> = None;

        for item in &items {
            // Track the "n" (next page token) FIRST — before the max_results
            // break, because n_token can appear on any item, not just the last one.
            // Validate to prevent SSRF: reject path traversal or protocol injection.
            if let Some(n_val) = item
                .get("n")
                .and_then(|v| v.as_str())
                .filter(|v| validate_n_token(v))
            {
                n_token = Some(n_val.to_string());
            }

            if results.len() >= max_results {
                break;
            }

            // Skip items without URL field
            let url_val = match item.get("c") {
                Some(v) if v.is_string() => v.as_str().unwrap(),
                _ => continue,
            };

            // Extract title — skip items without a valid (non-empty) title
            let title_val = match item.get("t").and_then(|v| v.as_str()) {
                Some(t) if !t.is_empty() => t,
                _ => continue,
            };

            // Skip if title is "EOF" and URL contains "google"
            if title_val == "EOF" && url_val.contains("google") {
                continue;
            }

            // Skip items that are no-result indicators
            if item.get("s").is_none()
                && (title_val == "DEEP_ERROR_NO_RESULTS" || title_val == "DEEP_SIMPLE_NO_RESULTS")
            {
                continue;
            }

            // Validate URL
            let url_str = url_val.to_string();
            if url::Url::parse(&url_str).is_err() {
                debug!("DuckDuckGo: filtering out malformed URL: {}", url_str);
                continue;
            }

            // Extract snippet
            let snippet = item
                .get("a")
                .and_then(|v| v.as_str())
                .map(html_entity_decode);

            // Extract date
            let date = item
                .get("e")
                .and_then(|v| v.as_str())
                .and_then(parse_ddg_date);

            results.push(SearchResult {
                title: html_entity_decode(title_val),
                url: url_str,
                snippet,
                date,
            });
        }

        Ok((results, n_token))
    }
}

#[async_trait]
impl Engine for DuckDuckGoEngine {
    async fn search(
        &self,
        query: &str,
        params: SearchParams,
        continuation: Option<&dyn Continuation>,
    ) -> Result<SearchResponse, WebsearchError> {
        crate::parsers::validate_query(query)?;
        crate::parsers::parse_country(params.country.as_deref())?;
        // TODO side-effect to push to main: Instant::now() timing (logs only)
        let start = Instant::now();
        let max_results = crate::parsers::parse_max_results(params.max_results)?;

        // Determine the d.js URL based on continuation
        let djs_url: String;
        let djs_start: Instant;

        match continuation {
            None => {
                // Step 1: Fetch the initial HTML page to get the d.js URL
                let search_url = Self::build_search_url(query, &params);
                debug!("DuckDuckGo: fetching initial page (query hidden, status=?, duration=?)");
                let response = self.crawler.get(&search_url)
                    .merge_with_headers(vec![
                        ("Accept".into(), "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8".into()),
                        ("Accept-Language".into(), "en-US,en;q=0.9".into()),
                        ("Referer".into(), "https://duckduckgo.com/".into()),
                        ("Cookie".into(), build_cookie_header(&params)),
                        ("DNT".into(), "1".into()),
                        ("Sec-GPC".into(), "1".into()),
                        ("Upgrade-Insecure-Requests".into(), "1".into()),
                        ("Sec-Fetch-Dest".into(), "document".into()),
                        ("Sec-Fetch-Mode".into(), "navigate".into()),
                        ("Sec-Fetch-Site".into(), "same-origin".into()),
                        ("Sec-Fetch-User".into(), "?1".into()),
                        ("Priority".into(), "u=0, i".into()),
                        ("TE".into(), "trailers".into()),
                    ])
                    .with_exponential_retry(1)
                    .send()
                    .await?;

                let status = response.status().as_u16();
                let duration = start.elapsed();
                debug!(
                    "DuckDuckGo: initial page status={}, duration={:?}",
                    status, duration
                );

                if !(200..300).contains(&status) {
                    if status == 429 {
                        warn!(
                            "DuckDuckGo: rate limited (429) - retry after {:?}",
                            response.headers().get("retry-after")
                        );
                    }
                    return Err(WebsearchError::HttpStatus {
                        code: status,
                        engine: "duckduckgo",
                    });
                }

                let body = response
                    .text()
                    .await
                    .map_err(|e| WebsearchError::ParseFailed {
                        parser: "duckduckgo_response_body",
                        source: Box::new(e),
                    })?;

                let djs_path = match Self::extract_djs_url(&body) {
                    Ok(path) => path,
                    Err(e) => {
                        // Log first 2KB on parse failure
                        let end = body.floor_char_boundary(body.len().min(2048));
                        debug!(
                            "DuckDuckGo: parse failure, first 2KB of response: {}",
                            sanitize_for_log(&body[..end])
                        );
                        warn!("DuckDuckGo: d.js path failed ({e}); falling back to html endpoint");
                        return self.fetch_html_fallback(query, &params, max_results).await;
                    }
                };

                // Step 2: Fetch the d.js URL (use the signed URL as-is, don't modify)
                djs_url = Self::build_djs_url_from_preload(&djs_path)?;
                djs_start = Instant::now();

                debug!("DuckDuckGo: fetching d.js (query hidden, status=?, duration=?)");
            }
            Some(c) => {
                let ddg_cont = c
                    .as_any()
                    .downcast_ref::<DuckDuckGoContinuation>()
                    .ok_or_else(|| WebsearchError::ContinuationTypeMismatch {
                        expected: "DuckDuckGoContinuation",
                        received: std::any::type_name_of_val(c),
                    })?;
                // Validate n_token to prevent SSRF via continuation injection.
                if !validate_n_token(&ddg_cont.n_token) {
                    return Err(WebsearchError::ContinuationInvalidValue {
                        reason: "n_token contains unsafe characters",
                    });
                }
                // Use the n_token as a direct URL path
                djs_url = Self::build_djs_url_from_token(&ddg_cont.n_token);
                djs_start = Instant::now();

                debug!(
                    "DuckDuckGo: fetching continuation d.js (query hidden, status=?, duration=?)"
                );
            }
        }

        let (results, n_token) = match self.fetch_and_parse_djs(&djs_url, max_results).await {
            Ok(r) => r,
            Err(e) if continuation.is_none() && Self::is_djs_unavailable(&e) => {
                warn!("DuckDuckGo: d.js path failed ({e}); falling back to html endpoint");
                return self.fetch_html_fallback(query, &params, max_results).await;
            }
            Err(e) => return Err(e),
        };

        let djs_duration = djs_start.elapsed();
        debug!("DuckDuckGo: d.js status=200, duration={:?}", djs_duration);

        // Build continuation from n_token
        let continuation: Option<Box<dyn Continuation>> = n_token.map(|token| {
            Box::new(DuckDuckGoContinuation { n_token: token }) as Box<dyn Continuation>
        });

        let total_duration = start.elapsed();
        debug!(
            "DuckDuckGo: search complete, {} results, duration={:?}",
            results.len(),
            total_duration
        );

        Ok(SearchResponse {
            results,
            continuation,
        })
    }
}

fn build_query_params(query: &str, params: &SearchParams) -> Vec<(String, String)> {
    let mut query_pairs = vec![("q".to_string(), query.to_string())];
    let kl = match params.country.as_deref() {
        Some(c) if c != "all" => c,
        _ => "wt-wt",
    };
    query_pairs.push(("kl".to_string(), kl.to_string()));
    if let Some(s) = params.safesearch.as_deref() {
        query_pairs.push((
            "kp".to_string(),
            match s {
                "strict" => "1",
                "off" => "-2",
                _ => "-1",
            }
            .to_string(),
        ));
    }
    if let Some(df) = params.time_range.as_deref() {
        query_pairs.push(("df".to_string(), df.to_string()));
    }
    query_pairs
}

fn encode_query_params(query_pairs: &[(String, String)]) -> String {
    query_pairs
        .iter()
        .map(|(n, v)| format!("{}={}", urlencoding::encode(n), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn build_cookie_header(params: &SearchParams) -> String {
    let query_pairs = build_query_params("", params);
    let get = |k: &str| {
        query_pairs
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    };
    let kl = get("kl").unwrap_or("wt-wt");
    format!(
        "ah=wt-wt; bj=1; dcm=3; dcs=1; l={kl}; p={}",
        get("kp").unwrap_or("-1")
    )
}

/// Unwrap a DuckDuckGo `uddg=` redirect, or pass through an absolute http(s) URL.
fn unwrap_ddg_redirect(href: &str) -> Option<String> {
    let input = if href.starts_with("//") {
        format!("https:{href}")
    } else if href.starts_with('/') {
        format!("https://duckduckgo.com{href}")
    } else {
        href.to_string()
    };
    let parsed = url::Url::parse(&input).ok()?;
    let host = parsed.host_str()?;
    if (host == "duckduckgo.com" || host.ends_with(".duckduckgo.com"))
        && let Some((_, target)) = parsed.query_pairs().find(|(k, _)| k == "uddg")
    {
        let target_url = url::Url::parse(&target).ok()?;
        return matches!(target_url.scheme(), "http" | "https").then_some(target.into_owned());
    }
    matches!(parsed.scheme(), "http" | "https").then_some(input)
}

fn parse_html_response(
    html: &str,
    max_results: usize,
) -> Result<Vec<SearchResult>, WebsearchError> {
    let document = Html::parse_document(html);
    let sel = |s: &str| Selector::parse(s).expect("valid selector");
    if document
        .select(&sel("form#challenge-form"))
        .next()
        .is_some()
    {
        return Err(WebsearchError::AccessDenied);
    }
    let (result_sel, title_sel, link_sel, any_sel, snippet_sel) = (
        sel("div.result"),
        sel("h2"),
        sel("a.result__a"),
        sel("a"),
        sel(".result__snippet"),
    );
    let mut results = Vec::new();
    for row in document.select(&result_sel) {
        if results.len() >= max_results {
            break;
        }
        if row
            .value()
            .attr("class")
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("result--ad")
        {
            continue;
        }
        let link = row
            .select(&link_sel)
            .next()
            .or_else(|| row.select(&any_sel).next());
        let Some(href) = link.and_then(|l| l.value().attr("href")) else {
            continue;
        };
        let Some(url) = unwrap_ddg_redirect(href) else {
            continue;
        };
        let text = |s: &Selector| {
            row.select(s).next().map(|e| {
                e.text()
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        };
        let Some(title) = text(&title_sel).filter(|t| !t.is_empty()) else {
            continue;
        };
        let snippet = text(&snippet_sel).filter(|s| !s.is_empty());
        results.push(SearchResult {
            title,
            url,
            snippet,
            date: None,
        });
    }
    Ok(results)
}

/// Extract JSON from a JavaScript string starting after `DDG.pageLayout.load('d',`.
///
/// The format is: `DDG.pageLayout.load('d', [...]);` — we need to extract
/// the JSON array `[...]` by finding matching brackets.
pub(crate) fn extract_json_from_js(s: &str) -> Result<String, WebsearchError> {
    let s = s.trim();

    // Find the first opening bracket
    let start = s.find('[').ok_or_else(|| WebsearchError::ParseFailed {
        parser: "duckduckgo_djs_json_extract",
        source: "no opening bracket found after load marker".into(),
    })?;

    // Find the matching closing bracket (respecting string boundaries)
    let mut depth = 0u32;
    let mut in_string = false;
    let mut escaped = false;
    let mut end = start;

    for (i, ch) in s[start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        match ch {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            _ if in_string => {}
            '[' => depth += 1,
            ']' => {
                // Defense-in-depth: depth cannot be 0 here with the current
                // code structure because s.find('[') (line 512) ensures the
                // loop starts at the first '[', setting depth = 1. However,
                // this guard prevents a u32 underflow panic if a future
                // refactor changes the loop entry point.
                if depth == 0 {
                    return Err(WebsearchError::ParseFailed {
                        parser: "duckduckgo_djs_json_extract",
                        source: "unmatched closing bracket".into(),
                    });
                }
                depth -= 1;
                if depth == 0 {
                    end = start + i + 1;
                    break;
                }
            }
            _ => {}
        }
    }

    if depth != 0 {
        return Err(WebsearchError::ParseFailed {
            parser: "duckduckgo_djs_json_extract",
            source: "unmatched brackets in d.js response".into(),
        });
    }

    Ok(s[start..end].to_string())
}

/// Decode HTML entities in a string.
///
/// Uses a single-pass approach to prevent double-decoding (e.g., `&amp;lt;`
/// should decode to `&lt;`, not `<`).
pub(crate) fn html_entity_decode(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '&' {
            // Only try to decode if there's a terminating semicolon
            let mut entity = String::new();
            let mut found_semicolon = false;
            loop {
                match chars.next() {
                    Some(';') => {
                        found_semicolon = true;
                        break;
                    }
                    Some(ch) => entity.push(ch),
                    None => break,
                }
            }
            if found_semicolon {
                match entity.as_str() {
                    "amp" => result.push('&'),
                    "lt" => result.push('<'),
                    "gt" => result.push('>'),
                    "quot" => result.push('\"'),
                    "#39" | "#x27" => result.push('\''),
                    _ => {
                        result.push('&');
                        result.push_str(&entity);
                        result.push(';');
                    }
                }
            } else {
                // No semicolon found -- treat '&' as a literal character
                result.push('&');
                result.push_str(&entity);
            }
        } else {
            result.push(c);
        }
    }
    result
}
/// Parse a DuckDuckGo date string (ISO format) into a Unix timestamp.
pub(crate) fn parse_ddg_date(s: &str) -> Option<i64> {
    let s = s.trim();

    // Try ISO 8601 with timezone (RFC 3339): "2024-01-15T12:00:00+00:00" or "2024-01-15T12:00:00Z"
    if let Some(ts) = parse_iso_with_tz(s) {
        return Some(ts);
    }

    // Try naive ISO (no timezone): "2024-01-15T12:00:00" — assume UTC
    if let Some(ts) = parse_naive_iso(s) {
        return Some(ts);
    }

    None
}

/// Parse ISO 8601 date-time with timezone using chrono.
pub(crate) fn parse_iso_with_tz(s: &str) -> Option<i64> {
    // chrono::DateTime::parse_from_rfc3339 handles "2024-01-15T12:00:00+00:00" and "2024-01-15T12:00:00Z"
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    // chrono::DateTime::parse_from_str with %:z handles "+05:30", "-08:00" etc.
    if let Ok(dt) = chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%:z") {
        return Some(dt.timestamp());
    }
    None
}

/// Parse naive ISO date-time (no timezone) using chrono.
pub(crate) fn parse_naive_iso(s: &str) -> Option<i64> {
    let dt = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(dt.and_utc().timestamp())
}

#[cfg(test)]
#[path = "../../tests/unit/engines/duckduckgo_test.rs"]
mod duckduckgo_test;
