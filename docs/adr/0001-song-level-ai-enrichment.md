# ADR-0001: Song-Level AI Enrichment (v2) and API Automation

- **Status:** Accepted (2026-11-30)
- **Scope:** LocalBeat Studio (primary), with shared tag and UI contracts in `LocalBeatServer` and `LocalBeat`
- **Related:** `../LocalBeat/GLOSSARY.md`, `docs/ai-enrichment-v2.md`

## Context

LocalBeat Studio's v1 AI enrichment (`core/src/ai_enrich.rs`, `gui/src/ai_enrich_tab.rs`, `cli/src/ai_enrich_cmd.rs`) had two structural limits:

1. **Album-only granularity.** Every song on an album received the exact same `GENRE` and `MOOD` tags. That fails on compilations, soundtracks, and multi-mood albums (where a single album mixes driving rockers with acoustic ballads), limiting both **Explore** discovery of forgotten deep cuts and AI-driven playlist building via `localbeat mcp`.
2. **Manual copy/paste workflow.** Exporting 60-album Markdown prompts and pasting JSON replies does not scale to 5,000+ songs and requires manual intervention after every new CD rip.

Analysis of late-2026 API pricing showed that text-only song classification (grouping songs by album so Artist/Album/Year context is shared) uses only ~0.25M input and ~0.30M output tokens for 5,000 songs — under \$1 on fast tiers (e.g., Gemini Flash-Lite Batch API at 50% off: ~\$0.07–\$0.41 for the entire library) and under \$0.002 per newly ripped album.

## Decision

### 1. Enrichment Granularity (`v2` Model)

- **Genre & Subgenre (`GENRE`)** remain **album-level by default**, with **per-song overrides** permitted for:
  - Compilations, Various Artists, and Movie Soundtracks, and
  - Genuine genre-outlier songs on a regular album (e.g., an acoustic folk ballad on a hard rock album, or a lone Christmas track).
- **Per-song attributes** are classified for every song individually:
  - **Moods** (`MOOD`, 1–3 values from taxonomy): purely emotional tone (moving `Late Night` out of Moods into Occasions).
  - **Energy** (`LOCALBEAT_ENERGY`, 1 value): `Low`, `Medium`, or `High`.
  - **Tempo** (`LOCALBEAT_TEMPO`, 1 value): `Slow`, `Mid`, or `Fast`.
  - **Vocal** (`LOCALBEAT_VOCAL`, 1 value): `Vocal`, `Instrumental`, or `Spoken`.
  - **Familiarity** (`LOCALBEAT_FAMILIARITY`, 1 value): `Hit`, `Album cut`, or `Deep cut`.
  - **Occasions** (`LOCALBEAT_OCCASION`, 0–2 values from taxonomy): setting/activity tags (starter set: `Dinner Party`, `Studying`, `Working Out`, `Walking in the Woods`, `Road Trip`, `Morning Coffee`, `Hosting / Hangout`, `Rainy Day`, `Focused Work`, `Unwinding`, `Late Night`, `Children's Gathering`).
  - **Song Year** (`LOCALBEAT_SONG_YEAR`, optional 4-digit year): original recording year when a song's recording year differs from its album's year (e.g., compilations, greatest hits, soundtracks). Stored in an additive tag so MusicBrainz's `ORIGINALYEAR`/`ORIGINALDATE` is never overwritten or lost.
- **Cross-cutting `Christmas` subgenre:** `Christmas` is added to the taxonomy as a cross-cutting subgenre allowed alongside any broad Genre (e.g., `Jazz; Vocal Jazz; Christmas`, `Pop; Christmas`, `Rock; Classic Rock; Christmas`).
- **Schema version marker:** Bump `LOCALBEAT_AI_ENRICHED` from `"v1"` to `"v2"`. Files still marked `"v1"` (or unmarked) are treated as candidates for `v2` song-level backfill.

### 2. Shared Tag & Wire Contract (All Three Repos)

Each format stores the new tags natively (preserving all existing tags such as `ACCURATERIP`, `CDTOC`, `MUSICBRAINZ_*`, and `ORIGINALDATE`):

| Concept | Vorbis / FLAC / Opus | MP3 (ID3v2) | M4A / MP4 (`com.apple.iTunes`) | Subsonic JSON (`LocalBeatServer`) | `localbeat-retag` JSON |
|---|---|---|---|---|---|
| Genres | `GENRE` (multi) | `TCON` (NUL-sep) | `©gen` (`; `-sep) | `genres: [{name}]` | `genres: [string]` |
| Moods | `MOOD` (multi) | `TMOO` (NUL-sep) | `MOOD` (`; `-sep) | `moods: [string]` | `moods: [string]` |
| Energy | `LOCALBEAT_ENERGY` | `TXXX:LOCALBEAT_ENERGY` | `LOCALBEAT_ENERGY` | `energy: string` | `energy: string` |
| Tempo | `LOCALBEAT_TEMPO` | `TXXX:LOCALBEAT_TEMPO` | `LOCALBEAT_TEMPO` | `tempo: string` | `tempo: string` |
| Vocal | `LOCALBEAT_VOCAL` | `TXXX:LOCALBEAT_VOCAL` | `LOCALBEAT_VOCAL` | `vocal: string` | `vocal: string` |
| Familiarity | `LOCALBEAT_FAMILIARITY` | `TXXX:LOCALBEAT_FAMILIARITY` | `LOCALBEAT_FAMILIARITY` | `familiarity: string` | `familiarity: string` |
| Occasions | `LOCALBEAT_OCCASION` (multi) | `TXXX:LOCALBEAT_OCCASION` (`; `-sep) | `LOCALBEAT_OCCASION` (`; `-sep) | `occasions: [string]` | `occasions: [string]` |
| Song Year | `LOCALBEAT_SONG_YEAR` | `TXXX:LOCALBEAT_SONG_YEAR` | `LOCALBEAT_SONG_YEAR` | `songYear: int` | `song_year: int` |
| Marker | `LOCALBEAT_AI_ENRICHED` | `TXXX:LOCALBEAT_AI_ENRICHED` | `LOCALBEAT_AI_ENRICHED` | `aiEnriched: string` | `ai_enriched: string` |

