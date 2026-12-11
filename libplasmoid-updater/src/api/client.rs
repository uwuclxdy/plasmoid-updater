// SPDX-License-Identifier: GPL-3.0-or-later
//
// API interaction based on Apdatifier (https://github.com/exequtic/apdatifier) - MIT License
// and KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

use std::{
    collections::HashSet,
    io, thread,
    time::{Duration, Instant},
};

use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

use crate::{
    Config, Error, Result,
    error::{request_error_line, unavailable_line},
    types::{ComponentType, StoreEntry},
};

use super::config::{
    API_CONFIG, CONNECT_TIMEOUT, MAX_BODY_BYTES, MAX_RETRY_AFTER_SECS, REQUEST_TIMEOUT, USER_AGENT,
};
use super::ocs_parser::Meta;
use super::ocs_parser::{build_category_string, parse_ocs_response};

/// Thread-safe API client for KDE Store interactions.
///
/// Every request targets the OCS base URL the run's [`Config`] carries.
#[derive(Clone)]
pub(crate) struct ApiClient {
    client: reqwest::blocking::Client,
    base_url: String,
    /// How long one answer's body may take to arrive, counted from the moment
    /// its headers are in.
    body_budget: Duration,
}

impl ApiClient {
    /// Creates a new API client pointed at `config.api_url`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created (for example, if
    /// the TLS backend is unavailable).
    pub fn new(config: &Config) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent(USER_AGENT)
            .build()?;

