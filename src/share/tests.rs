use matrix_sdk::ruma::{event_id, room_id};
use serde_json::json;

use super::*;
use crate::{
    sqlite,
    testing::{closed_state, security, Homeserver, ShareGate, GATE_TOKEN},
    Bot,
};

const REDDIT: &str = "https://reddit.example.org/comments/1abcde?context=3";
const VIDEO: &str = "https://video.example.org/watch?v=dQw4w9WgXcQ";

fn room() -> &'static RoomId {
    room_id!("!closed:example.org")
}

fn other() -> &'static RoomId {
    room_id!("!other:example.org")
}

/// A bot in two rooms, its database and a gate.
struct Bench {
    homeserver: Homeserver,
    gate: ShareGate,
    db: Db,
    bot: Bot,
    _dir: tempfile::TempDir,
}

impl Bench {
    async fn new() -> Self {
        let homeserver = Homeserver::new().await;
        let dir = tempfile::tempdir().unwrap();
        let bot = homeserver
            .start_bot(dir.path(), &security(""))
            .await
            .unwrap();
        for room in [room(), other()] {
            homeserver.join(&bot, room).await;
        }
        let db = sqlite::memory_connection(&[(1, SCHEMA)]).unwrap();
        Self {
            homeserver,
            gate: ShareGate::start().await,
            db: Db::from_connection(db),
            bot,
            _dir: dir,
        }
    }

    /// Both rooms closed.
    async fn closed() -> Self {
        let bench = Self::new().await;
        for room in [room(), other()] {
            bench.homeserver.room_state(room, &closed_state()).await;
        }
        bench
    }

    fn shares(&self, rooms: &[&RoomId]) -> Shares {
        let config: ShareConfig = toml::from_str(&self.gate.config(rooms)).unwrap();
        Shares::new(Some(config.checked().unwrap()), &self.db)
    }

    fn rooms(&self, rooms: &[&RoomId]) -> Vec<Room> {
        rooms
            .iter()
            .map(|room| self.bot.client.get_room(room).unwrap())
            .collect()
    }

    /// The shares registered: number, message, version, to be ended.
    fn rows(&self) -> Vec<(String, String, String, bool)> {
        self.db
            .with(|conn| {
                let rows = conn
                    .prepare("SELECT id, message, version, ending FROM mxbot_shares ORDER BY id")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })
            .unwrap()
    }

    fn events(&self) -> i64 {
        self.db
            .with(|conn| {
                Ok(conn.query_row("SELECT count(*) FROM mxbot_share_events", [], |r| r.get(0))?)
            })
            .unwrap()
    }
}

fn urls(urls: &[&str]) -> Vec<Url> {
    urls.iter().map(|url| Url::parse(url).unwrap()).collect()
}

fn row(
    number: usize,
    message: &str,
    version: &str,
    ending: bool,
) -> (String, String, String, bool) {
    (
        ShareGate::id(number),
        message.to_owned(),
        version.to_owned(),
        ending,
    )
}

#[tokio::test]
async fn one_share_per_site_registered_before_anything_is_shown() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room(), other()]);
    let plain = urls(&[
        REDDIT,
        VIDEO,
        "https://reddit.example.org/r/frogs?q=a%20b&c=%C3%A4",
    ]);
    let shown = shares
        .addresses(&bench.rooms(&[room(), other()]), "digest-1", "", &plain)
        .await;
    assert_eq!(bench.gate.made().len(), 2);
    let base = |site| ShareGate::base(bench.gate.newest(site), site);
    let (reddit, video) = (base("reddit.example.org"), base("video.example.org"));
    assert_eq!(
        shown.iter().map(Url::as_str).collect::<Vec<_>>(),
        [
            format!("{reddit}/comments/1abcde?context=3"),
            format!("{video}/watch?v=dQw4w9WgXcQ"),
            format!("{reddit}/r/frogs?q=a%20b&c=%C3%A4"),
        ]
    );
    assert_eq!(
        bench.rows(),
        [row(1, "digest-1", "", false), row(2, "digest-1", "", false)]
    );
}

#[tokio::test]
async fn only_when_every_room_is_named_and_closed() {
    let bench = Bench::closed().await;
    let plain = urls(&[REDDIT]);
    let shares = bench.shares(&[room()]);
    // one of the two is not named, no room at all, nothing to show
    for rooms in [vec![other()], vec![room(), other()], vec![]] {
        let rooms = bench.rooms(&rooms);
        assert_eq!(shares.addresses(&rooms, "m", "", &plain).await, plain);
    }
    let named = bench.rooms(&[room()]);
    assert!(shares.addresses(&named, "m", "", &[]).await.is_empty());
    // not configured
    let none = Shares::new(None, &bench.db);
    assert_eq!(none.addresses(&named, "m", "", &plain).await, plain);
    assert!(bench.gate.made().is_empty() && bench.rows().is_empty());
}