- All new `localbeat-retag` fields are optional so `v1` and `v2` clients remain wire-compatible.
- `core/src/phone_copy.rs` copies all `LOCALBEAT_*` tags (except `LOCALBEAT_SOURCE`, which it sets itself) onto synced Opus files — both from FLAC and from non-FLAC (`audio_source.rs`) sources.
- `core/src/library.rs` bumps `TAG_SCHEMA` (1 → 2) so cached local library entries re-read once.

### 3. API Integration, Automation, and Exception-Based Review

- **Provider abstraction:** Support a clean provider adapter in `localbeat-core` configured in `localbeat.json` (never committed):
  - **Google Gemini** (initial primary target): **Live API** (`generateContent` with structured JSON output) for single new rips, small runs, and free-tier keys; **Batch API** (`batchGenerateContent`, inline requests under 20 MB, 50% discount) for large backfills, persisting job state in `<config>/ai-enrich/batch.json` so Studio can be closed and resumed.
  - **Anthropic (Claude)** and **OpenAI-compatible** (OpenAI, OpenRouter, Ollama, LM Studio) behind the same trait so switching providers requires no workflow changes.
- **Manual copy/paste fallback:** Hidden in the Studio UI whenever an API provider is configured; kept available when no API key is set.
- **Automated enrichment for new CD rips (Studio-side, pre-push):** After a CD finishes ripping (and any CTDB repair finishes) and the drive has ejected, Studio automatically runs live API enrichment on the new album's local FLAC files *before* queuing the album in the outbox for the music server. If offline or the API fails, ripping is never blocked: the album still queues for the music server without `v2` tags and is picked up on the next enrichment pass.
- **Exception-based review:** High-confidence results with zero taxonomy warnings are **auto-applied** immediately (with per-song undo backups stored in `<config>/ai-enrich/backups/`). Only Low/Medium confidence results or out-of-taxonomy warnings enter the Review queue. An opt-in *"Review everything before writing"* mode supports testing small batches when tuning prompts or taxonomy.

### 4. Explore & Browse Semantics (All Surfaces)

- **Song-aware Browse (`core/src/browse.rs`, `LocalBeat` `Library.kt`):**
  - Every `Group` tracks both matching **songs** and **albums** (derived without flattening mixed-genre songs into a fake parent/child pair).
  - Genre hierarchy resolves against known broad genres rather than assuming `Album.genres[0]` is always the sole broad genre for every song on the album.
  - Cross-cutting subgenres (starting with `Christmas`) attach to their broad genre(s) without corrupting the hierarchy.
- **Albums / Songs toggle:** Explore pages for Genres, Subgenres, Moods, Occasions, and Decades provide an **Albums | Songs** switch:
  - Mood and Occasion pages default to **Songs**.
  - Genre, Subgenre, and Decade pages default to **Albums**.
  - Playing or shuffling a group queues **only the matching songs**, not mismatched songs from the same album.
- **Christmas exclusion by default:** **Shuffle all** and normal Genre / Mood / Occasion / Decade views exclude songs tagged `Christmas` unless `Christmas` is explicitly selected or an *"Include Christmas"* toggle is enabled.
- **MCP discovery (`localbeat mcp`):** `library_summary` and `search_songs` expose moods, occasions, energy, tempo, vocal, familiarity, and song year so AI assistants can build targeted playlists (including deep-cut rediscovery).

## Alternatives Considered

- **Server-side auto-enrichment watcher on the Mac Mini:** Rejected as primary path because it does not enrich local copies for offline/local-only users and duplicates AI client logic into `LocalBeatServer`. Running pre-push in Studio keeps one enrichment engine and delivers already-tagged FLAC files to the server in a single rsync.
- **Local LLM (Ollama) as primary engine:** Rejected as default due to weaker encyclopedic accuracy on album deep cuts; remains supported via the OpenAI-compatible adapter.
- **Dedicated `Holiday` broad genre for `Christmas`:** Rejected in favor of a cross-cutting `Christmas` subgenre so musical style (`Jazz` vs `Rock` vs `Classical` Christmas) is preserved, combined with default exclusion from non-Christmas shuffles.
- **Overwriting `ORIGINALYEAR` on compilations:** Rejected to preserve original MusicBrainz/Picard tags intact; additive `LOCALBEAT_SONG_YEAR` preserves both album release year and original recording year.
- **5-point Energy scale (`1–5`):** Rejected in favor of `Low / Medium / High` for stronger LLM consistency and cleaner Explore filter chips.

## Consequences

- **Glossary update required:** `../LocalBeat/GLOSSARY.md` currently defines **Mood** as *"a feeling tag on an album"* and does not yet define **Occasion**. It must be updated in step with the implementation across `LocalBeatStudio`, `LocalBeatServer`, and `LocalBeat`.
- **Re-sync / Opus regeneration:** Updating tags on the music server bumps each file's stamp by 1 ms (`LocalBeatServer` `stamp.rs`), which triggers server-side Opus cache regeneration cleanly. Synced phones pick up updated tags on next sync.
- **Existing `v1` files:** Remain valid and browsable throughout incremental migration; `v2` backfill runs piece by piece or in a single Gemini Batch API job.
