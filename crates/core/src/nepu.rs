//! NEPU source plugin (nepu.us) — last-resort resolver, Tauri-free port of
//! `E:/MediaHub/src-tauri/src/nepu.rs`.
//!
//! NEPU sits behind a Cloudflare *managed challenge*. Plain HTTP clients
//! (curl/reqwest) always get `403 Cf-Mitigated: challenge`; only a real browser
//! passes and holds the `cf_clearance` cookie. So the resolver drives an
//! embedded browser engine (WebView2 in the Tauri app; a wry webview in the
//! GPUI shell later) as the transport:
//!
//!   1. Navigate the hidden resolver page to the NEPU detail page.
//!   2. Inject [`INIT_JS`] (a state machine + browse/resolve/search/stop entry
//!      points). The page's own player issues the `/ajax/hls` request, which the
//!      injected XHR hook captures.
//!   3. Poll `__nepuPoll()` until the flow reports `done`; the captured
//!      manifest text + absolute URL + referer come back as JSON.
//!   4. Hand the manifest to mpv as a temp `.m3u8` (or to yt-dlp as a `data:`
//!      URL) with a browser UA + `Referer: <origin>/`. The CDN *segments* are
//!      not Cloudflare-challenged.
//!
//! This module ports the PURE and HTTP halves plus a small trait seam
//! ([`ResolverHost`], mirroring `movy.rs`'s `LaneFetcher`) so the wry host
//! implements page navigation + JS eval later. Everything browser/WebView
//! specific (spawning the window, platform mute via WebView2 COM, `emit`
//! challenge events, the window-surfacing for an interactive Turnstile) is the
//! host's job and is NOT ported here — see the notes at the bottom of each
//! section.
//!
//! Domain failover, the server-side filter/search URL builders, the listing
//! card / series parsers (via the injected JS), the stable manifest-filename
//! rule, and the resolve/browse state machines are pure or HTTP and live here.

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::adblock::ad_url_marker;
use crate::writes::{self, WriteGate};

/// Honest refusal returned by the ungated NEPU settings-store door.
pub const WRITE_GATE_MSG: &str =
    "nepu settings writes require the write gate (use SqliteSettingsStore::open_gated)";

/// A realistic desktop Chrome UA — matches the WebView2 fingerprint and is the
/// `User-Agent` we send to the CDN via mpv/yt-dlp.
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// The resolver webview label (used by the Tauri host; kept for parity).
pub const RESOLVER_LABEL: &str = "nepu-resolver";

/// Default NEPU base URL (the historical primary).
pub const DEFAULT_DOMAIN: &str = "https://nepu.us";
/// Ordered list of known NEPU base URLs. The user override (if any) is always
/// tried first, then the last-known-good base, then this list.
pub const KNOWN_DOMAINS: &[&str] = &["https://nepu.us", "https://vr-m.net"];

// Settings keys (reference names) persisted in hub.db `settings`.
const KEY_OVERRIDE: &str = "nepu_domain_override";
const KEY_EFFECTIVE: &str = "nepu_base_url";
const KEY_PROBE: &str = "nepu_domain_probe";
/// Cached probe results older than this are refreshed on the next browse.
pub const PROBE_TTL_SECS: u64 = 6 * 3600;
/// Per-domain liveness probe timeout.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// CSS selector the resolve/browse JS uses to enumerate stream-source buttons.
/// Matching is ALWAYS by iterating the node list and comparing the `data-embed`
/// attribute directly — NEVER by concatenating the id into a selector (an id
/// containing `"`/`]` would throw a DOMException). See the audit test.
pub const EMBED_SELECTOR: &str = ".btn-service[data-embed], [data-embed]";
/// The play-button selector used to drive the page's own player.
pub const PLAY_BUTTON_SELECTOR: &str = ".embed-play .play-btn[data-embed]";

// ---------------------------------------------------------------------------
// Serializable payloads (frontend contract)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuStream {
    pub stream_id: String,
    pub label: String,
}

/// One episode within a season on a NEPU series page.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuEpisode {
    #[serde(default)]
    pub season: u32,
    #[serde(default)]
    pub episode: u32,
    #[serde(default)]
    pub title: String,
    /// Absolute URL of the episode's own page (resolves like a movie detail).
    #[serde(default)]
    pub href: String,
    /// The episode's `.btn-service[data-embed]` stream id, when the series page
    /// exposes one (usually empty — the id lives on the episode's own page).
    #[serde(default)]
    pub stream_id: String,
}

/// One season on a NEPU series page (label + its episodes).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuSeason {
    #[serde(default)]
    pub number: u32,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub episodes: Vec<NepuEpisode>,
}

/// One poster card from a listing page (grid item).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuItem {
    pub href: String,
    pub title: String,
    #[serde(default)]
    pub year: String,
    #[serde(default)]
    pub poster_url: String,
    #[serde(default)]
    pub rating: String,
    #[serde(default)]
    pub quality: String,
}

/// A sidebar category (label + NEPU URL).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuCategory {
    pub label: String,
    pub url: String,
}

/// Result of browsing a listing/detail page.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuPage {
    pub url: String,
    pub title: String,
    /// "listing" | "detail" | "series" | "unknown"
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub items: Vec<NepuItem>,
    #[serde(default)]
    pub streams: Vec<NepuStream>,
    #[serde(default)]
    pub seasons: Vec<NepuSeason>,
    #[serde(default)]
    pub plot: String,
    #[serde(default)]
    pub poster_url: String,
    #[serde(default)]
    pub year: String,
    /// Absolute URL of the next listing page, if any.
    #[serde(default)]
    pub next_page: String,
    #[serde(default)]
    pub categories: Vec<NepuCategory>,
    /// Effective NEPU base URL (`scheme://host`) actually used — after domain
    /// failover. The UI shows this so "NEPU moved to X" is honest.
    #[serde(default)]
    pub base_url: String,
    /// Set (to the previous/configured base URL) when failover served the page
    /// from a domain other than the configured one. Empty on the happy path.
    #[serde(default)]
    pub moved_from: String,
}

/// The canonical NEPU sidebar categories (matching nepu.us's own nav).
pub fn default_categories() -> Vec<NepuCategory> {
    let cat = |label: &str, url: &str| NepuCategory {
        label: label.to_string(),
        url: url.to_string(),
    };
    vec![
        cat("Movies", "https://nepu.us/movies"),
        cat(
            "4K",
            "https://nepu.us/movies?filter=%7B%22category%22%3A%2231%22%2C%22sorting%22%3A%22newest%22%7D",
        ),
        cat(
            "3D",
            "https://nepu.us/movies?filter=%7B%22category%22%3A%2232%22%2C%22sorting%22%3A%22newest%22%7D",
        ),
        cat(
            "Cartoons",
            "https://nepu.us/movies?filter=%7B%22category%22%3A%223%22%2C%22sorting%22%3A%22newest%22%7D",
        ),
        cat("Shows", "https://nepu.us/shows"),
        cat("Anime", "https://nepu.us/anime"),
    ]
}

/// Result of resolving a stream to a playable manifest.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NepuResolved {
    pub m3u8_url: String,
    pub manifest: String,
    pub referer: String,
    pub stream_id: String,
}

// ---------------------------------------------------------------------------
// Injected page script (pure JS strings)
// ---------------------------------------------------------------------------