#[tokio::test]
async fn an_open_room_or_no_word_from_the_server_means_plain() {
    let plain = urls(&[REDDIT]);
    for (at, content) in [
        (0, json!({"join_rule": "public"})),
        (1, json!({})),
        (2, json!({"history_visibility": "world_readable"})),
    ] {
        let bench = Bench::new().await;
        let mut state = closed_state();
        state[at]["content"] = content;
        bench.homeserver.room_state(room(), &state).await;
        bench.homeserver.room_state(other(), &closed_state()).await;
        let shares = bench.shares(&[room(), other()]);
        for rooms in [vec![room()], vec![room(), other()]] {
            let rooms = bench.rooms(&rooms);
            assert_eq!(shares.addresses(&rooms, "m", "", &plain).await, plain);
        }
        assert!(bench.gate.made().is_empty(), "{state:?}");
    }
    // the mock homeserver has no answer for the room's state (404)
    let bench = Bench::new().await;
    let shares = bench.shares(&[room()]);
    let rooms = bench.rooms(&[room()]);
    assert_eq!(shares.addresses(&rooms, "m", "", &plain).await, plain);
    assert!(bench.gate.made().is_empty());
}

#[tokio::test]
async fn a_site_without_a_share_stays_plain() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room()]);
    let rooms = bench.rooms(&[room()]);
    let plain = urls(&[REDDIT, VIDEO]);
    for status in [400, 401, 404, 429, 500, 503] {
        bench.gate.fails(Some(status));
        assert_eq!(shares.addresses(&rooms, "m", "", &plain).await, plain);
    }
    assert!(bench.rows().is_empty());
    bench.gate.fails(None);
    bench.gate.does_not_know("reddit.example.org");
    let shown = shares.addresses(&rooms, "m", "", &plain).await;
    assert_eq!(shown[0], plain[0]);
    assert!(shown[1].path().starts_with("/~share/"));
    assert_eq!(bench.rows(), [row(1, "m", "", false)]);
}

#[tokio::test]
async fn a_share_that_cannot_be_registered_is_not_shown() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room()]);
    bench
        .db
        .with(|conn| Ok(conn.execute_batch("DROP TABLE mxbot_shares")?))
        .unwrap();
    let plain = urls(&[REDDIT]);
    let rooms = bench.rooms(&[room()]);
    assert_eq!(shares.addresses(&rooms, "m", "", &plain).await, plain);
    assert_eq!((bench.gate.made().len(), bench.gate.ended()), (1, vec![1]));
}

#[tokio::test]
async fn a_link_to_one_page_is_a_share_of_its_own_whatever_the_rooms() {
    let bench = Bench::new().await;
    let shares = bench.shares(&[]);
    assert!(shares.configured());
    let plain = urls(&[REDDIT, VIDEO, "https://reddit.example.org/r/frogs/?q=a%20b"]);
    bench.gate.does_not_know("video.example.org");
    let pages = shares.pages("m", "v1", &plain).await.unwrap();
    assert_eq!(bench.gate.made(), ["reddit.example.org"; 2]);
    let made = bench.gate.pages();
    for page in ["/comments/1abcde?context=3", "/r/frogs/?q=a%20b"] {
        assert!(made.contains(&Some(page.to_owned())), "{made:?}");
    }
    let link = |n: usize| pages.links[n].as_ref().unwrap().as_str().to_owned();
    assert!(
        link(0).ends_with("/comments/1abcde?context=3") && link(2).ends_with("/r/frogs/?q=a%20b")
    );
    assert!(link(0).starts_with("https://reddit.example.org/~share/secret-of-share-"));
    assert_ne!(link(0)[..60], link(2)[..60], "each its own share");
    assert_eq!(pages.links[1], None);
    assert!(pages.ends > unix_now() as i64 + 6 * 24 * 3600);
    assert_eq!(
        bench.rows(),
        [row(1, "m", "v1", false), row(2, "m", "v1", false)]
    );
    shares.end("m").await.unwrap();
    assert_eq!(bench.gate.ended().len(), 2);
}

