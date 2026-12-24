//! `dashboard_urls` in config.toml (issue #518): the dashboard's public
//! addresses as people open them, path included, which the links made
//! outside a request start with. An origin of `allowed_origins` has no
//! path, so for a dashboard served under one of a shared host it is not
//! where the dashboard is.

/// The longest path a proxy may serve the dashboard under.
pub const MAX_PREFIX: usize = 128;

/// Whether `prefix` may be a path the dashboard is served under (issue
/// #502), as `X-Forwarded-Prefix` names it: it is written into pages,
/// scripts, `Location` and `Set-Cookie` as it is. One segment only, as the
/// browser sends a cookie of `Path=/a` to `/a/b` too: no instance is under
/// another's.
#[must_use]
pub fn valid_prefix(prefix: &str) -> bool {
    prefix.len() <= MAX_PREFIX
        && prefix.strip_prefix('/').is_some_and(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
        })
}

/// `url` as the links start with it, without a trailing `/`; `None` unless
/// it is an http(s) address with a host, and no credentials, query or
/// fragment, at the root of its host or under a path the dashboard can be
/// served at ([`valid_prefix`]).
#[must_use]
pub fn address(url: &str) -> Option<String> {
    let url = url::Url::parse(url.trim()).ok().filter(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.has_host()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
    })?;
    let path = url.path();
    let prefix = path.strip_suffix('/').unwrap_or(path);
    if !prefix.is_empty() && !valid_prefix(prefix) {
        return None;
    }
    let at = url.as_str();
    Some(at.strip_suffix('/').unwrap_or(at).to_string())
}

/// Each of `urls` as [`address`] gives it, or why one is not an address.
pub fn addresses(urls: &[String]) -> Result<Vec<String>, String> {
    urls.iter()
        .map(|url| {
            address(url).ok_or_else(|| {
                format!(
                    "dashboard_urls: {url:?} must be an http or https address, at the root of \
                     its host or under one segment of a path (letters, digits and . _ ~ -), \
                     without credentials, query or fragment, such as \"https://example.com/acme\""
                )
            })
        })
        .collect()
}

/// Those of `urls` whose origin is not among `origins` (`allowed_origins`),
/// where the dashboard opened at them is refused.
#[must_use]
pub fn unlisted<'a>(urls: &'a [String], origins: &[String]) -> Vec<&'a str> {
    let origin = |url: &str| url::Url::parse(url.trim()).ok().map(|u| u.origin());
    let listed: Vec<url::Origin> = origins.iter().filter_map(|o| origin(o)).collect();
    urls.iter()
        .map(String::as_str)
        .filter(|url| origin(url).is_none_or(|o| !listed.contains(&o)))
        .collect()
}

/// The one line said of the addresses [`unlisted`] gives, when there are any.
#[must_use]
pub fn unlisted_warning(urls: &[String], origins: &[String]) -> Option<String> {
    let unlisted = unlisted(urls, origins);
    (!unlisted.is_empty()).then(|| {
        format!(
            "dashboard_urls: the origin of {} is not in allowed_origins, so the dashboard opened \
             there is refused",
            unlisted.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefix_is_a_plain_path() {
        for prefix in [
            "/schen",
            "/01a1d3a5-0000-4000-8000-000000000000",
            "/a.b_c~d",
            "/..a",
        ] {
            assert!(valid_prefix(prefix), "{prefix}");
        }
        let long = format!("/{}", "a".repeat(MAX_PREFIX));
        for prefix in [
            "", "/", "schen", "/schen/", "//schen", "/a/b", "/a//b", "/.", "/..", "/./a", "/a/..",
            "/a b", "/a;b", "/a\"b", "/a<b", "/a%2Fb", "/a?b", "/a#b", "/a\\b", "/é", &long,
        ] {
            assert!(!valid_prefix(prefix), "{prefix}");
        }
    }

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
            address("http://10.0.0.5:3000/a.b_c~d").as_deref(),
            Some("http://10.0.0.5:3000/a.b_c~d")
        );
        assert_eq!(
            address("https://example.com/").as_deref(),
            Some("https://example.com")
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
    fn an_address_is_at_a_path_lanting_can_be_served_at() {
        for bad in [
            "https://example.com/a/b",
            "https://example.com/a/b/",
            "https://example.com/acme//",
            "https://example.com//acme",
            "https://example.com/acmé",
            "https://example.com/北京",
            "https://example.com/a%20b",
            "https://example.com/a b",
            "https://example.com/a%2Fb",
        ] {
            assert_eq!(address(bad), None, "{bad}");
        }
        let why = addresses(&["https://example.com/a/b".to_string()]).unwrap_err();
        assert!(why.contains("one segment of a path"), "{why}");
    }

    #[test]
    fn one_wrong_address_is_named() {
        let urls = ["https://example.com/acme".to_string(), "acme".to_string()];
        let why = addresses(&urls).unwrap_err();
        assert!(why.contains("\"acme\""), "{why}");
        assert_eq!(addresses(&urls[..1]).unwrap(), ["https://example.com/acme"]);
    }

    #[test]
    fn an_address_whose_origin_is_not_allowed_is_named() {
        let urls = [
            "https://example.com/acme".to_string(),
            "https://lanting.example.org".to_string(),
            "http://example.com/acme".to_string(),
        ];
        let origins = [
            "http://localhost:3000".to_string(),
            "https://EXAMPLE.com:443/".to_string(),
        ];
        assert_eq!(
            unlisted(&urls, &origins),
            ["https://lanting.example.org", "http://example.com/acme"]
        );
        assert!(unlisted(&urls[..1], &origins).is_empty());
        assert_eq!(unlisted_warning(&urls[..1], &origins), None);
        let warning = unlisted_warning(&urls, &origins).unwrap();
        assert!(
            warning.contains("https://lanting.example.org, http://example.com/acme is not in"),
            "{warning}"
        );
    }
}
