//! The Path Options gear of a tool that fits a path to a freehand trace: Curve Fit in, Rubber Band out.

use craft_draw::ui::pen::{PathOptionsPopover, PathOptionsSettings};
use craft_ui::contract::Bind;
use craft_ui::testing::{Fixture, trial};
use egui::{Key, Modifiers};
use std::cell::RefCell;
use std::rc::Rc;

/// storytold/photocraft#12828: the field keeps one decimal, takes the closest value of a typed one out of range, keeps
/// its value for text that is no number, and reports each of the last two once.
#[trial]
fn curve_fit_keeps_one_decimal_and_reports_a_clamped_and_an_unreadable_entry() {
    #[derive(Default)]
    struct State {
        settings: PathOptionsSettings,
        open: bool,
        fit: f32,
        clamped: Vec<(f64, f64)>,
        restored: Vec<f64>,
    }
    let state = Rc::new(RefCell::new(State { open: true, fit: 2.0, ..State::default() }));
    let shown = Rc::clone(&state);
    let mut fixture = Fixture::new(move |ui| {
        let state = &mut *shown.borrow_mut();
        let out = PathOptionsPopover::new("Path Options", Bind::bound(&mut state.settings))
            .rubber_band(false)
            .curve_fit(Bind::bound(&mut state.fit))
            .show(ui, &mut state.open);
        state.clamped.extend(out.curve_fit_out_of_range.map(|alert| (alert.typed, alert.kept)));
        state.restored.extend(out.curve_fit_invalid_entry.map(|alert| alert.kept));
    });
    fixture.room(egui::vec2(900.0, 700.0)).settle();
    assert!(fixture.by_label("Thickness").is_some() && fixture.by_label("Rubber Band").is_none());
    // Types `text`, which stores no alert yet, then commits it with `commit`: the alert of an entry is reported by the
    // pass of that key itself, not by a later one that `settle` runs.
    let enter = |fixture: &mut Fixture, text: &str, commit: Key| {
        let field = fixture.by_label("Curve Fit").expect("the Curve Fit field");
        fixture.click(&field).key(Key::A, Modifiers::COMMAND).type_text(text);
        let typed = (state.borrow().clamped.len(), state.borrow().restored.len());
        fixture.key(commit, Modifiers::NONE);
        let committed = (state.borrow().clamped.len(), state.borrow().restored.len());
        fixture.settle();
        let settled = (state.borrow().clamped.len(), state.borrow().restored.len());
        assert_eq!(committed, settled, "typed {text}: the alert came after the commit pass");
        (typed, committed)
    };
    for (text, fit, clamped, restored) in [("3.33", 3.3, 0, 0), ("abc", 3.3, 0, 1), ("11", 10.0, 1, 0), ("0", 0.5, 1, 0)] {
        let (typed, committed) = enter(&mut fixture, text, Key::Enter);
        assert_eq!(state.borrow().fit, fit, "typed {text}");
        assert_eq!((committed.0 - typed.0, committed.1 - typed.1), (clamped, restored), "typed {text}");
    }
    assert_eq!(state.borrow().clamped, [(11.0, 10.0), (0.0, 0.5)]);
    assert_eq!(state.borrow().restored.len(), 1, "only abc is no number");
    // Letting go of the field by moving focus on commits too, with its alert.
    let (typed, committed) = enter(&mut fixture, "12.34", Key::Tab);
    assert_eq!(state.borrow().fit, 10.0, "typed 12.34, then moved focus away");
    assert_eq!((committed.0 - typed.0, committed.1 - typed.1), (1, 0));
    assert_eq!(state.borrow().clamped, [(11.0, 10.0), (0.0, 0.5), (12.34, 10.0)]);
}
