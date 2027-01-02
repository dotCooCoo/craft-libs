//! The contract API page (`docs/contract-api.md`) has an entry for each item that its generator lists, and no other.
//! The trial of the committed page compares the public paths of the items. It does not compare signatures, members or
//! summaries.

use craft_testkit::temp::TempDir;
use craft_ui::testing::trial;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

/// The most bytes read from the generator's output, several times the size of the page.
const MAX_OUTPUT: usize = 16 << 20;

/// The folder of this package in the checkout that the trials run in.
fn package() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .filter(|folder| !folder.is_empty())
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
}

/// What the contract-api program does with `arguments` in the workspace that holds the folder `package`.
fn contract_api(package: &Path, arguments: &[&str]) -> Output {
    let program = craft_testkit::bin_path!("contract-api");
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    let environment = [(OsString::from("CARGO_MANIFEST_DIR"), package.as_os_str().to_owned())];
    craft_testkit::bin::run(&program, &arguments, &environment, MAX_OUTPUT).expect("the contract-api program runs")
}

/// A workspace with one item in each source root and in each module below `craft_behavior`, one of which names its source
/// with a `path` attribute, and a page that lists none of the items.
struct Workspace(TempDir);

impl Workspace {
    fn new() -> Self {
        let workspace = Self(TempDir::new("contract-api").expect("a test folder"));
        fs::create_dir_all(workspace.package()).expect("the package folder");
        workspace.write("crates/behavior/src/lib.rs", b"/// One.\npub struct One;\npub mod more;\n");
        workspace.write("crates/behavior/src/more.rs", b"/// Two.\npub fn two() {}\n#[path = \"placed/here.rs\"]\npub mod elsewhere;\n");
        workspace.write("crates/behavior/src/placed/here.rs", b"/// Five.\npub struct Five;\npub mod below;\n");
        workspace.write("crates/behavior/src/placed/below.rs", b"/// Six.\npub struct Six;\n");
        workspace.write("crates/ui-contract/src/lib.rs", b"pub mod contract {\n/// Three.\npub struct Three;\n}\n");
        workspace.write("crates/ui-widgets/src/layout_components/mod.rs", b"/// Four.\npub struct Four;\n");
        workspace.write(PAGE, STALE);
        workspace
    }

    fn package(&self) -> PathBuf {
        self.0.path().join("crates/ui-gallery")
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.0.path().join(name);
        fs::create_dir_all(path.parent().expect("a folder")).expect("the file's folder");
        fs::write(path, bytes).expect("the file is written");
    }

    fn page(&self) -> Vec<u8> {
        fs::read(self.0.path().join(PAGE)).expect("the page is there")
    }
}

const PAGE: &str = "docs/contract-api.md";
const STALE: &[u8] = b"# An old page\n";

/// The public path of each item that `page` has an entry for. The lines of an item's members are indented, and are no
/// entries of their own.
fn item_paths(page: &str) -> BTreeSet<&str> {
    page.lines().filter_map(|line| line.strip_prefix("- `")?.split_once("`: ")).map(|(path, _)| path).collect()
}

/// The items of `generated` that `committed` has no entry for, and the entries of `committed` that `generated` lacks.
fn differences<'a>(committed: &'a str, generated: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
    let (committed, generated) = (item_paths(committed), item_paths(generated));
    (generated.difference(&committed).copied().collect(), committed.difference(&generated).copied().collect())
}

#[trial]
fn the_committed_contract_api_page_lists_the_public_items() {
    let output = contract_api(&package(), &["--print"]);
    assert!(output.status.success(), "contract-api --print: {}", String::from_utf8_lossy(&output.stderr));
    let generated = String::from_utf8(output.stdout).expect("the page is UTF-8");
    // One item of each listed source root, so a root that is not read does not pass as an empty list.
    let items = item_paths(&generated);
    for item in ["craft_behavior::Arrows", "craft_ui::contract::LinkLabelLook", "craft_ui::layout_components::LayoutStyle"] {
        assert!(items.contains(item), "the generator lists {item}");
    }

    let committed = fs::read_to_string(package().join("../..").join(PAGE)).expect("docs/contract-api.md is there");
    let (missing, gone) = differences(&committed, &generated);
    assert!(
        missing.is_empty() && gone.is_empty(),
        "docs/contract-api.md is stale; run `cargo run -p craft-ui-gallery --bin contract-api`\n\
         public items without an entry: {missing:#?}\nentries of items that are gone: {gone:#?}"
    );
}

