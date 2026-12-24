//! `dashboard_urls` in config.toml (issue #518): the dashboard's public
//! addresses as people open them, path included, which the links made
//! outside a request start with. An origin of `allowed_origins` has no
//! path, so for a dashboard served under one of a shared host it is not
//! where the dashboard is.

/// `url` as the links start with it, without a trailing `/`; `None` unless
/// it is an http(s) address with a host, and no credentials, query or
/// fragment.
#[must_use]
pub fn address(url: &str) -> Option<String> {
    url::Url::parse(url.trim())
        .ok()
        .filter(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
        .map(|u| u.as_str().trim_end_matches('/').to_string())
}

/// Each of `urls` as [`address`] gives it, or why one is not an address.
pub fn addresses(urls: &[String]) -> Result<Vec<String>, String> {
    urls.iter()
        .map(|url| {
            address(url).ok_or_else(|| {
                format!(
                    "dashboard_urls: {url:?} must be an http or https address without \
                     credentials, query or fragment, such as \"https://example.com/acme\""
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_keeps_its_path_without_the_trailing_slash() {
        assert_eq!(
            address("https://example.com/acme/").as_deref(),
            Some("https://example.com/acme")
        );
        assert_eq!(
            address("https://Example.COM").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            address("http://10.0.0.5:3000/a/b//").as_deref(),
            Some("http://10.0.0.5:3000/a/b")
        );
        for bad in [
            "",
            "example.com/acme",
            "ftp://example.com",
            "https://u:p@example.com",
            "https://example.com/acme?x=1",
            "https://example.com/acme?",
            "https://example.com/acme#top",
            "file:///acme",
        ] {
            assert_eq!(address(bad), None, "{bad}");
        }
    }

    #[test]
    fn one_wrong_address_is_named() {
        let urls = ["https://example.com/acme".to_string(), "acme".to_string()];
        let why = addresses(&urls).unwrap_err();
        assert!(why.contains("\"acme\""), "{why}");
        assert_eq!(addresses(&urls[..1]).unwrap(), ["https://example.com/acme"]);
    }
}