/// Initialization script, run on every document load in the resolver page (so
/// it survives the Cloudflare challenge's post-clearance navigation). Defines
/// the `__nepu` state machine and the browse/resolve/search/stop entry points.
///
/// Ported verbatim from the reference. The Rust side drives it with the eval
/// helpers below ([`ready_js`], [`browse_js`], [`resolve_js`], [`poll_js`],
/// [`stop_js`]).
pub const INIT_JS: &str = r##"
(function () {
  window.__nepu = { state: 'idle', out: null, err: null };
  window.__nepuPoll = function () {
    return { state: window.__nepu.state, out: window.__nepu.out, err: window.__nepu.err };
  };
  // Detect a Cloudflare block page: a managed CHALLENGE ("Just a moment…") OR an
  // Error 1015 rate-limit ("You are being rate limited"). Error 1015 has a
  // normal-looking title, so title alone is not enough — scan the body too. The
  // resolver checks this at EVERY wait point so a block is never mistaken for a
  // loaded page (which would extract 0 streams and look like "no streams").
  window.__nepuBlockInfo = function () {
    try {
      var t = (document.title || '');
      var body = (document.body && (document.body.innerText || document.body.textContent)) || '';
      var hl = body.slice(0, 6000).toLowerCase();
      var tl = t.toLowerCase();
      var ratelimit = /1015|being rate limited|rate limited|rate-limiting|too many requests|error 1015/.test(tl)
        || /error 1015|you are being rate limited|being rate limited|too many requests/.test(hl);
      var challenge = /just a moment|attention required|checking your browser|verify you are human|performing security verification/.test(tl)
        || /just a moment|checking your browser before accessing|enable javascript and cookies to continue|cf-challenge|challenge-platform|cf-browser-verification|verify you are human|performing security verification/.test(hl);
      if (ratelimit) return { blocked: true, kind: 'ratelimit', title: t };
      if (challenge) return { blocked: true, kind: 'challenge', title: t };
      return { blocked: false, kind: '', title: t };
    } catch (e) { return { blocked: false, kind: '', title: '', err: String(e) }; }
  };
  window.__nepuReady = function () {
    try {
      var b = window.__nepuBlockInfo();
      var ready = (!b.blocked) && !!document.body && document.readyState !== 'loading';
      return { ready: ready, blocked: !!b.blocked, kind: b.kind || '', title: b.title || '', href: location.href };
    } catch (e) { return { ready: false, blocked: false, kind: '', title: '', href: '', err: String(e) }; }
  };
  // Shared card parser: extracts structured poster-card items from NEPU listing
  // DOM (or a DOMParser document). NEPU card shape:
  //   div.list-movie > a.list-media[href]  (+ div.media-cover style background-image = poster)
  //                  > div.list-caption > a.list-title (title) + div.list-year (year)
  //   div.list-media-attr > div.quality + div.imdb > span (rating)
  window.__nepuCards = function (root, base) {
    var items = []; var seen = {};
    root = root || document;
    base = base || location.origin;
    function txt(el) { return el ? (el.textContent || '').trim().replace(/\s+/g, ' ') : ''; }
    function toAbs(h) { try { return new URL(h, base).href; } catch (e) { return ''; } }
    var cards = root.querySelectorAll('div.list-movie');
    for (var i = 0; i < cards.length; i++) {
      var card = cards[i];
      var a = card.querySelector('a.list-media[href]') || card.querySelector('a.list-title[href]') || card.querySelector('a[href]');
      if (!a) continue;
      var href = toAbs(a.getAttribute('href'));
      if (!href || seen[href]) continue;
      // Real content only — drop nav/auth/genre anchors.
      if (!/\/(movie|show|shows|serie|series|anime|film)\//.test(href)) continue;
      seen[href] = 1;
      // Title. NEPU listings differ: /movies puts the title in `.list-title`,
      // while /shows has NO `.list-title` at all — the title is the anchor
      // inside `.list-caption`, and the FIRST `a.list-media` on the card is the
      // COVER link whose text is just the quality + rating ("Full HD 8.447").
      // Falling straight through to `txt(a)` therefore produced
      // "Full HD 8.447" as the title on the Shows listing. Prefer the caption
      // anchor, then the caption block, and only then the bare anchor.
      var title = txt(card.querySelector('.list-title'))
        || txt(card.querySelector('.list-caption a'))
        || txt(card.querySelector('.list-caption'))
        || txt(a);
      var year = txt(card.querySelector('.list-year'));
      var rating = txt(card.querySelector('.imdb span'));
      var quality = txt(card.querySelector('.quality'));
      var poster = '';
      var cover = card.querySelector('.media-cover') || card.querySelector('.media');
      if (cover) {
        var st = cover.getAttribute('style') || '';
        var mm = st.match(/url\(["']?([^"')]+)["']?\)/);
        if (mm) poster = toAbs(mm[1]);
        if (!poster) { var ds = cover.getAttribute('data-src'); if (ds) poster = toAbs(ds); }
      }
      items.push({ href: href, title: title, year: year, poster_url: poster, rating: rating, quality: quality });
    }
    return items;
  };
  // Series parser: NEPU series pages list seasons as tabs and episodes as
  // per-season panes:
  //   div.season-list > div.seasons > ul.nav > li > a.nav-link[href="#season-N"]
  //   div.episodes.tab-content > div.tab-pane[id="season-N"]
  //       > a[href="…/season/<S>/episode/<E>"] > div.episode ("Episode E") + div.name
  // NOTE: episode PAGES reuse the SAME .seasons/.episodes sidebar, so a page is
  // only a SERIES page when it has these AND no playable embed (.embed-play).
  window.__nepuSeasons = function (root, base) {
    root = root || document; base = base || location.origin;
    function txt(el) { return el ? (el.textContent || '').trim().replace(/\s+/g, ' ') : ''; }
    function toAbs(h) { try { return new URL(h, base).href; } catch (e) { return ''; } }
    function num(s, fallback) { var m = String(s).match(/(\d+)/); return m ? parseInt(m[1], 10) : fallback; }
    var wrap = root.querySelector('.episodes');
    if (!wrap) return [];
    var panes = wrap.querySelectorAll('.tab-pane');
    var paneById = {};
    for (var i = 0; i < panes.length; i++) { if (panes[i].id) paneById[panes[i].id] = panes[i]; }
    function parsePane(pane, sNum) {
      var eps = [];
      if (!pane) return eps;
      var anchors = pane.querySelectorAll('a[href]');
      for (var j = 0; j < anchors.length; j++) {
        var a = anchors[j];
        var href = toAbs(a.getAttribute('href'));
        if (!/\/season\/\d+\/episode\/\d+/.test(href)) continue;
        var epNum = num(txt(a.querySelector('.episode')), j + 1);
        var emb = a.getAttribute('data-embed') || '';
        if (!emb) { var inner = a.querySelector('[data-embed]'); if (inner) emb = inner.getAttribute('data-embed') || ''; }
        eps.push({ season: sNum, episode: epNum, title: txt(a.querySelector('.name')), href: href, stream_id: emb });
      }
      return eps;
    }
    var seasons = [];
    var tabs = root.querySelectorAll('.seasons .nav-link, .season-list .nav-link');
    if (tabs.length) {
      for (var t = 0; t < tabs.length; t++) {
        var tab = tabs[t];
        var label = txt(tab);
        var sNum = num(label, t + 1);
        var target = (tab.getAttribute('href') || '').replace(/^#/, '');
        var pane = target ? paneById[target] : null;
        if (!pane) pane = panes[t];
        seasons.push({ number: sNum, label: label || ('Season ' + sNum), episodes: parsePane(pane, sNum) });
      }
    } else {
      for (var q = 0; q < panes.length; q++) {
        var sNum2 = num(panes[q].id, q + 1);
        seasons.push({ number: sNum2, label: 'Season ' + sNum2, episodes: parsePane(panes[q], sNum2) });
      }
    }
    return seasons;
  };
  window.__nepuBrowse = function () {
    try {
      var bi = window.__nepuBlockInfo();
      var base = location.origin;
      var items = window.__nepuCards(document, base);
      var streams = []; var seenS = {};
      var btns = document.querySelectorAll('.btn-service[data-embed], [data-embed]');
      for (var i = 0; i < btns.length; i++) {
        var el = btns[i];
        var id = el.getAttribute('data-embed') || '';
        if (!id || seenS[id]) continue;
        seenS[id] = 1;
        var label = (el.textContent || '').trim().replace(/\s+/g, ' ')
          .replace(/^\s*Source:\s*/i, '').replace(/\s*Available:\s*/i, ' · ').trim();
        if (!label) label = 'Source ' + id;
        streams.push({ stream_id: String(id), label: label });
      }
      var hasPlay = !!document.querySelector('.embed-play') || streams.length > 0;
      var seasons = window.__nepuSeasons(document, base);
      var isSeries = !hasPlay && seasons.length > 0;
      var isDetail = hasPlay || !!document.querySelector('.video-attr');
      var kind = 'unknown', title = (document.title || ''), year = '', poster = '', plot = '';
      if (isDetail || isSeries) {
        kind = isSeries ? 'series' : 'detail';
        var h1 = document.querySelector('h1');
        title = ((h1 && h1.textContent) || document.title || '').trim().replace(/\s+/g, ' ');
        var ym = title.match(/\((\d{4})\)\s*$/);
        if (ym) { year = ym[1]; title = title.replace(/\s*\((\d{4})\)\s*$/, '').trim(); }
        var og = document.querySelector('meta[property="og:image"]');
        if (og) poster = og.getAttribute('content') || '';
        if (!poster) {
          var cov = document.querySelector('.media-cover');
          if (cov) { var s = cov.getAttribute('style') || ''; var m = s.match(/url\(["']?([^"')]+)["']?\)/); if (m) { try { poster = new URL(m[1], base).href; } catch (e) {} } }
        }
        var attrs = document.querySelectorAll('.video-attr');
        for (var k = 0; k < attrs.length; k++) {
          var lab = attrs[k].querySelector('.attr');
          if (lab && /overview/i.test((lab.textContent || '').trim())) {
            var tx = attrs[k].querySelector('.text');
            if (tx) plot = (tx.textContent || '').trim().replace(/\s+/g, ' ');
            break;
          }
        }
      } else if (items.length > 0) {
        kind = 'listing';
      }
      // Pagination: NEPU lists pages via .pagination a.page-link (…&page=N).
      var next = '';
      var nl = document.querySelectorAll('.pagination a.page-link, [class*=pagination] a');
      for (var n = 0; n < nl.length; n++) {
        if (/next/i.test(nl[n].textContent || '')) { try { next = new URL(nl[n].getAttribute('href'), location.href).href; } catch (e) {} break; }
      }
      return { ok: true, url: location.href, title: title, kind: kind, items: items, streams: streams, seasons: seasons, plot: plot, poster_url: poster, year: year, next_page: next, blocked: !!bi.blocked, block_kind: bi.kind || '' };
    } catch (e) { return { ok: false, error: String(e) }; }
  };
  window.__nepuResolve = function (streamId) {
    window.__nepu.state = 'pending'; window.__nepu.out = null; window.__nepu.err = null;
    // The whole synchronous setup runs inside a try/catch so ANY throw (e.g. a
    // DOMException from an unexpected element/shape) lands as state=error
    // instead of leaving the flow stuck on 'pending' until wait_flow times out.
    try { (function () {
      function done(o) { window.__nepu.state = 'done'; window.__nepu.out = JSON.stringify(o); }
      function fail(m) { window.__nepu.state = 'error'; window.__nepu.err = String(m); }
      var origin = location.origin;
      // The site's /ajax/hls relay only accepts a manifest request issued by
      // its own player (a bare embed fetch/XHR from injected JS is answered
      // with 400), so we drive the page's real player: select the source,
      // click play, and capture the manifest the player's own XHR receives.
      if (!window.__nepuHlsHook) {
        window.__nepuHlsHook = 1;
        var oo = XMLHttpRequest.prototype.open, os = XMLHttpRequest.prototype.send;
        XMLHttpRequest.prototype.open = function (m, u) { this.__m = m; this.__u = u; return oo.apply(this, arguments); };
        XMLHttpRequest.prototype.send = function (b) {
          var self = this;
          if (String(this.__u).indexOf('/ajax/hls') >= 0) {
            this.addEventListener('load', function () {
              var body = self.responseText || '';
              if (self.status === 200 && body.indexOf('#EXTM3U') !== -1) {
                window.__nepuHls = { url: String(self.__u), manifest: body };
              }
            });
          }
          return os.apply(this, arguments);
        };
      }
      // Match the source button by ITERATING elements and comparing the
      // attribute value directly — NEVER by building a CSS selector from the
      // id. An id containing `"` or `]` has no CSSSelector escaping and would
      // throw a DOMException synchronously here, aborting the flow before
      // state is set to done/error so wait_flow polls a forever-pending state
      // until OP_TIMEOUT. (streamId itself is a real JS arg, safely encoded by
      // serde_json::to_string in Rust, so this is a breakage bug, not injection.)
      var sel = null;
      var bs = document.querySelectorAll('.btn-service[data-embed], [data-embed]');
      for (var bi = 0; bi < bs.length; bi++) {
        if (bs[bi].getAttribute('data-embed') === String(streamId)) { sel = bs[bi]; break; }
      }
      if (sel) sel.click();
      var pb = document.querySelector('.embed-play .play-btn[data-embed]') || document.querySelector('.play-btn[data-embed]');
      if (pb) pb.click();
      var waited = 0;
      var iv = setInterval(function () {
        waited += 500;
        if (window.__nepuHls) {
          clearInterval(iv);
          var h = window.__nepuHls; window.__nepuHls = null;
          done({ m3u8_url: new URL(h.url, origin).href, manifest: h.manifest, referer: location.href, stream_id: streamId });
          return;
        }
        if (waited >= 35000) { clearInterval(iv); fail('no manifest captured from player within 35s'); }
      }, 500);
      window.__nepuResolveTimer = iv;
    })(); } catch (e) { window.__nepu.state = 'error'; window.__nepu.err = String(e); }
    return { started: true };
  };
  // ---- Structural silence for the hidden resolver webview ----------------
  // The resolver drives NEPU stream pages whose player AUTO-PLAYS while we
  // capture its HLS manifest. This window must NEVER make sound. Silence is
  // enforced in LAYERS, all applied BEFORE any play() can emit audio — while
  // playback itself is deliberately left running (the manifest only appears
  // once the page's own player actually starts, so we must not block it).
  (function () {
    function silence(el) {
      try {
        if (el.muted !== true) el.muted = true;
        if (el.volume !== 0) el.volume = 0;
        if (el.tagName === 'VIDEO') {
          // Cosmetic: no iOS-style inline quirk / PiP button; never blocks play.
          try { el.playsInline = true; } catch (e) {}
          try { el.disablePictureInPicture = true; } catch (e) {}
          try { el.setAttribute('playsinline', ''); el.setAttribute('disablepictureinpicture', ''); } catch (e) {}
        }
      } catch (e) {}
    }
    function silenceAll(root) {
      try {
        var vs = (root || document).querySelectorAll('video, audio');
        for (var i = 0; i < vs.length; i++) silence(vs[i]);
      } catch (e) {}
    }
    // Layer 1: force silence synchronously INSIDE play(), before it can emit a
    // single sample. Delegating to the original play() keeps playback working.
    try {
      var proto = window.HTMLMediaElement && HTMLMediaElement.prototype;
      if (proto && proto.play) {
        var origPlay = proto.play;
        proto.play = function () {
          silence(this);
          return origPlay.apply(this, arguments);
        };
      }
    } catch (e) {}
    // Layer 2: capture-phase listeners re-force silence on every media event
    // (before it reaches the page's own handlers, so nothing can un-mute us).
    (function () {
      var evs = ['play', 'playing', 'volumechange'];
      function force(ev) {
        var t = ev.target;
        if (t && t.tagName && (t.tagName === 'VIDEO' || t.tagName === 'AUDIO')) silence(t);
      }
      for (var e = 0; e < evs.length; e++) document.addEventListener(evs[e], force, true);
    })();
    // Layer 3: mute any media element the instant it is inserted into the DOM.
    try {
      var mo = new MutationObserver(function (muts) {
        for (var m = 0; m < muts.length; m++) {
          var added = muts[m].addedNodes;
          for (var a = 0; a < added.length; a++) {
            var n = added[a];
            if (!n || n.nodeType !== 1) continue;
            if (n.tagName === 'VIDEO' || n.tagName === 'AUDIO') silence(n);
            if (n.querySelectorAll) silenceAll(n);
          }
        }
      });
      mo.observe(document.documentElement || document, { childList: true, subtree: true });
    } catch (e) {}
    // Layer 4: immediate + DOMContentLoaded sweep, and the 1s backstop sweep
    // (covers anything the layers above could not observe).
    silenceAll(document);
    document.addEventListener('DOMContentLoaded', function () { silenceAll(document); }, true);
    // Keep a handle so the resolver can stop this perpetual 1s sweep once the
    // manifest is captured (see __nepuStop).
    window.__nepuSilenceTimer = setInterval(function () { silenceAll(document); }, 1000);
    // Called by Rust IMMEDIATELY after the HLS manifest is captured (or the
    // resolve flow failed). Tears the page's PLAYER down so the hidden webview
    // stops pulling the same HLS stream in the background for the rest of the
    // session, and clears the timers this script installed. Pausing/clearing
    // `src` does NOT affect the already-captured manifest TEXT (that was
    // returned to Rust as a string), so playback in mpv is unaffected.
    window.__nepuStop = function () {
      try { if (window.__nepuSilenceTimer) clearInterval(window.__nepuSilenceTimer); } catch (e) {}
      try { if (window.__nepuResolveTimer) clearInterval(window.__nepuResolveTimer); } catch (e) {}
      try {
        var vs = document.querySelectorAll('video, audio');
        for (var i = 0; i < vs.length; i++) {
          var m = vs[i];
          try { m.pause(); } catch (e) {}
          try { m.removeAttribute('src'); } catch (e) {}
          try { m.load(); } catch (e) {}
        }
      } catch (e) {}
    };
  })();
})();
"##;

/// The ready-probe eval string. `__nepuReady()` reports `{ready, blocked, kind,
/// title, href}` and the resolver polls it until the challenge clears.
pub fn ready_js() -> &'static str {
    "window.__nepuReady && window.__nepuReady()"
}

/// The browse eval string. `__nepuBrowse()` returns the parsing JSON contract
/// (`{ok, url, kind, items, streams, seasons, …, blocked, block_kind}`).
pub fn browse_js() -> &'static str {
    "window.__nepuBrowse && window.__nepuBrowse()"
}

/// The flow-poll eval string. `__nepuPoll()` reports the `__nepu` state machine
/// (`{state, out, err}`).
pub fn poll_js() -> &'static str {
    "window.__nepuPoll && window.__nepuPoll()"
}

/// The resolve-start eval string. `stream_id` is JSON-encoded (never string-
/// concatenated into a selector) so an id with quotes/`]` is safe. Mirrors
/// `serde_json::to_string` in the reference.
pub fn resolve_js(stream_id: &str) -> String {
    let sid = serde_json::to_string(stream_id).unwrap_or_else(|_| "\"\"".into());
    format!("window.__nepuResolve && window.__nepuResolve({sid})")
}

/// The teardown eval string. Called immediately after the manifest is captured
/// (or the flow failed) so the hidden page's own player stops streaming.
pub fn stop_js() -> &'static str {
    "try { if (window.__nepuStop) window.__nepuStop(); } catch (e) {}"
}

/// A JS string that reloads the resolver page — used to escape a cached
/// Cloudflare Error 1015 page during the ready wait.
pub fn reload_js() -> &'static str {
    "try { location.reload(); } catch (e) {}"
}

// ---------------------------------------------------------------------------
// Pure parse / URL helpers
// ---------------------------------------------------------------------------

/// True when a captured response body is an HLS manifest — the same
/// `indexOf('#EXTM3U')` gate the injected XHR hook uses before it stores a
/// capture. A body without the tag is never a manifest.
pub fn is_manifest_body(body: &str) -> bool {
    body.contains("#EXTM3U")
}

/// Resolve a captured (possibly relative) manifest URL against a page origin /
/// base. Absolute URLs pass through unchanged; a relative path is joined.
pub fn absolute_manifest_url(base: &str, url: &str) -> String {
    if let Ok(u) = reqwest::Url::parse(url) {
        return u.to_string();
    }
    reqwest::Url::parse(base)
        .and_then(|b| b.join(url))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| url.to_string())
}

/// Parse the `done` payload the injected `__nepuResolve` flow hands back as a
/// JSON string into a [`NepuResolved`]. Mirrors the reference's
/// `serde_json::from_str::<NepuResolved>(out)`.
pub fn parse_resolved(out_json: &str) -> Result<NepuResolved, String> {
    serde_json::from_str::<NepuResolved>(out_json)
        .map_err(|e| format!("parse resolved manifest: {e}"))
}

/// `scheme://host` of a URL (no trailing slash), for building a Referer root.
/// Falls back to the historical primary when the URL has no host.
pub fn origin_of(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if !host.is_empty() {
            return format!("{scheme}://{host}");
        }
    }
    DEFAULT_DOMAIN.to_string()
}

/// Lower-cased host of a URL (empty on failure).
pub fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default()
}

/// Normalize a user-supplied domain/URL to `scheme://host` (lower-cased host).
pub fn norm_domain(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let u = reqwest::Url::parse(&with_scheme).ok()?;
    let host = u.host_str()?.to_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(format!("{}://{}", u.scheme(), host))
}

/// Rewrite `url` to sit on `base` (scheme + host + port), keeping path/query.
pub fn rewrite_host(url: &str, base: &str) -> String {
    let nb = match reqwest::Url::parse(base) {
        Ok(u) => u,
        Err(_) => return url.to_string(),
    };
    match reqwest::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_scheme(nb.scheme());
            let _ = u.set_host(nb.host_str());
            let _ = u.set_port(nb.port());
            u.to_string()
        }
        Err(_) => {
            let path = if url.starts_with('/') {
                url.to_string()
            } else {
                format!("/{url}")
            };
            format!("{}{}", base.trim_end_matches('/'), path)
        }
    }
}

/// Build the canonical NEPU search URL: `GET {origin}/search/<url-encoded query>`.
///
/// NEPU's POST `/search` bridge is broken server-side (it returns the homepage
/// for every query), so we use the canonical GET path the site itself uses.
/// Any path on `base` is discarded (search always lives at the site root).
pub fn search_url(base: &str, query: &str) -> Result<String, String> {
    let mut u = reqwest::Url::parse(base).map_err(|e| format!("invalid base URL '{base}': {e}"))?;
    {
        let mut segs = u
            .path_segments_mut()
            .map_err(|_| "base URL cannot be a base (no path segments)".to_string())?;
        segs.clear();
        segs.push("search");
        segs.push(query);
    }
    u.set_query(None);
    Ok(u.to_string())
}

/// The `sorting` values NEPU's own filter bar offers (value, label). Note the
/// site maps *both* "Featured" and "Released" to value `released`.
pub const NEPU_SORTS: &[(&str, &str)] = &[
    ("newest", "Newest"),
    ("popular", "Popular"),
    ("released", "Featured"),
    ("released", "Released"),
    ("imdb", "Imdb"),
];

/// The `quality` values NEPU's filter bar offers (its `quality` dropdown).
pub const NEPU_QUALITIES: &[&str] = &["CAM", "SD", "HD", "Ultra HD"];

/// Category ids used by NEPU's nav for the Anime/Cartoons sub-sections.
pub const CAT_CARTOONS: &str = "3";
pub const CAT_ANIME_SUB_SERIES: &str = "33";
pub const CAT_ANIME_SUB_MOVIES: &str = "35";
pub const CAT_ANIME_DUB_MOVIES: &str = "36";
pub const CAT_ANIME_DUB_SERIES: &str = "37";

