//! The `Pasteboard` draws the selected board's name semibold (photocraft#25454), so the name's label reaches as far as
//! that wider text, with the Artboard tool and with the labels alone.

use super::{ArtboardEvent, ArtboardItem, ArtboardOverlay, ArtboardRules};
use craft_behavior::kurbo::{Point, Rect, Size};
use craft_behavior::{CancelReason, CanvasView, CursorIcon, EditEvent};
use craft_ui::canvas::{Canvas, NavigationOptions, PageFrame, Pasteboard};
use craft_ui::contract::{Show as _, ShowContainer as _};
use craft_ui::fonts::{deflated_default_definitions, load};
use craft_ui::testing::{Fixture, pointer, trial};
use egui::{Modifiers, Pos2, Vec2};
use std::cell::RefCell;
use std::rc::Rc;

/// Longer than a third of the board, so the label ends with the name.
const NAME: &str = "Mobile homepage with a long name";
const BOARD: Rect = Rect::new(100.0, 100.0, 400.0, 400.0);

/// The board with its name drawn over it, selected or not, and what the overlay reports.
fn rig(selected: bool, labels_only: bool) -> (Fixture, Rc<RefCell<Vec<ArtboardEvent>>>) {
    let items = vec![ArtboardItem::new(NAME, BOARD)];
    let pages = [PageFrame::new(BOARD).name(NAME).active(selected)];
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&events);
    let mut fixture = Fixture::new(move |ui| {
        let view = CanvasView::new(ui.available_rect_before_wrap(), Point::new(250.0, 250.0), 1.0);
        let mut navigation = NavigationOptions::default();
        navigation.overscroll = true;
        Canvas::new("Document").document(Size::new(500.0, 500.0)).navigation(navigation).view(view).show(ui, |ui, body| {
            Pasteboard::new("Pasteboard", &pages).show_at(ui, body.rect);
            let boards: &[usize] = if selected { &[0] } else { &[] };
            let overlay = ArtboardOverlay::new("Artboards", &items, boards);
            let overlay = if labels_only { overlay.labels_only(CursorIcon::Move.into()) } else { overlay };
            log.borrow_mut().extend(overlay.show_at(ui, body.rect).events);
        });
    });
    // Loaded as an app loads them, so the semibold family is used.
    load(fixture.ctx(), deflated_default_definitions());
    fixture.window(Vec2::new(900.0, 600.0));
    fixture.settle();
    fixture.hold(Modifiers::NONE);
    (fixture, events)
}

fn name_end(fixture: &Fixture) -> Pos2 {
    let name = fixture.texts().iter().find(|text| text.text == NAME).expect("the board's name is drawn").rect;
    Pos2::new(name.right(), name.center().y)
}

#[trial]
fn a_drag_from_the_end_of_the_selected_boards_name_is_the_labels() {
    for labels_only in [false, true] {
        let regular = name_end(&rig(false, labels_only).0);
        let (mut fixture, events) = rig(true, labels_only);
        let end = name_end(&fixture);
        assert!(end.x > regular.x + 2.0, "the selected board's name ends at {end:?}, past the regular one at {regular:?}");
        let from = end - Vec2::new(1.0, 0.0);
        fixture.frame(vec![pointer::moved(from)]);
        fixture.frame(vec![pointer::press(from)]);
        fixture.frame(vec![pointer::moved(from + Vec2::new(40.0, 30.0))]);
        fixture.frame(vec![pointer::release(from + Vec2::new(40.0, 30.0))]);
        fixture.frame(Vec::new());
        assert!(!events.borrow().is_empty(), "labels only: {labels_only}: the label takes the drag at {from:?}");
    }
}

const SECOND: &str = "Second page with a long name";
const BOARD_TWO: Rect = Rect::new(100.0, 500.0, 400.0, 800.0);

/// Two boards with their names drawn over them, those of `selected` marked active as a story marks every selected
/// board, and what the overlay reports.
fn rig_two(selected: &[usize], labels_only: bool) -> (Fixture, Rc<RefCell<Vec<ArtboardEvent>>>) {
    let items = vec![ArtboardItem::new(NAME, BOARD), ArtboardItem::new(SECOND, BOARD_TWO)];
    let pages =
        [PageFrame::new(BOARD).name(NAME).active(selected.contains(&0)), PageFrame::new(BOARD_TWO).name(SECOND).active(selected.contains(&1))];
    let selected = selected.to_vec();
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&events);
    let mut fixture = Fixture::new(move |ui| {
        let view = CanvasView::new(ui.available_rect_before_wrap(), Point::new(250.0, 450.0), 1.0);
        let mut navigation = NavigationOptions::default();
        navigation.overscroll = true;
        Canvas::new("Document").document(Size::new(500.0, 900.0)).navigation(navigation).view(view).show(ui, |ui, body| {
            Pasteboard::new("Pasteboard", &pages).show_at(ui, body.rect);
            let overlay = ArtboardOverlay::new("Artboards", &items, &selected);
            let overlay = if labels_only { overlay.labels_only(CursorIcon::Move.into()) } else { overlay };
            log.borrow_mut().extend(overlay.show_at(ui, body.rect).events);
        });
    });
    // Loaded as an app loads them, so the semibold family is used.
    load(fixture.ctx(), deflated_default_definitions());
    fixture.window(Vec2::new(900.0, 600.0));
    fixture.settle();
    fixture.hold(Modifiers::NONE);
    (fixture, events)
}

