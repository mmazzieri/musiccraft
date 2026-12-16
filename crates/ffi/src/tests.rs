use crate::session::{Session, run};
use musiccraft_library::Library;
use musiccraft_library::model::{Info, Presence};
use musiccraft_library::scan::ScanResult;
use serde_json::{Value, json};
use std::path::Path;

fn ask(slot: &mut Option<Session>, request: Value) -> Value {
    run(slot, serde_json::from_value(request).unwrap()).unwrap()
}

/// Every `*.json` in a library folder's `Library/`, as an app passes them.
fn files(root: &Path) -> Value {
    let mut out = Vec::new();
    for e in std::fs::read_dir(root.join("Library")).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        out.push(json!({ "name": name, "text": std::fs::read_to_string(e.path()).unwrap() }));
    }
    Value::from(out)
}

fn write_unsaved(slot: &mut Option<Session>, root: &Path) {
    let unsaved = ask(slot, json!({ "op": "unsaved" }));
    let mut names = Vec::new();
    for f in unsaved.as_array().unwrap() {
        let name = f["name"].as_str().unwrap();
        std::fs::write(root.join("Library").join(name), f["text"].as_str().unwrap()).unwrap();
        names.push(name.to_owned());
    }
    ask(slot, json!({ "op": "saved", "names": names }));
}

/// A phone and a computer that share a folder see each other's songs, plays, love and playlists,
/// through the same files.
#[test]
fn a_phone_and_a_computer_converge() {
    let (shared, local) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut pc = Library::open(shared.path(), local.path(), "pc", "PC").unwrap();
    let mut scan = ScanResult::default();
    scan.presence.insert("A/B/1.mp3".into(), Presence::Here);
    scan.read.push(Info { path: "A/B/1.mp3".into(), title: "One".into(), size: 10, ..Info::default() });
    pc.apply_scan(scan);
    let id = pc.tracks().next().unwrap().id.clone();
    pc.record_play(&id).unwrap();
    pc.save().unwrap();

    let mut phone = None;
    ask(&mut phone, json!({ "op": "open", "device": "phone", "device_name": "Phone" }));
    ask(&mut phone, json!({ "op": "load", "files": files(shared.path()) }));
    ask(&mut phone, json!({ "op": "found", "files": [{ "path": "A/B/1.mp3", "size": 10 }, { "path": "C/2.mp3" }] }));
    let songs = ask(&mut phone, json!({ "op": "songs" }));
    assert_eq!(songs.as_array().unwrap().len(), 2, "the computer's song and the phone's new one");
    let one = ask(&mut phone, json!({ "op": "song", "id": id }));
    assert_eq!((one["title"].as_str(), one["here"].as_bool()), (Some("One"), Some(true)));
    ask(&mut phone, json!({ "op": "played", "id": id }));
    ask(&mut phone, json!({ "op": "set_loved", "id": id, "loved": true }));
    ask(&mut phone, json!({ "op": "create_playlist", "name": "Road", "songs": [id] }));
    write_unsaved(&mut phone, shared.path());
    assert_eq!(ask(&mut phone, json!({ "op": "state" }))["dirty"], json!(false));

    assert!(pc.refresh());
    let t = pc.track(&id).unwrap();
    assert!(t.loved && t.plays == 2, "plays on both are added");
    assert_eq!(pc.playlists().first().map(|p| p.name.as_str()), Some("Road"));
    assert!(pc.tracks().any(|t| t.info.path == "C/2.mp3" && t.info.guessed));
}

/// A damaged file of the phone's own is named for setting aside, and the app's copy is used.
#[test]
fn a_damaged_own_file_is_set_aside() {
    let mut phone = None;
    ask(&mut phone, json!({ "op": "open", "device": "phone", "device_name": "Phone" }));
    ask(&mut phone, json!({ "op": "load", "files": [] }));
    ask(&mut phone, json!({ "op": "found", "files": [{ "path": "1.mp3", "size": 1 }] }));
    let backups = ask(&mut phone, json!({ "op": "unsaved" }));
    let damaged = json!([{ "name": "phone.tracks.json", "text": "{\"format\":" }]);
    let answer = ask(&mut phone, json!({ "op": "load", "files": damaged, "backups": backups }));
    assert_eq!(answer["set_aside"], json!(["phone.tracks.json"]));
    assert_eq!(answer["songs"], json!(1), "the song comes back from the app's copy");
}

