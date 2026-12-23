# AUDIT A4 — cross-cutting verification (real commands)

Repo `D:/GalaHub-GPUI`, git-bash, Windows 11. Nightly toolchain
(`RUSTUP_HOME=E:/Perseus/spikes/_rustup`, `RUSTUP_TOOLCHAIN=nightly-x86_64-pc-windows-msvc`,
`CARGO_TARGET_DIR` unset). Read-only worker: the only file written is this report
(+ transient logs under `docs/audit/`). No git state changed (`git status --short` → `?? docs/audit/`).

Headline: **no P0/P1 defects found.** The workspace is green (634 tests, 0 warnings),
the write gate holds, and no panic/unwrap is reachable in non-test code. The findings
below are P2/P3 behaviour + documentation-consistency issues.

---

## Findings

### A4-1 — P3 — PARITY.md line-counts are stale
`docs/PARITY.md:270`
> `galahub-gpui` 8,102 lines over 15 files (`shell.rs` 4,245)

Actual today: `crates/app/src` = **14,221 lines over 16 files**, `shell.rs` = **6,914**.
(`find crates/app/src -name '*.rs' | wc -l` = 16; `wc -l crates/app/src/shell.rs` = 6914.)
Core figure (25,354 over 25) still matches exactly.
**Fix:** refresh the line-count bullet after the M4b wave, or date-stamp it like the page table.

### A4-2 — P2 — PARITY.md contradicts itself on the Downloads UI (honesty)
`docs/PARITY.md:242-245` (gaps section, still authoritative)
> **Downloads queue UI.** … `downloads_ui.rs` / `downloads_service.rs` are 1-line stubs

But the same file's page table (`:32`) and refresher note (`:16`) say Downloads is
**ported**; `downloads_ui.rs` = **1,139 lines**, `downloads_service.rs` = **536 lines**.
The refresher note admits only the *table* was refreshed, leaving the gaps list stale.
Two sections of one doc disagree about the current state.
**Fix:** update the gaps bullet (or delete it) so the doc has a single source of truth.

### A4-3 — P3 — PARITY.md rail line reference is stale
`docs/PARITY.md:21` / `:41`
> GPUI rail is 9 items (`shell.rs:113 NAV`)

`NAV` is at `crates/app/src/shell.rs:183` (`const NAV: [NavItem; 9]`). Count **9 is correct**;
the line number drifted. Evidence: `grep -n "const NAV" crates/app/src/shell.rs` → `183`.

### A4-4 — P3 — POSTER-STORAGE.md "Still to do (U8b)" is done
`docs/design/POSTER-STORAGE.md:71-73`
> Still to do (U8b): GPUI texture loading + in-memory LRU, local embedded art, the Settings "Prefetch library posters" button.

All three exist: `crates/app/src/art.rs:28` `TEXTURE_BUDGET_BYTES` + `struct ArtCache`
(`:168`); local embedded art via `poster_store::extract_local_art` (wired `shell.rs:5164`);
Settings button via `shell.rs:4973 fn start_prefetch` (`:4968` "Prefetch library posters").
The schema claim (`poster_files(key,…)`) does match `poster_store.rs:167`.
**Fix:** strike the "still to do" line (U8b landed).

### A4-5 — P3 — DOWNLOAD-ARBITRATION.md describes arbitration as unbuilt
`docs/design/DOWNLOAD-ARBITRATION.md:61` — "Tests (when this is built in `galahub-core`)"
Arbitration is built: `crates/core/src/arbitration.rs:372 pub fn rank_candidates`,
`:219 load_all`, and the doc's owner decisions (quality-first 1080p floor, NEPU-last) are
implemented (`arbitration.rs:7-16`, `:94 is_nepu`, `:137-139` 1080p floor).
**Fix:** reword to present tense / point at the module.

### A4-6 — P3 — unverified work ticked as done
`AUTOLOOP.md:104` marks **`[x] W2-D SRC1+resolver wiring`** done, but the same line says
"LIVE-UNVERIFIED: WebView2 IPC pumping, Cloudflare pages, mpv receiving no source headers".
`docs/MANUAL-TEST-CHECKLIST.md:8` correctly says "**unverified — no click-through yet**".
Tension between "done" ticks and the unverified reality (the checklist is the honest side).
**Fix:** keep the tick but cross-reference the checklist item; don't imply live verification.

