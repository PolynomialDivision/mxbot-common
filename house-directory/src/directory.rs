//! The house directory as the bots read it: a client of its contract (v1, house-infra
//! `docs/DIRECTORY-CONTRACT.md`) and nothing else. The directory is the only reader of the
//! identity provider; a bot sees its snapshot.
//!
//! * [`Directory::snapshot`]: `GET /v1/snapshot` with the bot's bearer token. The consumer
//!   rules are applied once, here ([`parse`]): a known `schema`, `complete`, a `generated_at`
//!   younger than the bot's limit (`stale_after_minutes`, [`Stale`]) and at most
//!   [`CLOCK_SKEW`] ahead of its clock, someone in it, no `id` twice. No redirect is followed;
//!   the token is never logged. A read that breaks a rule is an error and the bot changes
//!   nothing.
//! * [`Directory::set_matrix`]: `PUT /v1/people/{id}/matrix`, the one write (plenum-bot's
//!   token only): a person's linked Matrix accounts and their preferred one.
//!
//! A [`Person`] is the snapshot's person. Their Matrix accounts: the house account (from the
//! username, on the house's server) and the external accounts they proved (`linked`). Where
//! the bots invite and write to them is `preferred`, or the house account when it is null
//! ([`People::contact`]). An account two active people claim counts for nobody (the directory
//! refuses such a link; checked here anyway). Rights (admins) never follow a link: bots take
//! them from the house account only.
//!
//! Groups only say who is in which group; what a group means is the bots' config. An inactive
//! person keeps their groups in the listing, but is a member of nothing here
//! ([`People::members`], [`People::accounts`]).
//!
//! The removal cap of the contract's rule 2 is [`crate::membership::removal_limit`], applied
//! by the bots that remove (plenum-bot's rooms, cleaning-bot's groups).
//!
//! Errors: [`is_outage`] tells a directory that is down or serves an old snapshot (the
//! provider behind it is down) from one that refuses the bot or answers what it cannot read;
//! only the first is another service's outage (`Alive::unavailable`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate};
use ruma::{OwnedUserId, UserId};
use serde::Deserialize;

/// The snapshot schema this client reads.
pub const SCHEMA: u64 = 1;

/// How far a snapshot's `generated_at` may lie ahead of the bot's clock.
pub const CLOCK_SKEW: Duration = Duration::from_secs(60);

/// The `[directory]` table.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct DirectoryConfig {
    /// The house directory's base URL on the internal network, e.g.
    /// "http://house-directory:8080" (the contract's paths go below it).
    pub url: String,
    /// Environment variable with the bot's bearer token.
    #[serde(default = "default_token_env")]
    pub token_env: String,
    /// How often a bot reads it again.
    #[serde(default = "default_refresh_minutes")]
    pub refresh_minutes: u64,
    /// The oldest snapshot (by its `generated_at`) a bot acts on: no invitations, no
    /// removals, no rights from groups after that.
    #[serde(default = "default_stale_after_minutes")]
    pub stale_after_minutes: u64,
}

fn default_token_env() -> String {
    "DIRECTORY_TOKEN".to_owned()
}

fn default_refresh_minutes() -> u64 {
    15
}

fn default_stale_after_minutes() -> u64 {
    60
}

impl DirectoryConfig {
    pub fn refresh(&self) -> Duration {
        Duration::from_secs(self.refresh_minutes.max(1) * 60)
    }

    /// At least two refreshes, so one failed read does not make the data stale.
    pub fn stale_after(&self) -> Duration {
        Duration::from_secs(self.stale_after_minutes * 60).max(self.refresh() * 2)
    }
}

/// One person of the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    /// The person's permanent id (the provider's user id, the OIDC `sub`). Opaque.
    pub id: String,
    /// Permanent, unique, lower case: the localpart of their house account. The key for what a
    /// bot keeps about a person.
    pub username: String,
    /// The name shown for them, trimmed; empty when the directory has none.
    pub name: String,
    pub email: Option<String>,
    /// Enabled and not expired. Inactive people are in [`People::all`] only.
    pub active: bool,
    pub groups: BTreeSet<String>,
    /// The last day of their stay, when an admin set one: read as it is, never acted on here.
    pub stay_until: Option<NaiveDate>,
    pub matrix: Matrix,
}

