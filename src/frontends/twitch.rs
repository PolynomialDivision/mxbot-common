//! Twitch: channels, recorded videos and clips (also `clips.twitch.tv`).
//!
//! Not read: categories, searches, and the point a video link starts at (no frontend takes
//! it).

use super::{is_id, is_number, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Main,
    /// `clips.twitch.tv/<clip>`
    Clips,
}

pub(crate) const HOSTS: Hosts<Host> = &[
    ("twitch.tv", Host::Main),
    ("www.twitch.tv", Host::Main),
    ("m.twitch.tv", Host::Main),
    ("clips.twitch.tv", Host::Clips),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Channel {
        name: String,
    },
    Video {
        id: String,
    },
    Clip {
        channel: Option<String>,
        slug: String,
    },
}

/// First path segments that are Twitch's own pages, not channels.
const NOT_CHANNELS: [&str; 26] = [
    "activate",
    "clip",
    "directory",
    "downloads",
    "drops",
    "embed",
    "friends",
    "inventory",
    "jobs",
    "legal",
    "login",
    "moderator",
    "p",
    "partner",
    "popout",
    "prime",
    "privacy",
    "search",
    "settings",
    "signup",
    "store",
    "subscriptions",
    "team",
    "turbo",
    "user",
    "videos",
];

fn is_channel(value: &str) -> bool {
    is_id(value, 25, "_") && !NOT_CHANNELS.contains(&value.to_ascii_lowercase().as_str())
}

fn clip(channel: Option<&str>, slug: &str) -> Option<Content> {
    is_id(slug, 100, "_-").then(|| Content::Clip {
        channel: channel.map(str::to_owned),
        slug: slug.to_owned(),
    })
}

pub(crate) fn recognise(host: Host, link: &Link) -> Option<Content> {
    let video = |id: &str| is_number(id, 12).then(|| Content::Video { id: id.to_owned() });
    match (host, link.segments()) {
        (Host::Clips, &[slug]) if slug != "embed" => clip(None, slug),
        (Host::Clips, _) => None,
        (Host::Main, &["videos", id]) => video(id),
        (Host::Main, &[channel, "v", id]) if is_channel(channel) => video(id),
        (Host::Main, &[channel, "clip", slug]) if is_channel(channel) => clip(Some(channel), slug),
        // a channel, whatever tab of it
        (Host::Main, &[channel] | &[channel, "videos" | "clips" | "about" | "schedule"])
            if is_channel(channel) =>
        {
            Some(Content::Channel {
                name: channel.to_owned(),
            })
        }
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match (frontend, content) {
        // SafeTwitch: /:channel, /videos/:id, /clip/:slug, /:channel/clip/:slug.
        (Frontend::Safetwitch, Content::Channel { name }) => Some(Route::of(&[name])),
        (Frontend::Safetwitch, Content::Video { id }) => Some(Route::of(&["videos", id])),
        (
            Frontend::Safetwitch,
            Content::Clip {
                channel: Some(channel),
                slug,
            },
        ) => Some(Route::of(&[channel, "clip", slug])),
        (
            Frontend::Safetwitch,
            Content::Clip {
                channel: None,
                slug,
            },
        ) => Some(Route::of(&["clip", slug])),
        // lurk shows a channel's live stream and nothing else: /:channel.
        (Frontend::Lurk, Content::Channel { name }) => Some(Route::of(&[name])),
        _ => None,
    }
}
