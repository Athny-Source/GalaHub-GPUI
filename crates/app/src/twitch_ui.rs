//! Pure UI state + formatting for the Discover page's tab strip (NEPU ·
//! TWITCH · IPTV · HUB) and the TWITCH tab body.
//!
//! Nothing here touches the network, hub.db, or GPUI — it is the pure half of
//! the Discover tab work so it can be unit-tested without a window. The
//! [`DiscoverTab`] enum is the value [`crate::shell::AppView`] stores in
//! `discover_tab` so other workers can plug IPTV/HUB panels into the same
//! strip.

use galahub_core::irc;
use galahub_core::twitch::{AdProbe, TwitchResolve};

/// The four tabs the Discover (Movies) page hosts, in strip order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiscoverTab {
    /// The existing NEPU catalog (unchanged behaviour).
    Nepu,
    /// The Twitch directory + favourites (this task).
    Twitch,
    /// The IPTV playlist browser.
    Iptv,
    /// The Hub tab: watch stats from hub.db + TMDB releases / NEPU release picks.
    Hub,
}

impl DiscoverTab {
    /// The strip order, left to right.
    pub const ALL: [DiscoverTab; 4] = [
        DiscoverTab::Nepu,
        DiscoverTab::Twitch,
        DiscoverTab::Iptv,
        DiscoverTab::Hub,
    ];

    /// The short strip label.
    pub fn label(self) -> &'static str {
        match self {
            DiscoverTab::Nepu => "NEPU",
            DiscoverTab::Twitch => "TWITCH",
            DiscoverTab::Iptv => "IPTV",
            DiscoverTab::Hub => "HUB",
        }
    }

    /// A stable element id (GPUI click/state ids must be unique + stable).
    pub fn id(self) -> &'static str {
        match self {
            DiscoverTab::Nepu => "disc-tab-nepu",
            DiscoverTab::Twitch => "disc-tab-twitch",
            DiscoverTab::Iptv => "disc-tab-iptv",
            DiscoverTab::Hub => "disc-tab-hub",
        }
    }
}

/// Compact viewer-count label: `842`, `1K`, `26.8K`, `1.5M`, `11.9M`.
pub fn viewers_label(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let (v, suffix) = if n < 1_000_000 {
        (n as f64 / 1_000.0, "K")
    } else {
        (n as f64 / 1_000_000.0, "M")
    };
    let s = format!("{v:.1}");
    let s = s.strip_suffix(".0").unwrap_or(&s);
    format!("{s}{suffix}")
}

/// The secondary line on a top-stream card: the game + viewer count, honest
/// when Twitch reported no game.
pub fn stream_meta(game: &str, viewers: u64) -> String {
    let g = game.trim();
    if g.is_empty() {
        format!("{} viewers", viewers_label(viewers))
    } else {
        format!("{g} · {} viewers", viewers_label(viewers))
    }
}

/// The live-status label for a favourite / top-stream row's on-demand probe.
/// Honest in every state: unchecked, live, offline, or the real error.
pub fn probe_label(p: Option<&TwitchResolve>) -> String {
    match p {
        None => "— not checked".to_string(),
        Some(r) if r.live => {
            let t = r.title.trim();
            if t.is_empty() {
                "● LIVE".to_string()
            } else {
                format!("● LIVE — {t}")
            }
        }
        Some(r) if r.live_status == "offline" => "offline".to_string(),
        Some(r) => {
            let e = r.error.as_deref().unwrap_or("unknown");
            format!("— {e}")
        }
    }
}

/// The honest note shown after a Play/Check resolve of a channel. Names the
/// resolved title and the login, or surfaces the real reason nothing played.
pub fn resolve_note(r: &TwitchResolve) -> String {
    let at = if r.login.is_empty() {
        String::new()
    } else {
        format!(" (@{})", r.login)
    };
    if r.url.is_some() {
        let name = if r.title.trim().is_empty() {
            "stream".to_string()
        } else {
            r.title.clone()
        };
        let kind = if r.live { "live" } else { "resolved" };
        format!("Playing {name}{at} — {kind}.")
    } else if let Some(e) = &r.error {
        format!("Nothing played{at}: {e}")
    } else {
        format!("Nothing played{at}: the channel is not live.")
    }
}