/// A person's Matrix accounts, as the snapshot gives them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matrix {
    /// Their account on the house's server (from the username). It may not exist yet: the
    /// homeserver makes it at the first login.
    pub house: OwnedUserId,
    /// External accounts they proved to own (plenum-bot's linking), in their order.
    pub linked: Vec<OwnedUserId>,
    /// Where they want to be addressed: one of `linked`, or `None` for the house account.
    pub preferred: Option<OwnedUserId>,
}

impl Person {
    /// The house account first, then the linked ones.
    pub fn accounts(&self) -> impl Iterator<Item = &OwnedUserId> {
        std::iter::once(&self.matrix.house).chain(&self.matrix.linked)
    }
}

/// Where the bots invite and write to a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Contact {
    /// Their preferred account, or their house account when they prefer none.
    Chosen(OwnedUserId),
    /// What they prefer cannot be used (the directory should never serve that): nobody new is
    /// invited for them, and the admins are told.
    Invalid(Invalid),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Not one of their linked accounts.
    NotTheirs,
    /// Another active person claims it too.
    Conflict,
}

impl Contact {
    pub fn account(&self) -> Option<&UserId> {
        match self {
            Contact::Chosen(id) => Some(id),
            Contact::Invalid(_) => None,
        }
    }
}

/// Everyone in one snapshot, with who owns which account.
#[derive(Clone, Debug, Default)]
pub struct People {
    all: Vec<Person>,
    /// Account → the active people claiming it (more than one: a conflict).
    claims: HashMap<OwnedUserId, Vec<usize>>,
}

impl People {
    pub fn new(all: Vec<Person>) -> Self {
        let mut claims: HashMap<OwnedUserId, Vec<usize>> = HashMap::new();
        for (i, person) in all.iter().enumerate().filter(|(_, p)| p.active) {
            for account in person.accounts() {
                claims.entry(account.clone()).or_default().push(i);
            }
        }
        Self { all, claims }
    }

    /// Everyone, inactive people too.
    pub fn all(&self) -> &[Person] {
        &self.all
    }

    pub fn active(&self) -> impl Iterator<Item = &Person> {
        self.all.iter().filter(|p| p.active)
    }

    pub fn by_id(&self, id: &str) -> Option<&Person> {
        self.all.iter().find(|p| p.id == id)
    }

    pub fn by_username(&self, username: &str) -> Option<&Person> {
        self.all.iter().find(|p| p.username == username)
    }

    /// The one active person whose account this is; nobody's when two claim it.
    pub fn owner_of(&self, account: &UserId) -> Option<&Person> {
        match self.claims.get(account).map(Vec::as_slice) {
            Some([one]) => Some(&self.all[*one]),
            _ => None,
        }
    }

    /// The active people claiming `account` (none, one, or a conflict's several).
    pub fn claimants<'a>(&'a self, account: &UserId) -> impl Iterator<Item = &'a Person> + 'a {
        self.claims
            .get(account)
            .into_iter()
            .flatten()
            .map(|i| &self.all[*i])
    }

    pub fn is_conflict(&self, account: &UserId) -> bool {
        self.claims.get(account).is_some_and(|c| c.len() > 1)
    }

    /// Accounts two or more active people claim, with their usernames, sorted.
    pub fn conflicts(&self) -> BTreeMap<OwnedUserId, Vec<&str>> {
        self.claims
            .iter()
            .filter(|(_, c)| c.len() > 1)
            .map(|(a, c)| {
                let mut names: Vec<&str> =
                    c.iter().map(|i| self.all[*i].username.as_str()).collect();
                names.sort_unstable();
                (a.clone(), names)
            })
            .collect()
    }

    /// The person's accounts that count: not claimed by anyone else (none when inactive).
    pub fn accounts<'a>(&'a self, person: &'a Person) -> impl Iterator<Item = &'a UserId> {
        person
            .accounts()
            .filter(move |a| person.active && !self.is_conflict(a))
            .map(|a| a.as_ref())
    }

    /// Where to invite and write to `person`.
    pub fn contact(&self, person: &Person) -> Contact {
        let id = match &person.matrix.preferred {
            None => &person.matrix.house,
            Some(id) if person.matrix.linked.contains(id) => id,
            Some(_) => return Contact::Invalid(Invalid::NotTheirs),
        };
        if self.is_conflict(id) {
            Contact::Invalid(Invalid::Conflict)
        } else {
            Contact::Chosen(id.clone())
        }
    }

    /// The active members of `group`.
    pub fn members<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a Person> {
        self.active().filter(move |p| p.groups.contains(group))
    }
}

