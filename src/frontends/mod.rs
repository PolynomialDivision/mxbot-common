//! From a link to a social platform to the same content on a privacy frontend the operator
//! runs (link-bot's answers, radar-bot's digests). Pure: no network, no clock, no Matrix.
//!
//! Three steps, each on its own:
//!
//! 1. [`recognise`]: what a URL points at ([`Content`]: a platform's post, video, profile …).
//!    Only the platform's own hosts count, compared whole; every identifier is checked
//!    against the characters the platform uses, so nothing of the URL is copied unread.
//! 2. [`route`]: where a [`Frontend`] serves that content ([`Route`]), or `None` where it
//!    does not: a frontend is never sent a path it has no route for.
//! 3. [`Route::on`]: the route on the operator's instance. An [`Instance`] (the software and
//!    its checked address, from a bot's configuration) does 2 and 3 in one.
//!
//! A platform is a module with its `Content`, `recognise` and `route`; adding one means that
//! module (its hosts in `HOSTS`) and its arms in the enums here.

mod bluesky;
mod imgur;
mod instagram;
mod pinterest;
mod reddit;
mod soundcloud;
mod threads;
mod tiktok;
mod twitch;
mod twitter;
mod youtube;

#[cfg(test)]
mod tests;

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use url::Host;
pub use url::Url;

/// The platforms whose links are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Instagram,
    Twitter,
    Youtube,
    Reddit,
    Tiktok,
    Imgur,
    Twitch,
    Bluesky,
    Threads,
    Pinterest,
    Soundcloud,
}

impl Platform {
    pub const ALL: [Platform; 11] = [
        Platform::Instagram,
        Platform::Twitter,
        Platform::Youtube,
        Platform::Reddit,
        Platform::Tiktok,
        Platform::Imgur,
        Platform::Twitch,
        Platform::Bluesky,
        Platform::Threads,
        Platform::Pinterest,
        Platform::Soundcloud,
    ];

    /// Its name in the configuration.
    pub fn key(self) -> &'static str {
        match self {
            Platform::Instagram => "instagram",
            Platform::Twitter => "twitter",
            Platform::Youtube => "youtube",
            Platform::Reddit => "reddit",
            Platform::Tiktok => "tiktok",
            Platform::Imgur => "imgur",
            Platform::Twitch => "twitch",
            Platform::Bluesky => "bluesky",
            Platform::Threads => "threads",
            Platform::Pinterest => "pinterest",
            Platform::Soundcloud => "soundcloud",
        }
    }

    /// Its name as people read it.
    pub fn label(self) -> &'static str {
        match self {
            Platform::Instagram => "Instagram",
            Platform::Twitter => "Twitter/X",
            Platform::Youtube => "YouTube",
            Platform::Reddit => "Reddit",
            Platform::Tiktok => "TikTok",
            Platform::Imgur => "Imgur",
            Platform::Twitch => "Twitch",
            Platform::Bluesky => "Bluesky",
            Platform::Threads => "Threads",
            Platform::Pinterest => "Pinterest",
            Platform::Soundcloud => "SoundCloud",
        }
    }
}

/// The frontend software whose routes are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Frontend {
    Kittygram,
    Nitter,
    Teapawt,
    Teapot,
    Invidious,
    Piped,
    Redlib,
    Proxitok,
    Tokai,
    Rimgo,
    Safetwitch,
    Lurk,
    Skylib,
    Shoelace,
    Pinless,
    Soundcloak,
}

impl Frontend {
    pub const ALL: [Frontend; 16] = [
        Frontend::Kittygram,
        Frontend::Nitter,
        Frontend::Teapawt,
        Frontend::Teapot,
        Frontend::Invidious,
        Frontend::Piped,
        Frontend::Redlib,
        Frontend::Proxitok,
        Frontend::Tokai,
        Frontend::Rimgo,
        Frontend::Safetwitch,
        Frontend::Lurk,
        Frontend::Skylib,
        Frontend::Shoelace,
        Frontend::Pinless,
        Frontend::Soundcloak,
    ];

