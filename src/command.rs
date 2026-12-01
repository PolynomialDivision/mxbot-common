//! Chat commands from a static table: parsing, help, and who may run them.
//!
//! A bot describes its commands once, as a `const` [`Commands`] table of
//! [`Spec`]s, and keeps its own typed command enum and handlers.
//! [`Commands::parse`] says which spec a message invokes; [`Commands::help`]
//! writes the help from the same table, so the two cannot drift apart.
//!
//! Two shapes:
//!   * a family, `!garbage <verb> …` ([`Commands::family`]): a spec named `""`
//!     is the family word alone, and an unknown verb is
//!     [`Parsed::Unknown`], for the bot to answer;
//!   * flat heads, `!today`, `!week` ([`Commands::flat`]): an unknown head is
//!     [`Parsed::NotOurs`]. Bots share rooms, and one bot's command is unknown
//!     to the next, so only a bot's own family answers what it does not know.
//!
//! Head and verb are compared ASCII case-insensitively unless the table says
//! [`Commands::case_sensitive`] or [`Commands::unicode_case`]. What follows the
//! verb is left to the bot ([`Invocation::rest`]).
//!
//! A message holds one command, from its first word, unless the table says
//! [`Commands::each_line`] or [`Commands::continued_lines`] ([`Commands::split`]).
//! Where a bot takes commands without `!` (its private chats), it reads them
//! with [`Commands::parse_unprefixed_as`].

use std::borrow::Cow;

use crate::format;

/// Who may run a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Everyone,
    /// Admins; others are refused ([`Parsed::Refused`]), for the bot to answer.
    Admin,
    /// Admins; others are ignored ([`Parsed::NotOurs`]), as if the command did
    /// not exist.
    AdminSilent,
}

/// How heads and verbs are compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// `!Garbage Next` is `!garbage next` (ASCII letters only).
    Insensitive,
    /// Only the spelling in the table counts.
    Sensitive,
    /// `!deals LÖSCHEN` is `!deals löschen`: compared in Unicode lower case.
    Unicode,
}

impl Case {
    fn eq(self, written: &str, name: &str) -> bool {
        match self {
            Case::Insensitive => written.eq_ignore_ascii_case(name),
            Case::Sensitive => written == name,
            Case::Unicode => written == name || written.to_lowercase() == name.to_lowercase(),
        }
    }
}

/// How many commands one message holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lines {
    One,
    Each,
    Continued,
}

/// One command: its name, the words that mean the same, and its help line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// The verb in a family (`"next"` for `!garbage next`, `""` for `!garbage`
    /// alone), or the head without `!` (`"today"`).
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Shown after the command in the help: `"[hours]"`, `"<topic>"`.
    pub usage: &'static str,
    pub emoji: &'static str,
    pub help: &'static str,
    pub access: Access,
    /// Runs, but is not listed in the help.
    pub hidden: bool,
    /// Only with `!`, also where the table reads commands without one
    /// ([`Commands::parse_unprefixed_as`]).
    pub prefixed: bool,
}

impl Spec {
    pub const fn new(name: &'static str, emoji: &'static str, help: &'static str) -> Self {
        Self {
            name,
            aliases: &[],
            usage: "",
            emoji,
            help,
            access: Access::Everyone,
            hidden: false,
            prefixed: false,
        }
    }

    pub const fn aliases(self, aliases: &'static [&'static str]) -> Self {
        Self { aliases, ..self }
    }

    pub const fn usage(self, usage: &'static str) -> Self {
        Self { usage, ..self }
    }

    pub const fn admin(self) -> Self {
        Self {
            access: Access::Admin,
            ..self
        }
    }

    pub const fn admin_silent(self) -> Self {
        Self {
            access: Access::AdminSilent,
            ..self
        }
    }

    pub const fn hidden(self) -> Self {
        Self {
            hidden: true,
            ..self
        }
    }

    /// Counts only with `!`: where the table reads commands without one
    /// ([`Commands::parse_unprefixed_as`]), the bare word is no command.
    pub const fn prefixed(self) -> Self {
        Self {
            prefixed: true,
            ..self
        }
    }

    fn answers_to(&self, word: &str, case: Case) -> bool {
        case.eq(word, self.name) || self.aliases.iter().any(|alias| case.eq(word, alias))
    }
}

