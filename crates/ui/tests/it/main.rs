//! The window driven by keyboard through its accessibility tree.

use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use musiccraft_ui::{App, Options};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The windows share one demonstration library on disk, so only one is open at a time.
static ONE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn window(view: &str) -> Harness<'static, App> {
    window_with(view, false)
}

fn window_with(view: &str, type_paths: bool) -> Harness<'static, App> {
    window_sized(view, type_paths, [1180.0, 760.0])
}

fn window_sized(view: &str, type_paths: bool, size: [f32; 2]) -> Harness<'static, App> {
    let options = Options {
        demo: true,
        // With a picture asked for, the demonstration shows a song without opening a sound device.
        screenshot: Some(std::env::temp_dir().join("musiccraft-test-never-taken.png")),
        view: view.to_owned(),
        language: "en".to_owned(),
        theme: "light".to_owned(),
        type_paths,
        files: Vec::new(),
    };
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| App::new(&cc.egui_ctx, options));
    h.run_steps(4);
    h
}

fn rows(h: &Harness<'_, App>) -> Vec<(String, bool)> {
    h.query_all_by_role(Role::Row)
        .map(|n| {
            let n = n.accesskit_node();
            (n.label().unwrap_or_default(), n.is_selected().unwrap_or(false))
        })
        .collect()
}

/// In the song table the arrow keys move both the selection and the real focus, Shift extends,
/// and each row's name says the song, the artist and the album.
#[test]
fn the_song_table_works_by_keyboard() {
    let _one = alone();
    let mut h = window("songs");
    let all = rows(&h);
    assert!(all.len() > 10, "{all:?}");
    assert!(all[0].0.matches(", ").count() >= 3, "{:?}", all[0]);
    h.query_all_by_role(Role::Row).next().unwrap().focus();
    h.run_steps(2);
    h.key_press(egui::Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(rows(&h).iter().map(|r| r.1).collect::<Vec<_>>()[..3], [false, true, false]);
    let focused = h.query_all_by_role(Role::Row).position(|n| n.accesskit_node().is_focused());
    assert_eq!(focused, Some(1));
    h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(rows(&h).iter().map(|r| r.1).collect::<Vec<_>>()[..4], [false, true, true, false]);
}

/// The new-playlist dialog opens from the keyboard, takes the focus in its name field, and Esc
/// closes it without making a playlist.
#[test]
fn a_dialog_takes_the_focus_and_closes_with_escape() {
    let _one = alone();
    let mut h = window("songs");
    let before = h.query_all_by_label("New Playlist").count();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::N);
    h.run_steps(3);
    let field = h.get_by_role_and_label(Role::TextInput, "Name");
    assert!(field.accesskit_node().is_focused());
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert_eq!(h.query_all_by_label("New Playlist").count(), before);
}

/// Every control of the header has its own name, in the person's words.
#[test]
fn the_header_is_named() {
    let _one = alone();
    let h = window("albums");
    for name in ["Previous", "Play", "Next", "Shuffle: off", "Repeat: off", "Play queue"] {
        assert!(h.query_all_by_role_and_label(Role::Button, name).next().is_some(), "{name}");
    }
    assert!(h.query_all_by_role(Role::SearchInput).next().is_some());
    assert_eq!(h.query_all_by_role(Role::Tab).count(), 3);
}

/// Without the system's file chooser, adding files asks for the path in a dialog of the window,
/// which takes the focus, refuses a path where nothing is (and says so aloud), and closes with Esc.
#[test]
fn a_path_is_typed_when_there_is_no_file_chooser() {
    let _one = alone();
    let mut h = window_with("songs", true);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::O);
    h.run_steps(3);
    let field = h.get_by_role_and_label(Role::TextInput, "File or folder to add");
    assert!(field.accesskit_node().is_focused());
    field.type_text("/no/such/place/for/musiccraft");
    h.run_steps(3);
    // Shown beside the field, and spoken by the live region while the focus stays in the field.
    assert!(h.query_all_by_label("Nothing is at this path.").count() >= 2);
    assert!(
        h.query_all_by_role(Role::Status)
            .any(|n| n.accesskit_node().label().as_deref() == Some("Nothing is at this path."))
    );
    assert!(h.get_by_role_and_label(Role::TextInput, "File or folder to add").accesskit_node().is_focused());
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(h.query_by_label("File or folder to add").is_none());
}

/// Controls › Even Volume is a named checkbox that turns the setting on and off.
#[test]
fn even_volume_is_switched_from_the_controls_menu() {
    let _one = alone();
    let mut h = window("songs");
    assert!(!h.state().engine.settings.even_volume);
    for on in [true, false] {
        h.get_by_role_and_label(Role::Button, "Controls").click();
        h.run_steps(3);
        let item = h.get_by_role_and_label(Role::CheckBox, "Even Volume");
        assert_eq!(item.accesskit_node().toggled().is_some_and(|t| t == egui::accesskit::Toggled::True), !on);
        item.click();
        h.run_steps(3);
        assert_eq!(h.state().engine.settings.even_volume, on);
    }
}