#[tokio::test]
async fn without_a_share_of_one_page_there_is_no_link() {
    let bench = Bench::new().await;
    let shares = bench.shares(&[room()]);
    let plain = urls(&[REDDIT]);
    let none = Pages {
        links: vec![None],
        ends: 0,
    };
    bench.gate.fails(Some(429));
    assert_eq!(shares.pages("m", "", &plain).await.unwrap(), none);
    bench.gate.fails(None);
    // a gate that knows no pages made a share of the whole site: ended, never shown
    bench.gate.knows_no_pages();
    assert_eq!(shares.pages("m", "", &plain).await.unwrap(), none);
    assert_eq!((bench.gate.made().len(), bench.gate.ended()), (1, vec![1]));
    assert!(bench.rows().is_empty());
    let off = Shares::new(None, &bench.db);
    assert!(!off.configured());
    assert_eq!(off.pages("m", "", &plain).await.unwrap(), none);
    // not registered, not shown
    let bench = Bench::new().await;
    let shares = bench.shares(&[]);
    bench
        .db
        .with(|conn| Ok(conn.execute_batch("DROP TABLE mxbot_shares")?))
        .unwrap();
    assert!(shares.pages("m", "", &plain).await.is_err());
    assert_eq!(bench.gate.ended(), [1]);
}

#[tokio::test]
async fn every_try_of_one_content_stays_until_the_message_is_gone() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room()]);
    let rooms = bench.rooms(&[room()]);
    let plain = urls(&[REDDIT]);
    // the first send may have arrived: both shares stay
    shares.addresses(&rooms, "m", "first", &plain).await;
    shares.addresses(&rooms, "m", "first", &plain).await;
    shares.addresses(&rooms, "n", "first", &plain).await;
    shares.replaced("m", "first").await.unwrap();
    assert!(bench.gate.ended().is_empty());
    // an edit, tried twice: what was shown before it ends once it went out, not before
    shares.addresses(&rooms, "m", "edit", &plain).await;
    shares.addresses(&rooms, "m", "edit", &plain).await;
    assert!(bench.gate.ended().is_empty());
    shares.replaced("m", "edit").await.unwrap();
    let mut ended = bench.gate.ended();
    ended.sort();
    assert_eq!(ended, [1, 2]);
    assert_eq!(
        bench.rows(),
        [
            row(3, "n", "first", false),
            row(4, "m", "edit", false),
            row(5, "m", "edit", false)
        ]
    );
    shares.end("m").await.unwrap();
    assert_eq!(bench.gate.ended().len(), 4);
    assert_eq!(bench.rows(), [row(3, "n", "first", false)]);
}

#[tokio::test]
async fn any_deleted_copy_ends_the_shares_of_the_message() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room(), other()]);
    let rooms = bench.rooms(&[room(), other()]);
    let (here, there) = (event_id!("$here"), event_id!("$there"));
    // a message without shares leaves nothing behind
    shares.shown_at("plain", room(), here).await.unwrap();
    assert_eq!(bench.events(), 0);
    shares.addresses(&rooms, "m", "", &urls(&[REDDIT])).await;
    shares.shown_at("m", room(), here).await.unwrap();
    shares.shown_at("m", other(), there).await.unwrap();
    // another event, and one that says it is in another room than it is
    shares.deleted(room(), event_id!("$else")).await.unwrap();
    shares.deleted(room(), there).await.unwrap();
    assert!(bench.gate.ended().is_empty());
    shares.deleted(other(), there).await.unwrap();
    assert_eq!(bench.gate.ended(), [1]);
    assert!(bench.rows().is_empty());
    assert_eq!(bench.events(), 0);
    shares.deleted(room(), here).await.unwrap();
    assert_eq!(bench.gate.ended(), [1]);
}

#[tokio::test]
async fn what_the_gate_did_not_end_is_ended_later_and_old_rows_go() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room()]);
    let rooms = bench.rooms(&[room()]);
    let plain = urls(&[REDDIT]);
    shares.addresses(&rooms, "m", "", &plain).await;
    shares.addresses(&rooms, "n", "", &plain).await;
    shares.shown_at("n", room(), event_id!("$n")).await.unwrap();
    bench.gate.fails(Some(503));
    shares.end("m").await.unwrap();
    assert_eq!(
        bench.rows(),
        [row(1, "m", "", true), row(2, "n", "", false)]
    );
    assert_eq!(shares.sweep().await.unwrap(), 1);
    bench.gate.fails(None);
    assert_eq!(shares.sweep().await.unwrap(), 0);
    assert_eq!(bench.gate.ended(), [1]);
    assert_eq!(bench.rows(), [row(2, "n", "", false)]);
    // the other ran out by itself: nothing to end
    bench
        .db
        .with(|conn| Ok(conn.execute("UPDATE mxbot_shares SET ends = 1", [])?))
        .unwrap();
    assert_eq!(shares.sweep().await.unwrap(), 0);
    assert_eq!((bench.rows().len(), bench.events()), (0, 0));
    assert_eq!(bench.gate.ended(), [1]);
}