/// Build a NEPU listing URL carrying a server-side `filter` query.
///
/// `base` is the section listing URL (`https://nepu.us/movies`, `/shows`,
/// `/anime`, …); any existing query on it is replaced. Empty `category`/
/// `quality` are omitted from the JSON object. If every field is empty we emit
/// the site's empty-array form (`?filter=[]`).
pub fn filter_url(
    base: &str,
    category: &str,
    sorting: &str,
    quality: &str,
) -> Result<String, String> {
    let mut u = reqwest::Url::parse(base).map_err(|e| format!("invalid base URL '{base}': {e}"))?;
    u.set_query(None);
    let mut m = serde_json::Map::new();
    let mut add = |k: &str, v: &str| {
        let t = v.trim();
        if !t.is_empty() {
            m.insert(k.to_string(), Value::String(t.to_string()));
        }
    };
    add("category", category);
    add("sorting", sorting);
    add("quality", quality);
    let json = if m.is_empty() {
        "[]".to_string()
    } else {
        Value::Object(m).to_string()
    };
    u.query_pairs_mut().append_pair("filter", &json);
    Ok(u.to_string())
}

/// Map the resolver's `__nepuBrowse`/`__nepuSearch` JSON into a [`NepuPage`].
/// Tolerant: missing keys default; `categories` is always the canonical list.
pub fn page_from_value(v: &Value, fallback_url: &str) -> NepuPage {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let url = {
        let u = s("url");
        if u.is_empty() {
            fallback_url.to_string()
        } else {
            u
        }
    };
    NepuPage {
        url,
        title: s("title"),
        kind: s("kind"),
        items: v
            .get("items")
            .cloned()
            .map(|x| serde_json::from_value::<Vec<NepuItem>>(x).unwrap_or_default())
            .unwrap_or_default(),
        streams: v
            .get("streams")
            .cloned()
            .map(|x| serde_json::from_value::<Vec<NepuStream>>(x).unwrap_or_default())
            .unwrap_or_default(),
        seasons: v
            .get("seasons")
            .cloned()
            .map(|x| serde_json::from_value::<Vec<NepuSeason>>(x).unwrap_or_default())
            .unwrap_or_default(),
        plot: s("plot"),
        poster_url: s("poster_url"),
        year: s("year"),
        next_page: s("next_page"),
        categories: default_categories(),
        base_url: String::new(),
        moved_from: String::new(),
    }
}

// ---------------------------------------------------------------------------
// Playback helpers (what URL to hand mpv / yt-dlp; referer/header rules)
// ---------------------------------------------------------------------------

/// The manifest filename rule: STABLE per sanitized stream id so a repeat play
/// overwrites the same file (the reference removed an embedded `now_ms()` that
/// accumulated a new file per play). Non-`[A-Za-z0-9_-]` chars are dropped and
/// the id is capped at 48 chars; an empty result becomes `stream`.
pub fn manifest_filename(stream_id: &str) -> String {
    let safe: String = stream_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    format!(
        "nepu-{}.m3u8",
        if safe.is_empty() { "stream" } else { &safe }
    )
}

/// The shared temp dir for NEPU manifests (`%TEMP%/media-hub-nepu`).
pub fn nepu_temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("media-hub-nepu")
}

/// Manifests older than this (by mtime) are reclaimed on the next write.
pub const MANIFEST_TTL_SECS: u64 = 12 * 3600;

/// Best-effort sweep of stale `.m3u8` files in a dir. Never fails the caller.
pub fn sweep_manifests(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let path = ent.path();
        let is_m3u8 = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("m3u8"))
            .unwrap_or(false);
        if !is_m3u8 {
            continue;
        }
        let too_old = ent
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|age| age.as_secs() > MANIFEST_TTL_SECS)
            .unwrap_or(false);
        if too_old {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Persist the manifest text to a temp `.m3u8` mpv can load as a local
/// playlist, using the STABLE per-id filename (see [`manifest_filename`]).
/// Writes into `dir`; sweeps stale manifests first. `nepu_download` passes the
/// manifest inline as a `data:` URL instead (never this file).
pub fn write_manifest(
    dir: &std::path::Path,
    stream_id: &str,
    manifest: &str,
) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create nepu temp dir: {e}"))?;
    sweep_manifests(dir);
    let path = dir.join(manifest_filename(stream_id));
    std::fs::write(&path, manifest.as_bytes()).map_err(|e| format!("write manifest: {e}"))?;
    Ok(path)
}

/// Value for mpv's `http-header-fields` when playing a NEPU manifest: the CDN
/// Referer (`<origin>/`) plus the browser UA.
pub fn mpv_header_fields(referer_origin: &str) -> String {
    let referer = format!("{}/", referer_origin.trim_end_matches('/'));
    format!("Referer: {referer},User-Agent: {UA}")
}

/// The `data:` URL yt-dlp's HLS downloader is handed (NEPU's own manifest URL
/// is Cloudflare-guarded even after the clearance cookie, so the *text* is
/// passed inline). `data:application/vnd.apple.mpegurl;base64,<b64>`.
pub fn manifest_data_url(manifest: &str) -> String {
    format!(
        "data:application/vnd.apple.mpegurl;base64,{}",
        b64_encode(manifest.as_bytes())
    )
}

/// Minimal standard-alphabet base64 (no new dependency).
pub fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Challenge / block classification (pure)
// ---------------------------------------------------------------------------

/// Detect a Cloudflare interstitial from the page title.
pub fn is_challenge_title(t: &str) -> bool {
    let t = t.to_lowercase();
    t.contains("just a moment")
        || t.contains("attention required")
        || t.contains("checking your browser")
        || t.contains("verify you are human")
        || t.contains("performing security verification")
}

/// Detect Cloudflare **Error 1015** (rate limiting) from the page title. Its
/// title is normal-looking, so it must be classified separately from a managed
/// challenge — otherwise `wait_ready` treats the 1015 page as "ready".
pub fn is_ratelimit_title(t: &str) -> bool {
    let t = t.to_lowercase();
    t.contains("1015")
        || t.contains("rate limited")
        || t.contains("rate-limiting")
        || t.contains("too many requests")
}

/// Error-marker prefix for a Cloudflare block page: `cloudflare-ratelimit`
/// (Error 1015) or `cloudflare-challenge`.
pub fn block_marker(kind: &str) -> &'static str {
    if kind == "ratelimit" {
        "cloudflare-ratelimit"
    } else {
        "cloudflare-challenge"
    }
}

/// Honest error for a browse that landed on a Cloudflare block page instead of
/// content (never a false "no streams found").
pub fn block_page_error(kind: &str) -> String {
    let what = if kind == "ratelimit" {
        "rate-limit (Error 1015)"
    } else {
        "challenge"
    };
    format!(
        "{}: NEPU served a Cloudflare {} page instead of content",
        block_marker(kind),
        what
    )
}

/// Within-wait retry backoff for a Cloudflare block: 3s, 6s, 12s, 24s, then
/// capped at 30s.
pub fn retry_backoff_secs(n: u32) -> u64 {
    let step = n.saturating_sub(1).min(4);
    (3u64 << step).min(30)
}

/// Genuine transport failures — the domain itself is unreachable (DNS /
/// connection / TLS). ONLY these mark a domain dead (with backoff). A Cloudflare
/// challenge or a timeout is NOT a transport failure.
pub fn is_transport_error(e: &str) -> bool {
    let s = e.to_lowercase();
    const MARKERS: &[&str] = &[
        "dns",
        "name not resolved",
        "name_or_service_not_known",
        "not resolve",
        "connection refused",
        "connection reset",
        "connection closed",
        "connection timed out",
        "inaccessible",
        "err_connection",
        "err_name",
        "err_internet",
        "err_address",
        "can't be reached",
        "can't reach this page",
    ];
    MARKERS.iter().any(|m| s.contains(m))
}

/// A Cloudflare challenge / page-not-ready failure — the domain is ALIVE, just
/// gated. Must not count as "domain down".
pub fn is_challenge_error(e: &str) -> bool {
    let s = e.to_lowercase();
    s.contains("challenge")
        || s.contains("cloudflare")
        || s.contains("just a moment")
        || s.contains("not ready")
}

/// Unix epoch seconds (probe-cache timestamps).
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Resolver host seam (the wry webview implements this later)
// ---------------------------------------------------------------------------

/// Everything the resolve/browse state machines need from the browser host:
/// navigate the hidden resolver page, and eval JS in it. The Tauri app
/// implements this over `WebviewWindow`; the GPUI shell over a wry webview;
/// tests over a scripted fake.
pub trait ResolverHost {
    /// Navigate the resolver page to `url` (a no-op when already there, so a
    /// re-resolve never reloads onto the Cloudflare challenge).
    fn navigate(&mut self, url: &str) -> Result<(), String>;
    /// Evaluate `js` in the page and return its JSON-serialized result.
    fn eval(&mut self, js: &str, timeout: Duration) -> Result<String, String>;
}

/// Wall-clock knobs for the resolve/browse flows. Tests shrink these so the
/// state machines run without real sleeps.
#[derive(Debug, Clone)]
pub struct Timeouts {
    /// How long to wait for the Cloudflare challenge to clear + page to load.
    pub ready: Duration,
    /// How long a resolve flow (prefix -> embed -> hls) may take.
    pub op: Duration,
    /// Sleep between polls.
    pub poll: Duration,
    /// Per-eval timeout.
    pub eval: Duration,
}

/// Default poll cadence for the readiness/flow waits (see [`Timeouts::poll`]).
/// The wait loop's real cost is the page's own load/clearance latency, so a
/// shorter cadence only removes dead time between the page becoming ready and
/// the next probe — each poll is one cheap `Runtime.evaluate`, so this does not
/// add page load. 150 ms keeps the Cloudflare-clearance and HLS-capture waits
/// tight. Tests set `poll` to `ZERO`, so they are unaffected.
pub const DEFAULT_POLL_MS: u64 = 150;

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            ready: Duration::from_secs(90),
            op: Duration::from_secs(45),
            poll: Duration::from_millis(DEFAULT_POLL_MS),
            eval: Duration::from_secs(10),
        }
    }
}

/// Hard cap on poll iterations so a zeroed `poll` can never spin unbounded.
const MAX_POLLS: u32 = 20_000;

/// Poll `__nepuReady()` until the Cloudflare challenge has cleared and the
/// document is loaded, or `to.ready` elapses.
///
/// A block is treated as NOT ready: a challenge keeps waiting; a 1015 forces a
/// `location.reload()` with exponential backoff (the host skips navigation when
/// the URL matches, so without a reload it stays stuck). On a clean load this
/// returns `Ok(())`; on timeout it returns an error carrying the
/// `cloudflare-ratelimit`/`cloudflare-challenge` marker.
///
/// NOT ported here: the reference *surfaces* the resolver window after
/// `CHALLENGE_SURFACE_AFTER` for an interactive Turnstile, and emits
/// `nepu-challenge` events. Both are host/UI concerns.
pub fn wait_ready(host: &mut dyn ResolverHost, to: &Timeouts) -> Result<(), String> {
    let start = Instant::now();
    let mut last = String::new();
    let mut last_kind = String::new();
    let mut reloads = 0u32;
    // Give the challenge script a moment to solve itself before re-rolling.
    let mut next_reload = Instant::now() + Duration::from_secs(3);
    let mut polls = 0u32;
    while start.elapsed() < to.ready && polls < MAX_POLLS {
        polls += 1;
        match host.eval(ready_js(), to.eval) {
            Ok(s) => {
                if let Ok(v) = serde_json::from_str::<Value>(&s) {
                    let ready = v.get("ready").and_then(|b| b.as_bool()).unwrap_or(false);
                    let blocked = v.get("blocked").and_then(|b| b.as_bool()).unwrap_or(false);
                    let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
                    let title = v.get("title").and_then(|t| t.as_str()).unwrap_or("");
                    if ready {
                        return Ok(());
                    }
                    let kind = if blocked {
                        kind
                    } else if is_ratelimit_title(title) {
                        "ratelimit"
                    } else if is_challenge_title(title) {
                        "challenge"
                    } else {
                        ""
                    };
                    if !kind.is_empty() {
                        last_kind = kind.to_string();
                        // Re-roll BOTH a Cloudflare challenge and a 1015 rate
                        // limit with `location.reload()` + backoff (3s → 30s):
                        // a fresh navigation often hands out a solvable page,
                        // while sitting on a stuck challenge for the whole 90 s
                        // budget just hangs the UI.
                        let now = Instant::now();
                        if now >= next_reload {
                            let _ = host.eval(reload_js(), to.eval);
                            reloads = reloads.saturating_add(1);
                            next_reload = now + Duration::from_secs(retry_backoff_secs(reloads));
                        }
                    }
                }
            }
            Err(e) => last = e,
        }
        if !to.poll.is_zero() {
            std::thread::sleep(to.poll);
        }
    }
    let what = if last_kind.is_empty() {
        "challenge"
    } else {
        &last_kind
    };
    Err(format!(
        "{}: page not ready after {}s — Cloudflare {} not cleared{}",
        block_marker(&last_kind),
        to.ready.as_secs(),
        what,
        if last.is_empty() {
            String::new()
        } else {
            format!(" ({last})")
        }
    ))
}

/// Poll `__nepuPoll()` until the in-flight async flow reports done/error.
pub fn wait_flow(host: &mut dyn ResolverHost, to: &Timeouts) -> Result<Value, String> {
    let start = Instant::now();
    let mut polls = 0u32;
    while start.elapsed() < to.op && polls < MAX_POLLS {
        polls += 1;
        if !to.poll.is_zero() {
            std::thread::sleep(to.poll);
        }
        let raw = match host.eval(poll_js(), to.eval) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let v: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => continue,
        };
        match v.get("state").and_then(|s| s.as_str()) {
            Some("done") => return Ok(v),
            Some("error") => {
                return Err(v
                    .get("err")
                    .and_then(|s| s.as_str())
                    .unwrap_or("nepu flow error")
                    .to_string())
            }
            _ => {}
        }
    }
    Err("nepu flow timed out".into())
}

/// Resolve a stream id to a fresh, playable manifest. Navigates the host to the
/// page, waits for readiness, starts `__nepuResolve`, waits for the captured
/// flow, tears the player down (success OR failure), parses the result and
/// refuses an ad/tracking manifest URL.
pub fn resolve_with(
    host: &mut dyn ResolverHost,
    stream_id: &str,
    page_url: &str,
    to: &Timeouts,
) -> Result<NepuResolved, String> {
    host.navigate(page_url)?;
    wait_ready(host, to)?;

    let _ = host.eval(&resolve_js(stream_id), to.eval);
    let polled = match wait_flow(host, to) {
        Ok(v) => v,
        Err(e) => {
            let _ = host.eval(stop_js(), to.eval);
            return Err(e);
        }
    };
    let _ = host.eval(stop_js(), to.eval);

    let out = polled
        .get("out")
        .and_then(|s| s.as_str())
        .ok_or("resolve produced no output")?;
    let r = parse_resolved(out)?;
    if let Some(m) = ad_url_marker(&r.m3u8_url) {
        return Err(format!(
            "refusing ad/tracking manifest URL (matched '{m}'): {}",
            r.m3u8_url
        ));
    }
    Ok(r)
}

/// Browse a NEPU listing/detail page. Navigates, waits for readiness, then
/// polls `__nepuBrowse()` until content appears (~10s) so a just-navigated page
/// does not extract an empty grid. A Cloudflare block page is surfaced as a
/// transient error (never a false empty page).
pub fn browse_with(
    host: &mut dyn ResolverHost,
    url: &str,
    to: &Timeouts,
) -> Result<NepuPage, String> {
    host.navigate(url)?;
    wait_ready(host, to)?;
    let result = browse_value_at(host, to)?;
    Ok(page_from_value(&result, url))
}

/// Search the NEPU catalog via the canonical `GET /search/<query>` page. A
/// query with no matches yields an empty `items` list (honest "0 results").
pub fn search_with(
    host: &mut dyn ResolverHost,
    query: &str,
    base_url: &str,
    to: &Timeouts,
) -> Result<NepuPage, String> {
    let url = search_url(base_url, query)?;
    let mut page = browse_with(host, &url, to)?;
    page.kind = "listing".to_string();
    if page.title.is_empty() {
        page.title = format!("Search: {query}");
    }
    Ok(page)
}

