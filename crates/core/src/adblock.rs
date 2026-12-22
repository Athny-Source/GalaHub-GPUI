//! Ad/tracker URL guard (subset of `E:/MediaHub/src-tauri/src/adblock.rs`).
//!
//! Only the pure Rust half is ported so far: the [`BLOCKLIST`], the mpv-side
//! [`MPV_AD_MARKERS`] and [`ad_url_marker`] / [`is_ad_url`], used by source
//! resolvers (cinejoy, movy) before a manifest URL is ever handed to mpv.
//! The WebView2 in-page blocker (`blocker_js`, `adblock_stats`, `adbblock`
//! request interception) belongs to the wry webview host (SRC1/M4) and is NOT
//! ported yet.

/// Host / URL substrings treated as ad or tracker infrastructure. Matched as a
/// case-insensitive substring against a request URL. Kept deliberately to
/// *specific* domains (never bare words like `ad`) so legitimate page traffic
/// is never dropped.
#[allow(dead_code)]
pub const BLOCKLIST: &[&str] = &[
    // Google ad + analytics stack
    "googlesyndication.com",
    "googletagservices.com",
    "googletagmanager.com",
    "google-analytics.com",
    "googleads",
    "adservice.google",
    "pagead",
    "2mdn.net",
    "doubleclick.net",
    "pubads",
    "imasdk",
    // Ad exchanges / networks
    "adnxs.com",
    "amazon-adsystem.com",
    "taboola",
    "outbrain",
    "criteo",
    "rubiconproject.com",
    "pubmatic.com",
    "openx.net",
    "casalemedia.com",
    "indexexchange.com",
    "sharethrough.com",
    "smartadserver.com",
    "yieldmo.com",
    "3lift.com",
    "teads.tv",
    "spotxchange.com",
    "adzerk.net",
    "adsrvr.org",
    "bidswitch.net",
    "adsafeprotected.com",
    "moatads.com",
    "adtrafficquality.google",
    // Trackers / pixels / fingerprinting
    "facebook.net",
    "connect.facebook.net",
    "scorecardresearch.com",
    "quantserve.com",
    "googletagmanager",
];

/// Markers that must never appear in a URL handed to mpv (VAST / IMA / ad
/// server endpoints). See [`ad_url_marker`].
pub const MPV_AD_MARKERS: &[&str] = &["imasdk", "pubads", "doubleclick", "vast", "googleads"];

/// True if `hay` contains `needle` delimited by non-alphanumeric boundaries.
/// Used for short markers like `vast` so `devastating` is not a false positive.
fn contains_token(hay: &str, needle: &str) -> bool {
    let b = hay.as_bytes();
    let mut start = 0usize;
    while start + needle.len() <= b.len() {
        match hay[start..].find(needle) {
            Some(rel) => {
                let i = start + rel;
                let end = i + needle.len();
                let before_ok = i == 0 || !b[i - 1].is_ascii_alphanumeric();
                let after_ok = end >= b.len() || !b[end].is_ascii_alphanumeric();
                if before_ok && after_ok {
                    return true;
                }
                start = i + 1;
            }
            None => break,
        }
    }
    false
}

/// Return the matched ad marker if `url` is an ad / tracking URL mpv must never
/// be handed, else `None`. `vast` is matched on token boundaries; the rest are
/// plain substrings.
pub fn ad_url_marker(url: &str) -> Option<&'static str> {
    let u = url.to_ascii_lowercase();
    for m in MPV_AD_MARKERS {
        let hit = if *m == "vast" {
            contains_token(&u, m)
        } else {
            u.contains(m)
        };
        if hit {
            return Some(m);
        }
    }
    None
}

/// Convenience boolean wrapper around [`ad_url_marker`].
#[allow(dead_code)]
pub fn is_ad_url(url: &str) -> bool {
    ad_url_marker(url).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_drop_ad_urls() {
        assert!(is_ad_url("https://pubads.g.doubleclick.net/gampad/ads?x=1"));
        assert!(is_ad_url("https://imasdk.googleapis.com/js/sdkloader/ima3.js"));
        assert!(is_ad_url("https://example.com/vast.xml"));
        assert!(is_ad_url("https://www.googleadservices.com/pagead/conversion.js"));
        // legit CDN manifest must pass
        assert!(!is_ad_url("https://maho-cdn.example/hls/abc/index.m3u8?relay=1"));
        // token boundary: 'vast' inside a word is not a hit
        assert!(!is_ad_url("https://example.com/devastating/stream.m3u8"));
    }

    #[test]
    fn blocklist_has_the_documented_domains() {
        assert!(BLOCKLIST.contains(&"googlesyndication.com"));
        assert!(BLOCKLIST.contains(&"doubleclick.net"));
        assert!(!BLOCKLIST.contains(&"ad"));
    }
}
