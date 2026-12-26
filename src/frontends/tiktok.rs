//! TikTok: videos, profiles, and the short links the app shares (`vm.tiktok.com`,
//! `vt.tiktok.com`, `tiktok.com/t/…`).
//!
//! A short link's code says nothing about the video: it is passed on only to a frontend
//! that resolves it itself. Not read: photo posts, tags, sounds and live streams.

use super::{is_id, is_number, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Main,
    Short(Short),
}

/// Where a short link is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Short {
    /// `vm.tiktok.com/<code>`
    Vm,
    /// `vt.tiktok.com/<code>`
    Vt,
    /// `tiktok.com/t/<code>`
    T,
}

pub(crate) const HOSTS: Hosts<Host> = &[
    ("tiktok.com", Host::Main),
    ("www.tiktok.com", Host::Main),
    ("m.tiktok.com", Host::Main),
    ("vm.tiktok.com", Host::Short(Short::Vm)),
    ("vt.tiktok.com", Host::Short(Short::Vt)),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Video { user: String, id: String },
    Profile { user: String },
    Short { from: Short, code: String },
}

/// `@name` → `name`
fn user(segment: &str) -> Option<&str> {
    segment
        .strip_prefix('@')
        .filter(|name| is_id(name, 24, "._"))
}

fn short(from: Short, code: &str) -> Option<Content> {
    is_id(code, 16, "").then(|| Content::Short {
        from,
        code: code.to_owned(),
    })
}

pub(crate) fn recognise(host: Host, link: &Link) -> Option<Content> {
    match (host, link.segments()) {
        (Host::Short(from), &[code]) => short(from, code),
        (Host::Main, &["t", code]) => short(Short::T, code),
        (Host::Main, &[name, "video", id]) if is_number(id, 20) => Some(Content::Video {
            user: user(name)?.to_owned(),
            id: id.to_owned(),
        }),
        (Host::Main, &[name]) => Some(Content::Profile {
            user: user(name)?.to_owned(),
        }),
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    let at = |user: &str| format!("@{user}");
    match (frontend, content) {
        // ProxiTok: /@:user/video/:id, /@:user, /t/:code. A vm./vt. code goes where
        // ProxiTok's own redirect of such links sends it: /@placeholder/video/:code.
        (Frontend::Proxitok, Content::Video { user, id }) => {
            Some(Route::of(&[&at(user), "video", id]))
        }
        (Frontend::Proxitok, Content::Profile { user }) => Some(Route::of(&[&at(user)])),
        (
            Frontend::Proxitok,
            Content::Short {
                from: Short::T,
                code,
            },
        ) => Some(Route::of(&["t", code])),
        (Frontend::Proxitok, Content::Short { code, .. }) => {
            Some(Route::of(&["@placeholder", "video", code]))
        }
        // Tokai shows videos only: /@:user/video/:id, and /:code for a short link's code.
        // It resolves every code at vm.tiktok.com, and TikTok's three short forms are one
        // list of codes: the same code redirects to the same video at vm., vt. and /t/
        // (checked 2026-12-20).
        (Frontend::Tokai, Content::Video { user, id }) => {
            Some(Route::of(&[&at(user), "video", id]))
        }
        (Frontend::Tokai, Content::Short { code, .. }) => Some(Route::of(&[code])),
        _ => None,
    }
}