/// Browse a section with a server-side filter: assemble the `?filter=<json>`
/// URL and browse it so pagination keeps carrying the filter.
pub fn filter_with(
    host: &mut dyn ResolverHost,
    base_url: &str,
    category: &str,
    sorting: &str,
    quality: &str,
    to: &Timeouts,
) -> Result<NepuPage, String> {
    let url = filter_url(base_url, category, sorting, quality)?;
    browse_with(host, &url, to)
}

// ---------------------------------------------------------------------------
// Bounded episode-stream cache (per-episode `.btn-service` stream id)
// ---------------------------------------------------------------------------

/// Upper bound on [`EpisodeCache`] entries. Each episode is stored under two
/// keys, so ~128 episodes before the cap. On overflow the map is cleared
/// wholesale — a re-play then re-resolves (one browse), which is cheap.
pub const EPISODE_CACHE_MAX: usize = 256;

/// Bounded per-episode cache of `(stream_id, canonical_url)`, keyed by page URL.
#[derive(Debug, Default)]
pub struct EpisodeCache {
    map: HashMap<String, (String, String)>,
}

impl EpisodeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a cached episode stream id + canonical URL by the (possibly
    /// non-canonical) episode URL the frontend holds.
    pub fn get(&self, url: &str) -> Option<(String, String)> {
        self.map.get(url).cloned()
    }

    /// Cache an episode's resolved stream id under both the requested and the
    /// canonical URL so either key hits on a repeat play. Bounded: cleared when
    /// it exceeds [`EPISODE_CACHE_MAX`].
    pub fn put(&mut self, url: &str, stream_id: &str, canon: &str) {
        if self.map.len() > EPISODE_CACHE_MAX {
            self.map.clear();
        }
        let entry = (stream_id.to_string(), canon.to_string());
        self.map.insert(url.to_string(), entry.clone());
        self.map.insert(canon.to_string(), entry);
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Domain failover
// ---------------------------------------------------------------------------
//
// NEPU's front domain gets taken down and re-hosts on a new alias periodically
// (vr-m.net is a common mirror). We keep an ordered list of known base URLs,
// let the user pin an override, probe liveness lazily, cache the results (with
// a timestamp) in a `settings`-like store so they survive restarts, and
// transparently rewrite the base URL to the first LIVE domain.
//
// Liveness rule: Cloudflare answers scrapers with `403 Cf-Mitigated` — any HTTP
// status (403/503/…) proves the DOMAIN resolves and is alive. Only a transport
// error (DNS / refused / timeout) means dead.

/// A persistence seam for the domain settings + probe cache. The Tauri app
/// wires this to hub.db `settings`; [`SqliteSettingsStore`] is provided, and
/// [`MemoryStore`] for tests.
pub trait SettingsStore {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&mut self, key: &str, value: &str) -> Result<(), String>;
}

/// In-memory [`SettingsStore`] (tests / ephemeral use).
#[derive(Debug, Default, Clone)]
pub struct MemoryStore {
    map: HashMap<String, String>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SettingsStore for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self.map.get(key).cloned())
    }
    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.map.insert(key.to_string(), value.to_string());
        Ok(())
    }
}

/// A hub.db `settings`-table-backed store (`key TEXT PRIMARY KEY, value TEXT`).
///
/// Writes go through the `writes` single door: [`SqliteSettingsStore::open_gated`]
/// checks [`writes::WriteGate`], takes the once-per-session `hub.db.bak-<ts>`
/// backup and sets a busy timeout before the schema/rows are written. The
/// in-memory and caller-supplied-connection constructors touch no hub.db file,
/// so they carry no gate. The ungated `open` refuses.
pub struct SqliteSettingsStore {
    conn: Connection,
    gate: WriteGate,
    db: Option<PathBuf>,
    backed_up: bool,
}

impl SqliteSettingsStore {
    /// Open a hub.db and ensure the `settings` schema exists.
    ///
    /// **Ungated — writes nothing.** Creating the schema is a write, so this
    /// refuses; use [`SqliteSettingsStore::open_gated`].
    pub fn open(_path: &std::path::Path) -> Result<Self, String> {
        Err(WRITE_GATE_MSG.to_string())
    }

    /// Gated constructor: check the write gate, open hub.db, set a 5 s busy
    /// timeout, take the once-per-session backup, then create the schema.
    pub fn open_gated(path: &std::path::Path, gate: &WriteGate) -> Result<Self, String> {
        if !gate.is_allowed() {
            return Err(WRITE_GATE_MSG.to_string());
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let _ = conn.busy_timeout(Duration::from_secs(5));
        writes::backup_db(path, writes::now_unix())
            .map_err(|e| format!("nepu backup: {e}"))?;
        Self::from_connection_gated(conn, Some(path.to_path_buf()))
    }

    /// An in-memory store (tests). No hub.db file is touched, so no gate or
    /// backup applies.
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open memory db: {e}"))?;
        Self::from_connection_gated(conn, None)
    }

    /// Wrap an existing connection the caller already obtained through the gate
    /// (e.g. a gated write session). Ensures the `settings` schema; the backing
    /// file, when there is one, is recorded so a later write can back it up.
    pub fn from_connection(conn: Connection) -> Result<Self, String> {
        let db = conn.path().filter(|p| !p.is_empty()).map(PathBuf::from);
        Self::from_connection_gated(conn, db)
    }

    fn from_connection_gated(conn: Connection, db: Option<PathBuf>) -> Result<Self, String> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .map_err(|e| format!("init nepu settings schema: {e}"))?;
        Ok(Self { conn, gate: WriteGate::Allowed, db, backed_up: true })
    }
}

impl SettingsStore for SqliteSettingsStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                rusqlite::params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("get_setting {key}: {e}"))
    }
    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        if !self.gate.is_allowed() {
            return Err(WRITE_GATE_MSG.to_string());
        }
        if !self.backed_up {
            if let Some(db) = &self.db {
                writes::backup_db(db, writes::now_unix())
                    .map_err(|e| format!("nepu backup: {e}"))?;
            }
            self.backed_up = true;
        }
        self.conn
            .execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![key, value],
            )
            .map_err(|e| format!("set_setting {key}: {e}"))?;
        Ok(())
    }
}

/// Cached domain-probe results (the reference `ProbeCache`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ProbeCache {
    pub ts: u64,
    pub results: BTreeMap<String, bool>,
    /// Per-domain retry-after (unix secs): a failed domain is skipped only until
    /// this time, then retried. A failed probe NEVER permanently poisons a domain.
    #[serde(default)]
    pub retry_after: BTreeMap<String, u64>,
    /// Per-domain consecutive failure count (drives the exponential backoff).
    #[serde(default)]
    pub fails: BTreeMap<String, u32>,
}

/// Exponential backoff for a domain that keeps failing: 30s, 60s, 120s, 240s,
/// 480s, capped at 10 min. After the window elapses the domain is retried.
pub fn backoff_secs(fails: u32) -> u64 {
    let step = fails.saturating_sub(1).min(5);
    (30u64 << step).min(600)
}

/// Is `base` inside an active failure-backoff window right now?
pub fn in_backoff(c: &ProbeCache, base: &str, now: u64) -> bool {
    c.retry_after.get(base).map(|&t| now < t).unwrap_or(false)
}

/// One candidate domain and its last probe result.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct DomainProbe {
    pub domain: String,
    pub alive: bool,
}

/// Snapshot of NEPU's domain state for the Settings UI.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct DomainStatus {
    /// Last-known-good base URL actually in use.
    pub base_url: String,
    /// The domain the app currently targets (override, else last-good).
    pub configured: String,
    /// Raw stored override ("" when none is pinned).
    pub override_domain: String,
    /// Every candidate domain with its last probe result.
    pub known: Vec<DomainProbe>,
    /// Unix seconds of the last probe sweep.
    pub probe_ts: u64,
}

/// Plain-HTTP liveness probe. Cloudflare answers non-browser clients with
/// `403 Cf-Mitigated: challenge`; ANY HTTP response (403/503/… included) proves
/// the DOMAIN resolves and is reachable, so only a transport error counts as
/// dead here. `.send()` is `Ok` for every HTTP status and errs only on a
/// transport failure.
pub fn probe_http(base: &str) -> bool {
    let url = format!("{}/", base.trim_end_matches('/'));
    let client = match reqwest::blocking::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .user_agent(UA)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    client.get(&url).send().is_ok()
}

/// Owns the domain config + probe cache over a [`SettingsStore`].
pub struct DomainManager<S: SettingsStore> {
    store: S,
    cache: ProbeCache,
    cache_loaded: bool,
}

impl<S: SettingsStore> DomainManager<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            cache: ProbeCache::default(),
            cache_loaded: false,
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    fn get_setting(&self, key: &str) -> Option<String> {
        self.store.get(key).ok().flatten()
    }

    /// The user's pinned override domain, if any.
    pub fn stored_override(&self) -> Option<String> {
        self.get_setting(KEY_OVERRIDE)
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| norm_domain(&s))
    }

    /// The last-known-good base URL (defaults to `DEFAULT_DOMAIN`).
    pub fn effective_base(&self) -> String {
        self.get_setting(KEY_EFFECTIVE)
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| norm_domain(&s))
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_string())
    }

    /// The domain the app currently *thinks* it should use.
    pub fn configured_domain(&self) -> String {
        self.stored_override().unwrap_or_else(|| self.effective_base())
    }

    /// Ordered candidate list: user override first, then last-known-good, then
    /// the known-domains list (deduped, case-insensitive). Bounded by
    /// construction (the candidate set is small and fixed).
    pub fn candidate_domains(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        let push = |v: &mut Vec<String>, d: String| {
            if !v.iter().any(|x| x.eq_ignore_ascii_case(&d)) {
                v.push(d);
            }
        };
        if let Some(o) = self.stored_override() {
            push(&mut v, o);
        }
        push(&mut v, self.effective_base());
        for d in KNOWN_DOMAINS {
            push(&mut v, (*d).to_string());
        }
        v
    }

    fn load_cache(&mut self) {
        if self.cache_loaded {
            return;
        }
        self.cache = self
            .get_setting(KEY_PROBE)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        self.cache_loaded = true;
    }

    /// Load the cached probe results, refreshing them (lazily) when stale,
    /// missing a candidate, or when `refresh` is set. `probe` is the per-domain
    /// liveness check (the real app passes [`probe_http`]; tests pass a fake).
    pub fn probe_candidates(&mut self, probe: &dyn Fn(&str) -> bool, refresh: bool) -> ProbeCache {
        self.load_cache();
        let now = now_secs();
        let cands = self.candidate_domains();
        let stale = now.saturating_sub(self.cache.ts) > PROBE_TTL_SECS;
        let missing = cands.iter().any(|d| !self.cache.results.contains_key(d));
        if refresh || stale || missing || self.cache.results.is_empty() {
            for d in &cands {
                let alive = probe(d);
                self.cache.results.insert(d.clone(), alive);
                if alive {
                    self.cache.fails.remove(d);
                    self.cache.retry_after.remove(d);
                }
            }
            self.cache.ts = now;
            let json = serde_json::to_string(&self.cache).ok();
            if let Some(j) = json {
                let _ = self.store.set(KEY_PROBE, &j);
            }
        }
        self.cache.clone()
    }

    /// Record a genuine transport failure for `base` with exponential backoff.
    pub fn mark_failed(&mut self, base: &str) {
        self.load_cache();
        let f = self.cache.fails.get(base).copied().unwrap_or(0).saturating_add(1);
        self.cache.fails.insert(base.to_string(), f);
        self.cache.results.insert(base.to_string(), false);
        self.cache
            .retry_after
            .insert(base.to_string(), now_secs() + backoff_secs(f));
        self.cache.ts = now_secs();
        if let Ok(j) = serde_json::to_string(&self.cache) {
            let _ = self.store.set(KEY_PROBE, &j);
        }
    }

    /// Clear any failure backoff for `base` after a successful request.
    pub fn clear_failed(&mut self, base: &str) {
        self.load_cache();
        self.cache.fails.remove(base);
        self.cache.retry_after.remove(base);
        self.cache.results.insert(base.to_string(), true);
        self.cache.ts = now_secs();
        if let Ok(j) = serde_json::to_string(&self.cache) {
            let _ = self.store.set(KEY_PROBE, &j);
        }
    }

    fn persist_effective(&mut self, base: &str) {
        let _ = self.store.set(KEY_EFFECTIVE, base);
    }

    /// Snapshot for the Settings UI.
    pub fn build_status(&mut self, probe: &dyn Fn(&str) -> bool, refresh: bool) -> DomainStatus {
        let cache = self.probe_candidates(probe, refresh);
        let known = self
            .candidate_domains()
            .iter()
            .map(|d| DomainProbe {
                domain: d.clone(),
                alive: cache.results.get(d).copied().unwrap_or(false),
            })
            .collect();
        DomainStatus {
            base_url: self.effective_base(),
            configured: self.configured_domain(),
            override_domain: self.get_setting(KEY_OVERRIDE).unwrap_or_default(),
            known,
            probe_ts: cache.ts,
        }
    }

    /// Pin (or clear, with an empty string) the user's domain override. The
    /// override is tried first in the failover list. Returns the refreshed
    /// status.
    pub fn set_domain(
        &mut self,
        domain: &str,
        probe: &dyn Fn(&str) -> bool,
    ) -> Result<DomainStatus, String> {
        let d = domain.trim().to_string();
        if d.is_empty() {
            let _ = self.store.set(KEY_OVERRIDE, "");
        } else {
            let n = norm_domain(&d).ok_or_else(|| format!("invalid domain: {d}"))?;
            let _ = self.store.set(KEY_OVERRIDE, &n);
            // Treat it as the current base too so it is tried first.
            self.persist_effective(&n);
        }
        Ok(self.build_status(probe, true))
    }

    /// Run `op` against the candidate domains in order. A domain that failed is
    /// skipped only while inside its backoff window (never permanently); if
    /// skipping would leave nothing to try we attempt every candidate anyway.
    ///
    /// On a genuine transport failure the domain is marked failed (with
    /// backoff); on a Cloudflare-challenge / page-not-ready failure the domain
    /// is left alone and we still fall through to the next mirror. Returns the
    /// op result plus the base URL that served it.
    pub fn with_failover<T>(
        &mut self,
        probe: &dyn Fn(&str) -> bool,
        url: &str,
        op: &mut dyn FnMut(&str) -> Result<T, String>,
    ) -> Result<(T, String), String> {
        let cache = self.probe_candidates(probe, false);
        let cands = self.candidate_domains();
        let now = now_secs();
        let mut order: Vec<String> = cands
            .iter()
            .filter(|d| !in_backoff(&cache, d, now))
            .cloned()
            .collect();
        if order.is_empty() {
            order = cands.clone();
        }
        let mut last_err = String::new();
        let mut any_failed = false;
        let mut all_unreachable = true;
        for cand in &order {
            let u2 = rewrite_host(url, cand);
            match op(&u2) {
                Ok(v) => {
                    self.clear_failed(cand);
                    self.persist_effective(cand);
                    return Ok((v, cand.clone()));
                }
                Err(e) => {
                    any_failed = true;
                    if is_transport_error(&e) {
                        self.mark_failed(cand);
                    }
                    if is_challenge_error(&e) {
                        all_unreachable = false;
                    }
                    last_err = e;
                }
            }
        }
        if any_failed && all_unreachable {
            return Err(format!(
                "all known NEPU domains appear to be down ({}) — supply a new domain to continue",
                cands.join(", ")
            ));
        }
        if last_err.is_empty() {
            last_err = format!(
                "NEPU request failed on every candidate domain ({})",
                cands.join(", ")
            );
        }
        Err(last_err)
    }
}

