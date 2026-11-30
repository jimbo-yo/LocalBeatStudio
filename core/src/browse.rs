//! Ways into the library besides albums and artists: genres (genre →
//! subgenres), moods, occasions, decades, and Christmas (cross-cutting).
//!
//! Song-aware (ADR-0001): every [`Group`] tracks both its matching songs and
//! its matching albums. Genre hierarchy is resolved per song so mixed-genre
//! albums (compilations, soundtracks, or genre-outlier tracks) never misfile
//! one broad genre as a subgenre of another. Christmas songs are excluded from
//! non-Christmas groups and Shuffle all by default unless `include_christmas`
//! is enabled.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::library::{Library, Song, norm, sort_name};

/// True when `song` carries the cross-cutting `Christmas` subgenre.
pub fn is_christmas(song: &Song) -> bool {
    song.genres.iter().any(|g| norm(g) == "christmas")
}

/// A song's decade key ("1970"): uses `song_year` (original recording year on
/// compilations) when present, falling back to `year`.
pub fn song_decade_key(song: &Song) -> Option<String> {
    decade_key(song.song_year.or(song.year))
}

/// A named set of albums and songs (indices into `Library::albums` / `Library::songs`).
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// Stable identity: the folded name ("rock"), or "1980" for a decade.
    pub key: String,
    pub name: String,
    pub albums: Vec<usize>,
    pub songs: Vec<usize>,
}

/// A genre with its subgenres. Its albums and songs include every subgenre's.
#[derive(Debug, Clone, PartialEq)]
pub struct Genre {
    pub group: Group,
    /// Largest first (by song count, then album count), then A–Z.
    pub subgenres: Vec<Group>,
}

#[derive(Debug, Default)]
pub struct Browse {
    /// A–Z.
    pub genres: Vec<Genre>,
    /// A–Z.
    pub moods: Vec<Group>,
    /// A–Z (v2 per-song occasions: Dinner Party, Road Trip, ...).
    pub occasions: Vec<Group>,
    /// Oldest first.
    pub decades: Vec<Group>,
    /// Cross-cutting Christmas group (always populated regardless of `include_christmas`).
    pub christmas: Option<Group>,
    /// Each album's primary genre key (index = album), if it has one.
    pub genre_of: Vec<Option<String>>,
    /// Each song's broad genre key (index = song), if it has one.
    pub song_genre_of: Vec<Option<String>>,
    /// Whether Christmas songs were included in non-Christmas groups.
    pub include_christmas: bool,
}

impl Browse {
    /// Default view: excludes Christmas songs from non-Christmas groups (they
    /// remain accessible in [`Browse::christmas`]).
    pub fn new(lib: &Library) -> Browse {
        Self::build(lib, false)
    }

