//! `localbeat lyrics [FILTER...]`: find lyrics on LRCLIB for FLAC songs and
//! write them into the files, here and on the server (docs/adr/0002-lyrics.md).
//! Resumable: Ctrl+C at any time; what was asked is kept in
//! `<config>/lyrics/state.json` (saved every 25 songs).

use std::io::Write;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use localbeat_core::config::Settings;
use localbeat_core::library::{Library, ScanStats, Song};
use localbeat_core::server_library::{self, Catalogue};
use localbeat_engine::lyrics::find_lyrics;

/// The local library plus the server's songs (as `localbeat covers` does).
fn load_songs(s: &Settings) -> Result<Vec<Song>> {
    let (local, _) = Library::scan(s, &|done, total| eprint!("\r  reading tags: {done}/{total}   "))?;
    eprintln!();
    let mut songs = local.songs;
    if let Some((sub, url)) = server_library::client(s) {
        let cat = Catalogue::fetch(s, &sub, &url)
            .ok()
            .inspect(|c| {
                let _ = c.save(s);
            })
            .or_else(|| Catalogue::load(s, &url));
        if let Some(c) = cat {
            songs.extend(c.songs);
        }
    }
    Ok(Library::build(songs, &mut ScanStats::default()).songs)
}

/// True if every filter is found (case ignored) in the song's artist, album
/// artist, album or title.
fn matches(x: &Song, filters: &[String]) -> bool {
    let hay = format!("{}\n{}\n{}\n{}", x.artist, x.album_artist, x.album, x.title).to_lowercase();
    filters.iter().all(|f| hay.contains(&f.to_lowercase()))
}

pub fn run(filters: Vec<String>, force: bool) -> Result<bool> {
    let s = Settings::load();
    let songs = load_songs(&s)?;
    let chosen: Vec<&Song> = songs.iter().filter(|x| x.codec == "FLAC" && matches(x, &filters)).collect();
    if chosen.is_empty() {
        println!("No FLAC songs match.");
        return Ok(true);
    }
    println!("{} FLAC song(s); LRCLIB is asked at most once a second.", chosen.len());
    let stop = AtomicBool::new(false);
    let (p, notes) = find_lyrics(&s, &chosen, force, &stop, &|p| {
        if !p.current.is_empty() {
            eprint!("\r\x1b[2K  {}/{}  {}", (p.done + 1).min(p.total), p.total, p.current);
            let _ = std::io::stderr().flush();
        }
    })?;
    eprintln!("\r\x1b[2K");
    println!("{}", p.summary());
    for n in &notes {
        println!("  {n}");
    }
    Ok(p.failed == 0)
}
