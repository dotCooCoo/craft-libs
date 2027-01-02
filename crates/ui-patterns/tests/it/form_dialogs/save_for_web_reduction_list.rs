//! Save for Web's Color Table list: the entries of the reference dialog's colour reduction list, its groups and
//! tooltip, and the Custom entry a hand edit of the table switches to.

use craft_behavior::PixelSize;
use craft_theme::Srgba;
use craft_ui::contract::Role;
use craft_ui::dialog::{DialogHost, StackDialog};
use craft_ui::patterns::form_dialogs::{
    ColorTable, ColorTableEdit, ColorTableEvent, Dither, HostedSaveForWeb, OptimizeAnswer, PALETTE_COLOR_KEY, SaveForWebOptions, TableMarks,
    WebFormat, WebPreset, WebVariant,
};
use craft_ui::testing::focus::AccessActionKind;
use craft_ui::testing::{Fixture, Target, trial};
use egui::load::SizedTexture;
use egui::{Key, Modifiers, Vec2, pos2};
use std::cell::RefCell;
use std::rc::Rc;

const IMAGE: PixelSize = PixelSize::new(200, 100);

/// The list the reference dialog shows for GIF and PNG-8, in its order.
const REFERENCE_LIST: [ColorTable; 9] = [
    ColorTable::Perceptual,
    ColorTable::Selective,
    ColorTable::Adaptive,
    ColorTable::Restrictive,
    ColorTable::Custom,
    ColorTable::BlackWhite,
    ColorTable::Grayscale,
    ColorTable::SystemMac,
    ColorTable::SystemWindows,
];

/// The reference dialog's entries for `REFERENCE_LIST`, top to bottom.
const REFERENCE_LABELS: [&str; 9] =
    ["Perceptual", "Selective", "Adaptive", "Restrictive", "Custom", "Black - White", "Grayscale", "Mac OS", "Windows"];

fn texture() -> SizedTexture {
    SizedTexture::new(egui::TextureId::Managed(1), Vec2::new(200.0, 100.0))
}

/// A GIF of 8 colours, so the Color Table row shows.
fn gif() -> SaveForWebOptions {
    let mut options = SaveForWebOptions::default();
    options.format = WebFormat::Gif;
    options.colors = 8;
    options
}

/// A host running `web` every pass, in a room large enough for the dialog.
fn open(web: HostedSaveForWeb) -> (Rc<RefCell<DialogHost>>, Fixture) {
    let host = Rc::new(RefCell::new(DialogHost::new()));
    let shown = Rc::clone(&host);
    let mut fixture = Fixture::new(move |ui| shown.borrow_mut().run(ui));
    fixture.room(Vec2::new(1400.0, 1000.0));
    host.borrow_mut().open(web);
    fixture.settle();
    (host, fixture)
}

fn with_web<R>(host: &Rc<RefCell<DialogHost>>, f: impl FnOnce(&mut HostedSaveForWeb) -> R) -> R {
    f(host.borrow_mut().get_mut::<HostedSaveForWeb>().expect("the dialog is open"))
}

fn table_events(host: &Rc<RefCell<DialogHost>>) -> Vec<ColorTableEdit> {
    with_web(host, HostedSaveForWeb::take_table_events).into_iter().map(|event: ColorTableEvent| event.edit).collect()
}

/// The Color Table list's closed field.
fn color_table_select(fixture: &Fixture) -> Target {
    fixture
        .by_role(Role::COMBO_BOX)
        .into_iter()
        .find(|select| fixture.tree().name_of(select.node).is_some_and(|name| name.starts_with("Color Table")))
        .expect("the Color Table list")
}

/// Opens the Color Table list and gives its options top to bottom.
fn open_list(fixture: &mut Fixture) -> Vec<Target> {
    let select = color_table_select(fixture);
    fixture.access(AccessActionKind::Focus, &select).idle(2);
    fixture.key(Key::Space, Modifiers::NONE).idle(3);
    let mut options = fixture.by_role(Role::LIST_BOX_OPTION);
    options.sort_by(|a, b| a.center().y.total_cmp(&b.center().y));
    options
}