/// Stamp the served base onto a page and record `moved_from` when it differs
/// from the configured domain. (The reference additionally emits a
/// `nepu-domain-moved` event — a Tauri/UI concern, not ported here.)
pub fn finalize_page(
    mut page: NepuPage,
    served: &str,
    configured: &str,
) -> NepuPage {
    page.base_url = served.to_string();
    if !configured.eq_ignore_ascii_case(served) {
        page.moved_from = configured.to_string();
    }
    page
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- JS string builders / selector contract (fixtures from the source) --

    #[test]
    fn init_js_keeps_the_entry_point_markers() {
        // Guard against accidental truncation of the page script the host injects.
        for needle in [
            "window.__nepuPoll",
            "window.__nepuReady",
            "window.__nepuBlockInfo",
            "window.__nepuBrowse",
            "window.__nepuResolve",
            "window.__nepuSeasons",
            "window.__nepuStop",
        ] {
            assert!(INIT_JS.contains(needle), "INIT_JS missing {needle}");
        }
    }

    #[test]
    fn resolve_matches_by_iteration_not_selector_concat() {
        // #3: the resolve flow must match the source button by iterating
        // elements, never by concatenating the (unescaped) id into a selector.
        assert!(
            !INIT_JS.contains("data-embed=\"' + streamId"),
            "INIT_JS must not build a CSS selector from streamId"
        );
        assert!(
            INIT_JS.contains("getAttribute('data-embed') === String(streamId)"),
            "INIT_JS must match the data-embed button by attribute iteration"
        );
        // The selector constant is the one the JS hardcodes.
        assert!(INIT_JS.contains(EMBED_SELECTOR));
    }

    #[test]
    fn resolve_setup_is_wrapped_in_try_catch() {
        assert!(INIT_JS.contains("try { (function () {"));
        assert!(INIT_JS.contains("window.__nepu.state = 'error'; window.__nepu.err = String(e);"));
    }

    #[test]
    fn resolver_exposes_teardown_that_stops_playback() {
        assert!(INIT_JS.contains("window.__nepuStop = function ()"));
        assert!(INIT_JS.contains("clearInterval(window.__nepuSilenceTimer)"));
        assert!(INIT_JS.contains("m.pause()"));
    }

    #[test]
    fn hls_hook_gates_on_the_extm3u_magic_the_rust_parser_shares() {
        // The JS capture gate and the Rust `is_manifest_body` must agree.
        assert!(INIT_JS.contains("body.indexOf('#EXTM3U') !== -1"));
        assert!(INIT_JS.contains("/ajax/hls"));
        assert!(is_manifest_body("#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert!(!is_manifest_body("<html>400</html>"));
    }

    #[test]
    fn eval_helpers_are_formatted_as_expected() {
        assert!(ready_js().contains("__nepuReady"));
        assert!(browse_js().contains("__nepuBrowse"));
        assert!(poll_js().contains("__nepuPoll"));
        assert!(stop_js().contains("__nepuStop"));
        assert!(reload_js().contains("location.reload"));
    }

    #[test]
    fn default_timeouts_poll_fast_but_never_zero() {
        // The live poll cadence is intentionally short (the wait's real cost is
        // the page's own latency), but must never be zero in production — a zero
        // poll is a test-only setting.
        let to = Timeouts::default();
        assert_eq!(to.poll, Duration::from_millis(DEFAULT_POLL_MS));
        assert!(!to.poll.is_zero());
        assert!(
            (100..=250).contains(&DEFAULT_POLL_MS),
            "default poll {DEFAULT_POLL_MS}ms should be a tight-but-safe cadence"
        );
        assert_eq!(to.ready, Duration::from_secs(90));
        assert_eq!(to.eval, Duration::from_secs(10));
    }

    #[test]
    fn resolve_js_json_encodes_the_stream_id() {
        // A hostile id is JSON-encoded, never concatenated into a selector.
        let js = resolve_js("11\"] evil");
        assert!(js.starts_with("window.__nepuResolve && window.__nepuResolve("));
        assert!(js.contains(r#""11\"] evil""#), "got {js}");
        // Plain ids are JSON-encoded too (`serde_json::to_string`), like the ref.
        assert!(resolve_js("963").contains("__nepuResolve(\"963\")"));
    }

    // ---- capture -> playable manifest parsing -------------------------------

    #[test]
    fn absolute_manifest_url_resolves_relative_against_origin() {
        assert_eq!(
            absolute_manifest_url("https://nepu.us", "/ajax/hls?relay=1"),
            "https://nepu.us/ajax/hls?relay=1"
        );
        // An already-absolute URL is unchanged.
        assert_eq!(
            absolute_manifest_url("https://nepu.us", "https://cdn.example/x/y.m3u8"),
            "https://cdn.example/x/y.m3u8"
        );
    }

    #[test]
    fn parse_resolved_reads_the_captured_flow_payload() {
        // A fixture derived from the exact JSON shape `__nepuResolve` emits:
        // `{m3u8_url, manifest, referer, stream_id}`.
        let out = r##"{"m3u8_url":"https://nepu.us/ajax/hls?relay=1&id=963","manifest":"#EXTM3U\n#EXT-X-VERSION:3\n","referer":"https://nepu.us/movie/spider-verse","stream_id":"963"}"##;
        let r = parse_resolved(out).unwrap();
        assert_eq!(r.stream_id, "963");
        assert!(r.m3u8_url.contains("/ajax/hls"));
        assert!(is_manifest_body(&r.manifest));
        assert_eq!(origin_of(&r.referer), "https://nepu.us");
        assert!(parse_resolved("not json").is_err());
    }

    #[test]
    fn origin_of_and_host_of_strip_paths_and_lowercase_hosts() {
        assert_eq!(origin_of("https://nepu.us/movie/x?y=1"), "https://nepu.us");
        assert_eq!(origin_of("garbage"), DEFAULT_DOMAIN);
        assert_eq!(host_of("https://VR-M.NET/movies"), "vr-m.net");
        assert_eq!(host_of("not a url"), "");
    }

    // ---- playback helpers ---------------------------------------------------

    #[test]
    fn manifest_filename_is_stable_and_sanitized() {
        assert_eq!(manifest_filename("abc-123"), "nepu-abc-123.m3u8");
        // Hostile / long ids are sanitized + capped; empty -> "stream".
        assert_eq!(manifest_filename("a/b\\c..d"), "nepu-abcd.m3u8");
        assert_eq!(manifest_filename(""), "nepu-stream.m3u8");
        let long = manifest_filename(&"x".repeat(80));
        assert_eq!(long, format!("nepu-{}.m3u8", "x".repeat(48)));
    }

    #[test]
    fn write_manifest_reuses_the_stable_filename_and_overwrites() {
        let dir = std::env::temp_dir().join(format!("galahub-nepu-test-{}", std::process::id()));
        let a = write_manifest(&dir, "abc-123", "#EXTM3U\n#a\n").unwrap();
        let b = write_manifest(&dir, "abc-123", "#EXTM3U\n#b\n").unwrap();
        assert_eq!(a, b);
        assert!(a.ends_with("nepu-abc-123.m3u8"));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "#EXTM3U\n#b\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mpv_headers_and_data_url_carry_referer_and_manifest() {
        let h = mpv_header_fields("https://nepu.us");
        assert!(h.starts_with("Referer: https://nepu.us/,User-Agent: Mozilla/5.0"), "got {h}");
        // A trailing slash on the origin does not double up.
        assert!(mpv_header_fields("https://nepu.us/").starts_with("Referer: https://nepu.us/,"));
        let d = manifest_data_url("#EXTM3U\n");
        assert!(d.starts_with("data:application/vnd.apple.mpegurl;base64,"));
        assert_eq!(b64_encode(b"mvm1"), "bXZtMQ==");
        assert_eq!(b64_encode(b"a"), "YQ==");
        assert_eq!(b64_encode(b""), "");
    }

    // ---- URL builders -------------------------------------------------------

    #[test]
    fn search_url_builds_canonical_path_and_drops_base_query() {
        assert_eq!(search_url("https://nepu.us", "spider").unwrap(), "https://nepu.us/search/spider");
        let spaced = search_url("https://nepu.us", "the matrix").unwrap();
        assert!(spaced.starts_with("https://nepu.us/search/"));
        assert!(spaced.contains("the%20matrix") || spaced.contains("the+matrix"));
        let kept = search_url("https://vr-m.net/movies?filter=%5B%5D", "spider").unwrap();
        assert!(kept.starts_with("https://vr-m.net/search/spider"));
        assert!(!kept.contains("filter"));
    }

    #[test]
    fn filter_url_encodes_the_object_and_empty_is_array_form() {
        let u = filter_url("https://nepu.us/movies", "31", "newest", "").unwrap();
        assert!(u.starts_with("https://nepu.us/movies?filter="));
        assert!(u.contains("category") && u.contains("31"));
        assert!(u.contains("sorting") && u.contains("newest"));
        assert!(!u.contains("quality"));

        let empty = filter_url("https://nepu.us/anime", "", "", "").unwrap();
        assert!(empty.starts_with("https://nepu.us/anime?filter="));
        assert!(!empty.contains("category") && !empty.contains("sorting"));

        let stripped = filter_url("https://nepu.us/movies?page=2", "", "imdb", "Ultra HD").unwrap();
        assert!(!stripped.contains("page=2"));
        assert!(stripped.contains("imdb"));
        assert!(stripped.contains("Ultra"));
    }

    #[test]
    fn default_categories_are_the_canonical_sidebar() {
        let cats = default_categories();
        assert_eq!(cats.len(), 6);
        assert_eq!(cats[0].label, "Movies");
        assert_eq!(cats[5].label, "Anime");
        assert!(cats.iter().all(|c| c.url.starts_with("https://nepu.us")));
    }

    // ---- browse-result -> NepuPage contract ---------------------------------

    #[test]
    fn series_json_maps_to_seasons_and_episodes() {
        // Fixture derived from the `__nepuSeasons` parser contract in INIT_JS.
        let v: Value = serde_json::from_str(
            r#"{
            "ok": true,
            "url": "https://nepu.us/show/abc",
            "title": "Dexter",
            "kind": "series",
            "items": [],
            "streams": [],
            "seasons": [
                {"number": 1, "label": "Season 1", "episodes": [
                    {"season": 1, "episode": 1, "title": "Dexter", "href": "https://nepu.us/show/abc/season/1/episode/1"},
                    {"season": 1, "episode": 2, "title": "Crocodile", "href": "https://nepu.us/show/abc/season/1/episode/2"}
                ]},
                {"number": 2, "label": "Season 2", "episodes": [
                    {"season": 2, "episode": 1, "title": "It's Alive!", "href": "https://nepu.us/show/abc/season/2/episode/1"}
                ]}
            ],
            "plot": "", "poster_url": "https://image.tmdb.org/t/p/w500/x.jpg",
            "year": "2006", "next_page": ""
        }"#,
        )
        .unwrap();
        let page = page_from_value(&v, "https://nepu.us/show/abc");
        assert_eq!(page.kind, "series");
        assert_eq!(page.title, "Dexter");
        assert_eq!(page.year, "2006");
        assert_eq!(page.seasons.len(), 2);
        assert_eq!(page.seasons[0].episodes.len(), 2);
        assert_eq!(page.seasons[0].episodes[0].title, "Dexter");
        assert!(page.seasons[0].episodes[0].href.ends_with("/season/1/episode/1"));
        assert_eq!(page.seasons[1].episodes[0].title, "It's Alive!");
        assert!(page.streams.is_empty());
        assert_eq!(page.categories.len(), 6);
    }

    #[test]
    fn movie_detail_has_streams_and_no_seasons_and_falls_back_to_url() {
        let v: Value = serde_json::from_str(
            r#"{
            "ok": true, "title": "Spider-Verse",
            "kind": "detail", "items": [],
            "streams": [{"stream_id": "111", "label": "Full HD"}],
            "plot": "p", "poster_url": "u", "year": "2018", "next_page": ""
        }"#,
        )
        .unwrap();
        let page = page_from_value(&v, "https://nepu.us/movie/x");
        assert_eq!(page.kind, "detail");
        assert_eq!(page.url, "https://nepu.us/movie/x"); // fallback used
        assert_eq!(page.streams.len(), 1);
        assert!(page.seasons.is_empty());
    }

    // ---- domain helpers -----------------------------------------------------

    #[test]
    fn norm_domain_and_rewrite_host() {
        assert_eq!(norm_domain("VR-M.net").unwrap(), "https://vr-m.net");
        assert_eq!(norm_domain("http://nepu.us/path").unwrap(), "http://nepu.us");
        assert!(norm_domain("   ").is_none());
        assert_eq!(
            rewrite_host("https://nepu.us/movies?page=2", "https://vr-m.net"),
            "https://vr-m.net/movies?page=2"
        );
        assert_eq!(rewrite_host("/movies", "https://vr-m.net"), "https://vr-m.net/movies");
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(backoff_secs(1), 30);
        assert_eq!(backoff_secs(2), 60);
        assert_eq!(backoff_secs(3), 120);
        assert_eq!(backoff_secs(9), 600);
        assert_eq!(backoff_secs(50), 600);
    }

    #[test]
    fn retry_backoff_grows_then_caps() {
        assert_eq!(retry_backoff_secs(1), 3);
        assert_eq!(retry_backoff_secs(2), 6);
        assert_eq!(retry_backoff_secs(3), 12);
        assert_eq!(retry_backoff_secs(4), 24);
        assert_eq!(retry_backoff_secs(5), 30);
        assert_eq!(retry_backoff_secs(50), 30);
    }

    #[test]
    fn transport_errors_are_domain_death_but_challenges_are_not() {
        assert!(is_transport_error("dns error: name not resolved"));
        assert!(is_transport_error("connection refused"));
        assert!(is_transport_error("ERR_NAME_NOT_RESOLVED"));
        assert!(!is_transport_error(
            "cloudflare-challenge: page not ready after 60s — Cloudflare challenge not cleared"
        ));
        assert!(!is_transport_error("JS eval timed out"));
    }

    #[test]
    fn challenge_errors_and_ratelimit_titles_are_classified() {
        assert!(is_challenge_error(
            "cloudflare-challenge: page not ready after 60s — Cloudflare challenge not cleared"
        ));
        assert!(is_challenge_error(
            "cloudflare-ratelimit: page not ready after 60s — Cloudflare ratelimit not cleared"
        ));
        assert!(!is_challenge_error("dns error: name not resolved"));
        assert!(is_ratelimit_title("nepu.us | 1015: You are being rate limited"));
        assert!(is_ratelimit_title("429 Too Many Requests"));
        assert!(!is_ratelimit_title("Dexter (2006) — NEPU"));
        assert!(!is_ratelimit_title("Just a moment..."));
        assert_eq!(block_marker("ratelimit"), "cloudflare-ratelimit");
        assert_eq!(block_marker(""), "cloudflare-challenge");
        assert!(block_page_error("ratelimit").starts_with("cloudflare-ratelimit:"));
        assert!(is_challenge_error(&block_page_error("challenge")));
    }

    #[test]
    fn in_backoff_respects_window_and_unknown_is_never_backed_off() {
        let mut c = ProbeCache::default();
        c.retry_after.insert("https://nepu.us".into(), 1000);
        assert!(in_backoff(&c, "https://nepu.us", 999));
        assert!(!in_backoff(&c, "https://nepu.us", 1000));
        assert!(!in_backoff(&c, "https://vr-m.net", 500));
    }

    #[test]
    fn domain_manager_candidates_and_status_over_a_memory_store() {
        let mut m = DomainManager::new(MemoryStore::new());
        // No override: effective base first, then the two known domains (deduped).
        assert_eq!(m.configured_domain(), "https://nepu.us");
        assert_eq!(m.candidate_domains(), vec!["https://nepu.us", "https://vr-m.net"]);
        // A live probe marks both alive; status reflects it.
        let status = m.build_status(&|_| true, true).clone();
        assert_eq!(status.base_url, "https://nepu.us");
        assert_eq!(status.known.len(), 2);
        assert!(status.known.iter().all(|d| d.alive));
    }

    #[test]
    fn set_domain_pins_the_override_and_normalizes_it() {
        let mut m = DomainManager::new(MemoryStore::new());
        let st = m.set_domain("VR-M.net/", &|_| true).unwrap();
        assert_eq!(st.override_domain, "https://vr-m.net");
        assert_eq!(st.configured, "https://vr-m.net");
        // Override is first in the candidate list.
        assert_eq!(m.candidate_domains()[0], "https://vr-m.net");
        // Clearing it drops the override (the effective base sticks at vr-m.net,
        // exactly like the reference, which only resets the override key).
        let clr = m.set_domain("", &|_| true).unwrap();
        assert_eq!(clr.override_domain, "");
        assert_eq!(clr.configured, "https://vr-m.net");
        // A garbage domain is rejected.
        assert!(m.set_domain("::::", &|_| true).is_err());
        // A sqlite-backed store round-trips the same value.
        let mut s = DomainManager::new(SqliteSettingsStore::open_in_memory().unwrap());
        s.set_domain("vr-m.net", &|_| true).unwrap();
        assert_eq!(s.store().get(KEY_OVERRIDE).unwrap().as_deref(), Some("https://vr-m.net"));
    }

    #[test]
    fn with_failover_moves_to_the_next_live_domain() {
        let mut m = DomainManager::new(MemoryStore::new());
        // Only vr-m.net is alive.
        let probe = |d: &str| d == "https://vr-m.net";
        let mut tried: Vec<String> = Vec::new();
        let mut op = |u: &str| -> Result<String, String> {
            tried.push(u.to_string());
            if u.contains("vr-m.net") {
                Ok("page".to_string())
            } else {
                Err("connection refused".to_string())
            }
        };
        let (page, served) = m.with_failover(&probe, "https://nepu.us/movies", &mut op).unwrap();
        assert_eq!(page, "page");
        assert_eq!(served, "https://vr-m.net");
        assert!(tried[0].contains("nepu.us")); // tried the first candidate first
        // The effective base is now the served domain.
        assert_eq!(m.effective_base(), "https://vr-m.net");
        assert_eq!(m.store().get(KEY_EFFECTIVE).unwrap().as_deref(), Some("https://vr-m.net"));
    }

    #[test]
    fn with_failover_reports_all_down_only_for_transport_failures() {
        let mut m = DomainManager::new(MemoryStore::new());
        let probe = |_: &str| false;
        // Both candidates fail with a transport error -> "all down".
        let mut op = |_: &str| -> Result<String, String> { Err("dns error".to_string()) };
        let e = m.with_failover(&probe, "https://nepu.us/x", &mut op).unwrap_err();
        assert!(e.contains("all known NEPU domains appear to be down"), "{e}");

        // A Cloudflare challenge on every mirror is NOT "all down" — it is the
        // honest last error, and the domain is not marked dead.
        let mut m2 = DomainManager::new(MemoryStore::new());
        let mut op2 = |_: &str| -> Result<String, String> { Err("cloudflare-challenge: x".to_string()) };
        let e2 = m2.with_failover(&probe, "https://nepu.us/x", &mut op2).unwrap_err();
        assert!(e2.contains("cloudflare-challenge"), "{e2}");
    }

    // ---- resolve walk over a fake host --------------------------------------

    fn ready_ok() -> String {
        json!({"ready": true, "blocked": false, "kind": "", "title": "", "href": "https://nepu.us/movie/x"})
            .to_string()
    }

    fn ready_blocked(kind: &str) -> String {
        json!({"ready": false, "blocked": true, "kind": kind, "title": "", "href": ""}).to_string()
    }

    /// Scripted [`ResolverHost`] for the resolve/browse walks.
    struct FakeHost {
        ready: Vec<String>,
        ready_calls: usize,
        poll: Vec<String>,
        poll_calls: usize,
        resolve_calls: usize,
        stop_calls: usize,
        nav: Vec<String>,
    }

    impl FakeHost {
        fn new(ready: Vec<String>, poll: Vec<String>) -> Self {
            Self {
                ready,
                ready_calls: 0,
                poll,
                poll_calls: 0,
                resolve_calls: 0,
                stop_calls: 0,
                nav: Vec::new(),
            }
        }
    }

    /// The scripted entry for the nth call, repeating the last entry.
    fn nth(seq: &[String], i: usize) -> String {
        seq.get(i.min(seq.len().saturating_sub(1)))
            .cloned()
            .unwrap_or_else(|| "{}".into())
    }

    impl ResolverHost for FakeHost {
        fn navigate(&mut self, url: &str) -> Result<(), String> {
            self.nav.push(url.to_string());
            Ok(())
        }
        fn eval(&mut self, js: &str, _t: Duration) -> Result<String, String> {
            if js.contains("__nepuReady") {
                let s = nth(&self.ready, self.ready_calls);
                self.ready_calls += 1;
                Ok(s)
            } else if js.contains("__nepuPoll") {
                let s = nth(&self.poll, self.poll_calls);
                self.poll_calls += 1;
                Ok(s)
            } else if js.contains("__nepuResolve") {
                self.resolve_calls += 1;
                Ok("{\"started\":true}".into())
            } else if js.contains("__nepuStop") {
                self.stop_calls += 1;
                Ok("{}".into())
            } else {
                Ok("{}".into())
            }
        }
    }

    fn fast_timeouts() -> Timeouts {
        Timeouts {
            ready: Duration::from_secs(2),
            op: Duration::from_secs(2),
            poll: Duration::ZERO,
            eval: Duration::from_secs(1),
        }
    }

    #[test]
    fn resolve_walk_success_parses_and_tears_down() {
        let out = json!({
            "m3u8_url": "https://nepu.us/ajax/hls?relay=1&id=963",
            "manifest": "#EXTM3U\n#EXT-X-VERSION:3\n",
            "referer": "https://nepu.us/movie/spider-verse",
            "stream_id": "963"
        })
        .to_string();
        let done = json!({"state": "done", "out": out}).to_string();
        let mut host = FakeHost::new(vec![ready_ok()], vec![json!({"state":"pending"}).to_string(), done]);
        let to = fast_timeouts();
        let r = resolve_with(&mut host, "963", "https://nepu.us/movie/spider-verse", &to).unwrap();
        assert_eq!(r.stream_id, "963");
        assert_eq!(origin_of(&r.referer), "https://nepu.us");
        assert_eq!(host.nav, vec!["https://nepu.us/movie/spider-verse"]);
        assert_eq!(host.resolve_calls, 1);
        assert!(host.stop_calls >= 1, "player must be torn down");
    }

    #[test]
    fn resolve_walk_times_out_when_no_manifest_is_captured() {
        // The flow stays pending forever -> op timeout.
        let mut host = FakeHost::new(vec![ready_ok()], vec![json!({"state":"pending"}).to_string()]);
        let to = Timeouts { op: Duration::from_millis(2), ..fast_timeouts() };
        let e = resolve_with(&mut host, "1", "https://nepu.us/movie/x", &to).unwrap_err();
        assert!(e.contains("nepu flow timed out"), "{e}");
        assert!(host.stop_calls >= 1, "teardown runs even on failure");
    }

    #[test]
    fn resolve_walk_rejects_an_ad_manifest_url() {
        let out = json!({
            "m3u8_url": "https://pubads.g.doubleclick.net/gampad/ads?x=1",
            "manifest": "#EXTM3U\n",
            "referer": "https://nepu.us/movie/x",
            "stream_id": "5"
        })
        .to_string();
        let done = json!({"state": "done", "out": out}).to_string();
        let mut host = FakeHost::new(vec![ready_ok()], vec![done]);
        let to = fast_timeouts();
        let e = resolve_with(&mut host, "5", "https://nepu.us/movie/x", &to).unwrap_err();
        assert!(e.contains("refusing ad/tracking manifest URL"), "{e}");
    }

    #[test]
    fn resolve_walk_surfaces_the_cloudflare_block_marker_on_timeout() {
        // The ready probe keeps reporting a challenge -> ready wait times out
        // with the transient marker (never a silent empty resolve).
        let mut host = FakeHost::new(
            vec![ready_blocked("challenge")],
            vec![json!({"state":"pending"}).to_string()],
        );
        let to = Timeouts { ready: Duration::from_millis(2), ..fast_timeouts() };
        let e = resolve_with(&mut host, "1", "https://nepu.us/movie/x", &to).unwrap_err();
        assert!(e.starts_with("cloudflare-challenge:"), "{e}");
        assert_eq!(host.resolve_calls, 0, "flow never started");
    }

    #[test]
    fn browse_walk_reads_a_listing_and_defers_empty_lookups_to_a_block() {
        let listing = json!({
            "ok": true, "url": "https://nepu.us/movies", "title": "Movies",
            "kind": "listing",
            "items": [{"href":"https://nepu.us/movie/a","title":"A","year":"2001","poster_url":"","rating":"","quality":""}],
            "streams": [], "seasons": [], "plot": "", "poster_url": "", "year": "", "next_page": ""
        })
        .to_string();
        // browse_js is neither ready/poll/resolve/stop, so use a bespoke host.
        struct BrowseHost {
            page: String,
        }
        impl ResolverHost for BrowseHost {
            fn navigate(&mut self, _u: &str) -> Result<(), String> {
                Ok(())
            }
            fn eval(&mut self, js: &str, _t: Duration) -> Result<String, String> {
                if js.contains("__nepuReady") {
                    Ok(ready_ok())
                } else if js.contains("__nepuBrowse") {
                    Ok(self.page.clone())
                } else {
                    Ok("{}".into())
                }
            }
        }
        let mut bh = BrowseHost { page: listing };
        let to = fast_timeouts();
        let page = browse_with(&mut bh, "https://nepu.us/movies", &to).unwrap();
        assert_eq!(page.kind, "listing");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "A");

        // A block page is surfaced as a transient error, not an empty grid.
        let mut blocked = BrowseHost {
            page: json!({"ok": true, "blocked": true, "block_kind": "ratelimit"}).to_string(),
        };
        let e = browse_with(&mut blocked, "https://nepu.us/movies", &to).unwrap_err();
        assert!(e.starts_with("cloudflare-ratelimit:"), "{e}");
    }

    #[test]
    fn episode_cache_is_bounded_and_hits_both_keys() {
        let mut c = EpisodeCache::new();
        for i in 0..(EPISODE_CACHE_MAX + 50) {
            c.put(
                &format!("https://nepu.us/ep/{i}"),
                &format!("id{i}"),
                &format!("https://nepu.us/canon/{i}"),
            );
        }
        assert!(c.len() <= EPISODE_CACHE_MAX + 2, "cache grew to {}", c.len());
        // The most recent entry is still retrievable by either key.
        let last = EPISODE_CACHE_MAX + 49;
        assert!(c.get(&format!("https://nepu.us/canon/{last}")).is_some());
    }

    #[test]
    #[ignore = "live network: probes the real NEPU domains over HTTP"]
    fn live_probe_known_domains() {
        // A 403/503 still counts as alive (the domain resolves); only a
        // transport failure is dead. Requires network — run with --ignored.
        for d in KNOWN_DOMAINS {
            let _ = probe_http(d);
        }
    }

    /// The ungated store constructor refuses; the gated one refuses a closed
    /// gate and, with the gate open, backs hub.db up before the first write.
    #[test]
    fn sqlite_settings_store_gate_and_backup() {
        assert!(SqliteSettingsStore::open(std::path::Path::new("hub.db"))
            .err()
            .unwrap()
            .contains("write gate"));

        let dir = std::env::temp_dir().join(format!(
            "gh_nepu_store_{}_{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.db");
        Connection::open(&db).unwrap(); // create the file so a backup has data

        assert!(SqliteSettingsStore::open_gated(&db, &WriteGate::Disabled).is_err());
        assert!(writes::list_backups(&db).is_empty());

        let mut store = SqliteSettingsStore::open_gated(&db, &WriteGate::Allowed).unwrap();
        store.set("nepu_domain_override", "vr-m.net").unwrap();
        assert_eq!(
            store.get("nepu_domain_override").unwrap().as_deref(),
            Some("vr-m.net")
        );
        assert_eq!(writes::list_backups(&db).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// Catalog tabs + filter system (server-side `?filter=<json>`)
// ---------------------------------------------------------------------------
//
// The owner asked the catalog to be "the main thing" with Movies / Series /
// Cartoons / 4K / 3D tabs and a real filter system. Every tab maps to a REAL
// NEPU sidebar section (see the Tauri reference `src/components/Nepu.tsx` NAV
// table): Movies `/movies`, Series `/shows`, and Cartoons/4K/3D are the
// `/movies` listing narrowed by NEPU's own server-side `?filter={"category":…}`
// (Cartoons=3, 4K=31, 3D=32). The toolbar's sort + quality dropdowns are the
// same server-side filter keys. Nothing here invents a section NEPU does not
// have — a tab that NEPU cannot serve is marked `supported = false` with an
// honest note instead of a fake URL.

/// One catalog tab: a NEPU section listing (optionally pre-filtered by a
/// default `?filter=<json>` object) plus its honest support flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CatalogTab {
    /// Stable id (`movies` | `series` | `cartoons` | `4k` | `3d`).
    pub id: String,
    /// UI label ("Movies" / "Series" / "Cartoons" / "4K" / "3D").
    pub label: String,
    /// Section listing URL on the configured NEPU base (e.g. `/movies`).
    pub base_url: String,
    /// A default server-side filter object applied to this tab (JSON string),
    /// or `None` for the plain section listing.
    #[serde(default)]
    pub default_filter_json: Option<String>,
    /// Whether NEPU genuinely exposes this tab. `false` means the UI must show
    /// it disabled — no URL is fabricated (see the reference: every tab we ship
    /// is real, but the flag exists so a future NEPU change is honest).
    pub supported: bool,
    /// A short human note (why unsupported, or what the tab filters by).
    #[serde(default)]
    pub note: String,
}

/// One toolbar filter: NEPU's server-side `filter` key (`sorting` / `quality` /
/// `category`) plus its real options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CatalogFilter {
    /// The NEPU `?filter` JSON key (`sorting` | `quality` | `category`).
    pub key: String,
    /// The toolbar label ("Sort" / "Quality" / "Genre").
    pub label: String,
    /// `(value, label)` options; value `""` means "All" (omit the key).
    #[serde(default)]
    pub options: Vec<(String, String)>,
}

/// Serialize a filter object from `(key, value)` pairs, skipping empty values.
/// Returns the site's empty-array form (`[]`) when nothing is selected — the
/// exact shape NEPU's own pagination uses for an unfiltered listing.
pub fn build_filter_json(selected: &[(String, String)]) -> String {
    let mut m = serde_json::Map::new();
    for (k, v) in selected {
        let t = v.trim();
        if !t.is_empty() {
            m.insert(k.clone(), Value::String(t.to_string()));
        }
    }
    if m.is_empty() {
        "[]".to_string()
    } else {
        Value::Object(m).to_string()
    }
}

/// Merge a tab's default `?filter` object with the user's `selected` pairs
/// (a non-empty user value wins; an explicitly-empty user value REMOVES the
/// key so "All" reverts a tab default).
fn merged_filter_object(
    tab: &CatalogTab,
    selected: &[(String, String)],
) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    if let Some(dj) = tab.default_filter_json.as_deref() {
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(dj) {
            for (k, v) in o {
                m.insert(k, v);
            }
        }
    }
    for (k, v) in selected {
        if v.trim().is_empty() {
            m.remove(k);
        } else {
            m.insert(k.clone(), Value::String(v.trim().to_string()));
        }
    }
    m
}

/// Build the listing URL for `tab` carrying the merged `?filter=<json>` and an
/// optional `page` (omitted for the first page). Any query already on the tab's
/// base URL is replaced.
pub fn catalog_url(
    tab: &CatalogTab,
    selected: &[(String, String)],
    page: u32,
) -> Result<String, String> {
    let mut u =
        reqwest::Url::parse(&tab.base_url).map_err(|e| format!("invalid base URL '{}': {e}", tab.base_url))?;
    u.set_query(None);
    let m = merged_filter_object(tab, selected);
    let json = if m.is_empty() {
        "[]".to_string()
    } else {
        Value::Object(m).to_string()
    };
    u.query_pairs_mut().append_pair("filter", &json);
    if page > 1 {
        u.query_pairs_mut().append_pair("page", &page.to_string());
    }
    Ok(u.to_string())
}

/// The real catalog tabs (see the module comment). Movies / Series are the bare
/// section listings; Cartoons / 4K / 3D are the `/movies` listing narrowed by
/// NEPU's own category ids (3 / 31 / 32) with a `newest` default sort.
pub fn catalog_tabs() -> Vec<CatalogTab> {
    let movies = "https://nepu.us/movies";
    let shows = "https://nepu.us/shows";
    let tab = |id: &str, label: &str, base: &str, cat: Option<&str>, note: &str| CatalogTab {
        id: id.to_string(),
        label: label.to_string(),
        base_url: base.to_string(),
        default_filter_json: cat.map(|c| {
            build_filter_json(&[
                ("category".to_string(), c.to_string()),
                ("sorting".to_string(), "newest".to_string()),
            ])
        }),
        supported: true,
        note: note.to_string(),
    };
    vec![
        tab("movies", "Movies", movies, None, "Full movies listing (/movies)."),
        tab("series", "Series", shows, None, "Full series/shows listing (/shows)."),
        tab(
            "cartoons",
            "Cartoons",
            movies,
            Some(CAT_CARTOONS),
            "Movies category 3 (cartoons) on /movies.",
        ),
        tab(
            "4k",
            "4K",
            movies,
            Some("31"),
            "Movies category 31 (4K) on /movies.",
        ),
        tab(
            "3d",
            "3D",
            movies,
            Some("32"),
            "Movies category 32 (3D) on /movies.",
        ),
    ]
}

/// The real toolbar filters backed by NEPU's server-side `?filter` keys. The
/// site's toolbar exposes sort (`sorting`) and quality (`quality`); genre is the
/// category id used by the nav. NEPU exposes no country/year dropdown on its
/// listing toolbar, so none is offered here (never a fabricated filter).
pub fn catalog_filters() -> Vec<CatalogFilter> {
    let o = |v: &str, l: &str| (v.to_string(), l.to_string());
    vec![
        CatalogFilter {
            key: "sorting".to_string(),
            label: "Sort".to_string(),
            options: NEPU_SORTS
                .iter()
                .map(|(v, l)| o(v, l))
                .collect(),
        },
        CatalogFilter {
            key: "quality".to_string(),
            label: "Quality".to_string(),
            options: vec![
                o("", "All"),
                o("CAM", "CAM"),
                o("SD", "SD"),
                o("HD", "HD"),
                o("Ultra HD", "Ultra HD"),
            ],
        },
        CatalogFilter {
            key: "category".to_string(),
            label: "Genre".to_string(),
            options: vec![
                o("", "All"),
                o(CAT_CARTOONS, "Cartoons"),
                o("31", "4K"),
                o("32", "3D"),
                o(CAT_ANIME_SUB_SERIES, "Anime · Sub Series"),
                o(CAT_ANIME_SUB_MOVIES, "Anime · Sub Movies"),
                o(CAT_ANIME_DUB_MOVIES, "Anime · Dub Movies"),
                o(CAT_ANIME_DUB_SERIES, "Anime · Dub Series"),
            ],
        },
    ]
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn tabs_cover_the_five_requested_sections_with_real_urls() {
        let tabs = catalog_tabs();
        let ids: Vec<&str> = tabs.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["movies", "series", "cartoons", "4k", "3d"]);
        let labels: Vec<&str> = tabs.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["Movies", "Series", "Cartoons", "4K", "3D"]);
        assert!(tabs.iter().all(|t| t.supported));
        let by = |id: &str| tabs.iter().find(|t| t.id == id).unwrap().clone();
        assert_eq!(by("movies").base_url, "https://nepu.us/movies");
        assert_eq!(by("series").base_url, "https://nepu.us/shows");
        assert_eq!(by("cartoons").base_url, "https://nepu.us/movies");
        assert_eq!(by("4k").base_url, "https://nepu.us/movies");
        assert_eq!(by("3d").base_url, "https://nepu.us/movies");
        // Bare listings carry no default filter.
        assert!(by("movies").default_filter_json.is_none());
        assert!(by("series").default_filter_json.is_none());
    }

    #[test]
    fn four_k_and_3d_carry_the_real_category_filter_json() {
        let tabs = catalog_tabs();
        let by = |id: &str| tabs.iter().find(|t| t.id == id).unwrap().clone();
        let c = by("cartoons").default_filter_json.unwrap();
        assert!(c.contains("\"category\":\"3\"") && c.contains("\"sorting\":\"newest\""), "{c}");
        let k = by("4k").default_filter_json.unwrap();
        assert!(k.contains("\"category\":\"31\"") && k.contains("\"sorting\":\"newest\""), "{k}");
        let d = by("3d").default_filter_json.unwrap();
        assert!(d.contains("\"category\":\"32\"") && d.contains("\"sorting\":\"newest\""), "{d}");
    }

    #[test]
    fn build_filter_json_skips_blanks_and_uses_array_form_when_empty() {
        assert_eq!(build_filter_json(&[]), "[]");
        assert_eq!(
            build_filter_json(&[("quality".to_string(), "".to_string())]),
            "[]"
        );
        let j = build_filter_json(&[
            ("sorting".to_string(), "imdb".to_string()),
            ("quality".to_string(), "Ultra HD".to_string()),
        ]);
        assert!(j.contains("\"sorting\":\"imdb\""));
        assert!(j.contains("\"quality\":\"Ultra HD\""));
    }

    #[test]
    fn catalog_url_merges_tab_default_with_selection_and_pages() {
        let tabs = catalog_tabs();
        let k = tabs.iter().find(|t| t.id == "4k").unwrap();
        // Bare 4K -> category 31 + newest.
        let u = catalog_url(k, &[], 1).unwrap();
        assert!(u.starts_with("https://nepu.us/movies?filter="), "{u}");
        assert!(u.contains("category") && u.contains("31") && u.contains("newest"), "{u}");
        assert!(!u.contains("page="), "first page omits the page param: {u}");
        // A user sort overrides the default; page 2 is appended.
        let u2 = catalog_url(k, &[("sorting".to_string(), "imdb".to_string())], 2).unwrap();
        assert!(u2.contains("imdb") && !u2.contains("newest"), "{u2}");
        assert!(u2.contains("page=2"), "{u2}");
        // An empty selection for the category key REVERTS the tab default.
        let u3 = catalog_url(k, &[("category".to_string(), "".to_string())], 1).unwrap();
        assert!(!u3.contains("category"), "{u3}");
    }

    #[test]
    fn catalog_url_replaces_base_query_and_quality_passes_through() {
        let mut tab = catalog_tabs().remove(0); // movies, no default
        tab.base_url = "https://nepu.us/movies?page=9".to_string();
        let u = catalog_url(&tab, &[("quality".to_string(), "HD".to_string())], 1).unwrap();
        assert!(!u.contains("page=9"), "old base query is dropped: {u}");
        // Query values are percent-encoded; the letters survive.
        assert!(u.contains("quality") && u.contains("HD"), "{u}");
    }

    #[test]
    fn filters_are_the_real_toolbar_keys() {
        let fs = catalog_filters();
        let keys: Vec<&str> = fs.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(keys, ["sorting", "quality", "category"]);
        let sort = &fs[0];
        assert_eq!(sort.label, "Sort");
        assert!(sort.options.iter().any(|(v, _)| v == "newest"));
        assert!(sort.options.iter().any(|(_, l)| l == "IMDb" || l == "Imdb"));
        let qual = &fs[1];
        assert!(qual.options.iter().any(|(v, _)| v == "Ultra HD"));
        assert!(qual.options.iter().any(|(v, _)| v.is_empty()));
        let genre = &fs[2];
        assert!(genre.options.iter().any(|(v, _)| v == CAT_CARTOONS));
        assert!(genre.options.iter().any(|(v, _)| v == "31"));
    }
}

