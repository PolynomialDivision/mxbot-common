//! Message formatting with Matrix mention pills.
//!
//! [`Message`] and [`Text`] are the builder of the outbound port ([`crate::send::post`]):
//! the bot's own markup, values shown as they are, mentions only where the bot names them.
//! The functions below build contents from a finished string and stay for one phase
//! (deprecated: an `@x:y`, `**` or `[..](..)` in a value put into the string becomes a pill,
//! a mention or markup).
//!
//! [`mentionify`] turns lightweight markup into a text message:
//!   * `@user:server`  → a matrix.to pill, *and* an `m.mentions` entry
//!   * `**bold**`      → `<strong>`
//!   * `~~strike~~`    → `<del>`
//!   * `[label](url)`  → `<a href="url">label</a>`
//!   * `\n`            → `<br>`
//!
//! Everything else is HTML-escaped. Plain text without markup stays a plain
//! message.
//!
//! `m.mentions`, not the HTML pill, is what clients and homeservers use for
//! notifications. With the fleet's SDK fork it is also copied into the
//! cleartext wrapper of encrypted events, so mentions notify in encrypted
//! rooms too.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use matrix_sdk::{
    ruma::{
        events::{
            relation::{Reply, Thread},
            room::{
                message::{
                    OriginalSyncRoomMessageEvent, Relation, ReplacementMetadata,
                    RoomMessageEventContent,
                },
                MediaSource,
            },
            Mentions,
        },
        EventId, OwnedEventId, OwnedMxcUri, OwnedUserId, UserId,
    },
    Room,
};

use crate::media::Attachment;

/// Build a message, labelling pills with the MXID localpart: what the earlier API sent, for
/// tests that compare [`Message::text`] with it.
#[cfg(any(test, feature = "testing"))]
pub fn mentionify(text: &str) -> RoomMessageEventContent {
    build(text, |token| default_label(token).to_owned())
}

/// Like [`mentionify`], but label pills with `names[mxid]` when present. The
/// plain body shows the same labels.
#[cfg(any(test, feature = "testing"))]
pub fn mentionify_with_names(
    text: &str,
    names: &HashMap<String, String>,
) -> RoomMessageEventContent {
    build(text, |token| {
        names
            .get(token)
            .cloned()
            .unwrap_or_else(|| default_label(token).to_owned())
    })
}

/// HTML for a single user pill.
pub fn user_pill(user_id: &UserId, label: &str) -> String {
    format!(
        r#"<a href="https://matrix.to/#/{}">{}</a>"#,
        html_escape(user_id.as_str()),
        html_escape(label)
    )
}

/// All `@localpart:server` tokens in `text`, deduplicated, in order ([`literal`] spans left
/// out).
pub fn extract_mxids(text: &str) -> Vec<String> {
    let parts = literal_spans(text);
    if parts.iter().any(|(shown_as_is, _)| *shown_as_is) {
        let mut result: Vec<String> = Vec::new();
        for (_, part) in parts.iter().filter(|(shown_as_is, _)| !shown_as_is) {
            for mxid in extract_mxids(part) {
                if !result.contains(&mxid) {
                    result.push(mxid);
                }
            }
        }
        return result;
    }
    let mut result: Vec<String> = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        if text.as_bytes()[pos] == b'@' {
            let token = mxid_token_at(text, pos);
            if is_mxid_token(token) && !result.iter().any(|seen| seen == token) {
                result.push(token.to_owned());
            }
            pos += token.len().max(1);
        } else {
            pos += text[pos..].chars().next().map_or(1, char::len_utf8);
        }
    }
    result
}

/// Display names for `user_ids` from room state (localpart when unset).
pub async fn fetch_names(room: &Room, user_ids: &[&str]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for &raw in user_ids {
        let Ok(user_id) = OwnedUserId::try_from(raw) else {
            continue;
        };
        if let Ok(Some(member)) = room.get_member(&user_id).await {
            let name = member
                .display_name()
                .and_then(sanitize_display_name)
                .unwrap_or_else(|| member.user_id().localpart().to_owned());
            names.insert(raw.to_owned(), name);
        }
    }
    names
}

/// Collapse control characters (e.g. embedded newlines) in a display name
/// and trim it; `None` when nothing is left.
pub fn sanitize_display_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// The body without a reply's quoted fallback: the `>` lines at its top and the blank
/// lines after them. A quote further down is the message's own and stays.
pub fn strip_reply_fallback(body: &str) -> &str {
    let mut rest = body;
    while rest.starts_with('>') {
        rest = rest.split_once('\n').map_or("", |(_, r)| r);
    }
    if rest.len() == body.len() {
        body
    } else {
        rest.trim_start()
    }
}

/// A message from Markdown: the Markdown as the plain body, HTML for clients. Raw HTML in
/// the Markdown (typed by people, or from a system's output) is shown as text; `~~struck~~`
/// is struck through.
#[cfg(feature = "markdown")]
pub fn markdown(text: &str) -> RoomMessageEventContent {
    render_markdown(text, pulldown_cmark::Options::ENABLE_STRIKETHROUGH, false)
}

/// [`markdown`] for reports written line by line: every single newline is a line break
/// (also in a heading's or a list's neighbourhood, unlike a trailing backslash), and a `~`
/// is a tilde ("~5 GB"), never strikethrough.
#[cfg(feature = "markdown")]
pub fn markdown_with_breaks(text: &str) -> RoomMessageEventContent {
    render_markdown(text, pulldown_cmark::Options::empty(), true)
}

#[cfg(feature = "markdown")]
fn render_markdown(
    text: &str,
    options: pulldown_cmark::Options,
    breaks: bool,
) -> RoomMessageEventContent {
    RoomMessageEventContent::text_html(text, markdown_html(text, options, breaks))
}

/// The HTML of Markdown `text`, raw HTML in it shown as text.
#[cfg(feature = "markdown")]
fn markdown_html(text: &str, options: pulldown_cmark::Options, breaks: bool) -> String {
    use pulldown_cmark::{Event, Parser};
    let events = Parser::new_ext(text, options).map(|e| match e {
        Event::Html(t) | Event::InlineHtml(t) => Event::Text(t),
        Event::SoftBreak if breaks => Event::HardBreak,
        other => other,
    });
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, events);
    html.trim_end().to_owned()
}

/// `text` for Markdown that shows it as it is: every ASCII punctuation character
/// backslash-escaped (CommonMark allows that for each of them), so a `*`, `[`, `#` or `<` in
/// it is never markup.
pub fn markdown_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    for ch in text.chars() {
        if ch.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Escape `&`, `<`, `>`, `"` and `'` for HTML content and attributes.
pub fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    push_escaped(&mut out, value);
    out
}

/// [`html_escape`] for the text of a web page that people wrote (names, notes), in content
/// and in quoted attribute values: control characters other than a newline, which have no
/// place in a page, become spaces.
pub fn html_escape_page(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() && ch != '\n' {
            out.push(' ');
        } else {
            push_escaped(&mut out, ch.encode_utf8(&mut [0; 4]));
        }
    }
    out
}

/// How deep the elements of a message's HTML may nest for [`html_nests_too_deep`] (the spec
/// advises clients to show no more than 100 levels).
pub const MAX_HTML_DEPTH: usize = 100;

/// Whether the elements of `html` may nest deeper than a bot should read: more than
/// [`MAX_HTML_DEPTH`] by [`html_depth_bound`]. Ask before a message's `formatted_body` goes to
/// an HTML parser, and read the plain body instead.
///
/// A formatted body can nest some twenty thousand elements within an event's 64 KiB. A parsed
/// tree that deep is dropped level by level, and a function that reads it by recursion goes
/// as deep: one such message overflows the stack and ends the process.
pub fn html_nests_too_deep(html: &str) -> bool {
    html_depth_bound(html) > MAX_HTML_DEPTH
}

