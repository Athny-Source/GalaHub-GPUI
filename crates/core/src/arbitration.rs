//! `arbitration` — automatic download source arbitration.
//!
//! Tauri-free port of the arbitration design in
//! `docs/design/DOWNLOAD-ARBITRATION.md`, following the owner's resolved
//! decisions (2026-12-23):
//!
//! 1. **Quality first, never below 1080p.** Ranking keys on the quality bucket
//!    (4K/2160 > 1080p) *first*; within the highest bucket the fastest measured
//!    lane wins. Candidates below 1080p are dropped whenever any >=1080p
//!    candidate exists; if none is >=1080p the job fails honestly with the
//!    offered list (no silent downgrade).
//! 2. **Whole season, one episode at a time.** A season expands to an ordered
//!    episode list; episodes run strictly sequentially — episode N+1 may only
//!    start once episode N is done/failed — and arbitration is re-run per
//!    episode (a lane may change between episodes). Never parallel.
//! 3. **NEPU is the last fallback**, with no confirmation prompt, but a
//!    slow-lane flag when the estimated time at the measured speed exceeds 60
//!    minutes.
//!
//! The module is deliberately pure/self-contained: no Tauri glue. The only I/O
//! surfaces are the SQLite `source_speed` table (exercised in tests on an
//! in-memory DB) and the [`RangeFetcher`] trait (faked in tests; a blocking
//! reqwest implementation is provided for the real world).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::writes::{self, WriteGate};

/// Honest refusal returned by the ungated arbitration write doors.
pub const WRITE_GATE_MSG: &str =
    "arbitration writes require the write gate (use upsert_sample_gated / \
     mark_failure_gated / penalize_lane_gated / probe_and_record_gated / \
     apply_failover_gated)";

/// The single arbitration write door: refuse when the gate is closed,
/// otherwise set a 5 s busy timeout and (for a file-backed connection) take the
/// backup the `writes` module guarantees before the first mutation.
fn gate_and_backup(conn: &Connection, gate: &WriteGate) -> Result<(), String> {
    if !gate.is_allowed() {
        return Err(WRITE_GATE_MSG.to_string());
    }
    let _ = conn.busy_timeout(Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| format!("arbitration backup: {e}"))?;
    }
    Ok(())
}

/// EWMA smoothing factor for the `source_speed` table: `new = 0.7*old +
/// 0.3*measured`. The first sample seeds the average (no history to smooth).
pub const EWMA_ALPHA: f64 = 0.3;

/// Cooldown applied by [`mark_failure`] / [`penalize_lane`] after errors, HTTP
/// 429 or a stall — 10 minutes, per the design note.
pub const PENALTY_SECS: i64 = 600;

/// Estimate (seconds) above which a lane is flagged "slow" (amber chip).
pub const SLOW_LANE_SECS: f64 = 3600.0;

/// Default probe size: read the first ~3 MiB of a media segment.
pub const PROBE_BYTES: usize = 3 * 1024 * 1024;

/// Probe timeout: abort a ranged GET after ~2 s.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Priors from the 2026-12-22 measurements, used when a lane has never been
/// probed (unknown lanes stay `0.0` and *must* be probed — never assumed fast).
pub const PRIOR_CINEJOY: f64 = 4.8;
pub const PRIOR_MOVY: f64 = 4.7;
pub const PRIOR_NEPU: f64 = 0.57;

// ---------------------------------------------------------------------------
// Candidate model
// ---------------------------------------------------------------------------

/// The download source (client). NEPU is the always-available last fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    Nepu,
    Cinejoy,
    Movy,
    /// Any other / future source (Stremio addons, direct HTTP, …).
    Other(String),
}

impl SourceKind {
    /// The stable lowercase token stored in the `source_speed` table.
    pub fn as_str(&self) -> &str {
        match self {
            SourceKind::Nepu => "nepu",
            SourceKind::Cinejoy => "cinejoy",
            SourceKind::Movy => "movy",
            SourceKind::Other(s) => s.as_str(),
        }
    }

    /// Parse a stored token back to a [`SourceKind`].
    pub fn from_token(token: &str) -> SourceKind {
        match token.to_ascii_lowercase().as_str() {
            "nepu" => SourceKind::Nepu,
            "cinejoy" => SourceKind::Cinejoy,
            "movy" => SourceKind::Movy,
            other => SourceKind::Other(other.to_string()),
        }
    }

    /// True for the NEPU fallback (which never ranks ahead of a non-NEPU
    /// candidate in the same or a better quality bucket).
    pub fn is_nepu(&self) -> bool {
        matches!(self, SourceKind::Nepu)
    }
}

impl fmt::Display for SourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A quality tier. Ordered best (4K/2160) → worst (SD). The 1080p tier is the
/// hard floor: nothing below it is ever chosen while a >=1080p option exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    /// 4K / 2160p (includes HDR labels).
    Uhd2160,
    Hd1080,
    Hd720,
    Sd,
}

impl Quality {
    /// Monotone rank (higher = better).
    pub fn rank(self) -> u8 {
        match self {
            Quality::Uhd2160 => 3,
            Quality::Hd1080 => 2,
            Quality::Hd720 => 1,
            Quality::Sd => 0,
        }
    }

    /// Short human label used in honest failure messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Quality::Uhd2160 => "4K",
            Quality::Hd1080 => "1080p",
            Quality::Hd720 => "720p",
            Quality::Sd => "SD",
        }
    }

    /// True when the tier meets the 1080p floor.
    pub fn meets_floor(self) -> bool {
        self.rank() >= Quality::Hd1080.rank()
    }

    /// Parse a quality from a label string (e.g. `"4K HDR"`, `"2160p"`,
    /// `"1080p"`, `"720p"`, `"480p"`). Case-insensitive; `None` when the label
    /// carries no recognisable tier (so an unknown label is never silently
    /// promoted or demoted).
    pub fn from_label(label: &str) -> Option<Quality> {
        let l = label.to_ascii_lowercase();
        if l.contains("2160") || l.contains("4k") || l.contains("uhd") {
            Some(Quality::Uhd2160)
        } else if l.contains("1080") {
            Some(Quality::Hd1080)
        } else if l.contains("720") {
            Some(Quality::Hd720)
        } else if l.contains("480") || l.contains("576") || l.contains("sd") {
            Some(Quality::Sd)
        } else {
            None
        }
    }
}

impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One download candidate produced by a source resolver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub source: SourceKind,
    pub lane: String,
    pub quality: Quality,
    pub url: String,
    /// Optional byte size hint (drives the slow-lane ETA).
    pub size_hint: Option<u64>,
}

impl Candidate {
    /// `"1080p on cinejoy/polaris"` — used in the honest failure list.
    pub fn label(&self) -> String {
        format!("{} on {}/{}", self.quality.as_str(), self.source.as_str(), self.lane)
    }
}

// ---------------------------------------------------------------------------
// source_speed table
// ---------------------------------------------------------------------------

/// One `source_speed` row.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceSpeed {
    pub source: String,
    pub lane: String,
    pub ewma_mib_s: f64,
    pub samples: i64,
    pub last_probe: i64,
    /// Unix seconds until which this lane is in cooldown.
    pub fail_until: i64,
}

