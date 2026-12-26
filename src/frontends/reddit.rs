//! Reddit: posts and single comments (also by `redd.it`, as a gallery and as the app's share
//! link), subreddits, users and `i.redd.it` pictures.
//!
//! Not read: `v.redd.it` (no frontend has a page for a bare video), `preview.redd.it`
//! (signed links), wikis, searches and polls.

use super::{is_id, is_number, Frontend, Hosts, Link, Route};

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Main,
    /// `redd.it/<post>`
    Short,
    /// `i.redd.it/<file>`
    Image,
}

pub(crate) const HOSTS: Hosts<Host> = &[
    ("reddit.com", Host::Main),
    ("www.reddit.com", Host::Main),
    ("old.reddit.com", Host::Main),
    ("new.reddit.com", Host::Main),
    ("np.reddit.com", Host::Main),
    ("m.reddit.com", Host::Main),
    ("amp.reddit.com", Host::Main),
    ("sh.reddit.com", Host::Main),
    ("redd.it", Host::Short),
    ("i.redd.it", Host::Image),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Post {
        /// Where the link says it was posted.
        place: Option<Place>,
        id: String,
        /// The one comment the link is to, and how many of its parents to show.
        comment: Option<String>,
        context: Option<String>,
    },
    /// The app's share link (`/r/<sub>/s/<code>`): only Reddit knows the post.
    Share {
        sub: String,
        code: String,
    },
    Subreddit {
        name: String,
    },
    User {
        name: String,
    },
    Image {
        file: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Subreddit(String),
    /// A post on someone's profile.
    User(String),
}

fn is_sub(value: &str) -> bool {
    is_id(value, 24, "_")
}

fn is_user(value: &str) -> bool {
    is_id(value, 24, "_-")
}

/// A post's or comment's ID (base 36).
fn is_thing(value: &str) -> bool {
    is_id(value, 10, "")
}

/// What follows `comments` in a path: the post, then its title (not kept: the ID says it
/// all), then a comment.
fn post(place: Option<Place>, rest: &[&str], link: &Link) -> Option<Content> {
    let (id, comment) = match *rest {
        [id] | [id, _] => (id, None),
        [id, _, comment] => (id, Some(comment)),
        _ => return None,
    };
    if !is_thing(id) || !comment.is_none_or(is_thing) {
        return None;
    }
    let context = link
        .query("context")
        .filter(|context| comment.is_some() && is_number(context, 2));
    Some(Content::Post {
        place,
        id: id.to_owned(),
        comment: comment.map(str::to_owned),
        context,
    })
}

pub(crate) fn recognise(host: Host, link: &Link) -> Option<Content> {
    let segments = link.segments();
    match host {
        Host::Short => match *segments {
            [_] => post(None, segments, link),
            _ => None,
        },
        Host::Image => match *segments {
            [file] => {
                let (name, extension) = file.rsplit_once('.')?;
                let picture = matches!(extension, "jpg" | "jpeg" | "png" | "gif" | "webp");
                (picture && is_id(name, 40, "_-")).then(|| Content::Image {
                    file: file.to_owned(),
                })
            }
            _ => None,
        },
        Host::Main => match *segments {
            ["r", sub] if is_sub(sub) => Some(Content::Subreddit {
                name: sub.to_owned(),
            }),
            // Redlib takes share codes of 8 to 11 characters
            ["r", sub, "s", code] if is_sub(sub) && (8..=11).contains(&code.len()) => {
                is_id(code, 11, "").then(|| Content::Share {
                    sub: sub.to_owned(),
                    code: code.to_owned(),
                })
            }
            ["r", sub, "comments", ..] if is_sub(sub) => {
                post(Some(Place::Subreddit(sub.to_owned())), &segments[3..], link)
            }
            ["u" | "user", name] if is_user(name) => Some(Content::User {
                name: name.to_owned(),
            }),
            ["u" | "user", name, "comments", ..] if is_user(name) => {
                post(Some(Place::User(name.to_owned())), &segments[3..], link)
            }
            ["comments", ..] => post(None, &segments[1..], link),
            // a gallery is its post: Reddit redirects /gallery/ID to /comments/ID, and Redlib
            // has only the latter, where it shows the gallery (checked 2026-12-20)
            ["gallery", id] => post(None, &[id], link),
            _ => None,
        },
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // Redlib: /r/:sub/comments/:id/:title/:comment, /user/:name/comments/…,
        // /comments/:id/…, /r/:sub/s/:code (it asks Reddit where the share link leads),
        // /r/:sub, /user/:name, /img/:file. `_` stands for the title, as on Reddit itself.
        Frontend::Redlib => Some(match content {
            Content::Post {
                place,
                id,
                comment,
                context,
            } => {
                let mut path = match place {
                    Some(Place::Subreddit(sub)) => vec!["r", sub, "comments", id],
                    Some(Place::User(name)) => vec!["user", name, "comments", id],
                    None => vec!["comments", id],
                };
                if let Some(comment) = comment {
                    path.extend(["_", comment]);
                }
                Route::of(&path).with_some("context", context.as_deref())
            }
            Content::Share { sub, code } => Route::of(&["r", sub, "s", code]),
            Content::Subreddit { name } => Route::of(&["r", name]),
            Content::User { name } => Route::of(&["user", name]),
            Content::Image { file } => Route::of(&["img", file]),
        }),
        _ => None,
    }
}