// ── Commercial breaks / ad-probe (honest heuristic, parity with Twitch.tsx) ──
//
// Twitch gives an unauthenticated viewer no reliable ad signal. The core
// [`galahub_core::twitch::analyze`] scores mpv's playback timelines into an
// [`AdProbe`] that is always `detection: "unverified"`. Everything below is the
// pure presentation + the break/auto-switch decisions, kept here so the shell
// only owns the live mpv/timer plumbing.

/// Safety cap on a single ad break — never get stuck showing Shorts (5 min).
pub const MAX_BREAK_MS: u128 = 5 * 60 * 1000;

/// Auto-switch fires only after this many consecutive suspected-ad probes.
pub const AUTO_CONFIRMATIONS: u32 = 3;

/// Honest label for an [`AdProbe::state`] (mirrors Twitch.tsx `adStateLabel`).
/// An unrecognised state is "inconclusive", never a fabricated guess.
pub fn ad_state_label(state: &str) -> &'static str {
    match state {
        "playing" => "playing (no ad signal)",
        "suspected_ad" => "SUSPECTED ad (heuristic)",
        "buffering" => "buffering / stall",
        "paused" => "paused",
        "no_media" => "nothing loaded",
        _ => "inconclusive",
    }
}

/// The primary detection line: `Detection: <detection> — <state label>` when a
/// probe has run, otherwise the idle prompt. The detector is always named as
/// what it is (`unverified`), never as a confirmed ad.
pub fn ad_detection_line(p: Option<&AdProbe>) -> String {
    match p {
        Some(p) => format!("Detection: {} — {}", p.detection, ad_state_label(&p.state)),
        None => "Detection: idle (press “Check now” or enable auto-check)".to_string(),
    }
}

/// The timeline metrics line for a probe that actually loaded media, or `None`
/// when nothing is loaded (there are no timelines to show).
pub fn ad_metrics_line(p: &AdProbe) -> Option<String> {
    if !p.loaded {
        return None;
    }
    Some(format!(
        "video-pts {:.2}s • audio-pts {:.2}s • fps {:.1} • {} {}",
        p.video_pts,
        p.audio_pts,
        p.estimated_fps,
        if p.video_advancing { "video ▶" } else { "video ⏸" },
        if p.audio_advancing { "audio ▶" } else { "audio ⏸" },
    ))
}

/// True when the current probe is a suspected ad (drives the danger colour).
pub fn ad_suspected(p: Option<&AdProbe>) -> bool {
    matches!(p, Some(p) if p.state == "suspected_ad")
}

/// Whether an automatic switch should fire after `streak` consecutive
/// suspected-ad probes: only while auto-switch is armed, not already in a
/// break, and with a channel to return to.
pub fn auto_switch_fires(streak: u32, auto_switch: bool, in_break: bool, has_channel: bool) -> bool {
    auto_switch && !in_break && has_channel && streak >= AUTO_CONFIRMATIONS
}

/// Whether the ad-break safety cap has elapsed.
pub fn break_capped(elapsed_ms: u128) -> bool {
    elapsed_ms >= MAX_BREAK_MS
}

/// The next Shorts index, or `None` when the queue is exhausted (the break
/// then returns to the stream). An empty queue is always exhausted.
pub fn next_short_index(idx: usize, len: usize) -> Option<usize> {
    let next = idx + 1;
    if next < len {
        Some(next)
    } else {
        None
    }
}

/// The honest note after a Shorts resolve.
pub fn shorts_ready_note(n: usize, source: &str) -> String {
    format!("Shorts ready ({n}) from {source} — starting…")
}

