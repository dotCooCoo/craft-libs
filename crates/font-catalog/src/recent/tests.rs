use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::tests::{RemoveOnDrop, collection, font, linux_env, spec, temp, write};
use crate::{Catalog, FontEnv, FontFileError, Limits, Source};

/// Longer than any file system's step, in nanoseconds.
const HOUR: i128 = 3_600_000_000_000;

thread_local! {
    /// How many times this thread has read a file to compare it.
    pub(crate) static COMPARED: Cell<usize> = const { Cell::new(0) };
}

/// Opens the file or folder at `path` to set its times.
fn open_for_times(path: &Path) -> std::fs::File {
    #[cfg(not(windows))]
    return std::fs::File::open(path).unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path).unwrap()
    }
}

fn set_time(path: &Path, time: SystemTime) {
    open_for_times(path).set_modified(time).unwrap();
}

/// Makes a change that leaves the file or folder at `path` with the time it had, as one within a step of the file
/// system's clock does.
pub(crate) fn in_the_same_step(path: &Path, change: impl FnOnce()) {
    let was = modified(path).unwrap();
    change();
    set_time(path, was);
    assert_eq!(modified(path), Some(was));
}

/// Stops this thread's clock, so that what a test makes stays recent however long its steps take, and gives the time.
pub(crate) fn stop_clock() -> SystemTime {
    let now = SystemTime::now();
    saved::STOPPED.set(Some(saved::nanos(now)));
    now
}

fn plain(root: &Path) -> Catalog {
    Catalog::new(linux_env(root)).with_font_service(false)
}

/// What a scan that begins `later` than now notes of a folder or file with the time `time` that holds `holds`.
fn noted(time: SystemTime, later: i128, holds: Option<u64>) -> Option<Recent> {
    Recent::of(Some(time), saved::now() + later, || holds)
}

#[test]
fn what_a_folder_or_file_holds_is_read_only_while_its_time_can_hide_a_change() {
    let now = stop_clock();
    let year = Duration::from_secs(365 * 24 * 60 * 60);
    assert!(Recent::of(None, saved::now(), || panic!("there is nothing to read")).is_none());
    assert!(noted(now - year, 0, Some(1)).is_none(), "it was left alone for long enough");
    assert!(noted(now, HOUR, Some(1)).is_none());

    // The last is one on a network drive whose clock is ahead.
    for time in [now, now + Duration::from_secs(2), now + year] {
        saved::AHEAD.set(0);
        let mut recent = noted(time, 0, Some(1));
        assert!(!Recent::changed(&mut recent, || Some(1)));
        assert!(recent.is_some(), "a change can still be hidden");
        assert!(Recent::changed(&mut recent, || Some(2)));
        assert!(Recent::changed(&mut recent, || None), "it can't be read any more");

        saved::AHEAD.set(HOUR);
        assert!(Recent::changed(&mut recent, || Some(2)), "also when it is first compared later");
        assert!(!Recent::changed(&mut recent, || Some(1)));
        let reads = Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(2)
        };
        assert!(!Recent::changed(&mut recent, read));
        assert_eq!((reads.get(), recent.is_none()), (0, true), "later changes show in the time");

        let mut unreadable = noted(time, -HOUR, None);
        assert!(!Recent::changed(&mut unreadable, || None));
        saved::AHEAD.set(2 * HOUR);
        assert!(!Recent::changed(&mut unreadable, || None));
        assert!(Recent::changed(&mut unreadable, || Some(1)), "it can have changed before it could be read");
    }
}