#[trial]
fn the_color_table_list_reads_as_the_reference_list_with_its_groups_apart() {
    let (_host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let select = color_table_select(&fixture);
    let described = fixture.tree().description_of(select.node).unwrap_or_default().to_owned();
    assert!(described.contains("Color reduction algorithm"), "the list's tooltip describes it: {described:?}");

    let options = open_list(&mut fixture);
    let names: Vec<String> = options.iter().map(|option| fixture.tree().name_of(option.node).expect("a named option").to_owned()).collect();
    assert_eq!(names, REFERENCE_LABELS);

    // The space between two rows: a separator widens it.
    let gap = |above: usize| options[above + 1].rect.top() - options[above].rect.bottom();
    let within = gap(0);
    assert!(gap(3) > within, "a separator stands between Restrictive and Custom");
    assert!(gap(4) > within, "a separator stands between Custom and Black - White");
    for above in [1, 2, 5, 6, 7] {
        assert!(gap(above) <= within, "no separator after {:?}", names[above]);
    }
}

#[trial]
fn changing_the_tables_colours_by_hand_switches_the_list_to_custom_and_keeps_the_edit() {
    for (tables, switches) in [(REFERENCE_LIST.to_vec(), true), (vec![ColorTable::Perceptual, ColorTable::Selective, ColorTable::Adaptive], false)] {
        let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(tables));
        let revision = with_web(&host, |web| web.wanted_variants().first().map_or(1, |want| want.request.revision));
        let palette = vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        with_web(&host, |web| web.set_variant(WebVariant::new(0, revision, texture(), 1000).colors(4).palette(palette)));
        fixture.settle();
        let tree = fixture.tree();
        let pane = tree
            .keys()
            .into_iter()
            .find(|key| tree.name_of(*key).is_some_and(|name| name.starts_with("Optimized: ")))
            .and_then(|key| fixture.target(key))
            .expect("the Optimized pane");
        fixture.click_at(pos2(pane.rect.left() + 4.0, pane.rect.center().y)).idle(2);
        let before = with_web(&host, |web| web.current().color_table);
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorSelection", serde_json::json!(["#ff0000"]))).expect("a selection");
        fixture.idle(4);

        let delete = fixture.by_label("Delete Color").expect("the Delete button");
        fixture.click(&delete).idle(4);
        let events = table_events(&host);
        assert!(events.contains(&ColorTableEdit::Delete), "the host gets the edit");
        assert!(!events.contains(&ColorTableEdit::Restore), "the switch keeps the edit");
        let after = with_web(&host, |web| web.current().color_table);
        if switches {
            assert_eq!(after, ColorTable::Custom, "a list with Custom switches to it");
        } else {
            assert_eq!(after, before, "a list without Custom keeps its pick");
        }
    }
}

#[trial]
fn automation_picks_the_new_tables_by_name_and_a_switch_to_custom_keeps_the_edits() {
    let (host, fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let _ = table_events(&host);
    for (name, table) in [("systemMac", ColorTable::SystemMac), ("systemWindows", ColorTable::SystemWindows), ("blackWhite", ColorTable::BlackWhite)]
    {
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", name.into())).expect("a listed table");
        assert_eq!(with_web(&host, |web| web.current().color_table), table);
        assert_eq!(table_events(&host), [ColorTableEdit::Restore], "another table drops the edits");
    }
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", "custom".into())).expect("Custom is listed");
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom);
    assert!(table_events(&host).is_empty(), "the Custom table is the edits, so the switch keeps them");
}

/// Answers the encode the dialog asks for with a four-colour palette and selects the Optimized pane, which shows it.
fn show_palette(host: &Rc<RefCell<DialogHost>>, fixture: &mut Fixture) {
    let revision = with_web(host, |web| web.wanted_variants().first().map_or(1, |want| want.request.revision));
    let palette = vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
    with_web(host, |web| web.set_variant(WebVariant::new(0, revision, texture(), 1000).colors(4).palette(palette)));
    fixture.settle();
    let tree = fixture.tree();
    let pane = tree
        .keys()
        .into_iter()
        .find(|key| tree.name_of(*key).is_some_and(|name| name.starts_with("Optimized: ")))
        .and_then(|key| fixture.target(key))
        .expect("the Optimized pane");
    fixture.click_at(pos2(pane.rect.left() + 4.0, pane.rect.center().y)).idle(2);
}

