//! Who asks a bot's website, and in which language ([`lang`]).
//!
//! The house's reverse proxy authenticates the request at the identity provider (forward
//! auth), checks the site's group rule and passes the person on as the neutral X-House-*
//! headers of the edge contract (house-infra `docs/DIRECTORY-CONTRACT.md`), after dropping a
//! client's own copies: `X-House-Uid` (the person's id in the directory), `X-House-User`
//! (their username), `X-House-Groups` (comma separated), and optionally `X-House-Name` and
//! `X-House-Email`. On a shared Docker network other containers could send those headers too,
//! so a request must also carry the proxy's secret in the bot's own header
//! (X-Cleaning-Proxy-Secret, …), which only the proxy knows: [`ProxySecret`], required, at
//! least 32 bytes, compared in constant time.
//!
//! [`ForwardAuth::identify`] turns a request's headers into a [`Visitor`]: a guest (no login,
//! where the website lets guests in) or a [`WebPerson`] with their id, login, name, e-mail
//! and groups. Groups fail closed like [`AllowList`]: an empty list lets nobody in, `"all"`
//! (the string, not a list containing it) everybody with a login, and members of
//! `admin_groups` always get in.
//!
//! The headers carry no Matrix IDs: a website that needs a person's other accounts reads them
//! from the directory's snapshot by [`WebPerson::uid`]. Their house account is
//! [`house_account`] of their login (the username is the house account's localpart).
//!
//! [`site`]: the house bar's link home and the headers of pages and static assets.
//!
//! Framework-free: everything takes an `http::HeaderMap` (axum's is the same type).

use std::fmt;

use anyhow::{bail, Context, Result};
use http::{HeaderMap, HeaderName};
use ruma::{OwnedUserId, UserId};
use subtle::ConstantTimeEq;
use tracing::warn;

use crate::allow::AllowList;

pub mod lang;
pub mod site;

pub const UID_HEADER: &str = "x-house-uid";
pub const USER_HEADER: &str = "x-house-user";
pub const GROUPS_HEADER: &str = "x-house-groups";
pub const NAME_HEADER: &str = "x-house-name";
pub const EMAIL_HEADER: &str = "x-house-email";

// ── The proxy's secret ──────────────────────────────────────────────────────

/// The secret the proxy sends in `header` with every request it passes on.
pub struct ProxySecret {
    header: HeaderName,
    value: Vec<u8>,
}

impl ProxySecret {
    /// The shortest secret accepted, in bytes.
    pub const MIN_LEN: usize = 32;

    /// `value`, sent in `header`; refused when shorter than [`Self::MIN_LEN`] bytes.
    pub fn new(header: &str, value: impl Into<Vec<u8>>) -> Result<ProxySecret> {
        let header = HeaderName::from_bytes(header.as_bytes())
            .with_context(|| format!("{header:?} is not a header name"))?;
        let value = value.into();
        if value.len() < Self::MIN_LEN {
            bail!(
                "the proxy's secret ({header}): at least {} characters",
                Self::MIN_LEN
            );
        }
        Ok(ProxySecret { header, value })
    }

    /// From the environment variable `env` ([`secret_from_env`]).
    pub fn from_env(env: &str, header: &str) -> Result<ProxySecret> {
        ProxySecret::new(header, secret_from_env(env)?)
    }

    pub fn header(&self) -> &HeaderName {
        &self.header
    }

    /// The request carries the secret: compared in constant time.
    pub fn verify(&self, headers: &HeaderMap) -> bool {
        headers
            .get(&self.header)
            .is_some_and(|sent| secret_eq(sent.as_bytes(), &self.value))
    }
}

impl fmt::Debug for ProxySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProxySecret({}: <redacted>)", self.header)
    }
}

/// The proxy's secret from the environment variable `env`: required, so that a website
/// without it stops the bot at its start, not at the first visit, and at least
/// [`ProxySecret::MIN_LEN`] bytes.
pub fn secret_from_env(env: &str) -> Result<String> {
    let value = std::env::var(env).with_context(|| format!("[web] is on but {env} is not set"))?;
    if value.len() < ProxySecret::MIN_LEN {
        bail!("{env}: at least {} characters", ProxySecret::MIN_LEN);
    }
    Ok(value)
}

/// `sent == secret` in constant time (the length aside, which is no secret).
pub fn secret_eq(sent: &[u8], secret: &[u8]) -> bool {
    sent.ct_eq(secret).into()
}

