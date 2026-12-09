//! Explore, and the genre, mood, occasion, decade and Christmas pages
//! (ADR-0001: song-aware groups, Albums | Songs switch, matching-song-only
//! Play/Shuffle, Occasions, Energy/Familiarity filters, and default Christmas
//! exclusion).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{self, Rect, RichText, Sense, Vec2, pos2, vec2};
use localbeat_core::browse::{Browse, Group, decade_key, is_christmas, song_decade_key};
use localbeat_core::library::{Library, norm, sort_name};

use super::nav::NavView;
use super::{Action, LibraryUi};
use crate::theme::{self, Icon, Kind};

/// Which genre, mood, occasion, decade or Christmas page is open, and its filters.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupView {
    pub kind: GroupKind,
    /// `Group::key`.
    pub key: String,
    /// On a genre page: the chosen subgenre (single-select: it changes the base songs).
    pub sub: Option<String>,
    // The chip rows below are multi-select, as on the phone: a song matches a
    // row if it matches any chip on in it, and must match every row with a
    // chip on (80s or 90s, and Rock or Pop, and Low or Medium energy).
    /// Decades on genre/mood/occasion/Christmas pages, moods on decade pages.
    pub cross: BTreeSet<String>,
    /// Genres on mood, occasion, decade and Christmas pages.
    pub secondary: BTreeSet<String>,
    /// v2 Energy filter ("low" / "medium" / "high").
    pub energy: BTreeSet<String>,
    /// v2 Familiarity filter ("hit" / "album cut" / "deep cut").
    pub familiarity: BTreeSet<String>,
    /// Show matching songs directly (true) or matching albums grid (false).
    pub show_songs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupKind {
    Genre,
    Mood,
    Occasion,
    Decade,
    Christmas,
}

impl GroupView {
    pub fn new(kind: GroupKind, key: impl Into<String>) -> GroupView {
        let show_songs = matches!(kind, GroupKind::Mood | GroupKind::Occasion | GroupKind::Christmas);
        GroupView {
            kind,
            key: key.into(),
            sub: None,
            cross: BTreeSet::new(),
            secondary: BTreeSet::new(),
            energy: BTreeSet::new(),
            familiarity: BTreeSet::new(),
            show_songs,
        }
    }

    /// Whether any chip row or the subgenre narrows the page.
    fn is_filtered(&self) -> bool {
        self.sub.is_some() || !self.cross.is_empty() || !self.secondary.is_empty() || !self.energy.is_empty() || !self.familiarity.is_empty()
    }

    /// "Clear filters": every chip row and the subgenre off.
    fn clear_filters(&mut self) {
        self.sub = None;
        self.cross.clear();
        self.secondary.clear();
        self.energy.clear();
        self.familiarity.clear();
    }
}

/// How many albums the Recently added strip shows.
const RECENT_STRIP: usize = 12;

impl LibraryUi {
    /// The genres, moods, occasions, decades and Christmas groups of `lib`
    /// (cached per library pointer + `include_christmas` toggle).
    pub(super) fn browse(&mut self, lib: &Arc<Library>) -> Arc<Browse> {
        let key = (Arc::as_ptr(lib) as usize, self.include_christmas);
        match &self.browse {
            Some((k, b)) if *k == key => b.clone(),
            _ => {
                let b = Arc::new(Browse::build(lib, self.include_christmas));
                self.browse = Some((key, b.clone()));
                b
            }
        }
    }

    /// The group page for a genre name on an album or song ("Jangle Pop" opens
    /// its genre with that subgenre chosen; "Christmas" opens the Christmas page).
    pub(super) fn genre_view(&mut self, lib: &Arc<Library>, name: &str) -> Option<GroupView> {
        if norm(name) == "christmas" {
            return Some(GroupView::new(GroupKind::Christmas, "christmas"));
        }
        let (key, sub) = self.browse(lib).find_genre(name)?;
        Some(GroupView { sub, ..GroupView::new(GroupKind::Genre, key) })
    }

