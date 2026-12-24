//! Domain autofetch + liveness probe (Deliverable: "Sources into Settings" with
//! an autofetch button backed by a cheap OpenRouter model).
//!
//! Streaming sources (NEPU `nepu.us`, Movy `movy.sc`, Cinejoy, …) rotate their
//! front domains when one is taken down. This module asks a cheap LLM (via
//! OpenRouter) for the *current* working domains of a named site, then probes
//! each one over plain HTTP and returns the ones that answer.
//!
//! ## Honesty rules
//! * The suggestion parser is pure and defensive: it only ever yields syntactically
//!   valid **hostnames** (no schemes, paths or prose) — anything else is dropped,
//!   never passed through.
//! * A probe treats ANY HTTP response as "the domain resolves and is alive" (a
//!   `403 Cf-Mitigated: challenge` from Cloudflare included — that means the
//!   site is up but bot-gated, which counts as alive). Only a transport failure
//!   (DNS / refused / TLS / timeout) is "not reachable".
//! * No network is touched by the unit tests; the pure halves are exercised with
//!   fixtures.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
/// Default model when the caller supplies none — the cheap bot the owner asked
/// for.
pub const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";
/// Short timeout for both the LLM call and each domain probe.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// A realistic desktop Chrome UA for the probe (some hosts 403 a bare client).
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// The probe verdict for one candidate domain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DomainStatus {
    pub domain: String,
    /// True when an HTTP response came back (marker: the host is alive).
    pub reachable: bool,
    /// True when the host is alive but behind a Cloudflare challenge
    /// (`403 Cf-Mitigated` / a "Just a moment…" body).
    pub cf_mitigated: bool,
    /// The HTTP status code (0 on a transport failure).
    pub status_code: u16,
    /// A short honest note (the transport error, or "" when reachable).
    #[serde(default)]
    pub note: String,
}

// ---------------------------------------------------------------------------
// Pure hostname parsing / validation
// ---------------------------------------------------------------------------

/// Validate a single candidate as a bare hostname and return it normalised
/// (lower-cased, scheme/path stripped), or `None` when it is not a valid host.
///
/// Rules: only `[a-z0-9.-]`, at least two dot-separated labels, every label
/// non-empty and <= 63 chars, the last label alphabetic and >= 2 chars (a real
/// TLD), total length <= 253. IP-ish / single-token / prose entries are
/// rejected so no fabricated or malformed domain ever reaches the network.
pub fn valid_hostname(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    // Strip a scheme and anything after the authority.
    for pre in ["https://", "http://", "//"] {
        if let Some(rest) = s.strip_prefix(pre) {
            s = rest.to_string();
            break;
        }
    }
    let host = s
        .split(['/', '?', '#', ' '])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    for l in &labels {
        if l.is_empty() || l.len() > 63 {
            return None;
        }
        if l.starts_with('-') || l.ends_with('-') {
            return None;
        }
    }
    let tld = labels.last().unwrap();
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(host)
}