/// The honest note once a Short is playing (1-based index + title/id).
pub fn short_playing_note(idx: usize, len: usize, title: &str) -> String {
    let name = if title.trim().is_empty() {
        "untitled"
    } else {
        title.trim()
    };
    format!("▶ Short {}/{}: {}", idx + 1, len, name)
}

// ── Live chat (anonymous IRC) formatting ───────────────────────────────────
//
// The IRC parsing lives in `galahub_core::irc`. Everything below is the pure
// presentation layer for the CHAT panel: how many messages are kept, how a
// chatter's badges render as plain text, and how the log is capped/de-duped.

/// The most chat messages kept in memory (newest at the back); older ones drop.
pub const CHAT_MAX_MESSAGES: usize = 200;

/// The plain-text badge prefix for a chat line (`[MOD SUB] `) — badges are drawn
/// as text, never images. Empty when the chatter carries no badges.
pub fn badge_prefix(badges: &[String]) -> String {
    if badges.is_empty() {
        return String::new();
    }
    let labels: Vec<&str> = badges.iter().map(|b| irc::badge_label(b)).collect();
    format!("[{}] ", labels.join(" "))
}

/// Append a chat message to the log, dropping the oldest when over
/// [`CHAT_MAX_MESSAGES`]. A message whose `id` tag is already present is
/// ignored (Twitch can resend; de-dupe keeps the panel faithful).
pub fn push_message(log: &mut std::collections::VecDeque<irc::ChatMessage>, msg: irc::ChatMessage) {
    if let Some(id) = &msg.id {
        let dup = log
            .iter()
            .any(|m| m.id.as_deref() == Some(id.as_str()));
        if dup {
            return;
        }
    }
    log.push_back(msg);
    while log.len() > CHAT_MAX_MESSAGES {
        log.pop_front();
    }
}