    pub(super) fn explore_page(&mut self, ui: &mut egui::Ui, lib: &Arc<Library>) {
        let b = self.browse(lib);
        let p = theme::pal(ui);
        let subtitle = format!("{} albums · {} artists · {} songs", lib.albums.len(), lib.artists.len(), lib.songs.len());
        theme::page_header(ui, "Explore", &subtitle, |ui| {
            // Right to left: Shuffle all (excludes Christmas unless toggled), then Random album.
            if !lib.albums.is_empty() && theme::button(ui, Some(Icon::Disc), "Random album", Kind::Secondary).clicked() {
                let pool: Vec<usize> = (0..lib.albums.len())
                    .filter(|&ai| {
                        self.include_christmas
                            || lib.albums[ai].songs.iter().any(|&si| !is_christmas(&lib.songs[si]))
                    })
                    .collect();
                let a = if pool.is_empty() {
                    (super::rand_u64() as usize) % lib.albums.len()
                } else {
                    pool[(super::rand_u64() as usize) % pool.len()]
                };
                self.actions.push(Action::Play(lib.albums[a].songs.clone(), 0));
                self.actions.push(Action::OpenAlbum(a));
            }
            if theme::button(ui, Some(Icon::Shuffle), "Shuffle all", Kind::Primary).clicked() {
                self.actions.push(Action::Shuffle(b.shuffle_all_songs(lib)));
            }
            if b.christmas.is_some() {
                ui.checkbox(&mut self.include_christmas, "Include Christmas")
                    .on_hover_text("Include Christmas songs in Shuffle all and normal Genre, Mood, Occasion & Decade views");
            }
        });
        let out = self.scroll_area("explore").show(ui, |ui| {
            // ---- Recently added
            ui.horizontal(|ui| {
                theme::section_label(ui, "Recently added");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let see_all = ui.add(egui::Label::new(RichText::new("See all").color(theme::link(ui))).sense(Sense::click()));
                    if see_all.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if see_all.clicked() {
                        self.push_nav(NavView::Recent);
                    }
                });
            });
            let recent = lib.recently_added(RECENT_STRIP);
            egui::ScrollArea::horizontal().id_salt("explore-recent").max_height(246.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    for &a in &recent {
                        self.tile(ui, lib, a, 180.0);
                    }
                });
            });
            ui.add_space(14.0);

            // ---- Moods (largest first, by song count)
            theme::section_label(ui, "Moods");
            ui.add_space(4.0);
            if b.moods.is_empty() {
                ui.label(RichText::new("No mood tags yet. Use AI Genres & Moods (Tools) to add them.").color(p.dim));
            } else {
                let mut moods: Vec<&Group> = b.moods.iter().collect();
                moods.sort_by(|x, y| {
                    y.songs
                        .len()
                        .cmp(&x.songs.len())
                        .then_with(|| y.albums.len().cmp(&x.albums.len()))
                        .then_with(|| sort_name(&x.name).cmp(&sort_name(&y.name)))
                });
                ui.horizontal_wrapped(|ui| {
                    for m in moods {
                        let count = if !m.songs.is_empty() { m.songs.len() } else { m.albums.len() };
                        if chip(ui, &format!("{}  {count}", m.name), Tint::Mood, false).clicked() {
                            self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Mood, m.key.clone())));
                        }
                    }
                });
            }
            ui.add_space(14.0);

            // ---- Occasions (v2 song-level settings/activities) + Christmas shortcut
            if !b.occasions.is_empty() || b.christmas.is_some() {
                theme::section_label(ui, "Occasions");
                ui.add_space(4.0);
                let mut occs: Vec<&Group> = b.occasions.iter().collect();
                occs.sort_by(|x, y| {
                    y.songs
                        .len()
                        .cmp(&x.songs.len())
                        .then_with(|| sort_name(&x.name).cmp(&sort_name(&y.name)))
                });
                ui.horizontal_wrapped(|ui| {
                    for o in occs {
                        if chip(ui, &format!("{}  {}", o.name, o.songs.len()), Tint::Occasion, false).clicked() {
                            self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Occasion, o.key.clone())));
                        }
                    }
                    if let Some(xmas) = &b.christmas {
                        if chip(ui, &format!("Christmas  {}", xmas.songs.len()), Tint::Plain, false)
                            .on_hover_text("All Christmas songs across every genre")
                            .clicked()
                        {
                            self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Christmas, "christmas")));
                        }
                    }
                });
                ui.add_space(16.0);
            }

            // ---- Genres, by size or A–Z, in an even multi-column grid with cover art
            ui.horizontal(|ui| {
                theme::section_label(ui, "Genres");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for (by_size, label) in [(false, "A–Z"), (true, "Size")] {
                        if ui.selectable_label(self.genres_by_size == by_size, label).clicked() {
                            self.genres_by_size = by_size;
                        }
                    }
                    ui.label(RichText::new("Sort by").color(p.faint));
                });
            });
            ui.add_space(4.0);
            if b.genres.is_empty() {
                ui.label(RichText::new("No genre tags yet.").color(p.dim));
            } else {
                let mut genres: Vec<_> = b.genres.iter().collect();
                if self.genres_by_size {
                    genres.sort_by(|x, y| {
                        y.group
                            .songs
                            .len()
                            .cmp(&x.group.songs.len())
                            .then_with(|| y.group.albums.len().cmp(&x.group.albums.len()))
                            .then_with(|| sort_name(&x.group.name).cmp(&sort_name(&y.group.name)))
                    });
                }
                let gap = 12.0;
                let avail = (ui.available_width() - 4.0).max(200.0);
                let cols = ((avail + gap) / (280.0 + gap)).floor().max(1.0) as usize;
                let card_w = (avail - gap * (cols - 1) as f32) / cols as f32;
                for row in genres.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for g in row {
                            let mut sub = if !g.group.songs.is_empty() {
                                format!("{} albums · {} songs", g.group.albums.len(), g.group.songs.len())
                            } else {
                                format!("{} albums", g.group.albums.len())
                            };
                            if !g.subgenres.is_empty() {
                                let names: Vec<&str> = g.subgenres.iter().take(3).map(|s| s.name.as_str()).collect();
                                sub = format!("{sub} · {}", names.join(", "));
                                if g.subgenres.len() > 3 {
                                    sub.push_str(&format!(" +{}", g.subgenres.len() - 3));
                                }
                            }
                            let cover_album = g.group.albums.first().copied();
                            if self.art_card(ui, lib, cover_album, &g.group.name, &sub, card_w, 72.0, 52.0).clicked() {
                                self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Genre, g.group.key.clone())));
                            }
                        }
                    });
                    ui.add_space(gap - ui.spacing().item_spacing.y.min(gap));
                }
            }
            ui.add_space(14.0);

            // ---- Decades, in an even multi-column grid with cover art
            if !b.decades.is_empty() {
                theme::section_label(ui, "Decades");
                ui.add_space(4.0);
                let gap = 12.0;
                let avail = (ui.available_width() - 4.0).max(160.0);
                let cols = ((avail + gap) / (190.0 + gap)).floor().max(1.0) as usize;
                let card_w = (avail - gap * (cols - 1) as f32) / cols as f32;
                for row in b.decades.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for d in row {
                            let sub = if !d.songs.is_empty() {
                                format!("{} albums · {} songs", d.albums.len(), d.songs.len())
                            } else if d.albums.len() == 1 {
                                "1 album".into()
                            } else {
                                format!("{} albums", d.albums.len())
                            };
                            let cover_album = d.albums.first().copied();
                            if self.art_card(ui, lib, cover_album, &d.name, &sub, card_w, 64.0, 44.0).clicked() {
                                self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Decade, d.key.clone())));
                            }
                        }
                    });
                    ui.add_space(gap - ui.spacing().item_spacing.y.min(gap));
                }
            }
            ui.add_space(24.0);
        });
        self.nav.set_scroll(out.state.clamped_offset().y);
    }

    /// A card with a representative cover thumbnail on the left and title + subtitle on the right.
    #[allow(clippy::too_many_arguments)]
    fn art_card(&mut self, ui: &mut egui::Ui, lib: &Arc<Library>, cover_album: Option<usize>, name: &str, sub: &str, width: f32, height: f32, art_size: f32) -> egui::Response {
        let p = theme::pal(ui);
        let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
        if !ui.is_rect_visible(rect) {
            return resp;
        }
        let fill = if resp.hovered() { p.card_hover } else { p.card };
        ui.painter().rect(rect, 10.0, fill, egui::Stroke::new(1.0, p.line), egui::StrokeKind::Inside);
        let pad_y = (height - art_size) * 0.5;
        let art_rect = Rect::from_min_size(pos2(rect.left() + 10.0, rect.top() + pad_y), Vec2::splat(art_size));
        match cover_album {
            Some(a) => self.paint_cover(ui, lib, a, art_rect, 128),
            None => {
                ui.painter().rect_filled(art_rect, 6.0, p.content);
                theme::disc(ui.painter(), art_rect.center(), art_size * 0.36, None, None, ui.visuals().dark_mode);
            }
        }
        let text_left = art_rect.right() + 12.0;
        let text_w = (rect.right() - 12.0 - text_left).max(20.0);
        let title = theme::one_line(ui, name, theme::bold(15.0), p.text, text_w);
        let line = theme::one_line(ui, sub, egui::FontId::proportional(12.5), p.dim, text_w);
        let truncated = title.elided || line.elided;
        let text_h = title.size().y + 3.0 + line.size().y;
        let top_y = rect.center().y - text_h * 0.5;
        ui.painter().galley(pos2(text_left, top_y), title, p.text);
        ui.painter().galley(pos2(text_left, top_y + 21.0), line, p.dim);
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if truncated { resp.on_hover_text(format!("{name}\n{sub}")) } else { resp }
    }

    /// A genre, mood, occasion, decade or Christmas page: Play, Shuffle,
    /// Albums | Songs switch, filter chips, then either the song list or album grid.
    pub(super) fn group_page(&mut self, ui: &mut egui::Ui, lib: &Arc<Library>, mut view: GroupView) {
        let b = self.browse(lib);
        let (name, base_group, subgenres): (String, &Group, &[Group]) = match view.kind {
            GroupKind::Genre => match b.genre(&view.key) {
                Some(g) => (g.group.name.clone(), &g.group, &g.subgenres),
                None => return self.go_back(),
            },
            GroupKind::Mood => match b.mood(&view.key) {
                Some(g) => (g.name.clone(), g, &[]),
                None => return self.go_back(),
            },
            GroupKind::Occasion => match b.occasion(&view.key) {
                Some(g) => (g.name.clone(), g, &[]),
                None => return self.go_back(),
            },
            GroupKind::Decade => match b.decade(&view.key) {
                Some(g) => (g.name.clone(), g, &[]),
                None => return self.go_back(),
            },
            GroupKind::Christmas => match &b.christmas {
                Some(g) => (g.name.clone(), g, &[]),
                None => return self.go_back(),
            },
        };

        let active_group = view
            .sub
            .as_ref()
            .and_then(|s| subgenres.iter().find(|g| &g.key == s))
            .unwrap_or(base_group);
        let in_sub_songs: &[usize] = &active_group.songs;

        let (cross_kind, secondary_kind) = match view.kind {
            GroupKind::Genre => (Filter::Decade, Filter::None),
            GroupKind::Mood | GroupKind::Occasion | GroupKind::Christmas => (Filter::Decade, Filter::Genre),
            GroupKind::Decade => (Filter::Mood, Filter::Genre),
        };

        let matches_song = |si: usize, kind: Filter, key: &str| {
            let s = &lib.songs[si];
            match kind {
                Filter::None => true,
                Filter::Decade => song_decade_key(s).as_deref() == Some(key),
                Filter::Mood => s.moods.iter().any(|m| norm(m) == key),
                Filter::Genre => b.song_genre_of.get(si).and_then(|g| g.as_deref()) == Some(key),
                Filter::Energy => s.energy.as_deref().is_some_and(|e| norm(e) == key),
                Filter::Familiarity => s.familiarity.as_deref().is_some_and(|f| norm(f) == key),
            }
        };

        // Filter matching songs directly so Play/Shuffle ONLY queue matching songs.
        let rows = [
            (cross_kind, &view.cross),
            (secondary_kind, &view.secondary),
            (Filter::Energy, &view.energy),
            (Filter::Familiarity, &view.familiarity),
        ];
        let shown_songs = filter_songs(in_sub_songs, &rows, matches_song);

        // Derive distinct albums owning the filtered songs (keeping album sort order).
        let song_set: HashSet<usize> = shown_songs.iter().copied().collect();
        let shown_albums: Vec<usize> = active_group
            .albums
            .iter()
            .copied()
            .filter(|&ai| lib.albums[ai].songs.iter().any(|si| song_set.contains(si)))
            .collect();

        let mut changed = false;
        let subtitle = format!("{} songs · {} albums", shown_songs.len(), shown_albums.len());
        theme::page_header(ui, &name, &subtitle, |ui| {
            // Right to left: Play, Shuffle, then Albums | Songs toggle.
            if theme::button(ui, Some(Icon::Shuffle), "Shuffle", Kind::Secondary).clicked() {
                self.actions.push(Action::Shuffle(shown_songs.clone()));
            }
            if theme::button(ui, Some(Icon::Play), "Play", Kind::Primary).clicked() {
                self.actions.push(Action::Play(shown_songs.clone(), 0));
            }
            ui.add_space(6.0);
            if ui.selectable_label(view.show_songs, "Songs").clicked() && !view.show_songs {
                view.show_songs = true;
                changed = true;
            }
            if ui.selectable_label(!view.show_songs, "Albums").clicked() && view.show_songs {
                view.show_songs = false;
                changed = true;
            }
        });

        if !subgenres.is_empty() {
            theme::section_label(ui, "Subgenres");
            ui.horizontal_wrapped(|ui| {
                let all_n = if view.show_songs { base_group.songs.len() } else { base_group.albums.len() };
                if chip(ui, &format!("All ({all_n})"), Tint::Plain, view.sub.is_none()).clicked() {
                    view.sub = None;
                    view.cross.clear();
                    changed = true;
                }
                for s in subgenres {
                    let on = view.sub.as_deref() == Some(s.key.as_str());
                    let n = if view.show_songs { s.songs.len() } else { s.albums.len() };
                    if chip(ui, &format!("{} ({n})", s.name), Tint::Plain, on).clicked() {
                        view.sub = if on { None } else { Some(s.key.clone()) };
                        view.cross.clear();
                        changed = true;
                    }
                }
            });
            ui.add_space(4.0);
        }

        // Cross-filter chips (Genre, Decade, Mood)
        for (kind, selected) in [(secondary_kind, &mut view.secondary), (cross_kind, &mut view.cross)] {
            let options = song_filter_options(lib, &b, in_sub_songs, kind);
            if options.len() < 2 {
                continue;
            }
            ui.horizontal_wrapped(|ui| {
                for (key, label, n) in options {
                    let on = selected.contains(&key);
                    let tint = if kind == Filter::Mood { Tint::Mood } else { Tint::Plain };
                    if chip(ui, &format!("{label} ({n})"), tint, on).clicked() {
                        toggle(selected, key);
                        changed = true;
                    }
                }
            });
            ui.add_space(4.0);
        }

        // v2 Energy & Familiarity quick filter chips (especially great for rediscovering Deep cuts!)
        let energy_opts = song_filter_options(lib, &b, in_sub_songs, Filter::Energy);
        let fam_opts = song_filter_options(lib, &b, in_sub_songs, Filter::Familiarity);
        let has_energy = energy_opts.len() >= 2;
        let has_fam = fam_opts.len() >= 2;
        if has_energy || has_fam {
            ui.horizontal_wrapped(|ui| {
                if has_energy {
                    for (key, label, n) in energy_opts {
                        let on = view.energy.contains(&key);
                        if chip(ui, &format!("{label} energy ({n})"), Tint::Plain, on).clicked() {
                            toggle(&mut view.energy, key);
                            changed = true;
                        }
                    }
                }
                if has_fam {
                    if has_energy {
                        ui.add_space(6.0);
                    }
                    for (key, label, n) in fam_opts {
                        let on = view.familiarity.contains(&key);
                        if chip(ui, &format!("{label} ({n})"), Tint::Occasion, on).clicked() {
                            toggle(&mut view.familiarity, key);
                            changed = true;
                        }
                    }
                }
            });
            ui.add_space(4.0);
        }

        if view.is_filtered() && theme::button(ui, None, "Clear filters", Kind::Secondary).clicked() {
            view.clear_filters();
            changed = true;
        }

        if changed {
            self.nav.replace_current(NavView::Group(view.clone()));
        }
        ui.add_space(6.0);
        if view.show_songs {
            self.song_list(ui, lib, &shown_songs, &format!("group-songs-{:?}-{}", view.kind, view.key));
        } else {
            self.grid(ui, lib, &shown_albums, &format!("group-{:?}-{}", view.kind, view.key));
        }
    }

    /// Tappable genre, mood, occasion and decade chips for an album (its page, and Details).
    pub(super) fn tag_chips(&mut self, ui: &mut egui::Ui, lib: &Arc<Library>, a: usize) {
        let album = &lib.albums[a];
        let mut occasions: Vec<String> = Vec::new();
        for &si in &album.songs {
            for o in &lib.songs[si].occasions {
                if !occasions.iter().any(|x| x.eq_ignore_ascii_case(o)) {
                    occasions.push(o.clone());
                }
            }
        }
        if album.genres.is_empty() && album.moods.is_empty() && occasions.is_empty() && album.year.is_none() {
            return;
        }
        let genres = album.genres.clone();
        let moods = album.moods.clone();
        let decade = decade_key(album.year);
        ui.horizontal_wrapped(|ui| {
            for g in &genres {
                if chip(ui, g, Tint::Plain, false).clicked()
                    && let Some(v) = self.genre_view(lib, g)
                {
                    self.actions.push(Action::OpenGroup(v));
                }
            }
            for m in &moods {
                if chip(ui, m, Tint::Mood, false).clicked() {
                    self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Mood, norm(m))));
                }
            }
            for o in occasions.iter().take(6) {
                if chip(ui, o, Tint::Occasion, false).clicked() {
                    self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Occasion, norm(o))));
                }
            }
            if let Some(d) = &decade
                && chip(ui, &format!("{d}s"), Tint::Plain, false).clicked()
            {
                self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Decade, d.clone())));
            }
        });
    }

    /// Search's first rows: moods, occasions, genres (and subgenres), Christmas and decades that match.
    /// Returns how many it showed.
    pub(super) fn search_chips(&mut self, ui: &mut egui::Ui, lib: &Arc<Library>, hit: &dyn Fn(&str) -> bool) -> usize {
        let b = self.browse(lib);
        let moods: Vec<&Group> = b.moods.iter().filter(|m| hit(&m.key)).collect();
        let occasions: Vec<&Group> = b.occasions.iter().filter(|o| hit(&o.key)).collect();
        let xmas_hit = b.christmas.as_ref().is_some_and(|x| hit(&x.key));
        let mut genres: Vec<(String, GroupView)> = Vec::new();
        for g in &b.genres {
            if hit(&g.group.key) {
                genres.push((g.group.name.clone(), GroupView::new(GroupKind::Genre, g.group.key.clone())));
            }
            for s in g.subgenres.iter().filter(|s| hit(&s.key)) {
                genres.push((s.name.clone(), GroupView { sub: Some(s.key.clone()), ..GroupView::new(GroupKind::Genre, g.group.key.clone()) }));
            }
        }
        genres.dedup_by(|x, y| x.0 == y.0);
        let decades: Vec<&Group> = b.decades.iter().filter(|d| hit(&norm(&d.name)) || hit(&format!("{}s", &d.key[2..]))).collect();
        let total = moods.len() + occasions.len() + genres.len() + decades.len() + usize::from(xmas_hit);
        if total == 0 {
            return 0;
        }
        ui.horizontal_wrapped(|ui| {
            for m in moods {
                if chip(ui, &m.name, Tint::Mood, false).clicked() {
                    self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Mood, m.key.clone())));
                }
            }
            for o in occasions {
                if chip(ui, &o.name, Tint::Occasion, false).clicked() {
                    self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Occasion, o.key.clone())));
                }
            }
            if xmas_hit && chip(ui, "Christmas", Tint::Plain, false).clicked() {
                self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Christmas, "christmas")));
            }
            for (name, v) in genres {
                if chip(ui, &name, Tint::Plain, false).clicked() {
                    self.actions.push(Action::OpenGroup(v));
                }
            }
            for d in decades {
                if chip(ui, &d.name, Tint::Plain, false).clicked() {
                    self.actions.push(Action::OpenGroup(GroupView::new(GroupKind::Decade, d.key.clone())));
                }
            }
        });
        ui.add_space(6.0);
        total
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    None,
    Decade,
    Mood,
    Genre,
    Energy,
    Familiarity,
}

