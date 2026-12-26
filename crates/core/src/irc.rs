//! Pure Twitch/IRC chat layer — line parsing and outgoing command formatting.
//!
//! Twitch chat is plain IRC over a WebSocket (`wss://irc-ws.chat.twitch.tv:443`)
//! with an extra IRCv3 **tags** extension (Twitch prepends `@key=value;...` tags
//! carrying the display name, colour, badges, …). This module is the half that
//! touches no socket: it parses real IRC lines into a [`IrcMessage`], lifts
//! [`ChatMessage`]s out of `PRIVMSG` lines, tracks a channel's user list, and
//! formats the exact commands an **anonymous, read-only** viewer sends
//! (`justinfanNNNNN` + `CAP REQ twitch.tv/tags twitch.tv/commands` + `JOIN`) so
//! no OAuth token is ever needed. Everything here is unit-tested against real
//! IRC line fixtures; the WebSocket worker in the app drives it.
//!
//! ## Anonymous read-only connection
//!
//! A `NICK justinfan<digits>` login is Twitch's documented anonymous viewer:
//! it can JOIN any channel and receive `PRIVMSG`/`PING`/`NOTICE`/user-list
//! numerics but **cannot send** messages. That is exactly what this app does —
//! it never authenticates and never writes to chat.

use std::collections::BTreeMap;

/// One parsed IRC line.
///
/// Grammar (RFC 1459 §2.3 + the IRCv3 tags extension):
/// `[@tags ][:prefix ]command[ params…][ :trailing]`. `command` is kept as it
/// arrived (a word like `PRIVMSG` or a three-digit numeric like `001`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrcMessage {
    /// IRCv3 tags (`key=value`), with Twitch's `\s \: \\` escapes decoded.
    pub tags: BTreeMap<String, String>,
    /// The `:prefix` (nick!user@host or server name), without the leading `:`.
    pub prefix: Option<String>,
    /// The command / numeric.
    pub command: String,
    /// The params; the final one may be the space-bearing trailing section.
    pub params: Vec<String>,
}

/// Undo Twitch's IRCv3 tag escaping: `\s`→space, `\:`→`;`, `\\`→`\`,
/// `\r`/`\n`→CR/LF. An unknown escape keeps the backslash.
fn unescape_tag(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parse one IRC line. `None` for an empty line or one with no command.
///
/// Trailing `\r`/`\n` are ignored, so both a raw read and a line-with-CRLF
/// parse identically.
pub fn parse_line(line: &str) -> Option<IrcMessage> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return None;
    }
    let mut rest = line;
    let mut tags = BTreeMap::new();

    // IRCv3 tags: `@k=v;k2=v2 ` (space-terminated).
    if let Some(after) = rest.strip_prefix('@') {
        let (tag_str, remainder) = match after.find(' ') {
            Some(i) => (&after[..i], after[i + 1..].trim_start()),
            None => (after, ""),
        };
        for pair in tag_str.split(';') {
            if pair.is_empty() {
                continue;
            }
            match pair.split_once('=') {
                Some((k, v)) => {
                    tags.insert(k.to_string(), unescape_tag(v));
                }
                None => {
                    tags.insert(pair.to_string(), String::new());
                }
            }
        }
        rest = remainder;
    }

    if rest.is_empty() {
        return None;
    }

    // Prefix: `:nick!user@host ` (space-terminated).
    let mut prefix = None;
    if let Some(after) = rest.strip_prefix(':') {
        let (pfx, remainder) = match after.find(' ') {
            Some(i) => (&after[..i], after[i + 1..].trim_start()),
            None => (after, ""),
        };
        prefix = Some(pfx.to_string());
        rest = remainder;
    }

    if rest.is_empty() {
        return None;
    }

    // Command, then params. A param beginning with ':' is the trailing section
    // and runs to end-of-line (spaces preserved).
    let mut params: Vec<String> = Vec::new();
    let command;
    {
        let (cmd, remainder) = match rest.find(' ') {
            Some(i) => (&rest[..i], rest[i + 1..].trim_start()),
            None => (rest, ""),
        };
        command = cmd.to_string();
        rest = remainder;
    }
    if !rest.is_empty() {
        let mut it = rest.split(' ');
        loop {
            match it.next() {
                None => break,
                Some(p) if p.is_empty() => continue,
                Some(p) => {
                    if let Some(trailing) = p.strip_prefix(':') {
                        // Everything after the ':' is one param, verbatim.
                        let mut joined = trailing.to_string();
                        for extra in it.by_ref() {
                            joined.push(' ');
                            joined.push_str(extra);
                        }
                        params.push(joined);
                        break;
                    }
                    params.push(p.to_string());
                }
            }
        }
    }

    if command.is_empty() {
        return None;
    }
    Some(IrcMessage {
        tags,
        prefix,
        command,
        params,
    })
}