/// Opens the cell of the palette's green entry and gives the id of the colour request it files.
fn ask_for_green(host: &Rc<RefCell<DialogHost>>, fixture: &mut Fixture) -> craft_ui::dialog::DialogId {
    show_palette(host, fixture);
    let cell = fixture.by_label("1 #00ff00").expect("the Color Table lists the palette");
    fixture.click(&cell).key(Key::Enter, Modifiers::NONE).settle();
    let (id, _) = host.borrow_mut().take_color_request().expect("opening a cell asks for its colour");
    id
}

/// A colour picked for an entry switches the list to Custom, unless another table was picked while the request was out:
/// then the newer pick stays. Guards against a late answer taking the list back from it.
#[trial]
fn a_colour_answered_after_another_table_was_picked_leaves_that_pick() {
    for repick in [false, true] {
        let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
        let id = ask_for_green(&host, &mut fixture);
        if repick {
            with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", "adaptive".into())).expect("a listed table");
            fixture.idle(4);
        }
        let _ = table_events(&host);
        host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(1.0, 0.0, 1.0));
        fixture.idle(4);
        let after = with_web(&host, |web| web.current().color_table);
        if repick {
            assert_eq!(after, ColorTable::Adaptive, "the table picked while the request was out stays");
        } else {
            assert_eq!(after, ColorTable::Custom, "an answered colour is a hand edit");
            assert_eq!(table_events(&host), [ColorTableEdit::Shift([255, 0, 255])], "the host gets the shift and no restore");
        }
    }
}

fn pick_table(host: &Rc<RefCell<DialogHost>>, fixture: &mut Fixture, table: &str) {
    with_web(host, |web| web.set_json_field(fixture.ctx(), "colorTable", table.into())).expect("a listed table");
    fixture.idle(4);
}

/// A table picked while a colour request is out stays when the answer comes, also when the pick after it is the table
/// the request went out under. Guards against reading "nothing was picked" from settings that came back.
#[trial]
fn a_colour_answered_after_the_settings_left_and_came_back_leaves_the_later_pick() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let asked_under = with_web(&host, |web| web.current().color_table);
    let id = ask_for_green(&host, &mut fixture);
    pick_table(&host, &mut fixture, "adaptive");
    assert_ne!(with_web(&host, |web| web.current().color_table), asked_under, "the settings left the table");
    pick_table(&host, &mut fixture, "selective");
    let _ = table_events(&host);
    host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(1.0, 0.0, 1.0));
    fixture.idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Shift([255, 0, 255])], "the host still gets the shift");
    assert_eq!(with_web(&host, |web| web.current().color_table), asked_under, "the table picked last stays");
}

/// A hand edit of the current table switches the list to Custom also in the pass that brings the answer to a colour
/// request the settings have left. Guards against the stale answer holding back the edit made now.
#[trial]
fn a_stale_colour_answer_does_not_hold_back_an_edit_of_the_current_table() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let id = ask_for_green(&host, &mut fixture);
    pick_table(&host, &mut fixture, "adaptive");
    show_palette(&host, &mut fixture);
    let cell = fixture.by_label("0 #ff0000").expect("the Color Table lists the palette");
    fixture.click(&cell).idle(2);
    let _ = table_events(&host);
    // The answer waits for the next pass, which is the one the Delete key goes down in.
    host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(1.0, 0.0, 1.0));
    fixture.key(Key::Delete, Modifiers::NONE).idle(4);
    let events = table_events(&host);
    assert!(
        events.contains(&ColorTableEdit::Shift([255, 0, 255])) && events.contains(&ColorTableEdit::Delete),
        "both edits reach the host: {events:?}"
    );
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom, "the edit of the current table makes it Custom");
}

/// Answering a colour request with the colour the entry already has changes nothing in the table, so the list keeps
/// its table. Guards against every answer counting as a hand edit.
#[trial]
fn a_colour_answered_with_the_entrys_own_colour_keeps_the_table() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let before = with_web(&host, |web| web.current().color_table);
    let id = ask_for_green(&host, &mut fixture);
    let _ = table_events(&host);
    host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(0.0, 1.0, 0.0));
    fixture.idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Shift([0, 255, 0])], "the host still gets the answer");
    assert_eq!(with_web(&host, |web| web.current().color_table), before, "the table's colours are as they were");
}