/// One snapshot that passed the consumer rules.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub people: People,
    /// Every group that exists, whether anyone is in it or not.
    pub groups: BTreeSet<String>,
    /// When the provider read behind it finished (the contract's `generated_at`).
    pub generated_at: SystemTime,
}

impl Snapshot {
    /// Whether the group exists (an unknown group is a typo or a broken directory; a bot
    /// leaves what follows it alone).
    pub fn has_group(&self, group: &str) -> bool {
        self.groups.contains(group)
    }

    /// Zero for a time ahead of `now` ([`parse`] lets at most [`CLOCK_SKEW`] through).
    pub fn age(&self, now: SystemTime) -> Duration {
        now.duration_since(self.generated_at).unwrap_or_default()
    }

    /// Too old to act on ([`DirectoryConfig::stale_after`]).
    pub fn is_stale(&self, cfg: &DirectoryConfig, now: SystemTime) -> bool {
        self.age(now) > cfg.stale_after()
    }
}

/// A snapshot older than the bot's limit: the directory has not read the provider since (an
/// outage of the provider, [`is_outage`]).
#[derive(Debug)]
pub struct Stale {
    pub age: Duration,
    pub limit: Duration,
}

impl fmt::Display for Stale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the directory's snapshot is {} minutes old (the limit is {})",
            self.age.as_secs() / 60,
            self.limit.as_secs() / 60
        )
    }
}

impl std::error::Error for Stale {}

#[derive(Deserialize)]
struct WireHead {
    schema: serde_json::Value,
}

#[derive(Deserialize)]
struct Wire {
    generated_at: String,
    complete: bool,
    groups: Vec<String>,
    people: Vec<WirePerson>,
}

#[derive(Deserialize)]
struct WirePerson {
    id: String,
    username: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    active: bool,
    groups: Vec<String>,
    #[serde(default)]
    stay_until: Option<String>,
    /// Missing in the minimal view: a bot needs the full one.
    #[serde(default)]
    matrix: Option<WireMatrix>,
}

#[derive(Deserialize)]
struct WireMatrix {
    house: OwnedUserId,
    #[serde(default)]
    linked: Vec<OwnedUserId>,
    #[serde(default)]
    preferred: Option<OwnedUserId>,
}