/// Create the `source_speed` table if it is missing. Idempotent.
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS source_speed (
            source      TEXT    NOT NULL,
            lane        TEXT    NOT NULL,
            ewma_mib_s  REAL    NOT NULL,
            samples     INTEGER NOT NULL,
            last_probe  INTEGER NOT NULL,
            fail_until  INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (source, lane)
        );",
    )
    .map_err(|e| format!("init source_speed schema: {e}"))
}

/// Load every `source_speed` row.
pub fn load_all(conn: &Connection) -> Result<Vec<SourceSpeed>, String> {
    ensure_schema(conn)?;
    let mut stmt = conn
        .prepare(
            "SELECT source, lane, ewma_mib_s, samples, last_probe, fail_until
               FROM source_speed ORDER BY source ASC, lane ASC",
        )
        .map_err(|e| format!("load source_speed: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(SourceSpeed {
                source: r.get(0)?,
                lane: r.get(1)?,
                ewma_mib_s: r.get(2)?,
                samples: r.get(3)?,
                last_probe: r.get(4)?,
                fail_until: r.get(5)?,
            })
        })
        .map_err(|e| format!("load source_speed: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("load source_speed: {e}"))
}

/// Upsert a freshly measured throughput sample for `(source, lane)`,
/// updating the EWMA and returning the new averaged value.
///
/// First sample (no history) *seeds* the average; every later sample applies
/// `new = 0.7*old + 0.3*measured`. `fail_until` is deliberately preserved (a
/// good sample does not clear an in-force penalty).
///
/// **Ungated — writes nothing.** Use [`upsert_sample_gated`].
pub fn upsert_sample(
    _conn: &Connection,
    _source: &str,
    _lane: &str,
    _measured_mib_s: f64,
    _now: i64,
) -> Result<f64, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`upsert_sample`] — the only door that may write a measured sample.
pub fn upsert_sample_gated(
    conn: &Connection,
    gate: &WriteGate,
    source: &str,
    lane: &str,
    measured_mib_s: f64,
    now: i64,
) -> Result<f64, String> {
    gate_and_backup(conn, gate)?;
    upsert_sample_inner(conn, source, lane, measured_mib_s, now)
}

fn upsert_sample_inner(
    conn: &Connection,
    source: &str,
    lane: &str,
    measured_mib_s: f64,
    now: i64,
) -> Result<f64, String> {
    ensure_schema(conn)?;
    let existing: Option<(f64, i64)> = conn
        .query_row(
            "SELECT ewma_mib_s, samples FROM source_speed WHERE source = ?1 AND lane = ?2",
            params![source, lane],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("read source_speed {source}/{lane}: {e}"))?;

    let (ewma, samples) = match existing {
        Some((old, n)) if n > 0 => (0.7 * old + EWMA_ALPHA * measured_mib_s, n + 1),
        _ => (measured_mib_s, 1),
    };

    conn.execute(
        "INSERT INTO source_speed (source, lane, ewma_mib_s, samples, last_probe, fail_until)
              VALUES (?1, ?2, ?3, ?4, ?5, 0)
         ON CONFLICT(source, lane) DO UPDATE SET
              ewma_mib_s = excluded.ewma_mib_s,
              samples    = excluded.samples,
              last_probe = excluded.last_probe",
        params![source, lane, ewma, samples, now],
    )
    .map_err(|e| format!("upsert source_speed {source}/{lane}: {e}"))?;

    Ok(ewma)
}

/// Penalise a lane for [`PENALTY_SECS`] (`fail_until = now + 600`). Inserts a
/// zeroed row when the lane has never been seen.
///
/// **Ungated — writes nothing.** Use [`mark_failure_gated`] /
/// [`penalize_lane_gated`].
pub fn mark_failure(
    _conn: &Connection,
    _source: &str,
    _lane: &str,
    _now: i64,
) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`mark_failure`] — the only door that may penalise a lane.
pub fn mark_failure_gated(
    conn: &Connection,
    gate: &WriteGate,
    source: &str,
    lane: &str,
    now: i64,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    penalize_lane_inner(conn, source, lane, now)
}

/// Alias of [`mark_failure`] — penalise a lane for 10 minutes.
///
/// **Ungated — writes nothing.** Use [`penalize_lane_gated`].
pub fn penalize_lane(
    _conn: &Connection,
    _source: &str,
    _lane: &str,
    _now: i64,
) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`penalize_lane`].
pub fn penalize_lane_gated(
    conn: &Connection,
    gate: &WriteGate,
    source: &str,
    lane: &str,
    now: i64,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    penalize_lane_inner(conn, source, lane, now)
}

fn penalize_lane_inner(
    conn: &Connection,
    source: &str,
    lane: &str,
    now: i64,
) -> Result<(), String> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO source_speed (source, lane, ewma_mib_s, samples, last_probe, fail_until)
              VALUES (?1, ?2, 0.0, 0, 0, ?3)
         ON CONFLICT(source, lane) DO UPDATE SET fail_until = excluded.fail_until",
        params![source, lane, now + PENALTY_SECS],
    )
    .map_err(|e| format!("penalize source_speed {source}/{lane}: {e}"))?;
    Ok(())
}

/// True when `(source, lane)` is in cooldown at time `now`. Unknown lanes are
/// never penalised.
pub fn is_penalised(
    conn: &Connection,
    source: &str,
    lane: &str,
    now: i64,
) -> Result<bool, String> {
    ensure_schema(conn)?;
    let fail_until: Option<i64> = conn
        .query_row(
            "SELECT fail_until FROM source_speed WHERE source = ?1 AND lane = ?2",
            params![source, lane],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("read penalty {source}/{lane}: {e}"))?;
    Ok(fail_until.map(|f| f > now).unwrap_or(false))
}

// ---------------------------------------------------------------------------
// Ranking
// ---------------------------------------------------------------------------

/// Ranking failure. Both variants surface the offered candidates honestly
/// (never a silent downgrade).
#[derive(Debug, Clone, PartialEq)]
pub enum ArbitrationError {
    /// No candidate at or above the 1080p floor; `offered` lists what existed.
    NoHdSource { offered: Vec<String> },
    /// The candidate list was empty.
    NoCandidates,
}

impl fmt::Display for ArbitrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArbitrationError::NoHdSource { offered } => {
                if offered.is_empty() {
                    write!(f, "no 1080p source found — candidates: none")
                } else {
                    write!(f, "no 1080p source found — candidates: {}", offered.join(", "))
                }
            }
            ArbitrationError::NoCandidates => write!(f, "no download candidates offered"),
        }
    }
}

impl std::error::Error for ArbitrationError {}

fn speed_map(speeds: &[SourceSpeed]) -> HashMap<(String, String), &SourceSpeed> {
    speeds
        .iter()
        .map(|s| ((s.source.clone(), s.lane.clone()), s))
        .collect()
}

