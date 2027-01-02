//! Changes that a modification time doesn't show. File systems keep times in steps, of up to two seconds on FAT, so a
//! folder or file that changes again within the step in which a scan looked at it keeps the time that the scan noted.
//! Of one that changed shortly before the scan, the scan also notes what it holds, and the change checks compare that
//! as well until a later change has to show in the time.

use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::confined::{Confinement, open_font};
use crate::saved;

#[cfg(test)]
pub(crate) mod tests;

/// The most names compared of one folder, as many as a scan looks at in all. Of a folder with more, only the time counts.
const MAX_NAMES: usize = 200_000;
/// The most bytes compared of one file, the size of the largest font file loaded.
pub(crate) const MAX_CONTENTS: u64 = 512 << 20;
/// How much of a file is read at a time.
const PART: usize = 64 << 10;

/// What a folder or file held that had changed shortly before it was looked at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Recent {
    /// The time then, no earlier than the modification time was read.
    noted: i128,
    /// The digest of the folder's names or the file's bytes; `None` when they couldn't be read.
    pub(crate) holds: Option<u64>,
}

impl Recent {
    /// What `read` gives of a folder or file with the time `modified`; `None` without calling it when it was left alone
    /// for long enough before `start`, a time before `modified` was read. A time in the future counts as recent. Called
    /// before the folder is listed or the file is read for its fonts, so that a later change differs from what is noted.
    pub(crate) fn of(modified: Option<SystemTime>, start: i128, read: impl FnOnce() -> Option<u64>) -> Option<Self> {
        if saved::is_settled(saved::nanos(modified?), start) {
            return None;
        }
        Some(Self::now(read))
    }

    fn now(read: impl FnOnce() -> Option<u64>) -> Self {
        let noted = saved::now();
        Self { noted, holds: read() }
    }

    /// Whether a folder or file whose time is still the noted one holds something else, by what `read` gives now. Once
    /// the clock has moved on by more than a step, every later change shows in the time: `recent` is then emptied, and
    /// nothing is read any more. That counts from when it was noted, so a time in the future ends it too. What couldn't
    /// be read then or now is compared again each time: it can have changed meanwhile.
    pub(crate) fn changed(recent: &mut Option<Self>, read: impl FnOnce() -> Option<u64>) -> bool {
        let Some(seen) = *recent else { return false };
        let now = saved::now();
        if read() != seen.holds {
            return true;
        }
        if seen.holds.is_some() && saved::is_settled(seen.noted, now) {
            *recent = None;
        }
        false
    }
}

/// What a scan finds of a file that has the size and time of the one that the last scan read, or of a new file.
pub(crate) struct Compared {
    /// What the change checks compare the file with.
    pub(crate) recent: Option<Recent>,
    /// What the next scan compares the file with: the last bytes that could be read, as the faces are still theirs.
    pub(crate) known: Option<Recent>,
    /// The digest of the file's bytes, when they are others than the last scan read, or can be since that scan couldn't
    /// read them all.
    pub(crate) others: Option<u64>,
}

impl Compared {
    /// Compares what `read` gives of the file with `known`, which the last scan gave. `modified` and `start` are those
    /// of [`Recent::of`].
    pub(crate) fn with(known: Option<Recent>, modified: Option<SystemTime>, start: i128, read: impl Fn() -> Option<u64>) -> Self {
        let recent = Recent::of(modified, start, &read);
        let Some(last) = known else { return Self { recent, known: recent, others: None } };
        let now = recent.unwrap_or_else(|| Recent::now(&read));
        match now.holds {
            Some(_) => Self { recent, known: recent, others: now.holds.filter(|_| now.holds != last.holds) },
            // It can't be read for the moment. The change checks notice when it can be.
            None => Self { recent: Some(now), known: Some(last), others: None },
        }
    }
}

/// A folder a scan looked at, for a change check to compare.
#[derive(Clone, Debug)]
pub(crate) struct FolderStamp {
    pub(crate) dir: PathBuf,
    /// `None`: missing.
    modified: Option<SystemTime>,
    recent: Option<Recent>,
}