        Ok(Self {
            client,
            base_url: config.api_url.clone(),
            body_budget: REQUEST_TIMEOUT,
        })
    }

    /// Returns a reference to the underlying HTTP client for reuse.
    pub fn http_client(&self) -> &reqwest::blocking::Client {
        &self.client
    }

    /// Fetches all content from specified categories with parallel page fetching.
    ///
    /// A later page that cannot be read is skipped and reported. Page 0 is
    /// different: it carries the total that paging needs, so when it fails
    /// after its retries the catalog is empty for this run and only the
    /// per-id lookups of known ids can still resolve anything. Entries are
    /// deduplicated by content id because the catalog shifts under `sort=new`
    /// while later pages are in flight, and paging stops at
    /// [`API_CONFIG.max_pages`].
    pub fn fetch_all(&self, categories: &[ComponentType]) -> CatalogFetch {
        let category_str = build_category_string(categories);
        let page_size = u32::from(API_CONFIG.page_size);

        let first = self.fetch_page(&catalog_url(&self.base_url, &category_str, page_size, 0));
        let mut answered = first.answered;
        let Some(meta) = first.meta else {
            if let Some(error) = &first.error {
                log::warn!(target: "api", "{}", unavailable_line("catalog page 0", error));
            }
            return CatalogFetch {
                entries: Vec::new(),
                answered,
                error: first.error,
            };
        };

        let Some(total_items) = meta.total_items else {
            // Without a total the page count is unknown; page 0 is still a real
            // answer, so keep what it listed and stop instead of guessing.
            log::warn!(
                target: "api",
                "catalog page 0 has no totalitems; keeping its {} entries and fetching no further pages",
                first.entries.len()
            );
            return CatalogFetch {
                entries: first.entries,
                answered,
                error: None,
            };
        };

        let wanted_pages = total_items.div_ceil(page_size);
        let total_pages = wanted_pages.min(API_CONFIG.max_pages);
        if wanted_pages > total_pages {
            log::warn!(
                target: "api",
                "store reports {total_items} items ({wanted_pages} pages); fetching {total_pages} of them"
            );
        }

        let remaining_pages: Vec<u32> = (1..total_pages).collect();
        let results: Vec<(u32, Page)> = remaining_pages
            .par_iter()
            .map(|&page| {
                (
                    page,
                    self.fetch_page(&catalog_url(&self.base_url, &category_str, page_size, page)),
                )
            })
            .collect();

        let mut entries = first.entries;
        for (page, fetched) in results {
            answered |= fetched.answered;
            if let Some(error) = &fetched.error {
                log::warn!(
                    target: "api",
                    "{}",
                    unavailable_line(&format!("catalog page {page}"), error)
                );
                continue;
            }
            entries.extend(fetched.entries);
        }

        let mut seen = HashSet::with_capacity(entries.len());
        entries.retain(|entry| seen.insert(entry.id));

        CatalogFetch {
            entries,
            answered,
            error: None,
        }
    }

    /// Fetches content details of multiple components.
    pub fn fetch_details(&self, content_ids: &[u64]) -> Vec<DetailFetch> {
        content_ids
            .par_iter()
            .map(|&id| {
                let url = format!("{}/content/data/{id}", self.base_url);
                let page = self.fetch_page(&url);
                let answered = page.answered;
                let result = match page.error {
                    Some(error) => Err(error),
                    None => page.entries.into_iter().next().ok_or_else(|| Error::Parse {
                        what: "store entry",
                        detail: format!("content id {id}: empty data"),
                    }),
                };
                DetailFetch { result, answered }
            })
            .collect()
    }

    /// Fetches one page, recording whether the store answered it at all.
    fn fetch_page(&self, url: &str) -> Page {
        let mut answered = false;
        let result = self.request_page(url, &mut answered);
        Page::from_result(result, answered)
    }

    fn request_page(&self, url: &str, answered: &mut bool) -> Result<(Vec<StoreEntry>, Meta)> {
        let mut backoff_ms = API_CONFIG.initial_backoff_ms;
        let attempts = API_CONFIG.max_retries;

        for attempt in 0..attempts {
            let last_attempt = attempt + 1 >= attempts;

            let r = match self.client.get(url).send() {
                Ok(response) => {
                    *answered = true;
                    response
                }
                Err(e) if !last_attempt => {
                    log::info!(
                        target: "api",
                        "request failed (attempt {} of {attempts}): {e}",
                        attempt + 1
                    );
                    backoff_sleep(&mut backoff_ms);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let retry_after_secs = parse_retry_after(&r);
            let status = r.status();

            // Every rate-limit answer follows one rule, whether it arrived as
            // HTTP 429 or as an OCS status 200 below.
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                match rate_limit_plan(retry_after_secs, last_attempt) {
                    RateLimitPlan::WaitAfter(secs) => return self.send_after(url, secs),
                    RateLimitPlan::GiveUp => return Err(Error::RateLimited),
                    RateLimitPlan::Backoff => {
                        backoff_sleep(&mut backoff_ms);
                        continue;
                    }
                }
            }

            // A timeout or a server error is transient and gets the same
            // backoff as a bad payload; any other non-success status is a
            // deterministic answer, not a payload to parse, so it surfaces as
            // Api on the spot.
            if !status.is_success() {
                if (status == reqwest::StatusCode::REQUEST_TIMEOUT || status.is_server_error())
                    && !last_attempt
                {
                    log::info!(
                        target: "api",
                        "store returned {status} (attempt {} of {attempts})",
                        attempt + 1
                    );
                    backoff_sleep(&mut backoff_ms);
                    continue;
                }
                return Err(Error::Api {
                    status: status.as_u16(),
                });
            }

            let xml = match self.read_body(r) {
                Ok(xml) => xml,
                // An over-cap answer is the same size on every request, so
                // asking again cannot change it.
                Err(BodyError::OverCap) => return Err(over_cap_error()),
                Err(BodyError::Transport(e)) if !last_attempt => {
                    log::info!(
                        target: "api",
                        "response body failed (attempt {} of {attempts}): {}",
                        attempt + 1,
                        request_error_line(&e)
                    );
                    backoff_sleep(&mut backoff_ms);
                    continue;
                }
                Err(BodyError::Transport(e)) => return Err(e.into()),
            };
            match parse_ocs_response(&xml) {
                Ok(result) => return Ok(result),
                Err(Error::RateLimited) => match rate_limit_plan(retry_after_secs, last_attempt) {
                    RateLimitPlan::WaitAfter(secs) => return self.send_after(url, secs),
                    RateLimitPlan::GiveUp => return Err(Error::RateLimited),
                    RateLimitPlan::Backoff => {
                        backoff_sleep(&mut backoff_ms);
                        continue;
                    }
                },
                // An Api status is a deterministic OCS answer — retrying wastes a request.
                Err(e @ Error::Api { .. }) => return Err(e),
                Err(e) => {
                    if last_attempt {
                        return Err(e);
                    }
                    backoff_sleep(&mut backoff_ms);
                }
            }
        }

        // A zero retry count skips the loop entirely; name that state instead
        // of panicking on it.
        Err(Error::Config(format!(
            "store request retry count is zero (max_retries = {attempts})"
        )))
    }

    /// Sleeps for `secs` then sends one retry request, reading its answer
    /// through the same bounded path as a first request.
    fn send_after(&self, url: &str, secs: u64) -> Result<(Vec<StoreEntry>, Meta)> {
        log::info!(target: "api", "rate limited, retrying after {secs}s");
        thread::sleep(Duration::from_secs(secs));
        let r = self.client.get(url).send()?;

        if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(Error::RateLimited);
        }

        if !r.status().is_success() {
            return Err(Error::Api {
                status: r.status().as_u16(),
            });
        }

        let xml = self.read_body(r).map_err(BodyError::into_error)?;
        parse_ocs_response(&xml)
    }

    /// Reads `response`'s body, refusing one over [`MAX_BODY_BYTES`] or one
    /// that outlives the body budget.
    ///
    /// The live store's answers are chunked with no `Content-Length`, so the cap
    /// counts the bytes read, never a header. Reading stops at the first chunk
    /// that would cross the cap, so a body is never held past the cap's worth.
    /// The budget is checked on each chunk that arrives, because a read that
    /// stalls never returns here and is bounded by its own request timeout.
    fn read_body(
        &self,
        mut response: reqwest::blocking::Response,
    ) -> std::result::Result<String, BodyError> {
        let mut body = BoundedBody {
            bytes: Vec::new(),
            started: Instant::now(),
            budget: self.body_budget,
            over_cap: false,
        };
        match response.copy_to(&mut body) {
            Ok(_) => match String::from_utf8(body.bytes) {
                Ok(xml) => Ok(xml),
                Err(e) => Ok(String::from_utf8_lossy(e.as_bytes()).into_owned()),
            },
            Err(_) if body.over_cap => Err(BodyError::OverCap),
            // The error of a body that broke off or ran out of time names no
            // URL of its own.
            Err(e) => Err(BodyError::Transport(e.with_url(response.url().clone()))),
        }
    }
}

