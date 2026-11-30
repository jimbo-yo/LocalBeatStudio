# AI Enrichment v2 — Design & Phased Implementation Plan

Architecture decision record: [ADR-0001](adr/0001-song-level-ai-enrichment.md).

This plan redesigns LocalBeat's AI enrichment from manual album-level tagging (`v1`) to automated, song-level enrichment (`v2`) with direct API support (starting with Google Gemini Live + Batch APIs), exception-based review, song-aware **Explore** across the suite, and richer `localbeat mcp` playlist discovery.

---

## 1. Taxonomy `v2` (`<config>/ai-taxonomy.json`)

Bumps `version` from `"v1"` to `"v2"` and adds:

1. **`cross_cutting_subgenres`**: `["Christmas"]` — allowed alongside any broad `Genre` (e.g., `Jazz; Vocal Jazz; Christmas`).
2. **`moods`** (emotional tone only — `Late Night` moves to `occasions`):
   `Upbeat`, `Energetic`, `Driving`, `Chill`, `Acoustic`, `Melancholy`, `Introspective`, `Gritty`, `Soulful`, `Dreamy`, `Epic`, `Playful`, `Nostalgic`.
3. **`occasions`** (0–2 per song; editable in `ai-taxonomy.json`):
   `Dinner Party`, `Studying`, `Working Out`, `Walking in the Woods`, `Road Trip`, `Morning Coffee`, `Hosting / Hangout`, `Rainy Day`, `Focused Work`, `Unwinding`, `Late Night`, `Children's Gathering`.