// ── Who asks ────────────────────────────────────────────────────────────────

/// Who may use a website, besides the proxy's own rule.
#[derive(Clone, Debug, Default)]
pub struct Access {
    /// Groups (X-House-Groups) whose members may: `"all"`, a list (empty: nobody), or not
    /// set, which [`ForwardAuth::new`] refuses.
    pub allowed_groups: AllowList<String>,
    /// Groups whose members may always, and count as the website's admins
    /// ([`WebPerson::admin_group`]).
    pub admin_groups: Vec<String>,
    /// Without a login (a proxy that asks for it only from outside the house): a guest.
    pub guests: bool,
}

/// A website's check of the proxy's headers.
#[derive(Debug)]
pub struct ForwardAuth {
    secret: ProxySecret,
    access: Access,
    /// The server part of the house accounts (the bot's own).
    server_name: String,
}

/// Someone the proxy let through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Visitor {
    /// No login, and the website lets guests in ([`Access::guests`]).
    Guest,
    Person(WebPerson),
}

/// A person with a login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPerson {
    /// Their id in the directory (X-House-Uid): the key into its snapshot.
    pub uid: String,
    /// The login name (X-House-User), as sent.
    pub login: String,
    /// X-House-Name, else the login: without control characters, 64 characters at most.
    pub name: String,
    /// X-House-Email; empty without one.
    pub email: String,
    /// X-House-Groups, comma separated.
    pub groups: Vec<String>,
    /// [`house_account`] of the login.
    pub house_account: Option<OwnedUserId>,
    /// In one of [`Access::admin_groups`].
    pub admin_group: bool,
}

/// Why a request is turned away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not through the house's proxy (no or a wrong secret).
    Proxy,
    /// No login or no id (or not one a person can have).
    NoLogin,
    /// In none of the allowed groups.
    NotAllowed,
}

impl ForwardAuth {
    /// `server_name`: the server part of the bot's own Matrix ID, where the house accounts
    /// are. Refuses `allowed_groups` not set; warns when nobody can get in.
    pub fn new(secret: ProxySecret, access: Access, server_name: &str) -> Result<ForwardAuth> {
        if !access.allowed_groups.is_set() {
            bail!(
                "[web] allowed_groups is not set: the groups that may use the website, or \"all\""
            );
        }
        if access.allowed_groups.is_none() && access.admin_groups.is_empty() {
            warn!("[web] allowed_groups is empty: nobody with a login may use the website");
        }
        Ok(ForwardAuth {
            secret,
            access,
            server_name: server_name.to_owned(),
        })
    }

    pub fn access(&self) -> &Access {
        &self.access
    }

    /// Who sent `headers`: the proxy's secret first, then the login and the groups.
    pub fn identify(&self, headers: &HeaderMap) -> Result<Visitor, Refusal> {
        if !self.secret.verify(headers) {
            return Err(Refusal::Proxy);
        }
        let login = header_text(headers, USER_HEADER);
        if login.is_empty() && self.access.guests {
            // The proxy drops a client's own X-House-* headers and lets requests without a
            // login through only where it is set up to (from inside the house).
            return Ok(Visitor::Guest);
        }
        let uid = header_text(headers, UID_HEADER);
        let once = |name: &str| headers.get_all(name).iter().count() == 1;
        if !plain(login) || !plain(uid) || !once(USER_HEADER) || !once(UID_HEADER) {
            return Err(Refusal::NoLogin);
        }
        let groups: Vec<String> = header_text(headers, GROUPS_HEADER)
            .split(',')
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_owned)
            .collect();
        let admin_group = self.access.admin_groups.iter().any(|g| groups.contains(g));
        if !admin_group && !allows(&self.access.allowed_groups, &groups) {
            return Err(Refusal::NotAllowed);
        }
        let email = Some(header_text(headers, EMAIL_HEADER))
            .filter(|e| e.len() <= 254 && !e.chars().any(char::is_control))
            .unwrap_or("")
            .to_owned();
        Ok(Visitor::Person(WebPerson {
            uid: uid.to_owned(),
            login: login.to_owned(),
            name: display_name(headers, login),
            email,
            groups,
            house_account: house_account(login, &self.server_name),
            admin_group,
        }))
    }
}