/// A table picked in the list while a colour request is out stays when the answer comes, also when the host has set the
/// earlier table again before the dialog's next pass. Guards against the pick going unseen between two passes.
#[trial]
fn a_colour_answered_after_a_pick_the_host_wrote_over_leaves_the_hosts_table() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let asked_under = with_web(&host, |web| web.current().color_table);
    let id = ask_for_green(&host, &mut fixture);
    let options = open_list(&mut fixture);
    let adaptive = options
        .iter()
        .find(|option| fixture.tree().name_of(option.node) == Some("Adaptive"))
        .map(|option| option.center())
        .expect("the Adaptive entry");
    let button = |pressed| egui::Event::PointerButton { pos: adaptive, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    fixture.frame(vec![egui::Event::PointerMoved(adaptive)]);
    fixture.frame(vec![button(true)]);
    // The pick and the host's write fall between two passes of the dialog.
    let mut picked = false;
    for events in [vec![button(false)], Vec::new(), Vec::new()] {
        fixture.frame(events);
        if with_web(&host, |web| web.current().color_table) == ColorTable::Adaptive {
            picked = true;
            break;
        }
    }
    assert!(picked, "the list picks Adaptive");
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", "selective".into())).expect("a listed table");
    let _ = table_events(&host);
    host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(1.0, 0.0, 1.0));
    fixture.idle(4);
    assert_eq!(with_web(&host, |web| web.current().color_table), asked_under, "the table the host set last stays");
}

/// Two host writes between two passes of the dialog, away from the table a colour request went out under and back to
/// it, still supersede the request: the answer shifts its entry and the table the host set last stays. Guards against
/// reading the move only from the settings each pass starts with.
#[trial]
fn a_colour_answered_after_the_host_left_and_came_back_between_passes_leaves_the_hosts_table() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let asked_under = with_web(&host, |web| web.current().color_table);
    let id = ask_for_green(&host, &mut fixture);
    for table in ["adaptive", "selective"] {
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", table.into())).expect("a listed table");
    }
    let _ = table_events(&host);
    host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(1.0, 0.0, 1.0));
    fixture.idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Shift([255, 0, 255])], "the host still gets the shift");
    assert_eq!(with_web(&host, |web| web.current().color_table), asked_under, "the table the host set last stays");
}

/// An edit of the table in the pass that also changes the reduction is an edit of the new table: the old table's
/// edits are dropped first, then the edit makes the new table Custom. Guards against the drop coming after the edit
/// and taking it along.
#[trial]
fn an_edit_in_the_pass_that_changes_the_reduction_edits_the_new_table() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    show_palette(&host, &mut fixture);
    let cell = fixture.by_label("0 #ff0000").expect("the Color Table lists the palette");
    fixture.click(&cell).idle(2);
    let _ = table_events(&host);
    let mut found = with_web(&host, |web| web.current().clone());
    assert_ne!(found.color_table, ColorTable::Adaptive);
    found.color_table = ColorTable::Adaptive;
    // The answer waits for the next pass, which is the one the Delete key goes down in.
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.key(Key::Delete, Modifiers::NONE).idle(4);
    let events = table_events(&host);
    let at = |edit: ColorTableEdit| events.iter().position(|event| *event == edit);
    let (restore, delete) = (at(ColorTableEdit::Restore), at(ColorTableEdit::Delete));
    assert!(restore.is_some() && restore < delete, "the old table's edits are dropped before the edit: {events:?}");
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom, "the edit makes the new table Custom");
}

/// A reduction an Optimize answer installs while a colour request is out supersedes the request also when the list
/// picks the earlier table again in the same pass: the answer shifts its entry and the table picked last stays. Guards
/// against reading the move only from the settings each pass ends with.
#[trial]
fn a_colour_answered_after_the_reduction_left_and_came_back_within_one_pass_leaves_the_pick() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let asked_under = with_web(&host, |web| web.current().color_table);
    let id = ask_for_green(&host, &mut fixture);
    let mut found = with_web(&host, |web| web.current().clone());
    assert_ne!(asked_under, ColorTable::Adaptive);
    found.color_table = ColorTable::Adaptive;
    let own = REFERENCE_LIST.iter().position(|table| *table == asked_under).expect("the opening table is listed");
    let entry = open_list(&mut fixture)[own].center();
    let button = |pressed| egui::Event::PointerButton { pos: entry, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    fixture.frame(vec![egui::Event::PointerMoved(entry)]);
    fixture.frame(vec![button(true)]);
    // The answer waits for the next pass, which is the one the list's pick lands in.
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.frame(vec![button(false)]);
    fixture.idle(4);
    assert_eq!(with_web(&host, |web| web.current().color_table), asked_under, "the list picks the earlier table over the answer's");
    let _ = table_events(&host);
    host.borrow_mut().answer_color(id, PALETTE_COLOR_KEY, Srgba::rgb(1.0, 0.0, 1.0));
    fixture.idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Shift([255, 0, 255])], "the host still gets the shift");
    assert_eq!(with_web(&host, |web| web.current().color_table), asked_under, "the table picked last stays");
}