4. **Fixed per-song enums:**
   - `energy`: `Low` | `Medium` | `High`
   - `tempo`: `Slow` | `Mid` | `Fast`
   - `vocal`: `Vocal` | `Instrumental` | `Spoken`
   - `familiarity`: `Hit` | `Album cut` | `Deep cut`
   - `song_year`: optional `u16` (populated only when the song's original recording year differs from the album year, e.g. compilations, greatest hits, soundtracks).

**Migration of existing `ai-taxonomy.json`:** When loading a `"v1"` file on disk, upgrade cleanly in place (preserving any user-customized genres/subgenres/moods while adding `cross_cutting_subgenres` and `occasions` and bumping `version` to `"v2"`).

---

## 2. Prompt & JSON Output Schema (Album-Grouped, Song-Rated)

Each API request sends **1–4 albums** (~15–50 songs) grouped by album so Artist/Album/Year context is shared and output stays compact (~45–60 tokens/song):

```json
{
  "albums": [
    {
      "album_id": "a1b2c3d4",
      "broad_genre": "Rock",
      "subgenres": ["Classic Rock", "Blues Rock"],
      "christmas": false,
      "songs": [
        {
          "id": "9f8e7d6c",
          "moods": ["Driving", "Gritty"],
          "energy": "High",
          "tempo": "Fast",
          "vocal": "Vocal",
          "familiarity": "Hit",
          "occasions": ["Road Trip", "Working Out"],
          "confidence": "high",
          "note": ""
        },
        {
          "id": "1a2b3c4d",
          "broad_genre": "Folk & Country",
          "subgenres": ["Contemporary Folk"],
          "moods": ["Acoustic", "Introspective"],
          "energy": "Low",
          "tempo": "Slow",
          "vocal": "Vocal",
          "familiarity": "Deep cut",
          "occasions": ["Walking in the Woods", "Rainy Day"],
          "song_year": 1971,
          "confidence": "high",
          "note": ""
        }
      ]
    }
  ]
}
```

- `broad_genre` / `subgenres` / `christmas` on a song are **optional overrides**; when omitted, the song inherits the album's values. Compilations/soundtracks instruct the model to supply per-song genres.
- Each song gets a stable 8-hex-char `song_id` (MD5 of album key + disc + track + normalized title, or server path) so responses match unambiguously even on multi-disc sets.
- Validation checks every song against `Taxonomy`: unknown broad genre, subgenre, mood, or occasion produces a `warning` on that song and routes the album/song into the exception review queue.

---

## 3. Provider & Batch API Architecture (`core/src/ai_provider.rs`)

Configured under `ai` in `<config>/localbeat.json` (never committed):

```json
{
  "ai": {
    "provider": "gemini",
    "model": "gemini-3.5-flash-lite",
    "api_key": "...",
    "base_url": "",
    "auto_enrich_on_rip": true,
    "auto_apply_high_confidence": true
  }
}
```

### Provider trait
- **`GeminiProvider`** (priority #1):
  - **Live mode:** `POST https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent` with `responseMimeType: "application/json"` (and `responseSchema` to guarantee valid JSON).
  - **Batch mode:** `POST https://generativelanguage.googleapis.com/v1beta/models/{model}:batchGenerateContent` using inline `requests` (for up to ~20 MB payload — easily fits 5,000+ songs in one job; chunk into multiple batch jobs if a library exceeds ~15 MB).
  - **Persistent batch job state** (`<config>/ai-enrich/batch.json`): stores batch job name/ID, submitted album IDs, model, created timestamp, and status so Studio/CLI can exit and later poll (`GET /v1beta/{batch_name}`) to import & apply results.
  - Rate-limit / 429 exponential backoff for live mode (especially helpful for Gemini Free Tier keys).
- **`AnthropicProvider`**: Messages API (`x-api-key`, prompt caching on taxonomy system prompt).
- **`OpenAiCompatProvider`**: `/v1/chat/completions` with `response_format: { type: "json_object" }` — covers OpenAI, OpenRouter, Ollama, and LM Studio.

---

## 4. Phased Implementation Order

### Phase 1 — Shared Tag Contract (`LocalBeatStudio` + `LocalBeatServer`)
Keep both repos in lockstep before writing any `v2` tags.

1. **`LocalBeatStudio` (`core/src/ai_enrich.rs`, `core/src/library.rs`, `core/src/server_library.rs`, `core/src/audio_source.rs`, `core/src/phone_copy.rs`):**
   - Add `Song` fields: `energy`, `tempo`, `vocal`, `familiarity`, `occasions`, `song_year` (all `#[serde(default)]`).
   - Bump `library::TAG_SCHEMA` from `1` to `2` so existing local `library.json` caches re-read once.
   - Extend `write_tags_to_file` and native readers (FLAC, Ogg Vorbis, Opus, MP3 ID3v2 `TXXX`, M4A `com.apple.iTunes` freeform atoms) with round-trip unit tests for every format.
   - Verify `audio_source.rs` forwards `LOCALBEAT_*` tags when converting non-FLAC Miscellaneous files to Opus for phone sync (FLAC already forwards all non-ReplayGain tags in `phone_copy.rs`).
   - Update `server_library::song_from` to parse `energy`, `tempo`, `vocal`, `familiarity`, `occasions`, `songYear`.
2. **`LocalBeatServer` (`server/src/tags.rs`, `server/src/retag.rs`, `server/src/library.rs`, `server/src/subsonic.rs`):**
   - Extend `tags::Tags` and `tags::Change` to read/write the 6 new fields across FLAC/Opus/Vorbis/MP3/M4A (with `tests/tags.rs` round-trip coverage).
   - Extend `retag::RetagRequest` with optional `energy`, `tempo`, `vocal`, `familiarity`, `occasions`, `song_year` (backward compatible with `v1` lines).
   - Return `energy`, `tempo`, `vocal`, `familiarity`, `occasions`, and `songYear` in Subsonic song JSON objects (`getAlbum`, `getSong`, `search3`, playlists).
3. **`LocalBeatStudio` (`engine/src/retag.rs`):**
   - Update `apply_proposals` to write per-song tags locally and send per-song (or identical-tag-grouped) `localbeat-retag` lines to the server.
   - Upgrade `UndoRecord` to store per-song previous `OldFileTags` for both local and server paths so undo restores every track cleanly.

### Phase 2 — Song-Level Enrichment Engine, API Client & Backfill (`LocalBeatStudio`)
1. **`core/src/ai_enrich.rs`:**
   - Upgrade `Taxonomy` to `v2` (`cross_cutting_subgenres`, `occasions`, updated `moods`, `v1`→`v2` upgrade on load).
   - Replace album-only `Proposal` with `AlbumProposal { album_id, ..., album_broad_genre, album_subgenres, songs: Vec<SongProposal> }`.
   - Build album-grouped `v2` prompt generator + tolerant JSON parser + validator.
   - Add per-song stats (`songs_enriched_v2`, `songs_v1_only`, `songs_unenriched`, `pending_exceptions`).
2. **`core/src/ai_provider.rs`:**
   - Implement `GeminiProvider` (Live + Batch API + persistent `batch.json` job tracking), `AnthropicProvider`, and `OpenAiCompatProvider`.
   - Dry-run cost estimator (shows estimated tokens and cost before starting a live or batch run).
3. **CLI (`cli/src/ai_enrich_cmd.rs`):**
   - `localbeat ai-enrich run [--limit N] [--review-all] [--re-enrich]`: resumable live runner with progress and exception routing.
   - `localbeat ai-enrich batch submit [--limit N]`: submits a Gemini Batch API job and saves state.
   - `localbeat ai-enrich batch status` / `localbeat ai-enrich batch collect`: polls job, auto-applies high-confidence songs, queues exceptions for review.
   - Keep `export` / `import` / `followup` working as fallback when no API is configured (or explicitly invoked from CLI).
4. **Rip-time Automation (`engine/src/lib.rs`):**
   - Right after rip + optional CTDB repair succeed (and after CD eject, before `queue_for_server`), if `prefs.ai.enabled() && prefs.ai.auto_enrich_on_rip`:
     - Run live enrichment on the newly ripped album directory.
     - Auto-apply high-confidence songs directly to the local FLAC files; stage any low/medium confidence or warning songs into `pending.json` and emit an `Event::Note` / UI badge.
     - On network/API failure, log an `Event::Note` and still proceed with `queue_for_server` so ripping is never blocked.
5. **GUI (`gui/src/settings_tab.rs`, `gui/src/ai_enrich_tab.rs`):**
   - **Settings → AI Enrichment:** Provider selector (Gemini / Anthropic / OpenAI-compatible), API key (masked), model picker, "Test connection" button, toggles for *Auto-enrich new CD rips* and *Auto-apply high-confidence results*.
   - **AI Genres & Moods tab:**
     - When API is configured: hide manual Copy/Paste prompt controls; show **Enrich N remaining (Live)**, **Submit Batch Job (50% off, Gemini)** with live status/collect banner when a batch is in flight, *"Test on 5 albums (review all)"* starter button, and the **Exception Review Queue** grouped by album with expandable song rows (inline chips for Moods, Occasions, Energy, Tempo, Vocal, Familiarity, Genre override, plus Follow-up discussion).
     - When no API is configured: keep the existing manual Copy/Paste prompt workflow visible with a subtle prompt pointing to Settings.

### Phase 3 — Song-Aware Explore, Christmas Exclusion & `localbeat mcp` (`LocalBeatStudio`)
1. **`core/src/browse.rs`:**
   - Redesign `Group` to hold both `songs: Vec<usize>` and `albums: Vec<usize>`.
   - Add `Browse::occasions` (and optional Energy / Familiarity facets or filter chips).
   - Fix broad-genre / subgenre resolution so mixed-genre songs on one album never create false subgenres under the first track's genre, and cross-cutting `Christmas` attaches cleanly without polluting other broad genres.
   - Add `exclude_christmas: bool` filtering (default `true` for **Shuffle all** and non-Christmas views; `false` when browsing `Christmas` or when the user enables *"Include Christmas"*).
   - Use `song.song_year.or(song.year)` for song-level Decade grouping while keeping `album.year` for album-level Decade grouping.
2. **`gui/src/library_ui/explore.rs`:**
   - Add **Occasions** section to Explore (alongside Moods, Genres, Decades).
   - Add **Albums | Songs** toggle on Genre, Subgenre, Mood, Occasion, and Decade pages (default **Songs** on Mood/Occasion, **Albums** on Genre/Decade).
   - Ensure **Play** and **Shuffle** queue only the matching songs in the active group/filters (respecting Christmas exclusion).
   - Show song-level tags (and quick edit/re-enrich trigger) on Album/Song details.
3. **`cli/src/mcp_cmd.rs`:**
   - Read `moods`, `occasions`, `energy`, `tempo`, `vocal`, `familiarity`, `songYear` from `LocalBeatServer` song JSON.
   - Extend `library_summary` with Mood, Occasion, Energy, and Familiarity counts.
   - Extend `search_songs` parameters: `mood`, `occasion`, `energy`, `tempo`, `vocal`, `familiarity`, `include_christmas` (default `false`), and use `song_year` for decade filtering.
   - Update `INSTRUCTIONS` so Claude/AI clients know how to discover deep cuts and filter by mood/occasion/energy.

### Phase 4 — Phone, Android Auto & TV App (`LocalBeat`)
1. **Update `../LocalBeat/GLOSSARY.md`:**
   - Update **Mood** definition from *"a feeling tag on an album"* to *"a feeling tag on a song, written by Studio's AI Genres & Moods tool"*.
   - Add **Occasion** (*"a setting or activity tag on a song, e.g. Dinner Party, Road Trip, Walking in the Woods"*).
   - Note cross-cutting **Christmas** and song-level **Explore** views.
2. **Tag & server parsing (`tags/OggTags.kt`, `server/SubsonicServer.kt`, `library/Library.kt`):**
   - Parse `LOCALBEAT_ENERGY`, `LOCALBEAT_TEMPO`, `LOCALBEAT_VOCAL`, `LOCALBEAT_FAMILIARITY`, `LOCALBEAT_OCCASION`, `LOCALBEAT_SONG_YEAR` from synced Opus Vorbis comments and from `LocalBeatServer` JSON.
   - Mirror `core/src/browse.rs` rules: song-aware groups, cross-cutting `Christmas`, default Christmas exclusion.
3. **UI (`ui/` + Android Auto `BrowseTree` + TV app):**
   - Add Occasions in Explore, Albums | Songs switch on group pages, and matching-song-only Play/Shuffle.

---

## 5. Recommended Rollout Workflow for Your 5,000+ Song Library

1. Deploy **Phase 1 + Phase 2** (Studio + `LocalBeatServer` retag/scanner).
2. Add your Gemini API key in Studio Settings and click **"Test on 5 albums (review all)"** (live API, ~\$0.01) — inspect song-level moods, occasions, energy, and familiarity; tweak `ai-taxonomy.json` if desired.
3. Submit the full 5,000-song backfill via **Gemini Batch API** (50% off, ~\$0.10–\$1.50 depending on Flash-Lite vs Flash).
4. When the batch completes, Studio auto-applies high-confidence songs, pushes tags to the music server in one SSH session, triggers a server scan, and leaves only Low/Medium confidence exceptions in your Review queue.
5. Enable **Auto-enrich new CD rips** — every future disc is enriched automatically right after ripping, before it hits the outbox.