/// Pull the first balanced `{ … }` JSON object out of `text` (the model may wrap
/// it in prose or a ```json fence). Returns the object slice or `None`.
fn first_json_object(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let start = text.find('{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    for i in start..bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse the model's reply text into a de-duplicated, order-preserving list of
/// valid hostnames. Accepts the strict `{"domains":[…]}`
/// shape (also tolerating a bare JSON array or one host per line). Invalid
/// entries are dropped.
pub fn parse_domains(text: &str) -> Vec<String> {
    // Preferred: the JSON object we asked for.
    if let Some(obj) = first_json_object(text) {
        if let Ok(v) = serde_json::from_str::<Value>(obj) {
            if let Some(arr) = v.get("domains").and_then(|d| d.as_array()) {
                return dedupe_hosts(arr.iter().filter_map(|x| x.as_str()));
            }
            // A bare array under any key, or the object itself being an array-ish.
            if let Some(arr) = v.as_array() {
                return dedupe_hosts(arr.iter().filter_map(|x| x.as_str()));
            }
        }
    }
    // Fallback: a top-level JSON array.
    if let Some(a) = text.find('[') {
        if let Some(b) = text.rfind(']') {
            if b > a {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&text[a..=b]) {
                    return dedupe_hosts(arr.iter().filter_map(|x| x.as_str()));
                }
            }
        }
    }
    // Last resort: one candidate per line / comma.
    let mut raw: Vec<&str> = Vec::new();
    for line in text.lines() {
        for part in line.split(',') {
            raw.push(part);
        }
    }
    dedupe_hosts(raw.into_iter())
}

fn dedupe_hosts<'a>(it: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in it {
        if let Some(h) = valid_hostname(s) {
            if !out.iter().any(|x| x == &h) {
                out.push(h);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Network halves
// ---------------------------------------------------------------------------

fn client(timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .user_agent(UA)
        .build()
        .map_err(|e| format!("build http client: {e}"))
}

/// Ask OpenRouter (a cheap model) for the current working domains of
/// `source_name` (e.g. "NEPU", "Movy", "Cinejoy"). `model` defaults to
/// [`DEFAULT_MODEL`] when blank. Returns validated hostnames.
pub fn suggest_domains(
    openrouter_key: &str,
    model: &str,
    source_name: &str,
    current_domain: &str,
) -> Result<Vec<String>, String> {
    let key = openrouter_key.trim();
    if key.is_empty() {
        return Err("openrouter api key is empty".to_string());
    }
    let name = source_name.trim();
    if name.is_empty() {
        return Err("source name is empty".to_string());
    }
    let model = if model.trim().is_empty() { DEFAULT_MODEL } else { model.trim() };
    let cur = current_domain.trim();
    let sys = "You are a network reconnaissance assistant. Answer with STRICT JSON only: \
no prose, no markdown fences. The JSON must be exactly {\"domains\":[\"host.tld\", ...]}.";
    let user = format!(
        "List the current working front-end domains (hostnames only, no scheme/path) for the \
streaming site commonly known as \"{name}\"{}. Include the primary domain first, then any known \
mirrors/aliases that are currently up. If you are unsure, return the domains you are most \
confident about — never invent one. Example shape: {{\"domains\":[\"nepu.us\",\"vr-m.net\"]}}.",
        if cur.is_empty() { String::new() } else { format!(" (its known/previous domain is {cur})") }
    );
    let body = json!({
        "model": model,
        "temperature": 0,
        "max_tokens": 200,
        // The default model is a reasoning model: without this it spends the
        // whole token budget in `reasoning` and returns `content: null`.
        "reasoning": { "enabled": false },
        "messages": [
            {"role": "system", "content": sys},
            {"role": "user", "content": user}
        ]
    });
    let c = client(REQUEST_TIMEOUT)?;
    let resp = c
        .post(OPENROUTER_URL)
        .header("Authorization", format!("Bearer {key}"))
        .header("Content-Type", "application/json")
        .header("HTTP-Referer", "https://github.com/Athny-Source/GalaHub-GPUI")
        .header("X-Title", "GalaHub domain autofetch")
        .json(&body)
        .send()
        .map_err(|e| format!("openrouter request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().map_err(|e| format!("openrouter read body: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "openrouter HTTP {}: {}",
            status.as_u16(),
            text.chars().take(200).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("parse openrouter json: {e}"))?;
    let msg = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .ok_or_else(|| "openrouter reply had no choices".to_string())?;
    // Prefer the assistant content; fall back to the `reasoning` text so a model
    // that ignores the reasoning toggle still yields its JSON (the parser below
    // only takes a balanced object containing `domains`).
    let content = msg
        .get("content")
        .and_then(|c| c.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| msg.get("reasoning").and_then(|c| c.as_str()))
        .ok_or_else(|| "openrouter reply had no message content".to_string())?;
    Ok(parse_domains(content))
}

/// Plain-HTTP liveness probe. ANY HTTP response ⇒ `reachable = true` (the host
/// resolves); a Cloudflare challenge (`403 Cf-Mitigated`, or a "Just a moment…"
/// body) additionally sets `cf_mitigated`. Only a transport error is
/// `reachable = false`.
pub fn probe_domain(domain: &str) -> DomainStatus {
    let host = valid_hostname(domain).unwrap_or_else(|| domain.trim().to_ascii_lowercase());
    let mut st = DomainStatus {
        domain: host.clone(),
        ..Default::default()
    };
    if host.is_empty() {
        st.note = "empty domain".to_string();
        return st;
    }
    let url = format!("https://{host}/");
    let c = match client(PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            st.note = e;
            return st;
        }
    };
    match c
        .get(&url)
        .header("Accept", "text/html,application/xhtml+xml")
        .send()
    {
        Ok(resp) => {
            st.reachable = true;
            st.status_code = resp.status().as_u16();
            let cf_header = resp
                .headers()
                .get("cf-mitigated")
                .and_then(|v| v.to_str().ok())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let body = resp.text().unwrap_or_default();
            let challenge_body = is_challenge_body(&body);
            st.cf_mitigated = (st.status_code == 403 && cf_header) || challenge_body;
        }
        Err(e) => {
            st.reachable = false;
            st.status_code = 0;
            st.note = e.to_string();
        }
    }
    st
}

/// Detect a Cloudflare challenge page body (mirrors the resolver's heuristic).
pub fn is_challenge_body(body: &str) -> bool {
    let h: String = body.chars().take(8000).collect::<String>().to_lowercase();
    h.contains("just a moment")
        || h.contains("checking your browser")
        || h.contains("verify you are human")
        || h.contains("cf-challenge")
        || h.contains("challenge-platform")
        || h.contains("cf-browser-verification")
        || h.contains("performing security verification")
        || h.contains("enable javascript and cookies to continue")
}

/// The full autofetch: ask the model for candidate domains, probe each (plus the
/// caller's current domain), and return the ones that are alive (a
/// Cloudflare-gated host counts as alive). Order: current domain first (when it
/// is alive), then the model's order.
pub fn autofetch_domains(
    openrouter_key: &str,
    model: &str,
    source_name: &str,
    current_domain: &str,
) -> Result<Vec<String>, String> {
    let suggested = suggest_domains(openrouter_key, model, source_name, current_domain)?;
    if suggested.is_empty() {
        return Err(format!(
            "model returned no valid domains for '{source_name}'"
        ));
    }
    let mut candidates: Vec<String> = Vec::new();
    if let Some(cur) = valid_hostname(current_domain) {
        candidates.push(cur);
    }
    for d in suggested {
        if !candidates.iter().any(|x| x == &d) {
            candidates.push(d);
        }
    }
    let mut working: Vec<String> = Vec::new();
    for d in candidates {
        let st = probe_domain(&d);
        if st.reachable && !working.iter().any(|x| x == &st.domain) {
            working.push(st.domain);
        }
    }
    Ok(working)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_hostname_accepts_rejects_and_normalises() {
        assert_eq!(valid_hostname("nepu.us").as_deref(), Some("nepu.us"));
        assert_eq!(valid_hostname("  NEPU.US  ").as_deref(), Some("nepu.us"));
        assert_eq!(valid_hostname("https://movy.sc/watch").as_deref(), Some("movy.sc"));
        assert_eq!(valid_hostname("http://vr-m.net/").as_deref(), Some("vr-m.net"));
        assert_eq!(valid_hostname("sub.domain.co.uk").as_deref(), Some("sub.domain.co.uk"));
        // Rejected: prose, single tokens, schemes-only, bad TLD, spaces, IP-ish.
        for bad in ["", "   ", "nepu", "a.b.c.d.e/f", "http://", "not a domain", "1.2.3.4", "x.", ".com", "-nepu.us", "nepu.us-", "nepu..us"] {
            assert!(valid_hostname(bad).is_none(), "{bad:?} must be rejected");
        }
        // A two-char alphabetic TLD is fine; a numeric one is not.
        assert_eq!(valid_hostname("ok.io").as_deref(), Some("ok.io"));
        assert!(valid_hostname("site.123").is_none());
    }

    #[test]
    fn parse_domains_reads_the_strict_json_shape() {
        let t = r#"{"domains": ["nepu.us", "https://vr-m.net/x", "garbage!!", "nepu.us"]}"#;
        assert_eq!(parse_domains(t), vec!["nepu.us", "vr-m.net"]);
    }

    #[test]
    fn parse_domains_handles_fences_prose_and_bare_arrays() {
        let fenced = "Sure! Here you go:\n```json\n{\"domains\":[\"movy.sc\",\"cinejoy.to\"]}\n```";
        assert_eq!(parse_domains(fenced), vec!["movy.sc", "cinejoy.to"]);
        let bare = r#"["a.com", "b.io"]"#;
        assert_eq!(parse_domains(bare), vec!["a.com", "b.io"]);
        // Line fallback when the model ignores the JSON instruction.
        let lines = "nepu.us\nvr-m.net\nnot a domain";
        assert_eq!(parse_domains(lines), vec!["nepu.us", "vr-m.net"]);
        // Nothing valid → empty (never a fabricated domain).
        assert!(parse_domains("I cannot help with that.").is_empty());
    }

    #[test]
    fn challenge_body_detection() {
        assert!(is_challenge_body("<title>Just a moment...</title>"));
        assert!(is_challenge_body("Enable JavaScript and cookies to continue"));
        assert!(is_challenge_body("<div id=\"challenge-platform\"></div>"));
        assert!(!is_challenge_body("<html>Welcome to NEPU</html>"));
    }

    #[test]
    fn domain_status_serde_roundtrip() {
        let st = DomainStatus {
            domain: "nepu.us".into(),
            reachable: true,
            cf_mitigated: true,
            status_code: 403,
            note: String::new(),
        };
        let j = serde_json::to_string(&st).unwrap();
        let back: DomainStatus = serde_json::from_str(&j).unwrap();
        assert_eq!(st, back);
    }

    #[test]
    fn empty_key_is_an_honest_error_before_any_network() {
        assert!(suggest_domains("", "m", "NEPU", "nepu.us").is_err());
        assert!(suggest_domains("k", "m", "  ", "nepu.us").is_err());
    }
}
