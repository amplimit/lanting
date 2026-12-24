//! Releases on GitHub: where they are looked for, a repository's latest
//! release, and a release's files downloaded and checked against its
//! `.sha256`. `lanting update` downloads Lanting's and the channel
//! adapters' releases so, and `lanting pack` the packs'.
//!
//! A checksum from the same release shows that a download is whole, not
//! who made it: [`crate::signature`] says that.

use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use lanting_core::release;
use sha2::{Digest as _, Sha256};

/// The HTTP client downloads are made with.
pub fn client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("lanting-cli")
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .build()
        .context("building the HTTP client")
}

/// The tag and notes of the latest release at `api` (GitHub's address of a
/// repository's latest release); `None` when the repository has none.
pub async fn latest(http: &reqwest::Client, api: &str) -> anyhow::Result<Option<(String, String)>> {
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        #[serde(default)]
        body: Option<String>,
    }
    let response = http
        .get(api)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .context("asking GitHub for the latest release")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!(
            "GitHub answered {} for the latest release",
            response.status()
        );
    }
    let release: Release = response
        .json()
        .await
        .context("reading the latest release")?;
    if release::parse_version(&release.tag_name).is_none() {
        bail!(
            "the latest release's tag {:?} is not a version",
            release.tag_name
        );
    }
    Ok(Some((release.tag_name, release.body.unwrap_or_default())))
}

/// The body at `url`, of at most `most` bytes; `what` says what it is in
/// the error for one larger (`an archive of Lanting`).
pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    most: u64,
    what: &str,
) -> anyhow::Result<Vec<u8>> {
    fetch_if_there(http, url, most, what)
        .await?
        .ok_or_else(|| anyhow!("downloading {url}: {}", reqwest::StatusCode::NOT_FOUND))
}

/// [`fetch`], `None` when there is nothing at `url` (404).
pub async fn fetch_if_there(
    http: &reqwest::Client,
    url: &str,
    most: u64,
    what: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut response = http
        .get(url)
        .send()
        .await
        .with_context(|| format!("downloading {url}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("downloading {url}: {}", response.status());
    }
    if response.content_length().is_some_and(|n| n > most) {
        bail!("{url} is larger than {what} can be");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("downloading {url}"))?
    {
        body.extend_from_slice(&chunk);
        if body.len() as u64 > most {
            bail!("{url} is larger than {what} can be");
        }
    }
    Ok(Some(body))
}

/// SHA-256 of `bytes`, in lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `archive` is what `sums` (a `sha256sum` line) says.
pub fn check_sha256(archive: &[u8], sums: &str) -> anyhow::Result<()> {
    let wanted = sums
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("the checksum file is empty"))?
        .to_ascii_lowercase();
    if sha256_hex(archive) != wanted {
        bail!("the archive's checksum is not the release's: refusing to install it");
    }
    Ok(())
}

/// Whether GitHub has the repository whose API address is `api`.
pub async fn exists(http: &reqwest::Client, api: &str) -> anyhow::Result<bool> {
    let response = http
        .get(api)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .context("asking GitHub for the repository")?;
    match response.status() {
        reqwest::StatusCode::NOT_FOUND => Ok(false),
        status if status.is_success() => Ok(true),
        status => bail!("GitHub answered {status} for the repository"),
    }
}

/// Where releases are: GitHub's API, and where its releases' files are
/// downloaded from.
#[derive(Debug, Clone)]
pub struct Github {
    pub api: String,
    pub downloads: String,
}

impl Default for Github {
    fn default() -> Self {
        Self {
            api: "https://api.github.com".to_string(),
            downloads: "https://github.com".to_string(),
        }
    }
}

impl Github {
    /// The address of Lanting's latest release.
    pub fn lanting_latest(&self) -> String {
        self.latest_of("amplimit/lanting")
    }

    /// Where Lanting's releases are downloaded from: this, the tag, the
    /// file's name.
    pub fn lanting_downloads(&self) -> String {
        format!("{}/amplimit/lanting/releases/download", self.downloads)
    }

