//! X (Twitter): posts and profiles.
//!
//! Not read: `t.co` (a redirect to anywhere, not content of the platform), searches, lists,
//! hashtags, spaces and media hosts (`pbs.twimg.com`).

use super::{is_id, is_number, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) struct Host;

pub(crate) const HOSTS: Hosts<Host> = &[
    ("twitter.com", Host),
    ("www.twitter.com", Host),
    ("mobile.twitter.com", Host),
    ("m.twitter.com", Host),
    ("x.com", Host),
    ("www.x.com", Host),
    ("mobile.x.com", Host),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// A post; `user`: its author as the link names them (`/i/status/…` names none).
    Status {
        user: Option<String>,
        id: String,
    },
    Profile {
        name: String,
    },
}

/// First path segments that are the platform's own pages, not profiles.
const NOT_PROFILES: [&str; 21] = [
    "about",
    "account",
    "compose",
    "download",
    "explore",
    "hashtag",
    "help",
    "home",
    "i",
    "intent",
    "jobs",
    "login",
    "logout",
    "messages",
    "notifications",
    "privacy",
    "search",
    "settings",
    "share",
    "signup",
    "tos",
];

fn is_name(value: &str) -> bool {
    is_id(value, 15, "_") && !NOT_PROFILES.contains(&value.to_ascii_lowercase().as_str())
}

/// A post's ID: Nitter takes up to 19 digits.
fn is_status(value: &str) -> bool {
    is_number(value, 19)
}

pub(crate) fn recognise(_: Host, link: &Link) -> Option<Content> {
    let status = |user: Option<&str>, id: &str| {
        is_status(id).then(|| Content::Status {
            user: user.map(str::to_owned),
            id: id.to_owned(),
        })
    };
    match *link.segments() {
        ["i", "status", id] | ["i", "web", "status", id] => status(None, id),
        [name, "status" | "statuses", id] if is_name(name) => status(Some(name), id),
        // one picture or video of the post: the post
        [name, "status" | "statuses", id, "photo" | "video"] if is_name(name) => {
            status(Some(name), id)
        }
        [name, "status" | "statuses", id, "photo" | "video", n]
            if is_name(name) && is_number(n, 2) =>
        {
            status(Some(name), id)
        }
        [name] | [name, "with_replies" | "media"] if is_name(name) => Some(Content::Profile {
            name: name.to_owned(),
        }),
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Nitter, Teapawt and teapot serve the same paths: /:name/status/:id, /i/status/:id,
        // /:name (teapot checked on a running instance, 2026-12-20).
        // The share parameters of a link (s, t, ref_src) are not part of them.
        Frontend::Nitter | Frontend::Teapawt | Frontend::Teapot => Some(match content {
            Content::Status {
                user: Some(user),
                id,
            } => Route::of(&[user, "status", id]),
            Content::Status { user: None, id } => Route::of(&["i", "status", id]),
            Content::Profile { name } => Route::of(&[name]),
        }),
        _ => None,
    }
}