    /// The platform it is a frontend of.
    pub fn platform(self) -> Platform {
        match self {
            Frontend::Kittygram => Platform::Instagram,
            Frontend::Nitter | Frontend::Teapawt | Frontend::Teapot => Platform::Twitter,
            Frontend::Invidious | Frontend::Piped => Platform::Youtube,
            Frontend::Redlib => Platform::Reddit,
            Frontend::Proxitok | Frontend::Tokai => Platform::Tiktok,
            Frontend::Rimgo => Platform::Imgur,
            Frontend::Safetwitch | Frontend::Lurk => Platform::Twitch,
            Frontend::Skylib => Platform::Bluesky,
            Frontend::Shoelace => Platform::Threads,
            Frontend::Pinless => Platform::Pinterest,
            Frontend::Soundcloak => Platform::Soundcloud,
        }
    }

    /// Its name in the configuration.
    pub fn key(self) -> &'static str {
        match self {
            Frontend::Kittygram => "kittygram",
            Frontend::Nitter => "nitter",
            Frontend::Teapawt => "teapawt",
            Frontend::Teapot => "teapot",
            Frontend::Invidious => "invidious",
            Frontend::Piped => "piped",
            Frontend::Redlib => "redlib",
            Frontend::Proxitok => "proxitok",
            Frontend::Tokai => "tokai",
            Frontend::Rimgo => "rimgo",
            Frontend::Safetwitch => "safetwitch",
            Frontend::Lurk => "lurk",
            Frontend::Skylib => "skylib",
            Frontend::Shoelace => "shoelace",
            Frontend::Pinless => "pinless",
            Frontend::Soundcloak => "soundcloak",
        }
    }
}

/// What a link points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Instagram(instagram::Content),
    Twitter(twitter::Content),
    Youtube(youtube::Content),
    Reddit(reddit::Content),
    Tiktok(tiktok::Content),
    Imgur(imgur::Content),
    Twitch(twitch::Content),
    Bluesky(bluesky::Content),
    Threads(threads::Content),
    Pinterest(pinterest::Content),
    Soundcloud(soundcloud::Content),
}

impl Content {
    pub fn platform(&self) -> Platform {
        match self {
            Content::Instagram(_) => Platform::Instagram,
            Content::Twitter(_) => Platform::Twitter,
            Content::Youtube(_) => Platform::Youtube,
            Content::Reddit(_) => Platform::Reddit,
            Content::Tiktok(_) => Platform::Tiktok,
            Content::Imgur(_) => Platform::Imgur,
            Content::Twitch(_) => Platform::Twitch,
            Content::Bluesky(_) => Platform::Bluesky,
            Content::Threads(_) => Platform::Threads,
            Content::Pinterest(_) => Platform::Pinterest,
            Content::Soundcloud(_) => Platform::Soundcloud,
        }
    }
}

/// A platform's hosts, each with what the platform's module tells them apart by.
type Hosts<K> = &'static [(&'static str, K)];

fn kind_of<K: Copy>(hosts: Hosts<K>, host: &str) -> Option<K> {
    hosts
        .iter()
        .find(|(name, _)| *name == host)
        .map(|(_, k)| *k)
}

/// Whether `host` (lower case) is a host of a known platform: for a link written
/// without its scheme.
pub fn knows_host(host: &str) -> bool {
    instagram::HOSTS.iter().any(|(h, _)| *h == host)
        || twitter::HOSTS.iter().any(|(h, _)| *h == host)
        || youtube::HOSTS.iter().any(|(h, _)| *h == host)
        || reddit::HOSTS.iter().any(|(h, _)| *h == host)
        || tiktok::HOSTS.iter().any(|(h, _)| *h == host)
        || imgur::HOSTS.iter().any(|(h, _)| *h == host)
        || twitch::HOSTS.iter().any(|(h, _)| *h == host)
        || bluesky::HOSTS.iter().any(|(h, _)| *h == host)
        || threads::HOSTS.iter().any(|(h, _)| *h == host)
        || pinterest::HOSTS.iter().any(|(h, _)| *h == host)
        || soundcloud::HOSTS.iter().any(|(h, _)| *h == host)
}