/// The dialog on `table` with a colour deleted by hand, so the list reads Custom, and the events taken.
fn open_edited(table: ColorTable, presets: Vec<WebPreset>) -> (Rc<RefCell<DialogHost>>, Fixture) {
    let mut options = gif();
    options.color_table = table;
    open_edited_with(options, presets)
}

/// [`open_edited`] on `options`.
fn open_edited_with(options: SaveForWebOptions, presets: Vec<WebPreset>) -> (Rc<RefCell<DialogHost>>, Fixture) {
    let web = HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(options).presets(presets).optimize();
    let (host, mut fixture) = open(web.color_tables(REFERENCE_LIST.to_vec()));
    show_palette(&host, &mut fixture);
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorSelection", serde_json::json!(["#ff0000"]))).expect("a selection");
    fixture.idle(4);
    let delete = fixture.by_label("Delete Color").expect("the Delete button");
    fixture.click(&delete).idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Delete]);
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom, "the edit makes the table Custom");
    (host, fixture)
}

/// What drops the edits of the Custom table files one Restore and puts the list back on the table from before the edit:
/// a count or a format set by automation, a count an Optimize answer brings, and Restore Generated Table.
#[trial]
fn dropping_the_hand_edits_puts_the_list_back_on_the_table_before_them() {
    for table in [ColorTable::Selective, ColorTable::Adaptive] {
        for way in ["colors", "format", "optimize", "button"] {
            let (host, mut fixture) = open_edited(table, Vec::new());
            match way {
                "colors" => with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", 16.into())).expect("a count"),
                "format" => with_web(&host, |web| web.set_json_field(fixture.ctx(), "format", "png8".into())).expect("a format"),
                "optimize" => {
                    let mut found = with_web(&host, |web| web.current().clone());
                    found.colors = 16;
                    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
                }
                _ => {
                    let revision = with_web(&host, |web| web.wanted_variants().first().map(|want| want.request.revision));
                    let revision = revision.expect("the edited table is encoded again");
                    with_web(&host, |web| web.set_variant(WebVariant::failed(0, revision, "Encoding failed")));
                    fixture.settle();
                    let restore = fixture.by_label("Restore Generated Table").expect("the failure offers the generated table");
                    fixture.click(&restore);
                }
            }
            fixture.idle(6);
            assert_eq!(table_events(&host), [ColorTableEdit::Restore], "{way} from {table:?}: one Restore");
            let after = with_web(&host, |web| web.current().clone());
            assert_eq!(after.color_table, table, "{way}: the table from before the edit");
            let expected = match way {
                "format" => (WebFormat::Png8, 8),
                "button" => (WebFormat::Gif, 8),
                _ => (WebFormat::Gif, 16),
            };
            assert_eq!((after.format, after.colors), expected, "{way} from {table:?}: the change itself stays");
        }
    }
}

/// 4-Up's extra panes are encoded with the table that adopting them gives: the generated one, since adoption drops the
/// edits of the Custom table. A pane that repeats the current settings keeps Custom.
#[trial]
fn a_four_up_pane_is_encoded_with_the_table_its_adoption_gives() {
    for (dither, tables) in [
        (Dither::Diffusion, [ColorTable::Custom, ColorTable::Custom, ColorTable::Adaptive]),
        (Dither::None, [ColorTable::Custom, ColorTable::Adaptive, ColorTable::Adaptive]),
    ] {
        let mut options = gif();
        (options.color_table, options.dither) = (ColorTable::Adaptive, dither);
        let (host, mut fixture) = open_edited_with(options, Vec::new());
        let four_up = fixture.by_label("4-Up").expect("the 4-Up tab");
        fixture.click(&four_up).settle();
        let wanted = with_web(&host, HostedSaveForWeb::wanted_variants);
        let asked = [0, 1, 2].map(|index| wanted.iter().find(|want| want.index == index).expect("the pane is asked for").request.options.clone());
        assert_eq!(asked.each_ref().map(|options| options.color_table), tables, "{dither:?}");
        for want in &wanted {
            with_web(&host, |web| web.set_variant(WebVariant::new(want.index, want.request.revision, texture(), 1000)));
        }
        fixture.advance(1.0).settle();
        let choice = fixture.by_label("Use Optimized 3 settings").expect("the last pane's action");
        fixture.access(AccessActionKind::Focus, &choice).idle(1);
        fixture.key(Key::Space, Modifiers::NONE).settle();
        assert_eq!(with_web(&host, |web| web.current().clone()), asked[2], "{dither:?}: the settings the pane showed");
        assert_eq!(table_events(&host), [ColorTableEdit::Restore], "{dither:?}");
    }
}

