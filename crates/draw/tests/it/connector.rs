//! The Connector tool, its handles and its bar. The view maps one document unit to one screen point.

use craft_behavior::kurbo::{Point, Rect};
use craft_behavior::{CanvasView, PartKey};
use craft_draw::geometry::connector::{ConnectionSide, Routing};
use craft_draw::ui::connector::{ConnectionTarget, ConnectorEnd, ConnectorHandles, ConnectorItem, ConnectorTool};
use craft_ui::canvas::Canvas;
use craft_ui::contract::{Bind, Show as _, ShowContainer as _};
use craft_ui::testing::{Fixture, ToolFixture, trial};
use egui::{Id, Key, Modifiers};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const A: Rect = Rect::new(20.0, 100.0, 100.0, 200.0);

fn target(id: u64, rect: Rect) -> ConnectionTarget {
    ConnectionTarget::new(id, rect)
}

/// Three boxes: A (1) on the left, B (2) on the right at the same height, C (3) above A's right.
fn boxes() -> Vec<ConnectionTarget> {
    vec![target(1, A), target(2, Rect::new(250.0, 100.0, 330.0, 200.0)), target(3, Rect::new(150.0, 20.0, 200.0, 60.0))]
}

/// The view of a canvas filling `room`, with its middle at the document's middle.
fn room_view(room: egui::Rect) -> CanvasView {
    CanvasView::new(room, Point::new(f64::from(room.width()) / 2.0, f64::from(room.height()) / 2.0), 1.0)
}

fn tool(targets: Vec<ConnectionTarget>) -> ConnectorTool {
    let mut tool = ConnectorTool::new();
    tool.targets(&targets);
    tool
}

#[trial]
fn the_connector_tool_owes_the_canvas_what_every_tool_owes() {
    ToolFixture::with_view("Connector", tool(boxes()), room_view, |_, _| {}).check();
}

/// Arrows that bring an end back to the object it is attached to are no edit and report nothing, and an arrow alone is one
/// edit.
#[trial]
fn arrows_that_cancel_out_in_one_frame_leave_an_end_attached() {
    let glued = |target| ConnectorEnd::glued(target, ConnectionSide::Auto);
    let item = Rc::new(RefCell::new(ConnectorItem::new(9, glued(1), glued(2), Routing::Straight)));
    let (id, reports) = (Rc::new(Cell::new(Id::NULL)), Rc::new(Cell::new((0, 0))));
    let (shown, owner, count) = (Rc::clone(&item), Rc::clone(&id), Rc::clone(&reports));
    let targets = boxes();
    let mut fixture = Fixture::new(move |ui| {
        let view = room_view(ui.available_rect_before_wrap());
        let mut item = shown.borrow_mut();
        let canvas = Canvas::new("Document")
            .view(view)
            .show(ui, |ui, body| ConnectorHandles::new("Connector", Bind::bound(&mut *item), &targets).show_at(ui, body.rect));
        let Some(out) = canvas.inner else { return };
        owner.set(out.edit.response.id);
        let (edits, events) = count.get();
        count.set((edits + out.edit.events.len(), events + usize::from(out.event.is_some())));
    });
    fixture.settle();
    let end = fixture.part_rect(id.get(), PartKey::new("end").at(1)).expect("the finish end").center();
    fixture.click_at(end).settle();
    reports.set((0, 0));
    let (press, release) = (craft_ui::testing::input::key_press, craft_ui::testing::focus::key_release);
    let tap = |key| [press(key, Modifiers::NONE), release(key, Modifiers::NONE)];
    fixture.frame([Key::ArrowRight, Key::ArrowLeft].into_iter().flat_map(tap).collect()).settle();
    assert_eq!((item.borrow().to, reports.get()), (glued(2), (0, 0)));
    fixture.frame(tap(Key::ArrowRight).to_vec()).settle();
    assert_eq!((item.borrow().to, reports.get()), (glued(3), (1, 1)));
}

/// Arrows that bring a bend back in one frame are no edit and report nothing, also in a turned view, where the four steps
/// can add up to a rounding error, and an arrow alone is one edit.
#[trial]
fn arrows_that_cancel_out_in_one_frame_leave_a_bend_as_it_was() {
    let (press, release) = (craft_ui::testing::input::key_press, craft_ui::testing::focus::key_release);
    let tap = |key| [press(key, Modifiers::NONE), release(key, Modifiers::NONE)];
    for degrees in [0.0, 10.0, 20.0, 30.0, 40.0] {
        let glued = |target| ConnectorEnd::glued(target, ConnectionSide::Auto);
        let start = ConnectorItem::new(9, glued(1), glued(2), Routing::Curved);
        let item = Rc::new(RefCell::new(start.clone()));
        let (id, reports) = (Rc::new(Cell::new(Id::NULL)), Rc::new(Cell::new((0, 0))));
        let (shown, owner, count) = (Rc::clone(&item), Rc::clone(&id), Rc::clone(&reports));
        let targets = boxes();
        let mut fixture = Fixture::new(move |ui| {
            let view = room_view(ui.available_rect_before_wrap()).rotation(degrees);
            let mut item = shown.borrow_mut();
            let canvas = Canvas::new("Document")
                .view(view)
                .show(ui, |ui, body| ConnectorHandles::new("Connector", Bind::bound(&mut *item), &targets).show_at(ui, body.rect));
            let Some(out) = canvas.inner else { return };
            owner.set(out.edit.response.id);
            let (edits, events) = count.get();
            count.set((edits + out.edit.events.len(), events + usize::from(out.event.is_some())));
        });
        fixture.settle();
        let bend = (0..4).find_map(|portion| fixture.part_rect(id.get(), PartKey::new("bend").at(portion))).expect("a bend").center();
        fixture.click_at(bend).settle();
        reports.set((0, 0));
        let keys = [Key::ArrowRight, Key::ArrowUp, Key::ArrowLeft, Key::ArrowDown];
        fixture.frame(keys.into_iter().flat_map(tap).collect()).settle();
        assert_eq!((&*item.borrow(), reports.get()), (&start, (0, 0)), "{degrees} degrees");
        fixture.frame(tap(Key::ArrowRight).to_vec()).settle();
        assert_eq!(reports.get(), (1, 1), "{degrees} degrees");
    }
}