// ---------------------------------------------------------------------------
// Pure listing/search HTML parsing (NEPU catalog search)
// ---------------------------------------------------------------------------
//
// The live catalog BROWSE parses NEPU's DOM inside the resolver page (the
// injected `__nepuCards` in [`INIT_JS`]). The catalog SEARCH, by contrast, reads
// the search page's HTML through the same resolver host and parses its cards in
// Rust, so the parse is a pure, unit-testable function (see [`search_page_with`]
// and the fixtures below). These helpers mirror the exact selector contract
// `__nepuCards` uses (pinned by `nepu_listing_fixture.html`):
//
//   div.list-movie
//     > a.list-media[href] | a.list-title[href] | a[href]
//     > .list-title (title)  ; /shows: .list-caption > a (title)
//     > .list-year (year) ; .quality ; .imdb span (rating)
//     > .media-cover style url(...) | data-src (poster)
//
// Only real content hrefs (`/(movie|show|shows|serie|series|anime|film)/`) are
// kept; nav/genre/auth anchors are dropped — exactly like the JS parser.

/// The value of attribute `name` in an opening-tag string (`<a class="x" …>`).
/// Single-/double-quoted and bare values are all handled. `None` when absent.
/// Only a real attribute boundary matches (so `data-class` never matches
/// `class`, and an attribute *value* of `class` is skipped).
fn attr_value(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let n = name.as_bytes();
    if n.is_empty() || bytes.len() < n.len() {
        return None;
    }
    let mut i = 0usize;
    while i + n.len() <= bytes.len() {
        let boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'<' | b'/' | b'='
            );
        if boundary && bytes[i..i + n.len()].eq_ignore_ascii_case(n) {
            let mut j = i + n.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let q = bytes[j];
                    j += 1;
                    let start = j;
                    while j < bytes.len() && bytes[j] != q {
                        j += 1;
                    }
                    return Some(decode_entities(&String::from_utf8_lossy(&bytes[start..j])));
                }
                let start = j;
                while j < bytes.len() && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                    j += 1;
                }
                return Some(decode_entities(&String::from_utf8_lossy(&bytes[start..j])));
            }
        }
        i += 1;
    }
    None
}

