//! What a canvas shows around its page at a screen point: the pasteboard and the pictures keep the shapes they
//! painted, and a sample tessellates and blends them at one pixel as the renderer does. So a sample follows whatever
//! was painted (the surround's pattern, a page's shadow, its border line, a picture's checkerboard and outline) with no
//! second description of it, and never sees what lies over the canvas: a tool's cursor, its sampling ring or a panel. A
//! picture's own pixels are in textures or in the app's paint: the app gives the one at the point, or the sample has no
//! colour there.

use super::raster::Reach;
use crate::primitives::{CheckerCells, SurroundTile, surround_tessellator};
use crate::runtime::memory::{sub, with_session};
use crate::style::SurroundLook;
use craft_behavior::kurbo::Point as Point64;
use egui::epaint::{ClippedShape, Tessellator, Vertex};
use egui::{Color32, Context, Id, Mesh, Pos2, Rect, Shape, TextureId, ViewportId};

/// What the pasteboard painted in a pass.
#[derive(Clone, Default)]
pub(super) struct Ground {
    /// The pieces of the pasteboard on screen: the canvas without the pages and the uncovered rects.
    pub quads: Vec<[Pos2; 4]>,
    /// The shapes that lie under the pictures, in paint order. The canvas's picture slot clips them to the canvas.
    pub below: Vec<Shape>,
    /// The shapes painted in place over the pictures, in paint order.
    pub over: Vec<ClippedShape>,
}

/// One thing a picture painted.
#[derive(Clone)]
pub(super) enum Piece {
    /// A plain shape: a band of the region's colour, or a line of the outline.
    Shape(Shape),
    /// The checkerboard over a convex quad.
    Checker { quad: [Pos2; 4], cells: CheckerCells },
    /// The picture's own pixels.
    Picture(Box<Reach>),
}

/// A piece and the clip it was painted with.
#[derive(Clone)]
pub(super) struct Painted {
    pub clip: Rect,
    pub piece: Piece,
}

/// Gives the premultiplied colour of a picture's pixel: the id of its display and a point of its document.
pub(super) type ReadPicture<'a> = &'a mut dyn FnMut(Id, Point64) -> Option<Color32>;

/// What one picture painted in a pass.
#[derive(Clone)]
pub(super) struct PaintedPicture {
    /// The display's id.
    pub id: Id,
    /// A corner of the view it painted through, which moves when a replay paints it at another place. `None` for a
    /// picture with nothing to show.
    pub corner: Option<Pos2>,
    /// It is in the canvas's picture slot, under what the pasteboard paints in place. Otherwise it is over the
    /// pasteboard.
    pub in_slot: bool,
    /// Its pieces, in paint order.
    pub pieces: Vec<Painted>,
}

/// A pass of one window: egui counts the passes of each window on its own.
type WindowPass = (ViewportId, u64);

fn running_pass(ctx: &Context) -> WindowPass {
    let viewport = ctx.viewport_id();
    (viewport, ctx.cumulative_pass_nr_for(viewport))
}

/// Whether what was painted in `painted` can still be on screen: its window is open and has had no whole pass since.
fn still_shown(ctx: &Context, (viewport, pass_nr): WindowPass) -> bool {
    ctx.cumulative_pass_nr_for(viewport).saturating_sub(pass_nr) <= 1
        && (viewport == ctx.viewport_id() || ctx.input(|input| input.raw.viewports.contains_key(&viewport)))
}

/// The shapes painted around the pages of one canvas.
#[derive(Clone, Default)]
struct DrawnSurround {
    ground: Ground,
    /// The pass `ground` was painted in; `None` while the canvas shows no pasteboard.
    ground_pass: Option<WindowPass>,
    /// The tile of the surround's pattern, the one texture the shapes can use.
    tile: Option<SurroundTile>,
    /// The pictures painted around the pasteboard, in paint order, all in the pass `pictures_pass`.
    pictures: Option<Vec<PaintedPicture>>,
    pictures_pass: Option<WindowPass>,
    /// The pictures of the paint before, which are still on screen while a tool runs between the pasteboard and the
    /// picture of a pass. A picture that a memoized view replays is taken from here.
    last_pictures: Option<Vec<PaintedPicture>>,
}