/// Order candidates best-first:
///
/// 1. **Quality bucket** (highest first).
/// 2. Within a bucket: non-penalised before penalised.
/// 3. Then non-NEPU before NEPU (NEPU never outranks a non-NEPU candidate in the
///    same bucket).
/// 4. Then fastest EWMA first (`0.0` for unknown → probed, never assumed fast).
///
/// Returns an error when nothing reaches the 1080p floor (with the offered
/// list), or when the candidate list is empty.
pub fn rank_candidates(
    candidates: &[Candidate],
    speeds: &[SourceSpeed],
    now: i64,
) -> Result<Vec<Candidate>, ArbitrationError> {
    if candidates.is_empty() {
        return Err(ArbitrationError::NoCandidates);
    }

    let has_hd = candidates.iter().any(|c| c.quality.meets_floor());
    if !has_hd {
        return Err(ArbitrationError::NoHdSource {
            offered: candidates.iter().map(Candidate::label).collect(),
        });
    }

    let map = speed_map(speeds);
    let speed_of = |c: &Candidate| map.get(&(c.source.as_str().to_string(), c.lane.clone()));

    let mut kept: Vec<Candidate> = candidates
        .iter()
        .filter(|c| c.quality.meets_floor())
        .cloned()
        .collect();

    kept.sort_by(|a, b| {
        // 1. Quality bucket, higher first.
        match b.quality.rank().cmp(&a.quality.rank()) {
            Ordering::Equal => {}
            ord => return ord,
        }
        let sa = speed_of(a);
        let sb = speed_of(b);
        // 2. Penalised lanes last within their bucket.
        let pa = sa.map(|s| s.fail_until > now).unwrap_or(false);
        let pb = sb.map(|s| s.fail_until > now).unwrap_or(false);
        match pa.cmp(&pb) {
            Ordering::Equal => {}
            ord => return ord,
        }
        // 3. Non-NEPU before NEPU.
        match a.source.is_nepu().cmp(&b.source.is_nepu()) {
            Ordering::Equal => {}
            ord => return ord,
        }
        // 4. Fastest EWMA first (unknown = 0.0).
        let ea = sa.map(|s| s.ewma_mib_s).unwrap_or(0.0);
        let eb = sb.map(|s| s.ewma_mib_s).unwrap_or(0.0);
        eb.partial_cmp(&ea).unwrap_or(Ordering::Equal)
    });

    Ok(kept)
}

/// The seeded prior throughput (MiB/s) for a source before it has ever been
/// probed. Unknown sources return `0.0` (must be probed).
pub fn prior_mib_s(source: &SourceKind) -> f64 {
    match source {
        SourceKind::Cinejoy => PRIOR_CINEJOY,
        SourceKind::Movy => PRIOR_MOVY,
        SourceKind::Nepu => PRIOR_NEPU,
        SourceKind::Other(_) => 0.0,
    }
}

// ---------------------------------------------------------------------------
// Micro-probe
// ---------------------------------------------------------------------------

/// Outcome of a single ranged GET: the bytes read and how long it took.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub bytes: u64,
    pub elapsed: Duration,
}

/// Fetch the first `max_bytes` bytes of a URL with a byte-range GET. Real
/// implementations must cap the read and time it honestly; failures return a
/// descriptive `Err`.
pub trait RangeFetcher {
    fn fetch_range(&self, url: &str, max_bytes: usize) -> Result<Probe, String>;
}

/// Measured throughput in MiB/s. `None` when the elapsed time is non-positive
/// (nothing measurable happened — honest "unknown", not a fake number).
pub fn mib_per_sec(bytes: u64, elapsed: Duration) -> Option<f64> {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 || !secs.is_finite() {
        return None;
    }
    Some(bytes as f64 / (1024.0 * 1024.0) / secs)
}

/// Probe `url` through `fetcher` and return the measured MiB/s, or an honest
/// `Err` (network failure, empty read, zero elapsed).
pub fn probe_speed(
    fetcher: &dyn RangeFetcher,
    url: &str,
    max_bytes: usize,
) -> Result<f64, String> {
    let p = fetcher.fetch_range(url, max_bytes)?;
    mib_per_sec(p.bytes, p.elapsed).ok_or_else(|| "probe measured zero elapsed time".to_string())
}

/// Like [`probe_speed`] but ignores any failure (`None`), for a best-effort
/// caller that just wants a number when one is available.
pub fn probe_speed_opt(fetcher: &dyn RangeFetcher, url: &str, max_bytes: usize) -> Option<f64> {
    probe_speed(fetcher, url, max_bytes).ok()
}

/// Probe a candidate and persist the outcome: a measured sample updates the
/// EWMA, a failure penalises the lane for 10 minutes. Returns the measured
/// MiB/s on success.
///
/// **Ungated — writes nothing.** Use [`probe_and_record_gated`].
pub fn probe_and_record(
    _conn: &Connection,
    _fetcher: &dyn RangeFetcher,
    _candidate: &Candidate,
    _max_bytes: usize,
    _now: i64,
) -> Result<f64, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`probe_and_record`] — the only door that may record a probe result.
pub fn probe_and_record_gated(
    conn: &Connection,
    gate: &WriteGate,
    fetcher: &dyn RangeFetcher,
    candidate: &Candidate,
    max_bytes: usize,
    now: i64,
) -> Result<f64, String> {
    gate_and_backup(conn, gate)?;
    probe_and_record_inner(conn, fetcher, candidate, max_bytes, now)
}

fn probe_and_record_inner(
    conn: &Connection,
    fetcher: &dyn RangeFetcher,
    candidate: &Candidate,
    max_bytes: usize,
    now: i64,
) -> Result<f64, String> {
    match probe_speed(fetcher, &candidate.url, max_bytes) {
        Ok(speed) => {
            upsert_sample_inner(conn, candidate.source.as_str(), &candidate.lane, speed, now)?;
            Ok(speed)
        }
        Err(e) => {
            penalize_lane_inner(conn, candidate.source.as_str(), &candidate.lane, now)?;
            Err(e)
        }
    }
}

/// The real [`RangeFetcher`]: a blocking reqwest GET with a `Range` header,
/// a 2 s timeout and a hard read cap.
pub struct ReqwestRangeFetcher {
    client: reqwest::blocking::Client,
}

impl ReqwestRangeFetcher {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(PROBE_TIMEOUT)
            .connect_timeout(PROBE_TIMEOUT)
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            )
            .build()
            .map_err(|e| format!("probe http client: {e}"))?;
        Ok(Self { client })
    }
}

impl RangeFetcher for ReqwestRangeFetcher {
    fn fetch_range(&self, url: &str, max_bytes: usize) -> Result<Probe, String> {
        if max_bytes == 0 {
            return Err("probe byte count must be > 0".into());
        }
        let end = max_bytes - 1;
        let started = Instant::now();
        let resp = self
            .client
            .get(url)
            .header("Range", format!("bytes=0-{end}"))
            .send()
            .map_err(|e| format!("probe GET {url}: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("probe GET {url}: HTTP {}", resp.status().as_u16()));
        }
        // Read at most `max_bytes` even if the server ignores the Range header.
        let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
        resp.take(max_bytes as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("probe read {url}: {e}"))?;
        Ok(Probe {
            bytes: buf.len() as u64,
            elapsed: started.elapsed(),
        })
    }
}

// ---------------------------------------------------------------------------
// Failover policy
// ---------------------------------------------------------------------------

/// Mid-flight failover policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FailoverPolicy {
    /// Maximum source switches per job before failing honestly.
    pub max_switches: u8,
    /// Switch when observed throughput is under this fraction of the estimate.
    pub speed_floor_ratio: f64,
    /// Switch when a gap between progress samples exceeds this many seconds.
    pub stall_secs: u64,
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self {
            max_switches: 3,
            speed_floor_ratio: 0.4,
            stall_secs: 20,
        }
    }
}

