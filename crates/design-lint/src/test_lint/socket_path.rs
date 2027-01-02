//! `test/socket-path`: a test that binds a Unix socket at a path that can be too long for the address of a socket.

use std::collections::HashMap;

use proc_macro2::{TokenStream, TokenTree};
use syn::{Item, ItemUse};

use super::{SOCKET_PATH, built_path, finding};
use crate::harness::is_quoting;
use crate::report::Finding;
use crate::rules::flatten_use;

/// The types of `std::os::unix::net` that bind a path.
const TYPES: [&str; 2] = ["UnixListener", "UnixDatagram"];
/// The crate with types of these names for Windows, where the helpers of `craft_testkit` do not exist.
const WINDOWS: &str = "uds_windows";

/// Whether a source file can have a finding.
pub(super) fn applies(src: &str) -> bool {
    src.contains("bind") && TYPES.iter().any(|name| src.contains(name))
}

/// The findings of a file. `test`: the whole file is test code. `crate_root`: `crate::` names the items of this file.
pub(super) fn check(tree: &syn::File, test: bool, crate_root: bool) -> Vec<Finding> {
    let mut findings = Vec::new();
    built_path::read_test_items(tree, test, |modules, tokens| {
        if let Some((own, outer)) = Names::of_modules(modules, crate_root).split_last() {
            own.read(tokens, Around { outer, own: Some(own), crate_root }, &mut findings);
        }
    });
    findings
}

/// What a name stands for.
#[derive(Clone, Copy, PartialEq)]
enum Meaning {
    /// One of [`TYPES`] for Unix.
    Unix,
    /// One of [`TYPES`] for Windows.
    Windows,
    /// The crate [`WINDOWS`].
    WindowsCrate,
    /// Something else, for a name that another import gives to the crate [`WINDOWS`].
    Other,
}

/// The names that the imports in reach give the types and the crate for Windows.
#[derive(Clone, Default)]
struct Names(HashMap<String, Meaning>);

/// The names in the modules that a path can start at.
#[derive(Clone, Copy)]
struct Around<'n> {
    /// Those in the modules around the current module, the file's first.
    outer: &'n [Names],
    /// Those in the current module, without the imports of a block. `None` while the imports of the module are read.
    own: Option<&'n Names>,
    /// Whether `crate::` names the items of the file.
    crate_root: bool,
}

impl Names {
    /// The names in each of `modules`, each of which is in the one before it. `crate_root`: as for [`check`].
    fn of_modules(modules: &[&[Item]], crate_root: bool) -> Vec<Self> {
        let mut all: Vec<Self> = Vec::new();
        for items in modules {
            let mut names = Self::default();
            let uses = items.iter().filter_map(|item| if let Item::Use(item) = item { Some(item) } else { None });
            names.add(uses, Around { outer: &all, own: None, crate_root });
            all.push(names);
        }
        all
    }

