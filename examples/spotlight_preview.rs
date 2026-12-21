//! Native Spotlight snapshots: spotlight_preview OUTPUT WIDTH HEIGHT [ARTWORK_DIR].
//! The optional directory holds 0.png–7.png (releases) and 8.png (portrait).
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, VecModel};
use slint::{
    LogicalPosition,
    platform::{PointerEventButton, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use spofify_ui::*;
#[path = "../src/queue_view.rs"]
mod queue_view;
#[path = "../src/spotlight.rs"]
mod spotlight;

const ARTIST: &str = "Vera North";
const GENRES: &str = "Electronic · Dream pop";
// Release order, duration and personal play count. Recording identity stays
// tied to the release and track number, not to a search or ranking position.
type Song = (&'static str, &'static str, u8);
#[rustfmt::skip]
const RELEASES: [(&str, &[Song]); 8] = [
    ("Glass Coast", &[
        ("Night Ferry", "3:45", 48), ("Low Tide", "4:38", 16), ("Amber Lines", "3:23", 24),
        ("Glass Coast", "4:16", 0), ("Out of Frame", "3:01", 0), ("Slow Motion", "3:54", 0),
        ("The Crossing", "4:47", 5), ("Saltwater", "3:32", 0), ("Before the Dawn", "4:25", 0),
        ("Signal Fires", "3:10", 4), ("Far Shore", "4:03", 0), ("Daybreak", "4:56", 0),
    ]),
    ("Soft Focus", &[
        ("In Bloom", "4:12", 35), ("Soft Focus", "5:05", 13), ("Apricot", "3:21", 0),
        ("New Season", "3:08", 0), ("Wide Awake", "4:22", 0), ("Iris", "2:57", 0),
        ("A Thousand Miles", "3:11", 0), ("End of Summer", "4:07", 0),
    ]),
    ("Relay", &[
        ("Relay", "4:39", 18), ("Cut the Lights", "3:24", 7), ("Speak Easy", "3:42", 3),
        ("Flicker", "3:51", 0), ("Receiver", "2:48", 0), ("Last Call", "3:29", 0),
    ]),
    ("After Blue", &[
        ("After Blue", "2:58", 29), ("Rain Shadow", "4:16", 0), ("Silver Moon", "3:32", 0),
        ("Night Air", "3:45", 0), ("Blink", "3:58", 0), ("The Fall", "4:05", 0),
        ("Without You", "3:26", 0), ("January", "4:09", 0), ("Pale Sun", "4:52", 0),
    ]),
    ("Wild Light", &[
        ("Breathe", "4:18", 14), ("Wild Light", "3:54", 0), ("Hazel", "3:06", 0),
        ("September", "4:19", 0), ("Echo", "2:59", 0), ("In the Garden", "4:33", 0),
        ("Home Again", "3:58", 0),
    ]),
    ("Day Shift", &[
        ("Day Shift", "3:52", 11), ("Transit", "3:56", 0), ("Nine to Five", "2:47", 0),
        ("Overtime", "3:30", 0), ("Dusk", "4:11", 0),
    ]),
    ("Ultraviolet", &[
        ("Higher", "4:50", 9), ("Ultraviolet", "4:03", 0), ("Spiral", "3:57", 0),
        ("Shape of Things", "3:28", 0), ("Refraction", "3:55", 0), ("Cascade", "4:55", 0),
    ]),
    ("Terrain", &[
        ("Foothills", "4:34", 0), ("Terrain", "4:02", 0), ("Golden Hour", "3:34", 0),
        ("Arches", "3:48", 0), ("Sundial", "4:19", 0), ("Mesa", "3:25", 0),
        ("Red Dust", "3:22", 0), ("Westward", "4:11", 0),
    ]),
];

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn actions(names: &[&str]) -> ModelRc<SharedString> {
    model(names.iter().map(|name| (*name).into()).collect())
}

fn credits(title: &str) -> ModelRc<ArtistCredit> {
    let mut artists = vec![("vera", ARTIST)];
    match title {
        "After Blue" | "Breathe" | "Higher" | "Slow Motion" => artists.push(("eli", "Eli Moss")),
        "Amber Lines" | "Daybreak" => artists.push(("sol", "Sol Vale")),
        _ => {}
    }
    model(
        artists
            .into_iter()
            .map(|(id, name)| ArtistCredit {
                id: id.into(),
                name: name.into(),
            })
            .collect(),
    )
}

fn track(album: usize, number: usize) -> BrowseRow {
    let (release, songs) = RELEASES[album];
    let (title, duration, _) = songs[number];
    let id: SharedString = format!("track-{album}-{number}").into();
    BrowseRow {
        kind: "track".into(),
        title: title.into(),
        track_id: id.clone(),
        occurrence_key: id,
        album_id: format!("album-{album}").into(),
        album_name: release.into(),
        credits: credits(title),
        detail: duration.into(),
        playable: true,
        actions: actions(&["queue", "add", "save"]),
        ..Default::default()
    }
}

fn results(artist_page: bool) -> Vec<(usize, BrowseRow)> {
    let mut tracks = Vec::new();
    for (album, (_, songs)) in RELEASES.iter().enumerate() {
        for (number, &(_, _, plays)) in songs.iter().enumerate() {
            if !artist_page || plays > 0 {
                tracks.push((album, number, plays));
            }
        }
    }
    tracks.sort_by_key(|&(_, _, plays)| Reverse(plays));
    if artist_page {
        tracks.truncate(5);
    }
    let mut rows: Vec<_> = tracks
        .into_iter()
        .map(|(album, number, plays)| {
            let mut row = track(album, number);
            if artist_page {
                row.detail = format!("{plays} plays").into();
            }
            (album, row)
        })
        .collect();
    if !artist_page {
        rows.insert(
            0,
            (
                8,
                BrowseRow {
                    kind: "artist".into(),
                    title: ARTIST.into(),
                    subtitle: GENRES.into(),
                    occurrence_key: "vera".into(),
                    can_open: true,
                    playable: true,
                    actions: actions(&["play", "queue"]),
                    ..Default::default()
                },
            ),
        );
    }
    for (album, (title, songs)) in RELEASES.into_iter().enumerate() {
        let row = BrowseRow {
            kind: "album".into(),
            title: title.into(),
            subtitle: ARTIST.into(),
            credits: credits(""),
            detail: format!("{} · {} tracks", 2025 - album, songs.len()).into(),
            occurrence_key: format!("album-{album}").into(),
            can_open: true,
            playable: true,
            actions: if artist_page {
                actions(&["queue"])
            } else {
                actions(&["play", "queue"])
            },
            ..Default::default()
        };
        // Search is interleaved before projection; Artist has a ranked prefix.
        let at = if artist_page {
            rows.len()
        } else {
            2 + 4 * album
        };
        rows.insert(at, (album, row));
    }
    rows
}

fn quick_add(ui: &AppWindow, enabled: bool) {
    ui.set_search_add_scope(if enabled { "mix" } else { "none" }.into());
    ui.set_search_add_selection(if enabled {
        SearchAddSelection {
            id: "mix".into(),
            name: "Late Night".into(),
            option_index: 1,
            ..Default::default()
        }
    } else {
        Default::default()
    });
    ui.set_search_add_rows(if enabled {
        model(
            ui.get_browse_rows()
                .iter()
                .map(|row| SearchAddRow {
                    id: row.occurrence_key,
                    state: if row.title == "In Bloom" {
                        "member"
                    } else {
                        "ready"
                    }
                    .into(),
                })
                .collect(),
        )
    } else {
        Default::default()
    });
}

fn show(ui: &AppWindow, art: &[Image; 9], page: &str, filter: &str, offline: bool) {
    let search = page == "search";
    let artist = page == "artist";
    let album = page == "album";
    let mut rows = if album {
        (0..RELEASES[0].1.len()).map(|n| (0, track(0, n))).collect()
    } else {
        results(artist)
    };
    if search && !filter.is_empty() {
        rows.retain(|(_, row)| row.kind == filter);
    }
    if offline {
        // Only Glass Coast was downloaded. Local search still exposes its
        // artist and album, but has no remote release metadata or quick add.
        rows.retain(|(art, _)| matches!(art, 0 | 8));
        if search {
            rows.sort_by_key(|(_, row)| row.title.to_lowercase());
        }
        for (_, row) in &mut rows {
            if row.kind == "track" {
                row.actions = actions(&["queue"]);
            } else {
                row.detail = SharedString::default();
            }
        }
    }
    let key = format!("{page}:{filter}:{offline}");
    ui.set_manual_offline(offline);
    ui.set_browse_local_audio(offline);
    ui.set_local_playback(offline);
    ui.set_saved_queue_enabled(offline);
    ui.set_account_actions_available(!offline);
    ui.set_search_add_blocked(if offline { "Offline" } else { "" }.into());
    ui.set_query(if search { ARTIST } else { "" }.into());
    ui.set_search_kind(filter.into());
    ui.set_page_album_id(if album { "album-0" } else { "" }.into());
    ui.set_page_kind(page.into());
    ui.set_page_key(key.as_str().into());
    ui.set_can_back(!search);
    ui.set_page_title(
        match page {
            "search" => "Search",
            "artist" => ARTIST,
            _ => RELEASES[0].0,
        }
        .into(),
    );
    ui.set_page_subtitle(match page {
        "search" if rows.len() == 1 => "1 result".into(),
        "search" => format!("{} results", rows.len()).into(),
        "artist" => format!("{GENRES} · 8 albums · 61 tracks").into(),
        _ if offline => SharedString::default(),
        _ => "2025 · 12 tracks · 48 min".into(),
    });
    ui.set_page_artwork(match page {
        "artist" => art[8].clone(),
        "album" => art[0].clone(),
        _ => Image::default(),
    });
    ui.set_page_credits(if album {
        credits("")
    } else {
        Default::default()
    });
    ui.set_page_actions(if search {
        Default::default()
    } else {
        actions(&["play", "queue"])
    });
    ui.set_playlist_actions(PlaylistActions {
        offline_action: if search || offline {
            ""
        } else {
            "pin-playlist"
        }
        .into(),
        ..Default::default()
    });
    ui.set_artist_play_rows(if artist {
        (rows.len() - RELEASES.len()) as i32
    } else {
        0
    });
    ui.set_browse_model_key(key.into());
    let (images, rows): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .map(|(i, row)| (art[i].clone(), row))
        .unzip();
    let weak = ui.as_weak();
    ui.on_artwork_viewport(move || {
        let ui = weak.unwrap();
        let sources = ui.get_spotlight_sources();
        let start = ui.get_artwork_start();
        let visible = (start..ui.get_artwork_end())
            .map(|display| {
                sources
                    .row_data(display as usize)
                    .and_then(|source| images.get(source as usize))
                    .cloned()
                    .unwrap_or_default()
            })
            .collect();
        ui.set_artwork_offset(start);
        ui.set_browse_artwork(model(visible));
    });
    ui.set_browse_rows(model(rows));
    ui.invoke_artwork_viewport();
    quick_add(
        ui,
        search && !offline && !ui.get_search_add_selection().id.is_empty(),
    );
}

fn show_pin(ui: &AppWindow, mark: PlaylistOfflineMark) {
    let mut actions = ui.get_playlist_actions();
    actions.offline_action = if mark == PlaylistOfflineMark::Undo {
        "undo-pin"
    } else {
        "unpin-playlist"
    }
    .into();
    ui.set_playlist_actions(actions);
    ui.set_playlist_offline_state(PlaylistOfflineState {
        saved: mark == PlaylistOfflineMark::Saved,
        indicator: PlaylistListOffline {
            mark,
            percent: if mark == PlaylistOfflineMark::Downloading {
                "75%"
            } else {
                ""
            }
            .into(),
            ..Default::default()
        },
        ..Default::default()
    });
}

fn playback(ui: &AppWindow, art: &Image) {
    queue_view::install(ui);
    let current = track(0, 2);
    ui.set_now_track_id(current.track_id);
    ui.set_now_title(current.title);
    ui.set_now_credits(current.credits);
    ui.set_now_album_id(current.album_id);
    ui.set_now_album_name(current.album_name);
    ui.set_cover_art(art.clone());
    ui.set_playing(true);
    ui.set_wants_pause(true);
    ui.set_can_control(true);
    ui.set_can_seek(true);
    ui.set_duration(203.);
    ui.set_elapsed(91.);
    ui.set_output_name("This desktop".into());
    ui.set_output_glyph("desktop-output".into());
    ui.set_queue_rows(model(
        (0..RELEASES[0].1.len())
            .map(|n| {
                let row = track(0, n);
                QueueRow {
                    key: row.occurrence_key,
                    track_id: row.track_id,
                    title: row.title,
                    credits: row.credits,
                    album_id: row.album_id,
                    album_name: row.album_name,
                    current: n == 2,
                    upcoming: n > 2,
                    ..Default::default()
                }
            })
            .collect(),
    ));
}

fn pointer(ui: &AppWindow, x: f32, y: f32, click: bool) {
    let position = LogicalPosition::new(224. + x, y);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    if click {
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap());
    let width: u32 = args.next().unwrap().parse()?;
    let height: u32 = args.next().unwrap().parse()?;
    let artwork = args.next().map(PathBuf::from);
    std::fs::create_dir_all(&dir)?;
    let ui = AppWindow::new()?;
    spotlight::install(&ui);
    ui.set_inspection_width(width as f32);
    ui.set_inspection_height(height as f32);
    ui.set_signed_in(true);
    let fallback = [
        "drive", "waves", "shapes", "peaks", "eclipse", "tide", "orbit", "forest", "eclipse",
    ];
    let art: [Image; 9] = std::array::from_fn(|i| {
        artwork
            .as_ref()
            .and_then(|dir| Image::load_from_path(&dir.join(format!("{i}.png"))).ok())
            .unwrap_or_else(|| {
                let covers =
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/playlist-covers");
                Image::load_from_path(&covers.join(format!("{}.png", fallback[i]))).unwrap()
            })
    });
    playback(&ui, &art[0]);
    ui.set_search_add_choices(model(vec![SearchAddChoice {
        id: "mix".into(),
        name: "Late Night".into(),
        ..Default::default()
    }]));
    let weak = ui.as_weak();
    ui.on_choose_search_add_destination(move |id| quick_add(&weak.unwrap(), !id.is_empty()));
    let weak = ui.as_weak();
    let covers = art.clone();
    ui.on_filter_search(move |kind| {
        let ui = weak.unwrap();
        show(
            &ui,
            &covers,
            "search",
            kind.as_str(),
            ui.get_manual_offline(),
        );
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = events.clone();
    ui.on_page_action(move |op, _| log.borrow_mut().push(op.to_string()));
    let log = events.clone();
    ui.on_row_action(move |op, source| log.borrow_mut().push(format!("{op}:{source}")));
    let log = events.clone();
    ui.on_quick_add_search_result(move |playlist, kind, id, source| {
        log.borrow_mut()
            .push(format!("{playlist}:{kind}:{id}:{source}"));
    });
    show(&ui, &art, "search", "", false);

    let weak = ui.as_weak();
    let timer = Timer::default();
    let step = Cell::new(0);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(325),
        move || {
            let ui = weak.unwrap();
            let capture = |name| {
                let pixels = ui.window().take_snapshot().expect("native render");
                assert_eq!((pixels.width(), pixels.height()), (width, height));
                image::save_buffer(
                    dir.join(format!("{width}x{height}-{name}.png")),
                    pixels.as_bytes(),
                    width,
                    height,
                    image::ColorType::Rgba8,
                )
                .unwrap();
            };
            match step.get() {
                0 => {
                    capture("search");
                    show(&ui, &art, "artist", "", false);
                }
                1 => {
                    capture("artist");
                    show(&ui, &art, "album", "", false);
                }
                2 => {
                    capture("album");
                    show(&ui, &art, "search", "", false);
                    quick_add(&ui, true);
                }
                3 => {
                    capture("search-quick-add");
                    show(&ui, &art, "album", "", true);
                }
                4 => {
                    capture("album-offline");
                    show(&ui, &art, "search", "", true);
                }
                5 => {
                    capture("search-offline");
                    if (width, height) != (960, 1080) {
                        show(&ui, &art, "album", "", false);
                        show_pin(&ui, PlaylistOfflineMark::Downloading);
                        step.set(23);
                    } else { show(&ui, &art, "search", "", false); quick_add(&ui, true); }
                }
                // Half-width journey. These display indices differ from the interleaved source.
                6 => pointer(&ui, 650., 337., true),
                7 => pointer(&ui, 159., 503., true),
                8 => pointer(&ui, 192., 222., true),
                9 => pointer(&ui, 650., 278., true), // already a member
                10 => {
                    assert_eq!(&*events.borrow(), &["mix:track:track-3-0:4", "mix:album:album-0:2", "mix:artist:vera:0"]);
                    pointer(&ui, 298., 337., false);
                }
                11 => pointer(&ui, 298., 337., true),
                12 => pointer(&ui, 80., 530., true),
                13 => {
                    assert_eq!(&events.borrow()[3..], &["play:4", "open:2"]);
                    pointer(&ui, 656., 449., true);
                }
                14 => {
                    assert_eq!(ui.get_search_kind(), "album");
                    assert_eq!(ui.get_spotlight_sources().row_count(), RELEASES.len());
                    assert_eq!(ui.get_search_add_selection().id, "mix");
                    capture("albums-filter");
                    pointer(&ui, 300., 95., true);
                }
                15 => {
                    assert_eq!(ui.get_search_kind(), "artist");
                    assert_eq!(ui.get_spotlight_sources().row_count(), 1);
                    capture("artists-filter");
                    pointer(&ui, 300., 95., true);
                    assert!(ui.get_search_kind().is_empty());
                    assert_eq!(ui.get_browse_rows().row_count(), results(false).len());
                    assert_eq!(ui.get_search_add_selection().id, "mix");
                    show(&ui, &art, "artist", "", false);
                }
                16 => pointer(&ui, 158., 798., false),
                17 => capture("release-hover"),
                18 => pointer(&ui, 158., 798., true),
                19 => {
                    assert_eq!(events.borrow().last().unwrap(), &format!("play:{}", ui.get_artist_play_rows()));
                    pointer(&ui, 44., 354., false);
                }
                20 => pointer(&ui, 44., 354., true),
                21 => {
                    assert_eq!(events.borrow().last().unwrap(), "play:0");
                    show(&ui, &art, "album", "", false);
                }
                22 => pointer(&ui, 489., 223., true),
                23 => {
                    assert_eq!(events.borrow().last().unwrap(), "pin-playlist");
                    assert!(ui.get_form_mode().is_empty());
                    show_pin(&ui, PlaylistOfflineMark::Downloading);
                }
                24 => {
                    capture("album-progress");
                    show(&ui, &art, "artist", "", false);
                    show_pin(&ui, PlaylistOfflineMark::Saved);
                }
                25 => capture("artist-saved"),
                26 => if (width, height) == (960, 1080) { pointer(&ui, 473., 223., true); },
                27 => {
                    if (width, height) == (960, 1080) {
                        assert_eq!(events.borrow().last().unwrap(), "unpin-playlist");
                        assert!(ui.get_form_mode().is_empty());
                    }
                    show_pin(&ui, PlaylistOfflineMark::Undo);
                }
                28 => capture("artist-undo"),
                29 => {
                    if (width, height) != (960, 1080) { slint::quit_event_loop().unwrap(); return; }
                    pointer(&ui, 473., 223., true);
                }
                _ => {
                    assert_eq!(events.borrow().last().unwrap(), "undo-pin");
                    assert!(ui.get_form_mode().is_empty());
                    println!("PASS Spotlight source actions, playlist target, Search filters, release Play, Your plays and offline pins");
                    slint::quit_event_loop().unwrap();
                }
            }
            step.set(step.get() + 1);
        },
    );
    ui.run()?;
    Ok(())
}
