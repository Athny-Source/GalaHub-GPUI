# AUDIT A2 — `crates/app` support modules (everything except `shell.rs`)

Scope: `main.rs`, `theme.rs`, `player_bar.rs`, `webview.rs`, `sources_ui.rs`,
`downloads_ui.rs`, `downloads_service.rs`, `resolver_host.rs`, `art.rs`,
`home.rs`, `library.rs`, `discover.rs`, `browse.rs`, `releases.rs`,
`settings.rs`. Read in full (~6,000 lines + 1,300 lines of tests).
Method: full read + cross-check of every core fn called (`db::open_read_only`,
`db::settings_get`, `arbitration::{rank_candidates,load_all,prior_mib_s,
estimate_seconds,eta_label,probe_speed}`, `downloads::{validate_ytdlp_input,
build_download_args,format_selector,normalize_quality}`,
`downloads_runner::{DownloadQueue::enqueue, run_attempt, parse_progress,
fragments_for_job}`, `downloads_glue::spawn_manager`, `poster_store`,
`player::SKIP_SECS`). Baseline: `cargo test -p galahub-gpui` = **173 passed,
0 failed**; `cargo test -p galahub-core` = 185 passed / 1 ignored. No repo
file modified (this report is the only write).

Severity: P0 crash/data-loss/unsafe/security · P1 broken feature / honest-UI
violation / reachable bug · P2 wrong behaviour / edge case · P3 polish.

| ID | Sev | file:line | Title | Evidence | Suggested fix |
|----|-----|-----------|-------|----------|---------------|
| A2-01 | P2 | resolver_host.rs:226-260 (+183-216); reached from shell.rs:1294 | A resolve blocks (freezes) the whole GPUI UI | `WebviewPageHost::eval` busy-waits `std::thread::sleep(20ms)` up to `timeout` (10 s via `PAGE_EVAL_TIMEOUT`, :290) and `resolve_and_play` calls it synchronously on the main thread (the `!Send` host cannot move to a worker — shell.rs:1259-1262). A Cinejoy→Movy→NEPU resolve is dozens of evals; the UI does not repaint/respond throughout. | Run the resolve off-thread: create/pump the host on the main thread and exchange eval requests via channels, or drive eval across frames. |
| A2-02 | P2 | resolver_host.rs:184-216, 257-258 | Message pump consumes GPUI input and can re-enter the app wndproc | `pump_messages` calls `PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE)` then `TranslateMessage`/`DispatchMessageW` for **every** thread message (hwnd = 0) from inside a blocking eval on the main thread. It steals GPUI's own queued input/paint messages and dispatches them mid-resolve, so a window-proc callback can re-enter GPUI/winit state. Untested-live. | Pump only the resolver child HWND (parent the WebView2 under a hidden message-only window, or filter by hwnd), or use a dedicated pump thread. |
| A2-03 | P3 | resolver_host.rs:665-671 | Non-test `.expect()` — the only production panic in scope | `rank_candidates(...).into_iter().next().expect("rank_candidates never returns empty on Ok")` and `.find(...).expect("ranked candidate came from gathered")`. Currently safe (Ok is non-empty when `has_hd`, and the top comes from `gathered`), but a core change would panic a UI path. | Return `ResolveOutcome::Failed` with an honest note instead of `expect`. |
| A2-04 | P3 | resolver_host.rs:582-603 (+442-448) | `probe_top` reports a **successful** probe as a failure when it cannot persist | On success it does `db.upsert_sample(...)?`; `HubDbSpeeds::upsert_sample` always `Err`s (read-only shell), so `probe_top` can only ever return `Err` for the wired store — a good measurement is indistinguishable from a failed probe and is never surfaced as a measured speed. | Treat a persist error as non-fatal (honest note) and still `Ok(measured)`; or make `upsert` return the value without erroring. |
| A2-05 | P3 | resolver_host.rs:108-139 | `IpcInbox` queue is unbounded and never cleans stale replies | The handler `push_back`s every page→host message; `take_matching` only removes the first tag match. A reply arriving after its `eval` already timed out, plus any page-generated `window.ipc` chatter, stays queued forever → slow unbounded growth over a long session. | Cap the queue, drop non-`__rh`/unknown-tag messages, or clear entries older than the timeout. |
| A2-06 | P3 | downloads_service.rs:286-299 (vs downloads_runner.rs:763) | `preview_args` is not the "exact argv" it claims | Doc/comment says the exact argv; the runner reduces fragment concurrency per job (`fragments_for_job(configured_fragments, in_flight)`) and appends per-job `--referer`/`--user-agent`/`--`/input, while the preview shows the raw configured `-N`. | Label the frags value "configured (per-job may drop to 1)". |
| A2-07 | P3 | art.rs:192-232 | Texture stat can read "N held (0.0 MB in memory)" | `held()` = `items.len()`, `held_bytes()` = `lru.total()`; a texture present in `items` but not yet in `lru` (pending/`use_image` returned None) desyncs the Settings cache-stats line. | Derive both from one source, or report "N loading · M held (X MB)". |
| A2-08 | P2 | sources_ui.rs:132-134 | Stale "needs the wry resolver host (W2-D)" copy | `movy_status` = `"{lane_count} lanes · needs the wry resolver host (W2-D)"`, but the wry host now exists (W2-D landed; shell builds 3 hidden hosts). It is the Movy page subtitle. | Drop the "needs the wry resolver host (W2-D)" clause; keep the lane count. (Duplicate of A1-04.) |

## Verified non-issues (checked, NOT findings)
- **yt-dlp injection** — args are a shell-free `Vec`; `validate_ytdlp_input`
  refuses leading `-` (downloads.rs:43-52) and the runner terminates the
  positional list with `--` before the input (downloads_runner.rs:812-813).
  The output template is identical in preview and runner (`%(title).180s`).
- **WebView2 lifetime / leak** — `WebviewHost` owns the single `wry::WebView`
  in a `RefCell<Option<…>>`; `Drop` `take()`s it (webview.rs:365-372), so the
  IPC closure (owned by wry inside the view) is dropped with it — no leaked raw
  pointer, unlike the Perseus `canvas.rs` pattern it cites.
- **Job-id collisions** — `DownloadQueue::enqueue` uses `next_id.fetch_add`
  (downloads_runner.rs:522): no collision; `retry` reuses the id in place.
- **Settings keys** — `settings.rs` `KEY_*` match the core constants; the valid
  job range (1–4) agrees in `settings.rs` and `downloads.rs`.
- **Unit / speed / ETA math** — `MIB_TO_MBIT = 8.388608` (MiB→Mbit SI) is
  correct; `parse_speed_mib` handles GiB/MiB/KiB/B and the runner's real
  `"1.00MiB/s"`; `format_eta_human` handles the runner's `"00:05"`. `db::
  open_read_only` uses `SQLITE_OPEN_READ_ONLY`; the read-lock fallback path in
  `HubDbSpeeds::load_speeds` degrades honestly.
- **Honesty** — `sources_ui`/`discover`/`home` render real rows or explicit
  `not measured / not probed / not connected`; no invented "online" counts or
  measured-defaults-as-stored (settings labels defaults as defaults).
- **`player_bar`/`theme`** — metrics const-consistent; `fmt_time` unknown-safe.
- **`releases`/`library`** — Hinnant civil-date round-trips verified against
  known weekdays; `fmt_date`/`month_cells`/`group` correct.
