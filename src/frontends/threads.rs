//! Threads: posts and profiles (`threads.net`, `threads.com`).
//!
//! Not read: searches, tags and a profile's other tabs (no frontend has them).

use super::{is_id, Frontend, Hosts, Link, Route};

pub(crate) const HOSTS: Hosts<()> = &[
    ("threads.net", ()),
    ("www.threads.net", ()),
    ("threads.com", ()),
    ("www.threads.com", ()),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Post { code: String },
    Profile { name: String },
}

/// `@name` → `name`
fn user(segment: &str) -> Option<&str> {
    segment
        .strip_prefix('@')
        .filter(|name| is_id(name, 30, "._"))
}

pub(crate) fn recognise(link: &Link) -> Option<Content> {
    match *link.segments() {
        [name] => Some(Content::Profile {
            name: user(name)?.to_owned(),
        }),
        // the author is not kept: the code says it all
        [name, "post", code] if user(name).is_some() && is_id(code, 40, "_-") => {
            Some(Content::Post {
                code: code.to_owned(),
            })
        }
        ["t", code] if is_id(code, 40, "_-") => Some(Content::Post {
            code: code.to_owned(),
        }),
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Shoelace: /@:user (404 with a slash at the end), /t/:code; it redirects
        // /@:user/post/:code to the latter.
        Frontend::Shoelace => Some(match content {
            Content::Post { code } => Route::of(&["t", code]),
            Content::Profile { name } => Route::of(&[&format!("@{name}")]),
        }),
        _ => None,
    }
}
