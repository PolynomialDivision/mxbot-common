//! What every bot website sends besides its pages: the house bar's link home ([`home_link`])
//! and the response headers of a page ([`page_headers`]) and of a static asset
//! ([`asset_headers`]). Framework-free: everything works on an `http::HeaderMap` (axum's is
//! the same type).

use http::{header, HeaderMap, HeaderName, HeaderValue};

/// The house bar's link home: `home_url` (and `home_name`) when set, else the parent domain of
/// `public_url` (`https://putzplan.example.org` → `https://example.org/`, "Example"). `None`
/// without a parent domain (an IP address, "localhost:8080").
pub fn home_link(
    public_url: &str,
    home_url: Option<&str>,
    home_name: Option<&str>,
) -> Option<(String, String)> {
    let url = match home_url.map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) => url.to_owned(),
        None => {
            let (scheme, rest) = public_url.split_once("://")?;
            let host = rest.split(['/', '?', '#', ':']).next()?;
            let labels: Vec<&str> = host.split('.').collect();
            if labels.len() < 3 || host.parse::<std::net::IpAddr>().is_ok() {
                return None;
            }
            format!("{scheme}://{}/", labels[1..].join("."))
        }
    };
    let name = match home_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => name.to_owned(),
        None => {
            let host = url.split_once("://")?.1.split(['/', ':']).next()?;
            let first = host.split('.').next().unwrap_or(host);
            let mut chars = first.chars();
            let initial = chars.next()?;
            initial.to_uppercase().chain(chars).collect()
        }
    };
    Some((url, name))
}

/// A page's or an API answer's headers: `csp` as its Content-Security-Policy, never cached,
/// not sniffed, no referrer to other sites, not indexed.
pub fn page_headers(headers: &mut HeaderMap, csp: &str) {
    if let Ok(csp) = HeaderValue::from_str(csp) {
        headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    }
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow"),
    );
}

/// A static asset's headers (a stylesheet, a script, an icon, served from the binary):
/// `content_type`, kept an hour (a page names it with its version in the query), not sniffed.
pub fn asset_headers(headers: &mut HeaderMap, content_type: &'static str) {
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=3600"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_the_parent_domain_or_what_is_set() {
        let home = |url, set: Option<&str>, name: Option<&str>| home_link(url, set, name);
        assert_eq!(
            home("https://putzplan.example.org/me", None, None),
            Some(("https://example.org/".into(), "Example".into()))
        );
        assert_eq!(home("http://localhost:8080", None, None), None);
        assert_eq!(home("http://192.168.1.2:8080", None, None), None);
        assert_eq!(home("https://example.org", None, None), None);
        assert_eq!(
            home(
                "http://localhost:8080",
                Some(" https://start.example.net/ "),
                None
            ),
            Some(("https://start.example.net/".into(), "Start".into()))
        );
        assert_eq!(
            home("https://a.b.example.org", None, Some(" Our house ")),
            Some(("https://b.example.org/".into(), "Our house".into()))
        );
    }

    #[test]
    fn pages_are_never_cached_and_assets_an_hour() {
        let mut page = HeaderMap::new();
        page_headers(&mut page, "default-src 'self'");
        assert_eq!(page[header::CONTENT_SECURITY_POLICY], "default-src 'self'");
        assert_eq!(page[header::CACHE_CONTROL], "no-store");
        assert_eq!(page[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(page["x-robots-tag"], "noindex, nofollow");
        let mut asset = HeaderMap::new();
        asset_headers(&mut asset, "text/css");
        assert_eq!(asset[header::CONTENT_TYPE], "text/css");
        assert_eq!(asset[header::CACHE_CONTROL], "max-age=3600");
        assert_eq!(asset[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }
}