fn second_name_end(fixture: &Fixture) -> Pos2 {
    let name = fixture.texts().iter().find(|text| text.text == SECOND).expect("the second board's name is drawn").rect;
    Pos2::new(name.right(), name.center().y)
}

#[trial]
fn a_drag_from_the_end_of_a_second_selected_boards_name_is_the_labels() {
    for labels_only in [false, true] {
        let regular = second_name_end(&rig_two(&[0], labels_only).0);
        let (mut fixture, events) = rig_two(&[0, 1], labels_only);
        let end = second_name_end(&fixture);
        assert!(end.x > regular.x + 2.0, "the second selected board's name ends at {end:?}, past the regular one at {regular:?}");
        let from = end - Vec2::new(1.0, 0.0);
        fixture.frame(vec![pointer::moved(from)]);
        fixture.frame(vec![pointer::press(from)]);
        fixture.frame(vec![pointer::moved(from + Vec2::new(40.0, 30.0))]);
        fixture.frame(vec![pointer::release(from + Vec2::new(40.0, 30.0))]);
        fixture.frame(Vec::new());
        assert!(!events.borrow().is_empty(), "labels only: {labels_only}: the label takes the drag at {from:?}");
    }
}

/// Photoshop's rules: several selected boards have no handles; a drag from the edge of one, where the active board alone
/// is resized by its handle, moves them all, and so does a drag of one's name (photocraft#33193).
#[trial]
fn several_selected_boards_move_together_and_have_no_handles() {
    let drag = |selected: &[usize], from: fn(&Fixture) -> Pos2| {
        let (mut fixture, events) = rig_two(selected, false);
        let from = from(&fixture);
        fixture.frame(vec![pointer::moved(from)]);
        fixture.frame(vec![pointer::press(from)]);
        fixture.frame(vec![pointer::moved(from + Vec2::new(40.0, 30.0))]);
        fixture.frame(vec![pointer::release(from + Vec2::new(40.0, 30.0))]);
        fixture.frame(Vec::new());
        events.take()
    };
    // The middle of the first board's right edge: its bottom-right corner is 100 above and 300 right of the second
    // board's top-left one, where that board's name shows. The first board's own name is out of view.
    let edge = |fixture: &Fixture| {
        let name = fixture.texts().iter().find(|text| text.text == SECOND).expect("the second board's name is drawn").rect;
        Pos2::new(name.left() + 300.0, name.bottom() - 250.0)
    };
    let resized = drag(&[0], edge);
    assert!(resized.iter().any(|event| matches!(event, ArtboardEvent::Resize { .. })), "one selected board has a handle: {resized:?}");
    let moves = |event: &ArtboardEvent| matches!(event, ArtboardEvent::Move { indices, .. } if indices[..] == [0, 1]);
    for moved in [drag(&[0, 1], edge), drag(&[0, 1], |fixture| second_name_end(fixture) - Vec2::new(20.0, 0.0))] {
        assert!(!moved.is_empty() && moved.iter().all(moves), "the drag moves both boards and selects nothing else: {moved:?}");
    }
}

/// What an app does to the boards and the selection while a press is open.
type Change = fn(&mut Vec<ArtboardItem>, &mut Vec<usize>);

/// Where the second board's name is drawn: the lowest text that reads so.
fn second_name(fixture: &Fixture) -> egui::Rect {
    fixture
        .texts()
        .iter()
        .filter(|text| text.text == SECOND)
        .map(|text| text.rect)
        .max_by(|a, b| a.bottom().total_cmp(&b.bottom()))
        .expect("the second board's name is drawn")
}

/// The middle of the first board's right edge, where its handle is.
fn first_boards_edge(fixture: &Fixture) -> Pos2 {
    let name = second_name(fixture);
    Pos2::new(name.left() + 300.0, name.bottom() - 250.0)
}

