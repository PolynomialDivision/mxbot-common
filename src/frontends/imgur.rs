//! Imgur: picture pages, the files themselves (`i.imgur.com`), albums, galleries and users.
//!
//! Not read: tags, searches, subreddit galleries (`/r/…`) and uploads.

use super::{is_id, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Main,
    /// `i.imgur.com/<id>.<extension>`
    Files,
}

pub(crate) const HOSTS: Hosts<Host> = &[
    ("imgur.com", Host::Main),
    ("www.imgur.com", Host::Main),
    ("m.imgur.com", Host::Main),
    ("i.imgur.com", Host::Files),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// A picture's page.
    Image {
        id: String,
    },
    /// The file itself, `<id>.<extension>`.
    File {
        name: String,
    },
    Album {
        id: String,
    },
    Gallery {
        id: String,
    },
    User {
        name: String,
    },
}

/// Imgur's own pages whose names look like a picture's ID.
const NOT_IMAGES: [&str; 12] = [
    "about", "account", "emerald", "gallery", "memegen", "privacy", "random", "rules", "search",
    "signin", "upload", "vidgif",
];

/// The extensions Rimgo serves a file under (`gifv` as a page of its own).
const EXTENSIONS: [&str; 8] = ["png", "gif", "jpg", "jpeg", "webp", "mp4", "webm", "gifv"];

fn is_image(value: &str) -> bool {
    (5..=7).contains(&value.len()) && is_id(value, 7, "")
}

/// A file's name: an ID (with a thumbnail's size letter, up to 8) and a known extension.
fn file(name: &str) -> Option<Content> {
    let (id, extension) = name.rsplit_once('.')?;
    let known = (5..=8).contains(&id.len()) && is_id(id, 8, "") && EXTENSIONS.contains(&extension);
    known.then(|| Content::File {
        name: name.to_owned(),
    })
}

/// The ID of an album or gallery post, which a link may show after its title
/// (`a-title-AbCd123`): then it is the last seven characters.
fn post_id(segment: &str) -> Option<&str> {
    match segment.rsplit_once('-') {
        Some((_, id)) => (id.len() == 7 && is_id(id, 7, "")).then_some(id),
        None => is_image(segment).then_some(segment),
    }
}

pub(crate) fn recognise(host: Host, link: &Link) -> Option<Content> {
    match (host, link.segments()) {
        (_, &[name]) if name.contains('.') => file(name),
        (Host::Files, _) => None,
        (Host::Main, &[id]) if is_image(id) && !NOT_IMAGES.contains(&id) => {
            Some(Content::Image { id: id.to_owned() })
        }
        (Host::Main, &["a", post]) => Some(Content::Album {
            id: post_id(post)?.to_owned(),
        }),
        (Host::Main, &["gallery", post] | &["t", _, post]) => Some(Content::Gallery {
            id: post_id(post)?.to_owned(),
        }),
        (Host::Main, &["user", name] | &["user", name, _]) if is_id(name, 64, "_-") => {
            Some(Content::User {
                name: name.to_owned(),
            })
        }
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Rimgo: /:id, /:id.:extension, /a/:id, /gallery/:id, /user/:name. The ID goes
        // without the title a link may carry.
        Frontend::Rimgo => Some(match content {
            Content::Image { id } => Route::of(&[id]),
            Content::File { name } => Route::of(&[name]),
            Content::Album { id } => Route::of(&["a", id]),
            Content::Gallery { id } => Route::of(&["gallery", id]),
            Content::User { name } => Route::of(&["user", name]),
        }),
        _ => None,
    }
}