/// File › Add Folder to Library asks whether to copy the songs or leave them where they are,
/// leaving them by default; the folder is then listed in Settings, where a named button takes it
/// away.
#[test]
fn a_folder_is_added_without_copying_and_taken_away_in_settings() {
    let _one = alone();
    let place = tempfile::tempdir().unwrap();
    let mut h = window_with("songs", true);
    h.get_by_role_and_label(Role::Button, "File").click();
    h.run_steps(3);
    h.get_by_label("Add Folder to Library…").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::TextInput, "Folder to add").type_text(&place.path().display().to_string());
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Add").click();
    h.run_steps(3);
    let leave = h.get_by_role_and_label(Role::RadioButton, "Leave the songs where they are");
    assert_eq!(leave.accesskit_node().toggled(), Some(egui::accesskit::Toggled::True));
    h.get_by_role_and_label(Role::Button, "Add").click();
    h.run_steps(3);
    assert_eq!(h.state().engine.settings.folders.len(), 1);
    assert!(h.query_by_label("Leave the songs where they are").is_none(), "the dialog closes");
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Comma);
    h.run_steps(3);
    let shown = h.state().engine.settings.folders[0].display().to_string();
    h.get_by_role_and_label(Role::Button, &format!("Take Away {shown}")).click();
    h.run_steps(3);
    assert!(h.state().engine.settings.folders.is_empty());
}

/// Keep on Top is a choice of the View menu and a check box of the compact player, and both change
/// the one setting.
#[test]
fn keep_on_top_is_in_the_menu_and_the_compact_player() {
    let _one = alone();
    let mut h = window("albums");
    assert!(!h.state().engine.settings.keep_on_top);
    h.get_by_label("View").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::CheckBox, "Keep on Top").click();
    h.run_steps(3);
    assert!(h.state().engine.settings.keep_on_top);
    h.get_by_label("View").click();
    h.run_steps(3);
    h.get_by_label("Compact Player").click();
    h.run_steps(4);
    let on_top = h.get_by_role_and_label(Role::CheckBox, "On Top");
    assert!(on_top.accesskit_node().toggled().is_some_and(|t| t == egui::accesskit::Toggled::True));
    on_top.click();
    h.run_steps(3);
    assert!(!h.state().engine.settings.keep_on_top);
}

/// The song the window's sorted song list puts last, which is far below what the window shows.
fn last_song(h: &Harness<'_, App>) -> Option<(String, String)> {
    let lib = h.state().engine.library()?;
    let mut list: Vec<_> = lib.tracks().collect();
    musiccraft_library::query::sort(&mut list, musiccraft_library::query::Sort::Artist, false);
    let t = list.last()?;
    Some((t.id.clone(), t.info.title.clone()))
}

/// A song of the album the album grid puts last, below what the window shows.
fn last_album_song(h: &Harness<'_, App>) -> Option<(String, String)> {
    let lib = h.state().engine.library()?;
    let mut albums = musiccraft_library::query::albums(lib.tracks());
    albums.sort_by_cached_key(|a| {
        (musiccraft_library::query::sort_key(&a.title), musiccraft_library::query::sort_key(&a.artist))
    });
    let id = albums.last()?.tracks.first()?.clone();
    let title = lib.track(&id)?.info.title.clone();
    Some((id, title))
}

fn play(h: &mut Harness<'_, App>, id: &str) {
    h.state_mut().engine.hold(vec![musiccraft_library::Item::local(id)], 0);
    h.run_steps(2);
}

/// Go to Current Song opens the songs, then selects and shows the row of the song that is
/// playing, even when it is far down the list.
#[test]
fn go_to_current_song_shows_its_row() {
    let _one = alone();
    let mut h = window("albums");
    let (id, title) = last_song(&h).unwrap();
    play(&mut h, &id);
    let shown = |h: &Harness<'_, App>| {
        h.query_all_by_role(Role::Row).any(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with(&title)))
    };
    h.state_mut().view = musiccraft_ui::View::Songs;
    h.run_steps(3);
    assert!(!shown(&h), "the song starts out of sight");
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::L);
    h.run_steps(4);
    let row = h
        .query_all_by_role(Role::Row)
        .find(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with(&title)))
        .expect("the row of the song is drawn");
    assert!(row.accesskit_node().is_selected().unwrap_or(false));
    assert!(row.accesskit_node().is_focused());
}

