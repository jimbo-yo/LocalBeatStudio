# ADR-0002: Lyrics from LRCLIB, embedded in the FLAC

- **Status:** Accepted (2026-12-17)
- **Scope:** LocalBeat Studio (fetches and writes), LocalBeatServer (serves),
  LocalBeat (shows, later)
- **Related:** `../LocalBeat/GLOSSARY.md` (Lyrics, Synced lyrics,
  Instrumental), `../LocalBeat/docs/control.md` ("Studio fetches or measures
  and writes tags or files; the server and phone only read"),
  ADR-0001 (`engine/src/retag.rs`, the same write path)

## Context

Songs have no lyrics. The suite's plan (LocalBeat `docs/control.md`) already
said: lyrics from LRCLIB, fetched by Studio, written as a `.lrc` file or a
LYRICS tag, personal use only; the phone only reads files. This ADR settles
the details. Nothing about lyrics existed in code before it.

## Decision

1. **Purpose.** Lyrics are part of the library (in the files, readable by
   every app), and Studio's Now Playing is the first place that shows them.
2. **Source: LRCLIB only** (lrclib.net: free, no key, synced and plain).
   Through the core HTTP client at 1 request/s, like MusicBrainz.
3. **Synced first.** Keep synced lyrics (LRC) when LRCLIB has them, else
   plain. LRCLIB's `instrumental: true` is recorded so the song is never
   looked up again.
4. **Storage: an embedded `LYRICS` tag**, holding LRC text when synced, plain
   text otherwise (the convention OpenSubsonic servers read). No sidecar
   `.lrc` files. Library contract change: recorded in all three repos.
   Opus copies keep it with no change: both encoders
   (`LocalBeatServer/server/src/opus.rs`, `core/src/phone_copy.rs`) copy
   every tag but ReplayGain/R128 and the picture.
5. **Which songs: FLAC only**, wherever it is: local files and the server's
   FLAC library. Server copies are written in place through
   `localbeat-retag` (a new `lyrics` field on its JSON line, like ADR-0001's
   genres and moods, then a rescan), so only from an admin computer with the
   writer key on the home network; listener computers only read. Studio sends
   lyrics to the server only if it lists the `songLyrics` extension (an older
   server would ignore the field and still answer `updated`).
   Miscellaneous (MP3/AAC) is out for now; `.m4p` never.
6. **When fetched**: one fetch-and-write path in core, used by
   - a resumable batch: `localbeat lyrics [--album ID]` and a "Find lyrics"
     section on the Review tags page (progress, counts of synced / plain /
     instrumental / not found, Stop);
   - rips and imports, while the album's tags are written, so the files carry
     lyrics when queued in the outbox. A failed or offline lookup never
     delays or fails a rip (the first failed lookup ends it; only the files
     here are written, the server gets them with the album); the song waits
     for the batch or Find lyrics;
   - on demand: "Find lyrics" in Now Playing's Lyrics tab.
7. **Matching.** `/api/get` with track artist, title, album and duration;
   if nothing, `/api/search` and take the closest. Accepted only if LRCLIB's
   duration is within **±2 s** of the file's. Anything else is not found: no
   fuzzy guesses, no "close" results to review.
8. **State.** `<config>/lyrics/state.json`, keyed by the song's local path
   (`server:<path>` for a song only on the server; Studio's library has no
   recording IDs): synced / plain / instrumental / not found, the date, and
   the MD5 of the lyrics we wrote. Only found lyrics are written into files. Instrumental is never
   retried; not found is retried after 90 days. The file is per computer: two
   admin computers may both ask LRCLIB, which is harmless (rule 9 stops a
   second write).
9. **Existing lyrics win.** A file that already has `LYRICS` or
   `UNSYNCEDLYRICS` (Picard, an older rip, an import) is never overwritten.
   Exception: lyrics Studio wrote itself (recorded in the state file) are
   upgraded from plain to synced when LRCLIB later has them. "Ours" = the
   text's MD5 matches the one in the state file. The server applies the same
   rule itself (compare-and-swap): the retag line carries `lyrics_ours_md5`,
   and the server answers `kept <path>` when other lyrics are there. Since
   only lyrics we wrote are ever replaced, the undo is removing ours (by the
   same fingerprint), not a backup file.
10. **Studio shows them** in a fourth Now Playing tab, **Lyrics** (after
    Queue, Details, Visualizer): synced = the current line highlighted and
    followed, click a line to seek; plain = scrollable text; none = says so,
    with "Find lyrics". Lyrics on the stage come later.
11. **Server and phone.** LocalBeatServer gets OpenSubsonic
    `getLyricsBySongId` (the `songLyrics` extension) reading `LYRICS`. The
    phone app's Lyrics view is a later, separate step in the LocalBeat repo,
    using that call.
12. **Words** (GLOSSARY): Lyrics; Synced lyrics (avoid "timed", "karaoke");
    Instrumental. The button is "Find lyrics".

## Consequences

- The library contract gains `LYRICS`; the three CLAUDE.md files say so.
- Writing a tag rewrites FLAC metadata in place (audio untouched); server
  copies change on disk and are rescanned, so their song IDs stay (path-only
  IDs, LocalBeatServer ADR-0001).
- A whole-library batch at 1 request/s takes hours (about 3 h for 10,000
  songs); it resumes, so that's acceptable.
- Lyrics are for personal use only; they leave the house only inside the
  user's own files.

## Not chosen

- Sidecar `.lrc` files: would need pushing and syncing on their own, and
  separate handling for Opus copies.
- Genius / Musixmatch: keys, scraping or paid licences.
- Fuzzy matching with a review step: wrong lyrics are worse than none.
- Keeping the lookup state on the server: more work for a rare case (two
  admin computers).