/// A bound on how deep the elements of `html` nest once an HTML parser has read it, counted
/// in the text: the parser's tree is at most twice as deep (it adds a `<tbody>` and a `<tr>`
/// around a table's cell), and never deeper than that, whatever the text is (translate-bot's
/// tests hold this against the parser, with every short run of the pieces named below).
///
/// A start tag opens a level, and an end tag closes one only when it names the innermost open
/// element; whatever else a parser does with an end tag closes more. That holds while the
/// text is tags as clients write them. From the first thing that is not (a comment, a tag
/// with stray quotes, an element whose content is no markup such as `<script>` or `<svg>`),
/// a parser may read on differently than this does: an end tag there could be one it does
/// not see. So from there on nothing closes any more, and every `<` before a letter counts
/// as one more level.
pub fn html_depth_bound(html: &str) -> usize {
    let mut open: Vec<&str> = Vec::new();
    // levels counted since the text stopped being plain tags; `None` while it is
    let mut unsure: Option<usize> = None;
    let mut deepest = 0;
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        rest = &rest[at + 1..];
        let starts_tag = rest.starts_with(|c: char| c.is_ascii_alphabetic());
        if let Some(more) = &mut unsure {
            *more += usize::from(starts_tag);
        } else {
            match plain_tag(rest) {
                Some(PlainTag::Start(name, after)) if !reads_on_differently(name) => {
                    if !is_void_element(name) {
                        open.push(name);
                    }
                    rest = after;
                }
                Some(PlainTag::End(name, after)) => {
                    if open
                        .last()
                        .is_some_and(|top| top.eq_ignore_ascii_case(name))
                    {
                        open.pop();
                    }
                    rest = after;
                }
                Some(PlainTag::Text) => {}
                Some(PlainTag::Start(..)) | None => unsure = Some(usize::from(starts_tag)),
            }
        }
        deepest = deepest.max(open.len() + unsure.unwrap_or(0));
    }
    deepest
}

/// What follows a `<`, where it is as a client writes it.
enum PlainTag<'a> {
    /// A start tag: its name, and the text after its `>`.
    Start(&'a str, &'a str),
    /// An end tag, likewise.
    End(&'a str, &'a str),
    /// No tag: the `<` is text (`2 < 3`).
    Text,
}

/// The tag after a `<` (`after_lt` starts behind it), read as the HTML tokenizer reads it;
/// `None` for whatever is not a tag of plain names and attributes (`name`, `name=value`,
/// `name="value"`), where the tokenizer may go on differently than this function would.
fn plain_tag(after_lt: &str) -> Option<PlainTag<'_>> {
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c');
    let closing = after_lt.starts_with('/');
    let named = &after_lt[usize::from(closing)..];
    if !named.starts_with(|c: char| c.is_ascii_alphabetic()) {
        // `</3`, `<!--`, `<?` are comments to a parser; any other `<` is text
        let comment = closing || after_lt.starts_with(['!', '?']);
        return (!comment).then_some(PlainTag::Text);
    }
    let name_end = named
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(named.len());
    let (name, mut rest) = named.split_at(name_end);
    loop {
        let before = rest;
        rest = rest.trim_start_matches(space);
        if let Some(after) = rest.strip_prefix('>') {
            return Some(match closing {
                true => PlainTag::End(name, after),
                false => PlainTag::Start(name, after),
            });
        }
        if let Some(after) = rest.strip_prefix("/>") {
            // on an HTML element the slash means nothing: it is open all the same
            return (!closing).then_some(PlainTag::Start(name, after));
        }
        // an attribute: after a space, and none on an end tag
        if closing || rest.len() == before.len() {
            return None;
        }
        let attribute = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.');
        let name_end = rest.find(|c: char| !attribute(c)).unwrap_or(rest.len());
        if name_end == 0 {
            return None;
        }
        rest = &rest[name_end..];
        let Some(value) = rest.trim_start_matches(space).strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start_matches(space);
        rest = match value.chars().next()? {
            quote @ ('"' | '\'') => {
                let after = &value[1..];
                let after = &after[after.find(quote)? + 1..];
                // nothing but a space, `/>` or `>` may follow a quoted value
                if !after.starts_with(|c: char| space(c) || c == '/' || c == '>') {
                    return None;
                }
                after
            }
            _ => {
                let stray = |c: char| matches!(c, '"' | '\'' | '<' | '=' | '`');
                let end = value.find(|c: char| space(c) || c == '>')?;
                if end == 0 || value[..end].contains(stray) {
                    return None;
                }
                &value[end..]
            }
        };
    }
}

/// Elements that never have content.
fn is_void_element(name: &str) -> bool {
    const VOID: [&str; 14] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    VOID.iter().any(|void| void.eq_ignore_ascii_case(name))
}

/// Elements after whose start tag a parser reads on by other rules than for plain markup:
/// their content is text up to their end tag, or markup of another kind.
fn reads_on_differently(name: &str) -> bool {
    const OTHER: [&str; 13] = [
        "script",
        "style",
        "textarea",
        "title",
        "xmp",
        "iframe",
        "noembed",
        "noframes",
        "noscript",
        "plaintext",
        "svg",
        "math",
        "template",
    ];
    OTHER.iter().any(|other| other.eq_ignore_ascii_case(name))
}