    /// Adds the imports of one module or block, which hide the names so far. A type that the imports name for both systems,
    /// each under its own condition, counts as the one for Unix. A crate name must stand for the Windows crate in every
    /// import that gives it that name.
    fn add<'i>(&mut self, uses: impl Iterator<Item = &'i ItemUse>, around: Around<'_>) {
        let mut paths = Vec::new();
        for item in uses {
            flatten_use(&mut Vec::new(), &item.tree, &mut paths);
        }
        for (local, path) in &paths {
            if local.is_some() {
                continue;
            }
            let module = if around.crate_root && path.as_slice() == ["crate"] {
                Some(0)
            } else if path.iter().all(|segment| segment == "super") {
                around.outer.len().checked_sub(path.len())
            } else {
                None
            };
            let names = module.and_then(|at| around.outer.get(at));
            self.0.extend(names.into_iter().flat_map(|names| names.0.clone()));
        }
        for (local, path) in &paths {
            if let (Some(local), Some(Meaning::WindowsCrate)) = (local, self.meaning(path, around)) {
                self.0.insert(local.clone(), Meaning::WindowsCrate);
            }
        }
        for (local, path) in &paths {
            let Some(local) = local else { continue };
            let is_crate = |path: &[String]| self.meaning(path, around) == Some(Meaning::WindowsCrate);
            if is_crate(std::slice::from_ref(local)) && !is_crate(path) {
                self.0.insert(local.clone(), Meaning::Other);
            }
        }
        let mut types = Vec::new();
        for (local, path) in paths {
            let meaning = self.meaning(&path, around);
            match local {
                Some(_) if meaning == Some(Meaning::WindowsCrate) => {}
                Some(local) => types.extend(meaning.map(|meaning| (local, meaning))),
                None if meaning == Some(Meaning::WindowsCrate) => types.extend(TYPES.map(|name| (name.to_owned(), Meaning::Windows))),
                None if path.last().is_some_and(|module| module == "net") => types.extend(TYPES.map(|name| (name.to_owned(), Meaning::Unix))),
                None => {}
            }
        }
        types.sort_by_key(|(_, meaning)| *meaning == Meaning::Unix);
        self.0.extend(types);
    }

    /// What `path` stands for, `None` for anything else than a [`Meaning`]. In a file that is not the root of its crate, a
    /// path from `crate` counts by its last name.
    fn meaning(&self, path: &[String], around: Around<'_>) -> Option<Meaning> {
        let own = around.own.unwrap_or(self);
        let unknown = Self::default();
        // Only a path that starts at no known module can start at a crate that no import names.
        let (names, path, from_crates) = match path {
            [first, rest @ ..] if first == "crate" && around.crate_root => (around.outer.first().unwrap_or(own), rest, false),
            [first, ..] if first == "self" || first == "super" => {
                let path = path.strip_prefix(&["self".to_owned()]).unwrap_or(path);
                let supers = path.iter().take_while(|segment| *segment == "super").count();
                let module = around.outer.len().checked_sub(supers);
                let names = module.map_or(&unknown, |at| around.outer.get(at).unwrap_or(own));
                (names, path.get(supers..)?, module.is_none())
            }
            path => (self, path, true),
        };
        let of_name = |name: &String| names.0.get(name).copied().or((from_crates && name == WINDOWS).then_some(Meaning::WindowsCrate));
        let (name, parents) = path.split_last()?;
        let of_type = TYPES.contains(&name.as_str()).then_some(Meaning::Unix);
        match parents {
            [] => of_name(name).or(of_type),
            [parent] if of_name(parent) == Some(Meaning::WindowsCrate) => of_type.map(|_| Meaning::Windows),
            _ => of_type,
        }
    }

    /// Reports each `UnixListener::bind` in `tokens`, called or passed on.
    fn read(&self, tokens: TokenStream, around: Around<'_>, findings: &mut Vec<Finding>) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let uses = uses_of(&tokens);
        if !uses.is_empty() {
            let mut names = self.clone();
            names.add(uses.iter(), around);
            return names.report(&tokens, around, findings);
        }
        self.report(&tokens, around, findings);
    }

    /// Reports the binds in `tokens`, whose own imports are in `self`.
    fn report(&self, tokens: &[TokenTree], around: Around<'_>, findings: &mut Vec<Finding>) {
        for (at, token) in tokens.iter().enumerate() {
            let before = tokens.get(..at).unwrap_or_default();
            match token {
                TokenTree::Group(group) => {
                    let quoted = matches!(before, [.., TokenTree::Ident(name), mark] if is_mark(mark, '!') && is_quoting(name));
                    if !quoted {
                        self.read(group.stream(), around, findings);
                    }
                }
                TokenTree::Ident(method) if method == "bind" => {
                    let path = path_at_end(before);
                    let Some(name) = path.last() else { continue };
                    if self.meaning(&path, around) == Some(Meaning::Unix) {
                        findings.push(finding(
                            SOCKET_PATH,
                            method.span(),
                            format!(
                                "`{name}::bind` fails when the path is longer than 107 bytes on Linux or 103 on macOS, and a test cannot know how \
                                 long the temporary folder's path is; bind with `listen` or `datagram` of `craft_testkit::unix_socket`, and \
                                 connect through its `ShortFolder`"
                            ),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
}

/// The `use` items among `tokens`, without those in their groups.
fn uses_of(tokens: &[TokenTree]) -> Vec<ItemUse> {
    tokens
        .split_inclusive(|token| is_mark(token, ';'))
        .filter_map(|item| {
            let start = item.iter().rposition(|token| matches!(token, TokenTree::Ident(name) if name == "use"))?;
            syn::parse2(item.get(start..)?.iter().cloned().collect()).ok()
        })
        .collect()
}

/// The names at the end of `tokens` that each have `::` after them.
fn path_at_end(mut tokens: &[TokenTree]) -> Vec<String> {
    let mut path = Vec::new();
    while let [before @ .., TokenTree::Ident(name), first, second] = tokens {
        if !is_mark(first, ':') || !is_mark(second, ':') {
            break;
        }
        let segment = name.to_string();
        if !matches!(segment.as_str(), "self" | "super" | "crate" | "Self")
            && syn::parse2::<syn::Ident>(TokenTree::Ident(name.clone()).into()).is_err()
        {
            break;
        }
        path.push(segment);
        tokens = before;
    }
    path.reverse();
    path
}

fn is_mark(token: &TokenTree, mark: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == mark)
}