#[test]
fn a_font_added_or_removed_within_the_step_of_a_scan_is_a_change() {
    stop_clock();
    let root = temp("recent-folder");
    let _remove = RemoveOnDrop(root.clone());
    let env = FontEnv { font_store: Some(root.join("store")), ..linux_env(&root) };
    let (folder, store, outside) = (root.join("usr/share/fonts/new"), root.join("store/ofl"), root.join("manager"));
    let file = |folder: &Path| folder.join("Late.ttf");
    for empty in [&folder, &store, &outside] {
        std::fs::create_dir_all(empty).unwrap();
    }
    // A lister names a file before it is there.
    let named = file(&outside);
    let cat = Catalog::new(env).with_font_service(false).with_lister(Arc::new(move || vec![named.clone()]));
    cat.rescan();

    for (folder, in_store) in [(&folder, false), (&store, true), (&outside, false)] {
        assert!(!cat.installed_fonts_changed());
        in_the_same_step(folder, || write(&file(folder), font(&spec("Late", "Regular", 400))));
        assert_eq!(cat.store_changed(), in_store, "{}", folder.display());
        assert!(cat.rescan_if_changed(), "{}", folder.display());
        assert_eq!(cat.family("Late").as_deref(), Some("Late"));
        assert!(!cat.installed_fonts_changed() && !cat.store_changed(), "one rescan is enough");

        in_the_same_step(folder, || std::fs::remove_file(file(folder)).unwrap());
        assert_eq!(cat.store_changed(), in_store, "{}", folder.display());
        assert!(cat.rescan_if_changed(), "{}", folder.display());
        assert_eq!(cat.family("Late"), None);
    }
}

#[test]
fn a_font_saved_again_within_the_step_of_a_scan_is_read_again() {
    stop_clock();
    let root = temp("recent-file");
    let _remove = RemoveOnDrop(root.clone());
    let (scanned, added) = (root.join("usr/share/fonts/Scanned.ttf"), root.join("elsewhere/Added.ttf"));
    write(&scanned, font(&spec("Scanned", "Regular", 400)));
    write(&added, font(&spec("Added", "Regular", 400)));
    let cat = plain(&root);
    cat.rescan();
    cat.add_file(&added, Source::Document, &Limits::default()).unwrap();

    for (file, family) in [(&scanned, "Scanned"), (&added, "Added")] {
        let face = cat.styles(family)[0].clone();
        let old = cat.load(&face).unwrap();
        assert!(Arc::ptr_eq(&old.bytes, &cat.load(&face).unwrap().bytes), "the bytes are shared");
        let generation = cat.generation();
        cat.rescan();
        assert_eq!(cat.generation(), generation, "nothing changed");

        // The same names and size: a whole file can take the place of one that was read while it was written.
        let new = font(&spec(family, "Regular", 350));
        assert_eq!(new.len(), old.bytes.len());
        in_the_same_step(file, || std::fs::write(file, &new).unwrap());
        assert_eq!(cat.load(&face).unwrap().bytes[..], new[..], "the old bytes are still held");
        assert_eq!(cat.installed_fonts_changed(), family == "Scanned", "only a scanned file is compared");
        cat.rescan();
        assert_eq!(cat.changes_since(generation).changed, [family]);
        let again = cat.styles(family)[0].clone();
        assert_eq!(again.weight_class, Some(350));
        assert_ne!(again.file_revision(), face.file_revision());

        let generation = cat.generation();
        assert!(!cat.installed_fonts_changed());
        cat.rescan();
        assert_eq!(cat.generation(), generation, "one rescan is enough");
        assert_eq!(cat.styles(family)[0].file_revision(), again.file_revision());
    }
}