impl FolderStamp {
    /// The stamp of `dir` for a scan that began at `start`, made before the folder is listed.
    pub(crate) fn of(dir: &Path, start: i128, go_on: &dyn Fn() -> bool) -> Self {
        let modified = modified(dir);
        let recent = Recent::of(modified, start, || names(dir, go_on));
        Self { dir: dir.to_path_buf(), modified, recent }
    }

    /// [`FolderStamp::of`] for a caller that lists the folder itself afterward, and then calls [`FolderStamp::listed`]
    /// unless the folder can't be listed.
    pub(crate) fn before_listing(dir: &Path, start: i128) -> Self {
        let modified = modified(dir);
        Self { dir: dir.to_path_buf(), modified, recent: Recent::of(modified, start, || None) }
    }

    /// Whether the names in the folder count.
    pub(crate) fn is_recent(&self) -> bool {
        self.recent.is_some()
    }

    /// Takes the names of every entry in the folder; `None` when the listing was cut short, so that only the time counts.
    pub(crate) fn listed(&mut self, names: Option<Vec<OsString>>) {
        self.recent = self.recent.zip(names).map(|(recent, names)| Recent { holds: Some(digest_of(names)), ..recent });
    }

    /// The stamp of a folder that is not to be listed: its time alone.
    pub(crate) fn unlisted(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), modified: modified(dir), recent: None }
    }

    /// Whether the folder has another time, is missing now or was missing.
    pub(crate) fn has_other_time(&self) -> bool {
        modified(&self.dir) != self.modified
    }

    /// Whether a folder with the same time holds other names.
    pub(crate) fn has_other_names(&mut self, go_on: &dyn Fn() -> bool) -> bool {
        Recent::changed(&mut self.recent, || names(&self.dir, go_on))
    }
}

/// Whether one of `folders` changed. The times are compared first, which costs least.
pub(crate) fn have_changed(folders: &mut [FolderStamp], go_on: &dyn Fn() -> bool) -> bool {
    folders.iter().take_while(|_| go_on()).any(FolderStamp::has_other_time)
        || folders.iter_mut().take_while(|_| go_on()).any(|folder| folder.has_other_names(go_on))
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The digest of the names in `dir`, in any order; `None` when it can't be listed or `go_on` says to stop. All folders
/// with more names than [`MAX_NAMES`] have the same.
fn names(dir: &Path, go_on: &dyn Fn() -> bool) -> Option<u64> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if !go_on() {
            return None;
        }
        if names.len() == MAX_NAMES {
            return Some(saved::DIGEST_START);
        }
        names.push(entry.file_name());
    }
    Some(digest_of(names))
}

/// The digest of `names`, the same in any order.
fn digest_of(mut names: Vec<OsString>) -> u64 {
    names.sort_unstable();
    // No name has a slash in it.
    names.iter().fold(saved::DIGEST_START, |so_far, name| saved::digest(b"/", saved::digest(name.as_encoded_bytes(), so_far)))
}

/// The digest of the font file at `path`, of a suitcase font's resource fork; `None` when it can't be read, or is opened
/// outside `confinement`. It is read in parts, so a large file takes no more memory, and no further than `most` bytes or
/// [`MAX_CONTENTS`].
pub(crate) fn contents(path: &Path, confinement: Option<&Confinement>, most: u64) -> Option<u64> {
    #[cfg(test)]
    tests::COMPARED.set(tests::COMPARED.get() + 1);
    let suitcase = crate::suitcase::is_suitcase(path);
    let file = if suitcase { crate::suitcase::open_fork(path, confinement).ok()? } else { open_font(path, confinement).ok()? };
    let mut file = file.take(most.min(MAX_CONTENTS));
    let mut part = vec![0; PART];
    let mut so_far = saved::DIGEST_START;
    loop {
        match file.read(&mut part) {
            Ok(0) => return Some(so_far),
            Ok(n) => so_far = saved::digest(part.get(..n)?, so_far),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// [`contents`] of a file whose bytes were read already.
pub(crate) fn contents_of(bytes: &[u8]) -> u64 {
    let most = usize::try_from(MAX_CONTENTS).unwrap_or(usize::MAX);
    saved::digest(bytes.get(..most).unwrap_or(bytes), saved::DIGEST_START)
}