    /// Builds browse groups, optionally including Christmas songs in regular
    /// genres, moods, occasions and decades.
    pub fn build(lib: &Library, include_christmas: bool) -> Browse {
        if lib.songs.is_empty() && !lib.albums.is_empty() {
            return Self::build_album_only(lib, include_christmas);
        }

        let albums = &lib.albums;
        let songs = &lib.songs;

        // Map each song index to its owning album index (in album order).
        let mut song_album: Vec<Option<usize>> = vec![None; songs.len()];
        let mut ordered_songs: Vec<usize> = Vec::with_capacity(songs.len());
        for (ai, a) in albums.iter().enumerate() {
            for &si in &a.songs {
                if si < songs.len() {
                    song_album[si] = Some(ai);
                    ordered_songs.push(si);
                }
            }
        }

        let sort_albums = |v: &mut Vec<usize>| {
            v.sort_by_key(|&i| (sort_name(&albums[i].artist), albums[i].year, sort_name(&albums[i].title)));
            v.dedup();
        };
        let albums_from_songs = |s_list: &[usize]| -> Vec<usize> {
            let mut out: Vec<usize> = s_list.iter().filter_map(|&si| song_album[si]).collect();
            sort_albums(&mut out);
            out
        };

        // Pass 1: discover spellings, primary broad genres, and subgenre parents
        // from individual songs (stripping cross-cutting "Christmas" so it never
        // claims a parent genre or becomes a broad genre itself).
        let mut spellings: HashMap<String, Vec<&str>> = HashMap::new();
        let mut primaries: HashSet<String> = HashSet::new();
        let mut parents: HashMap<String, HashSet<String>> = HashMap::new();
        let mut xmas_songs: Vec<usize> = Vec::new();

        for &si in &ordered_songs {
            let s = &songs[si];
            let xmas = is_christmas(s);
            if xmas {
                xmas_songs.push(si);
            }
            let non_xmas: Vec<&str> = s.genres.iter().map(String::as_str).filter(|g| norm(g) != "christmas").collect();
            for &g in &non_xmas {
                spellings.entry(norm(g)).or_default().push(g);
            }
            if xmas {
                spellings.entry("christmas".into()).or_default().push("Christmas");
            }
            if non_xmas.len() >= 2 {
                let p = norm(non_xmas[0]);
                for &sub in &non_xmas[1..] {
                    let sk = norm(sub);
                    if sk != p {
                        parents.entry(sk).or_default().insert(p.clone());
                    }
                }
                primaries.insert(p);
            }
        }

        // Pass 2: assign each song to its broad genre, subgenres, moods, occasions, decade.
        let mut genre_songs: HashMap<String, Vec<usize>> = HashMap::new();
        let mut sub_songs: HashMap<String, HashMap<String, Vec<usize>>> = HashMap::new();
        let mut mood_songs: HashMap<String, (Vec<&str>, Vec<usize>)> = HashMap::new();
        let mut occasion_songs: HashMap<String, (Vec<&str>, Vec<usize>)> = HashMap::new();
        let mut decade_songs: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
        let mut song_genre_of: Vec<Option<String>> = vec![None; songs.len()];

        for &si in &ordered_songs {
            let s = &songs[si];
            let xmas = is_christmas(s);
            let non_xmas: Vec<String> = s.genres.iter().map(|g| norm(g)).filter(|k| k != "christmas").collect();
            if let Some(first) = non_xmas.first() {
                let folded_parent = (non_xmas.len() == 1 && !primaries.contains(first))
                    .then(|| parents.get(first).filter(|p| p.len() == 1).and_then(|p| p.iter().next().cloned()))
                    .flatten();
                let parent = folded_parent.clone().unwrap_or_else(|| first.clone());
                song_genre_of[si] = Some(parent.clone());

                if include_christmas || !xmas {
                    genre_songs.entry(parent.clone()).or_default().push(si);
                    let mut subs: Vec<String> = if folded_parent.is_some() {
                        vec![first.clone()]
                    } else {
                        non_xmas[1..].iter().filter(|k| *k != &parent).cloned().collect()
                    };
                    if xmas && include_christmas {
                        subs.push("christmas".into());
                    }
                    let map = sub_songs.entry(parent).or_default();
                    for sk in subs {
                        map.entry(sk).or_default().push(si);
                    }
                }
            }

            if !include_christmas && xmas {
                continue;
            }
            for m in &s.moods {
                let k = norm(m);
                if !k.is_empty() {
                    let e = mood_songs.entry(k).or_default();
                    e.0.push(m);
                    e.1.push(si);
                }
            }
            for o in &s.occasions {
                let k = norm(o);
                if !k.is_empty() {
                    let e = occasion_songs.entry(k).or_default();
                    e.0.push(o);
                    e.1.push(si);
                }
            }
            if let Some(y) = s.song_year.or(s.year).filter(|&y| y > 0) {
                decade_songs.entry(y / 10 * 10).or_default().push(si);
            }
        }

        // Primary genre per album: most common broad genre among its songs.
        let mut genre_of: Vec<Option<String>> = vec![None; albums.len()];
        for (ai, a) in albums.iter().enumerate() {
            let names: Vec<&str> = a
                .songs
                .iter()
                .filter_map(|&si| song_genre_of.get(si).and_then(|g| g.as_deref()))
                .collect();
            genre_of[ai] = most_common(&names).map(str::to_string);
        }

        let name = |key: &str| {
            most_common(spellings.get(key).map(Vec::as_slice).unwrap_or_default())
                .unwrap_or(key)
                .to_string()
        };

        let mut genres: Vec<Genre> = genre_songs
            .into_iter()
            .map(|(key, s_list)| {
                let a_list = albums_from_songs(&s_list);
                let mut subgenres: Vec<Group> = sub_songs
                    .remove(&key)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(sk, sl)| {
                        let al = albums_from_songs(&sl);
                        Group { name: name(&sk), key: sk, albums: al, songs: sl }
                    })
                    .collect();
                subgenres.sort_by(|a, b| {
                    b.songs
                        .len()
                        .cmp(&a.songs.len())
                        .then_with(|| b.albums.len().cmp(&a.albums.len()))
                        .then_with(|| sort_name(&a.name).cmp(&sort_name(&b.name)))
                });
                Genre { group: Group { name: name(&key), key, albums: a_list, songs: s_list }, subgenres }
            })
            .collect();
        genres.sort_by_key(|g| sort_name(&g.group.name));