/// The count an Optimize answer found stays a count when the list goes back to Restrictive, whose count was automatic
/// before the edit. The result line goes, since the answer was measured with the Custom table.
#[trial]
fn an_optimize_answer_keeps_its_count_when_the_edits_are_dropped() {
    let mut options = gif();
    (options.color_table, options.auto_colors) = (ColorTable::Restrictive, true);
    let (host, mut fixture) = open_edited_with(options, Vec::new());
    let mut found = with_web(&host, |web| web.current().clone());
    found.colors = 16;
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.idle(6);
    let after = with_web(&host, |web| web.current().clone());
    assert_eq!((after.color_table, after.colors, after.automatic_colors()), (ColorTable::Restrictive, 16, false));
    assert!(!fixture.texts().iter().any(|run| run.text.starts_with("Optimized to")), "no size is claimed for another table");
}

#[trial]
fn a_new_custom_palette_does_not_reuse_the_discarded_palettes_optimize_result() {
    for hosted_restore in [false, true] {
        let (host, mut fixture) = open_edited(ColorTable::Adaptive, Vec::new());
        let mut measured = with_web(&host, |web| web.current().clone());
        if !hosted_restore {
            measured.colors = 16;
        }
        let result_shows = |fixture: &Fixture| fixture.texts().iter().any(|run| run.text.starts_with("Optimized to"));
        with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(measured.clone()), 1000, 1000, true))));
        fixture.idle(4);
        if hosted_restore {
            assert!(result_shows(&fixture), "the measured palette is still current");
            for count in [16, measured.colors] {
                with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", count.into())).expect("a count");
            }
            fixture.idle(4);
        }
        assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Adaptive);
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", "custom".into())).expect("Custom is listed");
        fixture.idle(4);
        assert!(!result_shows(&fixture), "the discarded result stays cleared when its settings return");
        show_palette(&host, &mut fixture);
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorSelection", serde_json::json!(["#00ff00"]))).expect("a selection");
        fixture.idle(4);
        let delete = fixture.by_label("Delete Color").expect("the Delete button");
        fixture.click(&delete).idle(4);
        assert_eq!(with_web(&host, |web| web.current().clone()), measured, "the new palette has the same settings");
        assert!(!result_shows(&fixture), "the size was measured for the discarded palette");
    }
}

/// A dialog that opened on Custom, or on a table its list lacks, goes back to a table the list offers.
#[trial]
fn the_table_to_go_back_to_is_one_the_list_offers() {
    for (opened, tables, expected) in [
        (ColorTable::Custom, vec![ColorTable::Custom, ColorTable::Adaptive], ColorTable::Adaptive),
        (ColorTable::Custom, vec![ColorTable::Custom], ColorTable::Custom),
        (ColorTable::Grayscale, vec![ColorTable::Custom, ColorTable::Adaptive], ColorTable::Adaptive),
    ] {
        let mut options = gif();
        options.color_table = opened;
        let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(options).color_tables(tables));
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", "custom".into())).expect("a listed table");
        fixture.idle(4);
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", 16.into())).expect("a count");
        fixture.idle(4);
        assert_eq!(with_web(&host, |web| web.current().color_table), expected);
    }
}

