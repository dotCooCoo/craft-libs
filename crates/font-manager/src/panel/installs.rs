//! Which collection each installed face belongs to, so a catalogue family counts as installed only for its own
//! collection, and an install that would put a second family of the same name beside another is noticed first.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use craft_font_catalog::is_private_family;

use crate::index::{Family, FontFile};
use crate::installed::{InstalledFamily, by_style, same_family_name};
use crate::panel::jobs::{Kind, Running};
use crate::store::{RemoveRequest, StoreFamily};
use crate::{FaceInfo, Source};

/// A family of the font store, by its source's ID and its name in that source's index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StoreKey {
    pub source: String,
    pub family: String,
}

impl From<&StoreFamily> for StoreKey {
    fn from(family: &StoreFamily) -> Self {
        Self { source: family.source.clone(), family: family.family.clone() }
    }
}

/// What else on this machine has a catalogue family's name or one of its PostScript names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Clash {
    /// Fonts outside the font store (the system's or the user's own): the store can't replace them.
    Outside,
    /// Families of other sources in the font store, which a Replace removes.
    Store(Vec<StoreKey>),
}

/// The installed faces as the catalogue sees them.
#[derive(Default)]
pub(crate) struct Installs {
    /// Store faces by the family whose store folder holds them, by lower-case source and name.
    own: HashMap<(String, String), Vec<FaceInfo>>,
    /// The store's families and their folders.
    families: Vec<StoreFamily>,
    /// Faces outside the store, by lower-case family name.
    outside: HashMap<String, Vec<FaceInfo>>,
    /// Store faces in no recorded family's folder (a store that can't tell sources apart), by lower-case family name:
    /// they count toward every family of their name.
    unknown: HashMap<String, Vec<FaceInfo>>,
    /// The store's families by lower-case name: their names in the index and in the fonts.
    store_names: HashMap<String, Vec<StoreKey>>,
    /// The store families that have each PostScript name.
    postscript: HashMap<String, Vec<StoreKey>>,
    /// The PostScript names of the fonts outside the store.
    outside_postscript: HashSet<String>,
}

fn lower(source: &str, family: &str) -> (String, String) {
    (source.to_owned(), family.to_lowercase())
}

impl Installs {
    /// The faces of `installed`, each store face given to the family of `families` whose folder holds it. `installed`
    /// has one version of each face; `versions` has all versions of each face that has several
    /// ([`Catalog::version_groups`]), and each store family gets the first one in its folder.
    ///
    /// [`Catalog::version_groups`]: crate::Catalog::version_groups
    pub(crate) fn new(installed: &[InstalledFamily], versions: &[Vec<FaceInfo>], families: Vec<StoreFamily>) -> Installs {
        let mut me = Installs { families, ..Installs::default() };
        for family in &me.families {
            let key = StoreKey::from(family);
            me.store_names.entry(family.family.to_lowercase()).or_default().push(key);
        }
        for face in installed.iter().flat_map(|f| f.faces.iter()) {
            let name = face.family.to_lowercase();
            match me.owner(face) {
                Some(key) => me.add_own(key, face),
                // A store face of no recorded family belongs to no source, so its PostScript name isn't kept.
                None if face.source == Source::Store => me.unknown.entry(name).or_default().push(face.clone()),
                None => {
                    me.outside_postscript.extend(face.postscript_name.clone().filter(|ps| !ps.is_empty()));
                    me.outside.entry(name).or_default().push(face.clone());
                }
            }
        }
        let mut gained = Vec::new();
        for versions in versions {
            let mut holders = Vec::new();
            for face in versions.iter().filter(|face| !is_private_family(&face.family) && !face.is_hidden()) {
                let Some(key) = me.owner(face).filter(|key| !holders.contains(key)) else { continue };
                holders.push(key.clone());
                let own = me.own.get(&lower(&key.source, &key.family)).map(Vec::as_slice).unwrap_or_default();
                if !own.iter().any(|f| f.path == face.path && f.index == face.index && f.variations == face.variations) {
                    me.add_own(key.clone(), face);
                    gained.push(key);
                }
            }
        }
        for key in &gained {
            if let Some(own) = me.own.get_mut(&lower(&key.source, &key.family)) {
                own.sort_by(|a, b| a.family.to_lowercase().cmp(&b.family.to_lowercase()).then_with(|| by_style(a, b)));
            }
        }
        me
    }

    /// Records `face` as one in the store folder of the family `key`.
    fn add_own(&mut self, key: StoreKey, face: &FaceInfo) {
        let names = self.store_names.entry(face.family.to_lowercase()).or_default();
        if !names.contains(&key) {
            names.push(key.clone());
        }
        self.own.entry(lower(&key.source, &key.family)).or_default().push(face.clone());
        if let Some(ps) = face.postscript_name.as_ref().filter(|ps| !ps.is_empty()) {
            let holders = self.postscript.entry(ps.clone()).or_default();
            if !holders.contains(&key) {
                holders.push(key);
            }
        }
    }

    /// The store family whose folder holds `face`: the innermost one.
    pub(crate) fn owner(&self, face: &FaceInfo) -> Option<StoreKey> {
        if face.source != Source::Store {
            return None;
        }
        self.family_at(face.path.as_deref()?).map(StoreKey::from)
    }

    fn family_at(&self, path: &Path) -> Option<&StoreFamily> {
        self.families.iter().filter(|f| path.starts_with(&f.dir)).max_by_key(|f| f.dir.components().count())
    }

