//! YouTube: videos (also as shorts, live streams, embeds and `youtu.be` links) with the
//! point they start at and their playlist, playlists, channels and clips.
//!
//! Not read: searches, community posts, and what needs an account (feeds, the library).

use super::{is_id, is_number, seconds, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Main,
    /// `youtu.be/<video>`
    Short,
}

pub(crate) const HOSTS: Hosts<Host> = &[
    ("youtube.com", Host::Main),
    ("www.youtube.com", Host::Main),
    ("m.youtube.com", Host::Main),
    ("music.youtube.com", Host::Main),
    ("youtube-nocookie.com", Host::Main),
    ("www.youtube-nocookie.com", Host::Main),
    ("youtu.be", Host::Short),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Video {
        id: String,
        /// Where it starts, in seconds.
        at: Option<u32>,
        /// The playlist it is played in, and its place there.
        list: Option<String>,
        index: Option<String>,
    },
    Playlist {
        list: String,
    },
    Channel(Channel),
    Clip {
        id: String,
    },
}

/// The ways a link names a channel; a frontend resolves the last three itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Channel {
    /// `/channel/UC…`
    Id(String),
    /// `/@handle`
    Handle(String),
    /// `/c/name`
    Custom(String),
    /// `/user/name`
    User(String),
}

fn is_video(value: &str) -> bool {
    value.len() == 11 && is_id(value, 11, "_-")
}

fn is_list(value: &str) -> bool {
    value.len() >= 2 && is_id(value, 64, "_-")
}

fn is_name(value: &str) -> bool {
    is_id(value, 60, "_-.")
}

/// The video `id` with what the link's query says about where and in what it plays. A value
/// that is not what it should be is left out; the video stays.
fn video(id: &str, link: &Link) -> Option<Content> {
    if !is_video(id) {
        return None;
    }
    let at = ["t", "start", "time_continue"]
        .iter()
        .find_map(|key| link.query(key))
        .or_else(|| Some(link.fragment()?.strip_prefix("t=")?.to_owned()))
        .and_then(|value| seconds(&value))
        .filter(|at| *at > 0);
    let list = link.query("list").filter(|list| is_list(list));
    let index = link
        .query("index")
        .filter(|index| list.is_some() && is_number(index, 4));
    Some(Content::Video {
        id: id.to_owned(),
        at,
        list,
        index,
    })
}

pub(crate) fn recognise(host: Host, link: &Link) -> Option<Content> {
    let channel = |channel: Channel| Some(Content::Channel(channel));
    let playlist = || {
        let list = link.query("list").filter(|list| is_list(list))?;
        Some(Content::Playlist { list })
    };
    match (host, link.segments()) {
        (Host::Short, &[id]) => video(id, link),
        (Host::Short, _) => None,
        (Host::Main, &["watch"]) => video(&link.query("v")?, link),
        (Host::Main, &["embed", "videoseries"]) | (Host::Main, &["playlist"]) => playlist(),
        (Host::Main, &["shorts" | "live" | "embed" | "v" | "e", id]) => video(id, link),
        (Host::Main, &["clip", id]) if is_id(id, 64, "_-") => {
            Some(Content::Clip { id: id.to_owned() })
        }
        // a channel, whatever tab of it (videos, streams, …)
        (Host::Main, &["channel", id] | &["channel", id, _])
            if id.len() == 24 && id.starts_with("UC") && is_id(id, 24, "_-") =>
        {
            channel(Channel::Id(id.to_owned()))
        }
        (Host::Main, &["c", name] | &["c", name, _]) if is_name(name) => {
            channel(Channel::Custom(name.to_owned()))
        }
        (Host::Main, &["user", name] | &["user", name, _]) if is_name(name) => {
            channel(Channel::User(name.to_owned()))
        }
        (Host::Main, &[handle] | &[handle, _]) => {
            let name = handle.strip_prefix('@').filter(|name| is_name(name))?;
            channel(Channel::Handle(name.to_owned()))
        }
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Invidious and Piped serve YouTube's own paths: /watch?v= (t in seconds, list,
        // index), /playlist?list=, /channel/:id, /@:handle, /c/:name, /user/:name,
        // /clip/:id. Shorts, live streams, embeds and youtu.be links become /watch here, so
        // the frontend need not ask YouTube what they are. Share parameters (si, feature,
        // pp) are not part of it.
        Frontend::Invidious | Frontend::Piped => Some(match content {
            Content::Video {
                id,
                at,
                list,
                index,
            } => Route::of(&["watch"])
                .with("v", id)
                .with_some("list", list.as_deref())
                .with_some("index", index.as_deref())
                .with_some("t", at.map(|at| at.to_string())),
            Content::Playlist { list } => Route::of(&["playlist"]).with("list", list),
            Content::Channel(Channel::Id(id)) => Route::of(&["channel", id]),
            Content::Channel(Channel::Handle(name)) => Route::of(&[&format!("@{name}")]),
            Content::Channel(Channel::Custom(name)) => Route::of(&["c", name]),
            Content::Channel(Channel::User(name)) => Route::of(&["user", name]),
            Content::Clip { id } => Route::of(&["clip", id]),
        }),
        _ => None,
    }
}