/// The list stays on Custom when the change that drops the edits comes with a table of its own: an edit by hand later in
/// the same pass, or a preset saved with the Custom table.
#[trial]
fn dropped_edits_leave_the_list_on_a_custom_table_that_comes_after_them() {
    let (host, mut fixture) = open_edited(ColorTable::Selective, Vec::new());
    show_palette(&host, &mut fixture);
    let cell = fixture.by_label("0 #ff0000").expect("the Color Table lists the palette");
    fixture.click(&cell).idle(2);
    let _ = table_events(&host);
    let mut found = with_web(&host, |web| web.current().clone());
    found.colors = 16;
    // The answer waits for the next pass, which is the one the Delete key goes down in.
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.key(Key::Delete, Modifiers::NONE).idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Restore, ColorTableEdit::Delete]);
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom, "the later edit is an edit of the new table");

    let mut saved = gif();
    (saved.color_table, saved.colors) = (ColorTable::Custom, 16);
    let (host, mut fixture) = open_edited(ColorTable::Selective, vec![WebPreset::new("Mine", saved)]);
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "preset", "Mine".into())).expect("a listed preset");
    fixture.idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Restore, ColorTableEdit::Preset("Mine".to_owned())]);
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom, "the preset's table is a Custom one");
}

/// The table to go back to is the last one that was set, also between two passes of the dialog and after a refused batch,
/// and the default one in a dialog that opened on Custom.
#[trial]
fn the_table_to_go_back_to_follows_the_fields_automation_sets() {
    let table = |host: &Rc<RefCell<DialogHost>>| with_web(host, |web| web.current().color_table);
    let (host, mut fixture) = open_edited(ColorTable::Selective, Vec::new());
    let batch = [("colorTable", "grayscale"), ("colors", "many")].map(|(field, value)| (field.to_owned(), serde_json::Value::from(value)));
    assert!(with_web(&host, |web| web.set_json_fields(fixture.ctx(), &batch)).is_err(), "no count");
    assert_eq!(table(&host), ColorTable::Custom, "a refused batch changes nothing");
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", 16.into())).expect("a count");
    assert_eq!(table(&host), ColorTable::Selective);

    for field in ["adaptive", "custom"] {
        with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", field.into())).expect("a listed table");
    }
    fixture.idle(4);
    assert_eq!(table(&host), ColorTable::Custom);
    let mut found = with_web(&host, |web| web.current().clone());
    found.colors = 32;
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.idle(4);
    assert_eq!(table(&host), ColorTable::Adaptive, "the dialog's pass knows the table set between two passes");

    let mut options = gif();
    options.color_table = ColorTable::Custom;
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(options).color_tables(REFERENCE_LIST.to_vec()));
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", 16.into())).expect("a count");
    fixture.idle(4);
    assert_eq!(table(&host), SaveForWebOptions::default().color_table);
}

/// A batch that names Custom ends on Custom, wherever a count stands in it, and a table that is not listed is refused.
#[trial]
fn a_batch_that_names_custom_ends_on_custom() {
    let (table, count) = (("colorTable".to_owned(), "custom".into()), ("colors".to_owned(), 16.into()));
    for batch in [[table.clone(), count.clone()], [count, table]] {
        let mut options = gif();
        options.color_table = ColorTable::Adaptive;
        let web = HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(options);
        let (host, mut fixture) = open(web.color_tables(vec![ColorTable::Adaptive, ColorTable::Custom]));
        with_web(&host, |web| web.set_json_fields(fixture.ctx(), &batch)).expect("listed values");
        fixture.idle(4);
        let after = with_web(&host, |web| web.current().clone());
        assert_eq!((after.color_table, after.colors), (ColorTable::Custom, 16), "{batch:?}");
        assert!(with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorTable", "grayscale".into())).is_err(), "not listed");
        assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom);
    }
}

/// An Optimize answer that was found with the Custom table brings its count but not that table once the settings have
/// left it, and no size is claimed for the table that is current then.
#[trial]
fn an_answer_found_with_a_dropped_custom_table_keeps_the_current_table() {
    let (host, mut fixture) = open_edited(ColorTable::Adaptive, Vec::new());
    let mut found = with_web(&host, |web| web.current().clone());
    found.colors = 32;
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", 16.into())).expect("a count");
    // The answer comes before the dialog is drawn again.
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.idle(4);
    let after = with_web(&host, |web| web.current().clone());
    assert_eq!((after.color_table, after.colors), (ColorTable::Adaptive, 32));
    assert!(!fixture.texts().iter().any(|run| run.text.starts_with("Optimized to")), "no size is claimed for another table");
}

