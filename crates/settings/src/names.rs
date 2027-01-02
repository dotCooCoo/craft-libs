//! The name rules shared by presets and profiles: a name becomes a file name on every platform.

use std::collections::HashSet;

/// The longest name, in characters.
pub const MAX_NAME_CHARS: usize = 100;

/// Why a name can't be used. Each store maps it to its own `BadName`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameFault {
    /// The name is empty after trimming.
    Empty,
    /// The name is longer than [`MAX_NAME_CHARS`](crate::presets::MAX_NAME_CHARS).
    TooLong,
    /// A control character, a path separator or a character Windows reserves.
    ReservedCharacter,
    /// A leading or trailing dot.
    Dot,
    /// A Windows device name (`CON`, `COM1`, ...).
    DeviceName,
}

impl std::fmt::Display for NameFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "the name is empty",
            Self::TooLong => "the name is too long",
            Self::ReservedCharacter => "the name has a character that can't be used in a file name",
            Self::Dot => "the name starts or ends with a dot",
            Self::DeviceName => "the name is reserved by Windows",
        })
    }
}

/// `base`, or the first of `base 2`, `base 3`, … when `taken` has it ignoring case. `base` is a name that
/// [`checked_name`] returned. It is cut where the number would make the name longer than [`MAX_NAME_CHARS`], so the
/// result is a name that [`checked_name`] takes too.
pub(crate) fn free_name(base: &str, taken: &[String]) -> String {
    let taken: HashSet<String> = taken.iter().map(|name| name.to_lowercase()).collect();
    let mut name = base.to_owned();
    let mut number = 2u64;
    while taken.contains(&name.to_lowercase()) {
        let suffix = format!(" {number}");
        let room = MAX_NAME_CHARS.saturating_sub(suffix.len());
        let cut = base.char_indices().nth(room).map_or(base, |(end, _)| &base[..end]);
        name = format!("{}{suffix}", cut.trim_end_matches(|c: char| c == '.' || c.is_whitespace()));
        number += 1;
    }
    name
}

/// Writes `bytes` to a new file in `dir`, named by [`free_name`] and `extension`, and returns the name. What already has
/// that file name in `dir` stays, also when `taken` does not list it or the file system takes another spelling for the
/// same name; the next number is used then.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn write_new_file(dir: &std::path::Path, extension: &str, base: &str, mut taken: Vec<String>, bytes: &[u8]) -> std::io::Result<String> {
    std::fs::create_dir_all(dir)?;
    loop {
        let name = free_name(base, &taken);
        let path = dir.join(format!("{name}.{extension}"));
        match craft_atomic::WriteOptions::default().write_new_no_follow(&path, bytes) {
            Err(e) if craft_atomic::written_but_not_flushed(&e) => return Ok(name),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && std::fs::symlink_metadata(&path).is_ok() => taken.push(name),
            written => return written.map(|()| name),
        }
    }
}

/// `name` trimmed, or the reason it can't be a file name on every platform.
pub fn checked_name(name: &str) -> Result<String, NameFault> {
    let name = name.trim();
    let reserved = |c: char| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
    let stem = name.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let windows_device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit()));
    if name.is_empty() {
        Err(NameFault::Empty)
    } else if name.chars().count() > MAX_NAME_CHARS {
        Err(NameFault::TooLong)
    } else if name.contains(reserved) {
        Err(NameFault::ReservedCharacter)
    } else if name.ends_with('.') || name.starts_with('.') {
        Err(NameFault::Dot)
    } else if windows_device {
        Err(NameFault::DeviceName)
    } else {
        Ok(name.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_name_gets_the_next_number_within_the_length_limit() {
        let letters = |letter: &str, count: usize| letter.repeat(count);
        let to_nine = |base: &str, cut: &str| std::iter::once(base.to_owned()).chain((2..10).map(|n| format!("{cut} {n}"))).collect::<Vec<_>>();
        let dotted = format!("{} .bb", letters("a", 96));
        let cases = [
            ("Curve".to_owned(), vec!["Other".to_owned()], "Curve".to_owned()),
            ("Curve".to_owned(), vec!["CURVE".to_owned(), "curve 2".to_owned()], "Curve 3".to_owned()),
            (letters("a", 98), vec![letters("A", 98)], format!("{} 2", letters("a", 98))),
            (letters("a", 99), vec![letters("a", 99)], format!("{} 2", letters("a", 98))),
            (letters("a", 100), vec![letters("a", 100)], format!("{} 2", letters("a", 98))),
            (letters("é", 100), vec![letters("É", 100)], format!("{} 2", letters("é", 98))),
            (letters("a", 100), to_nine(&letters("a", 100), &letters("a", 98)), format!("{} 10", letters("a", 97))),
            (dotted.clone(), vec![dotted], format!("{} 2", letters("a", 96))),
        ];
        for (base, taken, expected) in cases {
            let name = free_name(&base, &taken);
            assert_eq!(name, expected, "{base}");
            assert_eq!(checked_name(&name).as_ref(), Ok(&name), "{base}");
        }
    }
}
