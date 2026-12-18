# LocalBeat Studio

Desktop app (Rust, Linux + Windows) for a personal music library: rips CDs to
verified FLAC (AccurateRip / CUETools DB, repair of damaged discs), tags them
from MusicBrainz with cover art, plays the library, fixes tags on older files
(MusicBrainz + AcoustID), and syncs Opus copies to an Android phone.

Repo history: started 2026-11-04 as "CDRipPipeline", a set of shell/Python
scripts (whipper, then cyanrip). The Rust app (first called "ripshelf")
replaced them all; the scripts were deleted 2026-11-14 and are kept at git tag
`scripts-final`. The old day-by-day notes, with test results per disc and the
reasons behind most rules below, are in **`docs/history.md`**.

## The LocalBeat suite (change contracts together)

| Repo | What |
|---|---|
| this one | LocalBeat Studio (`localbeat-studio`) + CLI (`localbeat`) |
| `../LocalBeat` | Android player app (Pixel 9). Reads the phone folder Studio syncs |
| `../LocalBeatServer` | Mac Mini server (`/srv/music/FLAC`, `/srv/music/Miscellaneous`), streams Opus on demand |

Each repo's CLAUDE.md records the library contract below. If you change
folder names, tags, the phone record, Opus settings, or the playlist /
users-and-devices contract (LocalBeat `docs/control.md`), update all three
repos. The LocalBeat mark (`gui/assets/localbeat.svg`, gold disc #F2B33D +
navy #1B2A3A note) is also shared (`docs/brand/` in the other two).

**Shared interface** (2026-11-23): Studio, the phone app and Android Auto
use one map of the library and one vocabulary. The single copy of the terms
is LocalBeat **`GLOSSARY.md`** (Queue, not Up Next; music server; CD rip;
Kept vs Synced…), the plan **`docs/ui-refinement.md`** there. Change wording
in step with them. CD rip = from a FLAC: the FLAC library here, a server song
with `suffix` flac, or a phone copy tagged `LOCALBEAT_SOURCE=CD` (written by
`core/src/phone_copy.rs`).

## Development environment

- Tested on Linux (Fedora, Ubuntu) and Windows (MSVC). The minimum machine
  from 2026-12-09 is the Intel Xe laptop (everything moved to it); Studio
  must still run without a GPU (the visualizer falls back). Personal machine/SSH
  details live in `CLAUDE.local.md` (gitignored).
- **Windows checkouts have CRLF line endings** (git `core.autocrlf=true`;
  the committed files are LF). Scripts or config copied from one to WSL, the Mac server or another Linux machine break. Copy from git instead (`git show
  HEAD:path`, after committing) or from a WSL/Linux clone, and check before
  running: `grep -lc $'\r' FILES` must list nothing. On 2026-11-28 a server
  install staged from the Windows checkout failed with `env: 'bash\r': No
  such file or directory` (LocalBeatServer CLAUDE.md, "Copying from a
  Windows checkout").
- The music libraries are NOT synced between machines (the server will become
  the one copy: `docs/server-library.md`).

## Layout

Cargo workspace at the repo root (edition 2024):

- `core/` (`localbeat-core`): no OS code, no UI. Rip rules (`rip.rs`,
  `secure_read.rs`, `vote.rs`), AccurateRip (`accuraterip.rs`), CUETools DB
  (`ctdb.rs`, `ctdb_repair.rs`, `repair_disc.rs`), MusicBrainz
  (`musicbrainz.rs`), covers (`cover.rs`, `covers.rs`), FLAC write/read
  (`flac_encode.rs` = libFLAC, `flacfile.rs`), other formats (`audio_source.rs`,
  Symphonia), Opus copies (`phone_copy.rs`), phone sync plan (`phone_sync.rs`),
  library scan (`library.rs`), tag enrichment (`enrich.rs`, `enrich_review.rs`,
  `acoustid.rs`), prefs/offsets/server settings (`config.rs`), server outbox
  (`outbox.rs`), joining the server (`join.rs`: protocol, WireGuard keys), Subsonic client (`subsonic.rs`, playlists & per-device `localbeatKept` included),
  matching "Artist - Title" lists to library songs (`song_match.rs`), importing music not ripped
  here (`import.rs`: group by tags, MusicBrainz/AcoustID proposals, lossless → FLAC (any rate/depth,
  `flac_encode::write_flac_pcm`), lossy → Miscellaneous as is, queued in the outbox), the server's albums in the
  library + song cache (`server_library.rs`), lyrics from LRCLIB (`lyrics.rs`:
  lookup, LYRICS read/write, state; docs/adr/0002-lyrics.md), naming, locks, HTTP (1
  req/s, 503 retries)
- `platform/` (`localbeat-platform`): CD drives (`drive.rs`, `linux.rs`,
  `windows.rs`; reads via cd-da-reader), phone control over adb (`phone.rs`: `control_call`, `adb_pair`, `adb_connect`), phone notifications (`phone_notify.rs`), the WireGuard tunnel (`tunnel.rs`)
- `engine/` (`localbeat-engine`): the rip session (rip_loop per drive,
  `Event`s, `Frontend` trait), notifications summary, sending the outbox to
  the server (`push.rs`: rsync over SSH, scan, catalogue check), joining the server (`join.rs`),
  taking albums/songs out of the library (`remove.rs`: the server's copy over
  the writer key's `localbeat-remove` into the Mac's `/srv/music/Removed`,
  then this computer's to the Recycle Bin, `trash` crate)
- `player/` (`localbeat-player`): playback engine, no UI (Symphonia → cpal,
  gapless, exact seek); `visual.rs`: a lock-free tap on what the sound card
  is given (`Player::scope`), the spectrum analyser (FFT, log bands) and a
  song's loudness outline for the waveform seek bar
- `cli/` (`localbeat`): `rip [--loop]`, `check`, `drives`, `toc`,
  `read-track`, `identify`, `offset`, `phone`, `enrich`,
  `fingerprint`, `superseded`, `repair`, `ctdb`, `library`, `play`, `notify`,
  `eject`, `server [set|off|check|trust]`, `outbox [add]`, `push`, `join`, `pair`,
  `playlist [list|show|new|add|remove|move|rename|share|delete|users]`,
  `match` (`playlist_cmd.rs`; `--json` for scripts and AI), `mcp` (`mcp_cmd.rs`:
  MCP server over stdio for AI tools, `claude mcp add localbeat -- localbeat mcp`),
  `player [status|play|pause|toggle|next|prev|seek|shuffle|repeat|queue|playlists|version]`
  (`player_cmd.rs`: the LocalBeat app on the phone, live over adb; `phone::control_call`)
- `gui/` (`localbeat-studio`, eframe/egui 0.37): pages Library, Rip, Phone,
  Server (`server_tab.rs`; sender thread `server_push.rs`), Import (`import_tab.rs`: Add folder/files
  via rfd, a pasted path or dropped on the window; nothing written until Import), Review tags,
  Repairs, Playlists (`playlists_ui.rs`, server playlists), Settings (`settings_tab.rs`: joining the server, folders, phone,
  prerequisites, drives; opens on a new install; "Server status" window
  `server_status.rs`: the server's fastfetch, disks, library sizes, via
  `Subsonic::server_status`, LocalBeatServer's `getServerStatus`). Rip/Server/Review/Repairs
  and the rip watcher only on an admin computer (`Prefs::role`,
  docs/joining.md); MPRIS (`media_keys.rs`); visualisations (`visualizer.rs`:
  spectrum strip in the player bar, Now Playing's Visualizer tab with
  Terrain / Particles / Liquid / Spectrum / Scope in the cover's colours
  with beat pulses. Terrain, Particles and Liquid run on the GPU
  (`viz_gpu.rs` + `viz.wgsl`: wgpu shaders through an egui paint callback,
  drawn off-screen with a depth buffer, then copied in; Liquid = feedback
  between two images). No usable GPU (software adapter such as llvmpipe,
  shaders refused, or `LOCALBEAT_VIZ=cpu`) = Terrain/Particles drawn with
  egui's painter and no Liquid; `LOCALBEAT_VIZ=gpu` forces the GPU path
  (screenshots in a VM). The activity log says which; the stage
  (`LibraryUi::stage_ui`: Fill window or Full screen / F11 / double-click,
  song card, keys Esc F ↑↓ 1-5 C Space ←→, auto-cycle; style + auto-cycle
  saved in player.json); waveform seek bars, outlines decoded on a
  background thread per song); design system "Listening Room" in
  `theme.rs` (shared with the phone app; replaced "Prism" on 2026-12-08)
- `tools/`: `install-linux.sh`, `install-windows.ps1`, `cmake-libdir-lib` (Fedora build fix),
  `import-tunnel.py NAME` (a laptop's WireGuard tunnel to the server +
  Studio's login, step 3), `import-tunnel.ps1 [NAME] [-Admin]` (Windows:
  wraps `localbeat join`)
- `docs/`: design notes (below) and `history.md`

## Build, test, install

- Fedora: `sudo dnf install rust cargo rustfmt clippy cmake gcc gcc-c++
  alsa-lib-devel`. Ubuntu: `sudo apt install build-essential cmake
  libasound2-dev` + rustup or distro Rust. Windows: `winget install
  Kitware.CMake` (a new shell may need `C:\Program Files\CMake\bin` on PATH)
- `cargo test --workspace`; online tests: `cargo test -p localbeat-core --
  --ignored`
- Fedora RPM (2026-11-17): `tools/build-rpm.sh` (in WSL Fedora 45 or on
  Fedora; needs rpm-build rpmdevtools desktop-file-utils) builds
  `packaging/localbeat-studio.spec` from HEAD -> ~/rpmbuild/RPMS/x86_64/
  (16 MB; /usr/bin/localbeat{,-studio}, menu entry, icons; Recommends rsync,
  openssh-clients, android-tools, NetworkManager, wireguard-tools). Install:
  `sudo dnf install ./localbeat-studio-*.rpm`. No Windows installer yet
- Install on Linux: `tools/install-linux.sh` (release build, ~10-13 min the
  first time) → `~/.local/bin/localbeat{,-studio}`, menu entry, icons. It uses
  `install` (new inode), so a running copy is undisturbed
- Install on Windows: `pwsh -File tools\install-windows.ps1` (installs CMake,
  MSYS2's rsync + ssh in `C:\msys64`, adb via Google.PlatformTools; release
  build) → `%LOCALAPPDATA%\Programs\LocalBeat Studio\` (on the user PATH),
  Start menu entry. A running exe is renamed aside (`*.old-*`, cleaned next
  time). The exe icon is `gui/assets/localbeat.ico`, embedded by `gui/build.rs`
- Windows specifics (2026-11-16):
  - Server push needs an MSYS2/Cygwin/cwRsync rsync run with the ssh from
    its own folder (`push::Rsync::find`; Windows' OpenSSH hangs with it, and
    rrsync on the server rules out scp/sftp). Paths go as `/c/...`
    (`PathStyle`). `ssh-keyscan`/`ssh-keygen` are Windows' own OpenSSH
  - Phone over Wi-Fi = adb wireless debugging (KDE Connect for Windows can't
    mount storage; `phone::KDECONNECT_STORAGE` is false there). Pair once on
    the Phone page or `localbeat pair IP:PORT CODE`
  - Media keys: SMTC via souvlaki with the main window's HWND
  - Console programs are started with `localbeat_platform::command` (no
    console window flashing up from the GUI)
- Screenshots / layout work without a disc: `LOCALBEAT_DEMO=1` (also `phone`,
  `review`, `import`, `sr2`, `choice`, `alert`, `repairs`, `playlists`, `playlist`,
  `now`, `now-details`, `now-viz`, `now-lyrics`, `stage`, `stage-particles`,
  `stage-liquid`)
- Build quirks:
  - Fedora: `.cargo/config.toml` points `CMAKE_x86_64_unknown_linux_gnu` at
    `tools/cmake-libdir-lib` (adds `-DCMAKE_INSTALL_LIBDIR=lib` and turns off
    CMake IPO for opus-static-sys) and sets `-ffat-lto-objects` for
    libopusenc. After changing the wrapper, delete
    `target/*/build/opus-static-sys-*` (CMake caches it). Harmless on Ubuntu
  - Windows/MSVC: opus symbols get lost with LTCG; `core/build.rs` links
    opus.lib directly. Dependencies are built optimised even in dev (debug CRT
    mismatch otherwise, and debug Symphonia is very slow)
  - GUI on Linux forces `WGPU_BACKEND=gl` (Vulkan garbled all text on the
    Haswell laptop)
  - egui 0.37 API: `fn ui(&mut self, ui, frame)`, `egui::Panel::top/bottom/
    left(..).show(ui, ..)`; TopBottomPanel/SidePanel/update() are gone. A
    bottom Panel reserves ~10 px less than it draws
  - A hidden/minimised window gets no frames on KDE Wayland: anything that
    must keep running (MPRIS, repeat) lives off the UI thread

## Names kept on purpose

Renamed ripshelf → LocalBeat Studio on 2026-11-11 (app id `localbeat-studio`,
MPRIS `org.mpris.MediaPlayer2.localbeat`, prefs `localbeat.json`; old
`ripshelf.json` still read). Unchanged on purpose: `~/.config/rip-cd`,
`~/.cache/rip-cd` and the phone's `Music/.ripshelf-sync.json` (the LocalBeat
app reads it: rename only together with that repo).

## Files and folders

- Library: `~/Music/FLAC` (`FLAC_DIR`), plus Miscellaneous (`MISC_DIR` /
  Settings, old AAC/MP3/.m4p kept as they are). `~/Music/Superseded`: Misc
  albums that duplicate a FLAC album (`localbeat superseded --move`)
- Config `~/.config/rip-cd/` (Windows `%APPDATA%\rip-cd\`): `offsets`,
  `localbeat.json` (prefs, AcoustID application key, `server` settings with
  the music server secret: never in git), `outbox.json` (albums for the
  server; imported Miscellaneous ones named `Miscellaneous:Artist/Album`, sent to
  the server's `Miscellaneous/`), `server_known_hosts` (the server's pinned SSH host key),
  `player.json` (playback session), `enrich/` (state + undo backups),
  `superseded.json`
- Cache `~/.cache/rip-cd/`: `rejected/<Artist - Album>/` (rejected tracks,
  their reads in `reads/`, `repair.json`), `library.json`, `covers/`,
  `server-library.json` (the server's catalogue), `server-songs/` (songs
  played from the server, max 4 GB, one folder per album id), locks
  `lock-<drive>`, `lock-phone`, `lock-server-push`, `lock-outbox`,
  `lock-album-<crc>` (a disc ripping into it), `sync-work/`

## Library contract (shared with LocalBeat and LocalBeatServer)

- `Artist/Album/NN. Artist - Title.flac`; multi-disc sets in one folder as
  `2.07. Artist - Title.flac`; `cover.jpg` + embedded front cover (type 3);
  `<Album>[ CDn].log` rip log. Windows-safe names (`?` → `？` etc.)
- Picard tag names: ALBUMARTIST, TRACKTOTAL, DISCTOTAL, RELEASETYPE,
  MUSICBRAINZ_*, MUSICBRAINZ_DISCID, CDTOC, ISRC; ORIGINALDATE/ORIGINALYEAR
  (DATE is the CD's own release); up to 3 GENRE values (release group's by
  votes, else the artist's). LYRICS: LRC text when synced, else plain, from
  LRCLIB, FLAC only, never overwriting lyrics already there (`docs/adr/0002-lyrics.md`). Older whipper/cyanrip rips use lowercase keys:
  compare keys case-insensitively
- Phone: Opus 160 kbps (lossy sources at min(160, own bitrate), ≥ 64), tags +
  cover copied, REPLAYGAIN_*/R128_* dropped (opusenc made them a bogus +99.6 dB
  header gain). .m4p (DRM) never converted

## Ripping rules

- A track is kept only if it matches AccurateRip, or a clean read repeats an
  earlier clean read's CRC (reads with unreadable sectors never count). Up to
  4 reads with drive-cache flush; never overwrite; encode to `.part` then
  rename; failures to the rejected folder; eject when done
- Only tracks missing from the library are ripped (resume)
- Other pressings: AR frame-450 checksums find a shift within ±10 sectors
  (Acceptance::OtherPressing). Identical reads with no AR match but an
  unshifted frame-450 match = consistent misread: saved, shown amber "clean &
  re-rip" (RepeatDiffers)
- Damaged spots: a stalled chunk (the 30 s READ CD timeout, then a USB reset)
  is skipped with a growing gap (max 750 sectors), budget 150 s per read.
  Two reads with nothing readable at all (every sector failed: all silence)
  give the track up at once, without the extra reads (2026-11-19: Anthology
  CD1's last tracks took 8 empty reads, 2+ hours); such reads show "nothing
  readable", and reads with unreadable sectors show no CRC (they never count)
  Rejected tracks keep all clean reads; after the eject the disc is repaired
  with CUETools DB parity (`docs/ctdb-repair.md`) and written if CTDB +
  AccurateRip agree (or CTDB ≥ 3 when AR doesn't know it)
- MusicBrainz: exact disc ID, else releases whose offsets are within 3 sectors
  (names from CTDB); ranking US, Official, not club edition, CD, earliest. A
  fuzzy-only match needs `-R ID` or "rip as unknown"
- Every drive rips at once (one loop per drive, per-drive lock). Rips no
  longer make phone copies (phone sync converts at sync time)
- Offset sign: +N = the audio starts N frames later in what the drive returns
  (EAC/AccurateRip convention)

## Drives

Offsets file key = udev ID_SERIAL minus `-0:0` (the same key on Windows), with
ID_SERIAL_SHORT as fallback.

| Drive | Key | Offset |
|---|---|---|
| hp DVDRAM GTA0N (USB slim, LG) | `hp_DVDRAM_GTA0N_423442525150313439373432` | **+102** |
| Apple SuperDrive A1379 (inside: HL-DT-ST GX50N) | `Apple_SuperDrive_KZ4F9KI4627` (was `HL-DT-ST_DVDRW_GX50N_KZ4F9KI4627`) | **+6** |

- Offset finding from one disc can be fooled by an odd pressing (it once gave
  -1151 and +396). Check the model at accuraterip.com/driveoffsets.htm. If
  every track fails AR on a good disc, suspect the offset first
- Drives differ a lot on damaged spots: when one stalls or rejects a track,
  try the other drive before anything else
- SuperDrive needs a wake-up command (`sg3_utils`), udev rule
  `/etc/udev/rules.d/91-superdrive.rules`:
  `ACTION=="add", SUBSYSTEM=="block", KERNEL=="sr[0-9]*", ATTRS{idVendor}=="05ac", ATTRS{idProduct}=="1500", RUN+="/usr/bin/sg_raw /dev/%k EA 00 00 00 00 00 01"`.
  On Windows there's no udev: the rip loop sends the same command itself
  (`drive::wake`, SCSI pass-through) when a drive appears, and `localbeat
  drives` sends it too (2026-11-17; before that the SuperDrive spat discs
  out on Windows). A drive with no saved offset gets its model's known one
  (`config::known_offset`), saved on first rip.
  Use a USB 3 port on the laptop (it failed to eject on weaker ports).
  Slot-loading: don't push discs in while it's busy; thick printed discs can
  stall on eject
- Linux eject unlocks the tray first (CDROM_LOCKDOOR 0) and retries; the
  reader must be closed before ejecting. /dev/srN is readable without sudo

## Phone

- **Kept albums & playlists (ADR-0002)**: Phone Sync (`localbeat sync` /
  `/sdcard/Music/.ripshelf-sync.json`) is retired. The Phone tab
  (`gui/src/phone_tab.rs`) manages per-device Kept albums and playlists through
  LocalBeatServer's `localbeatKept` OpenSubsonic extension, showing device
  storage and download progress reported by the phone.
- Live phone playback control (`localbeat player …` and MCP) still uses adb
  (`platform/src/phone.rs::control_call`).
- Rip notifications go to the phone through `kdeconnect-cli --ping-msg`

## Docs

- `docs/rust-app-design.md`: original design (2026-11-07)
- `docs/ui-redesign.md`: the redesign chunks and the original "Prism" design
  language (colours superseded by "Listening Room", 2026-12-08)
- `docs/ctdb-repair.md`: CUETools DB protocol, layout, repair algorithm
- `docs/server-library.md`: the server as the one library (in progress)
- `docs/joining.md`: joining the server from Studio's Settings page (request
  + approve on the admin page, keys made on the computer, listener / admin
  roles; the protocol shared with LocalBeatServer's `localbeat-admin`)
- `docs/history.md`: the full project journal up to 2026-11-14

## Agent skills

### Issue tracker

GitHub Issues on `jimbo-yo/LocalBeatStudio`, via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five default roles as-is: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context, but the glossary is the suite's shared `../LocalBeat/GLOSSARY.md`; ADRs in `docs/adr/` here. See `docs/agents/domain.md`.

## AI control and playlists (planned 2026-11-17)

Design and order of work: LocalBeat **`docs/control.md`**. Playlists live
on the music server (LocalBeatServer, standard Subsonic playlist calls),
owned by a **user**; each phone/Studio login is a **device** of one user
(the server's `/etc/localbeat/users`), so a user's playlists are the same
on all their devices; shareable with named users or everyone (view/play
only). Step 1 (server) on LocalBeatServer branch `playlists`, running on
the Mac since 2026-11-17. Step 2 done here 2026-11-17: core `subsonic.rs`
playlist calls (song lists sent as form POSTs), `song_match.rs`, and
`localbeat playlist …` / `localbeat match FILE|-` (playlists named by ID or
name; positions counted from 1). Matching: "Artist - Title" (also –, —,
`"Title" by Artist`, `Artist: Title`, numbering, bullets); case, accents,
quotes, "&"/"and", a leading "The", "(Remastered 2011)" / "- Live" /
"feat." ignored; artist may be part of the song's ("Tom Petty" in "Tom
Petty and the Heartbreakers"). Found = best version first (the same full
title, FLAC, not a live album/compilation, earliest); Close (near
spelling, or a title alone by several artists) is only used with
`--close`. Tried on the Mac: a 30-song road-trip list found 11 (checked by
hand: the 19 others really aren't there); the playlist "Road trip" was left
on the server. Step 3 done 2026-11-17: `localbeat mcp` (`cli/src/mcp_cmd.rs`,
hand-written JSON-RPC over stdio, 14 tools: library summary, artists,
search with genre/decade by original year, match, playlist list/get/
create/add/remove/set/rename/share/delete, users; tool list in LocalBeat
docs/control.md). Tried by driving it as a client with Time Out's 50 road-trip
songs (9 found; playlist "Road trip (Time Out 50)" left on the server).
Installed on the Surface's Windows side and registered with Claude Code at
user scope (2026-11-17; no `claude` on PATH there: the desktop app bundles
one under `%LOCALAPPDATA%\Claude-Data\…\claude-code\<version>\…\claude.exe`);
checked with a `claude -p` question. LocalBeat 0.9.7 (step 4, 2026-11-17)
shows and plays the server playlists on the phone; 0.9.8/0.9.9 (step 5)
edits them there (queued while out of reach) and moves the phone's own
playlists in. Step 6 done 2026-11-17: Library page "Playlists" (`gui/src/playlists_ui.rs`: fetched and changed on a background thread; list, a playlist's page with Play/Shuffle/Rename/Delete or Make a copy, right-click Add to playlist / Move / Remove; only the server's songs can go in; no offline queue in Studio yet). Screens checked with LOCALBEAT_DEMO=playlists / playlist against the Mac; the editing clicks not yet tried. Live phone control (adb) comes after the
phone shows server playlists.

## Open items

- **Server as the library** (`docs/server-library.md`): steps 1-4 done
  (2026-11-14, Server page and catalogue check 2026-11-16). Finished discs
  (and repairs) are queued in the outbox and sent to the server with rsync over
  SSH from the home network only; with a music server login Studio waits
  for the scan and checks the catalogue before marking an album sent.
  Settings in localbeat.json `server`. Step 4 done
  2026-11-16: the server's albums show and play in Studio's library (song
  cache). Step 3 (tunnel) done on Linux (NetworkManager `localbeat`, Studio on
  `http://10.8.0.1:4533`) and Windows (WireGuard tunnel service via Studio's
  join). Laptop copies are kept until the server's library has a backup
- Keep playlist songs locally (user, 2026-11-17; after 7 PM): a setting
  (default on) on the phone and in Studio: every song in the user's
  playlists (and shared ones) is kept on the device (phone: auto "Keep on
  phone", Wi-Fi only; Studio: downloaded in the background, outside the 4 GB
  song cache limit); unpinned again when in no playlist. Not built
- Remove from library (2026-11-19): album page "Remove…", right-click
  "Remove from library…" on songs and album cards. Server first (admin
  computer, home network; LocalBeatServer `host/localbeat-writer-session`,
  needs its setup.sh run on the Mac), then local files to the Recycle Bin;
  an album gone here leaves the outbox. Server songs need `Song.server_path`
  (the Subsonic `path`, kept since 2026-11-19). Other computers' local
  copies stay (a later push from them would bring an album back).
  After a re-rip is sent and found in the catalogue, Studio asks "Remove
  the old copy?" (any page) for other copies with the same album artist +
  album tags (`remove::old_copies`: an old MP3/AAC rip in Miscellaneous,
  on the server or here). Not yet tried on a real re-rip
- Studio has no control channel: nothing can tell the running window to
  play a playlist (`localbeat studio play NAME`, like the phone's
  `localbeat player`; for AI too). Wanted later (user, 2026-11-17)
- Replugging a USB drive while Studio runs adds a second drive card (watcher
  keys drives by /dev path). Fix: key by udev ID_SERIAL, drop vanished paths
- Not yet seen on a real disc: OtherPressing acceptance, per-drive Stop / Stop
  & eject buttons during a rip