/// A login or id a person can have: not empty, 128 bytes at most, no control characters.
fn plain(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

/// Fails closed: not set or an empty list, nobody.
fn allows(allowed: &AllowList<String>, groups: &[String]) -> bool {
    match allowed {
        AllowList::Unset => false,
        AllowList::All => true,
        AllowList::Only(set) => groups.iter().any(|g| set.contains(g)),
    }
}

fn display_name(headers: &HeaderMap, login: &str) -> String {
    Some(header_text(headers, NAME_HEADER))
        .filter(|n| !n.is_empty())
        .unwrap_or(login)
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

/// A header as UTF-8 (names and groups may be "Jürgen" or Cyrillic, which
/// `HeaderValue::to_str` refuses), trimmed; "" when absent or not UTF-8.
pub fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
        .map(str::trim)
        .unwrap_or("")
}

/// The house account of a login on `server`: `@<login>:<server>`, lowercased, where the
/// login is a plain localpart (a–z, 0–9 and `._=-/`, 1–64 characters); `None` otherwise.
/// The one rule of both websites.
pub fn house_account(login: &str, server: &str) -> Option<OwnedUserId> {
    // ASCII before lowercasing: Unicode lowercasing maps the Kelvin sign (U+212A) to `k`.
    let login = login.trim();
    if !login.is_ascii() {
        return None;
    }
    let lower = login.to_ascii_lowercase();
    let valid = (1..=64).contains(&lower.len())
        && lower
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._=-/".contains(c));
    valid
        .then(|| UserId::parse(format!("@{lower}:{server}")).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_login_with_a_unicode_lookalike_has_no_house_account() {
        assert_eq!(house_account("\u{212a}im", "house.org"), None); // Kelvin sign, not K
        assert_eq!(
            house_account(" Kim ", "house.org").map(|id| id.to_string()),
            Some("@kim:house.org".to_owned())
        );
    }

    use std::collections::HashSet;

    use http::HeaderValue;

    use super::*;

    const HEADER: &str = "x-test-proxy-secret";
    const SECRET: &str = "a-test-proxy-secret-of-at-least-32-chars";

    fn auth(allowed: AllowList<String>, admin: &[&str], guests: bool) -> ForwardAuth {
        let access = Access {
            allowed_groups: allowed,
            admin_groups: admin.iter().map(|g| g.to_string()).collect(),
            guests,
        };
        ForwardAuth::new(
            ProxySecret::new(HEADER, SECRET).unwrap(),
            access,
            "example.org",
        )
        .unwrap()
    }

    fn only(groups: &[&str]) -> AllowList<String> {
        AllowList::Only(groups.iter().map(|g| g.to_string()).collect::<HashSet<_>>())
    }

    fn request(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            h.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_bytes(value.as_bytes()).unwrap(),
            );
        }
        h
    }

    fn person(visitor: Result<Visitor, Refusal>) -> WebPerson {
        match visitor {
            Ok(Visitor::Person(p)) => p,
            other => panic!("not a person: {other:?}"),
        }
    }

    #[test]
    fn the_secret_is_required_and_at_least_32_bytes() {
        let env = "MXBOT_COMMON_TEST_WEB_SECRET";
        std::env::remove_var(env);
        let missing = ProxySecret::from_env(env, HEADER).unwrap_err();
        assert_eq!(
            missing.to_string(),
            format!("[web] is on but {env} is not set")
        );
        std::env::set_var(env, "x".repeat(31));
        let short = ProxySecret::from_env(env, HEADER).unwrap_err();
        assert_eq!(short.to_string(), format!("{env}: at least 32 characters"));
        std::env::set_var(env, "x".repeat(32));
        assert!(ProxySecret::from_env(env, HEADER).is_ok());
        std::env::remove_var(env);

        assert!(ProxySecret::new(HEADER, "").is_err());
        assert!(ProxySecret::new(HEADER, &b"0123456789abcdef0123456789abcde"[..]).is_err());
        assert!(ProxySecret::new("not a header", SECRET).is_err());
        let secret = ProxySecret::new(HEADER, SECRET).unwrap();
        assert!(!format!("{secret:?}").contains(SECRET));
    }

    #[test]
    fn only_the_exact_secret_in_its_own_header_passes() {
        let secret = ProxySecret::new(HEADER, SECRET).unwrap();
        assert!(secret.verify(&request(&[(HEADER, SECRET)])));
        assert!(!secret.verify(&HeaderMap::new()));
        // Elsewhere, or with a different case in the value.
        assert!(!secret.verify(&request(&[("x-other-proxy-secret", SECRET)])));
        assert!(!secret.verify(&request(&[(HEADER, &SECRET.to_uppercase())])));
        // Wrong in the last byte, a prefix, one byte more, the same length but different.
        let mut last = SECRET.to_owned();
        last.pop();
        assert!(!secret.verify(&request(&[(HEADER, &format!("{last}t"))])));
        assert!(!secret.verify(&request(&[(HEADER, &last)])));
        assert!(!secret.verify(&request(&[(HEADER, &format!("{SECRET}x"))])));
        assert!(!secret.verify(&request(&[(HEADER, &"b".repeat(SECRET.len()))])));
    }

    #[test]
    fn secrets_compare_in_constant_time_through_subtle() {
        // `subtle`'s comparison: every byte is looked at, whichever differs.
        assert!(secret_eq(b"same-secret", b"same-secret"));
        assert!(!secret_eq(b"Xame-secret", b"same-secret"));
        assert!(!secret_eq(b"same-secreX", b"same-secret"));
        assert!(!secret_eq(b"same", b"same-secret"));
        assert!(!secret_eq(b"", b"same-secret"));
        assert!(secret_eq(b"", b""));
    }

    /// A request through the proxy for `alice` (id `u-alice`) with `more` headers.
    fn alice(more: &[(&str, &str)]) -> HeaderMap {
        let mut pairs = vec![
            (HEADER, SECRET),
            (UID_HEADER, "u-alice"),
            (USER_HEADER, "alice"),
        ];
        pairs.extend_from_slice(more);
        request(&pairs)
    }

    #[test]
    fn a_wrong_secret_is_refused_before_anything_else() {
        let site = auth(AllowList::All, &[], true);
        let wrong = "b".repeat(SECRET.len());
        for headers in [
            request(&[
                (UID_HEADER, "u-alice"),
                (USER_HEADER, "alice"),
                (GROUPS_HEADER, "residents"),
            ]),
            request(&[
                (HEADER, &wrong),
                (UID_HEADER, "u-alice"),
                (USER_HEADER, "alice"),
            ]),
            request(&[(HEADER, "short")]),
        ] {
            assert_eq!(site.identify(&headers), Err(Refusal::Proxy));
        }
    }

    #[test]
    fn groups_fail_closed() {
        let with = |groups: &str| alice(&[(GROUPS_HEADER, groups)]);
        // An empty list: nobody, also not someone in every group.
        let nobody = auth(only(&[]), &[], false);
        assert_eq!(
            nobody.identify(&with("residents")),
            Err(Refusal::NotAllowed)
        );
        assert_eq!(nobody.identify(&with("")), Err(Refusal::NotAllowed));
        // A list: one of its groups, exactly; comma separated.
        let residents = auth(only(&["residents"]), &[], false);
        assert!(residents.identify(&with("other, residents ")).is_ok());
        assert_eq!(
            residents.identify(&with("guests,residentsx")),
            Err(Refusal::NotAllowed)
        );
        // the separator of the provider before is no separator any more
        assert_eq!(
            residents.identify(&with("guests|residents")),
            Err(Refusal::NotAllowed)
        );
        assert_eq!(residents.identify(&with("")), Err(Refusal::NotAllowed));
        // "all": everybody with a login.
        assert!(auth(AllowList::All, &[], false).identify(&with("")).is_ok());
        // Admin groups always get in, and are told apart.
        let admins = auth(only(&[]), &["it-admins"], false);
        assert!(person(admins.identify(&with("it-admins"))).admin_group);
        assert_eq!(
            admins.identify(&with("residents")),
            Err(Refusal::NotAllowed)
        );
        let both = auth(only(&["residents"]), &["it-admins"], false);
        assert!(!person(both.identify(&with("residents"))).admin_group);
        // Not set at all: refused at the start.
        let unset = ForwardAuth::new(
            ProxySecret::new(HEADER, SECRET).unwrap(),
            Access::default(),
            "example.org",
        );
        assert!(unset.is_err());
    }

    #[test]
    fn without_a_login_a_guest_where_guests_are_let_in() {
        let no_login = request(&[(HEADER, SECRET), (GROUPS_HEADER, "residents")]);
        let blank = request(&[(HEADER, SECRET), (USER_HEADER, " "), (UID_HEADER, "u-x")]);
        let closed = auth(only(&["residents"]), &[], false);
        assert_eq!(closed.identify(&no_login), Err(Refusal::NoLogin));
        assert_eq!(closed.identify(&blank), Err(Refusal::NoLogin));
        // Guests are not checked for groups: they have none.
        let open = auth(only(&[]), &[], true);
        assert_eq!(open.identify(&no_login), Ok(Visitor::Guest));
        assert_eq!(open.identify(&blank), Ok(Visitor::Guest));
    }

    #[test]
    fn a_login_needs_a_plain_id_and_username_each_once() {
        let site = auth(AllowList::All, &[], true);
        let refused = |pairs: &[(&str, &str)]| {
            let mut all = vec![(HEADER, SECRET)];
            all.extend_from_slice(pairs);
            site.identify(&request(&all))
        };
        // a login without its id, or an id without a login that is not a guest's
        assert_eq!(refused(&[(USER_HEADER, "alice")]), Err(Refusal::NoLogin));
        assert_eq!(
            refused(&[(USER_HEADER, "alice"), (UID_HEADER, " ")]),
            Err(Refusal::NoLogin)
        );
        // values no person has (a tab is the one control character a header takes)
        for odd in ["a\tb".to_owned(), "x".repeat(129)] {
            assert_eq!(
                refused(&[(USER_HEADER, &odd), (UID_HEADER, "u-1")]),
                Err(Refusal::NoLogin)
            );
            assert_eq!(
                refused(&[(USER_HEADER, "alice"), (UID_HEADER, &odd)]),
                Err(Refusal::NoLogin)
            );
        }
        // sent twice: whichever the proxy meant, it is not told apart
        assert_eq!(
            refused(&[
                (UID_HEADER, "u-alice"),
                (UID_HEADER, "u-bob"),
                (USER_HEADER, "alice")
            ]),
            Err(Refusal::NoLogin)
        );
        assert_eq!(
            refused(&[
                (UID_HEADER, "u-alice"),
                (USER_HEADER, "bob"),
                (USER_HEADER, "alice")
            ]),
            Err(Refusal::NoLogin)
        );
    }

    #[test]
    fn a_person_with_their_id_name_email_and_groups() {
        let site = auth(AllowList::All, &[], false);
        let kim = person(site.identify(&request(&[
            (HEADER, SECRET),
            (UID_HEADER, " 0b6f-kim "),
            (USER_HEADER, " Kim "),
            (GROUPS_HEADER, "residents,kitchen-1"),
            (NAME_HEADER, "Kim K."),
            (EMAIL_HEADER, "kim@example.org"),
            // a header that no longer exists says nothing
            ("x-house-matrix-ids", "@kim:matrix.org"),
        ])));
        assert_eq!(kim.uid, "0b6f-kim");
        assert_eq!(kim.login, "Kim");
        assert_eq!(kim.name, "Kim K.");
        assert_eq!(kim.email, "kim@example.org");
        assert_eq!(kim.groups, ["residents", "kitchen-1"]);
        let id = |s: &str| UserId::parse(s).unwrap();
        assert_eq!(kim.house_account, Some(id("@kim:example.org")));
        assert!(!kim.admin_group);

        // No name: the login. Names are UTF-8, not just what `to_str` takes.
        let jurgen = person(site.identify(&request(&[
            (HEADER, SECRET),
            (UID_HEADER, "u-j"),
            (USER_HEADER, "Jürgen Ö"),
            (EMAIL_HEADER, "bad\tmail"),
        ])));
        assert_eq!(jurgen.name, "Jürgen Ö");
        assert_eq!(jurgen.email, "");
        assert_eq!(jurgen.house_account, None);
        let named = person(site.identify(&alice(&[(NAME_HEADER, "Ольга")])));
        assert_eq!(named.name, "Ольга");
    }

    #[test]
    fn logins_become_house_accounts() {
        assert_eq!(
            house_account(" Alice ", "example.org").unwrap().as_str(),
            "@alice:example.org"
        );
        assert_eq!(
            house_account("ann.b-c", "example.org").unwrap().as_str(),
            "@ann.b-c:example.org"
        );
        for odd in ["a b", "", "jürgen", "kim+1", &"x".repeat(65)] {
            assert!(house_account(odd, "example.org").is_none(), "{odd}");
        }
    }
}