/// One painted thing of the surround, in paint order from the bottom.
#[derive(Clone, Copy)]
enum Seen<'a> {
    Shape(&'a Shape),
    Checker(&'a [Pos2; 4], &'a CheckerCells),
    Picture(Id, &'a Reach),
}

impl<'a> Seen<'a> {
    /// A piece of the picture `id`.
    fn of(id: Id, piece: &'a Piece) -> Self {
        match piece {
            Piece::Shape(shape) => Seen::Shape(shape),
            Piece::Checker { quad, cells } => Seen::Checker(quad, cells),
            Piece::Picture(reach) => Seen::Picture(id, reach),
        }
    }
}

impl DrawnSurround {
    /// The pasteboard paints in `pass`: the pictures painted so far are those of the paint before.
    fn start_ground(&mut self, pass: WindowPass) {
        self.ground_pass = Some(pass);
        // Pictures older than the pass before belong to a canvas that was not shown in between, and another window's to
        // a canvas that has moved: they are gone from the screen.
        let continuous = self.pictures_pass.is_some_and(|(viewport, pass_nr)| viewport == pass.0 && pass.1.saturating_sub(pass_nr) <= 1);
        let pictures = self.pictures.take();
        self.last_pictures = pictures.filter(|_| continuous);
    }

    /// The pictures painted so far in `pass`. Those of an earlier pass, which a canvas without a pasteboard never hands
    /// on, become the paint before.
    fn pictures_of(&mut self, pass: WindowPass) -> &mut Vec<PaintedPicture> {
        if self.pictures_pass.replace(pass) != Some(pass)
            && let Some(pictures) = self.pictures.take()
        {
            self.last_pictures = Some(pictures);
        }
        self.pictures.get_or_insert_default()
    }

    /// What lies at `at` that is on screen, from the bottom up; `None` where the pasteboard does not show.
    fn seen_at(&self, ctx: &Context, at: Pos2) -> Option<impl Iterator<Item = Seen<'_>>> {
        // The ground of this pass or of the one before (a sample taken before the canvas body); an older one is no longer
        // on screen, as the canvas stopped being shown or its window closed.
        let painted = self.ground_pass.filter(|&painted| still_shown(ctx, painted))?;
        if !self.ground.quads.iter().any(|quad| holds(quad, at)) {
            return None;
        }
        // In the pasteboard's own pass, until the body ends, the picture may still be to come: what it showed last is on
        // screen. The pass is that of the canvas's window, whichever window asks.
        let last = self.last_pictures.as_ref().filter(|_| painted.1 == ctx.cumulative_pass_nr_for(painted.0));
        let pictures = self.pictures.as_ref().or(last);
        let of = move |in_slot: bool| {
            let pictures = pictures.into_iter().flatten().filter(move |picture| picture.in_slot == in_slot);
            let pieces = pictures.flat_map(|picture| picture.pieces.iter().map(move |painted| (picture.id, painted)));
            pieces.filter(move |(_, painted)| painted.clip.contains(at)).map(|(id, painted)| Seen::of(id, &painted.piece))
        };
        let over = self.ground.over.iter().filter(move |clipped| clipped.clip_rect.contains(at)).map(|clipped| Seen::Shape(&clipped.shape));
        let below = self.ground.below.iter().map(Seen::Shape);
        Some(below.chain(of(true)).chain(over).chain(of(false)))
    }
}

fn with_drawn<R>(ctx: &Context, canvas: Id, f: impl FnOnce(&mut DrawnSurround) -> R) -> R {
    with_session(ctx, sub(canvas, "drawn-surround"), f)
}

/// Keeps `ground`, what the pasteboard of `canvas` painted in this pass with the surround `look`.
pub(super) fn keep_ground(ctx: &Context, canvas: Id, ground: Ground, look: &SurroundLook) {
    let tile = SurroundTile::of(ctx, look);
    let pass = running_pass(ctx);
    note_ground(ctx, canvas, first_corner(&ground));
    with_drawn(ctx, canvas, |drawn| {
        drawn.ground = ground;
        drawn.tile = tile;
        drawn.start_ground(pass);
    });
}

/// A memoized view around the pasteboard repeats its paint in the passes it replays, without running the pasteboard.
fn note_ground(ctx: &Context, canvas: Id, corner: Option<Pos2>) {
    crate::runtime::journal(ctx, || (canvas, corner), |ctx, &(canvas, corner)| keep_replayed(ctx, canvas, corner));
}

fn first_corner(ground: &Ground) -> Option<Pos2> {
    ground.quads.first().map(|&[corner, ..]| corner)
}

/// Keeps what the pasteboard of `canvas` last painted as painted in this pass too, for a replay. `corner` is the ground's
/// first corner where the replay paints it: a replay at another place leaves the kept shapes, which are no longer where
/// they were. The pictures are kept by their own replays.
fn keep_replayed(ctx: &Context, canvas: Id, corner: Option<Pos2>) {
    note_ground(ctx, canvas, corner);
    let pass = running_pass(ctx);
    with_drawn(ctx, canvas, |drawn| {
        if drawn.ground_pass.is_some_and(|painted| painted != pass) && first_corner(&drawn.ground) == corner {
            drawn.start_ground(pass);
        }
    });
}