/// What a message is, for one bot's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed<'a> {
    /// A command of the table that the sender may run.
    Run(Invocation<'a>),
    /// A command for admins ([`Access::Admin`]) from someone else.
    Refused(&'static Spec),
    /// The bot's family with a verb it does not know (`""`: the family word
    /// alone, and the table has no spec for that), as written.
    Unknown(&'a str),
    /// Not a command of this bot: stay silent.
    NotOurs,
}

/// A recognised command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invocation<'a> {
    pub spec: &'static Spec,
    /// The verb or head as written (an alias, other case), without `!`.
    pub word: &'a str,
    /// Everything after it, trimmed; `""` when nothing follows.
    pub rest: &'a str,
}

impl<'a> Invocation<'a> {
    /// Whether this runs the spec named `name`.
    pub fn is(&self, name: &str) -> bool {
        self.spec.name == name
    }

    /// The words after the command.
    pub fn args(&self) -> std::str::SplitWhitespace<'a> {
        self.rest.split_whitespace()
    }
}

/// One bot's command table.
#[derive(Clone, Copy, Debug)]
pub struct Commands {
    family: Option<&'static str>,
    family_aliases: &'static [&'static str],
    specs: &'static [Spec],
    case: Case,
    strip_reply_fallback: bool,
    separator: &'static str,
    lines: Lines,
    unknown_heads: bool,
}

impl Commands {
    /// `!<family> <verb> …`, the family word without `!`.
    pub const fn family(family: &'static str, specs: &'static [Spec]) -> Self {
        Self::new(Some(family), specs)
    }

    /// `!<head> …` for each spec.
    pub const fn flat(specs: &'static [Spec]) -> Self {
        Self::new(None, specs)
    }

    const fn new(family: Option<&'static str>, specs: &'static [Spec]) -> Self {
        Self {
            family,
            family_aliases: &[],
            specs,
            case: Case::Insensitive,
            strip_reply_fallback: true,
            separator: ": ",
            lines: Lines::One,
            unknown_heads: false,
        }
    }