/// A snapshot body, by the consumer rules: schema [`SCHEMA`], `complete`, not older than
/// `max_age` at `now` ([`Stale`]) nor more than [`CLOCK_SKEW`] ahead of it, people in it and
/// someone active, every id and username once, every person with their Matrix accounts (the
/// full view), every date and Matrix ID well-formed. Anything else is an error, never a part.
pub fn parse(body: &[u8], max_age: Duration, now: SystemTime) -> Result<Snapshot> {
    let head: WireHead = serde_json::from_slice(body).context("the directory's snapshot")?;
    if head.schema.as_u64() != Some(SCHEMA) {
        bail!(
            "the directory's snapshot has schema {}; this bot reads {SCHEMA}",
            head.schema
        );
    }
    let wire: Wire = serde_json::from_slice(body).context("the directory's snapshot")?;
    if !wire.complete {
        bail!("the directory's snapshot is not complete");
    }
    let generated_at = DateTime::parse_from_rfc3339(&wire.generated_at)
        .with_context(|| format!("the snapshot's generated_at {:?}", wire.generated_at))?;
    let generated_at = SystemTime::from(generated_at);
    if generated_at > now + CLOCK_SKEW {
        bail!(
            "the directory's snapshot is from the future (generated_at {}); is a clock wrong?",
            wire.generated_at
        );
    }
    let age = now.duration_since(generated_at).unwrap_or_default();
    if age > max_age {
        return Err(Stale {
            age,
            limit: max_age,
        }
        .into());
    }
    if wire.people.is_empty() {
        bail!("the directory's snapshot names nobody");
    }
    let (mut ids, mut usernames) = (HashSet::new(), HashSet::new());
    let mut people = Vec::with_capacity(wire.people.len());
    for p in wire.people {
        if p.id.trim().is_empty() || p.username.trim().is_empty() {
            bail!("the directory's snapshot has a person without id or username");
        }
        if !ids.insert(p.id.clone()) || !usernames.insert(p.username.clone()) {
            bail!("the directory's snapshot names {} twice", p.username);
        }
        let Some(matrix) = p.matrix else {
            bail!("the directory's snapshot has no Matrix accounts (a token of the minimal view?)");
        };
        let stay_until = p
            .stay_until
            .map(|d| {
                NaiveDate::parse_from_str(&d, "%Y-%m-%d")
                    .with_context(|| format!("{}'s stay_until {d:?}", p.username))
            })
            .transpose()?;
        people.push(Person {
            id: p.id,
            username: p.username,
            name: p.name.unwrap_or_default().trim().to_owned(),
            email: p.email.filter(|e| !e.trim().is_empty()),
            active: p.active,
            groups: p.groups.into_iter().collect(),
            stay_until,
            matrix: Matrix {
                house: matrix.house,
                linked: matrix.linked,
                preferred: matrix.preferred,
            },
        });
    }
    if !people.iter().any(|p| p.active) {
        bail!("the directory's snapshot has nobody active");
    }
    Ok(Snapshot {
        people: People::new(people),
        groups: wire.groups.into_iter().collect(),
        generated_at,
    })
}

/// What the directory made of a [`Directory::set_matrix`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    Done,
    /// 404: no such person.
    UnknownPerson,
    /// 409: an account is linked to another person, or on the house's server.
    Conflict,
    /// 422: the preferred account is not one of the linked ones.
    PreferredNotLinked,
}

/// A client of the house directory.
pub struct Directory {
    cfg: DirectoryConfig,
    token: String,
    http: reqwest::Client,
}

impl Directory {
    /// The client for `cfg`. Fails without a token in `token_env`.
    pub fn new(cfg: &DirectoryConfig) -> Result<Self> {
        let token = std::env::var(&cfg.token_env)
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .with_context(|| format!("no directory token in {}", cfg.token_env))?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("the directory's HTTP client")?;
        Ok(Self {
            cfg: cfg.clone(),
            token,
            http,
        })
    }

    pub fn config(&self) -> &DirectoryConfig {
        &self.cfg
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.cfg.url.trim_end_matches('/'))
    }

    /// The snapshot, by the consumer rules ([`parse`]).
    pub async fn snapshot(&self) -> Result<Snapshot> {
        let answer = self
            .http
            .get(self.url("v1/snapshot"))
            .bearer_auth(&self.token)
            .send()
            .await
            .context("reading the directory")?
            .error_for_status()
            .context("reading the directory")?;
        if answer.status() != reqwest::StatusCode::OK {
            bail!("the directory answered {} (no snapshot)", answer.status());
        }
        let body = answer.bytes().await.context("reading the directory")?;
        parse(&body, self.cfg.stale_after(), SystemTime::now())
    }

    /// Replace `person`'s linked accounts and their preferred one (`None`: the house account).
    pub async fn set_matrix(
        &self,
        person: &str,
        linked: &[OwnedUserId],
        preferred: Option<&UserId>,
    ) -> Result<Written> {
        let url = self.url(&format!("v1/people/{}/matrix", percent_encode(person)));
        let answer = self
            .http
            .put(url)
            .bearer_auth(&self.token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({"linked": linked, "preferred": preferred}).to_string())
            .send()
            .await
            .context("writing to the directory")?;
        Ok(match answer.status().as_u16() {
            200 | 204 => Written::Done,
            404 => Written::UnknownPerson,
            409 => Written::Conflict,
            422 => Written::PreferredNotLinked,
            _ => {
                answer
                    .error_for_status()
                    .context("writing to the directory")?;
                bail!("the directory answered the write with a redirect");
            }
        })
    }
}