/// The catalog entries one check could read, plus whether the store answered
/// any of its page requests at all.
pub(crate) struct CatalogFetch {
    pub(crate) entries: Vec<StoreEntry>,
    /// True when at least one page got an HTTP response, even a bad one.
    pub(crate) answered: bool,
    /// The page-0 error when no page could be read, for a run that cannot
    /// tell "empty catalog" from "store unreachable".
    pub(crate) error: Option<Error>,
}

/// One per-id lookup's outcome, plus whether the store answered it at all.
pub(crate) struct DetailFetch {
    pub(crate) result: Result<StoreEntry>,
    /// True when the store sent an HTTP response, even one whose body then
    /// broke off.
    pub(crate) answered: bool,
}

/// One catalog page's outcome. Reading a page never fails the run: the page
/// carries its error and the caller decides whether to skip it or give up.
struct Page {
    entries: Vec<StoreEntry>,
    meta: Option<Meta>,
    error: Option<Error>,
    answered: bool,
}

impl Page {
    fn from_result(result: Result<(Vec<StoreEntry>, Meta)>, answered: bool) -> Self {
        match result {
            Ok((entries, meta)) => Self {
                entries,
                meta: Some(meta),
                error: None,
                answered,
            },
            Err(error) => Self {
                entries: Vec::new(),
                meta: None,
                error: Some(error),
                answered,
            },
        }
    }
}

/// What a rate-limit answer gets: the wait its `Retry-After` names, the
/// configured backoff, or the error, when neither will help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateLimitPlan {
    /// Wait `secs` and ask once more.
    WaitAfter(u64),
    /// Sleep the configured backoff and try again; never returned on the last
    /// attempt.
    Backoff,
    /// Give up with [`Error::RateLimited`] now.
    GiveUp,
}

/// The one rule every rate-limit answer follows.
///
/// A hint within [`MAX_RETRY_AFTER_SECS`] is waited out and the request asked
/// once more; a longer one ends the request at once, because a run holds the
/// update lock while it waits. A missing or unusable hint is retried on the
/// same schedule as a transient failure.
fn rate_limit_plan(retry_after: Option<u64>, last_attempt: bool) -> RateLimitPlan {
    match retry_after {
        Some(secs) if secs > MAX_RETRY_AFTER_SECS => RateLimitPlan::GiveUp,
        Some(secs) => RateLimitPlan::WaitAfter(secs),
        None if last_attempt => RateLimitPlan::GiveUp,
        None => RateLimitPlan::Backoff,
    }
}

/// The error a body over [`MAX_BODY_BYTES`] ends a request with.
fn over_cap_error() -> Error {
    Error::Parse {
        what: "ocs response",
        detail: "over the 16 MiB limit".to_owned(),
    }
}

/// How reading an answer's body ended.
enum BodyError {
    /// The body ran past [`MAX_BODY_BYTES`]; deterministic, so never retried.
    OverCap,
    /// The body broke off or timed out; transient, so the caller may retry.
    Transport(reqwest::Error),
}

impl BodyError {
    fn into_error(self) -> Error {
        match self {
            Self::OverCap => over_cap_error(),
            Self::Transport(e) => e.into(),
        }
    }
}

/// A writer that takes at most [`MAX_BODY_BYTES`], and refuses a write that
/// lands past the body budget or would cross the cap.
struct BoundedBody {
    bytes: Vec<u8>,
    started: Instant,
    budget: Duration,
    /// Set when the cap refused a write: the one refusal that is not retried.
    over_cap: bool,
}