/// What the overlay reports of a resize of the first of two boards when `change` hits the boards or the selection
/// between the drag and the release.
fn resize_through(change: Change) -> Vec<ArtboardEvent> {
    let boards = vec![ArtboardItem::new(NAME, BOARD), ArtboardItem::new(SECOND, BOARD_TWO)];
    let events = drag_through(ArtboardRules::PHOTOSHOP, Modifiers::NONE, boards, first_boards_edge, change);
    let resizes: Vec<_> = events.iter().filter(|event| matches!(event, ArtboardEvent::Resize { .. })).cloned().collect();
    assert!(!resizes.is_empty(), "the resize began: {events:?}");
    resizes
}

/// What the overlay reports of a drag from `from` over `boards`, the first one selected, when `change` hits the boards
/// or the selection between the drag and the release.
fn drag_through(rules: ArtboardRules, held: Modifiers, boards: Vec<ArtboardItem>, from: fn(&Fixture) -> Pos2, change: Change) -> Vec<ArtboardEvent> {
    let document = Rc::new(RefCell::new((boards, vec![0usize])));
    let shown = Rc::clone(&document);
    let events = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&events);
    let mut fixture = Fixture::new(move |ui| {
        let view = CanvasView::new(ui.available_rect_before_wrap(), Point::new(250.0, 450.0), 1.0);
        let mut navigation = NavigationOptions::default();
        navigation.overscroll = true;
        let (items, boards) = shown.borrow().clone();
        let pages: Vec<_> = items.iter().map(|item| PageFrame::new(item.rect).name(item.name.clone())).collect();
        Canvas::new("Document").document(Size::new(500.0, 900.0)).navigation(navigation).view(view).show(ui, |ui, body| {
            Pasteboard::new("Pasteboard", &pages).show_at(ui, body.rect);
            log.borrow_mut().extend(ArtboardOverlay::new("Artboards", &items, &boards).rules(rules).show_at(ui, body.rect).events);
        });
    });
    load(fixture.ctx(), deflated_default_definitions());
    fixture.window(Vec2::new(900.0, 600.0));
    fixture.settle();
    fixture.hold(held);
    let from = from(&fixture);
    fixture.frame(vec![pointer::moved(from)]);
    fixture.frame_held(vec![pointer::press(from)]);
    fixture.frame(vec![pointer::moved(from + Vec2::new(40.0, 20.0))]);
    {
        let (items, boards) = &mut *document.borrow_mut();
        change(items, boards);
    }
    fixture.frame(vec![pointer::moved(from + Vec2::new(60.0, 30.0))]);
    fixture.frame_held(vec![pointer::release(from + Vec2::new(60.0, 30.0))]);
    fixture.frame(Vec::new());
    events.take()
}

/// The `Begin`s and the ends of the gestures in `events`, in order.
fn ends(events: &[ArtboardEvent]) -> Vec<&'static str> {
    fn end<T>(event: &EditEvent<T>) -> Option<&'static str> {
        match event {
            EditEvent::Begin { .. } => Some("begin"),
            EditEvent::Commit { .. } => Some("commit"),
            EditEvent::Cancel { reason: CancelReason::HostChanged, .. } => Some("cancel, host changed"),
            EditEvent::Cancel { .. } => Some("cancel"),
            _ => None,
        }
    }
    let of = |event: &ArtboardEvent| match event {
        ArtboardEvent::Move { event, .. } => end(event),
        ArtboardEvent::Resize { event, .. } | ArtboardEvent::Draw(event) => end(event),
        _ => None,
    };
    events.iter().filter_map(of).collect()
}

fn commits(event: &ArtboardEvent) -> bool {
    matches!(event, ArtboardEvent::Resize { event: EditEvent::Commit { .. }, .. })
}

/// A resize that began under one selected board still ends with its commit when the selection grows to two boards, which
/// have no handles, before the release.
#[trial]
fn a_resize_in_progress_ends_when_the_selection_grows() {
    let resizes = resize_through(|_, selected| selected.push(1));
    assert!(resizes.last().is_some_and(commits), "the release commits the resize: {resizes:?}");
}

/// A resize whose board is deleted or locked before the release ends in a cancel, never in a commit at its index.
#[trial]
fn a_resize_of_a_board_deleted_or_locked_meanwhile_is_cancelled() {
    let deleted = resize_through(|items, selected| {
        items.remove(0);
        selected.clear();
    });
    let locked = resize_through(|items, _| items[0].locked = true);
    for resizes in [deleted, locked] {
        assert!(!resizes.iter().any(commits), "nothing commits: {resizes:?}");
        assert!(matches!(resizes.last(), Some(ArtboardEvent::Resize { event: EditEvent::Cancel { .. }, .. })), "it is cancelled: {resizes:?}");
    }
}

const CANCELLED: [&str; 2] = ["begin", "cancel, host changed"];
const COMMITTED: [&str; 2] = ["begin", "commit"];

