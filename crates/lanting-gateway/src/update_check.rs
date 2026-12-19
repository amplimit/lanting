//! The gateway's look for a newer release (issues #236, #501): once a day
//! unless `update_check = false`, and whenever the dashboard's operator asks.
//! What it found is shown beside the gateway's version in the dashboard and
//! on its update page, and is the only release the dashboard may install.

use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use serde::Serialize;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How often the gateway looks.
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How long after starting it first looks.
const FIRST_AFTER: Duration = Duration::from_secs(60);

/// How long a look may take.
const WITHIN: Duration = Duration::from_secs(15);

/// How soon after the last look one asked for is answered with what that
/// found: GitHub answers 60 calls an hour from an address that does not
/// sign in, and a page reloaded or a button pressed again needs no more.
pub const ASKED_EVERY: Duration = Duration::from_secs(120);

/// The most of a release's notes kept, in bytes.
const NOTES_MAX: usize = 64 * 1024;

/// The latest release, as GitHub describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Latest {
    pub tag: String,
    /// Its notes, as written on GitHub (Markdown).
    pub notes: String,
    /// Its page on GitHub.
    pub url: Option<String>,
    pub published_at: Option<String>,
}

/// What the last look found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Looked {
    /// The latest release found, kept when a later look fails.
    pub latest: Option<Latest>,
    /// When the gateway last looked, RFC 3339.
    pub checked_at: Option<String>,
    /// Why the last look failed.
    pub error: Option<String>,
}

#[derive(Debug, Default)]
struct Kept {
    looked: Looked,
    at: Option<Instant>,
}

/// The looks for a newer release, and what they found.
#[derive(Debug)]
pub struct Checks {
    kept: RwLock<Kept>,
    /// One look at a time: a second asked for meanwhile gets the first's.
    looking: tokio::sync::Mutex<()>,
    /// Where the latest release is asked for.
    api: String,
}

impl Default for Checks {
    fn default() -> Self {
        Self::new()
    }
}

impl Checks {
    #[must_use]
    pub fn new() -> Self {
        Self::at(latest_api())
    }

    /// Looks that ask `api` for the latest release.
    #[must_use]
    pub fn at(api: String) -> Self {
        Self {
            kept: RwLock::default(),
            looking: tokio::sync::Mutex::new(()),
            api,
        }
    }

    /// What the last look found.
    #[must_use]
    pub fn looked(&self) -> Looked {
        self.kept
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .looked
            .clone()
    }

    /// The newer release the gateway knows of, as its tag.
    #[must_use]
    pub fn newer(&self) -> Option<String> {
        self.looked()
            .latest
            .map(|latest| latest.tag)
            .filter(|tag| lanting_core::release::newer(tag, env!("CARGO_PKG_VERSION")))
    }

    /// Whether the last look was less than [`ASKED_EVERY`] ago.
    #[must_use]
    pub fn fresh(&self) -> bool {
        self.kept
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .at
            .is_some_and(|at| at.elapsed() < ASKED_EVERY)
    }

    /// Look for the latest release now. One `asked` for from the dashboard
    /// soon after the last is not made: `true` says what was found then is
    /// what there is.
    pub async fn check_now(&self, http: &reqwest::Client, asked: bool) -> bool {
        self.check_with(asked, || latest(http, &self.api)).await
    }

    /// [`Self::check_now`], asking `fetch`.
    async fn check_with<F, Fut>(&self, asked: bool, fetch: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<Latest>>,
    {
        let _one = self.looking.lock().await;
        if asked && self.fresh() {
            return true;
        }
        let found = fetch().await;
        self.note(found);
        false
    }

    /// Note what a look found.
    pub(crate) fn note(&self, found: anyhow::Result<Latest>) {
        let mut kept = self.kept.write().unwrap_or_else(PoisonError::into_inner);
        match found {
            Ok(latest) => {
                let newer = lanting_core::release::newer(&latest.tag, env!("CARGO_PKG_VERSION"));
                let known = kept.looked.latest.as_ref().map(|l| l.tag.as_str());
                if newer && known != Some(latest.tag.as_str()) {
                    info!(
                        release = %latest.tag,
                        "a newer Lanting release is out: `lanting update` installs it"
                    );
                }
                kept.looked.latest = Some(latest);
                kept.looked.error = None;
            }
            // What was found before stays: the release is no less out.
            Err(e) => kept.looked.error = Some(format!("{e:#}")),
        }
        kept.at = Some(Instant::now());
        kept.looked.checked_at = Some(chrono::Utc::now().to_rfc3339());
    }
}

/// Where the latest release is asked for: GitHub, or in a build with the
/// `e2e` feature (the end-to-end tests') the server at
/// `LANTING_TEST_RELEASES`, which answers as GitHub's API would.
fn latest_api() -> String {
    match test_releases() {
        Some(base) => format!(
            "{}/repos/amplimit/lanting/releases/latest",
            base.trim_end_matches('/')
        ),
        None => lanting_core::release::LATEST_RELEASE_API.to_string(),
    }
}

#[cfg(feature = "e2e")]
fn test_releases() -> Option<String> {
    std::env::var("LANTING_TEST_RELEASES")
        .ok()
        .filter(|base| !base.is_empty())
}

/// Without the `e2e` feature, releases are looked for on GitHub only.
#[cfg(not(feature = "e2e"))]
fn test_releases() -> Option<String> {
    None
}

/// `text` cut to at most `max` bytes, on a character's boundary.
fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// The latest release, from `api`.
async fn latest(http: &reqwest::Client, api: &str) -> anyhow::Result<Latest> {
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        html_url: Option<String>,
        #[serde(default)]
        published_at: Option<String>,
    }
    let response = http
        .get(api)
        .header(reqwest::header::USER_AGENT, "lanting-gateway")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(WITHIN)
        .send()
        .await?;
    // The gateway's client follows no redirect: a moved repository answers
    // 3xx, said like any other failure.
    if !response.status().is_success() {
        anyhow::bail!("GitHub answered {}", response.status());
    }
    let release: Release = response.json().await?;
    Ok(Latest {
        tag: release.tag_name,
        notes: cut(release.body.unwrap_or_default(), NOTES_MAX),
        // The page links to it: only a page of the repository's releases.
        url: release
            .html_url
            .filter(|url| url.starts_with("https://github.com/amplimit/lanting/releases/")),
        published_at: release.published_at,
    })
}