impl io::Write for BoundedBody {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + buf.len() > MAX_BODY_BYTES {
            self.over_cap = true;
            return Err(io::Error::other("answer is over the body cap"));
        }
        if self.started.elapsed() > self.budget {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "answer is past its body budget",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn catalog_url(base_url: &str, categories: &str, page_size: u32, page: u32) -> String {
    format!(
        "{base_url}/content/data?categories={categories}&page={page}&pagesize={page_size}&sort=new"
    )
}

/// Sleeps for the current backoff, then doubles it for the next attempt.
fn backoff_sleep(backoff_ms: &mut u32) {
    thread::sleep(Duration::from_millis(u64::from(*backoff_ms)));
    *backoff_ms = backoff_ms.saturating_mul(2);
}

fn parse_retry_after(response: &reqwest::blocking::Response) -> Option<u64> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::testutil::logs::{captured_levels_of, captured_logs_while, captured_warnings_for};
    use crate::testutil::{
        chunked, cut_short, delayed, dripped, ok, ok_with_header, redirect, serve, serve_counting,
        too_many_requests, with_status,
    };

    fn entry(id: u64) -> String {
        format!(
            "<content><id>{id}</id><name>Item {id}</name><version>2.0</version>\
             <typeid>705</typeid><changed>2026-10-01</changed></content>"
        )
    }

    fn ocs(total: Option<u32>, content: &str) -> String {
        let total_items = total
            .map(|items| format!("<totalitems>{items}</totalitems>"))
            .unwrap_or_default();
        format!(
            "<?xml version=\"1.0\"?>\n<ocs><meta><status>ok</status><statuscode>100</statuscode>\
             <message></message>{total_items}<itemsperpage>100</itemsperpage>\
             </meta><data>{content}</data></ocs>"
        )
    }

    /// `page` padded to exactly `bytes` UTF-8 bytes: the padding rides in an
    /// XML comment inside `<data>`, so a body of exactly the cap still parses
    /// and one past it is refused by the cap alone.
    fn padded_to(page: &str, bytes: usize) -> String {
        let closing = "</data></ocs>";
        let at = page
            .find(closing)
            .expect("the envelope closes its data element");
        let comment_len = bytes - page.len() - "<!--".len() - "-->".len();
        format!(
            "{}<!--{}-->{}",
            &page[..at],
            " ".repeat(comment_len),
            &page[at..]
        )
    }

    /// An OCS page of exactly `bytes` bytes that names the total paging needs.
    fn page_of_size(bytes: usize) -> String {
        padded_to(&ocs(Some(1), &entry(7)), bytes)
    }

    /// A valid OCS envelope whose `<statuscode>` names a rate limit.
    fn ocs_rate_limited() -> String {
        "<?xml version=\"1.0\"?>\n<ocs><meta><status>ok</status><statuscode>200</statuscode>\
         <message></message><itemsperpage>100</itemsperpage></meta><data></data></ocs>"
            .to_owned()
    }

    fn page_of(target: &str) -> usize {
        target
            .split('&')
            .find_map(|kv| kv.strip_prefix("page="))
            .and_then(|page| page.parse().ok())
            .unwrap_or(0)
    }

    /// Serves `bodies[page]` for each catalog page request, and counts them.
    fn serve_pages(bodies: Vec<String>) -> (String, Arc<AtomicUsize>) {
        let bodies = Arc::new(bodies);
        serve(move |target| ok(bodies.get(page_of(target)).cloned().unwrap_or_default()))
    }

    fn client_for(base_url: String) -> ApiClient {
        ApiClient::new(&Config::new().with_api_url(base_url)).unwrap()
    }

    /// A client whose answer bodies get `budget` before they are cut off, so a
    /// test need not wait out the production sixty seconds.
    fn client_with_body_budget(base_url: String, budget: Duration) -> ApiClient {
        ApiClient {
            body_budget: budget,
            ..client_for(base_url)
        }
    }

    /// The smallest OCS page that parses, at exactly `bytes` bytes, so a drip of
    /// it stays short.
    fn tiny_page_of(bytes: usize) -> String {
        padded_to(
            "<ocs><meta><statuscode>100</statuscode></meta>\
             <data><content><id>7</id><name>Item 7</name></content></data></ocs>",
            bytes,
        )
    }

    /// The URL [`ApiClient::fetch_all`] asks `base_url` for first, for a widget
    /// catalog.
    fn first_page_of(base_url: &str) -> String {
        format!("{base_url}/content/data?categories=705x713&page=0&pagesize=100&sort=new")
    }

    /// 16,777,216 B as a literal: a fixture built from the constant under test
    /// stays green when the cap moves.
    const BODY_CAP_BYTES: usize = 16_777_216;

    /// The gaps between consecutive request arrivals `arrivals` recorded.
    fn arrival_gaps(arrivals: &Mutex<Vec<Instant>>) -> Vec<Duration> {
        let times = arrivals.lock().unwrap();
        times
            .windows(2)
            .map(|pair| pair[1].saturating_duration_since(pair[0]))
            .collect()
    }

    /// Asserts one rate-limit schedule: three attempts, then `RateLimited`,
    /// with at least the configured 100 ms backoff and then the doubled 200 ms
    /// one between the arrivals `arrivals` recorded. A loaded host stretches
    /// either gap, so no upper bound and no comparison of the two holds.
    fn assert_configured_backoff(
        error: Option<&Error>,
        requests: &Arc<AtomicUsize>,
        arrivals: &Mutex<Vec<Instant>>,
    ) {
        let error = error.expect("a rate-limited page must stay an error");
        assert!(matches!(error, Error::RateLimited), "{error:?}");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            3,
            "the configured attempts in total"
        );
        let gaps = arrival_gaps(arrivals);
        assert_eq!(gaps.len(), 2, "three attempts make two waits");
        assert!(
            gaps[0] >= Duration::from_millis(90),
            "the first wait must be the configured one, got {:?}",
            gaps[0]
        );
        assert!(
            gaps[1] >= Duration::from_millis(190),
            "the second wait must be the doubled one, got {:?}",
            gaps[1]
        );
    }

    #[test]
    fn catalog_pages_are_deduplicated_by_content_id() {
        let (base, _requests) = serve_pages(vec![
            ocs(Some(101), &entry(1)),
            ocs(Some(101), &format!("{}{}", entry(1), entry(2))),
        ]);
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert!(catalog.answered);
    }

