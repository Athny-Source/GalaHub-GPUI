# Smart download source arbitration — design note (2026-12-23)

Requirement (owner): "when downloading a movie/show, automatically find the best downloader possible. If there is a better download alternative to NEPU, download from there; if not, NEPU is the last fallback. Prioritise what is speedy."

Why it matters: the measured per-client ceilings differ by an order of magnitude — NEPU (maho-cdn) **~0.57 MiB/s** per connection, **Cinejoy Polaris ~4.8 MiB/s**, **Movy ~4.7 MiB/s**. Same file, same line, ~8× difference. Picking the source is the single biggest lever on download time.

## Data model

`source_speed` table (hub.db):

```sql
CREATE TABLE source_speed (
  source      TEXT NOT NULL,      -- 'cinejoy' | 'movy' | 'nepu' | ...
  lane        TEXT NOT NULL,      -- 'polaris', 'seattle', 'default', ...
  ewma_mib_s  REAL NOT NULL,      -- exponential moving average of measured throughput
  samples     INTEGER NOT NULL,
  last_probe  INTEGER NOT NULL,   -- unix seconds
  fail_until  INTEGER NOT NULL DEFAULT 0,  -- cooldown after errors / 429
  PRIMARY KEY (source, lane)
);
```

Priors on first run (from the 2026-12-22 measurements): `cinejoy/polaris = 4.8`, `movy/* = 4.7`, `nepu/default = 0.57`, everything else `0` (unknown → must probe). The table self-corrects: every download updates its EWMA (`new = 0.7*new + 0.3*measured`).

## Arbitration algorithm (per download request)

Input: `{tmdb_id, title, year, kind (movie|episode), season/episode?, quality_pref}`.

1. **Gather candidates in parallel** (2.5 s timeout each, no blocking on a slow adapter):
   - Cinejoy → `servers` lanes for the title (HTTP-only, fast).
   - Movy → seed + lane `sources` (needs the WebView2 seed step; runs in parallel).
   - NEPU → browser resolver (slowest to start; allowed to lose the race).
   - Later: Stremio torrent/HTTP addons, direct HTTP.
   Each candidate = `{source, lane, stream_url, referer/headers, quality, size_estimate}`.
   No candidate → the job fails with an honest reason list per source.

2. **Order**, speed first:
   - Drop candidates whose `fail_until > now` (cooldown) unless nothing else is left.
   - `score = ewma_mib_s` (unknown = probe it in step 3, never assume fast); tie-break: quality (4K/HDR > 1080p > 720p), then fewer startup steps (HTTP-only before WebView2).
   - **Hard rule: `nepu` sorts last** regardless of score; it is only chosen when it is the only candidate or all better candidates failed. (User preference `prefer_source` in settings can still force NEPU first.)

3. **Micro-probe the top 1–2 candidates** (unless its EWMA is fresh, < 15 min old and > 1 MiB/s):
   - Issue a ranged GET for the first ~3 MiB of the first media segment (or the first 2 fragments of the HLS playlist), time to first byte + bytes/sec over ≤ 2 s, then abort.
   - Record the measured speed, update EWMA; if probe fails (403/404/429/timeout) mark cooldown and move to next.

4. **Download** on the winner with yt-dlp (current tuned flags, fragment budget, **no `--limit-rate`**). The job row stores `source`, `lane`, `url`, `chosen_reason`.

5. **Mid-flight failover**: sample throughput every 10 s.
   - If (a) error / HTTP 429 / stalled > 20 s, or (b) throughput < 40 % of the winner's estimate for 15 s → penalize (`fail_until = now + 600`), and **resume on the next candidate**.
   - Resume semantics: yt-dlp `--continue` with the same output template; keep the `.part` only when the container/extension matches; otherwise restart into a new temp name and discard the partial (log it).
   - Maximum 3 source switches per job, then fail honestly with the per-source error log.

6. **Concurrency rule**: two concurrent jobs must not share the same `(source, lane)` (per-client CDN caps). The scheduler assigns the next-best distinct lane; if none, the job waits queued.

## UI (concept G1/H1 downloads cards + Discover download action)

- Job card line: `AUTO → CINEJOY · Polaris` (source pill shows the chosen lane) + `12.4 Mbps · 4m left`; a tiny "⚡ fastest" chip when arbitration chose by probe; on failover the card shows `switched → MOVY · Seattle (Cinejoy 429)`.
- Settings → Downloads: `Source priority: Fastest (default) / Quality first / NEPU first`, `Show lane ranking` (a small table of EWMA speeds with a "Re-probe" button).
- Manual override per job: a source dropdown on the job card (`Auto ▾`), stored as `prefer_source` on that job.

## Tests (when this is built in `galahub-core`)

- Pure ranking tests: ordering with priors, NEPU-last invariant, cooldown exclusion, quality tie-break, EWMA update math.
- Probe tests with a local HTTP fixture serving throttled ranges (speed math, abort, 429 handling).
- Failover state machine tests (driver trait so no real network): stall → switch → resume → max-switch fail.
- Live tests `#[ignore]`: real Cinejoy / Movy / NEPU probe on a known title.

## Open points for the owner

1. Quality preference: strictly speed-first (as stated), or "speed first unless the fast lane is below 1080p"? Default assumption here: **speed first, quality only as a tie-break** — say if 720p-from-a-fast-lane should lose to 4K-from-a-slower-lane.
2. Episode downloads: arbitrate per-episode (current plan) or per-series (one lane for the whole season)?
3. NEPU allowed as a fallback even when it would take hours (0.57 MiB/s), or should the job stop and ask above some size (e.g. > 2 GB)?
