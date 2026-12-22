# WORKLOG — GalaHub GPUI

## 2026-12-22 — M0 scaffold (parent session)
- Created private repo `Athny-Source/GalaHub-GPUI`, working copy `D:/GalaHub-GPUI`.
- Workspace: `crates/core` (galahub-core: `paths`, `db` read-only hub.db snapshot reader) + `crates/app` (galahub-gpui: GPUI shell via gpui-kit 1.0 / gpui 0.3).
- `galahub-core`: 5 tests green (newest-first list, missing-file honest error, read-only refuses writes, env override, names).
- `galahub-gpui`: Ember tokens (from `E:/MediaHub/src/styles.css`), rail = `RAIL_PRIMARY` 8 destinations, Library page reads the real `%APPDATA%/media-hub/hub.db` read-only; other pages are honest "not ported yet" cards.
- Toolchain: nightly (`E:/Perseus/spikes/_rustup`), `RUSTUP_HOME` set per command.
- Baseline: `galahub-core` 5 tests. Next: P1 `paths.rs` parity.