/// Keeps what a picture on `canvas` painted, after the pictures kept before it in this pass. A picture that painted
/// nothing still counts: what it showed in the paint before is gone.
pub(super) fn keep_picture(ctx: &Context, canvas: Id, picture: PaintedPicture) {
    let pass = running_pass(ctx);
    note_picture(ctx, canvas, picture.id, picture.corner);
    with_drawn(ctx, canvas, |drawn| drawn.pictures_of(pass).push(picture));
}

/// A memoized view around the picture `id` repeats its paint in the passes it replays, without running the picture.
fn note_picture(ctx: &Context, canvas: Id, id: Id, corner: Option<Pos2>) {
    crate::runtime::journal(ctx, || (canvas, id, corner), |ctx, &(canvas, id, corner)| keep_replayed_picture(ctx, canvas, id, corner));
}

/// Keeps what the picture `id` painted in the paint before as painted in this pass too, for a replay that paints it with
/// `corner`; at another place it is left out, as in [`keep_replayed`].
fn keep_replayed_picture(ctx: &Context, canvas: Id, id: Id, corner: Option<Pos2>) {
    note_picture(ctx, canvas, id, corner);
    let pass = running_pass(ctx);
    with_drawn(ctx, canvas, |drawn| {
        drawn.pictures_of(pass);
        let Some(last) = &mut drawn.last_pictures else { return };
        if let Some(at) = last.iter().position(|picture| picture.id == id && picture.corner == corner) {
            let picture = last.remove(at);
            drawn.pictures.get_or_insert_default().push(picture);
        }
    });
}

/// The body of `canvas` has painted in this pass: a pasteboard or a picture that did not paint in it is off the screen.
pub(super) fn end_body(ctx: &Context, canvas: Id) {
    let pass = Some(running_pass(ctx));
    with_drawn(ctx, canvas, |drawn| {
        if drawn.ground_pass != pass {
            drawn.ground_pass = None;
            drawn.ground = Ground::default();
        }
        if drawn.pictures_pass != pass {
            drawn.last_pictures = None;
        }
    });
}

/// The colour drawn around the pages of `canvas` at `pos`, with the pixels of the pictures there from `picture`; see
/// [`CanvasSpace::surround_color_at`](super::CanvasSpace::surround_color_at) and
/// [`CanvasSpace::surround_color_with`](super::CanvasSpace::surround_color_with).
pub(super) fn color_at(ctx: &Context, canvas: Id, pos: Pos2, pixels_per_point: f32, picture: Option<ReadPicture<'_>>) -> Option<Color32> {
    if !(pos.is_finite() && pixels_per_point.is_finite() && pixels_per_point > 0.0) {
        return None;
    }
    // The renderer shades a pixel at its centre.
    let centre = |v: f32| ((v * pixels_per_point).floor() + 0.5) / pixels_per_point;
    let at = Pos2::new(centre(pos.x), centre(pos.y));
    // The app's function runs while the kept shapes are not in use, so it can use the context. `None` without one.
    let mut pixels = match picture {
        None => None,
        Some(read) => {
            let points: Vec<(Id, Point64)> = with_drawn(ctx, canvas, |drawn| {
                let shown = drawn.seen_at(ctx, at)?.filter_map(|seen| match seen {
                    Seen::Picture(id, reach) => Some(reach.pixels_at(at).into_iter().map(move |point| (id, point))),
                    _ => None,
                });
                Some(shown.flatten().collect())
            })?;
            Some(points.into_iter().map(|(id, point)| read(id, point)).collect::<Vec<_>>().into_iter())
        }
    };
    let mut tessellator = surround_tessellator(ctx, pixels_per_point);
    with_drawn(ctx, canvas, |drawn| {
        let mut sample = Sample { color: Color32::TRANSPARENT, known: true };
        for seen in drawn.seen_at(ctx, at)? {
            match seen {
                Seen::Shape(shape) => blend(shape, &mut tessellator, drawn.tile.as_ref(), at, &mut sample),
                Seen::Checker(quad, cells) => {
                    if holds(quad, at) {
                        sample.over(cells.color_at(at).to_array().map(f32::from));
                    }
                }
                Seen::Picture(_, reach) => {
                    for _ in reach.pixels_at(at) {
                        match &mut pixels {
                            Some(pixels) => match pixels.next().flatten() {
                                Some(pixel) => sample.over(pixel.to_array().map(f32::from)),
                                None => sample.known = false,
                            },
                            None => sample.known &= !reach.past_document(at),
                        }
                    }
                }
            }
        }
        (sample.known && sample.color.is_opaque()).then_some(sample.color)
    })
}