#[trial]
fn only_a_missing_or_an_extra_item_makes_the_page_stale() {
    let page = "# Contract API\n\n## `a`\n\n- `a::One`: `pub struct One`. First.\n  - `pub fn new() -> Self`. Makes one.\n- `a::two!`: `macro_rules! two`.\n";
    let none: (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    let cases = [
        ("the same page", page.to_owned(), none.clone()),
        ("other line endings", page.replace('\n', "\r\n"), none.clone()),
        ("another summary", page.replace("First.", "Other words."), none.clone()),
        ("another signature", page.replace("pub struct One", "pub struct One { pub x: f32 }"), none.clone()),
        ("another member", page.replace("fn new()", "fn with(x: f32)"), none),
        ("an item without an entry", page.replace("- `a::two!`: `macro_rules! two`.\n", ""), (vec!["a::two!"], Vec::new())),
        ("an entry of an item that is gone", format!("{page}- `a::Zero`: re-export of `b::Zero`.\n"), (Vec::new(), vec!["a::Zero"])),
        ("a renamed item", page.replace("a::One", "a::Uno"), (vec!["a::One"], vec!["a::Uno"])),
        ("an empty page", String::new(), (vec!["a::One", "a::two!"], Vec::new())),
    ];
    for (case, committed, expected) in &cases {
        assert_eq!(&differences(committed, page), expected, "{case}");
    }
}

#[trial]
fn the_contract_api_program_refuses_an_unknown_argument() {
    let workspace = Workspace::new();
    let output = contract_api(&workspace.package(), &["--prnt"]);
    assert!(!output.status.success(), "the program fails");
    assert!(output.stdout.is_empty(), "no page is printed");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--prnt"), "the message names the argument");
    assert_eq!(workspace.page(), STALE, "the page is left alone");
}

#[trial]
fn only_the_run_without_an_argument_writes_the_page() {
    let workspace = Workspace::new();
    let printed = contract_api(&workspace.package(), &["--print"]);
    assert!(printed.status.success(), "contract-api --print: {}", String::from_utf8_lossy(&printed.stderr));
    assert_eq!(workspace.page(), STALE, "--print leaves the page alone");
    let text = String::from_utf8(printed.stdout.clone()).expect("the page is UTF-8");
    let items = [
        "craft_behavior::One",
        "craft_behavior::more::two",
        "craft_behavior::more::elsewhere::Five",
        "craft_behavior::more::elsewhere::below::Six",
        "craft_ui::contract::Three",
        "craft_ui::layout_components::Four",
    ];
    assert_eq!(item_paths(&text), BTreeSet::from(items));

    let written = contract_api(&workspace.package(), &[]);
    assert!(written.status.success(), "contract-api: {}", String::from_utf8_lossy(&written.stderr));
    assert!(written.stdout.is_empty(), "nothing is printed");
    assert!(workspace.page() == printed.stdout, "the written page is the printed page");
}

/// The source of a crate root with a module for each way that an impl names a type of another module, and with the word
/// "hidden" in comments, in an alias and in the marker that leaves an item out.
const SPREAD: &[u8] = br#"
mod base {
    /// The hidden corner.
    pub struct Corner;
    impl Corner {
        /// Shows a hidden corner.
        pub fn show() {}
        #[doc(hidden)]
        pub fn left_out() {}
        #[doc(hidden)]
        pub const LEFT_OUT: u8 = 0;
    }
    /// An edge.
    #[doc(alias = "hidden")]
    pub struct Edge;
    #[doc(alias = "side", hidden)]
    pub struct Side;
    #[cfg(test)]
    pub struct Probe;
}
mod named {
    use super::base::Corner;
    impl Corner { pub fn by_name() {} }
}
mod renamed {
    use super::base::Corner as Angle;
    impl Angle { pub fn by_another_name() {} }
}
mod written {
    impl super::base::Corner { pub fn by_path() {} }
}
mod above {
    use super::base::Corner;
    mod below {
        use super::*;
        impl Corner { pub fn by_glob() {} }
    }
}
mod from_root {
    impl crate::Corner { pub fn by_root_path() {} }
}
mod through_module {
    use super::base as types;
    impl types::Corner { pub fn by_module_alias() {} }
}
mod marked {
    #[doc(hidden)]
    use super::base::Corner;
    impl Corner { pub fn by_marked_import() {} }
}
mod own {
    use super::base::*;
    struct Corner;
    impl Corner { pub fn of_another_type() {} }
    impl Edge { pub fn beside_it() {} }
}
mod past_private {
    use super::own::*;
    use super::base::*;
    impl Corner { pub fn past_a_private_type() {} }
}
mod facade {
    pub use super::base as nested;
}
mod through_facade {
    impl crate::facade::nested::Corner { pub fn by_reexported_module() {} }
}
mod left {
    mod bucket { pub struct Corner; }
}
mod right {
    pub mod bucket { pub use crate::base::Corner; }
}
mod by_bucket {
    use super::left::*;
    use super::right::*;
    impl bucket::Corner { pub fn past_a_private_module() {} }
}
mod by_own_crate {
    use ::craft_behavior::Corner;
    impl Corner { pub fn by_own_crate_name() {} }
}
mod by_root_alias {
    use crate as root;
    impl root::Corner { pub fn by_root_alias() {} }
}
mod by_crate_alias {
    use craft_behavior as whole;
    impl whole::Corner { pub fn by_crate_alias() {} }
}
mod upper {
    mod lower {
        use super::super as top;
        impl top::Corner { pub fn by_parent_alias() {} }
    }
}
mod by_self_alias {
    use super::base::{self as shapes};
    impl shapes::Corner { pub fn by_self_alias() {} }
}
mod named_beside_a_call {
    use super::base::*;
    use super::base::Corner;
    observe!(Corner);
    impl Corner { pub fn named_beside_a_call() {} }
}
mod glob_beside_a_path {
    use super::base::*;
    observe!(super::base::Corner, Corner::show());
    impl Corner { pub fn glob_beside_a_path() {} }
}
pub mod outside {
    pub mod serde {
        /// A local type.
        pub struct Local;
    }
    pub use ::serde::Local as Foreign;
    pub use ::craft_behavior::twin::Corner as OtherTwin;
}
pub mod twin {
    /// A twin.
    pub struct Corner;
    impl Corner { pub fn of_the_twin() {} }
}
pub mod unseen {
    shape!(/// Made by a macro call.
        Made);
    impl Made { pub fn of_a_macro_call() {} }
    pub mod file {
        include!("rows.rs");
        impl Row { pub fn of_an_included_file() {} }
        impl rows::Row { pub fn of_an_included_module() {} }
    }
    modules!(made);
    impl made::Corner { pub fn of_a_generated_module() {} }
    impl made::below::Corner { pub fn below_a_generated_module() {} }
}
mod generated {
    shape!(Edge);
}
mod by_name_before_glob {
    use super::base::*;
    use super::generated::Edge;
    impl Edge { pub fn of_a_generated_edge() {} }
}
#[doc(hidden)]
pub mod internal {
    pub struct Helper;
}
impl internal::Helper { pub fn of_a_hidden_module() {} }
mod below_hidden {
    use super::internal::*;
    impl nested::Helper { pub fn below_a_hidden_module() {} }
}
mod nothing_public {
    impl Nowhere { fn not_public() {} }
}
pub use base::{Corner, Edge, Probe, Side};
"#;

#[trial]
fn a_type_is_listed_with_its_impls_of_other_modules_unless_it_is_marked_hidden() {
    let workspace = Workspace::new();
    workspace.write("crates/behavior/src/lib.rs", SPREAD);
    let output = contract_api(&workspace.package(), &["--print"]);
    assert!(output.status.success(), "contract-api --print: {}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).expect("the page is UTF-8");
    let entries: Vec<&str> = text.lines().filter(|line| line.starts_with("- `craft_behavior::") || line.starts_with("  - ")).collect();
    let expected = [
        "- `craft_behavior::Corner`: `pub struct Corner`. The hidden corner.",
        "  - `pub fn show()`. Shows a hidden corner.",
        "  - `pub fn by_name()`.",
        "  - `pub fn by_another_name()`.",
        "  - `pub fn by_path()`.",
        "  - `pub fn by_glob()`.",
        "  - `pub fn by_root_path()`.",
        "  - `pub fn by_module_alias()`.",
        "  - `pub fn by_marked_import()`.",
        "  - `pub fn past_a_private_type()`.",
        "  - `pub fn by_reexported_module()`.",
        "  - `pub fn past_a_private_module()`.",
        "  - `pub fn by_own_crate_name()`.",
        "  - `pub fn by_root_alias()`.",
        "  - `pub fn by_crate_alias()`.",
        "  - `pub fn by_parent_alias()`.",
        "  - `pub fn by_self_alias()`.",
        "  - `pub fn named_beside_a_call()`.",
        "  - `pub fn glob_beside_a_path()`.",
        "- `craft_behavior::Edge`: `pub struct Edge`. An edge.",
        "  - `pub fn beside_it()`.",
        "- `craft_behavior::outside::Foreign`: re-export of `serde::Local` (outside these crates).",
        "- `craft_behavior::outside::OtherTwin`: re-export of `craft_behavior::twin::Corner`.",
        "- `craft_behavior::outside::serde::Local`: `pub struct Local`. A local type.",
        "- `craft_behavior::twin::Corner`: `pub struct Corner`. A twin.",
        "  - `pub fn of_the_twin()`.",
    ];
    assert_eq!(entries, expected);
}

/// The source of a crate root whose doc comments link to items by each form of a Rust path, and to other places.
const LINKED: &[u8] = br#"
/// A [`near`](Self::near) and a [`far`](super::base::far) link.
pub struct Linked;
impl Linked {
    /// See [`note`](crate::runtime::edit::note).
    pub fn by_crate() {}
    /// See [`Edge`](craft_behavior::base::Edge).
    pub fn by_crate_name() {}
    /// See [`propose`](Edit::propose).
    pub fn by_type() {}
    /// See [marks](marks).
    pub fn by_module() {}
    /// See [`pages`](field@KeyRole::pages).
    pub fn by_kind() {}
    /// See [`open`](Self::open()) and [`stays`](stays!).
    pub fn by_call() {}
    /// See [the guide](https://example.com/a::b).
    pub fn to_the_web() {}
    /// See [the guide](guide.md#links).
    pub fn to_a_file() {}
    /// See [the links](#links).
    pub fn to_an_anchor() {}
    /// Write to [the office](mailto:office@example).
    pub fn to_a_mailbox() {}
}
"#;

#[trial]
fn a_link_to_an_item_keeps_its_label_only_and_another_link_its_address() {
    let workspace = Workspace::new();
    workspace.write("crates/behavior/src/lib.rs", LINKED);
    let output = contract_api(&workspace.package(), &["--print"]);
    assert!(output.status.success(), "contract-api --print: {}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).expect("the page is UTF-8");
    let entries: Vec<&str> = text.lines().filter(|line| line.starts_with("- `craft_behavior::") || line.starts_with("  - ")).collect();
    let expected = [
        "- `craft_behavior::Linked`: `pub struct Linked`. A [`near`] and a [`far`] link.",
        "  - `pub fn by_crate()`. See [`note`].",
        "  - `pub fn by_crate_name()`. See [`Edge`].",
        "  - `pub fn by_type()`. See [`propose`].",
        "  - `pub fn by_module()`. See [marks].",
        "  - `pub fn by_kind()`. See [`pages`].",
        "  - `pub fn by_call()`. See [`open`] and [`stays`].",
        "  - `pub fn to_the_web()`. See [the guide](https://example.com/a::b).",
        "  - `pub fn to_a_file()`. See [the guide](guide.md#links).",
        "  - `pub fn to_an_anchor()`. See [the links](#links).",
        "  - `pub fn to_a_mailbox()`. Write to [the office](mailto:office@example).",
    ];
    assert_eq!(entries, expected);
}

#[trial]
fn a_source_that_cannot_be_used_is_named_and_no_page_is_written() {
    let root = "crates/behavior/src/lib.rs";
    let module = "crates/behavior/src/more.rs";
    // Two modules that import each other do not keep the search for the type going.
    let circle = b"pub mod turn { pub use super::*; }\nuse turn::*;\nimpl Gone { pub fn two() {} }\n";
    let imported = b"use other_crate::Gone;\nregister!(Gone);\nimpl Gone { pub fn two() {} }\n";
    let called_path = b"use other_crate::*;\nregister!(other_crate::Gone);\nimpl Gone { pub fn two() {} }\n";
    let in_a_type = b"pub struct Two;\nregister!(Two);\nimpl Two::Gone { pub fn two() {} }\n";
    let beside_a_call = b"pub mod base { pub struct Two; }\nuse base::*;\nobserve!(Two);\nimpl Two { pub fn two() {} }\n";
    let beside_a_file = b"pub mod base { pub struct Two; }\nuse base::*;\ninclude!(\"rows.rs\");\nimpl Two { pub fn two() {} }\n";
    let module_beside_a_call = b"mod up { pub mod base { pub struct Two; } }\nuse up::*;\nobserve!(base);\nimpl base::Two { pub fn two() {} }\n";
    let import_before_glob = b"mod bridge { pub mod base { pub struct Two; } pub use base::*; observe!(Two); }\n\
        mod other { pub struct Chosen; }\nuse bridge::Two as Chosen;\nuse other::*;\nimpl Chosen { pub fn two() {} }\n";
    let cases: [(&str, &str, Option<&[u8]>, &str); _] = [
        ("an import that is not certain before a glob", module, Some(import_before_glob), "may be craft_behavior::more::bridge::base::Two or"),
        ("a method of an imported type that is not found", module, Some(imported), "the type Gone"),
        ("a method of a type that a macro call names by its path", module, Some(called_path), "the type Gone"),
        ("a method of a type that is looked up in another type", module, Some(in_a_type), "the type Two::Gone"),
        ("a method of a type of a glob or of a macro call", module, Some(beside_a_call), "may be craft_behavior::more::base::Two or"),
        ("a method of a type of a glob or of an included file", module, Some(beside_a_file), "may be craft_behavior::more::base::Two or"),
        ("a method in a module of a glob or of a macro call", module, Some(module_beside_a_call), "may be craft_behavior::more::up::base or"),
        ("a method of a type that is not found", module, Some(b"impl Gone { pub fn two() {} }"), "the type Gone"),
        ("a method of a type that is not found in a circle of imports", module, Some(circle), "the type Gone"),
        ("a module that does not parse", module, Some(b"pub fn two( {}"), "more.rs"),
        ("a module that is not UTF-8", module, Some(b"// \xff\n"), "more.rs"),
        ("a module without a source", module, None, "craft_behavior::more"),
        ("a crate root without a source", root, None, "lib.rs"),
    ];
    for (case, name, bytes, named) in cases {
        let workspace = Workspace::new();
        match bytes {
            Some(bytes) => workspace.write(name, bytes),
            None => fs::remove_file(workspace.0.path().join(name)).expect("the source is removed"),
        }
        for arguments in [&["--print"][..], &[]] {
            let output = contract_api(&workspace.package(), arguments);
            assert!(!output.status.success(), "{case}, {arguments:?}: the program fails");
            assert!(output.stdout.is_empty(), "{case}, {arguments:?}: no page is printed");
            assert!(String::from_utf8_lossy(&output.stderr).contains(named), "{case}, {arguments:?}: the message names {named}");
            assert_eq!(workspace.page(), STALE, "{case}, {arguments:?}: the page is left alone");
        }
    }
}
