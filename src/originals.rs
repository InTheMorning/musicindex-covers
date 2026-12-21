use std::{
    collections::HashSet,
    fs, io,
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime},
};

use musicindex_fetch_guard::{GuardError, GuardedFetch, HopRequest};
use tokio::runtime::{Builder, Runtime};
use url::Url;

use crate::{CoverKeys, OriginalOutcome, Originals, Validators};

const MAX_REDIRECTS: usize = 3;
const HOP_TIMEOUT: Duration = Duration::from_secs(10);
const CHAIN_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY_BYTES: usize = 115 * 1024 * 1024;
const REDIRECT_PAUSE: Duration = Duration::from_millis(500);

/// Gives the User-Agent text for cover runner requests.
pub fn cover_user_agent(contact_url: &str) -> String {
    format!(
        "musicindex-covers/{} (+{contact_url})",
        env!("CARGO_PKG_VERSION")
    )
}

/// Gives cover keys from musicindex-lib.
#[derive(Clone, Copy, Debug, Default)]
pub struct LibCoverKeys;

impl CoverKeys for LibCoverKeys {
    fn key(&self, cover_url: &str) -> String {
        musicindex_feed::cover_key(cover_url)
    }
}

/// Downloads originals through the shared fetch guard.
#[derive(Debug)]
pub struct GuardedOriginals {
    guard: GuardedFetch,
    runtime: Runtime,
}

impl GuardedOriginals {
    /// Starts a runtime for blocking downloads.
    ///
    /// # Errors
    /// Returns an error if the runtime cannot start.
    pub fn new(user_agent: &str) -> io::Result<Self> {
        Self::with_guard(GuardedFetch::new(user_agent))
    }

    /// Uses the specified guard with the cover download limits.
    ///
    /// # Errors
    /// Returns an error if the runtime cannot start.
    pub fn with_guard(guard: GuardedFetch) -> io::Result<Self> {
        Ok(Self {
            guard: guard
                .with_timeouts(HOP_TIMEOUT, CHAIN_TIMEOUT)
                .with_max_body_bytes(MAX_BODY_BYTES),
            runtime: Builder::new_current_thread().enable_all().build()?,
        })
    }
}

impl Originals for GuardedOriginals {
    fn download(
        &mut self,
        url: &str,
        validators: Option<&Validators>,
        target: &Path,
        stopped_hosts: &HashSet<String>,
    ) -> OriginalOutcome {
        let deadline = Instant::now() + CHAIN_TIMEOUT;
        let mut current = match Url::parse(url) {
            Ok(url) => url,
            Err(error) => {
                return OriginalOutcome::Failed(format!("The original URL is invalid. {error}"));
            }
        };
        let mut current_text = url.to_owned();
        let mut redirects = 0;
        loop {
            let matching = validators.filter(|values| values.url.as_deref() == Some(&current_text));
            let request = HopRequest {
                if_none_match: matching.and_then(|values| values.etag.clone()),
                if_modified_since: matching.and_then(|values| values.last_modified.clone()),
                timeout: Some(deadline.saturating_duration_since(Instant::now())),
            };
            let hop = match self.runtime.block_on(self.guard.hop(&current, &request)) {
                Ok(hop) => hop,
                Err(error) => return OriginalOutcome::Failed(error.to_string()),
            };
            match hop.status {
                304 => return OriginalOutcome::NotModified,
                200..=299 => {
                    if let Err(error) = fs::write(target, &hop.body) {
                        return OriginalOutcome::Failed(format!(
                            "The runner could not write the original to {}. {error}",
                            target.display()
                        ));
                    }
                    return OriginalOutcome::Body {
                        validator_url: (hop.etag.is_some() || hop.last_modified.is_some())
                            .then_some(current_text),
                        etag: hop.etag,
                        last_modified: hop.last_modified,
                    };
                }
                300..=399 => {
                    if redirects == MAX_REDIRECTS {
                        return OriginalOutcome::Failed(
                            GuardError::TooManyRedirects(MAX_REDIRECTS).to_string(),
                        );
                    }
                    let Some(location) = hop.location else {
                        return OriginalOutcome::Failed(
                            "The redirect response has no Location header.".into(),
                        );
                    };
                    // The run stopped this host after a 429 or a 503. The cover is due again in the next
                    // run, so the result is not a failure (R-COVER-5 item 3).
                    if let Some(host) = location.host_str().map(str::to_ascii_lowercase)
                        && stopped_hosts.contains(&host)
                    {
                        return OriginalOutcome::Throttled {
                            host,
                            retry_after: None,
                        };
                    }
                    if deadline.saturating_duration_since(Instant::now()) <= REDIRECT_PAUSE {
                        return OriginalOutcome::Failed(GuardError::Timeout.to_string());
                    }
                    thread::sleep(REDIRECT_PAUSE);
                    current_text = location.as_str().to_owned();
                    current = location;
                    redirects += 1;
                }
                429 | 503 => {
                    return OriginalOutcome::Throttled {
                        host: hop.url.host_str().unwrap_or_default().to_ascii_lowercase(),
                        retry_after: hop.retry_after.as_deref().and_then(retry_after),
                    };
                }
                status => return OriginalOutcome::Failed(GuardError::Status(status).to_string()),
            }
        }
    }
}

fn retry_after(value: &str) -> Option<Duration> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}