/// Why a switch was decided.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SwitchReason {
    /// HTTP 429 / rate-limited.
    RateLimited,
    /// No progress for longer than the stall threshold.
    Stalled,
    /// Throughput under the fraction of the estimate.
    SlowThroughput {
        observed_mib_s: f64,
        estimate_mib_s: f64,
    },
}

/// Decision from [`should_switch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FailoverDecision {
    Keep,
    Switch(SwitchReason),
}

/// A mid-flight observation sample for [`should_switch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Observation {
    pub observed_mib_s: f64,
    pub estimate_mib_s: f64,
    pub rate_limited: bool,
    pub stalled_secs: u64,
}

/// Decide whether to switch away from the current lane. Switch when the lane is
/// rate-limited (429) or stalled, or when the observed throughput is strictly
/// under `speed_floor_ratio` of the estimate.
pub fn should_switch(policy: &FailoverPolicy, obs: &Observation) -> FailoverDecision {
    if obs.rate_limited {
        return FailoverDecision::Switch(SwitchReason::RateLimited);
    }
    if obs.stalled_secs >= policy.stall_secs {
        return FailoverDecision::Switch(SwitchReason::Stalled);
    }
    if obs.estimate_mib_s > 0.0
        && obs.observed_mib_s < policy.speed_floor_ratio * obs.estimate_mib_s
    {
        return FailoverDecision::Switch(SwitchReason::SlowThroughput {
            observed_mib_s: obs.observed_mib_s,
            estimate_mib_s: obs.estimate_mib_s,
        });
    }
    FailoverDecision::Keep
}

/// Failover bookkeeping: the index of the current candidate in the ranked list
/// and how many switches have been used.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FailoverState {
    pub index: usize,
    pub switches: u8,
}

impl Default for FailoverState {
    fn default() -> Self {
        Self { index: 0, switches: 0 }
    }
}

impl FailoverState {
    /// The currently-selected candidate, if any.
    pub fn current<'a>(&self, ranked: &'a [Candidate]) -> Option<&'a Candidate> {
        ranked.get(self.index)
    }
}

/// Failover failure.
#[derive(Debug, Clone, PartialEq)]
pub enum FailoverError {
    /// The switch cap was hit — fail the job honestly.
    MaxSwitchesReached { switches: u8 },
    /// No further ranked candidate to fall back to.
    NoMoreCandidates,
    /// A DB error while penalising the failed lane.
    Db(String),
}

impl fmt::Display for FailoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FailoverError::MaxSwitchesReached { switches } => {
                write!(f, "max source switches reached ({switches})")
            }
            FailoverError::NoMoreCandidates => write!(f, "no further candidate to switch to"),
            FailoverError::Db(e) => write!(f, "failover db error: {e}"),
        }
    }
}

impl std::error::Error for FailoverError {}

/// Penalise the current lane for 10 minutes and advance to the next ranked
/// candidate. Returns the new candidate, or an honest error once the switch cap
/// is reached or the list is exhausted.
///
/// **Ungated — writes nothing.** Use [`apply_failover_gated`].
pub fn apply_failover(
    _conn: &Connection,
    _policy: &FailoverPolicy,
    _state: &mut FailoverState,
    _ranked: &[Candidate],
    _now: i64,
) -> Result<Candidate, FailoverError> {
    Err(FailoverError::Db(WRITE_GATE_MSG.to_string()))
}

/// Gated [`apply_failover`].
pub fn apply_failover_gated(
    conn: &Connection,
    gate: &WriteGate,
    policy: &FailoverPolicy,
    state: &mut FailoverState,
    ranked: &[Candidate],
    now: i64,
) -> Result<Candidate, FailoverError> {
    if !gate.is_allowed() {
        return Err(FailoverError::Db(WRITE_GATE_MSG.to_string()));
    }
    let _ = conn.busy_timeout(Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| FailoverError::Db(format!("arbitration backup: {e}")))?;
    }
    apply_failover_inner(conn, policy, state, ranked, now)
}

fn apply_failover_inner(
    conn: &Connection,
    policy: &FailoverPolicy,
    state: &mut FailoverState,
    ranked: &[Candidate],
    now: i64,
) -> Result<Candidate, FailoverError> {
    let current = ranked
        .get(state.index)
        .ok_or(FailoverError::NoMoreCandidates)?;
    // Penalise the lane we are abandoning (whether or not we can still switch).
    penalize_lane_inner(conn, current.source.as_str(), &current.lane, now)
        .map_err(FailoverError::Db)?;

    if state.switches >= policy.max_switches {
        return Err(FailoverError::MaxSwitchesReached {
            switches: state.switches,
        });
    }
    state.switches += 1;
    state.index += 1;
    ranked
        .get(state.index)
        .cloned()
        .ok_or(FailoverError::NoMoreCandidates)
}

// ---------------------------------------------------------------------------
// Sequential season plan
// ---------------------------------------------------------------------------

/// One episode reference within a season job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub season: u32,
    pub episode: u32,
}

impl Episode {
    pub fn new(season: u32, episode: u32) -> Self {
        Self { season, episode }
    }

    /// `"S01E03"`.
    pub fn label(&self) -> String {
        format!("S{:02}E{:02}", self.season, self.episode)
    }
}

/// Per-episode state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeState {
    Pending,
    Running,
    Done,
    Failed,
}

/// Season failure modes.
#[derive(Debug, Clone, PartialEq)]
pub enum SeasonError {
    /// [`SeasonPlan::start_next`] called while an episode is still running.
    AlreadyRunning,
    /// Every episode is terminal.
    NoMoreEpisodes,
}

impl fmt::Display for SeasonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SeasonError::AlreadyRunning => write!(f, "an episode is already running"),
            SeasonError::NoMoreEpisodes => write!(f, "no more episodes to start"),
        }
    }
}

impl std::error::Error for SeasonError {}

/// Pure sequential season state machine. Exactly one episode runs at a time and
/// episodes start strictly in order — episode N+1 may not start until episode N
/// is done/failed. Arbitration is re-run per episode (the plan holds no lane, so
/// a lane may change between episodes).
#[derive(Debug, Clone)]
pub struct SeasonPlan {
    episodes: Vec<Episode>,
    states: Vec<EpisodeState>,
    current: Option<usize>,
}

impl SeasonPlan {
    /// Build an ordered plan from an ordered episode list.
    pub fn new(episodes: Vec<Episode>) -> Self {
        let states = vec![EpisodeState::Pending; episodes.len()];
        Self {
            episodes,
            states,
            current: None,
        }
    }