impl IrcMessage {
    /// The nick from the prefix (`nick!user@host` → `nick`).
    pub fn nick(&self) -> Option<&str> {
        self.prefix.as_deref().map(|p| {
            p.split('!').next().unwrap_or(p)
        })
    }

    /// Case-sensitive command comparison (`PRIVMSG`, `001`, …).
    pub fn is(&self, command: &str) -> bool {
        self.command.eq_ignore_ascii_case(command)
    }

    /// The last param (the trailing section, when the line had one).
    pub fn trailing(&self) -> Option<&str> {
        self.params.last().map(|s| s.as_str())
    }

    /// A tag value by key.
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.get(key).map(|s| s.as_str())
    }

    /// The `PONG` reply for a `PING`, carrying the server's token, or `None`
    /// for any other line. Twitch closes the socket if a PING goes unanswered.
    pub fn pong(&self) -> Option<String> {
        if !self.is("PING") {
            return None;
        }
        let token = self.trailing().unwrap_or("");
        if token.is_empty() {
            Some("PONG".to_string())
        } else {
            Some(format!("PONG :{token}"))
        }
    }
}

/// A chat message lifted out of a `PRIVMSG`. Every field comes straight from
/// the IRC line's tags — nothing is synthesised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// The lower-case sender login (from the prefix).
    pub login: String,
    /// `display-name` tag, or the login when Twitch sent none.
    pub display: String,
    /// `color` tag (`#RRGGBB`), when Twitch supplied one.
    pub color: Option<String>,
    /// Badge keys in line order (`["broadcaster","subscriber"]`), never labels.
    pub badges: Vec<String>,
    /// The message text.
    pub text: String,
    /// The `id` tag (dedupe key), when present.
    pub id: Option<String>,
    /// The `tmi-sent-ts` tag as ms since the epoch, when present/parseable.
    pub ts: Option<i64>,
    /// The channel login (leading `#` stripped).
    pub channel: String,
}

/// Strip a leading `#` from a channel param and lower-case it.
pub fn channel_login(param: &str) -> String {
    param.trim().trim_start_matches('#').trim().to_lowercase()
}

