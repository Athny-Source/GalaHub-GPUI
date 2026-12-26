//! Pure UI state + formatting for the Discover page's tab strip (NEPU ·
//! TWITCH · IPTV · HUB) and the TWITCH tab body.
//!
//! Nothing here touches the network, hub.db, or GPUI — it is the pure half of
//! the Discover tab work so it can be unit-tested without a window. The
//! [`DiscoverTab`] enum is the value [`crate::shell::AppView`] stores in
//! `discover_tab` so other workers can plug IPTV/HUB panels into the same
//! strip.

use galahub_core::twitch::TwitchResolve;

/// The four tabs the Discover (Movies) page hosts, in strip order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiscoverTab {
    /// The existing NEPU catalog (unchanged behaviour).
    Nepu,
    /// The Twitch directory + favourites (this task).
    Twitch,
    /// IPTV — filled in by another worker (honest placeholder for now).
    Iptv,
    /// The Hub tab (Stats/Releases upstream) — another worker.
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

    /// The honest placeholder copy for a tab whose panel is not implemented in
    /// this build (`None` for the two real tabs). Kept here so every surface
    /// says the same thing — never a fake panel.
    pub fn placeholder(self) -> Option<&'static str> {
        match self {
            DiscoverTab::Nepu | DiscoverTab::Twitch => None,
            DiscoverTab::Iptv => Some("IPTV — not ported to the GPUI build yet."),
            DiscoverTab::Hub => Some("HUB — not ported yet."),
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
    fn placeholder_only_for_unported_tabs() {
        assert!(DiscoverTab::Nepu.placeholder().is_none());
        assert!(DiscoverTab::Twitch.placeholder().is_none());
        assert!(DiscoverTab::Iptv.placeholder().unwrap().contains("IPTV"));
        assert!(DiscoverTab::Hub.placeholder().unwrap().contains("HUB"));
        // The placeholder copy says "not ported" honestly.
        assert!(DiscoverTab::Iptv.placeholder().unwrap().contains("not ported"));
        assert!(DiscoverTab::Hub.placeholder().unwrap().contains("not ported"));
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
}