/// Look for a newer release a minute from now, then every day.
pub fn spawn(checks: Arc<Checks>, http: reqwest::Client) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_AFTER).await;
        let mut failed_before = false;
        loop {
            checks.check_now(&http, false).await;
            match checks.looked().error {
                None => failed_before = false,
                // Said once while it keeps failing, then quietly.
                Some(e) if !failed_before => {
                    warn!(error = %e, "could not look for a newer release");
                    failed_before = true;
                }
                Some(e) => debug!(error = %e, "could not look for a newer release"),
            }
            tokio::time::sleep(EVERY).await;
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn release(tag: &str, notes: &str) -> Latest {
        Latest {
            tag: tag.into(),
            notes: notes.into(),
            url: Some(format!(
                "https://github.com/amplimit/lanting/releases/tag/{tag}"
            )),
            published_at: Some("2026-12-19T10:00:00Z".into()),
        }
    }

    #[test]
    fn only_a_newer_release_is_newer() {
        let checks = Checks::at(String::new());
        checks.note(Ok(release("v0.0.1", "")));
        assert_eq!(checks.newer(), None);
        checks.note(Ok(release("v999.0.0", "")));
        assert_eq!(checks.newer().as_deref(), Some("v999.0.0"));
        checks.note(Ok(release(&format!("v{}", env!("CARGO_PKG_VERSION")), "")));
        assert_eq!(checks.newer(), None, "once on it, nothing to say");
        assert_eq!(
            checks.looked().latest.unwrap().tag,
            format!("v{}", env!("CARGO_PKG_VERSION")),
            "the latest is kept all the same"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_look_asked_for_soon_after_another_is_answered_with_it() {
        let checks = Checks::at(String::new());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetch = |found: anyhow::Result<Latest>| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move { found }
        };
        assert!(checks.looked().checked_at.is_none());
        assert!(!checks.fresh());

        let cached = checks
            .check_with(true, || fetch(Ok(release("v999.0.0", "Fixes."))))
            .await;
        assert!(!cached, "nothing to answer with yet");
        let looked = checks.looked();
        assert!(looked.checked_at.is_some());
        assert_eq!(looked.latest.as_ref().unwrap().notes, "Fixes.");

        tokio::time::advance(ASKED_EVERY - Duration::from_secs(1)).await;
        let cached = checks
            .check_with(true, || fetch(Ok(release("v999.0.1", ""))))
            .await;
        assert!(cached, "answered with the last look");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(checks.newer().as_deref(), Some("v999.0.0"));

        // The daily look is not held back.
        let cached = checks
            .check_with(false, || fetch(Err(anyhow::anyhow!("GitHub answered 403"))))
            .await;
        assert!(!cached);
        let looked = checks.looked();
        assert_eq!(looked.error.as_deref(), Some("GitHub answered 403"));
        let kept = looked.latest.expect("what was found stays");
        assert_eq!(kept.tag, "v999.0.0");
        assert_eq!(kept.notes, "Fixes.", "with its notes");
        assert_eq!(checks.newer().as_deref(), Some("v999.0.0"));

        tokio::time::advance(ASKED_EVERY).await;
        let cached = checks
            .check_with(true, || fetch(Ok(release("v999.0.1", "More."))))
            .await;
        assert!(!cached, "two minutes on, looked for again");
        let looked = checks.looked();
        assert_eq!(looked.error, None);
        assert_eq!(looked.latest.unwrap().notes, "More.");
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    #[test]
    fn long_notes_are_cut_between_characters() {
        assert_eq!(cut("abc".into(), 5), "abc");
        assert_eq!(cut("abcdef".into(), 3), "abc");
        assert_eq!(cut("兰亭".into(), 4), "兰", "not inside 亭");
    }

    #[test]
    fn releases_are_looked_for_on_github_unless_a_test_says() {
        if std::env::var_os("LANTING_TEST_RELEASES").is_none() {
            assert_eq!(latest_api(), lanting_core::release::LATEST_RELEASE_API);
        }
    }
}