#[tokio::test]
async fn the_database_has_no_link_and_no_token() {
    let bench = Bench::closed().await;
    let shares = bench.shares(&[room()]);
    let rooms = bench.rooms(&[room()]);
    shares.addresses(&rooms, "m", "", &urls(&[REDDIT])).await;
    shares.shown_at("m", room(), event_id!("$m")).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.sqlite3");
    bench
        .db
        .with(|conn| Ok(conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])?))
        .unwrap();
    let bytes = std::fs::read(copy).unwrap();
    let has = |text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(has(&ShareGate::id(1)));
    for secret in [
        ShareGate::secret(1).as_str(),
        GATE_TOKEN,
        "~share",
        "reddit",
    ] {
        assert!(!has(secret), "{secret}");
    }
}

#[tokio::test]
async fn errors_name_no_secret_and_no_share() {
    let gate = ShareGate::start().await;
    let config: ShareConfig = toml::from_str(&gate.config(&[])).unwrap();
    let sharing = config.checked().unwrap();
    assert!(!format!("{sharing:?}").contains(GATE_TOKEN));
    gate.fails(Some(500));
    let error = sharing.gate.end("abcdefgh").await.unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "it answered 500 Internal Server Error"
    );
    // nobody listens there (port 9: discard)
    let config: ShareConfig =
        toml::from_str("url = \"http://127.0.0.1:9\"\ntoken = \"hush\"\nrooms = []").unwrap();
    let sharing = config.checked().unwrap();
    let error = format!("{:?}", sharing.gate.end("abcdefgh").await.unwrap_err());
    for hidden in ["abcdefgh", "hush"] {
        assert!(!error.contains(hidden), "{error}");
    }
}

#[tokio::test]
async fn an_answer_that_is_no_share_of_the_site_is_not_used() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let answer = |id: &str, base: &str| json!({"id": id, "base": base, "expires_at": 1});
    let good = "https://a.example.org/~share/secret";
    for (body, ends) in [
        (answer("abc", "https://b.example.org/~share/secret"), 1),
        (answer("abc", "https://a.example.org/"), 1),
        (answer("abc", "https://a.example.org/~share/secret/"), 1),
        (answer("abc", "https://u:p@a.example.org/~share/secret"), 1),
        (answer("abc", "https://a.example.org/~share/secret?a=b"), 1),
        (answer("abc", "javascript:alert(1)"), 1),
        (answer("../v2", good), 0),
        (answer("", good), 0),
        (
            json!({"id": "abc", "base": good, "expires_at": "secret"}),
            0,
        ),
        (json!([]), 0),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(&body))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(ends)
            .mount(&server)
            .await;
        let config = format!("url = \"{}\"\ntoken = \"t\"\nrooms = []", server.uri());
        let config: ShareConfig = toml::from_str(&config).unwrap();
        let made = config
            .checked()
            .unwrap()
            .gate
            .make("a.example.org", None)
            .await;
        let Err(error) = made else {
            panic!("accepted: {body}");
        };
        assert!(!format!("{error:?}").contains("secret"), "{error:?}");
    }
}

#[test]
fn the_configuration_is_checked() {
    let check = |toml: &str| -> Result<Sharing> { toml::from_str::<ShareConfig>(toml)?.checked() };
    let sharing = check(
        "url = \"http://share-gate:8080\"\ntoken = \"t\"\nrooms = [\"!a:example.org\", \"!b\"]",
    )
    .unwrap();
    assert_eq!(sharing.rooms.len(), 2);
    for (url, token, rooms, says) in [
        ("share-gate:8080", "t", "[]", "http"),
        ("nonsense", "t", "[]", "no URL"),
        ("ftp://share-gate", "t", "[]", "http"),
        ("http://user:pw@share-gate", "t", "[]", "credentials"),
        ("http://share-gate/?a=b", "t", "[]", "query"),
        ("http://share-gate", " ", "[]", "token is empty"),
        ("http://share-gate", "hush\\u0001", "[]", "token has"),
        (
            "http://share-gate",
            "t",
            "[\"#a:example.org\"]",
            "no room ID",
        ),
        ("http://share-gate", "t", "[]\nmode = 1", "unknown field"),
    ] {
        let error = check(&format!(
            "url = \"{url}\"\ntoken = \"{token}\"\nrooms = {rooms}"
        ))
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains(says), "{url}\n→ {error}");
        assert!(!error.contains("hush"), "{error}");
    }
    for missing in [
        "url = \"http://a\"\nrooms = []",
        "token = \"t\"\nrooms = []",
    ] {
        assert!(check(missing).is_err());
    }
}