        let mut moods: Vec<Group> = mood_songs
            .into_iter()
            .map(|(key, (names, s_list))| {
                let a_list = albums_from_songs(&s_list);
                Group { name: most_common(&names).unwrap_or(&key).to_string(), key, albums: a_list, songs: s_list }
            })
            .collect();
        moods.sort_by_key(|g| sort_name(&g.name));

        let mut occasions: Vec<Group> = occasion_songs
            .into_iter()
            .map(|(key, (names, s_list))| {
                let a_list = albums_from_songs(&s_list);
                Group { name: most_common(&names).unwrap_or(&key).to_string(), key, albums: a_list, songs: s_list }
            })
            .collect();
        occasions.sort_by_key(|g| sort_name(&g.name));

        let decades = decade_songs
            .into_iter()
            .map(|(d, s_list)| {
                let mut a_list = albums_from_songs(&s_list);
                a_list.sort_by_key(|&i| (albums[i].year, sort_name(&albums[i].artist)));
                Group { key: d.to_string(), name: format!("{d}s"), albums: a_list, songs: s_list }
            })
            .collect();

        let christmas = (!xmas_songs.is_empty()).then(|| {
            let a_list = albums_from_songs(&xmas_songs);
            Group {
                key: "christmas".into(),
                name: "Christmas".into(),
                albums: a_list,
                songs: xmas_songs,
            }
        });