/// Started from an album, the song is shown with its album open.
#[test]
fn go_to_current_song_opens_its_album() {
    let _one = alone();
    // Small enough that the last album starts out of sight.
    let mut h = window_sized("songs", false, [900.0, 520.0]);
    let (id, title) = last_album_song(&h).unwrap();
    play(&mut h, &id);
    h.state_mut().played_from = Some(musiccraft_ui::View::Albums);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::L);
    h.run_steps(4);
    let s = h.state();
    assert_eq!(s.view, musiccraft_ui::View::Albums);
    let open = s.open_album.clone().expect("an album is open");
    let lib = s.engine.library().unwrap();
    let album = musiccraft_library::query::albums(lib.tracks()).into_iter().find(|a| a.key == open).unwrap();
    assert!(album.tracks.contains(&id));
    let focused = h.query_all_by_role(Role::ListItem).find(|n| n.accesskit_node().is_focused());
    let label = focused.and_then(|n| n.accesskit_node().label()).unwrap_or_default();
    assert!(label.starts_with(&title), "the song of the album has the focus: {label:?}");
}

/// A very long file name is cut short: the viewer's buttons stay inside the window.
#[test]
fn a_long_picture_name_leaves_the_buttons_in_the_window() {
    let _one = alone();
    let mut h = window("albums");
    let (id, _) = last_song(&h).unwrap();
    let song = h.state().engine.album_files(&id).into_iter().next().expect("the song is on this computer");
    let folder = song.parent().unwrap().to_owned();
    let long = folder.join(format!("{}.png", "W".repeat(200)));
    std::fs::write(&long, b"not a picture").unwrap();
    play(&mut h, &id);
    h.run_steps(3);
    h.get_all_by_role_and_label(Role::Image, "Album picture").next().unwrap().focus();
    h.run_steps(2);
    h.key_press(egui::Key::Enter);
    for _ in 0..200 {
        if h.query_all_by_label_contains(", 1 of ").next().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_steps(1);
    }
    for _ in 0..8 {
        h.key_press(egui::Key::ArrowRight);
        h.run_steps(1);
    }
    h.run_steps(2);
    let _ = std::fs::remove_file(&long);
    // The long name is the one on screen.
    assert!(h.query_all_by_label_contains(&"W".repeat(40)).next().is_some(), "the long name is shown");
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1180.0, 760.0));
    for label in ["Close", "Previous picture"] {
        let r = h.get_by_role_and_label(Role::Button, label).rect();
        assert!(window.contains_rect(r), "{label} {r:?} is inside the window");
    }
}

/// A smart playlist played endlessly says so in the queue, which offers to stop adding songs;
/// stopping leaves the queue as it is.
#[test]
fn an_endless_mix_is_shown_in_the_queue_and_can_be_stopped() {
    let _one = alone();
    let mut h = window("albums");
    let id = h
        .state()
        .engine
        .library()
        .and_then(|l| l.playlists().iter().find(|p| p.smart.is_some()).map(|p| p.id.clone()))
        .expect("the demonstration has a smart playlist");
    h.state_mut().engine.run(musiccraft_engine::Command::PlaySmart { id, endless: true }).unwrap();
    h.state_mut().show_queue = true;
    h.run_steps(3);
    assert!(h.query_all_by_label_contains("Adding songs from").next().is_some());
    let length = h.state().engine.queue.items().len();
    h.get_by_role_and_label(Role::Button, "Stop Adding Songs").click();
    h.run_steps(3);
    assert!(h.state().engine.mix().is_none());
    assert_eq!(h.state().engine.queue.items().len(), length);
    assert!(h.query_all_by_label_contains("Adding songs from").next().is_none());
    assert!(h.query_all_by_label_contains("No more songs are added").next().is_some(), "said aloud too");
}

/// The compact player has no room for the viewer: opening it brings the full window back.
#[test]
fn the_viewer_leaves_the_compact_player() {
    let _one = alone();
    let mut h = window_sized("albums", false, [680.0, 118.0]);
    let (id, _) = last_song(&h).unwrap();
    play(&mut h, &id);
    h.state_mut().compact = true;
    h.run_steps(3);
    h.get_all_by_role_and_label(Role::Image, "Album picture").next().unwrap().focus();
    h.run_steps(2);
    h.key_press(egui::Key::Enter);
    h.run_steps(4);
    assert!(!h.state().compact);
    assert!(h.query_all_by_role_and_label(Role::Button, "Next picture").next().is_some());
}

/// From the compact player, Go to Current Song goes back to the full window to show the song.
#[test]
fn go_to_current_song_leaves_the_compact_player() {
    let _one = alone();
    let mut h = window("albums");
    let (id, title) = last_song(&h).unwrap();
    play(&mut h, &id);
    h.state_mut().compact = true;
    h.run_steps(2);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::L);
    h.run_steps(4);
    assert!(!h.state().compact);
    assert!(h.query_all_by_role(Role::Row).any(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with(&title))));
}