    #[test]
    fn catalog_page_without_totalitems_keeps_its_entries_and_fetches_no_more_pages() {
        let (base, requests) = serve_pages(vec![ocs(None, &entry(1))]);
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1]);
        assert!(catalog.answered);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "an unknown total must not drive further page requests"
        );
    }

    #[test]
    fn a_failed_first_page_leaves_the_catalog_empty_and_asks_for_no_more() {
        let (base, _requests) = serve_pages(vec![
            "<html>maintenance</html>".to_string(),
            ocs(Some(200), &entry(1)),
        ]);
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
        assert!(
            catalog.entries.is_empty(),
            "without page 0 there is no total, so page 1 must not be read"
        );
        assert!(catalog.answered, "a garbage page is still an answer");
        assert!(catalog.error.is_some());
    }

    #[test]
    fn a_bad_page_after_the_first_does_not_stop_later_pages() {
        let (base, _requests) = serve_pages(vec![
            ocs(Some(300), &entry(1)),
            "<html>maintenance</html>".to_string(),
            ocs(Some(300), &entry(3)),
        ]);
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1, 3]);
        assert!(catalog.answered);
    }

    #[test]
    fn a_body_at_the_byte_cap_is_read_whole_and_parsed() {
        let body = page_of_size(BODY_CAP_BYTES);
        let (base, requests) = serve(move |_| ok(body.clone()));

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![7], "a body of exactly the cap must still parse");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_body_far_over_the_cap_is_not_read_whole() {
        let body = page_of_size(BODY_CAP_BYTES * 4);
        let (base, requests, written) = serve_counting(move |_| ok(body.clone()));

        let details = client_for(base).fetch_details(&[42]);

        let error = match &details[0].result {
            Err(error) => error,
            Ok(entry) => panic!("an over-cap entry answer must stay an error: {entry:?}"),
        };
        assert_eq!(
            error.to_string(),
            "failed to parse ocs response: over the 16 MiB limit"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // A whole-body reader would have the server write all four caps before
        // the length check refused; the bounded reader stops near the first.
        // One chunk and the socket buffers are as far as the count can run
        // past what the client read.
        let written = written.load(Ordering::SeqCst);
        assert!(
            written <= BODY_CAP_BYTES + 40 * 1024 * 1024,
            "the client must stop reading near the cap, but the server wrote {written} B of {}",
            BODY_CAP_BYTES * 4
        );
    }

    #[test]
    fn a_chunked_body_over_the_byte_cap_fails_with_the_16_mib_limit_text_once() {
        let body = page_of_size(BODY_CAP_BYTES + 1);
        let (base, requests) = serve(move |_| chunked(body.clone()));

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            assert_eq!(catalog.entries.len(), 0);
            assert!(
                catalog.answered,
                "a received answer is an answer, even one over the cap"
            );
            let error = catalog.error.expect("an over-cap page must stay an error");
            assert_eq!(
                error.to_string(),
                "failed to parse ocs response: over the 16 MiB limit"
            );
        });

        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "an over-cap body is deterministic and must not be requested again"
        );
        let warnings = captured_warnings_for("api");
        let expected = "catalog page 0 is unavailable: \
                        failed to parse ocs response: over the 16 MiB limit";
        assert_eq!(
            warnings
                .iter()
                .filter(|line| line.as_str() == expected)
                .count(),
            1,
            "{lines:?}"
        );
    }

    #[test]
    fn the_request_after_a_retry_after_wait_is_bounded_too() {
        let body = page_of_size(BODY_CAP_BYTES + 1);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                too_many_requests(Some("0"))
            } else {
                ok(body.clone())
            }
        });

        let details = client_for(base).fetch_details(&[42]);

        let error = match &details[0].result {
            Err(error) => error,
            Ok(entry) => panic!("the retried over-cap answer must stay an error: {entry:?}"),
        };
        assert_eq!(
            error.to_string(),
            "failed to parse ocs response: over the 16 MiB limit"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "one rate-limited request and one bounded retry"
        );
    }

    #[test]
    fn an_entry_answer_over_the_byte_cap_fails_with_the_16_mib_limit_text() {
        let body = page_of_size(BODY_CAP_BYTES + 1);
        let (base, requests) = serve(move |_| ok(body.clone()));

        let details = client_for(base).fetch_details(&[42]);

        assert!(details[0].answered);
        let error = match &details[0].result {
            Err(error) => error,
            Ok(entry) => panic!("an over-cap entry answer must stay an error: {entry:?}"),
        };
        assert_eq!(
            error.to_string(),
            "failed to parse ocs response: over the 16 MiB limit"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_later_page_over_the_byte_cap_is_skipped_with_the_16_mib_limit_text() {
        let body = page_of_size(BODY_CAP_BYTES + 1);
        let (base, requests) = serve(move |target| {
            if page_of(target) == 0 {
                ok(ocs(Some(200), &entry(1)))
            } else {
                chunked(body.clone())
            }
        });

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
            assert_eq!(
                ids,
                vec![1],
                "a skipped later page keeps the pages before it"
            );
        });

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let warnings = captured_warnings_for("api");
        let expected = "catalog page 1 is unavailable: \
                        failed to parse ocs response: over the 16 MiB limit";
        assert_eq!(
            warnings
                .iter()
                .filter(|line| line.as_str() == expected)
                .count(),
            1,
            "{lines:?}"
        );
    }

    /// A body that keeps arriving for far longer than the body budget is cut
    /// off on a catalog page, retried like any body failure, and fails after
    /// the configured attempts. One whole body would take about thirty seconds.
    #[test]
    fn a_body_sent_a_byte_at_a_time_is_cut_off_on_a_catalog_page() {
        let body = tiny_page_of(300);
        let (base, requests) = serve(move |_| dripped(body.clone(), Duration::from_millis(100)));
        let url = first_page_of(&base);

        let started = Instant::now();
        let lines = captured_logs_while(|| {
            let catalog = client_with_body_budget(base, Duration::from_millis(300))
                .fetch_all(&[ComponentType::PlasmaWidget]);
            assert!(catalog.entries.is_empty(), "a cut-off page keeps no entry");
            let error = catalog.error.expect("a cut-off page must stay an error");
            assert_eq!(
                error.to_string(),
                format!("network request failed (error decoding response body): {url}")
            );
        });
        let elapsed = started.elapsed();

        assert_eq!(
            requests.load(Ordering::SeqCst),
            3,
            "a cut-off body is retried like any body failure"
        );
        assert!(
            elapsed >= Duration::from_millis(900),
            "no attempt may be cut before its body budget: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "a whole body would take about thirty seconds: {elapsed:?}"
        );
        let attempt = format!(
            "api: response body failed (attempt 1 of 3): \
             error decoding response body for url ({url})"
        );
        assert!(lines.contains(&attempt), "{lines:?}");
        let warnings = captured_warnings_for("api");
        let expected =
            format!("catalog page 0 is unavailable (error decoding response body): {url}");
        assert_eq!(
            warnings.iter().filter(|line| **line == expected).count(),
            1,
            "{warnings:?}"
        );
    }

    /// The same drip on a per-id entry answer: cut off, retried, then the error
    /// a body failure ends with.
    #[test]
    fn a_body_sent_a_byte_at_a_time_is_cut_off_on_an_entry() {
        let body = tiny_page_of(300);
        let (base, requests) = serve(move |_| dripped(body.clone(), Duration::from_millis(100)));
        let url = format!("{base}/content/data/42");

        let started = Instant::now();
        let details =
            client_with_body_budget(base, Duration::from_millis(300)).fetch_details(&[42]);
        let elapsed = started.elapsed();

        assert!(details[0].answered, "a cut-off answer still arrived");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            3,
            "a cut-off body is retried like any body failure"
        );
        assert!(
            elapsed >= Duration::from_millis(900),
            "no attempt may be cut before its body budget: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "a whole body would take about thirty seconds: {elapsed:?}"
        );
        let error = match &details[0].result {
            Err(error) => error,
            Ok(entry) => panic!("a cut-off body must stay an error: {entry:?}"),
        };
        assert_eq!(
            error.to_string(),
            format!("network request failed (error decoding response body): {url}")
        );
    }

    /// The request sent after a `Retry-After` wait is bounded the same way.
    #[test]
    fn the_request_after_a_retry_after_wait_is_cut_off_too() {
        let body = tiny_page_of(300);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                too_many_requests(Some("0"))
            } else {
                dripped(body.clone(), Duration::from_millis(100))
            }
        });
        let url = format!("{base}/content/data/42");

        let started = Instant::now();
        let details =
            client_with_body_budget(base, Duration::from_millis(300)).fetch_details(&[42]);
        let elapsed = started.elapsed();

        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "one rate-limited request and one cut-off retry"
        );
        assert!(
            elapsed >= Duration::from_millis(300),
            "the retried body gets its full budget: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "a whole body would take about thirty seconds: {elapsed:?}"
        );
        let error = match &details[0].result {
            Err(error) => error,
            Ok(entry) => panic!("a cut-off body must stay an error: {entry:?}"),
        };
        assert_eq!(
            error.to_string(),
            format!("network request failed (error decoding response body): {url}")
        );
    }

    /// A body that ends inside the budget is read whole, even when its bytes
    /// take over a second to arrive: the production budget still takes it.
    #[test]
    fn a_slow_body_that_ends_inside_the_budget_is_read_whole() {
        let body = tiny_page_of(125);
        let (base, requests) = serve(move |_| dripped(body.clone(), Duration::from_millis(10)));

        let started = Instant::now();
        let details = client_for(base).fetch_details(&[42]);
        let elapsed = started.elapsed();

        let entry = details[0]
            .result
            .as_ref()
            .expect("a body inside the budget must be read whole");
        assert_eq!(entry.id, 7);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "a body inside the budget takes one request"
        );
        assert!(
            elapsed >= Duration::from_secs(1),
            "the fixture must arrive as a drip, not in one write: {elapsed:?}"
        );
    }

    /// The tests above shorten the budget; a run gets the one `new` sets.
    #[test]
    fn a_new_client_gives_a_body_sixty_seconds() {
        assert_eq!(
            client_for(String::new()).body_budget,
            Duration::from_secs(60)
        );
    }

    /// The headers and the body each have their own time: headers that took
    /// longer than the whole body budget leave the body its full budget.
    #[test]
    fn a_slow_header_phase_does_not_eat_the_body_budget() {
        let body = tiny_page_of(125);
        let (base, requests) =
            serve(move |_| delayed(ok(body.clone()), Duration::from_millis(3_100)));

        let started = Instant::now();
        let details = client_with_body_budget(base, Duration::from_secs(3)).fetch_details(&[42]);
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(3_100),
            "the header phase must actually be slow: {elapsed:?}"
        );
        let entry = details[0]
            .result
            .as_ref()
            .expect("a body inside its own budget must be read whole");
        assert_eq!(entry.id, 7);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "the answer must be read in one request"
        );
    }

    #[test]
    fn a_429_with_a_retry_after_over_the_bound_gives_up_at_once() {
        let (base, requests) = serve(|_| too_many_requests(Some("61")));

        let started = Instant::now();
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let error = catalog
            .error
            .expect("a rate-limited page must stay an error");
        assert!(matches!(error, Error::RateLimited), "{error:?}");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "no wait and no further request"
        );
        // The budget catches a wait of the hint's own length; a shorter added
        // pause is not caught, because the crate has no sleep seam.
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a hint over the bound must not be waited out"
        );
    }

    #[test]
    fn an_ocs_rate_limit_with_a_retry_after_over_the_bound_gives_up_at_once() {
        let (base, requests) = serve(|_| ok_with_header(ocs_rate_limited(), "Retry-After", "61"));

        let started = Instant::now();
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let error = catalog
            .error
            .expect("a rate-limited page must stay an error");
        assert!(matches!(error, Error::RateLimited), "{error:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // The budget catches a wait of the hint's own length; a shorter added
        // pause is not caught, because the crate has no sleep seam.
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_429_with_a_short_retry_after_is_waited_out_and_asked_once_more() {
        let page = ocs(Some(1), &entry(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                too_many_requests(Some("1"))
            } else {
                ok(page.clone())
            }
        });

        let started = Instant::now();
        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1]);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(
            started.elapsed() >= Duration::from_secs(1),
            "the hint's wait must be waited out"
        );
    }

    #[test]
    fn an_ocs_rate_limit_with_a_zero_retry_after_is_asked_once_more() {
        let page = ocs(Some(1), &entry(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                ok_with_header(ocs_rate_limited(), "Retry-After", "0")
            } else {
                ok(page.clone())
            }
        });

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1]);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_retry_after_of_sixty_is_waited_and_sixty_one_ends_the_request_at_once() {
        assert_eq!(rate_limit_plan(Some(0), false), RateLimitPlan::WaitAfter(0));
        assert_eq!(
            rate_limit_plan(Some(60), false),
            RateLimitPlan::WaitAfter(60)
        );
        assert_eq!(
            rate_limit_plan(Some(60), true),
            RateLimitPlan::WaitAfter(60)
        );
        assert_eq!(rate_limit_plan(Some(61), false), RateLimitPlan::GiveUp);
        assert_eq!(rate_limit_plan(Some(61), true), RateLimitPlan::GiveUp);
        assert_eq!(
            rate_limit_plan(Some(u64::MAX), false),
            RateLimitPlan::GiveUp
        );
        assert_eq!(rate_limit_plan(None, false), RateLimitPlan::Backoff);
        assert_eq!(rate_limit_plan(None, true), RateLimitPlan::GiveUp);
    }

    #[test]
    fn a_429_without_a_retry_after_takes_the_configured_attempts_and_backoff() {
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&arrivals);
        let (base, requests) = serve(move |_| {
            seen.lock().unwrap().push(Instant::now());
            too_many_requests(None)
        });

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        assert_configured_backoff(catalog.error.as_ref(), &requests, &arrivals);
    }

    #[test]
    fn an_ocs_rate_limit_without_a_retry_after_takes_the_same_attempts_and_backoff() {
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&arrivals);
        let (base, requests) = serve(move |_| {
            seen.lock().unwrap().push(Instant::now());
            ok(ocs_rate_limited())
        });

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        assert_configured_backoff(catalog.error.as_ref(), &requests, &arrivals);
    }

    #[test]
    fn a_429_without_a_retry_after_that_clears_later_yields_that_answer() {
        let page = ocs(Some(1), &entry(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                too_many_requests(None)
            } else {
                ok(page.clone())
            }
        });

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1]);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_http_date_retry_after_is_unusable_and_takes_the_attempt_schedule() {
        let (base, requests) = serve(|_| too_many_requests(Some("Wed, 21 Oct 2015 07:28:00 GMT")));

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let error = catalog
            .error
            .expect("a rate-limited page must stay an error");
        assert!(matches!(error, Error::RateLimited), "{error:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_retry_after_too_large_for_an_integer_is_unusable_and_takes_the_schedule() {
        let (base, requests) = serve(|_| too_many_requests(Some("18446744073709551616")));

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        let error = catalog
            .error
            .expect("a rate-limited page must stay an error");
        assert!(matches!(error, Error::RateLimited), "{error:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_failed_send_that_a_later_attempt_covers_logs_at_info_only() {
        let page = ocs(Some(1), &entry(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                redirect("http://127.0.0.1:0/ocs/v1")
            } else {
                ok(page.clone())
            }
        });

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
            assert_eq!(ids, vec![1]);
        });

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("request failed (attempt 1 of 3)")),
            "{lines:?}"
        );
        let levels = captured_levels_of("request failed (attempt");
        assert!(
            levels.iter().all(|level| *level == log::Level::Info),
            "a covered attempt logs at info: {levels:?}"
        );
    }

    #[test]
    fn a_transient_status_that_a_later_attempt_covers_logs_at_info_only() {
        let page = ocs(Some(1), &entry(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                with_status(507)
            } else {
                ok(page.clone())
            }
        });

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
            assert_eq!(ids, vec![1]);
        });

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(
            lines
                .iter()
                .any(|line| line
                    .contains("store returned 507 Insufficient Storage (attempt 1 of 3)")),
            "{lines:?}"
        );
        let levels = captured_levels_of("store returned 507 Insufficient Storage (attempt");
        assert!(
            levels.iter().all(|level| *level == log::Level::Info),
            "a covered attempt logs at info: {levels:?}"
        );
    }

    #[test]
    fn a_failed_body_read_that_a_later_attempt_covers_logs_at_info_only() {
        let page = ocs(Some(1), &entry(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (base, requests) = serve(move |_| {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                cut_short(page.clone())
            } else {
                ok(page.clone())
            }
        });

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            let ids: Vec<u64> = catalog.entries.iter().map(|item| item.id).collect();
            assert_eq!(ids, vec![1]);
        });

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("response body failed (attempt 1 of 3)")),
            "{lines:?}"
        );
        let levels = captured_levels_of("response body failed (attempt");
        assert!(
            levels.iter().all(|level| *level == log::Level::Info),
            "a covered attempt logs at info: {levels:?}"
        );
    }

    #[test]
    fn a_request_that_fails_for_good_reaches_the_caller_warning_once() {
        let (base, requests) = serve(|_| with_status(508));

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            assert!(matches!(catalog.error, Some(Error::Api { status: 508 })));
        });

        assert_eq!(requests.load(Ordering::SeqCst), 3);
        for attempt in 1..=2 {
            let expected =
                format!("api: store returned 508 Loop Detected (attempt {attempt} of 3)");
            assert!(
                lines.iter().any(|line| line == &expected),
                "a retried attempt keeps its words at info: {expected}\n{lines:?}"
            );
        }
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("store returned 508 Loop Detected (attempt 3 of 3)")),
            "the last failure reaches the user once, through the caller: {lines:?}"
        );
        let warnings = captured_warnings_for("api");
        let expected = "catalog page 0 is unavailable: kde store returned error status 508";
        assert_eq!(
            warnings
                .iter()
                .filter(|line| line.as_str() == expected)
                .count(),
            1,
            "{warnings:?}"
        );
    }

    #[test]
    fn an_empty_body_is_a_parse_error_after_the_configured_attempts() {
        let (base, requests) = serve(|_| ok(""));

        let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);

        assert_eq!(catalog.entries.len(), 0);
        assert!(catalog.answered);
        assert!(matches!(catalog.error, Some(Error::Parse { .. })));
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_send_failure_that_never_clears_logs_no_attempt_line_for_the_last_try() {
        let (base, requests) = serve(|_| redirect("http://127.0.0.1:0/ocs/v1"));
        let url = first_page_of(&base);
        let attempt =
            format!("api: request failed (attempt 2 of 3): error sending request for url ({url})");
        let warning = format!("api: catalog page 0 is unavailable (error sending request): {url}");

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            let error = catalog.error.expect("a page never sent must stay an error");
            assert!(matches!(error, Error::Network(_)), "{error:?}");
            assert_eq!(
                error.to_string(),
                format!("network request failed (error sending request): {url}")
            );
        });

        assert_eq!(requests.load(Ordering::SeqCst), 3);
        assert_eq!(
            lines.iter().filter(|line| **line == warning).count(),
            1,
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("request failed (attempt 1 of 3)"))
        );
        assert!(lines.contains(&attempt), "{lines:?}");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("request failed (attempt 3 of 3)")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_body_failure_that_never_clears_logs_no_attempt_line_for_the_last_try() {
        let page = ocs(Some(1), &entry(1));
        let (base, requests) = serve(move |_| cut_short(page.clone()));
        let url = first_page_of(&base);
        let attempt = format!(
            "api: response body failed (attempt 2 of 3): \
             error decoding response body for url ({url})"
        );
        let warning =
            format!("api: catalog page 0 is unavailable (error decoding response body): {url}");

        let lines = captured_logs_while(|| {
            let catalog = client_for(base).fetch_all(&[ComponentType::PlasmaWidget]);
            let error = catalog.error.expect("a broken-off page must stay an error");
            assert!(matches!(error, Error::Network(_)), "{error:?}");
            assert_eq!(
                error.to_string(),
                format!("network request failed (error decoding response body): {url}")
            );
        });

        assert_eq!(requests.load(Ordering::SeqCst), 3);
        assert_eq!(
            lines.iter().filter(|line| **line == warning).count(),
            1,
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("response body failed (attempt 1 of 3)"))
        );
        assert!(lines.contains(&attempt), "{lines:?}");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("response body failed (attempt 3 of 3)")),
            "{lines:?}"
        );
    }

    #[test]
    fn the_rate_limited_error_keeps_its_text() {
        assert_eq!(
            Error::RateLimited.to_string(),
            "api rate limited, retry after backoff"
        );
    }
}