/// Whether the convex `quad` holds `at`.
fn holds(&[a, b, c, d]: &[Pos2; 4], at: Pos2) -> bool {
    weights([a, b, c], at).or_else(|| weights([a, c, d], at)).is_some()
}

/// The colour of a sample while its shapes are blended, from the bottom up.
struct Sample {
    color: Color32,
    /// Whether everything that shows in `color` is known: not where a texture with unknown pixels lies on top.
    known: bool,
}

impl Sample {
    /// Blends the premultiplied `source`, 0 to 255 each, over the colour, in the frame buffer's eight bits. An opaque one
    /// hides what was unknown.
    fn over(&mut self, source: [f32; 4]) {
        let under = 1.0 - source[3] / 255.0;
        let over = |source: f32, below: u8| (source + f32::from(below) * under).round().clamp(0.0, 255.0) as u8;
        let below = self.color;
        self.color = Color32::from_rgba_premultiplied(
            over(source[0], below.r()),
            over(source[1], below.g()),
            over(source[2], below.b()),
            over(source[3], below.a()),
        );
        self.known |= source[3].round() >= 255.0;
    }
}

/// Blends `shape` over `sample` at `at`. A texture other than the surround's leaves the colour unknown there.
fn blend(shape: &Shape, tessellator: &mut Tessellator, tile: Option<&SurroundTile>, at: Pos2, sample: &mut Sample) {
    match shape {
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| blend(shape, tessellator, tile, at, sample)),
        Shape::Mesh(mesh) => blend_mesh(mesh, tile, at, sample),
        // A page's name is not part of the surround, and the tessellator takes no callback or replayed chunk.
        Shape::Noop | Shape::Text(_) | Shape::Callback(_) | Shape::PaintChunk(_) => {}
        shape => {
            let mut mesh = Mesh::default();
            tessellator.tessellate_shape(shape.clone(), &mut mesh);
            blend_mesh(&mesh, tile, at, sample);
        }
    }
}

fn blend_mesh(mesh: &Mesh, tile: Option<&SurroundTile>, at: Pos2, sample: &mut Sample) {
    for triangle in mesh.indices.as_chunks::<3>().0 {
        let [Some(a), Some(b), Some(c)] = triangle.map(|index| mesh.vertices.get(index as usize)) else { continue };
        let Some(weights) = weights([a.pos, b.pos, c.pos], at) else { continue };
        let mix = |channel: fn(&Vertex) -> f32| [a, b, c].into_iter().zip(weights).map(|(vertex, weight)| channel(vertex) * weight).sum::<f32>();
        let mut source =
            [mix(|v| f32::from(v.color.r())), mix(|v| f32::from(v.color.g())), mix(|v| f32::from(v.color.b())), mix(|v| f32::from(v.color.a()))];
        // egui's own texture holds the white texel plain shapes are filled with.
        if mesh.texture_id != TextureId::default() {
            let Some(tile) = tile.filter(|tile| tile.texture() == mesh.texture_id) else {
                sample.known = false;
                continue;
            };
            let texel = tile.texel(Pos2::new(mix(|v| v.uv.x), mix(|v| v.uv.y)));
            for (value, texel) in source.iter_mut().zip(texel) {
                *value *= texel;
            }
        }
        sample.over(source);
    }
}

/// The barycentric weights of `at` in the triangle `corners`, or `None` outside it. A point on an edge two triangles
/// share lies in exactly one of them, so a translucent mesh is blended once there.
pub(super) fn weights(corners: [Pos2; 3], at: Pos2) -> Option<[f32; 3]> {
    let [a, b, c] = corners.map(|corner| [f64::from(corner.x), f64::from(corner.y)]);
    let p = [f64::from(at.x), f64::from(at.y)];
    let cross = |from: [f64; 2], to: [f64; 2], p: [f64; 2]| (to[0] - from[0]) * (p[1] - from[1]) - (to[1] - from[1]) * (p[0] - from[0]);
    let area = cross(a, b, c);
    if !area.is_normal() {
        return None;
    }
    let side = area.signum();
    let weigh = |from: [f64; 2], to: [f64; 2]| {
        let value = cross(from, to, p) * side;
        let (dx, dy) = ((to[0] - from[0]) * side, (to[1] - from[1]) * side);
        let inside = value > 0.0 || (value == 0.0 && (dy > 0.0 || (dy == 0.0 && dx < 0.0)));
        inside.then_some((value / area.abs()) as f32)
    };
    Some([weigh(b, c)?, weigh(c, a)?, weigh(a, b)?])
}
