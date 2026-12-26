//! Instagram: posts, reels and profiles.
//!
//! Not read: stories and highlights (no frontend shows them), and share links
//! (`/share/…`, `/s/…`): their code says nothing about the post, and no frontend resolves it.

use super::{is_id, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) struct Host;

pub(crate) const HOSTS: Hosts<Host> = &[
    ("instagram.com", Host),
    ("www.instagram.com", Host),
    ("m.instagram.com", Host),
    ("instagr.am", Host),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// A post by its shortcode; `reel`: shared as a reel.
    Post { id: String, reel: bool },
    /// A profile; `reels`: its reels tab.
    Profile { name: String, reels: bool },
}

/// First path segments that are Instagram's own pages, not profiles.
const NOT_PROFILES: [&str; 24] = [
    "about",
    "accounts",
    "api",
    "ar",
    "challenge",
    "create",
    "developer",
    "direct",
    "directory",
    "emails",
    "explore",
    "graphql",
    "legal",
    "lite",
    "oauth",
    "p",
    "press",
    "privacy",
    "reel",
    "reels",
    "s",
    "share",
    "stories",
    "tv",
];

fn is_shortcode(value: &str) -> bool {
    is_id(value, 64, "_-")
}

fn is_name(value: &str) -> bool {
    is_id(value, 30, "._") && !NOT_PROFILES.contains(&value.to_ascii_lowercase().as_str())
}

pub(crate) fn recognise(_: Host, link: &Link) -> Option<Content> {
    let post = |kind: &str, id: &str| {
        // `/tv/` (IGTV) is a post by the same shortcode. Kittygram has no `/tv/` route (404)
        // and shows any shortcode at `/p/` (checked on a running instance, 2026-12-20).
        let reel = match kind {
            "p" | "tv" => false,
            "reel" | "reels" => true,
            _ => return None,
        };
        is_shortcode(id).then(|| Content::Post {
            id: id.to_owned(),
            reel,
        })
    };
    match *link.segments() {
        [kind, id] if NOT_PROFILES.contains(&kind) => post(kind, id),
        // the same post under its author's name
        [name, kind, id] if is_name(name) => post(kind, id),
        [name] if is_name(name) => Some(Content::Profile {
            name: name.to_owned(),
            reels: false,
        }),
        [name, "reels"] if is_name(name) => Some(Content::Profile {
            name: name.to_owned(),
            reels: true,
        }),
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Kittygram: /p/:shortcode, /reel/:shortcode, /:username, /:username/reels. The slide
        // of a carousel (img_index) is not a route: the post shows all of them.
        Frontend::Kittygram => Some(match content {
            Content::Post { id, reel: false } => Route::of(&["p", id]),
            Content::Post { id, reel: true } => Route::of(&["reel", id]),
            Content::Profile { name, reels: false } => Route::of(&[name]),
            Content::Profile { name, reels: true } => Route::of(&[name, "reels"]),
        }),
        _ => None,
    }
}
