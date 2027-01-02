//! Named settings profiles: importing a file whose name is taken.

use craft_settings::Profiles;
use craft_settings::presets::MAX_NAME_CHARS;

use super::common::Prefs;

#[test]
fn importing_a_taken_name_of_the_greatest_length_keeps_both_profiles() {
    let tmp = tempfile::tempdir().unwrap();
    let profiles = Profiles::<Prefs>::new(Some(&tmp.path().join("config")));
    let stem = "a".repeat(MAX_NAME_CHARS);
    let file = tmp.path().join(format!("{stem}.toml"));
    let import = |prefs: &Prefs| {
        std::fs::write(&file, Profiles::to_text(prefs).unwrap()).unwrap();
        profiles.import(&file).unwrap()
    };
    let old = Prefs::default();
    let mut new = Prefs::default();
    new.general.autosave_minutes = old.general.autosave_minutes + 1;

    assert_eq!(import(&old), stem);
    let numbered = import(&new);
    assert_ne!(numbered, stem);
    assert_eq!(profiles.load(&stem).unwrap(), old);
    assert_eq!(profiles.load(&numbered).unwrap(), new);

    // A folder with the file name is not listed as a profile.
    let file = tmp.path().join("Desk.toml");
    std::fs::write(&file, Profiles::to_text(&new).unwrap()).unwrap();
    std::fs::create_dir(tmp.path().join("config").join(craft_settings::profiles::PROFILES_DIR).join("Desk.toml")).unwrap();
    assert_eq!(profiles.import(&file).unwrap(), "Desk 2");
    assert_eq!(profiles.load("Desk 2").unwrap(), new);
}