    /// The recorded family when all files belong to the same store folder.
    pub(crate) fn owner_of_files(&self, files: &[PathBuf]) -> Option<&StoreFamily> {
        let owner = self.family_at(files.first()?)?;
        files.iter().all(|file| self.family_at(file) == Some(owner)).then_some(owner)
    }

    /// Whether a non-removal job belongs to the store fonts shown on an Installed card.
    pub(crate) fn installed_job(&self, family: &InstalledFamily, job: &Running) -> bool {
        if family.source != Source::Store || job.kind == Kind::Preview {
            return false;
        }
        let mut owners = family.faces.iter().filter_map(|face| self.owner(face)).peekable();
        if owners.peek().is_some() { owners.any(|key| job.matches(&key.source, &key.family)) } else { same_family_name(&job.family, &family.name) }
    }

    /// The store's faces of `family` of `source`: those in its own folder, and those of its name in no family's.
    pub(crate) fn store_faces(&self, source: &str, family: &str) -> Vec<FaceInfo> {
        let own = self.own.get(&lower(source, family)).into_iter().flatten();
        own.chain(self.unknown.get(&family.to_lowercase()).into_iter().flatten()).cloned().collect()
    }

    /// The installed faces that count toward `family` of `source`: its store faces, and the fonts of its name outside
    /// the store.
    pub(crate) fn faces(&self, source: &str, family: &str) -> Vec<FaceInfo> {
        let mut faces = self.store_faces(source, family);
        faces.extend(self.outside.get(&family.to_lowercase()).into_iter().flatten().cloned());
        faces
    }

    /// Whether `family` of `source` is installed: in its own store folder, or outside the store.
    pub(crate) fn installed(&self, source: &str, family: &str) -> bool {
        self.own.contains_key(&lower(source, family))
            || self.unknown.contains_key(&family.to_lowercase())
            || self.outside.contains_key(&family.to_lowercase())
    }

    /// Whether the fonts of `family`'s name outside the store are all that counts it installed.
    pub(crate) fn outside_only(&self, source: &str, family: &str) -> bool {
        self.store_faces(source, family).is_empty() && self.outside.contains_key(&family.to_lowercase())
    }

    /// The families of other sources in the store with `family`'s name.
    pub(crate) fn others(&self, source: &str, family: &str) -> Vec<StoreKey> {
        let names = self.store_names.get(&family.to_lowercase()).into_iter().flatten();
        names.filter(|key| key.source != source).cloned().collect()
    }

    /// The PostScript names that installing `family`, or only its file at the index path `file`, adds to the store: those
    /// of the files that its folder lacks, and of a file there when the index gives it none of the names of its installed
    /// faces, as an update replaces that file. Of another file in `replaced` ([`Installer::replaced_files`]), those that
    /// neither its installed version nor an installed face of the family has.
    ///
    /// [`Installer::replaced_files`]: crate::store::Installer::replaced_files
    pub(crate) fn new_names<'a>(&self, family: &'a Family, file: Option<&str>, replaced: &[(String, Vec<String>)]) -> Vec<&'a String> {
        let own = self.own.get(&lower(&family.source, &family.family)).map(Vec::as_slice).unwrap_or_default();
        let here = |f: &FontFile| {
            let mut faces = own.iter().filter(|face| face.path.as_deref().and_then(Path::file_name).is_some_and(|name| name == f.file_name()));
            // The index can name instances that the catalog doesn't, so a face without a name leaves the file as it is.
            faces.any(|face| f.postscript.is_empty() || face.postscript_name.as_ref().is_none_or(|ps| f.postscript.contains(ps)))
        };
        let mut names: Vec<&String> = Vec::new();
        for f in family.files.iter().filter(|f| file.is_none_or(|path| f.path == path)) {
            if !here(f) {
                names.extend(&f.postscript);
            } else if let Some((_, had)) = replaced.iter().find(|(path, _)| *path == f.path) {
                let held = |ps: &String| had.contains(ps) || own.iter().any(|face| face.postscript_name.as_ref() == Some(ps));
                names.extend(f.postscript.iter().filter(|ps| !held(ps)));
            }
        }
        names
    }

    /// What installing `family` would put beside, when that adds the PostScript names `names` ([`Installs::new_names`]):
    /// fonts outside the store first, as nothing can replace them, then other sources' store families with its name or
    /// one of `names`. A family with store faces of its own has its name already, so only `names` count.
    pub(crate) fn clash(&self, family: &Family, names: &[&String]) -> Option<Clash> {
        let has_own = self.own.contains_key(&lower(&family.source, &family.family));
        let name_outside = !has_own && self.outside.contains_key(&family.family.to_lowercase());
        if name_outside || names.iter().any(|ps| self.outside_postscript.contains(*ps)) {
            return Some(Clash::Outside);
        }
        let mut others = if has_own { Vec::new() } else { self.others(&family.source, &family.family) };
        for key in names.iter().filter_map(|ps| self.postscript.get(*ps)).flatten() {
            if key.source != family.source && !others.contains(key) {
                others.push(key.clone());
            }
        }
        (!others.is_empty()).then_some(Clash::Store(others))
    }

    /// The removal of the store family `key`, whole: its folder and the files the catalog found in it.
    pub(crate) fn removal(&self, key: &StoreKey) -> Option<RemoveRequest> {
        let family = self.families.iter().find(|f| f.source == key.source && same_family_name(&f.family, &key.family))?;
        let mut files = vec![family.dir.clone()];
        files.extend(self.own.get(&lower(&key.source, &key.family)).into_iter().flatten().filter_map(|f| f.path.clone()));
        files.sort();
        files.dedup();
        let mut request = RemoveRequest::new(key.family.clone(), files, true);
        request.target = Some(family.clone());
        Some(request)
    }
}
