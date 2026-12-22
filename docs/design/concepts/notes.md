# GalaHub GPUI — redesign concept art (2026-12-22)

Model: `google/gemini-nano-banana-3` via OpenRouter Image API, 16:9 @ 2K (2720×1530), with `ref-aura-cinema.png` (owner's AURA Cinema reference) as the visual-language input. **Renders are moodboard / art-direction only — mockup text is not copy, and no layout is binding.** Layout verdict belongs to the owner's eye.

| file | screen | what it proposes | cost |
|---|---|---|---|
| `concept-a-home-hub.png` | Home / hub | hero Resume + Continue Watching + Recently Watched (left); Downloads queue, Airing This Week, Live Now (right); source health chips in top bar; bottom now-playing bar; rail: Home, Discover, Library, Downloads, Live TV, Calendar, Settings | $0.0737 |
| `concept-b-discover.png` | Discover / source workbench | 3 panes: Sources/Lanes list (NEPU, Cinejoy Polaris/Nebula, Movy Seattle/Miami, IPTV, Pluto TV, Archive.org, Stremio addons) · result poster grid · selected-title detail with "Play from" stream rows, subtitles + audio chips | $0.0650 |
| `concept-c-library-downloads.png` | Library + Downloads | backdrop banner + filter chips, dense 6-col poster grid with FILE/NEPU/URL badges and progress bars, right Downloads drawer (active jobs with speed/ETA + recently imported) | $0.0634 |

Prompts: `prompt-a-home.txt`, `prompt-b-discover.txt`, `prompt-c-library.txt`; generator: `gen_concepts.py` (Image API, auto-drops rejected params). View copies (1376 px JPEG) in `view/`.

Total generation spend: **$0.202** (3 images, 0 retries). Balance after: see `GET /api/v1/credits` at time of run (~$67.8).

## Known render flaws (for the eye)
- A: bottom now-playing bar slightly overlaps the "Live Now" panel; poster row is cut by the bar (same overlay behaviour as the reference).
- B: filter controls appear twice (top bar + chips row) — pick one at build time.
- C: now-playing bar overlays the bottom poster row (intended as overlay, but reduces grid height).
- Mock text can garble on close read; do not quote it as real copy.
