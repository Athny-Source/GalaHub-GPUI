# GalaHub GPUI — redesign concept art

Generators: OpenRouter Image API (`gen_concepts.py`, `aspect_ratio=16:9`, `resolution=2K`, `response_format=b64_json`). Default model `google/gemini-nano-banana-3` (2720×1530). **Renders are moodboard / art-direction only — mockup text is not copy, and no layout is binding.** Layout verdict belongs to the owner's eye. View copies (1376 px JPEG) in `view/`.

References (in `docs/design/concepts/`):
- `ref-aura-cinema.png` — owner's AURA Cinema reference #1 (warm espresso/amber, text rail).
- `ref-original-launcher.png` — screenshot of the current Tauri GalaHub launcher (chrome to preserve: top bar with search/+ Open Media/Ask AI, 9-item rail, v0.1.0 + CPU/RAM card, Library Spotlight, Picked for you, now-playing bar with PiP/3D/Ambient/Split).
- `ref-aura-navystream.png` — owner's AURA reference #2 (deep navy, slim 64px icon rail, gold accent, floating pill player, brand-tile row).

## Set 1 — feature-expanded layout ideas (A–C)
Model `google/gemini-nano-banana-3`, ref `ref-aura-cinema.png`.

| file | screen | what it proposes | cost |
|---|---|---|---|
| `concept-a-home-hub.png` | Home / hub | hero Resume + Continue Watching + Recently Watched; right column Downloads queue, Airing This Week, Live Now; source health chips; text rail + bottom bar | $0.0737 |
| `concept-b-discover.png` | Discover workbench | 3 panes: Sources/Lanes (NEPU, Cinejoy Polaris/Nebula, Movy Seattle/Miami, IPTV, Pluto TV, Archive.org, Stremio addons) · poster grid · detail with "Play from" rows, subtitles/audio chips | $0.0650 |
| `concept-c-library-downloads.png` | Library + Downloads | backdrop banner + filter chips, dense poster grid with FILE/NEPU/URL badges, right Downloads drawer | $0.0634 |

Prompts: `prompt-a-home.txt`, `prompt-b-discover.txt`, `prompt-c-library.txt`.

## Set 2 — blends: original launcher chrome + concept additions (D–F)
Model `google/gemini-nano-banana-3`, refs `ref-original-launcher.png` + `ref-aura-cinema.png`. Keeps the launcher's exact chrome and adds the concept layer.

| file | screen | cost |
|---|---|---|
| `concept-d-home-blend.png` | Home blend: full-bleed hero behind Library Spotlight, poster art on Picked for you, right column Continue Watching / Downloads / Upcoming Releases / Live (2720×1530; Gemini needed 4 attempts — first 3 moderation-blocked) | $0.0887 |
| `concept-e-discover-blend.png` | Movies/source workbench blend (2720×1530) | $0.0836 |
| `concept-f-library-blend.png` | Library + Downloads drawer blend (2720×1530) | $0.0697 |

Prompts: `prompt-d-home-blend.txt`, `prompt-e-discover-blend.txt`, `prompt-f-library-blend.txt`.
Cross-model alternates (same prompts + both refs) — contact sheet `view/alternates-sheet.jpg` (rows d/e/f, columns qwen/seedream/gpt-image):
- `concept-{d,e,f}-*-qwen.png` — `qwen/qwen-image-3-pro`, 2048×1152, $0.081 each (one 504 retry on f).
- `concept-{d,e,f}-*-seedream.png` — `bytedance-seed/seedream-5-5`, 2048×1152, $0.036 each, ~42 s each (fastest + cheapest; closest layout fidelity).
- `concept-{d,e,f}-*-gptimage.png` — `openai/gpt-image-2`, 1536×864, $0.053 each, ~37 s each (best text/spelling; gpt text pills clean).
- `black-forest-labs/flux-3-1-image` returned 400 content-moderation on these prompts (even with AURA ref only) — no output.