/// The tag name of an opening-tag string (`<div class=…>` -> `div`).
fn tag_name(open_tag: &str) -> String {
    let s = open_tag.strip_prefix('<').unwrap_or(open_tag);
    let end = s
        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .unwrap_or(s.len());
    s[..end].to_ascii_lowercase()
}

/// The raw `class` attribute tokens on an opening tag.
fn class_tokens(open_tag: &str) -> Vec<String> {
    attr_value(open_tag, "class")
        .map(|v| v.split_whitespace().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

/// Whether an opening tag carries `class` as a whitespace-separated token.
fn has_class_token(open_tag: &str, class: &str) -> bool {
    class_tokens(open_tag).iter().any(|c| c == class)
}

fn is_tag_boundary(b: Option<&u8>) -> bool {
    matches!(
        b,
        None | Some(b' ') | Some(b'>') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(b'/')
    )
}

/// Given `rest` (everything after an opening `<tag …>`), the byte offset of the
/// matching closing `</tag>` within `rest`, or `None` when it never closes.
/// Nested same-name tags are balanced; a `<tagx` longer name is ignored.
fn matching_close(rest: &str, tag: &str) -> Option<usize> {
    let lower = rest.to_ascii_lowercase();
    let open_needle = format!("<{tag}");
    let close_needle = format!("</{tag}>");
    let bytes = lower.as_bytes();
    let mut depth = 1i32;
    let mut i = 0usize;
    while i < lower.len() {
        let next_open = lower[i..].find(&open_needle).map(|p| i + p);
        let next_close = lower[i..].find(&close_needle).map(|p| i + p);
        match (next_open, next_close) {
            (None, None) => return None,
            (Some(o), Some(c)) if o < c => {
                if is_tag_boundary(bytes.get(o + open_needle.len())) {
                    depth += 1;
                }
                i = o + open_needle.len();
            }
            (Some(_), Some(c)) | (None, Some(c)) => {
                depth -= 1;
                if depth == 0 {
                    return Some(c);
                }
                i = c + close_needle.len();
            }
            (Some(o), None) => {
                if is_tag_boundary(bytes.get(o + open_needle.len())) {
                    depth += 1;
                }
                i = o + open_needle.len();
            }
        }
    }
    None
}

/// Every element whose `class` token list contains `class`, as
/// `(opening_tag, inner_html)` in document order.
fn find_all_class_elements<'a>(html: &'a str, class: &str) -> Vec<(&'a str, &'a str)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(rel) = html[i..].find('<') {
        let start = i + rel;
        let after = &html[start + 1..];
        if after.starts_with('/') || after.starts_with('!') || after.starts_with('?') {
            i = start + 1;
            continue;
        }
        let Some(tag_end) = html[start..].find('>').map(|p| start + p) else {
            break;
        };
        let open = &html[start..=tag_end];
        let name = tag_name(open);
        if !name.is_empty() && has_class_token(open, class) {
            let inner_start = tag_end + 1;
            match matching_close(&html[inner_start..], &name) {
                Some(cl) => {
                    out.push((open, &html[inner_start..inner_start + cl]));
                    i = inner_start + cl;
                }
                None => {
                    out.push((open, &html[inner_start..]));
                    break;
                }
            }
        } else {
            i = start + 1;
        }
    }
    out
}