/// Percent-encoding of a path segment (all but the unreserved characters).
fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Whether a directory error is an outage, not a fault of the bot or its config: the
/// directory could not be reached, timed out, broke off, answered 5xx (503 before its first
/// complete read) or 429, or serves a snapshot older than the bot's limit ([`Stale`]: the
/// provider behind it is down). Everything else is no outage: a refusal (401/403), a wrong URL
/// (404, a redirect), an answer the bot cannot read (another schema) or one that breaks the
/// rules. A bot reports an outage as `Alive::unavailable` and the rest as `Alive::failed`.
pub fn is_outage(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        if e.is::<Stale>() {
            return true;
        }
        e.downcast_ref::<reqwest::Error>()
            .is_some_and(|e| match e.status() {
                Some(status) => {
                    status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                }
                None => e.is_connect() || e.is_timeout() || e.is_request() || e.is_body(),
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const NOW: u64 = 1_800_000_000;

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(NOW)
    }

    fn rfc3339(secs_ago: i64) -> String {
        DateTime::from_timestamp(NOW as i64 - secs_ago, 0)
            .unwrap()
            .to_rfc3339()
    }

    fn id(s: &str) -> OwnedUserId {
        UserId::parse(s).unwrap()
    }

    fn person(name: &str, groups: &[&str]) -> Value {
        json!({
            "id": format!("id-{name}"), "username": name, "name": null, "email": null,
            "active": true, "groups": groups, "stay_until": null,
            "matrix": {"house": format!("@{name}:house.org"), "linked": [], "preferred": null},
            "derived": {}
        })
    }

    fn body(people: Vec<Value>) -> Value {
        json!({
            "schema": 1, "generated_at": rfc3339(60), "provider": "test", "complete": true,
            "groups": ["kitchen-floor-1", "residents"], "people": people
        })
    }

    fn read(body: &Value) -> Result<Snapshot> {
        parse(
            body.to_string().as_bytes(),
            Duration::from_secs(3600),
            now(),
        )
    }

    #[test]
    fn a_snapshot_maps_onto_people() {
        let mut anna = person("anna", &["kitchen-floor-1", "residents"]);
        anna["name"] = json!(" Anna Example ");
        anna["email"] = json!("anna@example.org");
        anna["stay_until"] = json!("2026-11-30");
        anna["matrix"] = json!({"house": "@anna:house.org", "linked": ["@anna:matrix.org"],
                                "preferred": "@anna:matrix.org"});
        let mut gone = person("gone", &["residents"]);
        gone["active"] = json!(false);
        let s = read(&body(vec![anna, person("ben", &[]), gone])).unwrap();
        assert_eq!(s.generated_at, now() - Duration::from_secs(60));
        assert_eq!(s.age(now()), Duration::from_secs(60));
        assert!(s.has_group("residents") && !s.has_group("finance"));
        let anna = s.people.by_username("anna").unwrap();
        assert_eq!(anna.id, "id-anna");
        assert_eq!(anna.name, "Anna Example");
        assert_eq!(anna.email.as_deref(), Some("anna@example.org"));
        assert_eq!(anna.stay_until, NaiveDate::from_ymd_opt(2026, 11, 30));
        assert_eq!(
            anna.accounts().cloned().collect::<Vec<_>>(),
            [id("@anna:house.org"), id("@anna:matrix.org")]
        );
        assert_eq!(s.people.by_id("id-ben").unwrap().name, "");
        // an inactive person keeps their groups in the listing but is in nothing here
        let gone = s.people.by_username("gone").unwrap();
        assert!(gone.groups.contains("residents"));
        assert_eq!(s.people.accounts(gone).count(), 0);
        assert_eq!(
            s.people
                .members("residents")
                .map(|p| p.username.as_str())
                .collect::<Vec<_>>(),
            ["anna"]
        );
        assert!(s.people.owner_of(&id("@gone:house.org")).is_none());
    }

    #[test]
    fn the_consumer_rules_refuse_what_they_must() {
        let good = body(vec![person("anna", &["residents"])]);
        assert!(read(&good).is_ok());
        let with = |key: &str, value: Value| {
            let mut b = good.clone();
            b[key] = value;
            b
        };
        let error = |b: &Value| format!("{:#}", read(b).unwrap_err());
        // an unknown or missing schema: refused before anything else is read
        for schema in [json!(2), json!("1"), json!(null), json!(0)] {
            assert!(
                error(&with("schema", schema.clone())).contains("schema"),
                "{schema}"
            );
        }
        assert!(error(&json!({"schema": 2, "another": "shape"})).contains("schema 2"));
        assert!(error(&json!({"people": []})).contains("schema"));
        assert!(error(&with("complete", json!(false))).contains("not complete"));
        assert!(error(&with("people", json!([]))).contains("nobody"));
        let mut inactive = person("anna", &["residents"]);
        inactive["active"] = json!(false);
        assert!(error(&with("people", json!([inactive]))).contains("nobody active"));
        // ids and usernames once, never empty
        let mut twin = person("ben", &[]);
        twin["id"] = json!("id-anna");
        assert!(error(&with("people", json!([person("anna", &[]), twin]))).contains("twice"));
        let mut twin = person("ben", &[]);
        twin["username"] = json!("anna");
        assert!(error(&with("people", json!([person("anna", &[]), twin]))).contains("twice"));
        let mut blank = person("anna", &[]);
        blank["id"] = json!(" ");
        assert!(read(&with("people", json!([blank]))).is_err());
        // the minimal view has no Matrix accounts: not enough for a bot
        let mut minimal = person("anna", &[]);
        minimal.as_object_mut().unwrap().remove("matrix");
        assert!(error(&with("people", json!([minimal]))).contains("minimal view"));
        // malformed values break the whole read, never a part of it
        let mut bad_id = person("anna", &[]);
        bad_id["matrix"]["linked"] = json!(["not an id"]);
        assert!(read(&with("people", json!([bad_id]))).is_err());
        let mut bad_date = person("anna", &[]);
        bad_date["stay_until"] = json!("30.11.2026");
        assert!(read(&with("people", json!([bad_date]))).is_err());
        assert!(read(&with("generated_at", json!("yesterday"))).is_err());
        // garbage
        assert!(parse(b"<html>", Duration::from_secs(60), now()).is_err());
    }

    #[test]
    fn a_snapshot_older_than_the_limit_is_stale_and_an_outage() {
        let mut b = body(vec![person("anna", &[])]);
        b["generated_at"] = json!(rfc3339(3601));
        let e = read(&b).unwrap_err();
        assert!(e.is::<Stale>(), "{e:#}");
        assert!(is_outage(&e), "{e:#}");
        assert!(e.to_string().contains("60 minutes old"), "{e}");
        b["generated_at"] = json!(rfc3339(3600));
        assert!(read(&b).is_ok());
        // a clock a little ahead of ours: new
        b["generated_at"] = json!(rfc3339(-60));
        assert_eq!(read(&b).unwrap().age(now()), Duration::ZERO);
        // further ahead: refused, and no outage (a clock is wrong)
        b["generated_at"] = json!(rfc3339(-61));
        let e = read(&b).unwrap_err();
        assert!(e.to_string().contains("from the future"), "{e}");
        assert!(!is_outage(&e), "{e:#}");
    }

    /// `tests/fixtures/directory-contract/`: what the contract says of each file, and why it is
    /// refused here.
    #[test]
    fn the_contract_s_shared_vectors() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/directory-contract");
        let clock = SystemTime::from(DateTime::parse_from_rfc3339("2026-12-06T12:01:00Z").unwrap());
        let body =
            |name: &str| std::fs::read(dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let parse = |body: &[u8]| parse(body, Duration::from_secs(300), clock);
        let refused = |name: &str| parse(&body(name)).expect_err(name);

        let full = parse(&body("full.json")).unwrap();
        assert_eq!(
            full.people
                .all()
                .iter()
                .map(|p| (p.username.as_str(), p.active))
                .collect::<Vec<_>>(),
            [
                ("anna", true),
                ("ben", true),
                ("carla", true),
                ("dora", false)
            ]
        );
        // Accepted by the contract, but too little for a bot, which writes to people's Matrix
        // accounts: its token needs a view with them.
        let e = refused("minimal.json");
        assert!(e.to_string().contains("minimal view"), "{e}");

        assert!(refused("stale.json").is::<Stale>());
        for (name, why) in [
            ("unknown-schema.json", "schema 2"),
            ("incomplete.json", "not complete"),
            ("empty-people.json", "names nobody"),
            ("from-the-future.json", "from the future"),
        ] {
            let e = refused(name);
            assert!(e.to_string().contains(why), "{name}: {e}");
        }
        // The minimal view as well; with everyone's accounts, the id twice is what is wrong.
        refused("duplicate-id.json");
        let mut twice: Value = serde_json::from_slice(&body("duplicate-id.json")).unwrap();
        for person in twice["people"].as_array_mut().unwrap() {
            let house = format!("@{}:example.org", person["username"].as_str().unwrap());
            person["matrix"] = json!({"house": house});
        }
        let e = parse(twice.to_string().as_bytes()).unwrap_err();
        assert!(e.to_string().contains("twice"), "{e}");

        // a file added to the copy needs its line above
        let files = std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap().path());
        let json = files.filter(|f| f.extension().is_some_and(|x| x == "json"));
        assert_eq!(json.count(), 8);
    }

    #[test]
    fn the_config_and_its_limits() {
        let c: DirectoryConfig = toml::from_str("url = 'http://directory:8080'").unwrap();
        assert_eq!(c.token_env, "DIRECTORY_TOKEN");
        assert_eq!(c.refresh(), Duration::from_secs(900));
        assert_eq!(c.stale_after(), Duration::from_secs(3600));
        let mut short = c.clone();
        short.stale_after_minutes = 1;
        assert_eq!(short.stale_after(), Duration::from_secs(1800));
        // the provider's config from before the house directory is refused at the start
        assert!(toml::from_str::<DirectoryConfig>(
            "provider = 'authentik'\napi_url = 'https://login.example.org/api/v3'"
        )
        .is_err());
        assert!(toml::from_str::<DirectoryConfig>(
            "url = 'http://directory:8080'\nmatrix_ids_attribute = 'x'"
        )
        .is_err());
    }

    #[test]
    fn the_contact_is_the_preferred_account_or_the_house_account() {
        let p = |name: &str, linked: &[&str], preferred: Option<&str>| {
            let mut v = person(name, &[]);
            v["matrix"]["linked"] = json!(linked);
            v["matrix"]["preferred"] = json!(preferred);
            v
        };
        let s = read(&body(vec![
            p("a", &[], None),
            p("b", &["@b:matrix.org"], Some("@b:matrix.org")),
            p("c", &["@c:matrix.org"], None),
            p("d", &[], Some("@d:matrix.org")),
            p("e", &["@shared:matrix.org"], Some("@shared:matrix.org")),
            p("f", &["@shared:matrix.org"], None),
        ]))
        .unwrap();
        let contact = |u: &str| s.people.contact(s.people.by_username(u).unwrap());
        assert_eq!(contact("a"), Contact::Chosen(id("@a:house.org")));
        assert_eq!(contact("b"), Contact::Chosen(id("@b:matrix.org")));
        assert_eq!(contact("c"), Contact::Chosen(id("@c:house.org")));
        assert_eq!(contact("d"), Contact::Invalid(Invalid::NotTheirs));
        assert_eq!(contact("e"), Contact::Invalid(Invalid::Conflict));
        assert_eq!(contact("b").account(), Some(id("@b:matrix.org").as_ref()));
        assert_eq!(contact("d").account(), None);
        // an account two claim counts for nobody
        assert!(s.people.owner_of(&id("@shared:matrix.org")).is_none());
        assert_eq!(
            s.people.conflicts().into_iter().collect::<Vec<_>>(),
            [(id("@shared:matrix.org"), vec!["e", "f"])]
        );
        let f = s.people.by_username("f").unwrap();
        assert_eq!(
            s.people.accounts(f).collect::<Vec<_>>(),
            [&*id("@f:house.org")]
        );
        assert_eq!(
            s.people
                .claimants(&id("@shared:matrix.org"))
                .map(|p| p.username.as_str())
                .collect::<Vec<_>>(),
            ["e", "f"]
        );
        assert_eq!(
            s.people.owner_of(&id("@b:matrix.org")).unwrap().username,
            "b"
        );
    }

    fn client(url: String, token_env: &str) -> Directory {
        std::env::set_var(token_env, " secret\n");
        let c: DirectoryConfig =
            toml::from_str(&format!("url = '{url}/'\ntoken_env = '{token_env}'")).unwrap();
        Directory::new(&c).unwrap()
    }

    #[tokio::test]
    async fn reads_with_its_token_and_follows_no_redirect() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let mut answer = body(vec![person("anna", &["residents"])]);
        answer["generated_at"] = json!(chrono::Utc::now().to_rfc3339());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/snapshot"))
            .and(header("authorization", "Bearer secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let dir = client(server.uri(), "HOUSE_DIRECTORY_TEST_READ");
        let s = dir.snapshot().await.unwrap();
        assert_eq!(s.people.all().len(), 1);

        // a redirect is an error, and its target is never asked
        let moved = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/snapshot"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
            .mount(&moved)
            .await;
        Mock::given(method("GET"))
            .and(path("/elsewhere"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .expect(0)
            .mount(&moved)
            .await;
        let e = client(moved.uri(), "HOUSE_DIRECTORY_TEST_READ")
            .snapshot()
            .await
            .unwrap_err();
        assert!(e.to_string().contains("302"), "{e:#}");
        assert!(!is_outage(&e));

        // no token: no client
        let c: DirectoryConfig =
            toml::from_str("url = 'http://x'\ntoken_env = 'HOUSE_DIRECTORY_TEST_NONE'").unwrap();
        assert!(Directory::new(&c).is_err());
    }

    #[tokio::test]
    async fn an_outage_is_told_apart_from_a_refusal_or_an_unreadable_answer() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let read = |status: u16, body: &'static str| async move {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
            client(server.uri(), "HOUSE_DIRECTORY_TEST_OUTAGE")
                .snapshot()
                .await
                .unwrap_err()
        };
        // 503: the directory has never had a complete snapshot
        for status in [500, 502, 503, 504, 429] {
            let e = read(status, "").await;
            assert!(is_outage(&e), "{status}: {e:#}");
        }
        for status in [400, 401, 403, 404] {
            let e = read(status, "").await;
            assert!(!is_outage(&e), "{status}: {e:#}");
        }
        let e = read(200, r#"{"schema": 2}"#).await;
        assert!(!is_outage(&e), "{e:#}");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let e = client(
            format!("http://127.0.0.1:{port}"),
            "HOUSE_DIRECTORY_TEST_OUTAGE",
        )
        .snapshot()
        .await
        .unwrap_err();
        assert!(is_outage(&e), "{e:#}");
        assert!(!is_outage(&anyhow::anyhow!(
            "the directory's snapshot names nobody"
        )));
    }

    #[tokio::test]
    async fn the_write_replaces_a_person_s_links() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/v1/people/a%2Fb%20c/matrix"))
            .and(header("authorization", "Bearer secret"))
            .and(body_json(
                json!({"linked": ["@anna:matrix.org"], "preferred": "@anna:matrix.org"}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/people/id-ben/matrix"))
            .and(body_json(json!({"linked": [], "preferred": null})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        for (person, status) in [("gone", 404), ("taken", 409), ("wrong", 422), ("down", 500)] {
            Mock::given(method("PUT"))
                .and(path(format!("/v1/people/{person}/matrix")))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
        }
        let dir = client(server.uri(), "HOUSE_DIRECTORY_TEST_WRITE");
        let anna = id("@anna:matrix.org");
        let write = |person: &'static str| {
            let (dir, anna) = (&dir, anna.clone());
            async move {
                dir.set_matrix(person, std::slice::from_ref(&anna), Some(&anna))
                    .await
            }
        };
        assert_eq!(write("a/b c").await.unwrap(), Written::Done);
        assert_eq!(
            dir.set_matrix("id-ben", &[], None).await.unwrap(),
            Written::Done
        );
        assert_eq!(write("gone").await.unwrap(), Written::UnknownPerson);
        assert_eq!(write("taken").await.unwrap(), Written::Conflict);
        assert_eq!(write("wrong").await.unwrap(), Written::PreferredNotLinked);
        let e = write("down").await.unwrap_err();
        assert!(is_outage(&e), "{e:#}");
    }
}