    /// More words for the family: `!deal` as well as `!deals`.
    pub const fn family_aliases(self, family_aliases: &'static [&'static str]) -> Self {
        Self {
            family_aliases,
            ..self
        }
    }

    /// Heads and verbs compared in Unicode lower case: an alias with an umlaut counts in any
    /// case.
    pub const fn unicode_case(self) -> Self {
        Self {
            case: Case::Unicode,
            ..self
        }
    }

    /// A flat table: a `!` word it does not know is [`Parsed::Unknown`] too (the `!` alone as
    /// `""`), not [`Parsed::NotOurs`]. For a bot that has its rooms' `!` words to itself.
    pub const fn unknown_heads(self) -> Self {
        Self {
            unknown_heads: true,
            ..self
        }
    }

    /// Every line of a message that starts with `!` is a command of its own; the other lines
    /// are not read ([`Self::split`]).
    pub const fn each_line(self) -> Self {
        Self {
            lines: Lines::Each,
            ..self
        }
    }

    /// A message that starts with a command may hold more: each further line that starts with
    /// the family word (or a head of a flat table) begins the next one, and the lines between
    /// continue the command before them, joined with a space ([`Self::split`]). A message whose
    /// first line begins none is no command.
    pub const fn continued_lines(self) -> Self {
        Self {
            lines: Lines::Continued,
            ..self
        }
    }

    /// Heads and verbs only in the table's spelling.
    pub const fn case_sensitive(self) -> Self {
        Self {
            case: Case::Sensitive,
            ..self
        }
    }

    /// Parse the body as it is: a reply's quoted fallback (`> <@a:b> …` at the
    /// top) is not removed first, so such a reply is no command.
    pub const fn raw_body(self) -> Self {
        Self {
            strip_reply_fallback: false,
            ..self
        }
    }

    /// Between a command and its description in the help; `": "` by default.
    pub const fn separator(self, separator: &'static str) -> Self {
        Self { separator, ..self }
    }

    pub fn specs(&self) -> &'static [Spec] {
        self.specs
    }

    /// The spec a verb (in a family) or head (without `!`) names.
    pub fn find(&self, word: &str) -> Option<&'static Spec> {
        self.specs
            .iter()
            .find(|spec| spec.answers_to(word, self.case))
    }

    /// What `body` invokes, without looking at who sent it: for bots that
    /// check access themselves. [`Parsed::Refused`] never comes from here.
    pub fn parse<'a>(&self, body: &'a str) -> Parsed<'a> {
        self.parse_as(body, || true)
    }

    /// What `body` invokes for a sender; `is_admin` is asked only for a
    /// command that is not for everyone. The first command of the body, whatever
    /// [`Self::each_line`] or [`Self::continued_lines`] say: [`Self::split`] gives each.
    pub fn parse_as<'a>(&self, body: &'a str, is_admin: impl FnOnce() -> bool) -> Parsed<'a> {
        self.read_as(self.unquoted(body).trim(), is_admin)
    }

    /// [`Self::parse_as`] where commands need no `!` (a bot's private chat): a body without
    /// one reads as if it had it, and for a family as if the family word came first
    /// (`list` is `!deals list`); a spec marked [`Spec::prefixed`] counts only with `!`. A
    /// body with `!` reads as in [`Self::parse_as`].
    pub fn parse_unprefixed_as<'a>(
        &self,
        body: &'a str,
        is_admin: impl FnOnce() -> bool,
    ) -> Parsed<'a> {
        let body = self.unquoted(body).trim();
        if body.starts_with('!') {
            return self.read_as(body, is_admin);
        }
        let (word, rest) = split_word(body);
        match self.find(word).filter(|spec| !spec.prefixed) {
            Some(spec) => self.invoke(spec, word, rest, is_admin),
            None if self.family.is_some() || self.unknown_heads => Parsed::Unknown(word),
            None => Parsed::NotOurs,
        }
    }

    /// The commands a message holds, each as written: what [`Self::parse_as`] reads one by
    /// one. One text unless the table says [`Self::each_line`] or [`Self::continued_lines`]:
    /// the body (without a reply's quoted fallback unless [`Self::raw_body`]), trimmed. With
    /// [`Self::continued_lines`] the first line opens a text whether it begins a command or
    /// not (a message whose first text is no command is none).
    pub fn split<'a>(&self, body: &'a str) -> Vec<Cow<'a, str>> {
        let body = self.unquoted(body).trim();
        let lines = || body.lines().map(str::trim).filter(|line| !line.is_empty());
        match self.lines {
            Lines::One => vec![Cow::Borrowed(body)],
            Lines::Each => lines()
                .filter(|line| line.starts_with('!'))
                .map(Cow::Borrowed)
                .collect(),
            Lines::Continued => {
                let mut commands: Vec<Cow<'a, str>> = Vec::new();
                for line in lines() {
                    match commands.last_mut() {
                        Some(last) if !self.begins(line) => {
                            let last = last.to_mut();
                            last.push(' ');
                            last.push_str(line);
                        }
                        _ => commands.push(Cow::Borrowed(line)),
                    }
                }
                commands
            }
        }
    }

    /// Whether a message is commands only when its first text ([`Self::split`]) is one
    /// ([`Self::continued_lines`]); otherwise any of them makes it one.
    pub(crate) fn first_decides(&self) -> bool {
        self.lines == Lines::Continued
    }

    /// Whether `line` begins a command ([`Self::continued_lines`]): its first word is `!` and
    /// the family word, or a head of a flat table.
    fn begins(&self, line: &str) -> bool {
        let first = line.split_whitespace().next().unwrap_or("");
        let Some(word) = first.strip_prefix('!') else {
            return false;
        };
        match self.family {
            Some(_) => self.is_family(word),
            None => self.find(word).is_some(),
        }
    }

    fn is_family(&self, word: &str) -> bool {
        self.family
            .into_iter()
            .chain(self.family_aliases.iter().copied())
            .any(|family| self.case.eq(word, family))
    }

    /// `body` without a reply's quoted fallback, unless the table reads it raw.
    fn unquoted<'a>(&self, body: &'a str) -> &'a str {
        if self.strip_reply_fallback {
            format::strip_reply_fallback(body)
        } else {
            body
        }
    }

    /// One command's text (trimmed, its fallback gone).
    pub(crate) fn read_as<'a>(&self, text: &'a str, is_admin: impl FnOnce() -> bool) -> Parsed<'a> {
        let (head, rest) = split_word(text);
        let Some(head) = head.strip_prefix('!') else {
            return Parsed::NotOurs;
        };
        let (word, rest) = match self.family {
            Some(_) if self.is_family(head) => split_word(rest),
            Some(_) => return Parsed::NotOurs,
            None if head.is_empty() && !self.unknown_heads => return Parsed::NotOurs,
            None => (head, rest),
        };
        let Some(spec) = self.find(word) else {
            return match self.family {
                Some(_) => Parsed::Unknown(word),
                None if self.unknown_heads => Parsed::Unknown(word),
                None => Parsed::NotOurs,
            };
        };
        self.invoke(spec, word, rest, is_admin)
    }

    fn invoke<'a>(
        &self,
        spec: &'static Spec,
        word: &'a str,
        rest: &'a str,
        is_admin: impl FnOnce() -> bool,
    ) -> Parsed<'a> {
        if spec.access == Access::Everyone || is_admin() {
            Parsed::Run(Invocation { spec, word, rest })
        } else if spec.access == Access::AdminSilent {
            Parsed::NotOurs
        } else {
            Parsed::Refused(spec)
        }
    }

    /// How a spec is written: `!garbage next`, `!garbage`, `!today`.
    pub fn command(&self, spec: &Spec) -> String {
        match (self.family, spec.name) {
            (Some(family), "") => format!("!{family}"),
            (Some(family), name) => format!("!{family} {name}"),
            (None, name) => format!("!{name}"),
        }
    }

    /// `emoji !command usage: help`.
    pub fn help_line(&self, spec: &Spec) -> String {
        let mut line = String::new();
        if !spec.emoji.is_empty() {
            line.push_str(spec.emoji);
            line.push(' ');
        }
        line.push_str(&self.command(spec));
        if !spec.usage.is_empty() {
            line.push(' ');
            line.push_str(spec.usage);
        }
        line.push_str(self.separator);
        line.push_str(spec.help);
        line
    }

    /// `title`, then a line for each spec that is not hidden, in table order.
    pub fn help(&self, title: &str) -> String {
        let lines = self.lines(|_| true);
        format!("{title}\n{lines}")
    }

    /// The lines of the admin commands, for `BotBuilder::admin_help`.
    pub fn admin_help(&self) -> String {
        self.lines(|spec| spec.access != Access::Everyone)
    }

    fn lines(&self, wanted: impl Fn(&Spec) -> bool) -> String {
        self.specs
            .iter()
            .filter(|spec| !spec.hidden && wanted(spec))
            .map(|spec| self.help_line(spec))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The first word and the rest after it, trimmed at the front.
fn split_word(text: &str) -> (&str, &str) {
    match text.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim_start()),
        None => (text, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAMILY: Commands = Commands::family(
        "garbage",
        &[
            Spec::new("", "📋", "next per type"),
            Spec::new("next", "⏭️", "next pickup").aliases(&["n"]),
            Spec::new("refresh", "🔄", "reload").admin(),
            Spec::new("debug", "🐞", "internals").admin_silent(),
            Spec::new("help", "", "this help").aliases(&["?"]).hidden(),
        ],
    );

    const FLAT: Commands = Commands::flat(&[
        Spec::new("today", "☀️", "today's events"),
        Spec::new("source-stats", "📊", "sources")
            .usage("[hours]")
            .admin(),
    ])
    .case_sensitive()
    .separator(" · ");

    fn run<'a>(table: &Commands, body: &'a str) -> Option<(&'static str, &'a str)> {
        match table.parse(body) {
            Parsed::Run(inv) => Some((inv.spec.name, inv.rest)),
            _ => None,
        }
    }

    #[test]
    fn family_verbs_aliases_and_rest() {
        assert_eq!(run(&FAMILY, "!garbage"), Some(("", "")));
        assert_eq!(run(&FAMILY, "  !Garbage  "), Some(("", "")));
        assert_eq!(run(&FAMILY, "!garbage NEXT"), Some(("next", "")));
        assert_eq!(run(&FAMILY, "!garbage n  a  b "), Some(("next", "a  b")));
        assert_eq!(run(&FAMILY, "!garbage\tnext"), Some(("next", "")));
        assert_eq!(run(&FAMILY, "!garbage ?"), Some(("help", "")));
        let Parsed::Run(inv) = FAMILY.parse("!GARBAGE N x y") else {
            panic!("not run");
        };
        assert_eq!((inv.word, inv.is("next")), ("N", true));
        assert_eq!(inv.args().collect::<Vec<_>>(), ["x", "y"]);
    }

    #[test]
    fn unknown_only_inside_the_family() {
        assert_eq!(FAMILY.parse("!garbage Bogus x"), Parsed::Unknown("Bogus"));
        assert_eq!(FAMILY.parse("!garbagefoo"), Parsed::NotOurs);
        assert_eq!(FAMILY.parse("garbage next"), Parsed::NotOurs);
        assert_eq!(FAMILY.parse("!next"), Parsed::NotOurs);
        assert_eq!(FAMILY.parse(""), Parsed::NotOurs);
        assert_eq!(FLAT.parse("!tomorrow"), Parsed::NotOurs);
        assert_eq!(FLAT.parse("!"), Parsed::NotOurs);
        const BARE: Commands = Commands::family("x", &[Spec::new("a", "", "")]);
        assert_eq!(BARE.parse("!x"), Parsed::Unknown(""));
    }

    #[test]
    fn case_sensitive_tables_take_only_their_spelling() {
        assert_eq!(run(&FLAT, "!today"), Some(("today", "")));
        assert_eq!(run(&FLAT, "!Today"), None);
        assert_eq!(run(&FLAT, "!source-stats 24"), Some(("source-stats", "24")));
        assert_eq!(FLAT.parse("!source-statsX"), Parsed::NotOurs);
    }

    #[test]
    fn access_asks_for_admins_only_when_needed() {
        let refresh = FAMILY.find("refresh").unwrap();
        assert_eq!(
            FAMILY.parse_as("!garbage refresh", || false),
            Parsed::Refused(refresh)
        );
        assert_eq!(FAMILY.parse_as("!garbage debug", || false), Parsed::NotOurs);
        assert!(matches!(
            FAMILY.parse_as("!garbage debug", || true),
            Parsed::Run(_)
        ));
        let next = FAMILY.parse_as("!garbage next", || panic!("asked for a public command"));
        assert!(matches!(next, Parsed::Run(_)));
        // `parse` leaves access to the bot.
        assert!(matches!(FAMILY.parse("!garbage refresh"), Parsed::Run(_)));
    }

    #[test]
    fn reply_fallback_is_stripped_unless_the_table_says_raw() {
        let reply = "> <@a:x> what bins?\n> more\n\n!garbage next";
        assert_eq!(run(&FAMILY, reply), Some(("next", "")));
        assert_eq!(FAMILY.raw_body().parse(reply), Parsed::NotOurs);
    }

    const DEALS: Commands = Commands::family(
        "deals",
        &[
            Spec::new("help", "", "").aliases(&["", "hilfe"]),
            Spec::new("list", "", ""),
            Spec::new("remove", "", "").aliases(&["löschen", "rm"]),
        ],
    )
    .family_aliases(&["deal"])
    .unicode_case();

    #[test]
    fn umlaut_aliases_count_in_any_case_where_the_table_says_unicode() {
        assert_eq!(run(&DEALS, "!deals LÖSCHEN 3"), Some(("remove", "3")));
        assert_eq!(run(&DEALS, "!Deals Löschen 3"), Some(("remove", "3")));
        assert_eq!(run(&DEALS, "!DEALS RM 3"), Some(("remove", "3")));
        // ASCII only: the umlaut's capital is another word
        const ASCII: Commands = Commands::family("deals", &[Spec::new("löschen", "", "")]);
        assert_eq!(ASCII.parse("!deals LÖSCHEN"), Parsed::Unknown("LÖSCHEN"));
        assert_eq!(run(&ASCII, "!DEALS löschen"), Some(("löschen", "")));
    }

    #[test]
    fn a_family_may_have_more_words() {
        assert_eq!(run(&DEALS, "!deal list"), Some(("list", "")));
        assert_eq!(run(&DEALS, "!DEAL"), Some(("help", "")));
        assert_eq!(DEALS.parse("!dealz list"), Parsed::NotOurs);
        assert_eq!(DEALS.command(&DEALS.specs()[1]), "!deals list");
    }

    #[test]
    fn unknown_heads_of_a_flat_table_where_it_says_so() {
        const OWN: Commands = Commands::flat(&[Spec::new("plan", "", "")])
            .case_sensitive()
            .unknown_heads();
        assert_eq!(OWN.parse("!garbage next"), Parsed::Unknown("garbage"));
        assert_eq!(OWN.parse("!Plan"), Parsed::Unknown("Plan"));
        assert_eq!(OWN.parse("!"), Parsed::Unknown(""));
        assert_eq!(OWN.parse("plan"), Parsed::NotOurs);
        assert_eq!(run(&OWN, "!plan 3"), Some(("plan", "3")));
        assert_eq!(FLAT.parse("!garbage"), Parsed::NotOurs);
    }

    #[test]
    fn each_line_that_starts_with_a_bang_is_a_command() {
        const LINES: Commands = Commands::flat(&[Spec::new("help", "", "")]).each_line();
        assert_eq!(
            LINES.split("Hello!\n!help\n  !groups x \n\nbye !help"),
            ["!help", "!groups x"]
        );
        assert_eq!(LINES.split("no command"), Vec::<&str>::new());
        // a reply's quoted fallback is no line of its own
        assert_eq!(LINES.split("> <@a:x> !help\n\n!help"), ["!help"]);
        assert_eq!(
            LINES.raw_body().split("> <@a:x> !x\n> !y\n\n!help"),
            ["!help"]
        );
        // without it: the body, one text
        assert_eq!(FLAT.split("  !today\n!today "), ["!today\n!today"]);
    }

    #[test]
    fn continued_lines_join_until_the_next_command() {
        const KK: Commands = Commands::family("kk", &[]).continued_lines();
        assert_eq!(
            KK.split("!kk topic add a\n  wraps here \n\n!KK round\n!kkk not one\n!other"),
            [
                "!kk topic add a wraps here",
                "!KK round !kkk not one !other"
            ]
        );
        assert_eq!(KK.split("  !kk round  "), ["!kk round"]);
        // the first line opens a text, a command or not; such a message is no command
        assert_eq!(
            KK.split("hello\nthere\n!kk round"),
            ["hello there", "!kk round"]
        );
        assert_eq!(KK.parse("hello\n!kk round"), Parsed::NotOurs);
        assert!(KK.first_decides() && !Commands::family("kk", &[]).first_decides());
    }

    #[test]
    fn without_a_bang_where_the_bot_reads_bare_commands() {
        let bare = |table: &Commands, body| match table.parse_unprefixed_as(body, || true) {
            Parsed::Run(inv) => format!("run {} {:?}", inv.spec.name, inv.rest),
            other => format!("{other:?}"),
        };
        // a family: as if the family word came first; any word is the family's
        assert_eq!(bare(&DEALS, "list"), "run list \"\"");
        assert_eq!(bare(&DEALS, " LÖSCHEN  #3 "), "run remove \"#3\"");
        assert_eq!(bare(&DEALS, "hello there"), "Unknown(\"hello\")");
        assert_eq!(bare(&DEALS, "deals list"), "Unknown(\"deals\")");
        // with a bang as always
        assert_eq!(bare(&DEALS, "!deal list"), "run list \"\"");
        assert_eq!(bare(&DEALS, "!other list"), "NotOurs");
        // a flat table: its heads; one marked prefixed only with a bang
        const CHAT: Commands = Commands::flat(&[
            Spec::new("menu", "", ""),
            Spec::new("start", "", "").prefixed(),
        ]);
        assert_eq!(bare(&CHAT, "Menu"), "run menu \"\"");
        assert_eq!(bare(&CHAT, "menu please"), "run menu \"please\"");
        assert_eq!(bare(&CHAT, "start"), "NotOurs");
        assert_eq!(bare(&CHAT, "!start"), "run start \"\"");
        assert_eq!(bare(&CHAT, "hello"), "NotOurs");
        // access as with a bang
        const ADMIN: Commands = Commands::family("x", &[Spec::new("go", "", "").admin()]);
        assert!(matches!(
            ADMIN.parse_unprefixed_as("go", || false),
            Parsed::Refused(_)
        ));
    }

    #[test]
    fn help_lists_visible_specs_in_order() {
        assert_eq!(
            FAMILY.help("🗑️ Garbage commands"),
            "🗑️ Garbage commands\n\
             📋 !garbage: next per type\n\
             ⏭️ !garbage next: next pickup\n\
             🔄 !garbage refresh: reload\n\
             🐞 !garbage debug: internals"
        );
        assert_eq!(
            FAMILY.admin_help(),
            "🔄 !garbage refresh: reload\n🐞 !garbage debug: internals"
        );
        assert_eq!(
            FLAT.help("**Calendar**\n"),
            "**Calendar**\n\n☀️ !today · today's events\n📊 !source-stats [hours] · sources"
        );
        const PLAIN: Commands = Commands::flat(&[Spec::new("x", "", "does x")]);
        assert_eq!(PLAIN.help_line(&PLAIN.specs()[0]), "!x: does x");
    }
}