/// What `url` points at, if it is a link to content of a known platform. A URL with
/// a port, with credentials or of another scheme than `http` and `https` is none.
pub fn recognise(url: &Url) -> Option<Content> {
    if !matches!(url.scheme(), "http" | "https")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    // lower case already (the parser's); an IP address is no platform's host
    let Some(Host::Domain(host)) = url.host() else {
        return None;
    };
    let link = Link::of(url)?;
    if let Some(kind) = kind_of(instagram::HOSTS, host) {
        return instagram::recognise(kind, &link).map(Content::Instagram);
    }
    if let Some(kind) = kind_of(twitter::HOSTS, host) {
        return twitter::recognise(kind, &link).map(Content::Twitter);
    }
    if let Some(kind) = kind_of(youtube::HOSTS, host) {
        return youtube::recognise(kind, &link).map(Content::Youtube);
    }
    if let Some(kind) = kind_of(reddit::HOSTS, host) {
        return reddit::recognise(kind, &link).map(Content::Reddit);
    }
    if let Some(kind) = kind_of(tiktok::HOSTS, host) {
        return tiktok::recognise(kind, &link).map(Content::Tiktok);
    }
    if let Some(kind) = kind_of(imgur::HOSTS, host) {
        return imgur::recognise(kind, &link).map(Content::Imgur);
    }
    if let Some(kind) = kind_of(twitch::HOSTS, host) {
        return twitch::recognise(kind, &link).map(Content::Twitch);
    }
    if kind_of(bluesky::HOSTS, host).is_some() {
        return bluesky::recognise(&link).map(Content::Bluesky);
    }
    if kind_of(threads::HOSTS, host).is_some() {
        return threads::recognise(&link).map(Content::Threads);
    }
    if kind_of(pinterest::HOSTS, host).is_some() {
        return pinterest::recognise(&link).map(Content::Pinterest);
    }
    if let Some(kind) = kind_of(soundcloud::HOSTS, host) {
        return soundcloud::recognise(kind, &link).map(Content::Soundcloud);
    }
    None
}

/// Where `frontend` serves `content`; `None` where it has no route for it, or is a frontend
/// of another platform.
pub fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match content {
        Content::Instagram(content) => instagram::route(content, frontend),
        Content::Twitter(content) => twitter::route(content, frontend),
        Content::Youtube(content) => youtube::route(content, frontend),
        Content::Reddit(content) => reddit::route(content, frontend),
        Content::Tiktok(content) => tiktok::route(content, frontend),
        Content::Imgur(content) => imgur::route(content, frontend),
        Content::Twitch(content) => twitch::route(content, frontend),
        Content::Bluesky(content) => bluesky::route(content, frontend),
        Content::Threads(content) => threads::route(content, frontend),
        Content::Pinterest(content) => pinterest::route(content, frontend),
        Content::Soundcloud(content) => soundcloud::route(content, frontend),
    }
}

/// A URL's path and query as a platform's module reads them.
pub(crate) struct Link<'a> {
    url: &'a Url,
    /// The path's segments, as written (percent-encoded), without a last empty one.
    segments: Vec<&'a str>,
}

impl<'a> Link<'a> {
    /// `None` for a path with an empty segment in it (`//`).
    fn of(url: &'a Url) -> Option<Self> {
        let mut segments: Vec<&str> = url.path_segments()?.collect();
        if segments.last() == Some(&"") {
            segments.pop();
        }
        if segments.iter().any(|segment| segment.is_empty()) {
            return None;
        }
        Some(Self { url, segments })
    }

    pub(crate) fn segments(&self) -> &[&'a str] {
        &self.segments
    }

    /// The query's value for `key` (decoded), if the key is there once.
    pub(crate) fn query(&self, key: &str) -> Option<String> {
        let mut values = self.url.query_pairs().filter(|(k, _)| k == key);
        let value = values.next()?.1.into_owned();
        values.next().is_none().then_some(value)
    }

    pub(crate) fn fragment(&self) -> Option<&'a str> {
        self.url.fragment()
    }
}

