# Poster / backdrop mass storage — design note (2026-12-23)

Question: how do we mass-store movie posters so the Library showcase and the poster walls are instant and work offline?

## Shape of the data

- TMDB `w342` poster JPEG ≈ 35–70 KB; `w500` ≈ 80–150 KB; `w780` backdrop ≈ 150–400 KB.
- Scale: 10 000 library titles → ~0.5–0.7 GB of posters (w342) and ~2 GB if every title also keeps a w780 backdrop. Negligible next to the media itself; the cost is file count (10k small files), not bytes.
- Posters are immutable per (tmdb_id, size) — perfect for a plain content store keyed by id, no DB blob needed.

## Storage layout (files + index)

```
%APPDATA%/media-hub/posters/
  w342/<tmdb_id>.jpg          # posters, keyed by TMDB id (not by path or title)
  w780/<tmdb_id>.jpg          # backdrops
  local/<sha1[0..12]>.jpg     # embedded cover art / NFO sidecar art for unmatched local files
  poster-cache.db             # SQLite index (disposable cache DB, not hub.db)
```

`poster-cache.db` (separate from hub.db so a cache wipe never touches user data):

```sql
CREATE TABLE poster_files (
  tmdb_id   INTEGER NOT NULL,
  kind      TEXT NOT NULL,          -- 'poster' | 'backdrop'
  size      TEXT NOT NULL,          -- 'w342' | 'w780'
  path      TEXT NOT NULL,          -- relative to posters/
  bytes     INTEGER NOT NULL,
  fetched_at INTEGER NOT NULL,
  status    TEXT NOT NULL           -- 'ok' | 'miss' | 'blocked'
);
CREATE UNIQUE INDEX poster_files_key ON poster_files(tmdb_id, kind, size);
CREATE TABLE local_art (file_hash TEXT PRIMARY KEY, path TEXT, bytes INTEGER, fetched_at INTEGER, status TEXT);
```

Rules:
- Keyed by `tmdb_id` → one file serves every duplicate library row / NEPU row / recommendation for the same title. Existing Tauri `poster_cache(path, poster_url, status, updated_at)` rows are a migration source only.
- Atomic writes: download to `<file>.part`, check JPEG magic (`FF D8`) and size > 1 KB, `rename` into place, then upsert the index row.
- `miss` rows keep the existing 30-day fresh-miss TTL (`CacheOp` rule in `galahub-core::posters`); a miss is never shown as a broken image — the UI draws an honest placeholder tile (gradient + initials).

## Bulk fill ("mass store")

A resumable **poster prefetch queue** in `galahub-core`:

1. Seed ids from: library items with a TMDB match, recommendations, release watchlist, plus optional TMDB lists (popular / trending) for Discover.
2. Worker pool 6–8 concurrent GETs to `image.tmdb.org` (no per-host cap observed, but back off on 429/5xx).
3. Skip when `poster_files.status='ok'` and the file exists on disk → the queue is idempotent and resumable after a crash (status column is the checkpoint).
4. Run from a Settings button ("Prefetch library posters") and from the post-scan hook; progress = done/total rows.
5. Caps: optional `posters_max_gb` setting (default 4 GB); LRU eviction by `fetched_at` for non-library (Discover) art only — library art is never evicted.
6. Import path: one-shot migration script walks the Tauri `poster_cache`/`backdrop_cache` URLs, maps path→tmdb_id via the existing match cache, and downloads them through the same queue.

## Display side (GPUI)

- Load from disk by path (`img()`), decode off the UI thread, keep an in-memory LRU of decoded textures (~64–128 MB); list rows query `poster-cache.db` in one `IN (...)` batch per page.
- Library showcase (random rotation, see `UI-DECISIONS.md`) reads the backdrop file directly; if the picked title has no backdrop yet, it falls back to its poster, then to the gradient placeholder.
- Offline: everything already fetched keeps rendering; misses stay placeholders until the next prefetch.

## Implementation note (U8a, 2026-12-23) — key is the TMDB image stem, not a numeric id

hub.db only stores `poster_cache(path, poster_url, …)` — the real database has
no `tmdb_id` column and the reference app keeps no match cache, so a numeric id
cannot be recovered from real data. `galahub-core::poster_store` therefore keys
files by the **TMDB CDN image stem** (`https://image.tmdb.org/t/p/w342/<key>.jpg`
→ `<key>`), which is immutable per image and dedupes exactly like a numeric id
would. Files: `posters/w342/<key>.jpg`, `posters/w780/<key>.jpg`; index:
`poster-cache.db` (`poster_files(key, kind, size, path, bytes, fetched_at,
status)` + the unused `local_art` table). Everything else in this note holds
(JPEG magic + >1 KB + `.part` rename, 30-day fresh-miss TTL, 404 = miss,
429/5xx not persisted, 1–8 worker resumable queue seeded from the `ok` rows of
`poster_cache`/`backdrop_cache`, keep-set LRU eviction). Still to do (U8b):
GPUI texture loading + in-memory LRU, local embedded art, the Settings
"Prefetch library posters" button.