All alternates keep the original launcher chrome (top bar, rail, now-playing bar) and add the panel layer; minor differences: qwen is closest to the brief on Discover, seedream tilts poster art more painterly and slightly shrinks the top bar, gpt-image has the crispest labels but the smallest output (1536×864) and drops the small "Ctrl K" chip.

## Set 3 — navy "stream" style (G1–G4, owner pick)
Model `google/gemini-nano-banana-3`, ref `ref-aura-navystream.png`. Slim icon-only rail, navy background, gold accent, painted hero with pill metadata, floating pill now-playing bar.

| file | screen | what it proposes | cost |
|---|---|---|---|
| `concept-g1-home-stream.png` | Home | LIBRARY SPOTLIGHT hero with metadata pills + Resume/Watchlist/Trailers; "Source Hub Tiles" row (NEPU, CINEJOY, MOVY, IPTV, TWITCH, PLUTO TV painted tiles, first gold-outlined); Continue Watching row with %/time-left bars; Downloads row of 3 job cards | $0.0735 |
| `concept-g2-discover-stream.png` | Movies / Discover | 3 panes: SOURCES list with status dots + speeds · 4-col poster grid with 4K·HDR badges + pill chip filters · detail panel (backdrop, THE SUBTERRANEAN, meta pills, PLAY FROM stream rows, gold Download, Bookmark, SUBTITLES chips, AUDIO chips) | $0.0777 |
| `concept-g3-library-stream.png` | Library | backdrop banner "Library · 6,412 ITEMS" + pill filter chips; 5-col poster wall with FILE/NEPU/URL badges, gold progress bars, selected card outlined with check; right DOWNLOADS panel (3 jobs w/ source pill, %, speed, ETA, pause/cancel) + RECENTLY IMPORTED with green ticks | $0.0683 |
| `concept-g4-live-epg-stream.png` | Live TV + Calendar | LIVE hero "CHAMPIONS FINAL: NORTH STAR vs EMBER" (● LIVE pill, pills, WATCH LIVE gold + RECORD + Guide); 5 painted channel tiles; "Guide — Tonight" EPG grid with hour ticks and live gold program bar; Upcoming Releases panel | $0.0761 |

Prompts: `prompt-g1-home-stream.txt` … `prompt-g4-live-epg-stream.txt`.

## Known render flaws (for the eye)
- A: now-playing bar clips the "Live Now" panel; poster row cut by the bar.
- B: filter controls appear twice (top bar + chips row) — pick one at build time.
- C: now-playing bar overlays the bottom poster row.
- D: "Live" panel clipped by the now-playing bar.
- E: top-left chip replaces the GalaHub breadcrumb; Download is one full-width gold button instead of per-stream rows; "4.8 MiB/s" repeats on the Cinejoy row.
- F: two "Midnight Transit" rows in the queue (Cinejoy + Movy) — same title, different sources.
- G1: Downloads cards are partly covered by the pill player.
- G2: right panel IPTV row lacks a bitrate; poster grid bottom row clipped by pill bar.
- G3: bottom poster rows clipped by pill bar.
- G4: guide row 05 (Kids Orbit) is cut by the pill player.
- Mock text can garble on close read; do not quote it as real copy. All titles/channels/dates are illustrative, not data from hub.db.

## Set 4 — owner-revised targets (H1–H3, 2026-12-23)
Model `google/gemini-nano-banana-3`, refs `ref-aura-navystream.png` + the corresponding G render. Chosen direction (see `../UI-DECISIONS.md`); G4 (Live TV/EPG) dropped — no Live TV tab.

| file | screen | change from G | cost |
|---|---|---|---|
| `concept-h1-home-v2.png` | Home | No now-playing bar at all — player bar only appears while something plays and auto-hides on idle | $0.0665 |
| `concept-h2-discover-v2.png` | Movies / Discover | No "All" chip; right detail sidebar removed (grid full width); hovered card shows bookmark + download icon buttons top-right and a gold "▶ PLAY" bar at the bottom; SOURCES pane kept | $0.0729 |
| `concept-h3-library-v2.png` | Library | Top banner is a rotating movie showcase from the library (title, meta pills, carousel dots, Shuffle, ‹ › arrows); rest as G3 | $0.0806 |