        Browse {
            genres,
            moods,
            occasions,
            decades,
            christmas,
            genre_of,
            song_genre_of,
            include_christmas,
        }
    }

    /// Fallback for synthetic album-only libraries with empty `Library::songs`.
    fn build_album_only(lib: &Library, include_christmas: bool) -> Browse {
        let albums = &lib.albums;
        let by_artist_then_year = |v: &mut Vec<usize>| {
            v.sort_by_key(|&i| (sort_name(&albums[i].artist), albums[i].year, sort_name(&albums[i].title)));
            v.dedup();
        };
        let mut spellings: HashMap<String, Vec<&str>> = HashMap::new();
        let mut primaries = HashSet::new();
        let mut parents: HashMap<String, HashSet<String>> = HashMap::new();
        for a in albums {
            let non_xmas: Vec<&str> = a.genres.iter().map(String::as_str).filter(|g| norm(g) != "christmas").collect();
            for &g in &non_xmas {
                spellings.entry(norm(g)).or_default().push(g);
            }
            if non_xmas.len() >= 2 {
                let p = norm(non_xmas[0]);
                for &sub in &non_xmas[1..] {
                    let s = norm(sub);
                    if s != p {
                        parents.entry(s).or_default().insert(p.clone());
                    }
                }
                primaries.insert(p);
            }
        }
        let mut genre_albums: HashMap<String, Vec<usize>> = HashMap::new();
        let mut sub_albums: HashMap<String, HashMap<String, Vec<usize>>> = HashMap::new();
        let mut genre_of = vec![None; albums.len()];
        for (i, a) in albums.iter().enumerate() {
            let non_xmas: Vec<String> = a.genres.iter().map(|g| norm(g)).filter(|k| k != "christmas").collect();
            let Some(first) = non_xmas.first() else { continue };
            let folded_parent = (non_xmas.len() == 1 && !primaries.contains(first))
                .then(|| parents.get(first).filter(|p| p.len() == 1).and_then(|p| p.iter().next().cloned()))
                .flatten();
            let parent = folded_parent.clone().unwrap_or_else(|| first.clone());
            genre_albums.entry(parent.clone()).or_default().push(i);
            let subs: Vec<String> = if folded_parent.is_some() {
                vec![first.clone()]
            } else {
                non_xmas[1..].iter().filter(|s| *s != &parent).cloned().collect()
            };
            let map = sub_albums.entry(parent.clone()).or_default();
            for s in subs {
                map.entry(s).or_default().push(i);
            }
            genre_of[i] = Some(parent);
        }
        let name = |key: &str| most_common(spellings.get(key).map(Vec::as_slice).unwrap_or_default()).unwrap_or(key).to_string();
        let mut genres: Vec<Genre> = genre_albums
            .into_iter()
            .map(|(key, mut list)| {
                by_artist_then_year(&mut list);
                let mut subgenres: Vec<Group> = sub_albums
                    .remove(&key)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(sk, mut sl)| {
                        by_artist_then_year(&mut sl);
                        Group { name: name(&sk), key: sk, albums: sl, songs: Vec::new() }
                    })
                    .collect();
                subgenres.sort_by(|a, b| b.albums.len().cmp(&a.albums.len()).then_with(|| sort_name(&a.name).cmp(&sort_name(&b.name))));
                Genre { group: Group { name: name(&key), key, albums: list, songs: Vec::new() }, subgenres }
            })
            .collect();
        genres.sort_by_key(|g| sort_name(&g.group.name));

        let mut mood_albums: HashMap<String, (Vec<&str>, Vec<usize>)> = HashMap::new();
        for (i, a) in albums.iter().enumerate() {
            for m in &a.moods {
                let e = mood_albums.entry(norm(m)).or_default();
                e.0.push(m);
                e.1.push(i);
            }
        }
        let mut moods: Vec<Group> = mood_albums
            .into_iter()
            .map(|(key, (names, mut list))| {
                by_artist_then_year(&mut list);
                Group { name: most_common(&names).unwrap_or(&key).to_string(), key, albums: list, songs: Vec::new() }
            })
            .collect();
        moods.sort_by_key(|g| sort_name(&g.name));

        let mut by_decade: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
        for (i, a) in albums.iter().enumerate() {
            if let Some(y) = a.year.filter(|&y| y > 0) {
                by_decade.entry(y / 10 * 10).or_default().push(i);
            }
        }
        let decades = by_decade
            .into_iter()
            .map(|(d, mut list)| {
                list.sort_by_key(|&i| (albums[i].year, sort_name(&albums[i].artist)));
                Group { key: d.to_string(), name: format!("{d}s"), albums: list, songs: Vec::new() }
            })
            .collect();

        Browse {
            genres,
            moods,
            occasions: Vec::new(),
            decades,
            christmas: None,
            genre_of,
            song_genre_of: Vec::new(),
            include_christmas,
        }
    }

    pub fn genre(&self, key: &str) -> Option<&Genre> {
        self.genres.iter().find(|g| g.group.key == key)
    }

    pub fn mood(&self, key: &str) -> Option<&Group> {
        self.moods.iter().find(|g| g.key == key)
    }

    pub fn occasion(&self, key: &str) -> Option<&Group> {
        self.occasions.iter().find(|g| g.key == key)
    }

    pub fn decade(&self, key: &str) -> Option<&Group> {
        self.decades.iter().find(|g| g.key == key)
    }

    /// All songs eligible for "Shuffle all" (excludes Christmas unless `include_christmas` is set).
    pub fn shuffle_all_songs(&self, lib: &Library) -> Vec<usize> {
        lib.albums
            .iter()
            .flat_map(|a| a.songs.iter().copied())
            .filter(|&si| self.include_christmas || !is_christmas(&lib.songs[si]))
            .collect()
    }

    /// The genre (and subgenre, if it is one) a genre name stands for:
    /// "Jangle Pop" -> ("alternative & indie", Some("jangle pop")).
    pub fn find_genre(&self, name: &str) -> Option<(String, Option<String>)> {
        let k = norm(name);
        if self.genre(&k).is_some() {
            return Some((k, None));
        }
        self.genres
            .iter()
            .find(|g| g.subgenres.iter().any(|s| s.key == k))
            .map(|g| (g.group.key.clone(), Some(k)))
    }
}