    pub fn episodes(&self) -> &[Episode] {
        &self.episodes
    }

    pub fn len(&self) -> usize {
        self.episodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.episodes.is_empty()
    }

    /// The index of the running episode, if any.
    pub fn current(&self) -> Option<usize> {
        self.current
    }

    /// True while an episode is running (guards sequential exclusivity).
    pub fn is_running(&self) -> bool {
        self.current.is_some()
    }

    pub fn state(&self, index: usize) -> Option<EpisodeState> {
        self.states.get(index).copied()
    }

    /// `(done, total)`.
    pub fn progress(&self) -> (usize, usize) {
        let done = self
            .states
            .iter()
            .filter(|s| **s == EpisodeState::Done)
            .count();
        (done, self.episodes.len())
    }

    /// Start the next pending episode, returning its index.
    ///
    /// Fails with [`SeasonError::AlreadyRunning`] while an episode is running
    /// (proving episode N+1 cannot start while episode N is in flight) and with
    /// [`SeasonError::NoMoreEpisodes`] when everything is terminal.
    pub fn start_next(&mut self) -> Result<usize, SeasonError> {
        if self.current.is_some() {
            return Err(SeasonError::AlreadyRunning);
        }
        // Strictly ordered: always the lowest-index pending episode.
        let idx = self
            .states
            .iter()
            .position(|s| *s == EpisodeState::Pending)
            .ok_or(SeasonError::NoMoreEpisodes)?;
        self.states[idx] = EpisodeState::Running;
        self.current = Some(idx);
        Ok(idx)
    }

    /// Mark the running episode done and free the slot. Returns its index.
    pub fn complete_current(&mut self) -> Option<usize> {
        let idx = self.current.take()?;
        self.states[idx] = EpisodeState::Done;
        Some(idx)
    }

    /// Mark the running episode failed and free the slot. Returns its index.
    pub fn fail_current(&mut self) -> Option<usize> {
        let idx = self.current.take()?;
        self.states[idx] = EpisodeState::Failed;
        Some(idx)
    }
}

// ---------------------------------------------------------------------------
// Slow-lane flag / ETA
// ---------------------------------------------------------------------------

/// Estimated seconds to download `size_bytes` at `mib_s` MiB/s. `None` when the
/// speed is unknown/zero (no honest estimate).
pub fn estimate_seconds(size_bytes: u64, mib_s: f64) -> Option<f64> {
    if !mib_s.is_finite() || mib_s <= 0.0 {
        return None;
    }
    Some(size_bytes as f64 / (mib_s * 1024.0 * 1024.0))
}

/// Human ETA label, e.g. `"est 1h 30m"`, `"est 45m"`, `"est 12s"`.
pub fn eta_label(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "est ?".to_string();
    }
    let total = seconds.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        if m > 0 {
            format!("est {h}h {m}m")
        } else {
            format!("est {h}h")
        }
    } else if m > 0 {
        format!("est {m}m")
    } else {
        format!("est {s}s")
    }
}

/// A lane's time estimate: seconds, a human label and the slow-lane flag.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneEstimate {
    pub seconds: Option<f64>,
    pub label: String,
    /// True when the estimate exceeds [`SLOW_LANE_SECS`] (60 minutes).
    pub slow: bool,
}