Prompts: `prompt-h1-home-v2.txt`, `prompt-h2-discover-v2.txt`, `prompt-h3-library-v2.txt`.

## Set 5 — every remaining tab (I1–I6, 2026-12-23)
Model `google/gemini-nano-banana-3`, refs `ref-aura-navystream.png` + nearest approved H concept. No now-playing bar in any of them. Contact sheet `view/tabs-sheet.jpg` (note: sheet shows the v1 settings render; i5 was re-rendered with Quality-first selected).

| file | tab | what it proposes | cost |
|---|---|---|---|
| `concept-i1-tv.png` | TV | series hero (CONTINUE SERIES, ECHOES OF THE DEEP, S2 · 10 eps, S02E04 · 18m left, RESUME S02E04 + Episode list); chips Series/Airing/Ended/Movies/4K/HDR + Sort: Recently updated; 5-col poster wall with S3 / 4K·HDR badges, progress bars, one hovered card (bookmark + download + PLAY) | $0.0772 |
| `concept-i2-anime.png` | Anime | anime hero (ANIME SPOTLIGHT, AURA: GENESIS, S1 · 12 eps, Sub·Dub, PLAY EP 1); chips All/Series/Movies/Sub/Dub/Ongoing/4K + Sort: Trending; 6-col anime poster wall with SUB/DUB/4K badges and a hovered card | $0.0733 |
| `concept-i3-sources.png` | Sources | 8 source cards (NEPU fallback 0.57 MiB/s · CINEJOY 4.8 · MOVY 4.9 · STREMIO ADDONS · IPTV 1,519 ch · TWITCH 12 favs · PLUTO TV · ARCHIVE.ORG) with status dot, speed, sparkline, toggle, Re-probe; right panel "Fastest lanes (auto-download order)" ranked table with gold speed bars | $0.0765 |
| `concept-i4-downloads.png` | Downloads | Active 2 / Queued 1 / Completed 14 / Failed 0 chips + "Auto · fastest source"; job cards: INTERSTELLAR (AUTO → CINEJOY · POLARIS ⚡fastest 78%), DUNE (AUTO → MOVY · SEATTLE, "switched from Cinejoy · 429" 42%), THE MARTIAN (queued, "will try Cinejoy → Movy → NEPU"); COMPLETED rows incl. THE WILD ROBOT on NEPU "only source · slow" | $0.0733 |
| `concept-i5-settings.png` | Settings | Appearance (theme swatches Ember Navy/Ember/Midnight/System, accent dots, density Compact/Comfortable) + Downloads panel: Source priority with **Quality first (recommended)** selected ("Never below 1080p; then the fastest lane wins; NEPU is the last fallback"), Season downloads "Whole season, one episode after another — never in parallel", Slow-lane warning "Flag jobs estimated over 1 hour (e.g. NEPU fallback), no blocking prompt", Poster cache 2.1/4 GB, Concurrent downloads 2 | $0.0801 (v2, after owner answers; v1 kept as `concept-i5-settings-v1.png`) |
| `concept-i6-calendar.png` | Calendar | December 2026 mini-month with gold dots; right list grouped by day (FRIDAY · 25 DECEMBER 2026: Jumanji: Open World, Solaris Reborn, Shadow of the Ridge II; WEDNESDAY · 31 DECEMBER 2026: The Bride!, Stranger Things S5; FRIDAY · 8 JANUARY 2027: The Stellar Reach: Origins, Echoes of the Deep: Season 2; TBA group) with Track / ✓ Tracked pills | $0.0749 |

Prompts: `prompt-i1-tv.txt` … `prompt-i6-calendar.txt`.