/// The fonts of a collection can have changed places, so bytes read before belong to another face.
#[test]
fn bytes_held_from_before_a_save_do_not_stand_in_for_a_file_that_is_gone() {
    stop_clock();
    let root = temp("recent-held");
    let _remove = RemoveOnDrop(root.clone());
    let file = root.join("usr/share/fonts/Held.ttf");
    write(&file, font(&spec("Held", "Regular", 400)));
    let cat = plain(&root);
    cat.rescan();
    let old_face = cat.styles("Held")[0].clone();
    let old = cat.load(&old_face).unwrap();
    let max = old.bytes.len() as u64;
    assert!(Arc::ptr_eq(&old.bytes, &cat.load_within(&old_face, max).unwrap().bytes));
    assert!(matches!(cat.load_within(&old_face, max - 1), Err(FontFileError::TooLarge { .. })), "the file is not read past the limit");

    let gone = |face| matches!(cat.load(face), Err(FontFileError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound);
    in_the_same_step(&file, || write(&file, font(&spec("Held", "Regular", 350))));
    cat.rescan();
    let face = cat.styles("Held")[0].clone();
    let (data, time) = (std::fs::read(&file).unwrap(), modified(&file).unwrap());
    std::fs::remove_file(&file).unwrap();
    assert!(gone(&face), "only the bytes from before the save are held");

    // Those read since do.
    write(&file, &data);
    set_time(&file, time);
    let new = cat.load(&face).unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(Arc::ptr_eq(&new.bytes, &cat.load(&face).unwrap().bytes));

    // Nor do bytes from after a save that no scan has seen.
    write(&file, font(&spec("Held", "Regular", 300)));
    set_time(&file, time);
    let unseen = cat.load(&face).unwrap();
    assert_ne!(unseen.bytes, new.bytes);
    std::fs::remove_file(&file).unwrap();
    assert!(gone(&face));
}

/// Loading a family asks for all its faces at once. The bytes are compared with the file only once then.
#[test]
fn the_faces_of_a_collection_saved_just_now_share_one_look_at_their_file() {
    stop_clock();
    let root = temp("recent-collection");
    let _remove = RemoveOnDrop(root.clone());
    let file = root.join("usr/share/fonts/Both.ttc");
    write(&file, collection(&[font(&spec("Both", "Regular", 400)), font(&spec("Both", "Bold", 700))]));
    let cat = plain(&root);
    cat.rescan();
    let faces = cat.styles("Both");
    let load = || cat.load_faces_within(&faces, u64::MAX).into_iter().map(Result::unwrap).collect::<Vec<_>>();
    let held = load();
    assert_eq!(held.iter().map(|data| data.index).collect::<Vec<_>>(), [0, 1]);
    COMPARED.set(0);
    let again = load();
    assert_eq!(COMPARED.get(), 1);
    assert!(again.iter().all(|data| Arc::ptr_eq(&data.bytes, &held[0].bytes)) && again.len() == 2);

    // Without the file, each face is still checked by itself: the catalog has no third one.
    std::fs::remove_file(&file).unwrap();
    let unknown = crate::FaceInfo { index: 2, ..faces[0].clone() };
    let loaded = cat.load_faces_within(&[faces[0].clone(), unknown], u64::MAX);
    assert_eq!(loaded.iter().map(Result::is_ok).collect::<Vec<_>>(), [true, false]);
}

/// Another program can keep a file from being read for a moment.
#[test]
fn a_file_that_cannot_be_read_for_a_moment_is_still_compared_with_its_last_bytes() {
    let now = stop_clock();
    let with = |known, ahead, read: Option<u64>| Compared::with(known, Some(now), saved::now() + ahead, || read);
    for ahead in [0, HOUR] {
        let first = with(None, 0, Some(1));
        assert_eq!((first.others, first.known.and_then(|known| known.holds)), (None, Some(1)));
        let mut unread = with(first.known, ahead, None);
        assert_eq!((unread.others, unread.known.and_then(|known| known.holds)), (None, Some(1)), "the faces are still those of the last bytes");
        assert!(!Recent::changed(&mut unread.recent, || None), "no scan after another meanwhile");
        let mut unread = with(unread.known, ahead, None);
        assert!(Recent::changed(&mut unread.recent, || Some(1)), "it can be read again");

        for (digest, others) in [(1, None), (2, Some(2))] {
            let again = with(unread.known, ahead, Some(digest));
            assert_eq!(again.others, others);
            let noted = (ahead == 0).then_some(digest);
            assert_eq!(again.recent.and_then(|recent| recent.holds), noted, "nothing is noted once the time tells a change");
            assert_eq!(again.known.and_then(|known| known.holds), noted);
        }

        // The faces of a file whose bytes could never all be read can be those of any bytes.
        let never = with(with(None, 0, None).known, ahead, None);
        assert_eq!((never.others, never.known.map(|known| known.holds)), (None, Some(None)));
        assert_eq!(with(never.known, ahead, Some(1)).others, Some(1));
    }
}

/// Many fonts can be installed just before a scan.
#[test]
fn a_check_reads_only_so_much_and_later_checks_go_on_from_there() {
    stop_clock();
    let root = temp("recent-many");
    let _remove = RemoveOnDrop(root.clone());
    let many = font(&spec("Many", "Regular", 400));
    let files = ["A.ttf", "B.ttf", "Suitcase"].map(|name| root.join("usr/share/fonts").join(name));
    for file in files.iter().take(2) {
        write(file, &many);
    }
    // All it holds is in its resource fork.
    crate::suitcase::tests::write_suitcase(&files[2], std::slice::from_ref(&many));
    let cat = plain(&root);
    cat.rescan();
    let read_by = |check: &dyn Fn() -> bool| {
        COMPARED.set(0);
        (check(), COMPARED.get())
    };
    assert_eq!(read_by(&|| cat.installed_fonts_changed()), (false, 3));
    assert_eq!(read_by(&|| cat.installed_fonts_changed_within(1)), (false, 1), "at least one file");
    in_the_same_step(&files[1], || write(&files[1], font(&spec("Many", "Regular", 350))));
    assert!((0..files.len()).any(|_| cat.installed_fonts_changed_within(1)), "the checks get to each file");
    std::fs::remove_file(&files[0]).unwrap();
    std::fs::remove_file(&files[1]).unwrap();
    crate::suitcase::tests::write_suitcase(&root.join("usr/share/fonts/Second"), std::slice::from_ref(&many));
    cat.rescan();
    assert_eq!(read_by(&|| cat.installed_fonts_changed_within(1)), (false, 1), "a resource fork counts as well");
    for file in files.iter().take(2) {
        write(file, &many);
    }
    cat.rescan();

    saved::AHEAD.set(HOUR);
    // The three files and the second suitcase.
    for _ in 0..4 {
        assert_eq!(read_by(&|| cat.installed_fonts_changed_within(1)), (false, 1));
    }
    assert_eq!(read_by(&|| cat.installed_fonts_changed_within(1)), (false, 0), "each was compared once more");
}

/// On a network drive whose clock is ahead every scan finds the folder and the file recent.
#[test]
fn fonts_with_a_time_in_the_future_are_no_change_by_themselves() {
    let root = temp("recent-future");
    let _remove = RemoveOnDrop(root.clone());
    let folder = root.join("usr/share/fonts/drive");
    let file = folder.join("Ahead.ttf");
    write(&file, font(&spec("Ahead", "Regular", 400)));
    let time = stop_clock() + Duration::from_secs(365 * 24 * 60 * 60);
    set_time(&file, time);
    set_time(&folder, time);
    let cat = plain(&root);
    cat.rescan();
    let scans = cat.completed_scans();
    for ahead in [0, HOUR, 2 * HOUR] {
        saved::AHEAD.set(ahead);
        assert!(!cat.rescan_if_changed() && !cat.store_changed());
    }
    assert_eq!(cat.completed_scans(), scans);
}

#[test]
fn a_suitcase_font_is_compared_by_its_resource_fork() {
    let root = temp("recent-suitcase");
    let _remove = RemoveOnDrop(root.clone());
    let file = root.join("Suitcase");
    let digest_with = |weight| {
        crate::suitcase::tests::write_suitcase(&file, &[font(&spec("Suitcase", "Regular", weight))]);
        contents(&file, None, MAX_CONTENTS)
    };
    let (regular, bold) = (digest_with(400), digest_with(700));
    assert!(regular.is_some() && bold.is_some());
    assert_ne!(regular, bold);
    assert_eq!(digest_with(400), regular);
}

/// Larger than one part, so a change past the first part counts.
#[test]
fn a_file_is_compared_to_its_end_and_only_inside_its_confined_folders() {
    let root = temp("recent-contents");
    let _remove = RemoveOnDrop(root.clone());
    let file = root.join("inside/Large.ttf");
    let mut bytes = vec![7; 2 * PART + 1];
    write(&file, &bytes);
    let whole = contents(&file, None, MAX_CONTENTS);
    assert_eq!(whole, Some(contents_of(&bytes)));
    *bytes.last_mut().unwrap() = 8;
    write(&file, &bytes);
    let changed = contents(&file, None, MAX_CONTENTS);
    assert_eq!(changed, Some(contents_of(&bytes)));
    assert_ne!(changed, whole);
    assert_eq!(contents(&file, None, 2), Some(contents_of(&[7, 7])), "no further than asked");

    for (confined, read) in [("inside", true), ("beside", false)] {
        let folder = root.join(confined);
        std::fs::create_dir_all(&folder).unwrap();
        let confinement = Confinement::new(&[folder]);
        assert_eq!(contents(&file, Some(&confinement), MAX_CONTENTS), changed.filter(|_| read), "{confined}");
    }
    assert_eq!(contents(&root.join("missing.ttf"), None, MAX_CONTENTS), None);
}