/// Two boards that share a name are told apart by their keys: when they change places during a resize, the other one is
/// not resized.
#[trial]
fn a_resize_ends_when_a_board_of_the_same_name_takes_the_index() {
    let mut boards = vec![ArtboardItem::new(SECOND, BOARD), ArtboardItem::new(SECOND, BOARD_TWO)];
    (boards[0].key, boards[1].key) = (Some(1), Some(2));
    let events = drag_through(ArtboardRules::PHOTOSHOP, Modifiers::NONE, boards, first_boards_edge, |items, _| items.swap(0, 1));
    assert!(events.iter().any(|event| matches!(event, ArtboardEvent::Resize { .. })), "a resize began: {events:?}");
    assert_eq!(ends(&events), CANCELLED, "{events:?}");
}

const THIRD: &str = "Third page";

/// Three boards with the keys 1 to 3, the last one beside the second.
fn three_boards() -> Vec<ArtboardItem> {
    let rects = [(NAME, BOARD), (SECOND, BOARD_TWO), (THIRD, Rect::new(450.0, 500.0, 650.0, 800.0))];
    let item = |(at, (name, rect)): (usize, (&str, Rect))| {
        let mut item = ArtboardItem::new(name, rect);
        item.key = Some(at as u64 + 1);
        item
    };
    rects.into_iter().enumerate().map(item).collect()
}

/// A move of a board by its name ends in one cancel when the app removes, locks or replaces the board during the drag,
/// and in one commit when the app changes what does not concern it.
#[trial]
fn a_move_ends_once_whatever_the_app_does_to_the_boards() {
    type Place = fn(&Fixture) -> Pos2;
    /// What the app does, where the drag begins, the board it moves, the change, and the events expected.
    type Case = (&'static str, Place, usize, Change, [&'static str; 2]);
    let second: Place = |fixture| second_name(fixture).center();
    let third: Place = |fixture| fixture.texts().iter().find(|text| text.text == THIRD).expect("the third board's name is drawn").rect.center();
    let cases: [Case; 9] = [
        ("a board of the same name without a key takes the index", second, 1, |items, _| items[1].key = None, CANCELLED),
        ("the board is removed and the next one takes its index", second, 1, |items, _| drop(items.remove(1)), CANCELLED),
        ("the last board is removed", third, 2, |items, _| drop(items.remove(2)), CANCELLED),
        ("a board before it is removed", third, 2, |items, _| drop(items.remove(0)), CANCELLED),
        ("the board is locked", second, 1, |items, _| items[1].locked = true, CANCELLED),
        ("the board changes places with the next one", second, 1, |items, _| items.swap(1, 2), CANCELLED),
        ("a board without a key takes the index", second, 1, |items, _| items[1] = ArtboardItem::new("Another page", items[1].rect), CANCELLED),
        (
            "another board loses its name and key and is locked",
            second,
            1,
            |items, _| {
                items[0].name.clear();
                (items[0].key, items[0].locked) = (None, true);
            },
            COMMITTED,
        ),
        ("the board gets another name", second, 1, |items, _| items[1].name = "Renamed".to_owned(), COMMITTED),
    ];
    for (name, from, index, change, expected) in cases {
        let events = drag_through(ArtboardRules::PHOTOSHOP, Modifiers::NONE, three_boards(), from, change);
        let moves = |event: &ArtboardEvent| matches!(event, ArtboardEvent::Move { indices, .. } if indices[..] == [index]);
        assert!(events.iter().any(moves), "{name}: the drag moves board {index}: {events:?}");
        assert_eq!(ends(&events), expected, "{name}: {events:?}");
    }
}

/// A drag whose board or content the app takes away goes on to its release when it does not change that board: a new
/// board is drawn, and a move whose board lost the pressed content still commits.
#[trial]
fn a_drag_goes_on_when_only_the_pressed_part_is_taken_away() {
    let inside: fn(&Fixture) -> Pos2 = |fixture| second_name(fixture).left_bottom() + Vec2::new(100.0, 60.0);
    let boards = || {
        let mut boards = vec![ArtboardItem::new(NAME, BOARD), ArtboardItem::new(SECOND, BOARD_TWO)];
        boards[1].content = vec![BOARD_TWO];
        boards
    };
    let drawn = drag_through(ArtboardRules::ILLUSTRATOR, Modifiers::SHIFT, boards(), inside, |items, _| drop(items.remove(1)));
    assert!(drawn.iter().any(|event| matches!(event, ArtboardEvent::Draw(_))), "a Shift-drag draws a board: {drawn:?}");
    assert_eq!(ends(&drawn), COMMITTED, "{drawn:?}");
    let moved = drag_through(ArtboardRules::PHOTOSHOP, Modifiers::NONE, boards(), inside, |items, _| items[1].content.clear());
    assert!(moved.iter().any(|event| matches!(event, ArtboardEvent::Move { .. })), "the content moves its board: {moved:?}");
    assert_eq!(ends(&moved), COMMITTED, "{moved:?}");
}