    /// The API's address of repository `repo` (`owner/name`).
    pub fn repository(&self, repo: &str) -> String {
        format!("{}/repos/{repo}", self.api)
    }

    /// The API's address of the latest release of `repo`.
    pub fn latest_of(&self, repo: &str) -> String {
        format!("{}/releases/latest", self.repository(repo))
    }

    /// Where `file` of release `tag` of `repo` is downloaded from.
    pub fn download(&self, repo: &str, tag: &str, file: &str) -> String {
        format!("{}/{repo}/releases/download/{tag}/{file}", self.downloads)
    }
}

/// Where releases are looked for: GitHub, or in a build with the `e2e`
/// feature (the end-to-end tests') the server at `LANTING_TEST_RELEASES`,
/// which answers as GitHub would at both its API's paths and its
/// downloads'.
pub fn releases() -> Github {
    match test_releases() {
        Some(base) => {
            let base = base.trim_end_matches('/').to_string();
            Github {
                api: base.clone(),
                downloads: base,
            }
        }
        None => Github::default(),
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

/// An HTTP server answering each path in `routes` with its status and
/// body, and 404 to any other; its address.
#[cfg(test)]
pub async fn serve(routes: Vec<(String, u16, Vec<u8>)>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&chunk[..n]),
                }
            }
            let request = String::from_utf8_lossy(&request);
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            let (status, body) = routes
                .iter()
                .find(|(p, ..)| p == path)
                .map_or((404, &[][..]), |(_, status, body)| (*status, &body[..]));
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body).await;
        }
    });
    format!("http://{address}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn an_archive_is_taken_only_with_the_release_s_checksum() {
        let bytes = b"lanting";
        let sum = sha256_hex(bytes);
        assert_eq!(
            sum,
            "f250ec5e6ece181e616cea8d596c909e3c225d25ee14bbed9caf2dd2545c9d70"
        );
        check_sha256(
            bytes,
            &format!("{sum}  lanting-x86_64-unknown-linux-musl.tar.gz\n"),
        )
        .unwrap();
        check_sha256(bytes, &sum.to_uppercase()).unwrap();
        assert!(check_sha256(b"other", &sum).is_err());
        assert!(check_sha256(bytes, "").is_err());
    }

    #[test]
    fn releases_are_looked_for_on_github_unless_a_test_says() {
        let github = Github::default();
        assert_eq!(github.lanting_latest(), release::LATEST_RELEASE_API);
        assert_eq!(github.lanting_downloads(), release::RELEASE_DOWNLOADS);
        assert_eq!(
            github.latest_of("amplimit/lanting-pack-browser"),
            "https://api.github.com/repos/amplimit/lanting-pack-browser/releases/latest"
        );
        assert_eq!(
            github.download(
                "amplimit/lanting-pack-browser",
                "v0.1.0",
                "lanting-pack-browser-0.1.0.tar.gz"
            ),
            "https://github.com/amplimit/lanting-pack-browser/releases/download/v0.1.0/\
             lanting-pack-browser-0.1.0.tar.gz"
        );
        if std::env::var_os("LANTING_TEST_RELEASES").is_none() {
            assert_eq!(releases().api, github.api);
        }
    }

    #[tokio::test]
    async fn a_download_is_bounded_and_a_missing_one_is_told_apart() {
        let base = serve(vec![
            ("/small".into(), 200, b"abc".to_vec()),
            ("/large".into(), 200, vec![0; 1000]),
            ("/broken".into(), 500, Vec::new()),
        ])
        .await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let got = fetch(&http, &format!("{base}/small"), 3, "a test file")
            .await
            .unwrap();
        assert_eq!(got, b"abc");
        let err = fetch(&http, &format!("{base}/large"), 999, "a test file")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("larger than a test file can be"),
            "{err}"
        );
        assert!(
            fetch_if_there(&http, &format!("{base}/none"), 10, "x")
                .await
                .unwrap()
                .is_none()
        );
        let err = fetch(&http, &format!("{base}/none"), 10, "x")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        assert!(
            fetch_if_there(&http, &format!("{base}/broken"), 10, "x")
                .await
                .is_err()
        );
    }
}
