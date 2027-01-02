use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::tests::{RemoveOnDrop, font, linux_env, spec, temp, write};
use crate::{Catalog, FontEnv, Limits, Source};

/// Longer than any file system's step, in nanoseconds.
const HOUR: i128 = 3_600_000_000_000;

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

fn plain(root: &Path) -> Catalog {
    Catalog::new(linux_env(root)).with_font_service(false)
}

/// What a scan that begins `later` than now notes of a folder or file with the time `time` that holds `holds`.
fn noted(time: SystemTime, later: i128, holds: Option<u64>) -> Option<Recent> {
    Recent::of(Some(time), saved::now() + later, || holds)
}

#[test]
fn what_a_folder_or_file_holds_is_read_only_while_its_time_can_hide_a_change() {
    let now = SystemTime::now();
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
    }
}

#[test]
fn a_font_added_or_removed_within_the_step_of_a_scan_is_a_change() {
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

/// On a network drive whose clock is ahead every scan finds the folder and the file recent.
#[test]
fn fonts_with_a_time_in_the_future_are_no_change_by_themselves() {
    let root = temp("recent-future");
    let _remove = RemoveOnDrop(root.clone());
    let folder = root.join("usr/share/fonts/drive");
    let file = folder.join("Ahead.ttf");
    write(&file, font(&spec("Ahead", "Regular", 400)));
    let time = SystemTime::now() + Duration::from_secs(365 * 24 * 60 * 60);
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
        contents(&file, None)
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
    let whole = contents(&file, None);
    assert_eq!(whole, Some(contents_of(&bytes)));
    *bytes.last_mut().unwrap() = 8;
    write(&file, &bytes);
    assert_eq!(contents(&file, None), Some(contents_of(&bytes)));
    assert_ne!(contents(&file, None), whole);

    for (confined, read) in [("inside", true), ("beside", false)] {
        let folder = root.join(confined);
        std::fs::create_dir_all(&folder).unwrap();
        let confinement = Confinement::new(&[folder]);
        assert_eq!(contents(&file, Some(&confinement)).is_some(), read, "{confined}");
    }
    assert_eq!(contents(&root.join("missing.ttf"), None), None);
}