/// A search that hides the song is never cleared by itself: the status line says so and offers
/// to clear it, and then the row is shown.
#[test]
fn a_search_hiding_the_song_is_cleared_only_when_asked() {
    let _one = alone();
    let mut h = window("songs");
    let (id, title) = last_song(&h).unwrap();
    play(&mut h, &id);
    "no song is called this".clone_into(&mut h.state_mut().search);
    h.run_steps(2);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::L);
    h.run_steps(4);
    assert_eq!(h.state().search, "no song is called this");
    assert!(h.query_all_by_label("The search hides the song that is playing.").next().is_some());
    h.get_by_role_and_label(Role::Button, "Clear the Search").click();
    h.run_steps(4);
    assert!(h.state().search.is_empty());
    let row = h
        .query_all_by_role(Role::Row)
        .find(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with(&title)))
        .expect("the row of the song is drawn");
    assert!(row.accesskit_node().is_selected().unwrap_or(false));
}

/// The album page has no rating column, so a rated song shows its stars beside its time, and
/// says them; a song without a rating says none.
#[test]
fn an_album_shows_the_stars_of_its_songs() {
    let _one = alone();
    let mut h = window("albums");
    let (key, rated, plain) = {
        let lib = h.state().engine.library().unwrap();
        let album = musiccraft_library::query::albums(lib.tracks()).into_iter().find(|a| a.tracks.len() > 1).unwrap();
        let title = |id: &str| lib.track(id).unwrap().info.title.clone();
        (album.key.clone(), album.tracks[0].clone(), (album.tracks[1].clone(), title(&album.tracks[1])))
    };
    h.state_mut().cmd(musiccraft_engine::Command::Rate { ids: vec![rated.clone()], stars: 4 });
    h.state_mut().cmd(musiccraft_engine::Command::Rate { ids: vec![plain.0.clone()], stars: 0 });
    let title = h.state().engine.library().unwrap().track(&rated).unwrap().info.title.clone();
    h.state_mut().open_album = Some(key);
    h.run_steps(4);
    let label = |h: &Harness<'_, App>, title: &str| {
        h.query_all_by_role(Role::ListItem)
            .filter_map(|n| n.accesskit_node().label())
            .find(|l| l.starts_with(title))
            .unwrap_or_default()
    };
    assert!(label(&h, &title).ends_with("4 stars"), "{:?}", label(&h, &title));
    assert!(!label(&h, &plain.1).contains("star"), "{:?}", label(&h, &plain.1));
}

/// The album's picture opens the large viewer from the keyboard; the viewer says which picture
/// it shows and where it is in the list, keeps the focus, and Esc closes it.
#[test]
fn the_album_picture_opens_large_and_closes_with_escape() {
    let _one = alone();
    let mut h = window("albums");
    let viewing = |h: &Harness<'_, App>| h.query_all_by_role_and_label(Role::Button, "Next picture").count();
    assert_eq!(viewing(&h), 0);
    h.get_all_by_role_and_label(Role::Image, "Album picture").next().unwrap().focus();
    h.run_steps(2);
    h.key_press(egui::Key::Enter);
    h.run_steps(4);
    assert_eq!(viewing(&h), 1);
    // The album's folders are looked through off the window's thread.
    for _ in 0..200 {
        if h.query_all_by_label_contains(", 1 of ").next().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_steps(1);
    }
    // The picture that arrived changes the layout, and the large picture is read in the
    // background: the focus settles a few frames later on a busy machine.
    let close = |h: &Harness<'_, App>| h.get_by_role_and_label(Role::Button, "Close").accesskit_node().is_focused();
    for _ in 0..50 {
        if close(&h) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.run_steps(1);
    }
    assert!(h.query_all_by_label_contains(", 1 of ").next().is_some());
    assert!(close(&h));
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert_eq!(viewing(&h), 0);
}

/// A song with timed lyrics shows them line by line, each a button that goes to its point of the
/// song, in the order they are sung.
#[test]
fn timed_lyrics_are_shown_line_by_line() {
    let _one = alone();
    let mut h = window("albums");
    let id = h
        .state()
        .engine
        .library()
        .and_then(|l| l.tracks().find(|t| t.info.title == "Fold Lines").map(|t| t.id.clone()))
        .expect("the demonstration has a song with timed lyrics");
    play(&mut h, &id);
    h.state_mut().show_lyrics = true;
    h.run_steps(3);
    let lines = h.state().engine.library().unwrap().timed_lyrics(&id).unwrap();
    assert!(lines.len() > 3);
    let tops: Vec<f32> = lines.iter().map(|l| h.get_by_role_and_label(Role::Button, &l.text).rect().min.y).collect();
    assert!(tops.windows(2).all(|w| w[0] < w[1]), "one below the other, in time order: {tops:?}");
}