/// Turns a chip on, or off if it was on.
fn toggle(set: &mut BTreeSet<String>, key: String) {
    if !set.remove(&key) {
        set.insert(key);
    }
}

/// The songs that pass every chip row: within a row any chip that is on
/// matches (OR), across rows every row with a chip on must match (AND), and
/// a row with nothing on doesn't filter. Keeps `songs`' order.
fn filter_songs(
    songs: &[usize],
    rows: &[(Filter, &BTreeSet<String>)],
    matches: impl Fn(usize, Filter, &str) -> bool,
) -> Vec<usize> {
    songs
        .iter()
        .copied()
        .filter(|&si| rows.iter().all(|(kind, on)| on.is_empty() || on.iter().any(|k| matches(si, *kind, k))))
        .collect()
}

/// (key, label, song count) for a chip row over `songs`.
fn song_filter_options(lib: &Library, b: &Browse, songs: &[usize], kind: Filter) -> Vec<(String, String, usize)> {
    let mut counts: HashMap<String, (String, usize)> = HashMap::new();
    let mut add = |key: String, label: String| {
        let e = counts.entry(key).or_insert_with(|| (label, 0));
        e.1 += 1;
    };
    for &si in songs {
        let s = &lib.songs[si];
        match kind {
            Filter::None => {}
            Filter::Decade => {
                if let Some(d) = song_decade_key(s) {
                    add(d.clone(), format!("{d}s"));
                }
            }
            Filter::Mood => {
                for m in &s.moods {
                    let k = norm(m);
                    let name = b.mood(&k).map(|g| g.name.clone()).unwrap_or_else(|| m.clone());
                    add(k, name);
                }
            }
            Filter::Genre => {
                if let Some(g) = b.song_genre_of.get(si).and_then(|x| x.as_ref()) {
                    let name = b.genre(g).map(|x| x.group.name.clone()).unwrap_or_else(|| g.clone());
                    add(g.clone(), name);
                }
            }
            Filter::Energy => {
                if let Some(e) = &s.energy {
                    add(norm(e), e.clone());
                }
            }
            Filter::Familiarity => {
                if let Some(f) = &s.familiarity {
                    add(norm(f), f.clone());
                }
            }
        }
    }
    let mut out: Vec<(String, String, usize)> = counts.into_iter().map(|(k, (l, n))| (k, l, n)).collect();
    match kind {
        Filter::Decade => out.sort_by(|x, y| x.0.cmp(&y.0)),
        Filter::Energy => {
            let ord = |k: &str| match k { "low" => 0, "medium" => 1, "high" => 2, _ => 3 };
            out.sort_by_key(|x| ord(&x.0));
        }
        Filter::Familiarity => {
            let ord = |k: &str| match k { "hit" => 0, "album cut" => 1, "deep cut" => 2, _ => 3 };
            out.sort_by_key(|x| ord(&x.0));
        }
        _ => out.sort_by(|x, y| y.2.cmp(&x.2).then_with(|| x.1.cmp(&y.1))),
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tint {
    Plain,
    /// Moods are tinted, as on the phone.
    Mood,
    /// Moods are sage, occasions and familiarity clay.
    Occasion,
}

/// A small rounded pill; `on` = chosen filter.
fn chip(ui: &mut egui::Ui, text: &str, tint: Tint, on: bool) -> egui::Response {
    let p = theme::pal(ui);
    let accent = match tint {
        Tint::Mood => theme::SAGE,
        Tint::Occasion => theme::CLAY,
        Tint::Plain => theme::ACCENT,
    };
    let (fill, stroke, color) = if on {
        (accent.gamma_multiply(0.35), accent, p.text)
    } else if tint != Tint::Plain {
        (accent.gamma_multiply(0.14), accent.gamma_multiply(0.45), p.text)
    } else {
        (p.card, p.line, p.dim)
    };
    let button = egui::Button::new(RichText::new(text).size(13.0).color(color))
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(12.0);
    let r = ui.add(button);
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    /// Songs 0-5 as (decade, energy).
    const SONGS: [(&str, &str); 6] = [
        ("1980", "low"),
        ("1990", "medium"),
        ("1990", "high"),
        ("2000", "low"),
        ("1980", "medium"),
        ("1970", "high"),
    ];

    fn matches(si: usize, kind: Filter, key: &str) -> bool {
        match kind {
            Filter::Decade => SONGS[si].0 == key,
            Filter::Energy => SONGS[si].1 == key,
            _ => true,
        }
    }

    fn run(decades: &[&str], energies: &[&str]) -> Vec<usize> {
        let (d, e) = (set(decades), set(energies));
        filter_songs(&[0, 1, 2, 3, 4, 5], &[(Filter::Decade, &d), (Filter::Energy, &e)], matches)
    }

    #[test]
    fn empty_rows_do_not_filter() {
        assert_eq!(run(&[], &[]), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn chips_in_one_row_are_or() {
        assert_eq!(run(&["1980", "1990"], &[]), vec![0, 1, 2, 4]);
        assert_eq!(run(&[], &["low", "medium"]), vec![0, 1, 3, 4]);
    }

    #[test]
    fn rows_are_and() {
        // 80s or 90s, and low or medium energy.
        assert_eq!(run(&["1980", "1990"], &["low", "medium"]), vec![0, 1, 4]);
        assert_eq!(run(&["1970"], &["low"]), Vec::<usize>::new());
    }

    #[test]
    fn toggle_turns_chips_on_and_off() {
        let mut s = BTreeSet::new();
        toggle(&mut s, "1980".into());
        toggle(&mut s, "1990".into());
        assert_eq!(s, set(&["1980", "1990"]));
        toggle(&mut s, "1980".into());
        assert_eq!(s, set(&["1990"]));
    }

    #[test]
    fn clear_filters_turns_everything_off() {
        let mut v = GroupView::new(GroupKind::Genre, "rock");
        v.sub = Some("punk".into());
        v.cross = set(&["1980"]);
        v.energy = set(&["low", "high"]);
        assert!(v.is_filtered());
        v.clear_filters();
        assert!(!v.is_filtered());
        assert_eq!(v, GroupView::new(GroupKind::Genre, "rock"));
    }
}
