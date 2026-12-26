//! Bluesky: posts, profiles and searches (`bsky.app`).
//!
//! An account is written as its handle or as its `did:`; both are kept as they are. Not read:
//! feeds (the frontend wants the author's `did:`, a link has only the handle), lists, starter
//! packs and a profile's or a post's own lists (followers, likes, quotes).

use super::{is_id, words, Frontend, Hosts, Link, Route};

pub(crate) const HOSTS: Hosts<()> = &[("bsky.app", ()), ("www.bsky.app", ())];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Post { author: String, id: String },
    Profile { name: String },
    Search { words: String },
}

/// A handle (`name.bsky.social`: a domain name), or a `did:plc:` / `did:web:` identifier.
fn is_account(value: &str) -> bool {
    let domain = |name: &str| {
        is_id(name, 253, ".-")
            && name.contains('.')
            && name
                .split('.')
                .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
    };
    match value.strip_prefix("did:") {
        Some(did) => match did.split_once(':') {
            Some(("plc", id)) => id.len() == 24 && is_id(id, 24, ""),
            Some(("web", host)) => domain(host),
            _ => false,
        },
        None => domain(value),
    }
}

pub(crate) fn recognise(link: &Link) -> Option<Content> {
    match *link.segments() {
        ["profile", name] if is_account(name) => Some(Content::Profile {
            name: name.to_owned(),
        }),
        ["profile", author, "post", id] if is_account(author) && is_id(id, 15, "") => {
            Some(Content::Post {
                author: author.to_owned(),
                id: id.to_owned(),
            })
        }
        ["search"] => Some(Content::Search {
            words: words(&link.query("q")?)?,
        }),
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Skylib: /profile/{handle}, /profile/{handle}/post/{rkey} (a did: in the handle's
        // place too), /search?q=.
        Frontend::Skylib => Some(match content {
            Content::Post { author, id } => Route::of(&["profile", author, "post", id]),
            Content::Profile { name } => Route::of(&["profile", name]),
            Content::Search { words } => Route::of(&["search"]).with("q", words),
        }),
        _ => None,
    }
}
