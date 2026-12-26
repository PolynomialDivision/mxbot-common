//! Pinterest: pins, profiles, boards and pin searches, on `pinterest.com` with its country
//! subdomains and on the country domains that lead there.
//!
//! Not read: the app's short links (`pin.it`: only Pinterest knows the pin, and no frontend
//! asks it), a board's sections, ideas and topics.

use super::{is_id, is_number, words, Frontend, Hosts, Link, Route};

pub(crate) const HOSTS: Hosts<()> = &[
    ("pinterest.com", ()),
    ("www.pinterest.com", ()),
    ("ar.pinterest.com", ()),
    ("at.pinterest.com", ()),
    ("au.pinterest.com", ()),
    ("br.pinterest.com", ()),
    ("ca.pinterest.com", ()),
    ("ch.pinterest.com", ()),
    ("cl.pinterest.com", ()),
    ("co.pinterest.com", ()),
    ("cz.pinterest.com", ()),
    ("de.pinterest.com", ()),
    ("dk.pinterest.com", ()),
    ("es.pinterest.com", ()),
    ("fi.pinterest.com", ()),
    ("fr.pinterest.com", ()),
    ("gr.pinterest.com", ()),
    ("hu.pinterest.com", ()),
    ("id.pinterest.com", ()),
    ("ie.pinterest.com", ()),
    ("in.pinterest.com", ()),
    ("it.pinterest.com", ()),
    ("jp.pinterest.com", ()),
    ("kr.pinterest.com", ()),
    ("mx.pinterest.com", ()),
    ("nl.pinterest.com", ()),
    ("no.pinterest.com", ()),
    ("nz.pinterest.com", ()),
    ("ph.pinterest.com", ()),
    ("pl.pinterest.com", ()),
    ("pt.pinterest.com", ()),
    ("ro.pinterest.com", ()),
    ("ru.pinterest.com", ()),
    ("se.pinterest.com", ()),
    ("sk.pinterest.com", ()),
    ("tr.pinterest.com", ()),
    ("uk.pinterest.com", ()),
    ("za.pinterest.com", ()),
    ("pinterest.at", ()),
    ("www.pinterest.at", ()),
    ("pinterest.ca", ()),
    ("www.pinterest.ca", ()),
    ("pinterest.ch", ()),
    ("www.pinterest.ch", ()),
    ("pinterest.cl", ()),
    ("www.pinterest.cl", ()),
    ("pinterest.co.kr", ()),
    ("www.pinterest.co.kr", ()),
    ("pinterest.co.uk", ()),
    ("www.pinterest.co.uk", ()),
    ("pinterest.com.au", ()),
    ("www.pinterest.com.au", ()),
    ("pinterest.com.mx", ()),
    ("www.pinterest.com.mx", ()),
    ("pinterest.de", ()),
    ("www.pinterest.de", ()),
    ("pinterest.dk", ()),
    ("www.pinterest.dk", ()),
    ("pinterest.es", ()),
    ("www.pinterest.es", ()),
    ("pinterest.fr", ()),
    ("www.pinterest.fr", ()),
    ("pinterest.ie", ()),
    ("www.pinterest.ie", ()),
    ("pinterest.it", ()),
    ("www.pinterest.it", ()),
    ("pinterest.jp", ()),
    ("www.pinterest.jp", ()),
    ("pinterest.nz", ()),
    ("www.pinterest.nz", ()),
    ("pinterest.ph", ()),
    ("www.pinterest.ph", ()),
    ("pinterest.pt", ()),
    ("www.pinterest.pt", ()),
    ("pinterest.se", ()),
    ("www.pinterest.se", ()),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Pin {
        id: String,
    },
    Profile {
        name: String,
        tab: Tab,
    },
    Board {
        user: String,
        name: String,
    },
    /// A search for pins.
    Search {
        words: String,
    },
}

/// Which of a profile's lists the link is to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    /// None in particular.
    Any,
    Saved,
    Created,
}

/// First path segments that are Pinterest's own pages (or a frontend's), not people.
const NOT_PEOPLE: [&str; 35] = [
    "about",
    "ads",
    "amp",
    "business",
    "categories",
    "convert",
    "create",
    "discover",
    "edit",
    "email",
    "explore",
    "following",
    "help",
    "homefeed",
    "ideas",
    "image",
    "invited",
    "join",
    "login",
    "logout",
    "me",
    "notifications",
    "oauth",
    "offsite",
    "password",
    "pin",
    "privacy",
    "resource",
    "search",
    "settings",
    "shopping",
    "signup",
    "static",
    "today",
    "topics",
];

fn is_person(value: &str) -> bool {
    is_id(value, 30, "_") && !NOT_PEOPLE.contains(&value.to_ascii_lowercase().as_str())
}

/// The number of a pin, also of `<title>--<number>`.
fn pin(segment: &str) -> Option<Content> {
    let id = match segment.rsplit_once("--") {
        Some((title, id)) if is_id(title, 255, "_-") => id,
        Some(_) => return None,
        None => segment,
    };
    is_number(id, 20).then(|| Content::Pin { id: id.to_owned() })
}

pub(crate) fn recognise(link: &Link) -> Option<Content> {
    let profile = |name: &str, tab| {
        is_person(name).then(|| Content::Profile {
            name: name.to_owned(),
            tab,
        })
    };
    match *link.segments() {
        // the app's share link has who sent it behind the pin
        ["pin", id] | ["pin", id, "sent", ..] => pin(id),
        ["search", "pins"] => Some(Content::Search {
            words: words(&link.query("q")?)?,
        }),
        [name] => profile(name, Tab::Any),
        [name, "_saved"] => profile(name, Tab::Saved),
        [name, "_created"] => profile(name, Tab::Created),
        // the other tabs (`_shop`, `_pins`) are no boards
        [user, name] if is_person(user) && !name.starts_with('_') && is_id(name, 255, "_-") => {
            Some(Content::Board {
                user: user.to_owned(),
                name: name.to_owned(),
            })
        }
        _ => None,
    }
}

pub(crate) fn route(content: &Content, frontend: Frontend) -> Option<Route> {
    match frontend {
        // pinless: /pin/:id, /:username/ (it redirects to the next), /:username/_saved/,
        // /:username/_created/, /:username/:board, /search/pins/?q=. The slashes at the end are
        // its own.
        Frontend::Pinless => Some(match content {
            Content::Pin { id } => Route::of(&["pin", id]),
            Content::Profile { name, tab } => match tab {
                Tab::Any => Route::of(&[name]),
                Tab::Saved => Route::of(&[name, "_saved"]),
                Tab::Created => Route::of(&[name, "_created"]),
            }
            .with_slash(),
            Content::Board { user, name } => Route::of(&[user, name]),
            Content::Search { words } => {
                Route::of(&["search", "pins"]).with_slash().with("q", words)
            }
        }),
        _ => None,
    }
}