fn push_escaped(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

fn default_label(token: &str) -> &str {
    token
        .split(':')
        .next()
        .unwrap_or("")
        .trim_start_matches('@')
}

fn mxid_token_at(text: &str, pos: usize) -> &str {
    let len = text[pos..]
        .find(|c: char| {
            c.is_whitespace() || matches!(c, ',' | '!' | '?' | '*' | ')' | ']' | '"' | '\'')
        })
        .unwrap_or(text.len() - pos);
    &text[pos..pos + len]
}

fn is_mxid_token(token: &str) -> bool {
    token.len() > 4 && token.contains(':')
}

/// `[label](url)` starting at `pos`: returns (label, url, end position).
fn markdown_link_at(text: &str, pos: usize) -> Option<(&str, &str, usize)> {
    let label_end = pos + 1 + text[pos + 1..].find(']')?;
    if text.as_bytes().get(label_end + 1) != Some(&b'(') {
        return None;
    }
    let url_start = label_end + 2;
    let url_end = url_start + text[url_start..].find(')')?;
    Some((
        &text[pos + 1..label_end],
        &text[url_start..url_end],
        url_end + 1,
    ))
}

#[cfg(any(test, feature = "testing"))]
fn build(text: &str, label_for: impl Fn(&str) -> String) -> RoomMessageEventContent {
    let rendered = render_light(&[Segment::Markup(text.to_owned())], &label_for);
    let content = if rendered.formatted {
        RoomMessageEventContent::text_html(rendered.plain, rendered.html)
    } else {
        RoomMessageEventContent::text_plain(rendered.plain)
    };
    if rendered.mentioned.is_empty() {
        content
    } else {
        content.add_mentions(Mentions::with_user_ids(rendered.mentioned))
    }
}

/// What [`render_light`] made of a message's pieces.
struct Rendered {
    plain: String,
    html: String,
    /// Whether the HTML says more than the plain body (markup, a link, a pill, a line break).
    formatted: bool,
    /// Who the pills that notify name.
    mentioned: BTreeSet<OwnedUserId>,
}

/// The light markup of [`mentionify`] for `segments`: only [`Segment::Markup`] is read as
/// markup; every other piece is shown as it is.
fn render_light(segments: &[Segment], label_for: &dyn Fn(&str) -> String) -> Rendered {
    let mut out = Rendered {
        plain: String::new(),
        html: String::new(),
        formatted: false,
        mentioned: BTreeSet::new(),
    };
    let mut in_bold = false;
    let mut in_strike = false;
    for segment in segments {
        match segment {
            Segment::Markup(text) => {
                for (shown_as_is, part) in literal_spans(text) {
                    if shown_as_is {
                        literal_into(&mut out, part);
                    } else {
                        markup_into(&mut out, part, label_for, &mut in_bold, &mut in_strike);
                    }
                }
            }
            Segment::Literal(text) => literal_into(&mut out, text),
            Segment::Bold(text) => {
                out.html.push_str("<strong>");
                literal_into(&mut out, text);
                out.html.push_str("</strong>");
                out.formatted = true;
            }
            Segment::Strike(text) => {
                out.html.push_str("<del>");
                literal_into(&mut out, text);
                out.html.push_str("</del>");
                out.formatted = true;
            }
            Segment::Link { label, url } => {
                out.plain.push_str(label);
                out.html.push_str(r#"<a href=""#);
                push_escaped(&mut out.html, url);
                out.html.push_str(r#"">"#);
                push_escaped(&mut out.html, label);
                out.html.push_str("</a>");
                out.formatted = true;
            }
            Segment::Pill {
                user,
                label,
                notify,
            } => {
                out.plain.push_str(label);
                out.html.push_str(&user_pill(user, label));
                out.formatted = true;
                if *notify {
                    out.mentioned.insert(user.clone());
                }
            }
        }
    }
    // Close unbalanced markers (shouldn't happen with well-formed input).
    if in_bold {
        out.html.push_str("</strong>");
    }
    if in_strike {
        out.html.push_str("</del>");
    }
    out
}

/// Opens and closes a span of [`literal`] text inside markup (private-use characters, which no
/// text the bot writes contains).
const LITERAL_OPEN: char = '\u{E000}';
const LITERAL_CLOSE: char = '\u{E001}';

/// `value` for a string of the bot's markup ([`Text::trusted_markup`], [`mentionify`]) that is
/// put together before it is sent (a command's answer): shown as it is there, never as markup
/// or a mention. The markers it is wrapped in are dropped when the markup is read; a string
/// without them reads exactly as before. A value without `*`, `~`, `[` or `@` reads the same
/// either way and comes back unchanged.
pub fn literal(value: &str) -> String {
    if !value.contains(['*', '~', '[', '@', LITERAL_OPEN, LITERAL_CLOSE]) {
        return value.to_owned();
    }
    let inner: String = value
        .chars()
        .filter(|c| *c != LITERAL_OPEN && *c != LITERAL_CLOSE)
        .collect();
    format!("{LITERAL_OPEN}{inner}{LITERAL_CLOSE}")
}

/// `text` split at [`literal`] spans: `(true, part)` for a span's text, `(false, part)` for
/// markup between them. An unclosed span runs to the end.
fn literal_spans(text: &str) -> Vec<(bool, &str)> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find(LITERAL_OPEN) {
        if open > 0 {
            parts.push((false, &rest[..open]));
        }
        let after = &rest[open + LITERAL_OPEN.len_utf8()..];
        match after.find(LITERAL_CLOSE) {
            Some(close) => {
                parts.push((true, &after[..close]));
                rest = &after[close + LITERAL_CLOSE.len_utf8()..];
            }
            None => {
                parts.push((true, after));
                rest = "";
            }
        }
    }
    if !rest.is_empty() {
        parts.push((false, rest));
    }
    parts
}

/// Text shown as it is: escaped, a newline is a line break.
fn literal_into(out: &mut Rendered, text: &str) {
    for ch in text.chars() {
        out.plain.push(ch);
        if ch == '\n' {
            out.html.push_str("<br>");
            out.formatted = true;
        } else {
            push_escaped(&mut out.html, ch.encode_utf8(&mut [0; 4]));
        }
    }
}

/// `text` read as light markup (see the module docs).
fn markup_into(
    out: &mut Rendered,
    text: &str,
    label_for: &dyn Fn(&str) -> String,
    in_bold: &mut bool,
    in_strike: &mut bool,
) {
    let bytes = text.as_bytes();
    let mut pos = 0;
    while pos < text.len() {
        if bytes[pos] == b'*' && bytes.get(pos + 1) == Some(&b'*') {
            out.html
                .push_str(if *in_bold { "</strong>" } else { "<strong>" });
            *in_bold = !*in_bold;
            out.formatted = true;
            pos += 2;
            continue;
        }

        if bytes[pos] == b'~' && bytes.get(pos + 1) == Some(&b'~') {
            out.html
                .push_str(if *in_strike { "</del>" } else { "<del>" });
            *in_strike = !*in_strike;
            out.formatted = true;
            pos += 2;
            continue;
        }

        if bytes[pos] == b'[' {
            if let Some((label, url, end)) = markdown_link_at(text, pos) {
                out.plain.push_str(label);
                out.html.push_str(r#"<a href=""#);
                push_escaped(&mut out.html, url);
                out.html.push_str(r#"">"#);
                push_escaped(&mut out.html, label);
                out.html.push_str("</a>");
                out.formatted = true;
                pos = end;
                continue;
            }
        }

        if bytes[pos] == b'@' {
            let token = mxid_token_at(text, pos);
            if is_mxid_token(token) {
                let label = label_for(token);
                out.plain.push_str(&label);
                out.html.push_str(r#"<a href="https://matrix.to/#/"#);
                push_escaped(&mut out.html, token);
                out.html.push_str(r#"">"#);
                push_escaped(&mut out.html, &label);
                out.html.push_str("</a>");
                out.formatted = true;
                if let Ok(user_id) = OwnedUserId::try_from(token) {
                    out.mentioned.insert(user_id);
                }
                pos += token.len();
                continue;
            }
        }

        let ch = text[pos..]
            .chars()
            .next()
            .expect("pos is on a char boundary");
        out.plain.push(ch);
        if ch == '\n' {
            out.html.push_str("<br>");
            out.formatted = true;
        } else {
            push_escaped(&mut out.html, ch.encode_utf8(&mut [0; 4]));
        }
        pos += ch.len_utf8();
    }
}

// ── The message builder ─────────────────────────────────────────────────────

/// The text of a message, piece by piece: the bot's own markup, text from anywhere else (a
/// name, a title, a payload, a person's words) that is always shown as it is, and mentions
/// that are explicit.
///
/// [`mentionify`] reads markup and mentions out of a string that is already put together, so
/// an `@x:y`, `**` or `[..](..)` in a value the bot puts into it becomes a pill, a mention or
/// markup. Here only [`Self::markup`] and [`Self::trusted_markup`] are read as markup; what
/// goes in with [`Self::push`] (and the other methods) never is, and only [`Self::mention`]
/// notifies anyone.
#[derive(Clone, Debug, Default)]
pub struct Text {
    segments: Vec<Segment>,
    names: HashMap<String, String>,
}

#[derive(Clone, Debug)]
enum Segment {
    /// Light markup (or, in a Markdown message, Markdown) written by the bot or its operator.
    Markup(String),
    /// Shown as it is.
    Literal(String),
    Bold(String),
    Strike(String),
    Link {
        label: String,
        url: String,
    },
    Pill {
        user: OwnedUserId,
        label: String,
        notify: bool,
    },
}

impl Text {
    pub fn new() -> Self {
        Self::default()
    }

    /// The bot's own markup, as [`mentionify`] reads it: `**bold**`, `~~struck~~`,
    /// `[label](url)`, a newline as a line break, `@user:server` as a pill that notifies.
    /// Only a string literal of the bot's code: nothing put together at run time.
    pub fn markup(self, markup: &'static str) -> Self {
        self.trusted_markup(markup)
    }

    /// [`Self::markup`] for markup the bot's operator wrote (a template in the config) or the
    /// bot rendered and kept earlier. Never text from a message, a person, a feed or a file.
    pub fn trusted_markup(mut self, markup: impl Into<String>) -> Self {
        self.segments.push(Segment::Markup(markup.into()));
        self
    }

    /// Text shown as it is (a newline is a line break): no markup, no mention.
    pub fn push(mut self, text: impl Into<String>) -> Self {
        self.segments.push(Segment::Literal(text.into()));
        self
    }

    /// A newline.
    pub fn line(self) -> Self {
        self.push("\n")
    }

    /// `text` in bold, shown as it is.
    pub fn bold(mut self, text: impl Into<String>) -> Self {
        self.segments.push(Segment::Bold(text.into()));
        self
    }

    /// `text` struck through, shown as it is.
    pub fn strike(mut self, text: impl Into<String>) -> Self {
        self.segments.push(Segment::Strike(text.into()));
        self
    }

    /// A link labelled `label` (shown as it is) to `url`.
    pub fn link(mut self, label: impl Into<String>, url: impl Into<String>) -> Self {
        self.segments.push(Segment::Link {
            label: label.into(),
            url: url.into(),
        });
        self
    }

    /// A pill for `user` labelled `label` that notifies them (`m.mentions`).
    pub fn mention(mut self, user: &UserId, label: impl Into<String>) -> Self {
        self.segments.push(Segment::Pill {
            user: user.to_owned(),
            label: label.into(),
            notify: true,
        });
        self
    }

    /// A pill for `user` labelled `label` that notifies nobody (a name in a list, a view).
    pub fn pill(mut self, user: &UserId, label: impl Into<String>) -> Self {
        self.segments.push(Segment::Pill {
            user: user.to_owned(),
            label: label.into(),
            notify: false,
        });
        self
    }

    /// Labels for the `@user:server` pills of the markup (MXID → name); the localpart
    /// otherwise.
    pub fn names(mut self, names: &HashMap<String, String>) -> Self {
        self.names
            .extend(names.iter().map(|(k, v)| (k.clone(), v.clone())));
        self
    }

    /// Whether nothing was added.
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    fn label(&self, token: &str) -> String {
        self.names
            .get(token)
            .cloned()
            .unwrap_or_else(|| default_label(token).to_owned())
    }

    fn render_light(&self) -> Rendered {
        render_light(&self.segments, &|token| self.label(token))
    }

    /// The plain body (the Markdown source with the values as they are) and the Markdown the
    /// HTML is made from (the values escaped).
    #[cfg(feature = "markdown")]
    fn render_markdown(&self) -> (String, String, BTreeSet<OwnedUserId>) {
        let mut body = String::new();
        let mut md = String::new();
        let mut mentioned = BTreeSet::new();
        for segment in &self.segments {
            match segment {
                Segment::Markup(text) => {
                    for (shown_as_is, part) in literal_spans(text) {
                        body.push_str(part);
                        if shown_as_is {
                            md.push_str(&markdown_escape(part));
                        } else {
                            md.push_str(part);
                        }
                    }
                }
                Segment::Literal(text) => {
                    body.push_str(text);
                    md.push_str(&markdown_escape(text));
                }
                Segment::Bold(text) => {
                    body.push_str(&format!("**{text}**"));
                    md.push_str(&format!("**{}**", markdown_escape(text)));
                }
                Segment::Strike(text) => {
                    body.push_str(&format!("~~{text}~~"));
                    md.push_str(&format!("~~{}~~", markdown_escape(text)));
                }
                Segment::Link { label, url } => {
                    body.push_str(&format!("[{label}]({url})"));
                    md.push_str(&format!(
                        "[{}](<{}>)",
                        markdown_escape(label),
                        url_in_angles(url)
                    ));
                }
                Segment::Pill {
                    user,
                    label,
                    notify,
                } => {
                    body.push_str(label);
                    md.push_str(&format!(
                        "[{}](<https://matrix.to/#/{}>)",
                        markdown_escape(label),
                        url_in_angles(user.as_str())
                    ));
                    if *notify {
                        mentioned.insert(user.clone());
                    }
                }
            }
        }
        (body, md, mentioned)
    }
}

/// A URL for a Markdown link destination in `<…>`: what would end it percent-encoded.
#[cfg(feature = "markdown")]
fn url_in_angles(url: &str) -> String {
    url.replace('%', "%25")
        .replace('<', "%3C")
        .replace('>', "%3E")
        .replace('\n', "%0A")
        .replace('\\', "%5C")
}

impl From<&str> for Text {
    /// Text shown as it is ([`Text::push`]).
    fn from(text: &str) -> Self {
        Text::new().push(text)
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Text::new().push(text)
    }
}

/// Whom an edit ([`Message::edit`]) notifies. The edited message keeps its mentions in
/// `m.new_content` (except with [`Notify::Nobody`]); the edit event's own `m.mentions` is
/// what notifies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notify {
    /// Everyone the new text mentions, again.
    Everyone,
    /// Nobody: the edit only brings the message up to date. Its `m.mentions` are empty, in
    /// `m.new_content` too.
    Nobody,
    /// Only who the message did not mention before (`before`; `room`: `@room` was there).
    OnlyNew {
        before: BTreeSet<OwnedUserId>,
        room: bool,
    },
}

impl Notify {
    /// [`Notify::OnlyNew`] for a message that mentioned `before` (not `@room`).
    pub fn only_new(before: impl IntoIterator<Item = OwnedUserId>) -> Self {
        Notify::OnlyNew {
            before: before.into_iter().collect(),
            room: false,
        }
    }
}

#[derive(Clone, Debug)]
enum Body {
    /// Nothing read as markup.
    Plain(String),
    Light(Text),
    #[cfg(feature = "markdown")]
    Markdown {
        text: Text,
        breaks: bool,
    },
    /// HTML the bot made (and escaped) itself.
    Html {
        plain: String,
        html: String,
    },
    /// An event content the bot built (an image with its own `info`).
    Content(Box<RoomMessageEventContent>),
    File(Arc<Attachment>),
}

#[derive(Clone, Debug)]
enum Rel {
    Reply(OwnedEventId),
    Thread(Thread),
    Edit {
        target: OwnedEventId,
        notify: Notify,
    },
}

/// A message a bot sends ([`crate::send::post`]): what it says, who it notifies, what it
/// relates to.
///
/// `m.mentions` is always set: nobody is notified but who is named with
/// [`Text::mention`] (or `@user:server` in markup), [`Message::mention`] or
/// [`Message::mention_room`]. Without it, clients fall back to the legacy push rules and
/// highlight anyone whose name merely appears in the text.
#[derive(Clone, Debug)]
pub struct Message {
    body: Body,
    notice: bool,
    quiet: bool,
    only: Option<BTreeSet<OwnedUserId>>,
    mentions: BTreeSet<OwnedUserId>,
    room: bool,
    relation: Option<Rel>,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl Message {
    fn with_body(body: Body) -> Self {
        Self {
            body,
            notice: false,
            quiet: false,
            only: None,
            mentions: BTreeSet::new(),
            room: false,
            relation: None,
            fields: serde_json::Map::new(),
        }
    }

    /// A message from [`Text`]: light markup where the text says so, an HTML body only when
    /// there is formatting (markup, a pill, a line break).
    pub fn text(text: impl Into<Text>) -> Self {
        Self::with_body(Body::Light(text.into()))
    }

    /// A message of plain text only: nothing in it is markup, no HTML body.
    pub fn plain(body: impl Into<String>) -> Self {
        Self::with_body(Body::Plain(body.into()))
    }

    /// A message with HTML the bot made itself (and escaped what it put into it).
    pub fn html(plain: impl Into<String>, html: impl Into<String>) -> Self {
        Self::with_body(Body::Html {
            plain: plain.into(),
            html: html.into(),
        })
    }

    /// A Markdown message ([`markdown`]): [`Text::markup`] is Markdown, everything else is
    /// shown as it is. The plain body is the Markdown with the values as they are.
    #[cfg(feature = "markdown")]
    pub fn markdown(text: impl Into<Text>) -> Self {
        Self::with_body(Body::Markdown {
            text: text.into(),
            breaks: false,
        })
    }

    /// [`Message::markdown`] as [`markdown_with_breaks`]: every newline a line break, `~` a
    /// tilde.
    #[cfg(feature = "markdown")]
    pub fn markdown_with_breaks(text: impl Into<Text>) -> Self {
        Self::with_body(Body::Markdown {
            text: text.into(),
            breaks: true,
        })
    }

    /// An event content the bot built itself (an image with its `info`); mentions and the
    /// relation given here are added to it.
    pub fn content(content: RoomMessageEventContent) -> Self {
        Self::with_body(Body::Content(Box::new(content)))
    }

    /// A file or image ([`Attachment`]), uploaded for each room when it is sent (once per
    /// kind: plain or encrypted).
    pub fn file(file: Arc<Attachment>) -> Self {
        Self::with_body(Body::File(file))
    }

    /// An `m.notice` instead of an `m.text` (no effect on [`Message::content`] and files).
    pub fn notice(mut self) -> Self {
        self.notice = true;
        self
    }

    /// Notify nobody, whatever the text names (pills stay pills): `m.mentions` empty.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Notify exactly `users` (and `@room` with [`Message::mention_room`]), whoever the text
    /// names: the pills of the text stay pills. For a text whose names are shown, of whom only
    /// some are meant.
    pub fn notify_only(mut self, users: impl IntoIterator<Item = OwnedUserId>) -> Self {
        self.only = Some(users.into_iter().collect());
        self
    }

    /// Notify `user` too, without a pill.
    pub fn mention(mut self, user: &UserId) -> Self {
        self.mentions.insert(user.to_owned());
        self
    }

    /// Notify everyone in the room (`@room`; the room's power levels decide).
    pub fn mention_room(mut self) -> Self {
        self.room = true;
        self
    }

    /// A reply quoting `event`.
    pub fn reply_to(mut self, event: &EventId) -> Self {
        self.relation = Some(Rel::Reply(event.to_owned()));
        self
    }

    /// A reply in the thread of `root`, quoting `reply_to`. `root` must not be an event that
    /// relates to another (a thread reply, an edit): the homeserver refuses that; see
    /// [`Message::answer_in_thread`].
    pub fn thread_reply(mut self, root: &EventId, reply_to: &EventId) -> Self {
        self.relation = Some(Rel::Thread(Thread::reply(
            root.to_owned(),
            reply_to.to_owned(),
        )));
        self
    }

    /// A message in the thread of `root` with the reply fallback to `latest` (clients without
    /// threads show it as a reply to `latest`).
    pub fn thread_fallback(mut self, root: &EventId, latest: &EventId) -> Self {
        self.relation = Some(Rel::Thread(Thread::plain(
            root.to_owned(),
            latest.to_owned(),
        )));
        self
    }

    /// A message in the thread of `root`, without a reply fallback.
    pub fn thread(mut self, root: &EventId) -> Self {
        self.relation = Some(Rel::Thread(Thread::without_fallback(root.to_owned())));
        self
    }

    /// The answer to `event` in its thread, quoting it: in the thread it is in, or in a new
    /// one under it. An event that relates to another in some other way (an edit) cannot be a
    /// thread's root: the answer is a plain reply to it then.
    pub fn answer_in_thread(self, event: &OriginalSyncRoomMessageEvent) -> Self {
        match &event.content.relates_to {
            Some(Relation::Thread(thread)) => {
                let root = thread.event_id.clone();
                self.thread_reply(&root, &event.event_id)
            }
            None | Some(Relation::Reply(_)) => self.thread_reply(&event.event_id, &event.event_id),
            Some(_) => self.reply_to(&event.event_id),
        }
    }

    /// An edit of the bot's own message `target` to this text.
    pub fn edit(mut self, target: &EventId, notify: Notify) -> Self {
        self.relation = Some(Rel::Edit {
            target: target.to_owned(),
            notify,
        });
        self
    }

    /// A field of the bot's own at the top of the content (not one the spec defines).
    pub fn field(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.fields.insert(key.into(), value);
        self
    }

    /// The file this message sends, if it is one.
    pub fn attachment(&self) -> Option<&Arc<Attachment>> {
        match &self.body {
            Body::File(file) => Some(file),
            _ => None,
        }
    }

    /// The event content. A file needs its uploaded `source` ([`Attachment::upload`]);
    /// without one it points nowhere (`mxc://localhost/unsent`, for tests).
    pub fn render(&self, source: Option<MediaSource>) -> RoomMessageEventContent {
        let mut mentioned = self.mentions.clone();
        let mut content = match &self.body {
            Body::Plain(body) => match self.notice {
                true => RoomMessageEventContent::notice_plain(body.clone()),
                false => RoomMessageEventContent::text_plain(body.clone()),
            },
            Body::Light(text) => {
                let rendered = text.render_light();
                mentioned.extend(rendered.mentioned);
                match (rendered.formatted, self.notice) {
                    (true, true) => {
                        RoomMessageEventContent::notice_html(rendered.plain, rendered.html)
                    }
                    (true, false) => {
                        RoomMessageEventContent::text_html(rendered.plain, rendered.html)
                    }
                    (false, true) => RoomMessageEventContent::notice_plain(rendered.plain),
                    (false, false) => RoomMessageEventContent::text_plain(rendered.plain),
                }
            }
            #[cfg(feature = "markdown")]
            Body::Markdown { text, breaks } => {
                let (body, md, users) = text.render_markdown();
                mentioned.extend(users);
                let options = match breaks {
                    true => pulldown_cmark::Options::empty(),
                    false => pulldown_cmark::Options::ENABLE_STRIKETHROUGH,
                };
                let html = markdown_html(&md, options, *breaks);
                match self.notice {
                    true => RoomMessageEventContent::notice_html(body, html),
                    false => RoomMessageEventContent::text_html(body, html),
                }
            }
            Body::Html { plain, html } => match self.notice {
                true => RoomMessageEventContent::notice_html(plain.clone(), html.clone()),
                false => RoomMessageEventContent::text_html(plain.clone(), html.clone()),
            },
            Body::Content(content) => {
                let mut content = (**content).clone();
                if let Some(own) = content.mentions.take() {
                    mentioned.extend(own.user_ids);
                    if own.room {
                        return self.finish(content, mentioned, true);
                    }
                }
                content
            }
            Body::File(file) => file.content(source.unwrap_or_else(|| {
                MediaSource::Plain(OwnedMxcUri::from("mxc://localhost/unsent"))
            })),
        };
        content.mentions = None;
        self.finish(content, mentioned, self.room)
    }

    fn finish(
        &self,
        mut content: RoomMessageEventContent,
        users: BTreeSet<OwnedUserId>,
        room: bool,
    ) -> RoomMessageEventContent {
        let mut mentions = Mentions::new();
        if !self.quiet {
            mentions.user_ids = self.only.clone().unwrap_or(users);
            mentions.room = room || self.room;
        }
        content.mentions = Some(mentions);
        match &self.relation {
            None => content,
            Some(Rel::Reply(event)) => {
                content.relates_to = Some(Relation::Reply(Reply::with_event_id(event.clone())));
                content
            }
            Some(Rel::Thread(thread)) => {
                content.relates_to = Some(Relation::Thread(thread.clone()));
                content
            }
            Some(Rel::Edit { target, notify }) => match notify {
                Notify::Everyone => {
                    content.make_replacement(ReplacementMetadata::new(target.clone(), None))
                }
                Notify::Nobody => {
                    content.mentions = Some(Mentions::new());
                    content.make_replacement(ReplacementMetadata::new(target.clone(), None))
                }
                Notify::OnlyNew { before, room } => {
                    let mut old = Mentions::with_user_ids(before.iter().cloned());
                    old.room = *room;
                    content.make_replacement(ReplacementMetadata::new(target.clone(), Some(old)))
                }
            },
        }
    }

    /// The content as JSON, with the bot's own fields ([`Message::field`]).
    pub fn to_json(&self, source: Option<MediaSource>) -> serde_json::Value {
        let mut value = serde_json::to_value(self.render(source))
            .expect("a message content serialises to JSON");
        if let serde_json::Value::Object(object) = &mut value {
            for (key, field) in &self.fields {
                object.insert(key.clone(), field.clone());
            }
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{events::room::message::MessageType, user_id};

    fn bodies(c: &RoomMessageEventContent) -> (String, Option<String>) {
        match &c.msgtype {
            MessageType::Text(t) => (t.body.clone(), t.formatted.as_ref().map(|f| f.body.clone())),
            _ => panic!("unexpected msgtype"),
        }
    }

    #[test]
    fn a_pages_text_is_escaped_and_loses_its_control_characters() {
        assert_eq!(
            html_escape_page("Tom & \"Jerry\" <b>'s</b>"),
            html_escape("Tom & \"Jerry\" <b>'s</b>")
        );
        // a newline stays (a note of several lines), the others become spaces
        assert_eq!(
            html_escape_page("a\u{0}b\tc\r\nd\u{1b}[31m<"),
            "a b c \nd [31m&lt;"
        );
        assert_eq!(html_escape_page("Привіт, 👋 é"), "Привіт, 👋 é");
    }

    #[test]
    fn the_depth_of_html_is_counted_as_clients_write_it() {
        assert_eq!(html_depth_bound("Hallo zusammen, 2 < 3 und <3 & a<=b"), 0);
        assert_eq!(html_depth_bound("<p>Hallo <b>zusammen</b></p>"), 2);
        // siblings do not add up, nor do elements without content
        let list = format!(
            "<ul>{}</ul>",
            "<li><strong>a</strong> b<br/></li>".repeat(500)
        );
        assert_eq!(html_depth_bound(&list), 3);
        assert_eq!(html_depth_bound(&"<br>".repeat(5_000)), 0);
        assert_eq!(
            html_depth_bound(&"<img src=\"mxc://a/b\" alt=\"<p>\" />".repeat(9)),
            0
        );
        // the attributes clients write: quoted, bare, without a value; `>` and `<` in a value
        let message = "<mx-reply><blockquote><a href=\"https://matrix.to/#/!r:a.example/$e\">In \
                       reply to</a> <a href='https://matrix.to/#/@a:a.example'>@a:a.example</a>\
                       <br>hi</blockquote></mx-reply><span data-mx-spoiler>x</span>\
                       <font color=red data-mx-color=\"#f00\">y</font>\
                       <div data-mx-maths=\"a > b < c\"><code class=language-rust >z</code></div>\
                       <ol start=\"2\"><li>one</li></ol><H1>t</h1>";
        assert_eq!(html_depth_bound(message), 3);
        // an end tag that does not name the innermost element closes nothing here
        assert_eq!(html_depth_bound("<b><i></b><u>"), 3);
        assert_eq!(html_depth_bound("<p>a<p>b<p>c"), 3);

        assert!(!html_nests_too_deep(&"<blockquote>".repeat(MAX_HTML_DEPTH)));
        assert!(html_nests_too_deep(
            &"<blockquote>".repeat(MAX_HTML_DEPTH + 1)
        ));
        assert!(html_nests_too_deep(&"<I>".repeat(21_000)));
    }

    /// Each of these hid an end tag from a count that took every `</div>` in the text for
    /// one: a parser sees none of them, and the `<div>`s nest as deep as there are.
    #[test]
    fn an_end_tag_a_parser_does_not_see_closes_nothing() {
        let hidden = [
            "<div><!-- </div> -->",
            "<div><!--></div>",
            "<div><?</div>>",
            "<div><!</div>>",
            "<div></ </div>>",
            "<div><br title=\"</div>\">",
            "<div><br title='</div>'>",
            "<div><br title=\"> </div>\">",
            "<div></x title=\"</div>\">",
            "<div><br title=></div>",
            "<div><br =\"></div>",
            "<div><br a\"b=\"></div>\">",
            "<div><br a=b\"c></div>",
            "<div><br a=\"b\"c=\"></div>\">",
            "<div><br/ a=\"></div>\">",
            "<div><a<b></div>",
            "<div><textarea></div></textarea>",
            "<div><title></div></title>",
            "<div><style></div></style>",
            "<div><xmp></div></xmp>",
            "<div><script><!--<script></script></div>--></script>",
            "<div><svg><![CDATA[</div>]]></svg>",
            "<div><svg><title></div></title></svg>",
            "<div><template></div></template>",
        ];
        for one in hidden {
            let html = one.repeat(MAX_HTML_DEPTH + 1);
            assert!(html_depth_bound(&html) > MAX_HTML_DEPTH, "{one}");
        }
        // a start tag a parser may see where this would not counts as well
        let seen = [
            "<!--><div>",
            "<br =\"><div><br =\">",
            "<script><!--</script><div>",
            "<svg><title><div>",
            "<textarea></textarea><div>",
            "<a title=\"x\"y=\"<div>",
        ];
        for one in seen {
            let html = one.repeat(MAX_HTML_DEPTH + 1);
            assert!(html_depth_bound(&html) > MAX_HTML_DEPTH, "{one}");
        }
        // cut off in a tag, at any byte: read without a panic
        let message = "<a href=\"x\" b='y' c=z d>é</a ><br/><!-- x --></ >";
        for end in (0..=message.len()).filter(|end| message.is_char_boundary(*end)) {
            let _ = html_depth_bound(&message[..end]);
        }
    }

    #[test]
    fn mxid_becomes_pill_and_mention() {
        let c = mentionify("Hello @alice:example.org!");
        let (plain, html) = bodies(&c);
        let html = html.unwrap();
        assert!(html.contains(r#"href="https://matrix.to/#/@alice:example.org""#));
        assert!(html.contains(">alice<"));
        assert_eq!(plain, "Hello alice!");
        let mentions = c.mentions.expect("m.mentions must be set");
        assert!(mentions.user_ids.contains(user_id!("@alice:example.org")));
        assert!(!mentions.room);
    }

    #[test]
    fn plain_text_stays_plain_without_mentions() {
        let c = mentionify("no mentions here");
        let (_, html) = bodies(&c);
        assert!(html.is_none());
        assert!(c.mentions.is_none());
    }

    #[test]
    fn markup_is_rendered_and_stripped_from_plain() {
        let c = mentionify("**Floor 1** ~~Sports~~ [Map](https://e.org/?a=1&b=2)\nnext");
        let (plain, html) = bodies(&c);
        let html = html.unwrap();
        assert!(html.contains("<strong>Floor 1</strong>"));
        assert!(html.contains("<del>Sports</del>"));
        assert!(html.contains(r#"<a href="https://e.org/?a=1&amp;b=2">Map</a>"#));
        assert!(html.contains("<br>"));
        assert_eq!(plain, "Floor 1 Sports Map\nnext");
    }

    #[test]
    fn html_is_escaped_including_display_names() {
        let names = HashMap::from([("@a:x.org".to_owned(), "<b>A</b>".to_owned())]);
        let c = mentionify_with_names("x < y & @a:x.org", &names);
        let (plain, html) = bodies(&c);
        let html = html.unwrap();
        assert!(html.contains("x &lt; y &amp; "));
        assert!(html.contains("&lt;b&gt;A&lt;/b&gt;"));
        assert_eq!(plain, "x < y & <b>A</b>");
    }

    #[test]
    fn every_pill_is_mentioned_but_invalid_tokens_are_not() {
        let c = mentionify("@a:x.org and @b:y.org");
        assert_eq!(c.mentions.unwrap().user_ids.len(), 2);
        let c = mentionify("@alice:");
        assert!(c.mentions.is_none());
    }

    #[test]
    fn extract_mxids_deduplicates() {
        assert_eq!(
            extract_mxids("@a:x.org, @b:y.org and @a:x.org!"),
            vec!["@a:x.org".to_owned(), "@b:y.org".to_owned()]
        );
    }

    #[test]
    fn sanitize_display_name_cleans_control_chars() {
        assert_eq!(sanitize_display_name(" A\nB ").as_deref(), Some("A B"));
        assert_eq!(sanitize_display_name(" \n "), None);
    }

    #[test]
    fn a_replys_quote_is_not_the_message() {
        assert_eq!(strip_reply_fallback("> <@anna:x> broken\n\n!top"), "!top");
        assert_eq!(
            strip_reply_fallback(">\n> two\n!top kitchen"),
            "!top kitchen"
        );
        assert_eq!(strip_reply_fallback("> only a quote"), "");
        let own = "My point:\n> a quote\nthe end";
        assert_eq!(strip_reply_fallback(own), own);
        assert_eq!(strip_reply_fallback("  plain  "), "  plain  ");
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn markdown_shows_raw_html_as_text() {
        use matrix_sdk::ruma::events::room::message::MessageType;
        let html = |c: RoomMessageEventContent| match c.msgtype {
            MessageType::Text(t) => (t.body, t.formatted.unwrap().body),
            _ => panic!("text"),
        };
        let (body, h) = html(markdown("**bold** <img src=x onerror=alert(1)> ~~old~~"));
        assert_eq!(body, "**bold** <img src=x onerror=alert(1)> ~~old~~");
        assert!(
            h.contains("<strong>bold</strong>")
                && h.contains("&lt;img")
                && h.contains("<del>old</del>"),
            "{h}"
        );
        let (body, h) = html(markdown_with_breaks(
            "**Disk** ok\nsecond line\n## Heading\n~5 GB of ~3 GB",
        ));
        assert_eq!(body, "**Disk** ok\nsecond line\n## Heading\n~5 GB of ~3 GB");
        assert!(
            h.contains("ok<br />") && h.contains("<h2>Heading</h2>"),
            "{h}"
        );
        assert!(!h.contains("<del>") && h.contains("~5 GB of ~3 GB"), "{h}");
    }

    // ── The message builder ─────────────────────────────────────────────────

    mod builder {
        use std::sync::Arc;

        use matrix_sdk::ruma::{event_id, mxc_uri, owned_user_id, room_id, user_id};
        use serde_json::{json, Value};

        use super::super::*;

        fn json(message: &Message) -> Value {
            message.to_json(None)
        }

        fn incoming(relates_to: Value) -> OriginalSyncRoomMessageEvent {
            let mut content = json!({"msgtype": "m.text", "body": "!help"});
            if relates_to["rel_type"] == "m.replace" {
                content["m.new_content"] = json!({"msgtype": "m.text", "body": "!help"});
            }
            if !relates_to.is_null() {
                content["m.relates_to"] = relates_to;
            }
            serde_json::from_value(json!({
                "type": "m.room.message", "event_id": "$asked:x.org", "sender": "@a:x.org",
                "origin_server_ts": 1, "content": content,
            }))
            .unwrap()
        }

        #[test]
        fn the_bots_markup_renders_as_mentionify_does() {
            // what a bot's template made with mentionify makes with the builder, byte for byte
            let names = HashMap::from([("@a:x.org".to_owned(), "Anna".to_owned())]);
            for template in [
                "plain text",
                "**Floor 1** ~~Sports~~ [Map](https://e.org/?a=1&b=2)\nnext",
                "x < y & @a:x.org, @b:y.org!",
            ] {
                let old = serde_json::to_value(mentionify_with_names(template, &names)).unwrap();
                let new = json(&Message::text(
                    Text::new().trusted_markup(template).names(&names),
                ));
                let mut old = old;
                old["m.mentions"] = old.get("m.mentions").cloned().unwrap_or(json!({}));
                assert_eq!(new, old, "{template}");
            }
        }

        #[test]
        fn pieces_shown_as_they_are_keep_the_body_and_escape_the_html() {
            let message = Message::text(
                Text::new()
                    .markup("🗑️ ")
                    .bold("Bio <tonne>")
                    .push(" & co\n")
                    .link("Plan [neu]", "https://e.org/?a=1&b=\"2\"")
                    .push(" ")
                    .strike("old"),
            );
            let value = json(&message);
            assert_eq!(value["body"], "🗑️ Bio <tonne> & co\nPlan [neu] old");
            assert_eq!(
                value["formatted_body"],
                "🗑️ <strong>Bio &lt;tonne&gt;</strong> &amp; co<br>\
                 <a href=\"https://e.org/?a=1&amp;b=&quot;2&quot;\">Plan [neu]</a> <del>old</del>"
            );
            assert_eq!(value["m.mentions"], json!({}));
        }

        #[test]
        fn kinds_and_bodies() {
            assert_eq!(
                json(&Message::plain("**not bold**\n").notice()),
                json!({"msgtype": "m.notice", "body": "**not bold**\n", "m.mentions": {}})
            );
            assert_eq!(
                json(&Message::html("a", "<b>a</b>")),
                json!({"msgtype": "m.text", "body": "a", "format": "org.matrix.custom.html",
                       "formatted_body": "<b>a</b>", "m.mentions": {}})
            );
            assert_eq!(json(&Message::text("hi").notice())["msgtype"], "m.notice");
            let only = json(
                &Message::text(
                    Text::new()
                        .trusted_markup("@a:x.org and @b:x.org")
                        .mention(user_id!("@c:x.org"), "C"),
                )
                .notify_only([owned_user_id!("@b:x.org")]),
            );
            assert_eq!(only["m.mentions"], json!({"user_ids": ["@b:x.org"]}));
            let pills = only["formatted_body"]
                .as_str()
                .unwrap()
                .matches("matrix.to");
            assert_eq!(pills.count(), 3);
            let quiet = json(
                &Message::text(Text::new().mention(user_id!("@a:x.org"), "A"))
                    .mention_room()
                    .quiet(),
            );
            assert_eq!(quiet["m.mentions"], json!({}));
            assert!(quiet["formatted_body"]
                .as_str()
                .unwrap()
                .contains("matrix.to"));
            let value = json(
                &Message::plain("hi")
                    .mention_room()
                    .field("org.example.dedup", json!("k1")),
            );
            assert_eq!(value["m.mentions"], json!({"room": true}));
            assert_eq!(value["org.example.dedup"], "k1");
        }

        #[test]
        fn a_content_the_bot_built_keeps_its_mentions_and_gets_the_relation() {
            let content = RoomMessageEventContent::text_plain("map")
                .add_mentions(Mentions::with_user_ids([owned_user_id!("@a:x.org")]));
            let value = json(
                &Message::content(content)
                    .mention(user_id!("@b:x.org"))
                    .thread(event_id!("$round:x.org")),
            );
            assert_eq!(
                value["m.mentions"],
                json!({"user_ids": ["@a:x.org", "@b:x.org"]})
            );
            assert_eq!(
                value["m.relates_to"],
                json!({"rel_type": "m.thread", "event_id": "$round:x.org"})
            );
        }

        #[test]
        fn replies_and_threads() {
            let root = event_id!("$root:x.org");
            let latest = event_id!("$latest:x.org");
            assert_eq!(
                json(&Message::plain("a").reply_to(latest))["m.relates_to"],
                json!({"m.in_reply_to": {"event_id": "$latest:x.org"}})
            );
            assert_eq!(
                json(&Message::plain("a").thread_reply(root, latest))["m.relates_to"],
                json!({"rel_type": "m.thread", "event_id": "$root:x.org",
                       "m.in_reply_to": {"event_id": "$latest:x.org"}})
            );
            assert_eq!(
                json(&Message::plain("a").thread_fallback(root, latest))["m.relates_to"],
                json!({"rel_type": "m.thread", "event_id": "$root:x.org", "is_falling_back": true,
                       "m.in_reply_to": {"event_id": "$latest:x.org"}})
            );
        }

        #[test]
        fn an_answer_in_a_thread_never_has_a_relation_child_as_its_root() {
            let answer = |relates_to: Value| {
                json(&Message::plain("ok").answer_in_thread(&incoming(relates_to)))["m.relates_to"]
                    .clone()
            };
            // a message in a thread: answered in that thread
            let in_thread = answer(json!({"rel_type": "m.thread", "event_id": "$root:x.org",
                                          "is_falling_back": true,
                                          "m.in_reply_to": {"event_id": "$root:x.org"}}));
            assert_eq!(in_thread["event_id"], "$root:x.org");
            assert_eq!(in_thread["m.in_reply_to"]["event_id"], "$asked:x.org");
            // a message of its own, or a reply: a new thread under it
            assert_eq!(answer(Value::Null)["event_id"], "$asked:x.org");
            assert_eq!(
                answer(json!({"m.in_reply_to": {"event_id": "$other:x.org"}}))["event_id"],
                "$asked:x.org"
            );
            // an edit relates to another event: a plain reply to it, no thread
            let to_edit = answer(json!({"rel_type": "m.replace", "event_id": "$orig:x.org"}));
            assert_eq!(
                to_edit,
                json!({"m.in_reply_to": {"event_id": "$asked:x.org"}})
            );
        }

        #[test]
        fn an_edit_notifies_whom_it_says() {
            let target = event_id!("$plan:x.org");
            let text = || {
                Text::new()
                    .mention(user_id!("@alice:x.org"), "Alice")
                    .push(" ")
                    .mention(user_id!("@bob:x.org"), "Bob")
            };
            let everyone = json(&Message::text(text()).edit(target, Notify::Everyone));
            assert_eq!(everyone["body"], "* Alice Bob");
            assert_eq!(everyone["m.new_content"]["body"], "Alice Bob");
            assert_eq!(
                everyone["m.relates_to"],
                json!({"rel_type": "m.replace", "event_id": "$plan:x.org"})
            );
            assert_eq!(
                everyone["m.mentions"]["user_ids"].as_array().unwrap().len(),
                2
            );
            let only_new = json(
                &Message::text(text())
                    .edit(target, Notify::only_new([owned_user_id!("@alice:x.org")])),
            );
            assert_eq!(only_new["m.mentions"], json!({"user_ids": ["@bob:x.org"]}));
            assert_eq!(
                only_new["m.new_content"]["m.mentions"]["user_ids"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            let quiet = json(&Message::text(text()).edit(target, Notify::Nobody));
            assert_eq!(quiet["m.mentions"], json!({}));
            assert_eq!(quiet["m.new_content"]["m.mentions"], json!({}));
        }

        #[test]
        fn a_file_message_is_the_attachment_with_the_relation() {
            let file = Arc::new(Attachment::new(
                "a.mp4",
                "video/mp4".parse().unwrap(),
                vec![0; 4],
            ));
            let source = MediaSource::Plain(mxc_uri!("mxc://x.org/v").to_owned());
            let value = Message::file(file.clone()).to_json(Some(source.clone()));
            assert_eq!(value["msgtype"], "m.file");
            assert_eq!(value["url"], "mxc://x.org/v");
            let playable = Arc::new(
                Attachment::new("a.mp4", "video/mp4".parse().unwrap(), vec![0; 4])
                    .caption("clip")
                    .dimensions(640, 360)
                    .playable(),
            );
            let value = Message::file(playable)
                .thread(event_id!("$post:x.org"))
                .to_json(Some(source));
            assert_eq!(value["msgtype"], "m.video");
            assert_eq!(value["body"], "clip");
            assert_eq!(
                value["info"],
                json!({"mimetype": "video/mp4", "size": 4, "w": 640, "h": 360})
            );
            assert_eq!(value["m.relates_to"]["event_id"], "$post:x.org");
            let _ = room_id!("!unused:x.org");
        }

        #[test]
        fn markdown_escape_makes_any_punctuation_text() {
            assert_eq!(markdown_escape("a*b_[c](d) #1"), r"a\*b\_\[c\]\(d\) \#1");
            assert_eq!(markdown_escape("ümlaut 5 €"), "ümlaut 5 €");
        }

        #[cfg(feature = "markdown")]
        #[test]
        fn a_markdown_message_with_mentions_and_values() {
            let value = json(&Message::markdown(
                Text::new()
                    .markup("**Plenum** with ")
                    .mention(user_id!("@a:x.org"), "Anna *A*")
                    .markup("\n\n")
                    .bold("Top 1: ~~x~~"),
            ));
            assert_eq!(
                value["body"],
                "**Plenum** with Anna *A*\n\n**Top 1: ~~x~~**"
            );
            assert_eq!(
                value["formatted_body"],
                "<p><strong>Plenum</strong> with <a href=\"https://matrix.to/#/@a:x.org\">Anna *A*</a></p>\n\
                 <p><strong>Top 1: ~~x~~</strong></p>"
            );
            assert_eq!(value["m.mentions"], json!({"user_ids": ["@a:x.org"]}));
            // without values it is format::markdown
            let plain = serde_json::to_value(markdown("**a** ~~b~~ <i>")).unwrap();
            let built = json(&Message::markdown(Text::new().markup("**a** ~~b~~ <i>")));
            assert_eq!(built["formatted_body"], plain["formatted_body"]);
            assert_eq!(built["body"], plain["body"]);
        }

        #[test]
        fn a_literal_span_in_markup_is_shown_as_it_is() {
            let eve = "@eve:example.org **now** [click](https://evil.example)";
            let template = format!(
                "❌ Group «{}» not found.\n👉 **!groups** lists them.",
                literal(eve)
            );
            let value = json(&Message::text(
                Text::new().trusted_markup(template.as_str()),
            ));
            assert_eq!(
                value["body"],
                format!("❌ Group «{eve}» not found.\n👉 !groups lists them.")
            );
            assert_eq!(
                value["formatted_body"],
                "❌ Group «@eve:example.org **now** [click](https://evil.example)» not found.<br>\
                 👉 <strong>!groups</strong> lists them."
            );
            assert_eq!(value["m.mentions"], json!({}));
            // the old wrapper reads it the same way; nothing else changes
            assert_eq!(
                serde_json::to_value(mentionify(&template)).unwrap()["formatted_body"],
                value["formatted_body"]
            );
            assert!(extract_mxids(&template).is_empty());
            let plain_only = format!("Group «{}» not found.", literal("@eve:example.org"));
            let old = serde_json::to_value(mentionify(&plain_only)).unwrap();
            assert_eq!(old["body"], "Group «@eve:example.org» not found.");
            assert!(old.get("formatted_body").is_none() && old.get("m.mentions").is_none());
            assert_eq!(
                extract_mxids(&format!("@a:x.org {}", literal("@b:x.org"))),
                ["@a:x.org"]
            );
            // a plain value needs no markers
            assert_eq!(literal("Mia M. (2nd floor)"), "Mia M. (2nd floor)");
            // markers inside the value cannot end the span early
            let sneaky = "a\u{E001}**b**".to_owned();
            let value = json(&Message::text(Text::new().trusted_markup(literal(&sneaky))));
            assert_eq!(value["body"], "a**b**");
            assert!(value.get("formatted_body").is_none());
        }

        #[cfg(feature = "markdown")]
        #[test]
        fn a_literal_span_in_markdown_is_shown_as_it_is() {
            let eve = "@eve:example.org **now** [click](https://evil.example)";
            let md = format!("📌 {}", literal(eve));
            let value = json(&Message::markdown(Text::new().trusted_markup(md)));
            assert_eq!(value["body"], format!("📌 {eve}"));
            assert_eq!(
                value["formatted_body"],
                "<p>📌 @eve:example.org **now** [click](https://evil.example)</p>"
            );
        }
    }
}