/// Estimate a download's duration for a lane and decide whether it is "slow"
/// (> 60 minutes → amber chip). Unknown size/speed yields `seconds: None`,
/// `slow: false`.
pub fn lane_estimate(size_bytes: u64, mib_s: f64) -> LaneEstimate {
    match estimate_seconds(size_bytes, mib_s) {
        Some(secs) => LaneEstimate {
            seconds: Some(secs),
            label: eta_label(secs),
            slow: secs > SLOW_LANE_SECS,
        },
        None => LaneEstimate {
            seconds: None,
            label: "est ?".to_string(),
            slow: false,
        },
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        ensure_schema(&c).unwrap();
        c
    }

    fn cand(source: SourceKind, lane: &str, quality: Quality, url: &str) -> Candidate {
        Candidate {
            source,
            lane: lane.to_string(),
            quality,
            url: url.to_string(),
            size_hint: None,
        }
    }

    fn speed(source: &str, lane: &str, ewma: f64, fail_until: i64) -> SourceSpeed {
        SourceSpeed {
            source: source.to_string(),
            lane: lane.to_string(),
            ewma_mib_s: ewma,
            samples: 5,
            last_probe: 1000,
            fail_until,
        }
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    // ---- schema / speed table -------------------------------------------

    #[test]
    fn ensure_schema_is_idempotent_and_creates_table() {
        let c = Connection::open_in_memory().unwrap();
        ensure_schema(&c).unwrap();
        ensure_schema(&c).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='source_speed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn load_all_reads_rows_sorted() {
        let c = conn();
        mark_failure_gated(&c, &WriteGate::Allowed, "nepu", "default", 500).unwrap();
        upsert_sample_gated(&c, &WriteGate::Allowed, "cinejoy", "polaris", 4.8, 100).unwrap();
        let rows = load_all(&c).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].source, "cinejoy"); // sorted source ASC
        assert_eq!(rows[0].lane, "polaris");
        assert!(approx(rows[0].ewma_mib_s, 4.8));
    }

    #[test]
    fn upsert_first_sample_seeds_ewma() {
        let c = conn();
        let e = upsert_sample_gated(&c, &WriteGate::Allowed, "movy", "seattle", 4.7, 10).unwrap();
        assert!(approx(e, 4.7));
        let rows = load_all(&c).unwrap();
        assert_eq!(rows[0].samples, 1);
        assert!(approx(rows[0].ewma_mib_s, 4.7));
        assert_eq!(rows[0].last_probe, 10);
    }

    #[test]
    fn upsert_applies_ewma_and_increments_samples() {
        let c = conn();
        upsert_sample_gated(&c, &WriteGate::Allowed, "movy", "seattle", 4.0, 1).unwrap();
        let e = upsert_sample_gated(&c, &WriteGate::Allowed, "movy", "seattle", 2.0, 2).unwrap();
        // 0.7*4.0 + 0.3*2.0 = 3.4
        assert!(approx(e, 3.4));
        let rows = load_all(&c).unwrap();
        assert_eq!(rows[0].samples, 2);
        assert!(approx(rows[0].ewma_mib_s, 3.4));
    }

    #[test]
    fn upsert_preserves_existing_penalty() {
        let c = conn();
        mark_failure_gated(&c, &WriteGate::Allowed, "cinejoy", "polaris", 100).unwrap();
        upsert_sample_gated(&c, &WriteGate::Allowed, "cinejoy", "polaris", 5.0, 200).unwrap();
        assert!(is_penalised(&c, "cinejoy", "polaris", 200).unwrap());
    }

    #[test]
    fn mark_failure_sets_ten_minute_cooldown() {
        let c = conn();
        mark_failure_gated(&c, &WriteGate::Allowed, "nepu", "default", 1000).unwrap();
        let rows = load_all(&c).unwrap();
        assert_eq!(rows[0].fail_until, 1600); // now + 600
    }

    #[test]
    fn penalize_lane_is_mark_failure_alias() {
        let c = conn();
        penalize_lane_gated(&c, &WriteGate::Allowed, "movy", "seattle", 100).unwrap();
        assert!(is_penalised(&c, "movy", "seattle", 100).unwrap());
    }

    #[test]
    fn is_penalised_expires_after_window() {
        let c = conn();
        mark_failure_gated(&c, &WriteGate::Allowed, "nepu", "default", 1000).unwrap();
        assert!(is_penalised(&c, "nepu", "default", 1599).unwrap());
        assert!(!is_penalised(&c, "nepu", "default", 1600).unwrap()); // fail_until is exclusive
        assert!(!is_penalised(&c, "nepu", "default", 5000).unwrap());
    }

    #[test]
    fn is_penalised_unknown_lane_is_false() {
        let c = conn();
        assert!(!is_penalised(&c, "cinejoy", "polaris", 0).unwrap());
    }

    // ---- quality parsing ------------------------------------------------

    #[test]
    fn quality_from_label_parses_common_forms() {
        assert_eq!(Quality::from_label("4K HDR"), Some(Quality::Uhd2160));
        assert_eq!(Quality::from_label("2160p"), Some(Quality::Uhd2160));
        assert_eq!(Quality::from_label("1080p"), Some(Quality::Hd1080));
        assert_eq!(Quality::from_label("720p"), Some(Quality::Hd720));
        assert_eq!(Quality::from_label("480p"), Some(Quality::Sd));
        assert_eq!(Quality::from_label("SD"), Some(Quality::Sd));
        assert_eq!(Quality::from_label("banana"), None);
    }

    #[test]
    fn quality_rank_and_floor() {
        assert!(Quality::Uhd2160.rank() > Quality::Hd1080.rank());
        assert!(Quality::Hd1080.rank() > Quality::Hd720.rank());
        assert!(Quality::Hd720.rank() > Quality::Sd.rank());
        assert!(Quality::Hd1080.meets_floor());
        assert!(!Quality::Hd720.meets_floor());
    }

    // ---- ranking --------------------------------------------------------

    #[test]
    fn rank_prefers_higher_quality_bucket() {
        let cands = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Uhd2160, "b"),
        ];
        let speeds = vec![speed("cinejoy", "polaris", 9.9, 0)];
        let r = rank_candidates(&cands, &speeds, 0).unwrap();
        // 4K wins despite cinejoy's far higher EWMA.
        assert_eq!(r[0].quality, Quality::Uhd2160);
        assert_eq!(r[1].quality, Quality::Hd1080);
    }

    #[test]
    fn rank_fastest_within_bucket() {
        let cands = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Hd1080, "b"),
        ];
        let speeds = vec![
            speed("cinejoy", "polaris", 4.8, 0),
            speed("movy", "seattle", 2.0, 0),
        ];
        let r = rank_candidates(&cands, &speeds, 0).unwrap();
        assert_eq!(r[0].source, SourceKind::Cinejoy);
        assert_eq!(r[1].source, SourceKind::Movy);
    }

    #[test]
    fn rank_nepu_last_in_same_bucket() {
        let cands = vec![
            cand(SourceKind::Nepu, "default", Quality::Hd1080, "n"),
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
        ];
        // NEPU even with a *higher* ewma still sorts last in the same bucket.
        let speeds = vec![
            speed("nepu", "default", 9.9, 0),
            speed("cinejoy", "polaris", 0.5, 0),
        ];
        let r = rank_candidates(&cands, &speeds, 0).unwrap();
        assert_eq!(r[0].source, SourceKind::Cinejoy);
        assert_eq!(r[1].source, SourceKind::Nepu);
    }

    #[test]
    fn rank_nepu_can_win_a_better_bucket() {
        let cands = vec![
            cand(SourceKind::Nepu, "default", Quality::Uhd2160, "n"),
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
        ];
        let r = rank_candidates(&cands, &[], 0).unwrap();
        // NEPU in a strictly better bucket may rank first.
        assert_eq!(r[0].source, SourceKind::Nepu);
        assert_eq!(r[1].source, SourceKind::Cinejoy);
    }

    #[test]
    fn rank_penalised_lane_sorts_last_in_bucket() {
        let cands = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Hd1080, "b"),
        ];
        let speeds = vec![
            speed("cinejoy", "polaris", 9.9, 5000), // penalised
            speed("movy", "seattle", 1.0, 0),
        ];
        let r = rank_candidates(&cands, &speeds, 1000).unwrap();
        assert_eq!(r[0].source, SourceKind::Movy);
        assert_eq!(r[1].source, SourceKind::Cinejoy);
    }

    #[test]
    fn rank_penalty_expires_restores_order() {
        let cands = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Hd1080, "b"),
        ];
        let speeds = vec![
            speed("cinejoy", "polaris", 9.9, 5000),
            speed("movy", "seattle", 1.0, 0),
        ];
        // now past fail_until → penalty no longer applies, fastest wins.
        let r = rank_candidates(&cands, &speeds, 6000).unwrap();
        assert_eq!(r[0].source, SourceKind::Cinejoy);
    }

    #[test]
    fn rank_drops_below_1080p_when_hd_present() {
        let cands = vec![
            cand(SourceKind::Nepu, "default", Quality::Hd720, "n"),
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
        ];
        let r = rank_candidates(&cands, &[], 0).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].quality, Quality::Hd1080);
    }

    #[test]
    fn rank_no_hd_source_errors_with_offers() {
        let cands = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd720, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Sd, "b"),
        ];
        let err = rank_candidates(&cands, &[], 0).unwrap_err();
        match err {
            ArbitrationError::NoHdSource { offered } => {
                assert_eq!(offered.len(), 2);
                assert!(offered[0].contains("720p on cinejoy/polaris"));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Display lists the offers honestly.
        let e = rank_candidates(&cands, &[], 0).unwrap_err().to_string();
        assert!(e.contains("no 1080p source found"));
        assert!(e.contains("720p on cinejoy/polaris"));
    }

    #[test]
    fn rank_empty_candidates_errors() {
        assert_eq!(
            rank_candidates(&[], &[], 0).unwrap_err(),
            ArbitrationError::NoCandidates
        );
    }

    #[test]
    fn rank_unknown_lane_probed_last_within_bucket() {
        // Two equal-quality lanes; the known-fast one wins over the unknown.
        let cands = vec![
            cand(SourceKind::Other("x".into()), "z", Quality::Hd1080, "u"),
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
        ];
        let speeds = vec![speed("cinejoy", "polaris", 4.8, 0)];
        let r = rank_candidates(&cands, &speeds, 0).unwrap();
        assert_eq!(r[0].source, SourceKind::Cinejoy);
        assert_eq!(r[1].source.as_str(), "x");
    }

    #[test]
    fn prior_mib_s_matches_measurements() {
        assert!(approx(prior_mib_s(&SourceKind::Cinejoy), 4.8));
        assert!(approx(prior_mib_s(&SourceKind::Movy), 4.7));
        assert!(approx(prior_mib_s(&SourceKind::Nepu), 0.57));
        assert!(approx(prior_mib_s(&SourceKind::Other("x".into())), 0.0));
    }

    // ---- micro-probe -----------------------------------------------------

    struct FakeFetcher {
        bytes: u64,
        secs: f64,
        err: Option<String>,
    }

    impl RangeFetcher for FakeFetcher {
        fn fetch_range(&self, _url: &str, _max: usize) -> Result<Probe, String> {
            if let Some(e) = &self.err {
                return Err(e.clone());
            }
            Ok(Probe {
                bytes: self.bytes,
                elapsed: Duration::from_secs_f64(self.secs),
            })
        }
    }

    #[test]
    fn probe_speed_math_with_fake_fetcher() {
        let f = FakeFetcher {
            bytes: 3 * 1024 * 1024,
            secs: 1.0,
            err: None,
        };
        assert!(approx(probe_speed(&f, "http://x", PROBE_BYTES).unwrap(), 3.0));

        let f2 = FakeFetcher {
            bytes: 1024 * 1024,
            secs: 0.5,
            err: None,
        };
        assert!(approx(probe_speed(&f2, "http://x", PROBE_BYTES).unwrap(), 2.0));
    }

    #[test]
    fn probe_speed_surfaces_fetch_failure() {
        let f = FakeFetcher {
            bytes: 0,
            secs: 1.0,
            err: Some("HTTP 429".into()),
        };
        let e = probe_speed(&f, "http://x", PROBE_BYTES).unwrap_err();
        assert!(e.contains("429"));
        assert_eq!(probe_speed_opt(&f, "http://x", PROBE_BYTES), None);
    }

    #[test]
    fn mib_per_sec_rejects_zero_elapsed() {
        assert_eq!(mib_per_sec(1024, Duration::ZERO), None);
        assert!(approx(mib_per_sec(1024 * 1024, Duration::from_secs(1)).unwrap(), 1.0));
    }

    #[test]
    fn probe_and_record_updates_ewma_on_success() {
        let c = conn();
        let cd = cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "http://a");
        let f = FakeFetcher {
            bytes: 5 * 1024 * 1024,
            secs: 1.0,
            err: None,
        };
        let s = probe_and_record_gated(&c, &WriteGate::Allowed, &f, &cd, PROBE_BYTES, 100).unwrap();
        assert!(approx(s, 5.0));
        let rows = load_all(&c).unwrap();
        assert!(approx(rows[0].ewma_mib_s, 5.0));
        assert!(!is_penalised(&c, "cinejoy", "polaris", 100).unwrap());
    }

    #[test]
    fn probe_and_record_penalises_on_failure() {
        let c = conn();
        let cd = cand(SourceKind::Movy, "seattle", Quality::Hd1080, "http://a");
        let f = FakeFetcher {
            bytes: 0,
            secs: 0.0,
            err: Some("HTTP 403".into()),
        };
        assert!(probe_and_record_gated(&c, &WriteGate::Allowed, &f, &cd, PROBE_BYTES, 100).is_err());
        assert!(is_penalised(&c, "movy", "seattle", 100).unwrap());
    }

    // ---- failover --------------------------------------------------------

    #[test]
    fn should_switch_on_rate_limit() {
        let p = FailoverPolicy::default();
        let obs = Observation {
            observed_mib_s: 5.0,
            estimate_mib_s: 5.0,
            rate_limited: true,
            stalled_secs: 0,
        };
        assert_eq!(
            should_switch(&p, &obs),
            FailoverDecision::Switch(SwitchReason::RateLimited)
        );
    }

    #[test]
    fn should_switch_on_stall() {
        let p = FailoverPolicy::default();
        let obs = Observation {
            observed_mib_s: 5.0,
            estimate_mib_s: 5.0,
            rate_limited: false,
            stalled_secs: 20,
        };
        assert_eq!(
            should_switch(&p, &obs),
            FailoverDecision::Switch(SwitchReason::Stalled)
        );
    }

    #[test]
    fn should_switch_on_slow_throughput() {
        let p = FailoverPolicy::default();
        let below = Observation {
            observed_mib_s: 0.3,
            estimate_mib_s: 1.0,
            rate_limited: false,
            stalled_secs: 0,
        };
        assert!(matches!(
            should_switch(&p, &below),
            FailoverDecision::Switch(SwitchReason::SlowThroughput { .. })
        ));
        // Exactly 40% is *not* under the floor → keep.
        let at = Observation {
            observed_mib_s: 0.4,
            estimate_mib_s: 1.0,
            rate_limited: false,
            stalled_secs: 0,
        };
        assert_eq!(should_switch(&p, &at), FailoverDecision::Keep);
    }

    #[test]
    fn should_switch_keep_healthy() {
        let p = FailoverPolicy::default();
        let obs = Observation {
            observed_mib_s: 4.5,
            estimate_mib_s: 5.0,
            rate_limited: false,
            stalled_secs: 3,
        };
        assert_eq!(should_switch(&p, &obs), FailoverDecision::Keep);
    }

    #[test]
    fn apply_failover_penalises_and_advances() {
        let c = conn();
        let ranked = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Hd1080, "b"),
            cand(SourceKind::Nepu, "default", Quality::Hd1080, "c"),
        ];
        let mut st = FailoverState::default();
        let p = FailoverPolicy::default();
        let next = apply_failover_gated(&c, &WriteGate::Allowed, &p, &mut st, &ranked, 100).unwrap();
        assert_eq!(next.source, SourceKind::Movy);
        assert_eq!(st.index, 1);
        assert_eq!(st.switches, 1);
        assert!(is_penalised(&c, "cinejoy", "polaris", 100).unwrap());

        let next2 = apply_failover_gated(&c, &WriteGate::Allowed, &p, &mut st, &ranked, 200).unwrap();
        assert_eq!(next2.source, SourceKind::Nepu);
        assert_eq!(st.switches, 2);
        assert!(is_penalised(&c, "movy", "seattle", 200).unwrap());
    }

    #[test]
    fn apply_failover_caps_at_three_switches() {
        let c = conn();
        let ranked: Vec<Candidate> = (0..5)
            .map(|i| {
                cand(
                    SourceKind::Other(format!("s{i}")),
                    "lane",
                    Quality::Hd1080,
                    &format!("u{i}"),
                )
            })
            .collect();
        let mut st = FailoverState::default();
        let p = FailoverPolicy::default();
        for _ in 0..3 {
            apply_failover_gated(&c, &WriteGate::Allowed, &p, &mut st, &ranked, 1).unwrap();
        }
        assert_eq!(st.switches, 3);
        assert_eq!(st.index, 3);
        // 4th switch is refused honestly.
        let err = apply_failover_gated(&c, &WriteGate::Allowed, &p, &mut st, &ranked, 1).unwrap_err();
        assert_eq!(err, FailoverError::MaxSwitchesReached { switches: 3 });
    }

    #[test]
    fn apply_failover_errors_when_exhausted() {
        let c = conn();
        let ranked = vec![cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a")];
        let mut st = FailoverState::default();
        let p = FailoverPolicy::default();
        let err = apply_failover_gated(&c, &WriteGate::Allowed, &p, &mut st, &ranked, 1).unwrap_err();
        assert_eq!(err, FailoverError::NoMoreCandidates);
    }

    // ---- sequential season ----------------------------------------------

    fn season(n: u32) -> SeasonPlan {
        SeasonPlan::new((1..=n).map(|e| Episode::new(1, e)).collect())
    }

    #[test]
    fn season_next_episode_cannot_start_while_running() {
        let mut p = season(3);
        assert!(!p.is_running());
        let first = p.start_next().unwrap();
        assert_eq!(first, 0);
        assert!(p.is_running());
        // Episode N+1 must NOT start while episode N runs.
        assert_eq!(p.start_next(), Err(SeasonError::AlreadyRunning));
        assert_eq!(p.current(), Some(0));
    }

    #[test]
    fn season_runs_strictly_in_order() {
        let mut p = season(3);
        assert_eq!(p.start_next().unwrap(), 0);
        assert_eq!(p.complete_current(), Some(0));
        assert_eq!(p.start_next().unwrap(), 1);
        assert_eq!(p.complete_current(), Some(1));
        assert_eq!(p.start_next().unwrap(), 2);
        assert_eq!(p.complete_current(), Some(2));
        assert_eq!(p.start_next(), Err(SeasonError::NoMoreEpisodes));
        assert_eq!(p.progress(), (3, 3));
    }

    #[test]
    fn season_failed_episode_frees_the_slot() {
        let mut p = season(2);
        p.start_next().unwrap();
        assert_eq!(p.fail_current(), Some(0));
        assert!(!p.is_running());
        assert_eq!(p.state(0), Some(EpisodeState::Failed));
        // The next episode can start after the failure (failover semantics).
        assert_eq!(p.start_next().unwrap(), 1);
    }

    #[test]
    fn season_rearbitration_can_change_lane_between_episodes() {
        // Per-episode re-arbitration: a lane changed after a penalty.
        let cands = vec![
            cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "a"),
            cand(SourceKind::Movy, "seattle", Quality::Hd1080, "b"),
        ];
        let speeds = vec![
            speed("cinejoy", "polaris", 4.8, 0),
            speed("movy", "seattle", 4.7, 0),
        ];
        let mut plan = season(2);

        // Episode 1 → cinejoy.
        let e1 = plan.start_next().unwrap();
        let lane1 = rank_candidates(&cands, &speeds, 0).unwrap()[0].source.clone();
        assert_eq!(lane1, SourceKind::Cinejoy);
        plan.complete_current();
        assert_eq!(e1, 0);

        // Cinejoy gets penalised mid-episode-1 → episode 2 re-arbitrates.
        let c = conn();
        mark_failure_gated(&c, &WriteGate::Allowed, "cinejoy", "polaris", 10).unwrap();
        let penalised = vec![
            speed("cinejoy", "polaris", 4.8, 610),
            speed("movy", "seattle", 4.7, 0),
        ];
        let e2 = plan.start_next().unwrap();
        let lane2 = rank_candidates(&cands, &penalised, 100).unwrap()[0].source.clone();
        assert_eq!(e2, 1);
        assert_eq!(lane2, SourceKind::Movy);
        assert_ne!(lane1, lane2);
    }

    // ---- slow-lane flag / ETA -------------------------------------------

    #[test]
    fn estimate_seconds_math_and_none_on_zero_speed() {
        // 60 MiB at 1 MiB/s = 60 s.
        assert!(approx(
            estimate_seconds(60 * 1024 * 1024, 1.0).unwrap(),
            60.0
        ));
        assert_eq!(estimate_seconds(1024, 0.0), None);
        assert_eq!(estimate_seconds(1024, f64::NAN), None);
    }

    #[test]
    fn slow_lane_threshold_is_exclusive_at_3600() {
        // 3600 s is not slow; 3601 s is.
        let not_slow = lane_estimate(3600 * 1024 * 1024, 1.0);
        assert!(!not_slow.slow);
        let slow = lane_estimate(3601 * 1024 * 1024, 1.0);
        assert!(slow.slow);
    }

    #[test]
    fn slow_lane_flags_oversized_download_at_nepu_speed() {
        // NEPU at 0.57 MiB/s: a 4 GiB episode ≈ 1.9 h → slow.
        let est = lane_estimate(4 * 1024 * 1024 * 1024, PRIOR_NEPU);
        assert!(est.slow);
        assert!(est.seconds.unwrap() > 3600.0);
    }

    #[test]
    fn eta_label_formats_hours_minutes_seconds() {
        assert_eq!(eta_label(5400.0), "est 1h 30m"); // 1h 30m
        assert_eq!(eta_label(2700.0), "est 45m");
        assert_eq!(eta_label(12.0), "est 12s");
        assert_eq!(eta_label(3600.0), "est 1h");
        assert_eq!(eta_label(f64::NAN), "est ?");
    }

    #[test]
    fn lane_estimate_unknown_speed_has_no_label_number() {
        let est = lane_estimate(1024 * 1024, 0.0);
        assert_eq!(est.seconds, None);
        assert_eq!(est.label, "est ?");
        assert!(!est.slow);
    }

    /// The ungated writers refuse; the gated one refuses a closed gate and, with
    /// the gate open on a file-backed db, backs it up before writing.
    #[test]
    fn ungated_writers_refuse_and_gated_door_backs_up() {
        // Ungated doors refuse and write nothing.
        let c = conn();
        assert!(upsert_sample(&c, "movy", "seattle", 4.7, 1)
            .unwrap_err()
            .contains("write gate"));
        assert!(mark_failure(&c, "movy", "seattle", 1).unwrap_err().contains("write gate"));
        assert!(penalize_lane(&c, "movy", "seattle", 1).unwrap_err().contains("write gate"));
        let cd = cand(SourceKind::Movy, "seattle", Quality::Hd1080, "http://a");
        let f = FakeFetcher { bytes: 5 * 1024 * 1024, secs: 1.0, err: None };
        assert!(probe_and_record(&c, &f, &cd, PROBE_BYTES, 1).unwrap_err().contains("write gate"));
        let ranked = vec![cd.clone()];
        let mut st = FailoverState::default();
        let p = FailoverPolicy::default();
        assert!(apply_failover(&c, &p, &mut st, &ranked, 1).is_err());
        assert!(load_all(&c).unwrap().is_empty());

        // Gate closed: the gated door refuses and writes nothing.
        let dir = std::env::temp_dir().join(format!("gh_arb_gate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let fc = Connection::open(&path).unwrap();
        ensure_schema(&fc).unwrap();
        assert!(upsert_sample_gated(&fc, &WriteGate::Disabled, "movy", "seattle", 4.7, 1).is_err());
        assert!(writes::list_backups(&path).is_empty());
        assert!(load_all(&fc).unwrap().is_empty());

        // Gate open: one backup, then the sample lands.
        let e = upsert_sample_gated(&fc, &WriteGate::Allowed, "movy", "seattle", 4.7, 1).unwrap();
        assert!(approx(e, 4.7));
        assert_eq!(load_all(&fc).unwrap().len(), 1);
        assert_eq!(writes::list_backups(&path).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