/// An album's decade key ("1980"), if it has a year.
pub fn decade_key(year: Option<u16>) -> Option<String> {
    year.filter(|&y| y > 0).map(|y| (y / 10 * 10).to_string())
}

fn most_common<'a>(names: &[&'a str]) -> Option<&'a str> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for n in names {
        match counts.iter_mut().find(|(x, _)| x == n) {
            Some(c) => c.1 += 1,
            None => counts.push((n, 1)),
        }
    }
    // The first spelling seen wins a tie.
    counts.iter().rev().max_by_key(|(_, c)| *c).map(|(n, _)| *n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Album, Origin, ScanStats, Song};
    use std::path::PathBuf;

    fn album(title: &str, artist: &str, year: u16, genres: &str, moods: &str) -> Album {
        let split = |s: &str| s.split(';').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect::<Vec<_>>();
        Album {
            key: title.into(),
            title: title.into(),
            artist: artist.into(),
            year: Some(year),
            genre: split(genres).first().cloned(),
            genres: split(genres),
            moods: split(moods),
            ai_enriched: None,
            songs: Vec::new(),
            origin: Origin::Flac,
            dirs: Vec::new(),
            seconds: 0.0,
            added: 0,
            discs: 1,
        }
    }

    fn make_song(
        artist: &str,
        album: &str,
        title: &str,
        year: u16,
        song_year: Option<u16>,
        genres: &[&str],
        moods: &[&str],
        occasions: &[&str],
    ) -> Song {
        Song {
            path: PathBuf::from(format!("/m/{artist}/{album}/{title}.flac")),
            size: 100,
            mtime: 1,
            ctime: 0,
            ctime_nsec: 0,
            tag_schema: 2,
            added: 1,
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            album_artist: artist.into(),
            track: Some(1),
            disc: Some(1),
            year: Some(year),
            genre: genres.first().map(|s| s.to_string()),
            genres: genres.iter().map(|s| s.to_string()).collect(),
            moods: moods.iter().map(|s| s.to_string()).collect(),
            energy: Some("Medium".into()),
            tempo: Some("Mid".into()),
            vocal: Some("Vocal".into()),
            familiarity: Some("Deep cut".into()),
            occasions: occasions.iter().map(|s| s.to_string()).collect(),
            song_year,
            ai_enriched: Some("v2".into()),
            seconds: 200.0,
            codec: "FLAC".into(),
            sample_rate: Some(44100),
            bits: Some(16),
            bitrate: None,
            drm: false,
            origin: Origin::Flac,
            picture: false,
            server_path: None,
        }
    }

    /// The phone's test library (LocalBeat `LibraryTest.broadGenresHierarchyAndSearchAndVoice`).
    fn lib() -> Library {
        Library {
            albums: vec![
                album("In My Tribe", "10,000 Maniacs", 1987, "Alternative & Indie; Jangle Pop; Folk Rock", "Thoughtful; Warm; Mellow"),
                album("Appetite for Destruction", "Guns N' Roses", 1987, "Rock; Hard Rock", "Energetic; Driving; Gritty"),
                album("Back in Black", "AC/DC", 1980, "Hard Rock", "Driving; Anthemic"),
                album("Led Zeppelin IV", "Led Zeppelin", 1971, "Rock; Classic Rock", "Driving; Gritty"),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn genres_fold_older_single_genre_albums_under_their_genre() {
        let b = Browse::new(&lib());
        assert_eq!(b.genres.iter().map(|g| g.group.name.as_str()).collect::<Vec<_>>(), ["Alternative & Indie", "Rock"]);
        let rock = b.genre("rock").unwrap();
        assert_eq!(rock.group.albums.len(), 3, "Back in Black's lone Hard Rock folds under Rock");
        assert_eq!(rock.subgenres.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Hard Rock", "Classic Rock"]);
        assert_eq!(b.genre_of[2].as_deref(), Some("rock"));
        assert_eq!(b.find_genre("jangle pop"), Some(("alternative & indie".into(), Some("jangle pop".into()))));
    }

    #[test]
    fn moods_and_decades() {
        let b = Browse::new(&lib());
        assert_eq!(b.mood("driving").unwrap().albums.len(), 3);
        assert_eq!(b.decades.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["1970s", "1980s"]);
        assert_eq!(b.decade("1980").unwrap().albums, [2, 0, 1]);
        assert_eq!(decade_key(Some(1987)).as_deref(), Some("1980"));
    }

    #[test]
    fn song_level_mixed_genres_occasions_song_year_and_christmas_exclusion() {
        let songs = vec![
            // Regular rock song on mixed album
            make_song("Band", "Mixed Tape", "Rocker", 1995, Some(1977), &["Rock", "Classic Rock"], &["Driving"], &["Road Trip"]),
            // Genre-outlier folk ballad on the SAME album (must NOT become a subgenre of Rock!)
            make_song("Band", "Mixed Tape", "Woodland", 1995, None, &["Folk & Country", "Contemporary Folk"], &["Chill"], &["Walking in the Woods"]),
            // Cross-cutting Christmas jazz song
            make_song("Crooner", "Winter", "White Christmas", 1960, Some(1942), &["Jazz", "Vocal Jazz", "Christmas"], &["Nostalgic"], &["Dinner Party"]),
        ];
        let lib = Library::build(songs, &mut ScanStats::default());

        // Default: Christmas excluded from non-Christmas genres/moods/occasions/decades and Shuffle all.
        let b = Browse::new(&lib);
        assert_eq!(b.genres.iter().map(|g| g.group.name.as_str()).collect::<Vec<_>>(), ["Folk & Country", "Rock"]);
        assert!(b.genre("jazz").is_none(), "only Jazz song is Christmas, excluded by default");
        assert!(b.genre("rock").unwrap().subgenres.iter().all(|s| s.name != "Folk & Country"));
        assert_eq!(b.mood("chill").unwrap().songs.len(), 1);
        assert_eq!(b.occasion("walking in the woods").unwrap().songs.len(), 1);
        assert!(b.occasion("dinner party").is_none(), "Christmas-only occasion excluded by default");
        assert_eq!(b.decade("1970").unwrap().songs.len(), 1, "compilation Rocker placed in 1970s via song_year");
        assert_eq!(b.shuffle_all_songs(&lib).len(), 2, "Shuffle all excludes Christmas by default");
        assert_eq!(b.christmas.as_ref().unwrap().songs.len(), 1, "Christmas group always available");

        // With include_christmas = true: Christmas song joins Jazz, Dinner Party, 1940s, and Shuffle all.
        let b_all = Browse::build(&lib, true);
        assert!(b_all.genre("jazz").is_some());
        assert!(b_all.genre("jazz").unwrap().subgenres.iter().any(|s| s.name == "Christmas"));
        assert_eq!(b_all.occasion("dinner party").unwrap().songs.len(), 1);
        assert_eq!(b_all.decade("1940").unwrap().songs.len(), 1);
        assert_eq!(b_all.shuffle_all_songs(&lib).len(), 3);
    }
}