/// Junk requests are answered with errors, never a panic, through every way in.
#[test]
fn junk_never_panics() {
    for junk in [
        "",
        "null",
        "{}",
        "{\"op\":\"songs\"}",
        "{\"op\":\"nothing\"}",
        "{\"op\":\"open\",\"device\":\"../x\",\"device_name\":\"\"}",
        "{\"op\":\"open\",\"device\":\"d\",\"device_name\":\"\"}",
        "{\"op\":\"set_rating\",\"id\":\"\",\"stars\":255}",
        "{\"op\":\"load\",\"files\":[{\"name\":\"d.tracks.json\",\"text\":\"[]\"},{\"name\":\"x.json\",\"text\":\"\\u0000\"}]}",
        "{\"op\":\"found\",\"files\":[{\"path\":\"../../etc/passwd.mp3\"},{\"path\":\"\"},{\"path\":\"a//b.mp3\"}]}",
        "{\"op\":\"playlist_songs\",\"id\":\"x\"}",
        "{\"op\":\"saved\",\"names\":[\"../../x\"]}",
        "{\"op\":\"car_children\",\"parent\":\"songs\",\"page\":18446744073709551615,\"page_size\":0}",
        "{\"op\":\"car_queue\",\"id\":\"songs|\"}",
        "{\"op\":\"car_search\",\"text\":\"\\u0000\"}",
    ] {
        let answer: Value = serde_json::from_str(&crate::call(junk)).unwrap();
        assert!(answer.get("ok").is_some() || answer.get("error").is_some(), "{junk:?}");
    }
    let request = std::ffi::CString::new("{\"op\":\"state\"}").unwrap();
    // SAFETY: a valid string in, and the answer freed once.
    #[allow(unsafe_code)]
    unsafe {
        let answer = crate::c::musiccraft_call(request.as_ptr());
        assert!(std::ffi::CStr::from_ptr(answer).to_str().unwrap().contains("\"ok\""));
        crate::c::musiccraft_free(answer);
        assert!(!crate::c::musiccraft_call(std::ptr::null()).is_null());
    }
}

/// A phone whose library has an album with two songs on the phone and one not, an album with no
/// song on the phone, a playlist of the missing song alone, and one that holds a song twice.
fn car_phone() -> (Option<Session>, tempfile::TempDir) {
    let (shared, local) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut pc = Library::open(shared.path(), local.path(), "pc", "PC").unwrap();
    let mut scan = ScanResult::default();
    for (path, album, track, title) in [
        ("A/Road/1.mp3", "Road", 1, "First Mile"),
        ("A/Road/2.mp3", "Road", 2, "Second Mile"),
        ("A/Road/3.mp3", "Road", 3, "Third Mile"),
        ("B/Sea/1.mp3", "Sea", 1, "Tide"),
    ] {
        scan.presence.insert(path.into(), Presence::Here);
        scan.read.push(Info {
            path: path.into(),
            title: title.into(),
            artist: "Ann".into(),
            album: album.into(),
            track,
            size: 10,
            ..Info::default()
        });
    }
    pc.apply_scan(scan);
    let third = pc.tracks().find(|t| t.info.title == "Third Mile").unwrap().id.clone();
    pc.create_playlist("Away", vec![musiccraft_library::Item::local(&third)], None);
    let id = |title: &str| pc.tracks().find(|t| t.info.title == title).unwrap().id.clone();
    let twice = ["First Mile", "Second Mile", "First Mile"].map(|t| musiccraft_library::Item::local(&id(t)));
    pc.create_playlist("Twice", twice.to_vec(), None);
    pc.save().unwrap();
    let mut phone = None;
    ask(&mut phone, json!({ "op": "open", "device": "phone", "device_name": "Phone" }));
    ask(&mut phone, json!({ "op": "load", "files": files(shared.path()) }));
    ask(&mut phone, json!({ "op": "found", "files": [{ "path": "A/Road/1.mp3" }, { "path": "A/Road/2.mp3" }] }));
    (phone, shared)
}

