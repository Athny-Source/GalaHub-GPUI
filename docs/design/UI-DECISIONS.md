# UI direction — chosen concept set (owner decisions, 2026-12-23)

Owner picked the navy/gold "stream" style (G set) and gave these revisions; the H set (`concept-h1/h2/h3-*.png`) is the revised target.

## Chosen screens

| tab | concept | notes |
|---|---|---|
| **Home** | `concept-h1-home-v2.png` | G1 with **no now-playing bar** — the player bar only appears while a movie is actually playing and auto-hides with no mouse movement. |
| **Movies / Discover** | `concept-h2-discover-v2.png` | G2 revisions: no "All" chip (chips start at Movie); **no right detail sidebar** — poster grid spans full width; hovering a poster shows a **bookmark icon + download icon** in the top-right corner and a gold **▶ PLAY** bar at the bottom of the image. Left SOURCES pane stays (lanes + status/speed). |
| **Library** | `concept-h3-library-v2.png` | G3, with the top banner as a **movie showcase** that rotates through a random list from the library (carousel dots + Shuffle + prev/next). Poster wall + right Downloads panel unchanged. |

Dropped:
- **Live TV / EPG tab (G4)** — owner: not going to have live TV as it is; the tab is pointless. No Live tab in the rail.
- **Discover right detail panel** — replaced by per-card hover actions (Play / Bookmark / Download).
- **"All" filter chip** on Discover.

Other standing decisions:
- Rail: slim 64px icon-only (navy stream style), active icon in gold square. No "Live TV" entry; keep the rest (Home, Library, Movies, TV, Anime, Sources, Downloads, Settings as applicable).
- Style tokens: deep navy bg `#0a0e17`, panels `#101627`, gold accent `#f5b942`, pill tags, rounded 14–20px, 12–13px UI type.
- Home content: hero (Library Spotlight) · Source Hub Tiles (NEPU, Cinejoy, Movy, IPTV, Twitch, Pluto TV) · Continue Watching · Downloads row.
- Poster mass storage: see `POSTER-STORAGE.md`.
- Download source arbitration (auto-pick fastest source, NEPU last fallback): see `DOWNLOAD-ARBITRATION.md`.