/// The first element with `class`, as `(opening_tag, inner_html)`.
fn find_class_element<'a>(html: &'a str, class: &str) -> Option<(&'a str, &'a str)> {
    find_all_class_elements(html, class).into_iter().next()
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The visible text of an HTML fragment (tags removed, entities decoded,
/// whitespace collapsed).
fn strip_text(fragment: &str) -> String {
    let mut out = String::with_capacity(fragment.len());
    let mut in_tag = false;
    for c in fragment.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    collapse_ws(&decode_entities(&out))
}

fn text_of_class(html: &str, class: &str) -> String {
    find_class_element(html, class)
        .map(|(_, inner)| strip_text(inner))
        .unwrap_or_default()
}

/// Every `<a …>…</a>` as `(href, text)` in document order.
fn anchors(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(rel) = html[i..].find("<a") {
        let start = i + rel;
        if !is_tag_boundary(html.as_bytes().get(start + 2)) {
            i = start + 2;
            continue;
        }
        let Some(tag_end) = html[start..].find('>').map(|p| start + p) else {
            break;
        };
        let open = &html[start..=tag_end];
        let inner_start = tag_end + 1;
        match matching_close(&html[inner_start..], "a") {
            Some(cl) => {
                out.push((
                    attr_value(open, "href").unwrap_or_default(),
                    strip_text(&html[inner_start..inner_start + cl]),
                ));
                i = inner_start + cl + 4; // past the closing "</a>"
            }
            None => break,
        }
    }
    out
}

fn first_anchor(html: &str) -> Option<(String, String)> {
    anchors(html).into_iter().next()
}

/// The URL inside a `background-image: url(...)` (or bare `url(...)`) declaration.
fn poster_url_from_style(style: &str) -> Option<String> {
    let idx = style.to_ascii_lowercase().find("url(")?;
    let rest = &style[idx + 4..];
    let end = rest.find(')')?;
    let raw = rest[..end]
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

fn poster_of_class(html: &str, class: &str) -> String {
    let Some((open, _)) = find_class_element(html, class) else {
        return String::new();
    };
    if let Some(style) = attr_value(open, "style") {
        if let Some(u) = poster_url_from_style(&style) {
            return u;
        }
    }
    attr_value(open, "data-src").unwrap_or_default()
}

fn elem_href(block: &str, class: &str) -> Option<String> {
    find_class_element(block, class).and_then(|(open, _)| attr_value(open, "href"))
}

/// A `/shows`-style card's title: the first `<a>` inside `.list-caption`, else
/// the caption's own text.
fn caption_title(block: &str) -> String {
    let Some((_, inner)) = find_class_element(block, "list-caption") else {
        return String::new();
    };
    let a = first_anchor(inner).map(|(_, t)| t).unwrap_or_default();
    if !a.is_empty() {
        a
    } else {
        strip_text(inner)
    }
}

/// Whether `href` points at a real NEPU content page (mirrors the JS gate).
fn is_content_href(href: &str) -> bool {
    let path = href.split(['?', '#']).next().unwrap_or(href);
    ["/movie/", "/show/", "/shows/", "/serie/", "/series/", "/anime/", "/film/"]
        .iter()
        .any(|seg| path.contains(seg))
}

/// Parse the poster cards out of a NEPU listing/search page's HTML, exactly as
/// the injected `__nepuCards` does. Only real content rows are kept (a card
/// needs a matching href); duplicates are dropped. Titles are returned raw —
/// junk-title filtering happens in the app's `catalog::card_from_item`.
pub fn parse_listing_html(html: &str, base: &str) -> Vec<NepuItem> {
    let mut items = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, block) in find_all_class_elements(html, "list-movie") {
        let href = elem_href(block, "list-media")
            .or_else(|| elem_href(block, "list-title"))
            .or_else(|| first_anchor(block).map(|(h, _)| h))
            .unwrap_or_default();
        let href = absolute_manifest_url(base, href.trim());
        if href.is_empty() || !is_content_href(&href) || !seen.insert(href.clone()) {
            continue;
        }
        let title = {
            let t = text_of_class(block, "list-title");
            if !t.is_empty() {
                t
            } else {
                let c = caption_title(block);
                if !c.is_empty() {
                    c
                } else {
                    first_anchor(block).map(|(_, t)| t).unwrap_or_default()
                }
            }
        };
        let poster = {
            let p = poster_of_class(block, "media-cover");
            let p = if p.is_empty() { poster_of_class(block, "media") } else { p };
            if p.is_empty() {
                String::new()
            } else {
                absolute_manifest_url(base, &p)
            }
        };
        items.push(NepuItem {
            href,
            title,
            year: text_of_class(block, "list-year"),
            poster_url: poster,
            rating: text_of_class(block, "imdb"),
            quality: text_of_class(block, "quality"),
        });
    }
    items
}

/// The absolute URL of the pagination "Next" link (empty when absent).
fn next_page_link(html: &str, base: &str) -> String {
    let scope = find_class_element(html, "pagination")
        .map(|(_, inner)| inner)
        .unwrap_or(html);
    for (href, text) in anchors(scope) {
        let h = href.trim();
        if !h.is_empty() && text.to_ascii_lowercase().contains("next") {
            return absolute_manifest_url(base, h);
        }
    }
    String::new()
}

/// Parse a NEPU search/listing page's HTML into a [`NepuPage`] (kind
/// `"listing"`). The title is left empty (the caller labels a search by its
/// query); the next-page link comes from the page's own pagination.
pub fn parse_search_page_html(html: &str, base: &str) -> NepuPage {
    NepuPage {
        url: base.to_string(),
        title: String::new(),
        kind: "listing".to_string(),
        items: parse_listing_html(html, base),
        next_page: next_page_link(html, base),
        categories: default_categories(),
        ..Default::default()
    }
}

/// Classify a Cloudflare block page from a raw HTML body: `"ratelimit"`
/// (Error 1015), `"challenge"`, or `""` for real content. Mirrors the injected
/// `__nepuBlockInfo` (scans the head of the document text).
pub fn block_kind_in_html(html: &str) -> &'static str {
    let lower = html.to_ascii_lowercase();
    let head = &lower[..lower.len().min(8000)];
    if head.contains("error 1015")
        || head.contains("you are being rate limited")
        || head.contains("being rate limited")
        || head.contains("too many requests")
    {
        return "ratelimit";
    }
    if head.contains("just a moment")
        || head.contains("checking your browser")
        || head.contains("cf-challenge")
        || head.contains("challenge-platform")
        || head.contains("cf-browser-verification")
        || head.contains("verify you are human")
        || head.contains("performing security verification")
    {
        return "challenge";
    }
    ""
}

/// Decode a JSON-serialized string eval result (`"…html…"`) back to its text.
fn decode_html_eval(raw: &str) -> String {
    serde_json::from_str::<String>(raw)
        .unwrap_or_else(|_| raw.trim_matches('"').to_string())
}

fn finish_search_page(mut page: NepuPage, url: String, query: &str) -> NepuPage {
    page.url = url;
    page.kind = "listing".to_string();
    if page.title.trim().is_empty() {
        page.title = format!("Search: {query}");
    }
    page
}

/// Fetch the canonical NEPU search page (`GET /search/<query>`) through the
/// host and parse it. Navigates, waits for Cloudflare readiness, then parses the
/// page's HTML in Rust ([`parse_search_page_html`]); when that yields no rows it
/// falls back to the page's own structured `__nepuBrowse()` parser, so a real
/// listing is never mis-reported as empty. A Cloudflare block is surfaced as an
/// honest transient error (never a false empty result).
pub fn search_page_with(
    host: &mut dyn ResolverHost,
    query: &str,
    base_url: &str,
    to: &Timeouts,
) -> Result<NepuPage, String> {
    let url = search_url(base_url, query)?;
    host.navigate(&url)?;
    wait_ready(host, to)?;

    // 1. Parse the page's own HTML in Rust.
    if let Ok(raw) = host.eval("document.documentElement.outerHTML", to.eval) {
        let html = decode_html_eval(&raw);
        if !html.is_empty() {
            let kind = block_kind_in_html(&html);
            if !kind.is_empty() {
                return Err(block_page_error(kind));
            }
            let page = parse_search_page_html(&html, &url);
            if !page.items.is_empty() {
                return Ok(finish_search_page(page, url, query));
            }
        }
    }

    // 2. Fall back to the injected structured parser (same DOM, JSON contract).
    let v = browse_value_at(host, to)?;
    let page = page_from_value(&v, &url);
    Ok(finish_search_page(page, url, query))
}

/// Poll `__nepuBrowse()` until the page reports content (or ~10 s), returning
/// the last browse JSON value. Assumes the host is already navigated + ready.
fn browse_value_at(host: &mut dyn ResolverHost, to: &Timeouts) -> Result<Value, String> {
    let start = Instant::now();
    let mut result: Value;
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        let raw = host.eval(browse_js(), to.eval)?;
        let v: Value =
            serde_json::from_str(&raw).map_err(|e| format!("parse browse result: {e}"))?;
        if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
            return Err(v
                .get("error")
                .and_then(|s| s.as_str())
                .unwrap_or("browse failed")
                .to_string());
        }
        if v.get("blocked").and_then(|b| b.as_bool()).unwrap_or(false) {
            let kind = v.get("block_kind").and_then(|k| k.as_str()).unwrap_or("");
            return Err(block_page_error(kind));
        }
        let kind = v.get("kind").and_then(|s| s.as_str()).unwrap_or("");
        let items = v.get("items").and_then(|a| a.as_array()).map(|a| a.len()).unwrap_or(0);
        let streams = v
            .get("streams")
            .and_then(|a| a.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let seasons = v
            .get("seasons")
            .and_then(|a| a.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let complete =
            items > 0 || streams > 0 || seasons > 0 || kind == "detail" || kind == "series";
        result = v;
        if complete || start.elapsed() > Duration::from_secs(10) || attempts > 40 {
            break;
        }
        // A just-navigated page can be briefly DOM-empty while its listing
        // renders. Poll tightly (150 ms) so the wait is the page's own latency,
        // not this settle sleep. Bounded by the 10 s / 40-attempt guards above.
        std::thread::sleep(Duration::from_millis(DEFAULT_POLL_MS));
    }
    Ok(result)
}

#[cfg(test)]
mod html_parse_tests {
    use super::*;
    use serde_json::json;

    const LISTING_HTML: &str = include_str!("nepu_listing_fixture.html");
    const SERIES_HTML: &str = include_str!("nepu_series_fixture.html");

    fn fast_timeouts() -> Timeouts {
        Timeouts {
            ready: Duration::from_secs(2),
            op: Duration::from_secs(2),
            poll: Duration::ZERO,
            eval: Duration::from_secs(1),
        }
    }

    fn ready_ok() -> String {
        json!({"ready": true, "blocked": false, "kind": "", "title": "", "href": ""}).to_string()
    }

    #[test]
    fn listing_fixture_has_the_card_contract_markers() {
        for needle in [
            r#"class="list-movie""#,
            r#"class="list-media""#,
            r#"class="media-cover""#,
            r#"class="list-title""#,
            r#"class="list-year""#,
            r#"class="quality""#,
            r#"class="imdb""#,
            "background-image: url(",
        ] {
            assert!(LISTING_HTML.contains(needle), "fixture missing {needle}");
        }
    }

    #[test]
    fn parse_listing_html_reads_cards_absolutizes_and_drops_nav() {
        let items = parse_listing_html(LISTING_HTML, "https://nepu.us/movies");
        assert_eq!(items.len(), 2, "the nav anchor must be dropped: {items:?}");
        assert_eq!(items[0].title, "Spider-Man: Across the Spider-Verse");
        assert_eq!(items[0].year, "2023");
        assert_eq!(items[0].quality, "Full HD");
        assert_eq!(items[0].rating, "8.4");
        assert_eq!(
            items[0].href,
            "https://nepu.us/movie/spider-man-across-the-spider-verse-2023"
        );
        assert_eq!(
            items[0].poster_url,
            "https://image.tmdb.org/t/p/w300/8Vt6mWEReuy4Of61Lnj5Xj704m8.jpg"
        );
        assert_eq!(items[1].title, "Dune: Part Two");
        assert_eq!(items[1].year, "2024");
        assert_eq!(items[1].quality, "Ultra HD");
        assert_eq!(items[1].rating, "8.2");
        // The bare (unquoted) url(...) form is parsed too.
        assert_eq!(
            items[1].poster_url,
            "https://image.tmdb.org/t/p/w300/1pdfLvkbY9ohJlCjQH2CZjjYVvJ.jpg"
        );
    }

    #[test]
    fn parse_listing_html_handles_shows_style_caption_title() {
        let html = r#"<div class="list-movie">
            <a class="list-media" href="/show/severance">Full HD 8.4</a>
            <div class="list-caption"><a href="/show/severance">Severance</a><div class="list-year">2022</div></div>
        </div>"#;
        let items = parse_listing_html(html, "https://nepu.us/shows");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Severance");
        assert_eq!(items[0].year, "2022");
        assert_eq!(items[0].href, "https://nepu.us/show/severance");
    }

    #[test]
    fn parse_listing_html_drops_junk_and_dedupes() {
        let html = r#"<div class="list-movie"><a class="list-media" href="/genre/action">x</a></div>
                      <div class="list-movie"><a class="list-media" href="/movie/a">A</a></div>
                      <div class="list-movie"><a class="list-media" href="/movie/a">A dup</a></div>"#;
        let items = parse_listing_html(html, "https://nepu.us");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].href, "https://nepu.us/movie/a");
    }

    #[test]
    fn parse_search_page_sets_kind_next_and_categories() {
        let page = parse_search_page_html(LISTING_HTML, "https://nepu.us/search/dune");
        assert_eq!(page.kind, "listing");
        assert!(page.title.is_empty());
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.next_page, "https://nepu.us/movies?filter=[]&page=2");
        assert_eq!(page.categories.len(), 6);
    }

    #[test]
    fn block_kind_in_html_classifies_cloudflare_pages() {
        assert_eq!(
            block_kind_in_html(
                "<html><title>nepu.us | 1015: You are being rate limited</title></html>"
            ),
            "ratelimit"
        );
        assert_eq!(
            block_kind_in_html("<html><title>Just a moment...</title></html>"),
            "challenge"
        );
        assert_eq!(block_kind_in_html(LISTING_HTML), "");
    }

    #[test]
    fn series_fixture_pins_the_seasons_contract() {
        assert!(SERIES_HTML.contains(r#"class="seasons""#));
        assert!(SERIES_HTML.contains(r##"href="#season-1""##));
        assert!(SERIES_HTML.contains(r#"class="episodes tab-content""#));
        assert!(SERIES_HTML.contains(r#"class="episode""#));
        assert!(SERIES_HTML.contains(r#"class="name""#));
        assert_eq!(SERIES_HTML.matches("/season/1/episode/").count(), 3);
        assert_eq!(SERIES_HTML.matches("/season/2/episode/").count(), 3);
    }

    // ---- search_page_with over a scripted host ----------------------------

    struct HtmlHost {
        ready: String,
        html: String,
        browse: Option<String>,
        outerhtml_calls: usize,
    }

    impl ResolverHost for HtmlHost {
        fn navigate(&mut self, _url: &str) -> Result<(), String> {
            Ok(())
        }
        fn eval(&mut self, js: &str, _t: Duration) -> Result<String, String> {
            if js.contains("__nepuReady") {
                return Ok(self.ready.clone());
            }
            if js.contains("outerHTML") {
                self.outerhtml_calls += 1;
                return Ok(serde_json::to_string(&self.html).unwrap());
            }
            if js.contains("__nepuBrowse") {
                return Ok(self
                    .browse
                    .clone()
                    .unwrap_or_else(|| json!({"ok": true, "kind": "listing", "items": []}).to_string()));
            }
            Ok("{}".into())
        }
    }

    #[test]
    fn search_page_with_parses_the_rust_html() {
        let mut host = HtmlHost {
            ready: ready_ok(),
            html: LISTING_HTML.to_string(),
            browse: None,
            outerhtml_calls: 0,
        };
        let to = fast_timeouts();
        let page = search_page_with(&mut host, "dune", "https://nepu.us", &to).unwrap();
        assert_eq!(page.kind, "listing");
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.title, "Search: dune");
        assert_eq!(host.outerhtml_calls, 1);
    }

    #[test]
    fn search_page_with_falls_back_to_the_structured_parser() {
        let browse = json!({
            "ok": true, "url": "https://nepu.us/search/x", "title": "", "kind": "listing",
            "items": [{"href":"https://nepu.us/movie/z","title":"Z","year":"2020","poster_url":"","rating":"","quality":""}],
            "streams": [], "seasons": [], "plot": "", "poster_url": "", "year": "", "next_page": ""
        })
        .to_string();
        let mut host = HtmlHost {
            ready: ready_ok(),
            html: "<html>no cards here</html>".to_string(),
            browse: Some(browse),
            outerhtml_calls: 0,
        };
        let to = fast_timeouts();
        let page = search_page_with(&mut host, "z", "https://nepu.us", &to).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "Z");
    }

    #[test]
    fn search_page_with_surfaces_a_block_page() {
        let mut host = HtmlHost {
            ready: ready_ok(),
            html: "<html><title>Just a moment...</title></html>".to_string(),
            browse: None,
            outerhtml_calls: 0,
        };
        let to = fast_timeouts();
        let e = search_page_with(&mut host, "x", "https://nepu.us", &to).unwrap_err();
        assert!(e.starts_with("cloudflare-challenge:"), "{e}");
    }
}