/// In a list without Custom an edit by hand changes the colours under the same table name, so the size that an Optimize
/// answer measured before it goes.
#[trial]
fn an_edit_in_a_list_without_custom_ends_the_optimize_result() {
    let web = HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).optimize();
    let (host, mut fixture) = open(web.color_tables(vec![ColorTable::Perceptual, ColorTable::Selective, ColorTable::Adaptive]));
    show_palette(&host, &mut fixture);
    let found = with_web(&host, |web| web.current().clone());
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found.clone()), 1000, 1000, true))));
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorSelection", serde_json::json!(["#ff0000"]))).expect("a selection");
    fixture.idle(4);
    let result_shows = |fixture: &Fixture| fixture.texts().iter().any(|run| run.text.starts_with("Optimized to"));
    assert!(result_shows(&fixture), "the measured palette is still current");
    let delete = fixture.by_label("Delete Color").expect("the Delete button");
    fixture.click(&delete).idle(4);
    assert_eq!(table_events(&host), [ColorTableEdit::Delete]);
    assert_eq!(with_web(&host, |web| web.current().clone()), found, "the settings stay the same");
    assert!(!result_shows(&fixture), "the size was measured before the edit");
}

/// The table an Optimize answer brings is the one to go back to, also when the list picks Custom in the pass that takes
/// the answer.
#[trial]
fn the_table_to_go_back_to_is_the_answers_when_custom_is_picked_in_the_same_pass() {
    let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
    let mut found = with_web(&host, |web| web.current().clone());
    assert_ne!(found.color_table, ColorTable::Adaptive);
    found.color_table = ColorTable::Adaptive;
    let custom = REFERENCE_LIST.iter().position(|table| *table == ColorTable::Custom).expect("Custom is listed");
    let entry = open_list(&mut fixture)[custom].center();
    let button = |pressed| egui::Event::PointerButton { pos: entry, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
    fixture.frame(vec![egui::Event::PointerMoved(entry)]);
    fixture.frame(vec![button(true)]);
    let _ = table_events(&host);
    // The answer waits for the next pass, which is the one the list's pick lands in.
    with_web(&host, |web| web.answer_optimize(Ok(OptimizeAnswer::new(Some(found), 1000, 1000, true))));
    fixture.frame(vec![button(false)]);
    fixture.idle(4);
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Custom, "the list picks Custom over the answer's table");
    assert!(table_events(&host).is_empty(), "a pass that ended on the answer's table would have filed a Restore");
    with_web(&host, |web| web.set_json_field(fixture.ctx(), "colors", 16.into())).expect("a count");
    assert_eq!(with_web(&host, |web| web.current().color_table), ColorTable::Adaptive);
}

/// Unshift All Colors on a table the host reports no web-shifted colour of changes no colour, so the list keeps its
/// table; with a shifted colour in the table, or a host that does not report the state, it is a hand edit. The host
/// gets the event each time. Guards against an edit that changes nothing making the table Custom.
#[trial]
fn unshift_all_makes_the_table_custom_only_where_it_can_change_a_colour() {
    for (web_shifted, switches) in [(Some(vec![[1, 2, 3]]), false), (Some(vec![[0, 0, 255]]), true), (None, true)] {
        let (host, mut fixture) = open(HostedSaveForWeb::new("poster.psd", IMAGE, texture()).options(gif()).color_tables(REFERENCE_LIST.to_vec()));
        let mut marks = TableMarks::default();
        marks.web_shifted = web_shifted.clone();
        with_web(&host, |web| web.set_marks(marks));
        show_palette(&host, &mut fixture);
        if web_shifted.is_none() {
            // Without the host's web-shift state, the entry needs a selection to be on.
            with_web(&host, |web| web.set_json_field(fixture.ctx(), "colorSelection", serde_json::json!(["#ff0000"]))).expect("a selection");
            fixture.settle();
        }
        let before = with_web(&host, |web| web.current().color_table);
        let _ = table_events(&host);
        let menu = fixture.by_label("Color Table Menu").expect("the table menu button");
        fixture.click(&menu).settle();
        let item = fixture.by_label("Unshift All Colors").expect("the menu lists Unshift All Colors");
        fixture.click(&item).settle();
        assert_eq!(table_events(&host), [ColorTableEdit::UnshiftAll], "the host gets the edit");
        let after = with_web(&host, |web| web.current().color_table);
        if switches {
            assert_eq!(after, ColorTable::Custom, "web-shifted colours {web_shifted:?}: the edit can change the table");
        } else {
            assert_eq!(after, before, "no web-shifted colour: the table's colours are as they were");
        }
    }
}