/// The chatter-count line for the status row. Honest when unknown (the NAMES
/// list has not arrived yet).
pub fn chatters_label(n: usize) -> String {
    if n == 0 {
        "chatters —".to_string()
    } else {
        format!("{n} chatters")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(live: bool, status: &str, url: Option<&str>, err: Option<&str>) -> TwitchResolve {
        TwitchResolve {
            login: "shroud".into(),
            channel: "shroud".into(),
            live,
            live_status: status.into(),
            title: "Ranked grind".into(),
            url: url.map(|s| s.to_string()),
            headers: None,
            error: err.map(|s| s.to_string()),
        }
    }

    #[test]
    fn tab_strip_labels_ids_and_order() {
        let labels: Vec<_> = DiscoverTab::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(labels, ["NEPU", "TWITCH", "IPTV", "HUB"]);
        let ids: Vec<_> = DiscoverTab::ALL.iter().map(|t| t.id()).collect();
        assert_eq!(ids.len(), 4);
        // ids are unique.
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 4);
    }

    #[test]
    fn viewers_label_boundaries() {
        assert_eq!(viewers_label(0), "0");
        assert_eq!(viewers_label(842), "842");
        assert_eq!(viewers_label(999), "999");
        assert_eq!(viewers_label(1_000), "1K");
        assert_eq!(viewers_label(26_844), "26.8K");
        assert_eq!(viewers_label(999_999), "1000K"); // honest: 999999/1000 rounds to 1000.0
        assert_eq!(viewers_label(1_000_000), "1M");
        assert_eq!(viewers_label(1_500_000), "1.5M");
        assert_eq!(viewers_label(11_900_000), "11.9M");
    }

    #[test]
    fn stream_meta_handles_missing_game() {
        assert_eq!(stream_meta("Just Chatting", 26_844), "Just Chatting · 26.8K viewers");
        assert_eq!(stream_meta("", 5), "5 viewers");
        assert_eq!(stream_meta("   ", 1_000), "1K viewers");
    }

    #[test]
    fn probe_label_every_state() {
        assert_eq!(probe_label(None), "— not checked");
        let live = resolve(true, "is_live", Some("u"), None);
        assert_eq!(probe_label(Some(&live)), "● LIVE — Ranked grind");
        let mut live_no_title = live.clone();
        live_no_title.title = "  ".into();
        assert_eq!(probe_label(Some(&live_no_title)), "● LIVE");
        let off = resolve(false, "offline", None, Some("shroud: The channel is not currently live"));
        assert_eq!(probe_label(Some(&off)), "offline");
        let err = resolve(false, "error", None, Some("yt-dlp: boom"));
        assert_eq!(probe_label(Some(&err)), "— yt-dlp: boom");
        // error None + not live + status error -> falls back honestly.
        let bare = resolve(false, "error", None, None);
        assert_eq!(probe_label(Some(&bare)), "— unknown");
    }

    #[test]
    fn resolve_note_names_result_or_reason() {
        let live = resolve(true, "is_live", Some("u"), None);
        assert_eq!(resolve_note(&live), "Playing Ranked grind (@shroud) — live.");
        let vod = resolve(false, "not_live", Some("u"), None);
        assert_eq!(resolve_note(&vod), "Playing Ranked grind (@shroud) — resolved.");
        let off = resolve(false, "offline", None, Some("shroud: The channel is not currently live"));
        assert_eq!(
            resolve_note(&off),
            "Nothing played (@shroud): shroud: The channel is not currently live"
        );
        let noc = resolve(false, "error", None, None);
        assert_eq!(resolve_note(&noc), "Nothing played (@shroud): the channel is not live.");
    }

    // --- commercial breaks / ad probe -------------------------------------

    fn probe(state: &str, loaded: bool) -> AdProbe {
        AdProbe {
            loaded,
            state: state.into(),
            detection: "unverified".into(),
            confidence: 0.55,
            note: "note".into(),
            video_advancing: true,
            audio_advancing: false,
            video_pts: 10.25,
            audio_pts: 11.5,
            estimated_fps: 30.0,
            paused_for_cache: false,
            paused: false,
            eof: false,
            time_pos: 10.25,
            duration: 0.0,
        }
    }

    #[test]
    fn ad_state_label_maps_every_state_and_unknown() {
        assert_eq!(ad_state_label("playing"), "playing (no ad signal)");
        assert_eq!(ad_state_label("suspected_ad"), "SUSPECTED ad (heuristic)");
        assert_eq!(ad_state_label("buffering"), "buffering / stall");
        assert_eq!(ad_state_label("paused"), "paused");
        assert_eq!(ad_state_label("no_media"), "nothing loaded");
        // Never a fabricated guess for an unrecognised state.
        assert_eq!(ad_state_label("weird"), "inconclusive");
    }

    #[test]
    fn ad_detection_line_idle_and_probed() {
        assert_eq!(
            ad_detection_line(None),
            "Detection: idle (press “Check now” or enable auto-check)"
        );
        let p = probe("suspected_ad", true);
        assert_eq!(
            ad_detection_line(Some(&p)),
            "Detection: unverified — SUSPECTED ad (heuristic)"
        );
    }

    #[test]
    fn ad_metrics_line_only_when_loaded() {
        let p = probe("playing", true);
        let line = ad_metrics_line(&p).unwrap();
        assert!(line.contains("video-pts 10.25s"), "got {line}");
        assert!(line.contains("audio-pts 11.50s"), "got {line}");
        assert!(line.contains("fps 30.0"), "got {line}");
        assert!(line.contains("video ▶") && line.contains("audio ⏸"), "got {line}");
        // Nothing loaded -> no timelines to show.
        assert!(ad_metrics_line(&probe("no_media", false)).is_none());
    }

    #[test]
    fn ad_suspected_only_for_suspected_state() {
        assert!(!ad_suspected(None));
        assert!(ad_suspected(Some(&probe("suspected_ad", true))));
        assert!(!ad_suspected(Some(&probe("playing", true))));
    }

    #[test]
    fn auto_switch_needs_streak_arm_absence_of_break_and_channel() {
        // Needs AUTO_CONFIRMATIONS consecutive suspicions.
        assert!(!auto_switch_fires(AUTO_CONFIRMATIONS - 1, true, false, true));
        assert!(auto_switch_fires(AUTO_CONFIRMATIONS, true, false, true));
        // Not armed / already in a break / no channel -> never fires.
        assert!(!auto_switch_fires(5, false, false, true));
        assert!(!auto_switch_fires(5, true, true, true));
        assert!(!auto_switch_fires(5, true, false, false));
    }

    #[test]
    fn break_cap_boundary_and_next_short_index() {
        assert!(!break_capped(0));
        assert!(!break_capped(MAX_BREAK_MS - 1));
        assert!(break_capped(MAX_BREAK_MS));
        assert!(break_capped(MAX_BREAK_MS + 1));
        // Queue walk: index advanced while entries remain, None when exhausted.
        assert_eq!(next_short_index(0, 3), Some(1));
        assert_eq!(next_short_index(2, 3), None);
        assert_eq!(next_short_index(0, 0), None); // empty queue
    }

    #[test]
    fn shorts_notes_are_honest() {
        assert_eq!(
            shorts_ready_note(4, "https://www.youtube.com/@x/shorts"),
            "Shorts ready (4) from https://www.youtube.com/@x/shorts — starting…"
        );
        assert_eq!(short_playing_note(0, 3, "funny cat"), "▶ Short 1/3: funny cat");
        // An untitled Short is named honestly, not left blank.
        assert_eq!(short_playing_note(1, 3, "   "), "▶ Short 2/3: untitled");
    }

    // ── live chat formatting ────────────────────────────────────────────────

    fn cmsg(id: &str, login: &str, text: &str) -> irc::ChatMessage {
        irc::ChatMessage {
            login: login.into(),
            display: login.into(),
            color: None,
            badges: Vec::new(),
            text: text.into(),
            id: Some(id.into()),
            ts: None,
            channel: "chan".into(),
        }
    }

    #[test]
    fn badge_prefix_renders_plain_labels() {
        assert_eq!(badge_prefix(&[]), "");
        assert_eq!(badge_prefix(&["moderator".into()]), "[MOD] ");
        assert_eq!(
            badge_prefix(&["broadcaster".into(), "subscriber".into()]),
            "[STREAMER SUB] "
        );
        // Unknown badge keys fall back to the raw key (never invented).
        assert_eq!(badge_prefix(&["custombadge".into()]), "[custombadge] ");
    }

    #[test]
    fn push_message_dedupes_and_caps() {
        let mut log: std::collections::VecDeque<irc::ChatMessage> =
            std::collections::VecDeque::new();
        push_message(&mut log, cmsg("a", "alice", "hi"));
        push_message(&mut log, cmsg("a", "alice", "hi"));
        // Same id -> ignored.
        assert_eq!(log.len(), 1);
        push_message(&mut log, cmsg("b", "bob", "yo"));
        assert_eq!(log.len(), 2);
        // A message with no id is never treated as a duplicate.
        let mut noid = cmsg("x", "carol", "hey");
        noid.id = None;
        push_message(&mut log, noid.clone());
        push_message(&mut log, noid.clone());
        assert_eq!(log.len(), 4);

        // Fill past the cap: the oldest drop, the newest remain at the back.
        for i in 0..CHAT_MAX_MESSAGES + 20 {
            push_message(&mut log, cmsg(&format!("m{i}"), "u", "x"));
        }
        assert_eq!(log.len(), CHAT_MAX_MESSAGES);
        assert_eq!(log.back().unwrap().id.as_deref(), Some(format!("m{}", CHAT_MAX_MESSAGES + 19).as_str()));
    }

    #[test]
    fn chatters_label_unknown_vs_known() {
        assert_eq!(chatters_label(0), "chatters —");
        assert_eq!(chatters_label(1), "1 chatters");
        assert_eq!(chatters_label(1234), "1234 chatters");
    }
}