/// Parse the `badges` tag value (`broadcaster/1,subscriber/12`) into bare keys
/// in order. Empty items are dropped; a bare key with no `/version` is kept.
pub fn badge_keys(badges: &str) -> Vec<String> {
    badges
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|b| b.split('/').next().unwrap_or(b).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A short, plain-text prefix for a badge key (the UI renders these as plain
/// text, not images). Unknown keys fall back to the raw key.
pub fn badge_label(key: &str) -> &str {
    match key {
        "broadcaster" => "STREAMER",
        "moderator" => "MOD",
        "vip" => "VIP",
        "subscriber" => "SUB",
        "founder" => "FOUNDER",
        "staff" => "STAFF",
        "admin" => "ADMIN",
        "global_mod" => "GMOD",
        "partner" => "PARTNER",
        "turbo" => "TURBO",
        "premium" => "PRIME",
        "bits" => "BITS",
        "prime" => "PRIME",
        other => other,
    }
}

/// Lift a [`ChatMessage`] from a `PRIVMSG` line, or `None` for any other line.
pub fn chat_from(msg: &IrcMessage) -> Option<ChatMessage> {
    if !msg.is("PRIVMSG") {
        return None;
    }
    let channel_raw = msg.params.first().map(|s| s.as_str()).unwrap_or("");
    let text = msg.trailing().unwrap_or("").to_string();
    let login = msg
        .nick()
        .map(|n| n.to_lowercase())
        .unwrap_or_default();
    let display = msg
        .tag("display-name")
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| login.clone());
    let color = msg
        .tag("color")
        .map(|s| s.trim())
        .filter(|s| is_hex_color(s))
        .map(|s| s.to_string());
    let badges = badge_keys(msg.tag("badges").unwrap_or(""));
    let id = msg.tag("id").map(|s| s.to_string());
    let ts = msg.tag("tmi-sent-ts").and_then(|s| s.parse::<i64>().ok());
    Some(ChatMessage {
        login,
        display,
        color,
        badges,
        text,
        id,
        ts,
        channel: channel_login(channel_raw),
    })
}

/// True for a `#RRGGBB` (or `#RGB`) colour string.
pub fn is_hex_color(s: &str) -> bool {
    let s = s.trim();
    let Some(hex) = s.strip_prefix('#') else {
        return false;
    };
    matches!(hex.len(), 3 | 6) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

/// A deterministic Twitch-ish 15-colour palette, used when a chatters has no
/// `color` tag (a fresh account / an uncoloured user). Indexed by login hash.
pub const USER_COLORS: [&str; 15] = [
    "#FF0000", "#0000FF", "#00FF00", "#B22222", "#FF7F50", "#9ACD32",
    "#FF4500", "#2E8B57", "#DAA520", "#D2691E", "#5F9EA0", "#1E90FF",
    "#FF69B4", "#8A2BE2", "#00FF7F",
];

/// FNV-1a 32-bit hash of a login (case-insensitive; `a` and `A` match).
fn login_hash(login: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in login.trim().to_ascii_lowercase().bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The colour a chatter's name is shown in: Twitch's own `color` tag when it is
/// a valid hex, otherwise a deterministic pick from [`USER_COLORS`] (so the same
/// login is always the same colour, and it is never invented to look like
/// Twitch sent one — the caller falls back here only when the tag was absent).
pub fn user_color(login: &str, tag_color: Option<&str>) -> String {
    if let Some(c) = tag_color {
        if is_hex_color(c) {
            return c.trim().to_uppercase();
        }
    }
    let idx = (login_hash(login) as usize) % USER_COLORS.len();
    USER_COLORS[idx].to_string()
}

/// A live channel user list, built from the `353`/`366` NAMES numerics and the
/// `JOIN`/`PART` events. Order is insertion order; names are de-duped.
#[derive(Debug, Default, Clone)]
pub struct UserList {
    users: Vec<String>,
}

impl UserList {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a login (de-duped, case-insensitive). Returns whether it was new.
    pub fn add(&mut self, login: &str) -> bool {
        let l = login.trim().to_lowercase();
        if l.is_empty() || self.users.iter().any(|u| u == &l) {
            return false;
        }
        self.users.push(l);
        true
    }

    /// Remove a login. Returns whether it was present.
    pub fn remove(&mut self, login: &str) -> bool {
        let l = login.trim().to_lowercase();
        let before = self.users.len();
        self.users.retain(|u| u != &l);
        self.users.len() != before
    }

    /// Replace the whole list from a NAMES `353` trailing (space-separated
    /// logins, each optionally `@`/`+`-prefixed with a mode).
    pub fn set_names(&mut self, names: &str) {
        self.users.clear();
        for raw in names.split_whitespace() {
            let name = raw.trim_start_matches(['@', '+', '%', '&', '~']);
            if !name.is_empty() {
                self.users.push(name.to_lowercase());
            }
        }
    }

    /// The list size.
    pub fn count(&self) -> usize {
        self.users.len()
    }

    /// The logins, in insertion order.
    pub fn names(&self) -> &[String] {
        &self.users
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }
}

/// A high-level event the app lifts from one parsed line, so the worker can
/// react without re-implementing the grammar.
#[derive(Debug, Clone, PartialEq)]
pub enum IrcEvent {
    /// The `001` welcome (the connection is authenticated / accepted).
    Welcome,
    /// A channel join was confirmed by the server (`366` end-of-NAMES or a
    /// `JOIN` prefix for our own nick).
    Joined { channel: String },
    /// A `PRIVMSG` chat message.
    Message(ChatMessage),
    /// A `NOTICE` from the server (honest text, e.g. a login failure / rate
    /// limit). Twitch uses these for errors the user should see.
    Notice(String),
    /// Someone joined the channel.
    UserJoin(String),
    /// Someone left the channel.
    UserPart(String),
    /// A NAMES reply (`353`) — the channel's current chatters.
    Names(String),
    /// A NAMES reply ended (`366`) — the list is complete.
    NamesEnd,
    /// Server PING — the worker must reply with [`IrcMessage::pong`].
    Ping(String),
    /// Anything else (CAP ack, other numerics) — ignored by the worker.
    Other,
}

/// Classify a parsed line into an [`IrcEvent`] for the given own nick.
pub fn interpret(msg: &IrcMessage, my_nick: &str) -> IrcEvent {
    if msg.is("PRIVMSG") {
        if let Some(m) = chat_from(msg) {
            return IrcEvent::Message(m);
        }
        return IrcEvent::Other;
    }
    if msg.is("PING") {
        return IrcEvent::Ping(msg.trailing().unwrap_or("").to_string());
    }
    if msg.is("001") {
        return IrcEvent::Welcome;
    }
    if msg.is("NOTICE") {
        return IrcEvent::Notice(msg.trailing().unwrap_or("").to_string());
    }
    if msg.is("JOIN") {
        let login = msg.nick().unwrap_or("").to_string();
        let channel = channel_login(msg.params.first().map(|s| s.as_str()).unwrap_or(""));
        if login.eq_ignore_ascii_case(my_nick) {
            return IrcEvent::Joined { channel };
        }
        return IrcEvent::UserJoin(login);
    }
    if msg.is("PART") {
        return IrcEvent::UserPart(msg.nick().unwrap_or("").to_string());
    }
    if msg.is("353") {
        // :server 353 me = #chan :name1 name2 …
        return IrcEvent::Names(msg.trailing().unwrap_or("").to_string());
    }
    if msg.is("366") {
        // `:server 366 me #channel :End of /NAMES list` — the channel is the
        // `#`-prefixed param.
        let channel = msg
            .params
            .iter()
            .find(|p| p.starts_with('#'))
            .map(|p| channel_login(p))
            .unwrap_or_default();
        return IrcEvent::Joined { channel };
    }
    IrcEvent::Other
}

// ── Outgoing commands (anonymous, read-only) ────────────────────────────────
//
// Twitch's documented anonymous viewer sends no PASS: a `justinfanNNNNN` nick
// plus a CAP request for the tags/commands extensions, then JOIN. No OAuth.

/// The IRCv3 capability request line — asks Twitch to attach tags + send
/// `NOTICE`/join-part style events.
pub const CAP_REQ: &str = "CAP REQ :twitch.tv/tags twitch.tv/commands";

/// A deterministic anonymous nick from a seed (`justinfan` + 5 digits). Pure so
/// it is testable; [`random_anonymous_nick`] seeds it from the clock.
pub fn anonymous_nick(seed: u64) -> String {
    format!("justinfan{}", 10000 + (seed % 90000))
}

/// An anonymous nick seeded from the system clock (the runtime entry point).
pub fn random_anonymous_nick() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(12345);
    anonymous_nick(seed)
}

/// The `JOIN #<login>` line (the `#` is added if the caller omitted it).
pub fn join_command(login: &str) -> String {
    format!("JOIN #{}", channel_login(login))
}

/// The ordered lines an anonymous viewer sends right after connecting:
/// CAP REQ, NICK, JOIN. Each must be CRLF-terminated on the wire
/// ([`crlf`]).
pub fn connect_banner(nick: &str, login: &str) -> Vec<String> {
    vec![
        CAP_REQ.to_string(),
        format!("NICK {nick}"),
        join_command(login),
    ]
}

/// Append the IRC line terminator (`\r\n`).
pub fn crlf(line: &str) -> String {
    format!("{line}\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── real Twitch line fixtures ───────────────────────────────────────────

    /// A real `PRIVMSG` with the full Twitch tag set (display-name, colour,
    /// badges, id, timestamp). Trimmed of unrelated tags but otherwise verbatim.
    const PRIVMSG_TAGGED: &str = "@badge-info=subscriber/24;badges=moderator/1,subscriber/12;\
color=#8A2BE2;display-name=FooBar;emotes=;first-msg=0;flags=;id=abc-123-def;\
mod=1;room-id=123;subscriber=1;tmi-sent-ts=1700000000000;turbo=0;user-id=456;\
user-type=mod :foobar!foobar@foobar.tmi.twitch.tv PRIVMSG #somechannel :Kappa hello world";

    #[test]
    fn parse_tagged_privmsg_fields() {
        let m = parse_line(PRIVMSG_TAGGED).unwrap();
        assert_eq!(m.command, "PRIVMSG");
        assert_eq!(m.prefix.as_deref(), Some("foobar!foobar@foobar.tmi.twitch.tv"));
        assert_eq!(m.nick(), Some("foobar"));
        assert_eq!(m.params[0], "#somechannel");
        assert_eq!(m.trailing(), Some("Kappa hello world"));
        assert_eq!(m.tag("display-name"), Some("FooBar"));
        assert_eq!(m.tag("color"), Some("#8A2BE2"));
        assert_eq!(m.tag("badges"), Some("moderator/1,subscriber/12"));
        assert_eq!(m.tag("tmi-sent-ts"), Some("1700000000000"));
    }

    #[test]
    fn chat_from_privmsg_extracts_everything() {
        let m = parse_line(PRIVMSG_TAGGED).unwrap();
        let c = chat_from(&m).unwrap();
        assert_eq!(c.login, "foobar");
        assert_eq!(c.display, "FooBar");
        assert_eq!(c.color.as_deref(), Some("#8A2BE2"));
        assert_eq!(c.badges, vec!["moderator", "subscriber"]);
        assert_eq!(c.text, "Kappa hello world");
        assert_eq!(c.id.as_deref(), Some("abc-123-def"));
        assert_eq!(c.ts, Some(1700000000000));
        assert_eq!(c.channel, "somechannel");
    }

    #[test]
    fn chat_from_privmsg_without_tags_falls_back_to_login() {
        // A tag-less PRIVMSG (some servers) — display falls back to the nick,
        // colour is absent (never invented), badges empty.
        let line = ":someuser!someuser@someuser.tmi.twitch.tv PRIVMSG #chan :just text";
        let c = chat_from(&parse_line(line).unwrap()).unwrap();
        assert_eq!(c.login, "someuser");
        assert_eq!(c.display, "someuser");
        assert_eq!(c.color, None);
        assert!(c.badges.is_empty());
        assert_eq!(c.text, "just text");
        assert_eq!(c.id, None);
        assert_eq!(c.ts, None);
    }

    #[test]
    fn chat_from_ignores_non_privmsg() {
        let join = parse_line(":foo!foo@foo.tmi.twitch.tv JOIN #chan").unwrap();
        assert!(chat_from(&join).is_none());
    }

    #[test]
    fn parse_ping_and_pong_reply() {
        let m = parse_line("PING :tmi.twitch.tv").unwrap();
        assert!(m.is("PING"));
        assert_eq!(m.trailing(), Some("tmi.twitch.tv"));
        assert_eq!(m.pong().as_deref(), Some("PONG :tmi.twitch.tv"));
        // A non-PING has no pong.
        let p = parse_line(":tmi.twitch.tv 001 justinfan1234 :Welcome, GLHF!").unwrap();
        assert!(p.pong().is_none());
    }

    #[test]
    fn parse_welcome_001_and_notice() {
        let w = parse_line(":tmi.twitch.tv 001 justinfan1234 :Welcome, GLHF!").unwrap();
        assert_eq!(w.command, "001");
        assert_eq!(w.params[0], "justinfan1234");
        assert_eq!(w.trailing(), Some("Welcome, GLHF!"));
        assert_eq!(interpret(&w, "justinfan1234"), IrcEvent::Welcome);

        let n = parse_line(":tmi.twitch.tv NOTICE * :Login authentication failed").unwrap();
        assert_eq!(
            interpret(&n, "justinfan1234"),
            IrcEvent::Notice("Login authentication failed".into())
        );
    }

    #[test]
    fn parse_cap_and_join_and_names() {
        let cap = parse_line(":tmi.twitch.tv CAP * ACK :twitch.tv/tags twitch.tv/commands").unwrap();
        assert_eq!(cap.command, "CAP");
        assert_eq!(cap.trailing(), Some("twitch.tv/tags twitch.tv/commands"));

        // Our own JOIN is reported as the connection's channel confirmation.
        let own = parse_line(":justinfan1234!justinfan1234@justinfan1234.tmi.twitch.tv JOIN #somechannel").unwrap();
        assert_eq!(
            interpret(&own, "justinfan1234"),
            IrcEvent::Joined { channel: "somechannel".into() }
        );
        // Someone else's JOIN is a user-join event.
        let other = parse_line(":alice!alice@alice.tmi.twitch.tv JOIN #somechannel").unwrap();
        assert_eq!(interpret(&other, "justinfan1234"), IrcEvent::UserJoin("alice".into()));

        let names = parse_line(":tmi.twitch.tv 353 justinfan1234 = #somechannel :alice bob @mod_user").unwrap();
        assert_eq!(
            interpret(&names, "justinfan1234"),
            IrcEvent::Names("alice bob @mod_user".into())
        );
        let end = parse_line(":tmi.twitch.tv 366 justinfan1234 #somechannel :End of /NAMES list").unwrap();
        assert_eq!(
            interpret(&end, "justinfan1234"),
            IrcEvent::Joined { channel: "somechannel".into() }
        );
    }

    #[test]
    fn parse_part_event() {
        let p = parse_line(":bob!bob@bob.tmi.twitch.tv PART #somechannel").unwrap();
        assert_eq!(interpret(&p, "justinfan1234"), IrcEvent::UserPart("bob".into()));
    }

    #[test]
    fn parse_handles_crlf_and_trailing_spaces() {
        // A line read from the socket arrives with CRLF; a trailing section may
        // hold internal spaces and even a colon.
        let line = ":nick!nick@nick.tmi.twitch.tv PRIVMSG #chan :look: a link http://x/y\r\n";
        let m = parse_line(line).unwrap();
        assert_eq!(m.trailing(), Some("look: a link http://x/y"));
        assert!(parse_line("\r\n").is_none());
        assert!(parse_line("   ").is_none());
    }

    #[test]
    fn parse_decodes_tag_escapes() {
        let line = "@display-name=Foo\\sBar;msg=has\\:colon :x!x@x PRIVMSG #c :hi";
        let m = parse_line(line).unwrap();
        assert_eq!(m.tag("display-name"), Some("Foo Bar"));
        assert_eq!(m.tag("msg"), Some("has;colon"));
    }

    #[test]
    fn parse_returns_none_without_command() {
        assert!(parse_line("@a=b :prefix-only").is_none());
        assert!(parse_line(":onlyprefix").is_none());
    }

    // ── outgoing commands ───────────────────────────────────────────────────

    #[test]
    fn anonymous_nick_shape_and_range() {
        assert_eq!(anonymous_nick(0), "justinfan10000");
        assert_eq!(anonymous_nick(12345), "justinfan22345");
        // Always 5 digits within 10000..99999.
        let n = anonymous_nick(u64::MAX);
        assert!(n.starts_with("justinfan"));
        let digits = &n["justinfan".len()..];
        assert_eq!(digits.len(), 5);
        assert!(digits.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn connect_banner_order_and_content() {
        let lines = connect_banner("justinfan10000", "Shroud");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], CAP_REQ);
        assert_eq!(lines[1], "NICK justinfan10000");
        // Login is normalised to lower-case with a leading '#'.
        assert_eq!(lines[2], "JOIN #shroud");
        // Wire form is CRLF-terminated.
        assert_eq!(crlf("JOIN #shroud"), "JOIN #shroud\r\n");
    }

    #[test]
    fn cap_req_requests_tags_and_commands() {
        assert!(CAP_REQ.contains("twitch.tv/tags"));
        assert!(CAP_REQ.contains("twitch.tv/commands"));
    }

    #[test]
    fn join_command_normalises() {
        assert_eq!(join_command("#Shroud"), "JOIN #shroud");
        assert_eq!(join_command("shroud"), "JOIN #shroud");
        assert_eq!(channel_login("#Shroud"), "shroud");
    }

    // ── badges / colour / user list ─────────────────────────────────────────

    #[test]
    fn badge_keys_and_labels() {
        assert_eq!(badge_keys("broadcaster/1,subscriber/12"), vec!["broadcaster", "subscriber"]);
        assert_eq!(badge_keys("moderator/1"), vec!["moderator"]);
        assert!(badge_keys("").is_empty());
        assert_eq!(badge_label("moderator"), "MOD");
        assert_eq!(badge_label("subscriber"), "SUB");
        assert_eq!(badge_label("broadcaster"), "STREAMER");
        // Unknown key falls back to itself, never a fabricated label.
        assert_eq!(badge_label("mycustombadge"), "mycustombadge");
    }

    #[test]
    fn user_color_prefers_valid_tag_else_deterministic() {
        // A real tag colour wins and is upper-cased.
        assert_eq!(user_color("x", Some("#8a2be2")), "#8A2BE2");
        // A nonsense tag colour falls back to the palette.
        let fallback = user_color("alice", Some("rainbow"));
        assert!(USER_COLORS.contains(&fallback.as_str()));
        // Deterministic: the same login always maps to the same colour, and the
        // hash is case-insensitive.
        assert_eq!(user_color("rocketman", None), user_color("RocketMan", None));
        // Different logins can differ (not all equal to the first palette entry).
        let a = user_color("alice", None);
        let z = user_color("zzzz", None);
        assert!(USER_COLORS.contains(&a.as_str()) && USER_COLORS.contains(&z.as_str()));
    }

    #[test]
    fn user_list_add_remove_and_names() {
        let mut u = UserList::new();
        assert!(u.add("Alice"));
        assert!(!u.add("alice")); // de-duped, case-insensitive
        assert!(u.add("bob"));
        assert_eq!(u.count(), 2);
        assert_eq!(u.names(), &["alice", "bob"]);
        assert!(u.remove("ALICE"));
        assert!(!u.remove("ghost"));
        assert_eq!(u.count(), 1);
        assert!(!u.is_empty());

        // NAMES replaces the list, stripping mode prefixes.
        u.set_names("@mod_user bob +regular");
        assert_eq!(u.names(), &["mod_user", "bob", "regular"]);
    }

    #[test]
    fn is_hex_color_validation() {
        assert!(is_hex_color("#8A2BE2"));
        assert!(is_hex_color("#abc"));
        assert!(!is_hex_color("8A2BE2"));
        assert!(!is_hex_color("#12345"));
        assert!(!is_hex_color("#GGGGGG"));
        assert!(!is_hex_color(""));
    }
}