fn titles(page: &Value) -> Vec<String> {
    page["nodes"].as_array().unwrap().iter().map(|n| n["title"].as_str().unwrap().to_owned()).collect()
}

/// A car lists only what would play: songs on the phone, and the lists that hold some.
#[test]
fn a_car_sees_only_songs_on_the_phone() {
    let (mut phone, _shared) = car_phone();
    let albums = ask(&mut phone, json!({ "op": "car_children", "parent": "albums" }));
    assert_eq!(titles(&albums), ["Road"], "the album with no song here is left out");
    let road = albums["nodes"][0]["id"].as_str().unwrap().to_owned();
    let songs = ask(&mut phone, json!({ "op": "car_children", "parent": road }));
    assert_eq!(titles(&songs), ["First Mile", "Second Mile"]);
    let lists = ask(&mut phone, json!({ "op": "car_children", "parent": "playlists" }));
    assert!(!titles(&lists).contains(&"Away".to_owned()), "a playlist with nothing here is left out");
    let artists = ask(&mut phone, json!({ "op": "car_children", "parent": "artists" }));
    assert_eq!(titles(&artists), ["Ann"]);
}

/// Choosing a song plays its list from that song; a search plays what it found.
#[test]
fn a_car_plays_the_list_around_a_song() {
    let (mut phone, _shared) = car_phone();
    let all = ask(&mut phone, json!({ "op": "car_children", "parent": "songs" }));
    let second = all["nodes"][1]["id"].as_str().unwrap().to_owned();
    let queue = ask(&mut phone, json!({ "op": "car_queue", "id": second }));
    assert_eq!(queue["songs"].as_array().unwrap().len(), 2);
    assert_eq!(queue["start"], json!(1), "it starts from the chosen song, not the first");
    let found = ask(&mut phone, json!({ "op": "car_search", "text": "second" }));
    let found = found.as_array().unwrap();
    assert_eq!(found.len(), 1, "the song not on the phone is not found");
    let queue = ask(&mut phone, json!({ "op": "car_queue", "id": found[0]["id"] }));
    assert_eq!(queue["songs"].as_array().unwrap().len(), 1);
}

/// Pages cover a list once, whatever the page size, and odd ids are refused, not a panic.
#[test]
fn a_car_pages_a_list_and_refuses_junk() {
    let (mut phone, _shared) = car_phone();
    let mut seen = Vec::new();
    for page in 0..3 {
        let p = ask(&mut phone, json!({ "op": "car_children", "parent": "songs", "page": page, "page_size": 1 }));
        assert_eq!(p["total"], json!(2));
        seen.extend(titles(&p));
    }
    assert_eq!(seen, ["First Mile", "Second Mile"]);
    for id in ["", "|", "album/", "playlist/none|x", "songs|nobody", "search/|", "nothing/at/all"] {
        assert!(
            run(&mut phone, serde_json::from_value(json!({ "op": "car_queue", "id": id })).unwrap()).is_err(),
            "{id:?}"
        );
    }
    for parent in ["album/", "artist/", "search/", "|", "nothing"] {
        let _ = run(
            &mut phone,
            serde_json::from_value(json!({ "op": "car_children", "parent": parent, "page": usize::MAX })).unwrap(),
        );
    }
}

/// A song a playlist holds twice plays from the place it was chosen; a whole list plays from its start.
#[test]
fn a_car_plays_from_the_chosen_place() {
    let (mut phone, _shared) = car_phone();
    let lists = ask(&mut phone, json!({ "op": "car_children", "parent": "playlists" }));
    let twice = lists["nodes"].as_array().unwrap().iter().find(|n| n["title"] == "Twice").unwrap()["id"].clone();
    let rows = ask(&mut phone, json!({ "op": "car_children", "parent": twice }));
    let rows = rows["nodes"].as_array().unwrap();
    assert_ne!(rows[0]["id"], rows[2]["id"], "the same song twice has two rows");
    let queue = ask(&mut phone, json!({ "op": "car_queue", "id": rows[2]["id"] }));
    assert_eq!(queue["start"], json!(2), "it starts from the second time, not the first");
    let found = ask(&mut phone, json!({ "op": "car_queue", "list": "search/Mile" }));
    assert_eq!(found["songs"].as_array().unwrap().len(), 2);
}