/// Whether `value` is an identifier: 1 to `max` of ASCII letters, digits and `extra`, with a
/// letter or digit among them. A percent-encoded or non-ASCII segment is none, so nothing is
/// ever decoded.
pub(crate) fn is_id(value: &str, max: usize, extra: &str) -> bool {
    value.len() <= max
        && value.chars().any(|c| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// Whether `value` is 1 to `max` ASCII digits.
pub(crate) fn is_number(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.chars().all(|c| c.is_ascii_digit())
}

/// The words of a search, without spaces around them: 1 to 100 characters, letters and digits of
/// any script, spaces and the punctuation of names, tags and quoted phrases. The one text of a
/// link that is no identifier; [`Route::on`] encodes it into the query.
pub(crate) fn words(value: &str) -> Option<String> {
    let words = value.trim();
    let known = |c: char| c.is_alphanumeric() || " #@._-:'\"&+".contains(c);
    (words.chars().count() <= 100
        && words.chars().any(char::is_alphanumeric)
        && words.chars().all(known))
    .then(|| words.to_owned())
}

/// A point in a video in seconds, from `90`, `90s`, `1m30s`, `1h2m3s`.
pub(crate) fn seconds(value: &str) -> Option<u32> {
    if value.is_empty() || value.len() > 12 {
        return None;
    }
    if is_number(value, 6) {
        return value.parse().ok();
    }
    let (mut total, mut digits, mut last) = (0u32, String::new(), 0u32);
    for c in value.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        // hours, then minutes, then seconds: each once, in this order
        let (unit, rank) = match c {
            'h' => (3600, 1),
            'm' => (60, 2),
            's' => (1, 3),
            _ => return None,
        };
        if digits.is_empty() || rank <= last {
            return None;
        }
        let number: u32 = digits.parse().ok()?;
        total = total.checked_add(number.checked_mul(unit)?)?;
        digits.clear();
        last = rank;
    }
    digits.is_empty().then_some(total)
}

/// A path and query on a frontend, made of checked identifiers (and a search's [`words`]) only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    path: String,
    query: Vec<(&'static str, String)>,
}

impl Route {
    /// The path of `segments` (each an identifier a module checked).
    pub(crate) fn of(segments: &[&str]) -> Self {
        debug_assert!(segments
            .iter()
            .all(|s| !s.is_empty() && !s.contains(['/', '?', '#', '%', '\\'])));
        Self {
            path: format!("/{}", segments.join("/")),
            query: Vec::new(),
        }
    }

    /// With a slash at the end of the path, for a frontend whose route has one.
    pub(crate) fn with_slash(mut self) -> Self {
        self.path.push('/');
        self
    }

    pub(crate) fn with(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.query.push((key, value.into()));
        self
    }

    pub(crate) fn with_some(self, key: &'static str, value: Option<impl Into<String>>) -> Self {
        match value {
            Some(value) => self.with(key, value),
            None => self,
        }
    }

    /// The route on the instance at `base` (an origin: [`Instance::new`] checks it).
    pub fn on(&self, base: &Url) -> Url {
        let mut url = base.clone();
        url.set_path(&self.path);
        if self.query.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(&self.query);
        }
        url.set_fragment(None);
        url
    }
}

/// The operator's instance of a frontend: the software (its routes) and where it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    pub frontend: Frontend,
    /// Its origin (`https://host` or `https://host:port`).
    pub base: Url,
}

impl Instance {
    /// The instance of `frontend` for `platform`'s links at `url`, as a bot's configuration
    /// names it (`[links.services.<platform>]`): the frontend is one of that platform, and the
    /// address an origin and nothing else, not a host of a platform itself.
    pub fn new(platform: Platform, frontend: Frontend, url: &str) -> Result<Self> {
        ensure!(
            frontend.platform() == platform,
            "frontend = {:?} is a frontend of {}, not of {}",
            frontend.key(),
            frontend.platform().key(),
            platform.key()
        );
        let base = origin(url).context("url")?;
        Ok(Self { frontend, base })
    }

    /// The address of `content` here; `None` where the frontend has no route for it.
    pub fn address(&self, content: &Content) -> Option<Url> {
        Some(route(content, self.frontend)?.on(&self.base))
    }
}

/// The origin `url` is, and nothing else.
fn origin(url: &str) -> Result<Url> {
    let parsed = Url::parse(url).with_context(|| format!("{url:?} is no URL"))?;
    ensure!(
        matches!(parsed.scheme(), "https" | "http"),
        "{url:?} must start with https:// (or http:// inside a private network)"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "the URL must not carry credentials"
    );
    ensure!(
        parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none(),
        "{url:?} must be the instance's origin, without path, query or fragment"
    );
    let Some(host) = parsed.host_str() else {
        bail!("{url:?} has no host");
    };
    ensure!(
        !knows_host(host),
        "{url:?} is the platform itself, not a frontend"
    );
    Ok(parsed)
}