### A4-7 — P2 — resolver resolve runs synchronously on the UI thread
`crates/app/src/shell.rs:1294`
```rust
let outcome = self.run_resolver(&q, id, episode);   // inside the on_key_down / on_click listener
```
`run_resolver` → `ResolverService` is fully blocking (`resolver_host.rs:514-516` "All methods
are blocking … drive them from a worker thread … or the GPUI pump context"). It does blocking
HTTP (Cinejoy/Movy) plus a bounded `PeekMessage` pump (`resolver_host.rs:184`). Called from
`resolve_and_play`, which runs inside the click/Enter listener → the window freezes for the
duration of the resolve (bounded by the 2.5 s-per-source gather + eval timeouts).
`AUTOLOOP.md:104` documents this as intentional ("sync on the main thread"), so it is a known
trade-off, not a surprise — but it is a real UI-stall on every resolve.
**Fix:** move the HTTP-bound stages to `cx.background_spawn` and keep only the WebView2 eval on
the pumping thread; or lower the per-source timeout and show a busy state (there is already a
`resolving` flag).

### A4-8 — P3 — side effects inside `render_downloads`
`crates/app/src/shell.rs:6385-6387`
```rust
fn render_downloads(&mut self, cx: &mut Context<Self>) -> AnyElement {
    self.ensure_downloads(cx);        // spawns the service + may cx.notify()
    self.ensure_downloads_tick(cx);   // spawns the 500 ms poll loop
```
Both are idempotent-guarded (`ensure_downloads` early-returns unless `DownloadsState::Idle`,
`ensure_downloads_tick` on `downloads_tick_started`), so no runaway spawn — but spawning tasks
and calling `cx.notify()` from inside a render fn is a GPUI anti-pattern (re-notify during
render). Line 883 also calls `ensure_downloads` from the nav click handler (the correct place).
**Fix:** drive the lazy start from the nav click only, not from render.

### A4-9 — P3 — core write-capable opens are not self-gated
The task asked for every write-capable open and whether it is gated. In `crates/core`:

| open | file:line | reachable gate |
|---|---|---|
| `twitch::open_db()` → `Connection::open` + `create_dir_all` + `ensure_schema` | `twitch.rs:379-388` | app-only: `shell.rs:2772` `WriteGate::from_env().is_allowed()` |
| `SqliteSettingsStore::open` → `Connection::open` + `from_connection` (ensure schema) | `nepu.rs:1383-1387` | n/a (settings writer path) |
| `ArtIndex::open` → `Connection::open` + `create_dir_all` + `ensure_schema` | `poster_store.rs:224-230` | writes only the disposable `poster-cache.db`, not hub.db |
| `organize::open_ro` → `SQLITE_OPEN_READ_ONLY` | `organize.rs:1330` | read-only (safe) |

The write helpers that *do* target hub.db (`writes::history_upsert`, `favourite_set`,
`watchlist_toggle`, `settings_set`, `open_write_session`) all take `WriteGate` and back up first
(`writes.rs:7-24`). So no un-gated hub.db write is reachable from the app today — but
`twitch::open_db()` will open hub.db read-write for any future caller that forgets the gate.
**Fix:** make `twitch::open_db` take a `WriteGate` (or add a `_gated` variant) so the pure
layer cannot be misused.

### A4-10 — P3 — synchronous DB + Win32 read on the UI thread at startup
`crates/app/src/shell.rs:564` `view.load();` (inside `AppView::new`) → `load()` (`:675`)
opens hub.db read-only and runs ~12 queries, then `system_snapshot()` (`:759`) synchronously.
No network fires here (good), but first paint waits on disk + Win32 CPU/RAM counters.
**Fix:** acceptable for a local app; if startup latency matters, defer to `cx.background_spawn`.

### A4-11 — P3 (info) — `#[allow(dead_code)]` / `#[allow(unused*)]`
12 `allow(dead_code)` sites and 2 `allow(unused_imports)` sites, all carrying rationale:

- module-wide, "API ahead of its caller": `resolver_host.rs:60`, `webview.rs:35`
- tests/stats surface: `art.rs:89,193,199`, `player_bar.rs:105`, `downloads_service.rs:169`,
  `shell.rs:196`, `theme.rs:14,82`, `adblock.rs:14,105`
- re-exports for a future caller: `webview.rs:375,435`

No correctness impact; the two module-wide allows do suppress lint signal over a lot of code.

### A4-12 — (info) — unwrap/expect/panic census: clean
**Non-test occurrences: 8**, all provably guarded (paste of each):

```
resolver_host.rs:667  ranked.into_iter().next().expect("rank_candidates never returns empty on Ok")   # after an Ok() that guarantees non-empty
resolver_host.rs:671  .find(|g| g.candidate == top).expect("ranked candidate came from gathered")     # top ∈ candidates ∈ gathered
downloads.rs:511      line[i..].chars().next().unwrap()                                               # outer loop is `while i < bytes.len()` → non-empty
downloads_runner.rs:437  out.unwrap()                                                                 # guarded by `if exit_ok && exists`, exists⇒out.is_some()
organize.rs:131,149,173  s.parse().unwrap() / e.parse().unwrap() / num.parse().unwrap()               # strings built only from ascii_digit, !is_empty(), len<4
stremio.rs:480       Ok(CLIENT.get().unwrap())                                                        # immediately after CLIENT.set(c); OnceLock, race-safe
```
No `todo!`/`unimplemented!`/`unreachable!`/`panic!` exist outside tests.

**Raw counts incl. test modules** (`grep -rc '\.unwrap()|…'`) — worst offenders:
`poster_store.rs:95`, `db.rs:78`, `writes.rs:73`, `organize.rs:72`, `posters.rs:63`,
`arbitration.rs:60`, `mpv_ipc.rs:44`, `player.rs:35`, `stremio.rs:33`, `downloads.rs:33`,
`downloads_runner.rs:30`, `iptv.rs:28`, `cinejoy.rs:25`, `subtitles.rs:24`, `nepu.rs:23`
(these counts are dominated by per-module unit tests).

### A4-13 — (info) — no tokio; no blocking-in-async misuse
`grep tokio crates/*/Cargo.toml` → **no matches** (no tokio dependency). All `.await`s are the
GPUI executor. Every HTTP-bound unit in the app is dispatched via
`cx.background_spawn(async move { … })` from a **click handler**
(`shell.rs:2726 stremio`, `:2821 pluto`, `:2847 archive search`, `:2865 archive resolve`,
`:5025 prefetch`, `:5155 local-art`), so no `reqwest::blocking` call runs on the async thread.

### A4-14 — (info) — `std::process::Command` audit: no injection vector
8 production sites; none goes through a shell:

| site | program / args source | notes |
|---|---|---|
| `downloads_runner.rs:129` | `taskkill` + `taskkill_args(pid)` (pure, numeric pid) | no shell |
| `downloads_runner.rs:318` | `ffprobe` + fixed flag vec | no shell |
| `downloads_runner.rs:815` | `yt-dlp` + `build_download_args` + referer/UA + **`--`** then input | argv, `--` guards user input |
| `player.rs:113` | `mpv` + `player_args(wid, pipe, …)` | no shell |
| `poster_store.rs:882` | `ffmpeg` + fixed flag vec | no shell |
| `twitch.rs:287` | `yt-dlp` + `[… "-J", "--", &url]` | `--` guards user URL |
| `twitch.rs:630` | `yt-dlp` + caller args | argv |

The **only** `Command::new("cmd")` is `downloads_runner.rs:1255`, inside `#[cfg(test)]`
(a test stub) — not production. Rust's `Command` passes argv directly (no `cmd.exe`), and
Windows arg escaping is handled by std, so quoting is not a practical concern here.

### A4-15 — (info) — hard-coded absolute paths: none at runtime
Every `[A-Za-z]:[\\/]` hit in non-test code is either a `//!`/doc comment pointing at the
reference repo `E:/MediaHub` (e.g. `lib.rs:5`, `nepu.rs:2`) or a `file:///` URL scheme
(`downloads_runner.rs:793`). All remaining `D:/…`/`E:/…` literals are in test fixtures.
No production code path hard-codes a drive letter.

### A4-16 — P3 — clippy could not be run
`cargo clippy --version` →
```
error: 'cargo-clippy.exe' is not installed for the toolchain 'nightly-x86_64-pc-windows-msvc'.
help: run `rustup component add clippy` to install it
```
Clippy is not installed for the pinned nightly, so the clippy triage (casts / suspicious
arithmetic / needless unwrap / await-blocking) could not be performed.
**Fix:** `rustup component add clippy --toolchain nightly-x86_64-pc-windows-msvc`, then re-run.

---

## Verification log

### 1. Tests
```
$ cargo test --workspace
...
test result: ok. 461 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 6.08s   # galahub-core
test result: ok. 173 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s   # galahub-gpui
   Doc-tests galahub_core
test result: ok.   0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```
**Totals: 634 passed, 0 failed, 3 ignored, 0 warnings** (`grep -ci warning` = 0).
Matches the WORKLOG baseline (core 461/3 ignored, app 173).

### 2. Clippy
Not installed for the nightly toolchain (A4-16). No clippy output to triage.

### 3/4. Build + probe
```
$ cargo build -p galahub-gpui
    Finished `dev` profile [optimized + partial debuginfo] target(s) in 0.82s
$ ./target/debug/galahub-gpui.exe --probe 3     # timeout 30 s
EXIT=0
--- stderr ---
[video-probe] child hwnd=0x54f0f0e parent=0x61f0f40 wid=--wid=89067278 rect=(192, 162, 1089, 321) showing 3s
[video-probe] done after 3s — quitting
--- stdout --- (empty)
```
Opened the shell, showed the native video child window, quit cleanly. No panic, no error rows.

### 5. Doc spot-checks
- PARITY.md command totals internally consistent: 85 (P) + 7 (H) + 2 (D) + 202 (N) = **296** ✓.
- PARITY.md core line count (25,354 / 25 modules) ✓ exact; app figure stale (A4-1).
- PARITY.md Downloads-stub claim contradicted (A4-2); NAV ref stale (A4-3).
- POSTER-STORAGE.md U8b "to do" done (A4-4); schema claim ✓.
- DOWNLOAD-ARBITRATION.md built (A4-5).
- DESIGN UI-DECISIONS.md matches code: 9-item rail, no Live TV (`NAV`, shell.rs:183),
  auto-hide player bar (`player_bar::IdleHide`), navy/gold tokens (`theme.rs`).  ✓
```
$ git status --short
?? docs/audit/
```
No tracked file modified; the real `%APPDATA%/media-hub/hub.db` was never opened write-capable.
