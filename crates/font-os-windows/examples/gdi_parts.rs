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
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_PROPERTY_ID_FULL_NAME, DWRITE_FONT_PROPERTY_ID_WIN32_FAMILY_NAME, DWriteCreateFactory,
        IDWriteFactory3, IDWriteFontFile, IDWriteFontSet, IDWriteGdiInterop, IDWriteGdiInterop1, IDWriteLocalFontFileLoader,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateFontIndirectW, DEFAULT_CHARSET, DeleteObject, ENUMLOGFONTEXW, EnumFontFamiliesExW, GetFontData, GetTextMetricsW,
        HDC, HGDIOBJ, LOGFONTA, LOGFONTW, RASTER_FONTTYPE, SelectObject, TEXTMETRICW,
    };
    use windows::core::{BOOL, Interface};

    const MODES: [&str; 6] = ["none", "all", "grouped", "files", "set", "logfont"];

    /// A font as GDI lists it: its full name, and its metrics without the character set.
    type Looks = ([u16; 64], [i64; 18]);

    pub fn main() {
        if let Some(mode) = std::env::args().nth(1) {
            child(&mode);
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
