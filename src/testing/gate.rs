//! The operator's share gate for tests ([`crate::share`]).

use std::sync::{Arc, Mutex};

use matrix_sdk::ruma::RoomId;
use serde_json::{json, Value};
use wiremock::{
    matchers::{header, method, path_regex},
    Mock, MockServer, Request, Respond, ResponseTemplate,
};

/// The bot's token at the gate ([`ShareGate::config`] has it).
pub const GATE_TOKEN: &str = "the-bots-token-at-the-gate";

/// A share gate: makes a share for any site, ends any share, until told otherwise.
pub struct ShareGate {
    server: MockServer,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    /// The sites of the shares made, in order.
    made: Vec<String>,
    /// The page each of them is for, if it is for one.
    pages: Vec<Option<String>>,
    /// Knows no shares of one page ([`ShareGate::knows_no_pages`]).
    old: bool,
    ended: Vec<String>,
    /// Answered to everything instead ([`ShareGate::fails`]).
    fails: Option<u16>,
    /// Sites that are not gated.
    unknown: Vec<String>,
}

struct Answers(Arc<Mutex<Seen>>);

impl ShareGate {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        let seen = Arc::<Mutex<Seen>>::default();
        for (verb, path) in [("POST", "^/v1/shares$"), ("DELETE", "^/v1/shares/[^/]+$")] {
            Mock::given(method(verb))
                .and(path_regex(path))
                .and(header("Authorization", format!("Bearer {GATE_TOKEN}")))
                .respond_with(Answers(Arc::clone(&seen)))
                .mount(&server)
                .await;
        }
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(401).set_body_string("no such token\n"))
            .with_priority(10)
            .mount(&server)
            .await;
        Self { server, seen }
    }

    /// The keys of `[links.share]` for this gate, with `rooms`.
    pub fn config(&self, rooms: &[&RoomId]) -> String {
        format!(
            "url = \"{}\"\ntoken = \"{GATE_TOKEN}\"\nrooms = {rooms:?}\n",
            self.server.uri()
        )
    }

    /// From now on every request is answered with `status`; `None`: as usual again.
    pub fn fails(&self, status: Option<u16>) {
        self.seen.lock().expect("share gate").fails = status;
    }

    /// `site` is not gated (404).
    pub fn does_not_know(&self, site: &str) {
        let mut seen = self.seen.lock().expect("share gate");
        seen.unknown.push(site.to_owned());
    }

    /// The sites of the shares made, in order: the first is share 1 ([`Self::id`]). A message's
    /// shares are asked for at the same time, so among them the order may be another each run:
    /// [`Self::newest`].
    pub fn made(&self) -> Vec<String> {
        self.seen.lock().expect("share gate").made.clone()
    }

    /// The pages (path and query) of the shares made, in order as [`Self::made`]; `None`: a share of
    /// the whole site.
    pub fn pages(&self) -> Vec<Option<String>> {
        self.seen.lock().expect("share gate").pages.clone()
    }

    /// A gate of before shares of one page: it makes one of the whole site and does not say so.
    pub fn knows_no_pages(&self) {
        self.seen.lock().expect("share gate").old = true;
    }

    /// The number of the newest share made for `site`.
    pub fn newest(&self, site: &str) -> usize {
        let made = self.made();
        1 + made
            .iter()
            .rposition(|made| made == site)
            .expect("a share for the site")
    }

    /// The numbers of the shares ended, in order.
    pub fn ended(&self) -> Vec<usize> {
        let seen = self.seen.lock().expect("share gate");
        seen.ended
            .iter()
            .map(|id| id.trim_start_matches("share-").parse().unwrap_or(0))
            .collect()
    }

    /// The ID of the `number`th share made (from 1).
    pub fn id(number: usize) -> String {
        format!("share-{number:010}")
    }

    /// Where the `number`th share made opens `site`: a share link is this and the page's path.
    pub fn base(number: usize, site: &str) -> String {
        format!("https://{site}/~share/{}", Self::secret(number))
    }

    /// The secret of the `number`th share made: only links have it.
    pub fn secret(number: usize) -> String {
        format!("secret-of-share-{number:08}")
    }
}

impl Respond for Answers {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut seen = self.0.lock().expect("share gate");
        if let Some(status) = seen.fails {
            return ResponseTemplate::new(status).set_body_string("not now\n");
        }
        if request.method.as_str() == "DELETE" {
            let id = request.url.path().rsplit('/').next().unwrap_or_default();
            seen.ended.push(id.to_owned());
            return ResponseTemplate::new(204);
        }
        let body = serde_json::from_slice::<Value>(&request.body).unwrap_or_default();
        let page = body["path"].as_str().map(str::to_owned);
        let Some(site) = body["site"].as_str().map(str::to_owned) else {
            return ResponseTemplate::new(400).set_body_string("no site\n");
        };
        if seen.unknown.contains(&site) {
            return ResponseTemplate::new(404).set_body_string("no such site\n");
        }
        seen.made.push(site.clone());
        let opens = if page.is_some() { "page" } else { "site" };
        seen.pages.push(page);
        let number = seen.made.len();
        let mut share = json!({
            "id": ShareGate::id(number),
            "base": ShareGate::base(number, &site),
            "expires_at": crate::outbox::unix_now() + 7 * 24 * 60 * 60,
        });
        if !seen.old {
            share["opens"] = json!(opens);
        }
        ResponseTemplate::new(201).set_body_json(share)
    }
}
