//! The gateway's look for a newer release (issues #236, #501): once a day
//! unless `update_check = false`, and whenever the dashboard's operator asks.
//! What it found is shown beside the gateway's version in the dashboard and
//! on its update page, and is the only release the dashboard may install.
//!
//! The daily look, and one asked for while the gateway looks daily, asks too
//! for the latest release of each pack installed from one (issue #520),
//! which the packs page shows with the command that updates it on the host:
//! the dashboard never installs a pack.

use std::collections::BTreeMap;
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
    /// The latest release of each repository installed packs came from,
    /// by its tag: what the last look that reached it found.
    packs: RwLock<BTreeMap<String, String>>,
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
            packs: RwLock::default(),
        }
    }

    /// The newer release of a pack at `version` from the releases of
    /// `repository` (`owner/name`) that the last look found, as its tag.
    #[must_use]
    pub fn pack_newer(&self, repository: &str, version: &str) -> Option<String> {
        self.packs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repository)
            .filter(|tag| lanting_core::release::newer(tag, version))
            .cloned()
    }

    /// Look for the latest release of each pack of `installed` that came
    /// from one.
    pub async fn check_packs(&self, http: &reqwest::Client, installed: &crate::packs::Installed) {
        self.check_packs_with(installed, move |repository| async move {
            latest(http, &pack_api(&repository))
                .await
                .map(|found| found.tag)
        })
        .await;
    }

    /// [`Self::check_packs`], asking `fetch` for each repository's latest
    /// tag. A repository whose look fails keeps what was found before; one
    /// no installed pack comes from any more is forgotten.
    async fn check_packs_with<F, Fut>(&self, installed: &crate::packs::Installed, fetch: F)
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = anyhow::Result<String>>,
    {
        let repositories: std::collections::BTreeSet<String> = installed
            .values()
            .filter_map(|record| match &record.source {
                lanting_core::pack::PackSource::Release { repository, .. } => {
                    Some(repository.clone())
                }
                lanting_core::pack::PackSource::File { .. } => None,
            })
            .filter(|repository| repository_name(repository))
            .collect();
        let mut found = BTreeMap::new();
        for repository in &repositories {
            match fetch(repository.clone()).await {
                Ok(tag) => {
                    found.insert(repository.clone(), tag);
                }
                Err(e) => {
                    debug!(%repository, error = %e, "could not look for a pack's newer release");
                }
            }
        }
        let mut packs = self.packs.write().unwrap_or_else(PoisonError::into_inner);
        packs.retain(|repository, _| repositories.contains(repository));
        packs.extend(found);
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

    /// Look for the latest release now ([`Self::check_now`]), and, when that
    /// look is made rather than answered with the last, for the newer
    /// releases of those of `packs` that came from one
    /// ([`Self::check_packs`]): `None` where the gateway does not look
    /// (`update_check = false`). What a look that fails found before stays.
    pub async fn check_now_with_packs(
        &self,
        http: &reqwest::Client,
        asked: bool,
        packs: Option<&crate::packs::Installed>,
    ) -> bool {
        self.check_with_packs(
            asked,
            packs,
            || latest(http, &self.api),
            move |repository| async move {
                latest(http, &pack_api(&repository))
                    .await
                    .map(|found| found.tag)
            },
        )
        .await
    }

    /// [`Self::check_now_with_packs`], asking `fetch` for the latest release
    /// and `fetch_pack` for each pack repository's latest tag.
    async fn check_with_packs<F, Fut, P, PFut>(
        &self,
        asked: bool,
        packs: Option<&crate::packs::Installed>,
        fetch: F,
        fetch_pack: P,
    ) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<Latest>>,
        P: Fn(String) -> PFut,
        PFut: Future<Output = anyhow::Result<String>>,
    {
        let cached = self.check_with(asked, fetch).await;
        if let Some(packs) = packs.filter(|_| !cached) {
            self.check_packs_with(packs, fetch_pack).await;
        }
        cached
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

#[cfg(test)]
impl Checks {
    /// [`Self::check_packs`], every repository's latest release `tag`.
    pub(crate) async fn check_packs_with_found(
        &self,
        installed: &crate::packs::Installed,
        tag: &str,
    ) {
        self.check_packs_with(installed, move |_| async move { Ok(tag.to_string()) })
            .await;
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

/// Whether `repository` is `owner/name` of the letters, digits, `-`, `_`
/// and `.` GitHub allows, and so safe in the address asked.
fn repository_name(repository: &str) -> bool {
    let mut parts = repository.split('/');
    let part = |p: Option<&str>| {
        p.is_some_and(|p| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
    };
    part(parts.next()) && part(parts.next()) && parts.next().is_none()
}

/// Where the latest release of the pack repository `repository` is asked
/// for, on GitHub or the end-to-end tests' server.
fn pack_api(repository: &str) -> String {
    let base = test_releases().map_or_else(
        || "https://api.github.com".to_string(),
        |base| base.trim_end_matches('/').to_string(),
    );
    format!("{base}/repos/{repository}/releases/latest")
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

/// Look for a newer release, and for newer releases of the installed
/// packs, a minute from now, then every day.
pub fn spawn(
    checks: Arc<Checks>,
    http: reqwest::Client,
    packs: crate::packs::Packs,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_AFTER).await;
        let mut failed_before = false;
        loop {
            checks.check_now(&http, false).await;
            checks.check_packs(&http, &packs.snapshot()).await;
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

    /// Installed packs: `browser` and `video` from releases of theirs, and
    /// `mine` from a file.
    fn packs() -> crate::packs::Installed {
        let record = |name: &str, source: lanting_core::pack::PackSource| {
            let mut record =
                crate::packs::tests::installed(&crate::packs::tests::manifest(name, "", ""));
            record.source = source;
            (name.to_string(), record)
        };
        let release = |repository: &str| lanting_core::pack::PackSource::Release {
            repository: repository.into(),
            tag: "v0.1.0".into(),
        };
        [
            record("browser", release("amplimit/lanting-pack-browser")),
            record("video", release("amplimit/lanting-pack-video")),
            record(
                "mine",
                lanting_core::pack::PackSource::File {
                    path: "/root/mine.tar.gz".into(),
                },
            ),
        ]
        .into()
    }

    #[tokio::test]
    async fn the_packs_installed_from_releases_are_looked_for_and_a_failed_look_keeps_what_was_found()
     {
        let checks = Checks::at(String::new());
        let asked = std::sync::Mutex::new(Vec::new());
        let installed = packs();
        checks
            .check_packs_with(&installed, |repository| {
                asked.lock().unwrap().push(repository.clone());
                async move {
                    Ok(if repository.ends_with("browser") {
                        "v0.2.0".to_string()
                    } else {
                        "v0.1.0".to_string()
                    })
                }
            })
            .await;
        assert_eq!(
            *asked.lock().unwrap(),
            [
                "amplimit/lanting-pack-browser",
                "amplimit/lanting-pack-video"
            ],
            "not the pack from a file"
        );
        assert_eq!(
            checks
                .pack_newer("amplimit/lanting-pack-browser", "0.1.0")
                .as_deref(),
            Some("v0.2.0")
        );
        assert_eq!(
            checks.pack_newer("amplimit/lanting-pack-browser", "0.2.0"),
            None
        );
        assert_eq!(
            checks.pack_newer("amplimit/lanting-pack-video", "0.1.0"),
            None,
            "the same"
        );

        checks
            .check_packs_with(&installed, |_| async {
                Err(anyhow::anyhow!("GitHub answered 403"))
            })
            .await;
        assert_eq!(
            checks
                .pack_newer("amplimit/lanting-pack-browser", "0.1.0")
                .as_deref(),
            Some("v0.2.0"),
            "what was found stays"
        );

        // The browser pack removed: its repository is forgotten.
        let mut fewer = installed.clone();
        fewer.remove("browser");
        checks
            .check_packs_with(&fewer, |_| async { Ok("v0.3.0".to_string()) })
            .await;
        assert_eq!(
            checks.pack_newer("amplimit/lanting-pack-browser", "0.1.0"),
            None
        );
        assert_eq!(
            checks
                .pack_newer("amplimit/lanting-pack-video", "0.1.0")
                .as_deref(),
            Some("v0.3.0")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_look_asked_for_looks_for_the_packs_too_unless_it_is_answered_with_the_last() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let checks = Checks::at(String::new());
        let installed = packs();
        let looked = AtomicUsize::new(0);
        let fetch_pack = |_repository: String| {
            looked.fetch_add(1, Relaxed);
            async { Ok::<_, anyhow::Error>("v0.2.0".to_string()) }
        };
        let cached = checks
            .check_with_packs(
                true,
                Some(&installed),
                || async { Ok::<_, anyhow::Error>(release("v999.0.0", "")) },
                &fetch_pack,
            )
            .await;
        assert!(!cached);
        assert_eq!(looked.load(Relaxed), 2, "the packs from releases");
        assert_eq!(
            checks
                .pack_newer("amplimit/lanting-pack-browser", "0.1.0")
                .as_deref(),
            Some("v0.2.0")
        );

        // Asked again a moment later: answered with what was found, and
        // the packs are not looked for again either.
        let cached = checks
            .check_with_packs(
                true,
                Some(&installed),
                || async { Ok::<_, anyhow::Error>(release("v999.0.1", "")) },
                &fetch_pack,
            )
            .await;
        assert!(cached);
        assert_eq!(looked.load(Relaxed), 2);

        // Later, a look that fails keeps what was found.
        tokio::time::advance(ASKED_EVERY).await;
        let cached = checks
            .check_with_packs(
                true,
                Some(&installed),
                || async { Ok::<_, anyhow::Error>(release("v999.0.1", "")) },
                |_| async { Err::<String, _>(anyhow::anyhow!("GitHub answered 403")) },
            )
            .await;
        assert!(!cached);
        assert_eq!(
            checks
                .pack_newer("amplimit/lanting-pack-browser", "0.1.0")
                .as_deref(),
            Some("v0.2.0")
        );

        // With `update_check = false`, the packs are not looked for.
        let off = Checks::at(String::new());
        let cached = off
            .check_with_packs(
                true,
                None,
                || async { Ok::<_, anyhow::Error>(release("v999.0.0", "")) },
                &fetch_pack,
            )
            .await;
        assert!(!cached);
        assert_eq!(looked.load(Relaxed), 2);
        assert_eq!(
            off.pack_newer("amplimit/lanting-pack-browser", "0.1.0"),
            None
        );
    }

    #[test]
    fn only_a_repository_s_name_is_asked_for() {
        assert!(repository_name("amplimit/lanting-pack-browser"));
        assert!(repository_name("some.org/pack_1"));
        for bad in [
            "amplimit", "a/b/c", "/b", "a/", "../x", "a/..", "a/b?x=1", "a b/c", "a/b#c",
        ] {
            assert!(!repository_name(bad), "{bad}");
        }
        if std::env::var_os("LANTING_TEST_RELEASES").is_none() {
            assert_eq!(
                pack_api("amplimit/lanting-pack-video"),
                "https://api.github.com/repos/amplimit/lanting-pack-video/releases/latest"
            );
        }
    }

    #[test]
    fn releases_are_looked_for_on_github_unless_a_test_says() {
        if std::env::var_os("LANTING_TEST_RELEASES").is_none() {
            assert_eq!(latest_api(), lanting_core::release::LATEST_RELEASE_API);
        }
    }
}
