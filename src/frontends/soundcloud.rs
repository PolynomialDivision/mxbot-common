//! SoundCloud: tracks, playlists, profiles with their tabs, and the short links the app
//! shares (`on.soundcloud.com`).
//!
//! A short link's code says nothing about the track: it is passed on only to a frontend that
//! resolves it itself. Not read: private tracks and playlists (`…/s-…`: no frontend shows
//! them), searches, tags, charts and the pages about a track (`…/recommended`).

use super::{is_id, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Main,
    /// `on.soundcloud.com/<code>`
    Short,
}

pub(crate) const HOSTS: Hosts<Host> = &[
    ("soundcloud.com", Host::Main),
    ("www.soundcloud.com", Host::Main),
    ("m.soundcloud.com", Host::Main),
    ("on.soundcloud.com", Host::Short),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Track {
        user: String,
        name: String,
    },
    Playlist {
        user: String,
        name: String,
    },
    Profile {
        name: String,
        /// One of [`TABS`]; `None`: the profile itself.
        tab: Option<&'static str>,
    },
    Short {
        code: String,
    },
}

/// First path segments that are SoundCloud's own pages (or a frontend's), not people.
const NOT_PEOPLE: [&str; 32] = [
    "artists",
    "charts",
    "community-guidelines",
    "connect",
    "creators",
    "discover",
    "download",
    "feed",
    "for",
    "go",
    "imprint",
    "jobs",
    "login",
    "logout",
    "messages",
    "mobile",
    "notifications",
    "on",
    "pages",
    "people",
    "popular",
    "premium",
    "pro",
    "search",
    "settings",
    "signin",
    "stream",
    "tags",
    "terms-of-use",
    "upload",
    "w",
    "you",
];

/// A profile's tabs that have a page of their own on a frontend.
const TABS: [&str; 7] = [
    "albums",
    "followers",
    "following",
    "likes",
    "popular-tracks",
    "reposts",
    "sets",
];

/// What stands where a track's name would and is none: the tabs, and pages no frontend has.
fn is_track(value: &str) -> bool {
    const PAGES: [&str; 6] = [
        "comments",
        "groups",
        "spotlight",
        "stats",
        "toptracks",
        "tracks",
    ];
    is_id(value, 255, "_-") && !PAGES.contains(&value) && !TABS.contains(&value)
}

fn is_person(value: &str) -> bool {
    is_id(value, 100, "_-") && !NOT_PEOPLE.contains(&value.to_ascii_lowercase().as_str())
}

pub(crate) fn recognise(host: Host, link: &Link) -> Option<Content> {
    let profile = |name: &str, tab| {
        Some(Content::Profile {
            name: name.to_owned(),
            tab,
        })
    };
    match (host, link.segments()) {
        (Host::Short, &[code]) => is_id(code, 40, "").then(|| Content::Short {
            code: code.to_owned(),
        }),
        (Host::Short, _) => None,
        (Host::Main, &[name] | &[name, "tracks"]) if is_person(name) => profile(name, None),
        (Host::Main, &[user, page]) if is_person(user) => {
            if let Some(tab) = TABS.iter().find(|tab| **tab == page) {
                return profile(user, Some(tab));
            }
            is_track(page).then(|| Content::Track {
                user: user.to_owned(),
                name: page.to_owned(),
            })
        }
        (Host::Main, &[user, "sets", name]) if is_person(user) && is_id(name, 255, "_-") => {
            Some(Content::Playlist {
                user: user.to_owned(),
                name: name.to_owned(),
            })
        }
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // soundcloak has SoundCloud's own paths: /:user, /:user/<tab>, /:user/:track,
        // /:user/sets/:playlist, and /on/:code (it asks SoundCloud where the short link leads).
        Frontend::Soundcloak => Some(match content {
            Content::Track { user, name } => Route::of(&[user, name]),
            Content::Playlist { user, name } => Route::of(&[user, "sets", name]),
            Content::Profile { name, tab: None } => Route::of(&[name]),
            Content::Profile {
                name,
                tab: Some(tab),
            } => Route::of(&[name, tab]),
            Content::Short { code } => Route::of(&["on", code]),
        }),
        _ => None,
    }
}
