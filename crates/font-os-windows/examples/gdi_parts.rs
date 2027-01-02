//! Measuring branch only: what each part of GDI's font list and of a font folder's scan costs, in one process and in four
//! at a time. Each row is a process of its own, because Windows keeps what a process has asked for.
#![allow(unsafe_code)]

fn main() {
    #[cfg(windows)]
    parts::main();
}

#[cfg(windows)]
mod parts {
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_PROPERTY_ID, DWRITE_FONT_PROPERTY_ID_FULL_NAME, DWRITE_FONT_PROPERTY_ID_STYLE,
        DWRITE_FONT_PROPERTY_ID_WEIGHT, DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME, DWriteCreateFactory, IDWriteFactory3, IDWriteFontFile,
        IDWriteFontSet, IDWriteGdiInterop, IDWriteGdiInterop1, IDWriteLocalFontFileLoader,
    };
    use windows::Win32::Graphics::Gdi::{
        AddFontResourceExW, CreateCompatibleDC, CreateFontIndirectW, DEFAULT_CHARSET, DeleteObject, ENUMLOGFONTEXW, EnumFontFamiliesExW,
        FONT_RESOURCE_CHARACTERISTICS, FR_PRIVATE, GetFontData, GetTextMetricsW, HDC, HGDIOBJ, LOGFONTA, LOGFONTW, RASTER_FONTTYPE,
        RemoveFontResourceExW, SelectObject, TEXTMETRICW,
    };
    use windows::core::{BOOL, HSTRING, Interface};

    const MODES: [&str; 1] = ["design"];

    /// A font as GDI lists it: its full name, and its metrics without the character set.
    type Looks = ([u16; 64], [i64; 18]);
    /// A family name as GDI gives it, a weight, and whether the style is italic.
    type Name = ([u16; 32], i32, bool);

    fn name_of(font: &LOGFONTW) -> Name {
        (padded(&font.lfFaceName), font.lfWeight, font.lfItalic != 0)
    }

    /// The name up to its NUL, in at most 31 units, as GDI keeps one.
    fn padded(name: &[u16]) -> [u16; 32] {
        let mut out = [0u16; 32];
        for (to, &from) in out.iter_mut().take(31).zip(name.iter().take_while(|&&c| c != 0)) {
            *to = from;
        }
        out
    }

    fn text(name: &[u16]) -> String {
        String::from_utf16_lossy(name).trim_end_matches('\0').to_owned()
    }

    fn font_set(factory: &IDWriteFactory3, check: bool) -> IDWriteFontSet {
        // SAFETY: DirectWrite calls checked for failure.
        unsafe {
            let mut collection = None;
            factory.GetSystemFontCollection(false, &mut collection, check).unwrap();
            collection.unwrap().GetFontSet().unwrap()
        }
    }

    /// A property of a font of the set, in each language it is given in.
    fn strings(set: &IDWriteFontSet, font: u32, id: DWRITE_FONT_PROPERTY_ID) -> Vec<Vec<u16>> {
        let (mut exists, mut values) = (BOOL(0), None);
        // SAFETY: the number is below the set's count, and each buffer has the size that DirectWrite gives.
        unsafe {
            set.GetPropertyValues3(font, id, &mut exists, &mut values).unwrap();
            let Some(values) = values else { return Vec::new() };
            (0..values.GetCount())
                .map(|v| {
                    let mut name = vec![0u16; values.GetStringLength(v).unwrap() as usize + 1];
                    values.GetString(v, &mut name).unwrap();
                    name.pop();
                    name
                })
                .collect()
        }
    }

    /// How many fonts of the set have each name, weight and style.
    fn set_names(set: &IDWriteFontSet) -> BTreeMap<Name, usize> {
        let mut out = BTreeMap::new();
        // SAFETY: a count of the set's fonts.
        let count = unsafe { set.GetFontCount() };
        for font in 0..count {
            let number = |id| strings(set, font, id).first().and_then(|v| String::from_utf16_lossy(v).parse::<f64>().ok());
            let weight = number(DWRITE_FONT_PROPERTY_ID_WEIGHT).unwrap_or(-1.0) as i32;
            let italic = number(DWRITE_FONT_PROPERTY_ID_STYLE).unwrap_or(0.0) != 0.0;
            let families: BTreeSet<[u16; 32]> = strings(set, font, DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME).iter().map(|f| padded(f)).collect();
            for family in families {
                *out.entry((family, weight, italic)).or_default() += 1;
            }
        }
        out
    }

    /// How many fonts GDI lists with each name, weight and style: the most entries for one character set.
    fn listed_names(faces: &[(LOGFONTW, Looks)]) -> BTreeMap<Name, usize> {
        let mut scripts: BTreeMap<(Name, u8), usize> = BTreeMap::new();
        for face in faces {
            *scripts.entry((name_of(&face.0), face.0.lfCharSet.0)).or_default() += 1;
        }
        let mut out: BTreeMap<Name, usize> = BTreeMap::new();
        for ((name, _), n) in scripts {
            let most = out.entry(name).or_default();
            *most = n.max(*most);
        }
        out
    }

    /// The test font, renamed to `family`, which has as many letters as "Ubuntu".
    fn renamed(dir: &std::path::Path, file: &str, family: &str) -> PathBuf {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../font-subset/tests/data/ubuntu/Ubuntu-Regular.ttf");
        let mut data = std::fs::read(source).unwrap();
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
        for (from, to) in [(utf16("Ubuntu"), utf16(family)), (b"Ubuntu".to_vec(), family.as_bytes().to_vec())] {
            assert_eq!(from.len(), to.len());
            let mut i = 0;
            while let Some(at) = data[i..].windows(from.len()).position(|w| w == from) {
                data[i + at..i + at + to.len()].copy_from_slice(&to);
                i += at + to.len();
            }
        }
        let path = dir.join(file);
        std::fs::write(&path, data).unwrap();
        path
    }

    /// What GDI and DirectWrite list for a name while fonts of that name are loaded at run time.
    fn same_name() {
        // SAFETY: DirectWrite calls checked for failure, and a context that lives as long as the process.
        let (factory, interop, dc) = unsafe {
            let factory: IDWriteFactory3 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
            let interop: IDWriteGdiInterop = factory.GetGdiInterop().unwrap();
            (factory, interop, CreateCompatibleDC(None))
        };
        let dir = std::env::temp_dir().join(format!("gdi-parts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let installed = PathBuf::from(std::env::var("WINDIR").unwrap()).join("Fonts").join("tahoma.ttf");
        let copy = dir.join("copy-of-tahoma");
        std::fs::copy(&installed, &copy).unwrap();
        let show = |what: &str, family: &str, file: &str| {
            let mut entries: Vec<(LOGFONTW, Looks)> = Vec::new();
            list(dc, padded(&family.encode_utf16().collect::<Vec<_>>()), add_face, &mut entries);
            println!("== {what}: GDI lists {} entries for {family}", entries.len());
            let counts = listed_names(&entries);
            for (name, count) in &counts {
                let group: Vec<_> = entries.iter().filter(|e| name_of(&e.0) == *name).collect();
                let scripts: BTreeSet<u8> = group.iter().map(|e| e.0.lfCharSet.0).collect();
                let looks: BTreeSet<&Looks> = group.iter().map(|e| &e.1).collect();
                let full: BTreeSet<String> = group.iter().map(|e| text(&e.1.0)).collect();
                let mut picked: BTreeMap<String, usize> = BTreeMap::new();
                for e in &group {
                    with_font(dc, &e.0, || {
                        let path = face_file(&interop, dc).map_or("none".into(), |p| p.to_string_lossy().into_owned());
                        *picked.entry(path).or_default() += 1;
                    });
                }
                println!(
                    "   weight {} italic {}: {} entries, {} scripts, {count} for one script, {} looks, full names {full:?}, files {picked:?}",
                    name.1,
                    name.2,
                    group.len(),
                    scripts.len(),
                    looks.len()
                );
            }
            look(&factory, &[false, true, false, true], family, file);
            for first in ["false", "true"] {
                let out = Command::new(std::env::current_exe().unwrap()).args(["look", family, file, first]).output().unwrap();
                print!("   a new process:\n{}", String::from_utf8_lossy(&out.stdout));
            }
        };
        show("nothing loaded", "Tahoma", "tahoma.ttf");
        let mine = renamed(&dir, "renamed-tahoma", "Tahoma");
        let fresh = renamed(&dir, "renamed-qwerty", "Qwerty");
        for (what, family, path, flags) in [
            ("another font of that name, for this process", "Tahoma", &mine, FR_PRIVATE),
            ("a copy of the same font, for this process", "Tahoma", &copy, FR_PRIVATE),
            ("another font of that name, for the session", "Tahoma", &mine, FONT_RESOURCE_CHARACTERISTICS(0)),
            ("a copy of the same font, for the session", "Tahoma", &copy, FONT_RESOURCE_CHARACTERISTICS(0)),
            ("a font of a new name, for this process", "Qwerty", &fresh, FR_PRIVATE),
            ("a font of a new name, for the session", "Qwerty", &fresh, FONT_RESOURCE_CHARACTERISTICS(0)),
        ] {
            let wide = HSTRING::from(path.as_os_str());
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            // SAFETY: a NUL-terminated path that outlives the call.
            let loaded = unsafe { AddFontResourceExW(&wide, flags, None) };
            show(&format!("{what} ({loaded} loaded)"), family, &file);
            if flags != FR_PRIVATE {
                std::thread::sleep(std::time::Duration::from_secs(3));
                show(&format!("{what}, three seconds later"), family, &file);
            }
            // SAFETY: the path that the font was loaded from.
            let gone = unsafe { RemoveFontResourceExW(&wide, flags.0, None) };
            println!("   unloaded: {}", gone.as_bool());
        }
        show("all unloaded", "Tahoma", "tahoma.ttf");
    }

    /// What DirectWrite's set has for a family and a file, asked once for each of `checks`, and how long each answer took.
    fn look(factory: &IDWriteFactory3, checks: &[bool], family: &str, file: &str) {
        for &check in checks {
            let start = Instant::now();
            let set = font_set(factory, check);
            // SAFETY: a count of the set's fonts.
            let count = unsafe { set.GetFontCount() };
            let took = start.elapsed().as_secs_f64() * 1000.0;
            let names = set_names(&set);
            let with: BTreeMap<(i32, bool), usize> =
                names.iter().filter(|(n, _)| text(&n.0) == family).map(|(n, count)| ((n.1, n.2), *count)).collect();
            let at: BTreeSet<String> = (0..count)
                // SAFETY: the number is below the set's count.
                .filter_map(|i| path_of(&unsafe { set.GetFontFaceReference(i).ok()?.GetFontFile().ok()? }))
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|p| p.to_lowercase().ends_with(&file.to_lowercase()))
                .collect();
            println!("   DirectWrite, check {check} ({took:.1} ms): {count} fonts, {with:?} for {family}, {file} at {at:?}");
        }
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some(mode) = args.first() {
            match mode.as_str() {
                "same-name" => same_name(),
                "look" => {
                    // SAFETY: a DirectWrite call checked for failure.
                    let factory: IDWriteFactory3 = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap() };
                    let first = args[3] == "true";
                    look(&factory, &[first, !first, first], &args[1], &args[2]);
                }
                _ => child(mode),
            }
            return;
        }
        println!("processors: {}", std::env::var("NUMBER_OF_PROCESSORS").unwrap_or_default());
        for at_once in [1usize, 4] {
            for mode in MODES {
                let mut all: BTreeMap<usize, (String, Vec<f64>)> = BTreeMap::new();
                for _ in 0..5 {
                    let children: Vec<_> = (0..at_once)
                        .map(|_| Command::new(std::env::current_exe().unwrap()).arg(mode).stdout(Stdio::piped()).spawn().unwrap())
                        .collect();
                    for child in children {
                        let out = child.wait_with_output().unwrap();
                        assert!(out.status.success(), "{mode}: {}", out.status);
                        for (i, line) in String::from_utf8_lossy(&out.stdout).lines().enumerate() {
                            let (name, ms) = line.rsplit_once('|').unwrap();
                            all.entry(i).or_insert_with(|| (name.to_owned(), Vec::new())).1.push(ms.trim().parse().unwrap());
                        }
                    }
                }
                let rows: Vec<String> = all
                    .into_values()
                    .map(|(name, mut ms)| {
                        ms.sort_by(f64::total_cmp);
                        format!("{name} {:.1}", ms[ms.len() / 2])
                    })
                    .collect();
                println!("{at_once} at once | {mode:>9} | {}", rows.join(" | "));
            }
        }
        // Last, because it loads fonts for the session.
        let out = Command::new(std::env::current_exe().unwrap()).arg("same-name").output().unwrap();
        println!("SAME NAME {}\n{}\n{}", out.status, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }

    fn child(mode: &str) {
        let mut rows: Vec<(String, f64)> = Vec::new();
        let mut last = Instant::now();
        let mut lap = |name: String| {
            rows.push((name, last.elapsed().as_secs_f64() * 1000.0));
            last = Instant::now();
        };
        if matches!(mode, "canonical" | "metadata" | "folder") {
            files(mode, &mut lap);
        } else {
            fonts(mode, &mut lap);
        }
        for (name, ms) in rows {
            println!("{name}|{ms:.3}");
        }
    }

    fn files(mode: &str, lap: &mut dyn FnMut(String)) {
        let dir = PathBuf::from(std::env::var("WINDIR").unwrap()).join("Fonts");
        let paths: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        lap(format!("names in the folder ({})", paths.len()));
        match mode {
            "canonical" => {
                let n = paths.iter().filter(|p| std::fs::canonicalize(p).is_ok()).count();
                lap(format!("canonicalize ({n})"));
            }
            "metadata" => {
                let n = paths.iter().filter(|p| std::fs::metadata(p).is_ok()).count();
                lap(format!("metadata ({n})"));
            }
            _ => {
                let bytes: u64 = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
                lap(format!("sizes and times from the folder ({} MB)", bytes >> 20));
            }
        }
    }

    fn fonts(mode: &str, lap: &mut dyn FnMut(String)) {
        // SAFETY: DirectWrite calls checked for failure.
        let (factory, interop) = unsafe {
            let factory: IDWriteFactory3 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
            let interop: IDWriteGdiInterop = factory.GetGdiInterop().unwrap();
            (factory, interop)
        };
        lap("factory".into());
        // SAFETY: a device context that lives as long as the process.
        let dc = unsafe { CreateCompatibleDC(None) };
        lap("context".into());
        let mut families = BTreeSet::new();
        list(dc, [0; 32], add_family, &mut families);
        lap(format!("families ({})", families.len()));
        let mut faces: Vec<(LOGFONTW, Looks)> = Vec::new();
        for family in &families {
            list(dc, *family, add_face, &mut faces);
        }
        let listed = faces.len();
        lap(format!("faces ({listed} listed)"));
        if mode == "design" {
            let names = set_names(&font_set(&factory, false));
            lap(format!("names of DirectWrite's set ({})", names.len()));
            let more: BTreeMap<Name, (usize, usize)> = listed_names(&faces)
                .into_iter()
                .map(|(name, n)| (name, (n, names.get(&name).copied().unwrap_or(0))))
                .filter(|(_, (gdi, set))| gdi > set)
                .collect();
            let mut ask: Vec<LOGFONTW> = faces.iter().map(|f| f.0).filter(|f| more.contains_key(&name_of(f))).collect();
            ask.sort_by_key(|f| (f.lfFaceName, f.lfWeight, f.lfItalic, f.lfCharSet.0));
            ask.dedup_by_key(|f| (f.lfFaceName, f.lfWeight, f.lfItalic, f.lfCharSet.0));
            let shown: Vec<String> = more.iter().map(|(n, (gdi, set))| format!("{} {} {}: {gdi} against {set}", text(&n.0), n.1, n.2)).collect();
            lap(format!("compare, {} names to ask for {shown:?}", more.len()));
            let mut found = BTreeSet::new();
            for f in &ask {
                with_font(dc, f, || {
                    drop(head(dc));
                    found.extend(face_file(&interop, dc));
                });
            }
            lap(format!("first look, {} asked for ({} files)", ask.len(), found.len()));
            ask.iter().for_each(|f| with_font(dc, f, || drop(head(dc))));
            lap("next look".into());
            return;
        }
        let key = |f: &(LOGFONTW, Looks)| (f.0.lfFaceName, f.0.lfWeight, f.0.lfItalic, f.0.lfCharSet.0);
        let one_look = |a: &(LOGFONTW, Looks), b: &(LOGFONTW, Looks)| key(a).0 == key(b).0 && key(a).1 == key(b).1 && key(a).2 == key(b).2;
        faces.sort_by_key(key);
        let chunks: Vec<&[(LOGFONTW, Looks)]> = faces.chunk_by(one_look).collect();
        let several: Vec<String> = chunks
            .iter()
            .filter(|c| c.iter().any(|f| f.1 != c[0].1))
            .map(|c| format!("{} {} {}", String::from_utf16_lossy(&c[0].0.lfFaceName).trim_end_matches('\0'), c[0].0.lfWeight, c[0].0.lfItalic))
            .collect();
        let mut asked: Vec<LOGFONTW> = Vec::new();
        for chunk in &chunks {
            if chunk.iter().all(|f| f.1 == chunk[0].1) {
                asked.push(chunk[0].0);
            } else {
                let mut all: Vec<LOGFONTW> = chunk.iter().map(|f| f.0).collect();
                all.dedup_by_key(|f| f.lfCharSet.0);
                asked.extend(all);
            }
        }
        lap(format!("group them ({} names with weight and style, {} to ask for, several looks: {several:?})", chunks.len(), asked.len()));
        let mut faces: Vec<LOGFONTW> = faces.iter().map(|f| f.0).collect();
        faces.dedup_by_key(|f| (f.lfFaceName, f.lfWeight, f.lfItalic, f.lfCharSet.0));
        match mode {
            "none" => {}
            "all" | "grouped" => {
                let ask = if mode == "all" { &faces } else { &asked };
                let mut found = BTreeSet::new();
                for f in ask {
                    with_font(dc, f, || {
                        drop(head(dc));
                        found.extend(face_file(&interop, dc));
                    });
                }
                lap(format!("first look, {} asked for ({} files)", ask.len(), found.len()));
                ask.iter().for_each(|f| with_font(dc, f, || drop(head(dc))));
                lap("next look".into());
            }
            "font" => {
                faces.iter().for_each(|f| with_font(dc, f, || ()));
                lap("make and select".into());
            }
            "metrics" => {
                // SAFETY: the metrics are written to a local value.
                faces.iter().for_each(|f| with_font(dc, f, || drop(unsafe { GetTextMetricsW(dc, &mut TEXTMETRICW::default()) })));
                lap("and metrics".into());
            }
            "head" => {
                faces.iter().for_each(|f| with_font(dc, f, || drop(head(dc))));
                lap("and head".into());
            }
            "face" => {
                // SAFETY: DirectWrite reads the font selected into the context.
                faces.iter().for_each(|f| with_font(dc, f, || drop(unsafe { interop.CreateFontFaceFromHdc(dc) })));
                lap("and a face".into());
            }
            "files" => {
                let mut found = BTreeSet::new();
                faces.iter().for_each(|f| with_font(dc, f, || found.extend(face_file(&interop, dc))));
                lap(format!("and its files ({})", found.len()));
            }
            "set" | "names" | "logfont" => set(mode, &factory, &interop, &faces, lap),
            other => panic!("{other}"),
        }
    }

    fn set(mode: &str, factory: &IDWriteFactory3, interop: &IDWriteGdiInterop, faces: &[LOGFONTW], lap: &mut dyn FnMut(String)) {
        // SAFETY: DirectWrite calls checked for failure.
        let set: IDWriteFontSet = unsafe {
            let mut collection = None;
            factory.GetSystemFontCollection(false, &mut collection, false).unwrap();
            collection.unwrap().GetFontSet().unwrap()
        };
        // SAFETY: a count of the set's fonts.
        let count = unsafe { set.GetFontCount() };
        lap(format!("the set ({count})"));
        match mode {
            "set" => {
                let found: BTreeSet<PathBuf> = (0..count)
                    // SAFETY: the number is below the set's count.
                    .filter_map(|i| path_of(&unsafe { set.GetFontFaceReference(i).ok()?.GetFontFile().ok()? }))
                    .collect();
                lap(format!("its files ({})", found.len()));
            }
            "names" => {
                for id in [DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME, DWRITE_FONT_PROPERTY_ID_FULL_NAME] {
                    let mut names = BTreeSet::new();
                    for i in 0..count {
                        let (mut exists, mut values) = (BOOL(0), None);
                        // SAFETY: the number is below the set's count, and each buffer has the size that DirectWrite gives.
                        unsafe {
                            set.GetPropertyValues3(i, id, &mut exists, &mut values).unwrap();
                            let Some(values) = values else { continue };
                            for v in 0..values.GetCount() {
                                let mut name = vec![0u16; values.GetStringLength(v).unwrap() as usize + 1];
                                values.GetString(v, &mut name).unwrap();
                                names.insert(name);
                            }
                        }
                    }
                    lap(format!("names of kind {} ({})", id.0, names.len()));
                }
            }
            _ => {
                let interop: IDWriteGdiInterop1 = interop.cast().unwrap();
                let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
                for f in faces {
                    // SAFETY: the call reads a LOGFONTW, whatever the metadata of the crate says.
                    let n = unsafe {
                        interop.GetMatchingFontsByLOGFONT(std::ptr::from_ref(f).cast::<LOGFONTA>(), &set).map_or(u32::MAX, |s| s.GetFontCount())
                    };
                    *counts.entry(n).or_default() += 1;
                }
                lap(format!("matches by LOGFONT {counts:?}"));
            }
        }
    }

    fn list<T>(dc: HDC, family: [u16; 32], add: unsafe extern "system" fn(*const LOGFONTW, *const TEXTMETRICW, u32, LPARAM) -> i32, out: &mut T) {
        let query = LOGFONTW { lfCharSet: DEFAULT_CHARSET, lfFaceName: family, ..Default::default() };
        // SAFETY: `add` casts the LPARAM back to the `T` it is, which outlives the call.
        unsafe { EnumFontFamiliesExW(dc, &query, Some(add), LPARAM(std::ptr::from_mut(out) as isize), 0) };
    }

    unsafe extern "system" fn add_family(font: *const LOGFONTW, _: *const TEXTMETRICW, kind: u32, out: LPARAM) -> i32 {
        // SAFETY: GDI passes a valid font, and `out` is the set that `list` was given.
        let (font, out) = unsafe { (&*font, &mut *(out.0 as *mut BTreeSet<[u16; 32]>)) };
        if kind & RASTER_FONTTYPE == 0 && font.lfFaceName[0] != 0 && font.lfFaceName[0] != u16::from(b'@') {
            out.insert(font.lfFaceName);
        }
        1
    }

    unsafe extern "system" fn add_face(font: *const LOGFONTW, metrics: *const TEXTMETRICW, kind: u32, out: LPARAM) -> i32 {
        // SAFETY: GDI passes an ENUMLOGFONTEXW, whose first member is the LOGFONTW, and metrics that start as a TEXTMETRICW
        // does, and `out` is the list that `list` was given.
        let (font, m, out) = unsafe { (&*font.cast::<ENUMLOGFONTEXW>(), &*metrics, &mut *(out.0 as *mut Vec<(LOGFONTW, Looks)>)) };
        if kind & RASTER_FONTTYPE == 0 {
            // What follows the end of the name is not set.
            let mut name = font.elfFullName;
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            name[end..].fill(0);
            let looks = [
                i64::from(m.tmHeight),
                i64::from(m.tmAscent),
                i64::from(m.tmDescent),
                i64::from(m.tmInternalLeading),
                i64::from(m.tmExternalLeading),
                i64::from(m.tmAveCharWidth),
                i64::from(m.tmMaxCharWidth),
                i64::from(m.tmWeight),
                i64::from(m.tmOverhang),
                i64::from(m.tmDigitizedAspectX),
                i64::from(m.tmDigitizedAspectY),
                i64::from(m.tmFirstChar),
                i64::from(m.tmLastChar),
                i64::from(m.tmDefaultChar),
                i64::from(m.tmBreakChar),
                i64::from(m.tmItalic),
                i64::from(m.tmPitchAndFamily.0),
                i64::from(kind),
            ];
            out.push((font.elfLogFont, (name, looks)));
        }
        1
    }

    fn with_font(dc: HDC, font: &LOGFONTW, f: impl FnOnce()) {
        // SAFETY: the font is selected only while `f` runs, then the first font goes back and this one is deleted.
        unsafe {
            let made = CreateFontIndirectW(font);
            let first = SelectObject(dc, HGDIOBJ::from(made));
            f();
            SelectObject(dc, first);
            let _ = DeleteObject(HGDIOBJ::from(made));
        }
    }

    fn head(dc: HDC) -> Vec<u8> {
        let table = u32::from_le_bytes(*b"head");
        // SAFETY: the buffer has the size that GDI gives.
        unsafe {
            let len = GetFontData(dc, table, 0, None, 0);
            if len == 0 || len > 256 {
                return Vec::new();
            }
            let mut head = vec![0u8; len as usize];
            GetFontData(dc, table, 0, Some(head.as_mut_ptr().cast()), len);
            head
        }
    }

    fn face_file(interop: &IDWriteGdiInterop, dc: HDC) -> Option<PathBuf> {
        // SAFETY: DirectWrite reads the font selected into the context, and the array holds one file.
        unsafe {
            let face = interop.CreateFontFaceFromHdc(dc).ok()?;
            let (mut count, mut files) = (1, [None]);
            face.GetFiles(&mut count, Some(files.as_mut_ptr())).ok()?;
            path_of(files[0].as_ref()?)
        }
    }

    fn path_of(file: &IDWriteFontFile) -> Option<PathBuf> {
        // SAFETY: the key belongs to `file`, and the buffer has the size that DirectWrite gives.
        unsafe {
            let loader: IDWriteLocalFontFileLoader = file.GetLoader().ok()?.cast().ok()?;
            let (mut key, mut size) = (std::ptr::null_mut(), 0u32);
            file.GetReferenceKey(&mut key, &mut size).ok()?;
            let len = loader.GetFilePathLengthFromKey(key, size).ok()?;
            let mut path = vec![0u16; len as usize + 1];
            loader.GetFilePathFromKey(key, size, &mut path).ok()?;
            path.pop();
            Some(PathBuf::from(std::ffi::OsString::from_wide(&path)))
        }
    }
}
