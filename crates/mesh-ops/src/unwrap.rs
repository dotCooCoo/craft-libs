//! Automatic UV unwrapping for meshes imported without texture coordinates.
//!
//! Triangles are grouped into charts by flood fill across shared (welded) edges while each face
//! normal stays within 60° of the chart's seed face, so every chart is a height field over its
//! seed plane and projects onto it without flipping. Charts are rotated to their principal axes
//! and shelf-packed per material into 0..1 with one uniform scale, so texel density is the same
//! everywhere within a material.

use std::collections::{HashMap, VecDeque};

use glam::{DVec2, DVec3, Vec2, Vec3};

use crate::{Limits, Mesh, MeshOpsError, Result, check_limit, reserved, try_filled, try_vec};

/// Faces of a chart stay within this angle of the seed face normal (cos 60°).
const CHART_COS: f32 = 0.5;
/// Packing never goes beyond this virtual resolution (texels per side).
const MAX_PACK_RES: f32 = 65_536.0;
/// Bounds within this magnitude, with a diagonal of at least [`PLAIN_WELD_DIAGONAL`], are welded
/// in `f32`. Larger and smaller ones are welded in `f64`, where the diagonal and the grid cell
/// neither overflow nor round to zero.
const PLAIN_WELD_MAGNITUDE: f32 = 1e9;
const PLAIN_WELD_DIAGONAL: f32 = 1e-6;

/// Welded vertex id per vertex: vertices at the same position (snapped to a grid of 1e-6 of
/// the bounding diagonal) share an id. Ids are dense, in order of first appearance. The grid
/// comes from the finite positions only. The id list and the lookup table are reserved up front,
/// and a reservation that fails is [`MeshOpsError::OutOfMemory`].
pub fn weld_ids(positions: &[Vec3]) -> Result<Vec<u32>> {
    let (lo, hi) = positions
        .iter()
        .filter(|p| p.is_finite())
        .fold(None, |b: Option<(Vec3, Vec3)>, p| Some(b.map_or((*p, *p), |(lo, hi)| (lo.min(*p), hi.max(*p)))))
        .unwrap_or((Vec3::ZERO, Vec3::ZERO));
    let plain = lo.abs().max(hi.abs()).max_element() <= PLAIN_WELD_MAGNITUDE && (lo == hi || (hi - lo).length() >= PLAIN_WELD_DIAGONAL);
    let cell = ((hi - lo).length() * 1e-6).max(1e-12);
    let (wide_lo, wide_cell) = (lo.as_dvec3(), (hi.as_dvec3() - lo.as_dvec3()).length() * 1e-6);
    let mut map: HashMap<[i64; 3], u32> = HashMap::new();
    reserved(map.try_reserve(positions.len()), "welded vertex table")?;
    let mut ids = try_vec(positions.len(), "welded vertex ids")?;
    ids.extend(positions.iter().map(|p| {
        let key = if plain {
            let q = ((*p - lo) / cell).round();
            [q.x as i64, q.y as i64, q.z as i64]
        } else {
            // A zero cell (every finite position the same) divides 0 by 0; NaN casts to 0.
            let q = ((p.as_dvec3() - wide_lo) / wide_cell).round();
            [q.x as i64, q.y as i64, q.z as i64]
        };
        let next = map.len() as u32;
        *map.entry(key).or_insert(next)
    }));
    Ok(ids)
}

/// True when the mesh has triangles and every one of them has two corners at the same position.
/// MikkTSpace (and so [`Mesh::compute_tangents`]) crashes on such meshes, so callers reject them.
pub fn all_triangles_degenerate(mesh: &Mesh) -> bool {
    let p = |i: &u32| mesh.positions.get(*i as usize);
    !mesh.indices.is_empty()
        && mesh.indices.chunks(3).all(|t| match t {
            [a, b, c] => p(a) == p(b) || p(a) == p(c) || p(b) == p(c),
            _ => true,
        })
}

struct Chart {
    material: usize,
    /// The seed face's first corner: projections are taken relative to it, in `f64`, so they
    /// keep the chart's own detail wherever the chart lies.
    origin: DVec3,
    /// Projection basis (right-handed with the seed normal).
    t: DVec3,
    b: DVec3,
    /// Rotation to the chart's principal axes (cos, sin).
    rot: DVec2,
    /// Bounds of the rotated chart. Charts are measured and packed in `f64`, where the extent of
    /// any chart of finite `f32` positions and the scale that packs it neither overflow nor round
    /// to zero.
    lo: DVec2,
    hi: DVec2,
    /// Texel offset of the chart's packed rectangle.
    offset: DVec2,
}

impl Chart {
    fn local(&self, p: Vec3) -> DVec2 {
        let d = p.as_dvec3() - self.origin;
        let q = DVec2::new(d.dot(self.t), d.dot(self.b));
        DVec2::new(q.x * self.rot.x - q.y * self.rot.y, q.x * self.rot.y + q.y * self.rot.x)
    }
    fn size(&self) -> DVec2 {
        (self.hi - self.lo).max(DVec2::ZERO)
    }
}

/// A face whose projected bounds cover more grid cells than this is compared with every face of
/// the chart instead of being entered in the grid.
const MAX_GRID_CELLS: i64 = 64;
/// Face pairs the overlap test may compare: this many per input face, plus [`OVERLAP_PAIRS_BASE`].
/// Once they are used up, a face joins no chart but its own, which keeps the layout free of
/// overlaps at the cost of more charts.
const OVERLAP_PAIRS_PER_FACE: usize = 256;
const OVERLAP_PAIRS_BASE: usize = 1 << 20;

/// A face projected onto its chart's plane, in `f64`: corners that are equal in `f32` project to
/// equal points, and the rounding of a projection stays far below the spacing of `f32` input.
type Flat = [DVec2; 3];

/// The overlap test of the chart being grown: a grid of square cells, each listing the faces
/// whose projected bounds touch it. The cell side is the median longest edge of the mesh's
/// faces.
struct Overlap {
    cell: f64,
    grid: HashMap<(i64, i64), Vec<u32>>,
    /// The projection of each face, set when the face is added to its chart.
    projected: Vec<Flat>,
    /// Faces of the current chart, and those of them that are not in the grid.
    members: Vec<u32>,
    large: Vec<u32>,
    pairs_left: usize,
}

impl Overlap {
    /// The test for a mesh of `n` faces whose corners `corners` gives.
    fn new(n: usize, corners: impl Fn(usize) -> [Vec3; 3]) -> Result<Overlap> {
        let mut longest = try_vec(n, "UV charts")?;
        for t in 0..n {
            let [a, b, c] = corners(t).map(|p| p.as_dvec3());
            let l = (b - a).length().max((c - b).length()).max((a - c).length());
            if l > 0.0 && l.is_finite() {
                longest.push(l);
            }
        }
        let middle = longest.len() / 2;
        let cell = if longest.is_empty() { 1.0 } else { *longest.select_nth_unstable_by(middle, f64::total_cmp).1 };
        Ok(Overlap {
            cell,
            grid: HashMap::new(),
            projected: try_filled(n, [DVec2::ZERO; 3], "UV charts")?,
            members: Vec::new(),
            large: Vec::new(),
            pairs_left: OVERLAP_PAIRS_BASE.saturating_add(n.saturating_mul(OVERLAP_PAIRS_PER_FACE)),
        })
    }

    /// Empty the grid for the next chart. A large grid is dropped rather than cleared, so that
    /// many small charts after one large one do not each pay for its capacity.
    fn start_chart(&mut self) {
        if self.grid.capacity() > 4096 {
            self.grid = HashMap::new();
        } else {
            self.grid.clear();
        }
        self.members.clear();
        self.large.clear();
    }

    /// Whether the projected face has an interior. One without area cannot cover a texel that
    /// another face covers.
    fn has_area(tri: &Flat) -> bool {
        height(tri) > 0.0
    }

    /// The grid cells the projected bounds cover: first and last column and row.
    fn cells(&self, tri: &Flat) -> [i64; 4] {
        let (lo, hi) = (tri[0].min(tri[1]).min(tri[2]), tri[0].max(tri[1]).max(tri[2]));
        // `as` saturates, so far-away bounds give the extreme cells.
        [(lo.x / self.cell).floor() as i64, (lo.y / self.cell).floor() as i64, (hi.x / self.cell).floor() as i64, (hi.y / self.cell).floor() as i64]
    }

    fn cell_count([x0, y0, x1, y1]: [i64; 4]) -> i64 {
        x1.saturating_sub(x0).saturating_add(1).saturating_mul(y1.saturating_sub(y0).saturating_add(1))
    }

    /// Whether a face with this projection can join the current chart: its interior overlaps
    /// none of the chart's faces. False when the comparisons allowed are used up.
    fn fits(&mut self, tri: &Flat) -> bool {
        if !Self::has_area(tri) {
            return true;
        }
        let cells = self.cells(tri);
        let (projected, pairs_left) = (&self.projected, &mut self.pairs_left);
        let mut clear = |ids: &[u32]| {
            ids.iter().all(|&id| {
                if *pairs_left == 0 {
                    return false;
                }
                *pairs_left -= 1;
                projected.get(id as usize).is_none_or(|other| !interiors_overlap(tri, other))
            })
        };
        if Self::cell_count(cells) > MAX_GRID_CELLS {
            return clear(&self.members);
        }
        let [x0, y0, x1, y1] = cells;
        if !clear(&self.large) {
            return false;
        }
        for x in x0..=x1 {
            for y in y0..=y1 {
                if let Some(ids) = self.grid.get(&(x, y))
                    && !clear(ids)
                {
                    return false;
                }
            }
        }
        true
    }

    /// Add face `face` with this projection to the current chart.
    fn add(&mut self, face: usize, tri: Flat) -> Result<()> {
        if let Some(slot) = self.projected.get_mut(face) {
            *slot = tri;
        }
        if !Self::has_area(&tri) {
            return Ok(());
        }
        let id = face as u32;
        reserved(self.members.try_reserve(1), "UV charts")?;
        self.members.push(id);
        let cells = self.cells(&tri);
        if Self::cell_count(cells) > MAX_GRID_CELLS {
            reserved(self.large.try_reserve(1), "UV charts")?;
            self.large.push(id);
            return Ok(());
        }
        let [x0, y0, x1, y1] = cells;
        for x in x0..=x1 {
            for y in y0..=y1 {
                if !self.grid.contains_key(&(x, y)) {
                    reserved(self.grid.try_reserve(1), "UV charts")?;
                }
                let ids = self.grid.entry((x, y)).or_default();
                reserved(ids.try_reserve(1), "UV charts")?;
                ids.push(id);
            }
        }
        Ok(())
    }
}

/// The smallest height of a triangle: twice its area over its longest edge. 0 for a triangle
/// without area.
fn height(t: &Flat) -> f64 {
    let longest = (t[1] - t[0]).length().max((t[2] - t[1]).length()).max((t[0] - t[2]).length());
    let twice_area = (t[1] - t[0]).perp_dot(t[2] - t[0]).abs();
    if longest > 0.0 { twice_area / longest } else { 0.0 }
}

/// Whether the interiors of two triangles in a plane overlap: no edge direction of either
/// separates them (separating axis test). Faces that share an edge or a corner have that edge
/// or corner at the same projected points, so their spans meet with no overlap but the `f64`
/// rounding of the projections on an axis: spans that overlap by no more than that rounding at
/// the coordinates' magnitude only touch, and any larger overlap, however thin, is an overlap.
fn interiors_overlap(a: &Flat, b: &Flat) -> bool {
    let magnitude = a.iter().chain(b).map(|p| p.abs().max_element()).fold(0.0f64, f64::max);
    let tol = 16.0 * f64::EPSILON * magnitude;
    let span = |t: &Flat, axis: DVec2| t.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p.dot(axis)), hi.max(p.dot(axis))));
    for tri in [a, b] {
        for k in 0..3 {
            let Some(axis) = (tri[(k + 1) % 3] - tri[k]).perp().try_normalize() else { continue };
            let ((a_lo, a_hi), (b_lo, b_hi)) = (span(a, axis), span(b, axis));
            if a_hi <= b_lo + tol || b_hi <= a_lo + tol {
                return false;
            }
        }
    }
    true
}

/// Replace the UVs of `mesh` with an automatic non-overlapping layout: each material gets its
/// own 0..1 space with charts at least `padding_texels` (minimum 1, which a NaN counts as) away
/// from each other and the borders at `resolution`. Below a resolution of 16 the charts are
/// packed at 16 texels, with the padding still measured at `resolution`. A `resolution` of 0 is
/// an error. A layout that cannot fit with the requested padding returns an error.
/// An initial resolution above 65,536 texels per side is an error before the mesh changes.
/// Vertices are split at chart borders; tangents are recomputed.
/// Returns the number of charts. A mesh that fails the checks (indices, submesh ranges and
/// materials, every triangle in a submesh, no triangle in submeshes of two materials, finite
/// positions, finite normals and colors when it has them, at least one
/// triangle that is not degenerate, and the default [`Limits`]) is
/// left unchanged, as is one whose layout runs out of memory or gives a face with area no area
/// in the stored UVs. Running out of memory for the tangents comes after the new layout is in
/// place, and leaves the mesh with the new layout and no tangents.
pub fn auto_unwrap(mesh: &mut Mesh, padding_texels: f32, resolution: u32) -> Result<usize> {
    let (charts, _) = unwrap_core(mesh, padding_texels, resolution, &Limits::default())?;
    // The old tangents belong to the old vertices.
    mesh.tangents = Vec::new();
    mesh.try_compute_tangents()?;
    mesh.validate()?;
    Ok(charts)
}

/// [`auto_unwrap`] without the tangents and the final check: returns the chart count and, per
/// new vertex, the old vertex it copies. The input's vertices over [`Limits::max_vertices`], its
/// triangles over [`Limits::max_unwrap_triangles`], or the triangles its submeshes list (a
/// triangle in two submeshes counts twice) over the same limit, are an error before any work.
/// More than `max_vertices` new vertices is an error too; the rebuilt arrays stop growing at
/// most three vertices past it.
pub(crate) fn unwrap_core(mesh: &mut Mesh, padding_texels: f32, resolution: u32, limits: &Limits) -> Result<(usize, Vec<u32>)> {
    if resolution == 0 {
        return Err(MeshOpsError::Invalid("UV resolution must be at least 1 texel".into()));
    }
    if resolution > MAX_PACK_RES as u32 {
        return Err(MeshOpsError::Invalid("UV packing resolution exceeds 65536 texels per side".into()));
    }
    check_limit("vertex count", mesh.positions.len(), limits.max_vertices)?;
    check_limit("triangle count", mesh.triangle_count(), limits.max_unwrap_triangles)?;
    let listed = mesh.submeshes.iter().fold(0u64, |sum, s| sum.saturating_add(u64::from(s.count / 3)));
    if listed > limits.max_unwrap_triangles as u64 {
        return Err(MeshOpsError::TooLarge { what: "submesh triangle count", got: listed, limit: limits.max_unwrap_triangles as u64 });
    }
    mesh.validate_indices()?;
    if mesh.positions.iter().any(|p| !p.is_finite()) {
        return Err(MeshOpsError::Invalid("mesh has non-finite positions".into()));
    }
    if all_triangles_degenerate(mesh) {
        return Err(MeshOpsError::Invalid("every triangle of the mesh is degenerate".into()));
    }
    // Kept apart from the mesh until the layout is packed, so an error leaves the mesh as it was.
    let computed_normals = if mesh.normals.len() != mesh.positions.len() { Some(mesh.smooth_normals()?) } else { None };
    let old_normals = computed_normals.as_deref().unwrap_or(&mesh.normals);
    let n = mesh.triangle_count();
    let weld = weld_ids(&mesh.positions)?;
    let original = |v: usize| mesh.positions.get(v).copied().unwrap_or_default();
    let wid = |v: usize| weld.get(v).copied().unwrap_or(u32::MAX);

    // Face normals (None for degenerate faces) and materials. The cross products are taken in
    // `f64` from the positions as given, as the mesh's face normals take them, so a small face
    // far from the origin keeps its plane and a thin face keeps its side.
    let mut normal: Vec<Option<Vec3>> = try_vec(n, "unwrap faces")?;
    let mut area = try_vec(n, "unwrap faces")?;
    for t in 0..n {
        let [a, b, c] = mesh.tri(t).unwrap_or([0; 3]).map(|v| original(v).as_dvec3());
        let cr = crate::mesh::face_cross(a, b, c);
        area.push(cr.length() * 0.5);
        normal.push(cr.try_normalize().map(|n| n.as_vec3()));
    }
    // Each material is packed into its own 0..1 square, so a triangle that submeshes of two
    // materials list would be laid out over another chart of one of them. Every triangle must be
    // listed by a submesh.
    let mut material = try_filled(n, usize::MAX, "unwrap faces")?;
    for s in &mesh.submeshes {
        // Checked by validate_indices: whole triangles inside the index buffer.
        let end = (u64::from(s.start) + u64::from(s.count)) / 3;
        for t in (s.start / 3) as usize..(end as usize).min(n) {
            if let Some(m) = material.get_mut(t) {
                if *m != usize::MAX && *m != s.material {
                    return Err(MeshOpsError::Invalid(format!("triangle {t} is in submeshes of materials {} and {}", *m, s.material)));
                }
                *m = s.material;
            }
        }
    }
    if material.contains(&usize::MAX) {
        return Err(MeshOpsError::Invalid("submeshes do not cover every triangle".into()));
    }
    // Exact signs: a mesh whose triangles are all collinear has no face to project a chart onto.
    if n > 0 && normal.iter().all(Option::is_none) {
        return Err(MeshOpsError::Invalid("every triangle of the mesh is degenerate".into()));
    }

    // Manifold edge adjacency over welded vertices: edge → (face, face, count). There are at
    // most three edges per face, so the map does not grow past what is reserved here.
    let mut edges: HashMap<(u32, u32), (u32, u32, u8)> = HashMap::new();
    reserved(edges.try_reserve(n.saturating_mul(3)), "unwrap edges")?;
    let tri_edges = |t: usize| -> [(u32, u32); 3] {
        let [a, b, c] = mesh.tri(t).unwrap_or([0; 3]);
        let key = |x: usize, y: usize| {
            let (p, q) = (wid(x), wid(y));
            (p.min(q), p.max(q))
        };
        [key(a, b), key(b, c), key(c, a)]
    };
    // A triangle without area (such as one at a sphere's pole) joins a neighbor's chart later,
    // without counting against the edges its neighbors share.
    for (t, _) in normal.iter().enumerate().filter(|(_, nn)| nn.is_some()) {
        for e in tri_edges(t) {
            if e.0 == e.1 {
                continue;
            }
            let slot = edges.entry(e).or_insert((t as u32, u32::MAX, 0));
            if slot.2 == 1 {
                slot.1 = t as u32;
            }
            slot.2 = slot.2.saturating_add(1);
        }
    }

    let faces = Faces { normal: &normal, area: &area, material: &material, edges: &edges };
    let corners = |f: usize| mesh.tri(f).unwrap_or([0; 3]).map(original);
    let (chart_of, mut charts) = grow_charts(&faces, tri_edges, corners)?;

    // Principal axes and bounds of every chart, in f64 from the positions as given.
    let mut cov = try_filled(charts.len(), (DVec2::ZERO, [0.0f64; 3], 0usize), "unwrap charts")?;
    for (t, &c) in chart_of.iter().enumerate() {
        let c = c as usize;
        for v in mesh.tri(t).unwrap_or([0; 3]) {
            if let (Some(ch), Some(acc)) = (charts.get(c), cov.get_mut(c)) {
                let q = ch.local(original(v));
                acc.0 += q;
                acc.1[0] += q.x * q.x;
                acc.1[1] += q.y * q.y;
                acc.1[2] += q.x * q.y;
                acc.2 += 1;
            }
        }
    }
    for (ch, (sum, m, k)) in charts.iter_mut().zip(&cov) {
        let k = (*k).max(1) as f64;
        let (mx, my) = (sum.x / k, sum.y / k);
        let (cxx, cyy, cxy) = (m[0] / k - mx * mx, m[1] / k - my * my, m[2] / k - mx * my);
        let angle = 0.5 * (2.0 * cxy).atan2(cxx - cyy);
        // Rotate so the principal axis lies along x.
        ch.rot = DVec2::new((-angle).cos(), (-angle).sin());
        ch.lo = DVec2::splat(f64::MAX);
        ch.hi = DVec2::splat(f64::MIN);
    }
    for (t, &c) in chart_of.iter().enumerate() {
        let c = c as usize;
        for v in mesh.tri(t).unwrap_or([0; 3]) {
            if let Some(ch) = charts.get_mut(c) {
                let q = ch.local(original(v));
                ch.lo = ch.lo.min(q);
                ch.hi = ch.hi.max(q);
            }
        }
    }
    for ch in &mut charts {
        if ch.size().y > ch.size().x {
            // Quarter turn (x, y) → (y, −x) so shelves stay low.
            ch.rot = DVec2::new(ch.rot.y, -ch.rot.x);
            let (lo, hi) = (ch.lo, ch.hi);
            ch.lo = DVec2::new(lo.y, -hi.x);
            ch.hi = DVec2::new(hi.y, -lo.x);
        }
    }

    // Pack each material's charts into its own 0..1 square.
    // Packed at no fewer than 16 texels; the padding is given at `resolution` and scaled to match.
    let pack_res = resolution.max(16);
    let pad = padding_texels.max(1.0) * (pack_res as f32 / resolution as f32);
    let mut scale = HashMap::new();
    let by_material = charts_by_material(&charts)?;
    // Whether each chart holds a face with a geometric normal, which needs area in its UVs.
    let mut chart_area = try_filled(charts.len(), false, "unwrap charts")?;
    for (t, &c) in chart_of.iter().enumerate() {
        if normal.get(t).is_some_and(Option::is_some)
            && let Some(a) = chart_area.get_mut(c as usize)
        {
            *a = true;
        }
    }
    for group in by_material.chunk_by(|a, b| a.0 == b.0) {
        let m = group[0].0;
        let mut sizes: Vec<DVec2> = try_vec(group.len(), "unwrap charts")?;
        sizes.extend(group.iter().map(|&(_, i)| charts[i].size()));
        let mut area: Vec<bool> = try_vec(group.len(), "unwrap charts")?;
        area.extend(group.iter().map(|&(_, i)| chart_area.get(i).copied().unwrap_or(false)));
        let (s, res, offsets) = pack(&sizes, &area, pack_res as f32, pad)?;
        for (&(_, i), o) in group.iter().zip(offsets) {
            charts[i].offset = o;
        }
        reserved(scale.try_reserve(1), "unwrap charts")?;
        scale.insert(m, (s, res));
    }

    let chart_uses = chart_uses_of_degenerate_corners(mesh, &chart_of, &normal)?;
    // Rebuild one vertex per (vertex, chart). Only corners unused by other faces in the chart
    // get private UVs when a zero-area face's projected UVs have area.
    let mut remap = vertex_remap(mesh.positions.len(), mesh.indices.len())?;
    let (mut positions, mut normals, mut uvs, mut colors, mut source) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut indices = try_vec(mesh.indices.len(), "indices")?;
    for (t, &c) in chart_of.iter().enumerate() {
        let Some(ch) = charts.get(c as usize) else { continue };
        let (s, res) = scale.get(&ch.material).copied().unwrap_or((0.0, 1.0f32));
        let reserve = |r| reserved(r, "unwrap vertices");
        reserve(remap.try_reserve(3))?;
        reserve(positions.try_reserve(3))?;
        reserve(normals.try_reserve(3))?;
        reserve(uvs.try_reserve(3))?;
        reserve(if mesh.colors.is_empty() { Ok(()) } else { colors.try_reserve(3) })?;
        reserve(source.try_reserve(3))?;
        let tri = mesh.tri(t).unwrap_or([0; 3]);
        let projected = tri.map(|v| {
            let q = ch.local(original(v));
            // Chart y points up; UV v points down the image.
            let texel = ch.offset + DVec2::splat(f64::from(pad)) + DVec2::new(q.x - ch.lo.x, ch.hi.y - q.y) * s;
            (texel / f64::from(res)).as_vec2().clamp(Vec2::ZERO, Vec2::ONE)
        });
        let [a, b, d] = projected.map(|uv| uv.as_dvec2());
        let collapse = normal[t].is_none() && (b - a).perp_dot(d - a) != 0.0;
        let unused = |corner: usize| chart_uses.get(&(tri[corner], c)) == Some(&1);
        let private = if collapse {
            tri_edges(t)
                .into_iter()
                .enumerate()
                .find_map(|(edge, key)| {
                    let &(f0, f1, _) = edges.get(&key)?;
                    let corner = (edge + 2) % 3;
                    (unused(corner) && [f0, f1].into_iter().any(|f| chart_of.get(f as usize) == Some(&c))).then_some(corner)
                })
                .or_else(|| (0..3).rev().find(|&corner| unused(corner)))
        } else {
            None
        };
        for (corner, (v, uv)) in tri.into_iter().zip(projected).enumerate() {
            let private = private == Some(corner);
            let mut add_vertex = || {
                positions.push(original(v));
                normals.push(old_normals.get(v).copied().unwrap_or(Vec3::Y));
                if let Some(c) = mesh.colors.get(v) {
                    colors.push(*c);
                }
                uvs.push(if private { projected[(corner + 1) % 3] } else { uv });
                source.push(v as u32);
                (positions.len() - 1) as u32
            };
            let idx = if private { add_vertex() } else { *remap.entry((v as u32, c)).or_insert_with(add_vertex) };
            indices.push(idx);
        }
        check_limit("vertex count", positions.len(), limits.max_vertices)?;
    }
    // A face with area whose stored UVs have none (a chart far smaller than the largest one of
    // its material, whose corners round to one `f32` point) would cover no texel. The products
    // of the `f32` differences are exact in `f64`, so a layout with area is never read as none.
    for (t, tri) in indices.as_chunks::<3>().0.iter().enumerate() {
        if normal.get(t).copied().flatten().is_none() {
            continue;
        }
        let [a, b, c] = tri.map(|v| uvs.get(v as usize).copied().unwrap_or_default().as_dvec2());
        if (b - a).perp_dot(c - a) == 0.0 {
            return Err(MeshOpsError::Invalid(format!("triangle {t} has no area in the UV layout at this resolution")));
        }
    }
    mesh.positions = positions;
    mesh.normals = normals;
    mesh.uvs = uvs;
    mesh.colors = colors;
    mesh.indices = indices;
    Ok((charts.len(), source))
}

/// (material, chart id) for every chart, sorted by material and in chart order within each
/// material, so each material's charts are one run.
/// Count, for each vertex of a face without area, the faces of its chart that use it.
fn chart_uses_of_degenerate_corners(mesh: &Mesh, chart_of: &[u32], normal: &[Option<Vec3>]) -> Result<HashMap<(usize, u32), usize>> {
    let mut chart_uses = HashMap::new();
    for (t, &c) in chart_of.iter().enumerate() {
        if normal[t].is_some() {
            continue;
        }
        for v in mesh.tri(t).unwrap_or([0; 3]) {
            reserved(chart_uses.try_reserve(1), "unwrap vertices")?;
            chart_uses.entry((v, c)).or_insert(0usize);
        }
    }
    if !chart_uses.is_empty() {
        for (t, &c) in chart_of.iter().enumerate() {
            let tri = mesh.tri(t).unwrap_or([0; 3]);
            for (corner, v) in tri.into_iter().enumerate() {
                if !tri[..corner].contains(&v)
                    && let Some(count) = chart_uses.get_mut(&(v, c))
                {
                    *count += 1;
                }
            }
        }
    }
    Ok(chart_uses)
}

fn charts_by_material(charts: &[Chart]) -> Result<Vec<(usize, usize)>> {
    let mut ids = try_vec(charts.len(), "unwrap charts")?;
    ids.extend(charts.iter().enumerate().map(|(id, chart)| (chart.material, id)));
    // The pairs are distinct, so this order is the stable one; unlike a stable sort, it
    // allocates nothing.
    ids.sort_unstable();
    Ok(ids)
}

/// What chart growing reads per face: its normal (None when degenerate), its area and its
/// material, and the faces on each manifold edge (edge → face, face, count).
struct Faces<'a> {
    normal: &'a [Option<Vec3>],
    area: &'a [f64],
    material: &'a [usize],
    edges: &'a HashMap<(u32, u32), (u32, u32, u8)>,
}

/// Group the faces into charts by flood fill from the largest unassigned face, across the
/// welded edges `tri_edges` gives, while each face normal stays within 60° of the seed's and the
/// face's projection onto the seed plane overlaps no face already in the chart. `corners` gives
/// a face's positions. A face without area joins the chart of a face that shares one of its
/// edges when all its corners lie on the neighboring face's edge segments. Returns each
/// face's chart and the charts.
fn grow_charts(faces: &Faces, tri_edges: impl Fn(usize) -> [(u32, u32); 3], corners: impl Fn(usize) -> [Vec3; 3]) -> Result<(Vec<u32>, Vec<Chart>)> {
    let n = faces.area.len();
    let mut order: Vec<usize> = try_vec(n, "UV charts")?;
    order.extend(0..n);
    // Faces go largest first and equal areas in face order, which is the order a stable sort
    // gives; an unstable sort allocates nothing.
    order.sort_unstable_by(|a, b| faces.area[*b].total_cmp(&faces.area[*a]).then(a.cmp(b)));
    let mut chart_of = try_filled(n, u32::MAX, "UV charts")?;
    let mut charts: Vec<Chart> = Vec::new();
    let mut queue = VecDeque::new();
    let mut overlap = Overlap::new(n, &corners)?;
    for &seed in &order {
        if chart_of[seed] != u32::MAX {
            continue;
        }
        // Faces without area come last in `order`. Each joins a neighboring chart of the same
        // material only when its corners lie on the neighboring face's edge segments.
        if faces.normal[seed].is_none() {
            let material = faces.material[seed];
            let joined = tri_edges(seed).into_iter().find_map(|e| {
                let &(f0, f1, _) = faces.edges.get(&e)?;
                [f0, f1].into_iter().find_map(|g| {
                    let c = *chart_of.get(g as usize)?;
                    if c == u32::MAX || faces.material.get(g as usize) != Some(&material) {
                        return None;
                    }
                    let neighbor = corners(g as usize);
                    let contains = |p: &Vec3| {
                        neighbor.contains(p)
                            || (0..3).any(|i| {
                                let a = neighbor[i].as_dvec3();
                                let edge = neighbor[(i + 1) % 3].as_dvec3() - a;
                                let offset = p.as_dvec3() - a;
                                edge != DVec3::ZERO && edge.cross(offset) == DVec3::ZERO && (0.0..=edge.length_squared()).contains(&offset.dot(edge))
                            })
                    };
                    corners(seed).iter().all(contains).then_some(c)
                })
            });
            if let Some(c) = joined {
                chart_of[seed] = c;
                continue;
            }
        }
        let id = charts.len() as u32;
        let sn = faces.normal[seed].unwrap_or(Vec3::Z);
        let t = sn.any_orthonormal_vector();
        let b = sn.cross(t);
        let material = faces.material[seed];
        // Relative to the seed's first corner, so the rounding of a projection follows the
        // chart's size rather than its distance from the origin.
        let (origin, t, b) = (corners(seed)[0].as_dvec3(), t.as_dvec3(), b.as_dvec3());
        reserved(charts.try_reserve(1), "UV charts")?;
        charts.push(Chart { material, origin, t, b, rot: DVec2::X, lo: DVec2::ZERO, hi: DVec2::ZERO, offset: DVec2::ZERO });
        // A face joins only when its projection onto the chart's plane does not overlap the
        // faces already in it: a surface that winds around past a full turn stays within the
        // normal cone and would otherwise cover the same texels twice.
        let project = |f: usize| corners(f).map(|p| DVec2::new((p.as_dvec3() - origin).dot(t), (p.as_dvec3() - origin).dot(b)));
        overlap.start_chart();
        overlap.add(seed, project(seed))?;
        chart_of[seed] = id;
        reserved(queue.try_reserve(1), "UV charts")?;
        queue.push_back(seed);
        while let Some(f) = queue.pop_front() {
            for e in tri_edges(f) {
                let Some(&(f0, f1, 2)) = faces.edges.get(&e) else { continue };
                let g = if f0 as usize == f { f1 } else { f0 } as usize;
                let ok = faces.normal.get(g).is_some_and(|nn| nn.is_none_or(|nn| nn.dot(sn) >= CHART_COS));
                if !(ok && chart_of.get(g) == Some(&u32::MAX) && faces.material.get(g) == Some(&material)) {
                    continue;
                }
                let projected = project(g);
                if overlap.fits(&projected) {
                    overlap.add(g, projected)?;
                    chart_of[g] = id;
                    reserved(queue.try_reserve(1), "UV charts")?;
                    queue.push_back(g);
                }
            }
        }
    }
    Ok((chart_of, charts))
}

fn vertex_remap(positions: usize, indices: usize) -> Result<HashMap<(u32, u32), u32>> {
    let mut remap = HashMap::new();
    reserved(remap.try_reserve(positions.saturating_mul(2).min(indices)), "unwrap vertices")?;
    Ok(remap)
}

/// Shelf-pack rectangles of world `sizes` (each grown by `pad` texels per side) into a square of
/// `res` texels with the largest uniform scale that fits. Returns (texels per world unit,
/// resolution used, texel offset per rectangle). A layout without room for a positive scale
/// returns an error, and so does a scale at which a rectangle whose `area` entry is true adds
/// nothing to its padding. The sizes and the scale are in
/// `f64`, where the scale of any chart of finite `f32` positions is finite and above zero.
fn pack(sizes: &[DVec2], area: &[bool], res: f32, pad: f32) -> Result<(f64, f32, Vec<DVec2>)> {
    let mut order: Vec<usize> = try_vec(sizes.len(), "unwrap charts")?;
    order.extend(0..sizes.len());
    // Tallest first and equal heights in input order, which is the order a stable sort gives; an
    // unstable sort allocates nothing.
    order.sort_unstable_by(|a, b| sizes[*b].y.total_cmp(&sizes[*a].y).then(a.cmp(b)));
    let mut out = try_filled(sizes.len(), DVec2::ZERO, "unwrap charts")?;
    let pad = f64::from(pad);
    // Shelf-place every rectangle at scale `s` into `out`; false when they do not fit.
    let place = |s: f64, res: f32, out: &mut [DVec2]| -> bool {
        let res = f64::from(res);
        let (mut x, mut y, mut shelf) = (0.0f64, 0.0f64, 0.0f64);
        for &i in &order {
            let r = sizes[i] * s + DVec2::splat(2.0 * pad);
            if r.x > res {
                return false;
            }
            if x + r.x > res {
                y += shelf;
                x = 0.0;
                shelf = 0.0;
            }
            if y + r.y > res {
                return false;
            }
            if let Some(o) = out.get_mut(i) {
                *o = DVec2::new(x, y);
            }
            x += r.x;
            shelf = shelf.max(r.y);
        }
        true
    };
    let largest = sizes.iter().map(|s| s.max_element()).fold(0.0f64, f64::max);
    if place(0.0, res, &mut out) {
        if largest <= 0.0 {
            return Ok((0.0, res, out));
        }
        // A scale at which every chart with a face of area still adds to its padding: below it,
        // that chart's size rounds away next to the padding and its faces collapse to a point.
        // A chart of faces without area needs no room.
        let smallest = sizes.iter().zip(area).filter(|(s, a)| **a && s.max_element() > 0.0).map(|(s, _)| s.max_element()).fold(largest, f64::min);
        let grows = |s: f64| 2.0 * pad + smallest * s > 2.0 * pad;
        let first = (f64::from(res) - 2.0 * pad).max(0.0) / largest;
        let (mut lo, mut hi) = (0.0f64, first);
        // Halve the upper bound until a positive scale fits, so the refinement below starts
        // from a scale that fits however far below the first guess the answer lies.
        while hi > 0.0 && grows(hi) {
            if place(hi, res, &mut out) {
                lo = hi;
                break;
            }
            hi *= 0.5;
        }
        // The search stopped at a scale where the smallest chart has no size in texels.
        let rounded = lo == 0.0 && hi > 0.0;
        if lo == 0.0 && hi > 0.0 && hi < first {
            // The halving stepped from a scale that does not fit to one where the smallest chart
            // rounds away. Grows rises with the scale and fitting falls with it, so the layout
            // fits between them only if it fits at the smallest scale that grows.
            let (mut small, mut big) = (hi, 2.0 * hi);
            for _ in 0..64 {
                let mid = 0.5 * (small + big);
                if !(mid > small && mid < big) {
                    break;
                }
                if grows(mid) { big = mid } else { small = mid }
            }
            hi *= 2.0;
            if place(big, res, &mut out) {
                lo = big;
            }
        } else {
            hi = if lo > 0.0 { (2.0 * lo).min(first) } else { hi };
        }
        for _ in 0..40 {
            if hi - lo <= lo * 1e-4 {
                break;
            }
            let mid = 0.5 * (lo + hi);
            if place(mid, res, &mut out) { lo = mid } else { hi = mid }
        }
        if lo > 0.0 && grows(lo) && place(lo, res, &mut out) {
            return Ok((lo, res, out));
        }
        // The size disparity is the cause only when the layout fits once the largest chart
        // grows; otherwise the padding leaves no room at any scale.
        let largest_grows = |s: f64| 2.0 * pad + largest * s > 2.0 * pad;
        let (mut small, mut big) = (0.0f64, first);
        for _ in 0..64 {
            let mid = 0.5 * (small + big);
            if !(mid > small && mid < big) {
                break;
            }
            if largest_grows(mid) { big = mid } else { small = mid }
        }
        let disparity = largest_grows(big) && place(big, res, &mut out);
        if smallest < largest && disparity && (rounded || (lo > 0.0 && !grows(lo))) {
            return Err(MeshOpsError::Invalid(format!(
                "a UV chart {smallest:e} units across is too small next to one {largest:e} units across to keep its area at this resolution"
            )));
        }
    }
    Err(MeshOpsError::Invalid("UV charts cannot fit with the requested padding and resolution".into()))
}

impl Mesh {
    /// The checks before unwrapping: indices, submesh ranges and materials, and the normals and
    /// colors the unwrap keeps. UVs and tangents are replaced, so they may be incomplete.
    fn validate_indices(&self) -> Result<()> {
        let n = self.positions.len();
        if !self.indices.len().is_multiple_of(3) || self.indices.iter().any(|i| *i as usize >= n) {
            return Err(MeshOpsError::Invalid("mesh indices are out of range".into()));
        }
        if self.triangle_count() > crate::MAX_TRIANGLES {
            return Err(MeshOpsError::Invalid(format!("mesh has more than {} triangles", crate::MAX_TRIANGLES)));
        }
        for s in &self.submeshes {
            let end = u64::from(s.start) + u64::from(s.count);
            if s.start % 3 != 0 || s.count % 3 != 0 || end > self.indices.len() as u64 || s.material >= self.materials.len().max(1) {
                return Err(MeshOpsError::Invalid(format!("submesh {} is out of range", s.name)));
            }
        }
        if !self.colors.is_empty() && self.colors.len() != n {
            return Err(MeshOpsError::Invalid(format!("{} vertex colors for {n} vertices", self.colors.len())));
        }
        // Normals of another length are recomputed.
        let kept_normals = if self.normals.len() == n { self.normals.as_slice() } else { &[] };
        if kept_normals.iter().any(|v| !v.is_finite()) || self.colors.iter().any(|v| !v.is_finite()) {
            return Err(MeshOpsError::Invalid("mesh has non-finite normals or colors".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UvGBuffer, primitives};
    use glam::Vec4;

    #[test]
    fn triangles_without_area_join_a_neighboring_chart() {
        // Each pole cell of the sphere has a triangle without area. Given a chart of its own
        // each, the 256 of them would take every 8 × 8 slot of a 128 × 128 square at a padding
        // of 4 texels.
        let mut m = primitives::try_sphere(1.0, 128, 64, &Limits::default()).unwrap();
        let charts = auto_unwrap(&mut m, 4.0, 128).unwrap();
        assert!(charts < 64, "{charts} charts");
    }

    #[test]
    fn a_collinear_face_with_an_edge_midpoint_joins_its_neighbors_chart() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::new(2.0, 2.0, 0.0), Vec3::new(0.0, 2.0, 0.0), Vec3::new(1.0, 1.0, 0.0)],
            indices: vec![0, 1, 2, 1, 0, 3],
            submeshes: vec![crate::SubMesh { name: "mesh".into(), material: 0, start: 0, count: 6 }],
            ..Mesh::default()
        };
        let charts = auto_unwrap(&mut mesh, 5.0, 16).unwrap();
        assert_eq!(charts, 1);
        let [a, b, midpoint] = mesh.tri(1).unwrap().map(|v| mesh.uvs[v]);
        assert!((midpoint - (a + b) * 0.5).length() < 1e-6);
        let [a, b, c] = mesh.tri(0).unwrap().map(|v| mesh.uvs[v].as_dvec2());
        assert!((b - a).perp_dot(c - a).abs() > 0.0);
    }

    #[test]
    fn a_joined_collinear_face_adds_no_gbuffer_work() {
        let positions = vec![Vec3::ZERO, Vec3::new(6.0, 0.0, 0.0), Vec3::new(4.0, 3.0, 0.0), Vec3::new(2.0, 0.0, 0.0)];
        let mut mesh = Mesh::from_parts(positions, None, Vec::new(), vec![0, 1, 2, 1, 0, 3], "mesh").unwrap();
        assert_eq!(auto_unwrap(&mut mesh, 4.0, 1024).unwrap(), 1);
        assert!(mesh.vertex_count() <= 5, "{} vertices", mesh.vertex_count());
        assert!(mesh.uv_seam_edges(&Limits::default()).unwrap().iter().all(Vec::is_empty));
        let [a, b, c] = mesh.tri(1).unwrap().map(|v| mesh.uvs[v].as_dvec2());
        assert_eq!((b - a).perp_dot(c - a), 0.0);
        let limits = Limits { max_gbuffer_work: 600_000, ..Limits::default() };
        let g = UvGBuffer::try_new(&mesh, 0, 1024, 1024, &limits).unwrap();
        assert!(g.covered_count() > 0);
        let mut surface_only = mesh.clone();
        surface_only.indices.truncate(3);
        surface_only.submeshes[0].count = 3;
        let original = UvGBuffer::try_new(&surface_only, 0, 1024, 1024, &limits).unwrap();
        assert_eq!(g.covered_count(), original.covered_count());
        assert_eq!(g.overlaps, original.overlaps);
    }

    #[test]
    fn a_joined_collinear_face_keeps_shared_vertices_in_either_face_order() {
        let positions = [[0.0, 0.0, 0.0], [6.0, 0.0, 0.0], [4.0, 3.0, 0.0], [2.0, 0.0, 0.0]];
        let limits = Limits { max_vertices: 4, ..Limits::default() };
        for collapsed in [[1, 0, 3], [0, 3, 1], [3, 1, 0]] {
            for collapsed_first in [false, true] {
                let faces = if collapsed_first { [collapsed, [0, 1, 2]] } else { [[0, 1, 2], collapsed] };
                let indices: Vec<u32> = faces.into_iter().flatten().collect();
                let result = crate::unwrap_uvs(&positions, &indices, 4.0, 1024, &limits).unwrap();
                assert_eq!(result.source.len(), 4);
                let mut mesh =
                    Mesh::from_parts(positions.iter().copied().map(Vec3::from_array).collect(), None, Vec::new(), indices, "mesh").unwrap();
                unwrap_core(&mut mesh, 4.0, 1024, &limits).unwrap();
                assert_eq!(mesh.vertex_count(), 4);
                assert!(mesh.uv_seam_edges(&limits).unwrap().iter().all(Vec::is_empty));
                let collapsed_face = usize::from(!collapsed_first);
                let [a, b, c] = mesh.tri(collapsed_face).unwrap().map(|v| mesh.uvs[v].as_dvec2());
                assert_eq!((b - a).perp_dot(c - a), 0.0);
                let shared = |face| mesh.tri(face).unwrap().into_iter().filter(|&v| mesh.positions[v].y == 0.0).collect::<Vec<_>>();
                let surface_edge = shared(1 - collapsed_face);
                assert!(surface_edge.iter().all(|v| shared(collapsed_face).contains(v)));
            }
        }
    }

    #[test]
    fn a_collinear_face_keeps_a_corner_used_elsewhere_in_its_chart() {
        let positions = [[0.0, 0.0, 0.0], [6.0, 0.0, 0.0], [4.0, 3.0, 0.0], [2.0, 0.0, 0.0], [-4.0, -2.0, 0.0]];
        let limits = Limits { max_vertices: positions.len(), ..Limits::default() };
        for collapsed in [[1, 0, 3], [0, 3, 1], [3, 1, 0]] {
            for collapsed_first in [false, true] {
                let mut faces = vec![[0, 1, 2], [0, 2, 4], [0, 4, 3]];
                faces.insert(if collapsed_first { 0 } else { faces.len() }, collapsed);
                let indices: Vec<u32> = faces.into_iter().flatten().collect();
                let result = crate::unwrap_uvs(&positions, &indices, 4.0, 1024, &limits).unwrap();
                assert_eq!(result.source.len(), positions.len());
                let mut mesh =
                    Mesh::from_parts(positions.iter().copied().map(Vec3::from_array).collect(), None, Vec::new(), indices, "mesh").unwrap();
                assert_eq!(unwrap_core(&mut mesh, 4.0, 1024, &limits).unwrap().0, 1);
                assert_eq!(mesh.vertex_count(), positions.len());
                assert!(mesh.uv_seam_edges(&limits).unwrap().iter().all(Vec::is_empty));
            }
        }
    }

    #[test]
    fn a_collinear_face_extending_past_its_neighbors_keeps_a_separate_chart() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::Z, Vec3::new(0.0001, 0.0, 0.5), Vec3::new(-0.0001, 0.0, 0.5), Vec3::Z * 1_000_000.0],
            indices: vec![0, 1, 2, 1, 0, 3, 0, 1, 4],
            submeshes: vec![crate::SubMesh { name: "mesh".into(), material: 0, start: 0, count: 9 }],
            ..Mesh::default()
        };
        unwrap_core(&mut mesh, 1.0, 128, &Limits::default()).unwrap();
        for t in 0..2 {
            let [a, b, c] = mesh.tri(t).unwrap().map(|v| mesh.uvs[v].as_dvec2());
            assert!((b - a).perp_dot(c - a).abs() > 0.0, "triangle {t} lost its UV area");
        }
        let [a, b, c] = mesh.tri(2).unwrap().map(|v| mesh.uvs[v]);
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn oversized_initial_resolution_is_rejected_without_changing_the_mesh() {
        let mut mesh = Mesh { positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y], indices: vec![0, 1, 2], ..Mesh::default() };
        let before = mesh.clone();
        assert!(auto_unwrap(&mut mesh, 1.0, u32::MAX).is_err());
        assert_eq!(mesh, before);
    }

    #[test]
    fn sparse_indices_keep_the_remap_allocation_small() {
        let remap = vertex_remap(100_000, 3).unwrap();
        assert!(remap.capacity() <= 16, "actual map capacity: {}", remap.capacity());
    }

    #[test]
    fn a_small_face_connected_to_an_overlapping_large_face_starts_another_chart() {
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.5, 0.0001, 0.0]];
        let indices = [0, 1, 2, 0, 1, 3];
        let out = crate::unwrap_uvs(&positions, &indices, 1.0, 4096, &Limits::default()).unwrap();
        assert_eq!(out.charts, 2, "the connected small face overlaps the large face");
    }

    fn check(mut m: Mesh, min_coverage: f32) {
        m.uvs.clear();
        let charts = auto_unwrap(&mut m, 4.0, 512).unwrap();
        assert!(charts >= 1);
        m.validate().unwrap();
        assert!(m.uvs.iter().all(|uv| (0.0..=1.0).contains(&uv.x) && (0.0..=1.0).contains(&uv.y)));
        let g = UvGBuffer::new(&m, 0, 512, 512).unwrap();
        let covered = g.covered_count() as f32;
        let coverage = covered / (512.0 * 512.0);
        assert!(coverage > min_coverage, "coverage {coverage} with {charts} charts");
        assert!((g.overlaps as f32) < covered * 0.005, "overlaps {} of {covered}", g.overlaps);
    }

    #[test]
    fn sphere_unwraps_without_overlaps() {
        check(primitives::sphere(1.0, 48, 24), 0.3);
    }

    #[test]
    fn cube_unwraps_without_overlaps() {
        check(primitives::cube(2.0), 0.3);
    }

    #[test]
    fn torus_and_material_ball_unwrap() {
        check(primitives::torus(1.0, 0.3, 48, 24), 0.2);
        let mut ball = primitives::material_ball();
        ball.uvs.clear();
        auto_unwrap(&mut ball, 2.0, 1024).unwrap();
        for m in 0..ball.materials.len() {
            let g = UvGBuffer::new(&ball, m, 512, 512).unwrap();
            assert!((g.overlaps as f32) < g.covered_count() as f32 * 0.005 + 1.0, "material {m}: {} overlaps", g.overlaps);
        }
    }

    #[test]
    fn too_many_charts_preserve_the_requested_padding_and_mesh() {
        let mut p = Vec::new();
        let mut idx = Vec::new();
        for i in 0..2000u32 {
            let o = Vec3::new(i as f32 * 3.0, 0.0, 0.0);
            p.extend([o, o + Vec3::X, o + Vec3::Y]);
            idx.extend([i * 3, i * 3 + 1, i * 3 + 2]);
        }
        let mut m = Mesh::from_parts(p, None, Vec::new(), idx, "m").unwrap();
        let before = m.clone();
        assert!(auto_unwrap(&mut m, 4.0, 128).is_err());
        assert_eq!(m, before);
        auto_unwrap(&mut m, 4.0, 512).unwrap();
        assert!(m.uvs.iter().all(|uv| (0.0..=1.0).contains(&uv.x) && (0.0..=1.0).contains(&uv.y)));
    }

    #[test]
    fn an_invalid_color_array_does_not_replace_the_existing_layout() {
        let mut mesh = primitives::cube(1.0);
        mesh.colors = vec![glam::Vec4::ONE; 2];
        let before = mesh.clone();
        assert!(auto_unwrap(&mut mesh, 4.0, 256).is_err());
        assert_eq!(mesh, before);
    }

    #[test]
    fn packing_does_not_reduce_the_requested_texel_border() {
        assert!(pack(&[DVec2::ONE; 2000], &[true; 2000], 128.0, 4.0).is_err());
        let (_, resolution, offsets) = pack(&[DVec2::ONE; 2], &[true; 2], 128.0, 4.0).unwrap();
        assert_eq!(resolution, 128.0);
        let minimum_uv = (offsets[0].x + 4.0) / f64::from(resolution);
        assert_eq!(minimum_uv * 128.0, 4.0);
    }

    #[test]
    fn degenerate_and_empty_meshes_do_not_fail() {
        let mut empty = Mesh::default();
        assert_eq!(auto_unwrap(&mut empty, 4.0, 256).unwrap(), 0);
        // A sliver (zero-area) triangle next to a real one.
        let p = vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X * 2.0];
        let mut m = Mesh::from_parts(p, None, Vec::new(), vec![0, 1, 2, 0, 1, 3], "m").unwrap();
        auto_unwrap(&mut m, 4.0, 256).unwrap();
        m.validate().unwrap();
        let mut point = Mesh { positions: vec![Vec3::ONE; 3], indices: vec![0, 1, 2], ..Mesh::default() };
        assert!(all_triangles_degenerate(&point));
        assert!(auto_unwrap(&mut point, 4.0, 256).is_err());
    }

    #[test]
    fn unwrap_rejects_bad_submeshes_and_positions_before_changing_the_mesh() {
        let base = primitives::plane(1.0, 1);
        // An unaligned split, an overflowing range and a non-finite position.
        let mut unaligned = base.clone();
        unaligned.materials = vec!["a".into(), "b".into()];
        let part = |name: &str, material, start, count| crate::SubMesh { name: name.into(), material, start, count };
        unaligned.submeshes = vec![part("a", 0, 0, 4), part("b", 1, 4, 2)];
        let mut overflowing = base.clone();
        overflowing.submeshes[0].start = u32::MAX - 2;
        overflowing.submeshes[0].count = 6;
        let mut nan = base.clone();
        nan.positions[1].y = f32::NAN;
        // A material past the list, colors for some vertices only and a non-finite normal.
        let mut material = base.clone();
        material.submeshes[0].material = 1;
        let mut colors = base.clone();
        colors.colors = vec![glam::Vec4::ONE; 2];
        let mut normal = base.clone();
        normal.normals[2].x = f32::INFINITY;
        let cases =
            [("unaligned", unaligned), ("overflowing", overflowing), ("nan", nan), ("material", material), ("colors", colors), ("normal", normal)];
        let mut wrong = Vec::new();
        for (name, mut m) in cases {
            // Compared as text: NaN is not equal to itself.
            let before = format!("{m:?}");
            if auto_unwrap(&mut m, 4.0, 256).is_ok() || format!("{m:?}") != before {
                wrong.push(name);
            }
        }
        assert!(wrong.is_empty(), "accepted or changed: {wrong:?}");
        // Padding no resolution can hold fails after the charts are made: the mesh still has no
        // normals.
        let mut bare = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            indices: vec![0, 1, 2],
            submeshes: vec![crate::SubMesh { name: "m".into(), material: 0, start: 0, count: 3 }],
            ..Mesh::default()
        };
        let before = bare.clone();
        assert!(auto_unwrap(&mut bare, 65_536.0, 256).is_err());
        assert_eq!(bare, before);
    }

    #[test]
    fn unwrap_slices_return_source_vertices_and_respect_limits() {
        let cube = primitives::cube(2.0);
        let positions: Vec<[f32; 3]> = cube.positions.iter().map(|p| p.to_array()).collect();
        let l = crate::Limits::default();
        let out = crate::unwrap_uvs(&positions, &cube.indices, 4.0, 256, &l).unwrap();
        assert_eq!(out.indices.len(), cube.indices.len());
        assert_eq!(out.source.len(), out.uvs.len());
        for (k, &new) in out.indices.iter().enumerate() {
            assert_eq!(out.source[new as usize], cube.indices[k], "corner {k} copies its old vertex");
        }
        assert!(out.uvs.iter().flatten().all(|v| (0.0..=1.0).contains(v)));
        assert!(out.charts >= 6);
        let few = crate::Limits { max_unwrap_triangles: cube.triangle_count() - 1, ..l };
        assert!(matches!(crate::unwrap_uvs(&positions, &cube.indices, 4.0, 256, &few), Err(MeshOpsError::TooLarge { .. })));
        assert!(crate::unwrap_uvs(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, f32::INFINITY, 0.0]], &[0, 1, 2], 4.0, 256, &l).is_err());
        assert_eq!(crate::unwrap_uvs(&[], &[], 4.0, 256, &l).unwrap().charts, 0);
        // A padding that is not finite is an error; a negative one counts as 1 texel.
        for padding in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(crate::unwrap_uvs(&positions, &cube.indices, padding, 256, &l).is_err(), "{padding}");
        }
        let with_padding = |padding: f32| crate::unwrap_uvs(&positions, &cube.indices, padding, 256, &l).unwrap();
        assert_eq!(with_padding(-3.0), with_padding(1.0));
        // In the mesh form a NaN padding counts as 1 texel too.
        let (mut with_nan, mut with_one) = (cube.clone(), cube.clone());
        assert_eq!(auto_unwrap(&mut with_nan, f32::NAN, 256).unwrap(), auto_unwrap(&mut with_one, 1.0, 256).unwrap());
        assert_eq!(with_nan, with_one);
        // A cube of 8 shared corners splits into 4 vertices per face: the limit counts those.
        let corners: Vec<[f32; 3]> = (0..8).map(|i| [(i & 1) as f32, (i >> 1 & 1) as f32, (i >> 2) as f32]).collect();
        let faces = [0, 2, 3, 0, 3, 1, 4, 5, 7, 4, 7, 6, 0, 1, 5, 0, 5, 4, 2, 6, 7, 2, 7, 3, 0, 4, 6, 0, 6, 2, 1, 3, 7, 1, 7, 5];
        let split = crate::unwrap_uvs(&corners, &faces, 4.0, 256, &l).unwrap();
        assert_eq!((split.charts, split.uvs.len()), (6, 24));
        let exact = crate::Limits { max_vertices: 24, ..l };
        assert!(crate::unwrap_uvs(&corners, &faces, 4.0, 256, &exact).is_ok());
        let under = crate::Limits { max_vertices: 23, ..l };
        assert!(matches!(crate::unwrap_uvs(&corners, &faces, 4.0, 256, &under), Err(MeshOpsError::TooLarge { .. })));
    }

    #[test]
    fn auto_unwrap_respects_mesh_count_limits() {
        let base = primitives::plane(1.0, 2);
        let l = crate::Limits::default();
        let (v, t) = (base.vertex_count(), base.triangle_count());
        let too_large = |mut m: Mesh, limits: crate::Limits| {
            let before = m.clone();
            let r = unwrap_core(&mut m, 4.0, 256, &limits);
            assert_eq!(m, before, "the mesh is unchanged");
            match r {
                Err(MeshOpsError::TooLarge { what, got, limit }) => Some((what, got, limit)),
                _ => None,
            }
        };
        let (tv, tt) = (v as u64, t as u64);
        assert_eq!(too_large(base.clone(), crate::Limits { max_vertices: v - 1, ..l }), Some(("vertex count", tv, tv - 1)));
        assert_eq!(too_large(base.clone(), crate::Limits { max_unwrap_triangles: t - 1, ..l }), Some(("triangle count", tt, tt - 1)));
        // A triangle listed by two submeshes is counted twice.
        let mut twice = base.clone();
        twice.submeshes.push(twice.submeshes[0].clone());
        assert_eq!(too_large(twice.clone(), crate::Limits { max_unwrap_triangles: t, ..l }), Some(("submesh triangle count", 2 * tt, tt)));
        assert!(unwrap_core(&mut twice, 4.0, 256, &crate::Limits { max_unwrap_triangles: 2 * t, ..l }).is_ok());
        // The mesh form applies the default limits.
        let mut m = base.clone();
        let mut sliced = base;
        assert_eq!(auto_unwrap(&mut m, 4.0, 256).unwrap(), unwrap_core(&mut sliced, 4.0, 256, &l).unwrap().0);
    }

    #[test]
    fn unwrap_core_stops_at_output_vertex_limit() {
        // A cube of 8 shared corners splits into 24 vertices: 6 charts of 4.
        let corners: Vec<Vec3> = (0..8).map(|i| Vec3::new((i & 1) as f32, (i >> 1 & 1) as f32, (i >> 2) as f32)).collect();
        let faces = vec![0, 2, 3, 0, 3, 1, 4, 5, 7, 4, 7, 6, 0, 1, 5, 0, 5, 4, 2, 6, 7, 2, 7, 3, 0, 4, 6, 0, 6, 2, 1, 3, 7, 1, 7, 5];
        let cube = Mesh::from_parts(corners, None, Vec::new(), faces, "m").unwrap();
        let l = crate::Limits::default();
        let mut exact = cube.clone();
        assert_eq!(unwrap_core(&mut exact, 4.0, 256, &crate::Limits { max_vertices: 24, ..l }).unwrap().1.len(), 24);
        let mut under = cube.clone();
        let r = unwrap_core(&mut under, 4.0, 256, &crate::Limits { max_vertices: 23, ..l });
        assert!(matches!(r, Err(MeshOpsError::TooLarge { what: "vertex count", got: 24.., limit: 23 })), "{r:?}");
        assert_eq!(under, cube);
    }

    #[test]
    fn unwrap_many_materials_groups_charts_once() {
        let chart = |material| Chart {
            material,
            origin: DVec3::ZERO,
            t: DVec3::X,
            b: DVec3::Y,
            rot: DVec2::X,
            lo: DVec2::ZERO,
            hi: DVec2::ONE,
            offset: DVec2::ZERO,
        };
        let charts: Vec<Chart> = [3, 0, 3, 1, 0, 3].into_iter().map(chart).collect();
        assert_eq!(charts_by_material(&charts).unwrap(), vec![(0, 1), (0, 4), (1, 3), (3, 0), (3, 2), (3, 5)]);
        // Many single-chart materials: every chart lands in its own material's 0..1 square.
        let mut p = Vec::new();
        let mut idx = Vec::new();
        for i in 0..64u32 {
            let o = Vec3::new(i as f32 * 3.0, 0.0, 0.0);
            p.extend([o, o + Vec3::X, o + Vec3::Y]);
            idx.extend([i * 3, i * 3 + 1, i * 3 + 2]);
        }
        let mut m = Mesh::from_parts(p, None, Vec::new(), idx, "m").unwrap();
        m.materials = (0..64).map(|i| format!("m{i}")).collect();
        m.submeshes = (0..64u32).map(|i| crate::SubMesh { name: format!("m{i}"), material: i as usize, start: i * 3, count: 3 }).collect();
        assert_eq!(auto_unwrap(&mut m, 4.0, 128).unwrap(), 64);
        for mat in 0..64 {
            let g = UvGBuffer::new(&m, mat, 64, 64).unwrap();
            assert!(g.covered_count() > 64 * 64 / 8, "material {mat}: {}", g.covered_count());
        }
    }

    #[test]
    fn charts_do_not_overlap_where_a_flat_surface_winds_past_a_full_turn() {
        // A flat fan around the origin through 0°, 100°, 200°, 300° and 400°: every face normal is
        // +Z and each face shares an edge with the next, so the faces are one height field, but
        // the first and the last cover the same part of the plane.
        let mut positions = vec![[0.0f32, 0.0, 0.0]];
        for k in 0..5 {
            let a = (k as f32 * 100.0).to_radians();
            positions.push([a.cos(), a.sin(), 0.0]);
        }
        let indices = [0, 1, 2, 0, 2, 3, 0, 3, 4, 0, 4, 5];
        let out = crate::unwrap_uvs(&positions, &indices, 4.0, 256, &crate::Limits::default()).unwrap();
        assert!(out.charts >= 2, "{} charts", out.charts);
        let uvs: Vec<[f32; 2]> = out.uvs.clone();
        let g = UvGBuffer::from_slices(&uvs, &out.indices, 256, 256, &crate::Limits::default()).unwrap();
        assert!(g.covered_count() > 0);
        // Texels on an edge two triangles share count once per triangle; the fan has three such
        // edges, so allow for those and no more.
        let shared = 3 * 256 / 2;
        assert!((g.overlaps as usize) < shared, "{} overlapping texels", g.overlaps);
        // Each face covers its own texels: no face is drawn over another.
        let mut owners = vec![0u32; 4];
        for t in &g.tri {
            if let Some(o) = owners.get_mut(*t as usize) {
                *o += 1;
            }
        }
        assert!(owners.iter().all(|o| *o > 0), "{owners:?}");
    }

    #[test]
    fn a_small_overlapping_fan_splits_with_a_grid_set_by_large_faces() {
        // Unit faces set the grid size. A separate fan of small faces winds past a full turn.
        let mut positions = vec![[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let mut indices = vec![0u32, 1, 2];
        for k in 0..40u32 {
            let o = 10.0 + 3.0 * k as f32;
            let base = positions.len() as u32;
            positions.extend([[o, 0.0, 0.0], [o + 1.0, 0.0, 0.0], [o, 1.0, 0.0]]);
            indices.extend([base, base + 1, base + 2]);
        }
        // A tiny fan through 0°, 100°, 200°, 300° and 400° around (0.25, 0.25), on the first face.
        let s = 1e-4;
        let center = positions.len() as u32;
        positions.push([0.25, 0.25, 0.0]);
        for k in 0..5 {
            let a = (k as f32 * 100.0).to_radians();
            positions.push([0.25 + s * a.cos(), 0.25 + s * a.sin(), 0.0]);
        }
        for k in 0..4 {
            indices.extend([center, center + 1 + k, center + 2 + k]);
        }
        let out = crate::unwrap_uvs(&positions, &indices, 1.0, 4096, &crate::Limits::default()).unwrap();
        // The four fan faces share edges in a row; the first and the last overlap.
        let fan = (indices.len() / 3 - 4)..indices.len() / 3;
        let uv = |t: usize| [0, 1, 2].map(|k| Vec2::from_array(out.uvs[out.indices[t * 3 + k] as usize]).as_dvec2());
        let (first, last) = (uv(fan.start), uv(fan.end - 1));
        assert!(!interiors_overlap(&first, &last), "{first:?} {last:?}");
    }

    #[test]
    fn thin_faces_that_overlap_start_another_chart() {
        // The fan through 0° to 400°, squashed to 5e-6 and to 1e-7 of its width: its faces are
        // slivers, and the first and the last still overlap.
        for squash in [5e-6f32, 1e-7] {
            let mut positions = vec![[0.0f32, 0.0, 0.0]];
            for k in 0..5 {
                let a = (k as f32 * 100.0).to_radians();
                positions.push([a.cos(), squash * a.sin(), 0.0]);
            }
            let indices = [0, 1, 2, 0, 2, 3, 0, 3, 4, 0, 4, 5];
            let out = crate::unwrap_uvs(&positions, &indices, 1.0, 256, &crate::Limits::default()).unwrap();
            assert!(out.charts >= 2, "squash {squash}: {} charts", out.charts);
        }
    }

    #[test]
    fn faces_that_overlap_by_less_than_their_heights_start_another_chart() {
        // A flat fan through +X, +Y, -X, -Y and (1, 2^-20): the last face overlaps the first in
        // a sliver 2^-20 high near +X.
        let positions = [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [1.0, 2f32.powi(-20), 0.0]];
        let indices = [0, 1, 2, 0, 2, 3, 0, 3, 4, 0, 4, 5];
        let out = crate::unwrap_uvs(&positions, &indices, 4.0, 256, &crate::Limits::default()).unwrap();
        assert!(out.charts >= 2, "{} charts", out.charts);
        let uv = |t: usize| [0, 1, 2].map(|k| Vec2::from_array(out.uvs[out.indices[t * 3 + k] as usize]).as_dvec2());
        assert!(!interiors_overlap(&uv(0), &uv(3)), "{:?} {:?}", uv(0), uv(3));
    }

    #[test]
    fn a_layout_whose_stored_uvs_lose_a_face_is_refused() {
        // The unit triangle sets the scale; the triangle with sides of 1e-10 packs to about 1e-10
        // of the square, and its corners round to one f32 point.
        let positions = [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1e-10, 0.0, 1.0], [0.0, 1e-10, 1.0]];
        let l = crate::Limits::default();
        let r = crate::unwrap_uvs(&positions, &[0, 1, 2, 3, 4, 5], 4.0, 256, &l);
        assert!(matches!(r, Err(MeshOpsError::Invalid(ref e)) if e.contains("no area in the UV layout")), "{r:?}");
        let mut m = Mesh::from_slices(&positions, None, None, &[0, 1, 2, 3, 4, 5], &l).unwrap();
        let before = m.clone();
        assert!(auto_unwrap(&mut m, 4.0, 256).is_err());
        assert_eq!(m, before);
    }

    #[test]
    fn faces_that_only_share_edges_and_corners_stay_in_one_chart() {
        // 2 × 64 × 64 triangles of a flat grid touch along edges and at corners only.
        let mut plane = primitives::plane(1.0, 64);
        assert_eq!(auto_unwrap(&mut plane, 4.0, 1024).unwrap(), 1);
    }

    #[test]
    fn a_small_triangle_far_from_the_origin_unwraps_in_its_own_plane() {
        // Unit edges along y and z at x = 1e24: divided by 1e24, their cross product underflows.
        let out =
            crate::unwrap_uvs(&[[1e24, 0.0, 0.0], [1e24, 1.0, 0.0], [1e24, 0.0, 1.0]], &[0, 1, 2], 4.0, 256, &crate::Limits::default()).unwrap();
        let [a, b, c] = [0, 1, 2].map(|k| Vec2::from_array(out.uvs[out.indices[k] as usize]));
        let area = (b - a).perp_dot(c - a).abs() * 0.5;
        assert!(area > 0.1, "UV area {area}: {:?}", out.uvs);
    }

    #[test]
    fn small_charts_far_from_the_origin_keep_their_shape_and_pack() {
        let l = crate::Limits::default();
        let area = |positions: &[[f32; 3]; 3]| {
            let out = crate::unwrap_uvs(positions, &[0, 1, 2], 4.0, 256, &l).unwrap();
            let [a, b, c] = [0, 1, 2].map(|k| Vec2::from_array(out.uvs[out.indices[k] as usize]));
            (b - a).perp_dot(c - a).abs() * 0.5
        };
        // Edges of 1e-10 at x = 1e38: divided by 1e38, every corner is the same point.
        let tiny = area(&[[1e38, 0.0, 0.0], [1e38, 1e-10, 0.0], [1e38, 0.0, 1e-10]]);
        assert!(tiny > 0.1, "UV area {tiny}");
        // Unit edges at x = 1e38: divided by 1e38, the chart is about 1e-38 across and the scale
        // that packs it is past f32::MAX.
        let unit = area(&[[1e38, 0.0, 0.0], [1e38, 1.0, 0.0], [1e38, 0.0, 1.0]]);
        assert!(unit > 0.1, "UV area {unit}");
    }

    #[test]
    fn unwrap_rejects_a_triangle_in_two_materials() {
        // Two separate copies of one triangle; material 0 lists both and material 1 the second.
        let p = [Vec3::ZERO, Vec3::X, Vec3::Y];
        let positions: Vec<Vec3> = p.iter().copied().chain(p.iter().map(|q| *q + Vec3::Z * 5.0)).collect();
        let mut m = Mesh::from_parts(positions, None, Vec::new(), vec![0, 1, 2, 3, 4, 5], "a").unwrap();
        m.materials = vec!["a".into(), "b".into()];
        m.submeshes = vec![
            crate::SubMesh { name: "a".into(), material: 0, start: 0, count: 6 },
            crate::SubMesh { name: "b".into(), material: 1, start: 3, count: 3 },
        ];
        let before = m.clone();
        assert!(matches!(auto_unwrap(&mut m, 4.0, 256), Err(MeshOpsError::Invalid(_))));
        assert_eq!(m, before);
        // Two submeshes of the same material may list a triangle twice.
        m.submeshes[1].material = 0;
        assert_eq!(auto_unwrap(&mut m, 4.0, 256).unwrap(), 2);
    }

    #[test]
    fn a_layout_that_fits_only_at_zero_scale_is_not_accepted() {
        // With 8 texels of padding per side, a 16-texel square has no room left for the chart.
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        assert!(crate::unwrap_uvs(&positions, &[0, 1, 2], 8.0, 16, &crate::Limits::default()).is_err());
        let out = crate::unwrap_uvs(&positions, &[0, 1, 2], 8.0, 32, &crate::Limits::default()).unwrap();
        let [a, b, c] = [0, 1, 2].map(|k| Vec2::from_array(out.uvs[out.indices[k] as usize]));
        let area = (b - a).perp_dot(c - a).abs() * 0.5;
        assert!(area > 0.01, "UV area {area}: {:?}", out.uvs);
        assert!(out.uvs.iter().flatten().all(|v| (0.0..=1.0).contains(v)));
    }

    #[test]
    fn weld_ids_survive_extreme_and_non_finite_positions() {
        let p = [Vec3::new(-3e38, 0.0, 0.0), Vec3::new(3e38, 0.0, 0.0), Vec3::new(3e38, 0.0, 0.0), Vec3::new(0.0, 0.0, 0.0)];
        assert_eq!(weld_ids(&p).unwrap(), vec![0, 1, 1, 2], "far-apart points stay apart and equal points weld");
        let q = [Vec3::ZERO, Vec3::X, Vec3::new(f32::NAN, 0.0, 0.0), Vec3::X];
        let ids = weld_ids(&q).unwrap();
        assert_eq!((ids[0], ids[1], ids[3]), (0, 1, 1));
        assert!(crate::weld(&[[0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0]], &crate::Limits::default()).is_err());
        // The grid follows a diagonal far below 1e-6, and a far-away point welds with its copy.
        for s in [1e-20f32, 1e-30, 1e-40] {
            let tiny = [Vec3::ZERO, Vec3::new(s, 0.0, 0.0), Vec3::new(s, 0.0, 0.0), Vec3::new(2.0 * s, 0.0, 0.0)];
            assert_eq!(weld_ids(&tiny).unwrap(), vec![0, 1, 1, 2], "scale {s}");
        }
        assert_eq!(weld_ids(&[Vec3::splat(3e38); 2]).unwrap(), vec![0, 0]);
        assert_eq!(weld_ids(&[]).unwrap(), Vec::<u32>::new());
    }

    #[test]
    fn unwrap_gives_the_same_layout_at_extreme_scales() {
        let cube = primitives::cube(2.0);
        let l = crate::Limits::default();
        let at = |s: f32| -> Vec<[f32; 3]> { cube.positions.iter().map(|p| (*p * s).to_array()).collect() };
        let unit = crate::unwrap_uvs(&at(1.0), &cube.indices, 4.0, 256, &l).unwrap();
        assert!(unit.charts >= 6);
        // Powers of two scale and divide back without rounding.
        for exponent in [126, 100, -100] {
            let scaled = crate::unwrap_uvs(&at(2f32.powi(exponent)), &cube.indices, 4.0, 256, &l).unwrap();
            assert_eq!(scaled, unit, "scale 2^{exponent}");
        }
    }

    fn quad() -> Mesh {
        let p = vec![Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Y];
        Mesh::from_parts(p, None, Vec::new(), vec![0, 1, 2, 0, 2, 3], "m").unwrap()
    }

    fn submesh(material: usize, start: u32, count: u32) -> crate::SubMesh {
        crate::SubMesh { name: "s".into(), material, start, count }
    }

    #[test]
    fn tiny_quads_keep_their_shared_chart_edge() {
        let mut mesh = quad();
        for position in &mut mesh.positions {
            *position *= 2.0_f32.powi(-42);
        }
        assert_eq!(auto_unwrap(&mut mesh, 4.0, 16).unwrap(), 1);
        assert_eq!(weld_ids(&[Vec3::ONE; 4]).unwrap(), vec![0; 4]);
    }

    #[test]
    fn nonempty_all_collinear_meshes_are_rejected_unchanged() {
        for positions in [vec![Vec3::ZERO, Vec3::X, Vec3::X * 2.0], {
            let d = Vec3::new(1.0, 17.0, 0.0);
            vec![Vec3::ZERO, d * (3.0 * 2.0_f32.powi(-49)), d]
        }] {
            let mut mesh = Mesh::from_parts(positions, Some(vec![Vec3::Z; 3]), Vec::new(), vec![0, 1, 2], "m").unwrap();
            let before = mesh.clone();
            assert!(auto_unwrap(&mut mesh, 4.0, 256).is_err());
            assert_eq!(mesh, before);
        }
    }

    #[test]
    fn missing_normals_keep_tiny_and_large_face_directions() {
        for scale in [1e-25, 1e25] {
            let mesh = Mesh { positions: vec![Vec3::ZERO, Vec3::Y * scale, Vec3::Z * scale], indices: vec![0, 1, 2], ..Mesh::default() };
            assert_eq!(mesh.smooth_normals().unwrap(), vec![Vec3::X; 3], "scale={scale}");
        }
    }

    #[test]
    fn incomplete_or_unaligned_submeshes_leave_the_layout_unchanged() {
        let original = primitives::try_cube(1.0, &Limits::default()).unwrap();
        for variant in 0..3 {
            let mut mesh = original.clone();
            match variant {
                0 => mesh.submeshes.clear(),
                1 => mesh.submeshes[0].count -= 3,
                _ => {
                    mesh.submeshes[0].start = 1;
                    mesh.submeshes[0].count = 3;
                }
            }
            let before = mesh.clone();
            assert!(auto_unwrap(&mut mesh, 4.0, 256).is_err(), "variant {variant}");
            assert_eq!(mesh, before);
        }
    }

    #[test]
    fn packing_finds_a_small_scale_far_below_the_first_guess() {
        let pad = 1.0 + 262_657.0 / 8_388_608.0;
        let (scale, _, _) = pack(&vec![DVec2::ONE; 511 * 511], &vec![true; 511 * 511], 1054.0, pad as f32).unwrap();
        assert!(scale > 0.0);
        assert!(pack(&vec![DVec2::ONE; 600 * 600], &vec![true; 600 * 600], 1054.0, pad as f32).is_err());
        // The padding alone fills the square: a scale whose charts round away next to it is no fit.
        assert!(pack(&vec![DVec2::ONE; 1024 * 1024], &vec![true; 1024 * 1024], 2048.0, 1.0).is_err());
        // A chart too small to add to its padding does not stop a larger one from packing.
        assert!(pack(&[DVec2::ONE, DVec2::new(2f64.powi(-64), 0.0)], &[true, false], 256.0, 4.0).is_ok());
    }

    #[test]
    fn weld_grid_keeps_distinct_extreme_positions() {
        let positions = [Vec3::splat(-f32::MAX), Vec3::ZERO, Vec3::splat(f32::MAX)];
        assert_eq!(weld_ids(&positions).unwrap(), vec![0, 1, 2]);
    }

    #[test]
    fn packing_preserves_the_requested_resolution_and_border() {
        assert!(pack(&[DVec2::ONE; 2000], &[true; 2000], 128.0, 4.0).is_err());
        assert!(pack(&[DVec2::ONE], &[true], 16.0, 8.0).is_err());
        let (_, resolution, offsets) = pack(&[DVec2::ONE; 2], &[true; 2], 128.0, 4.0).unwrap();
        assert_eq!(resolution, 128.0);
        assert_eq!((offsets[0].x + 4.0) / f64::from(resolution) * 128.0, 4.0);
    }

    #[test]
    fn many_tiny_charts_require_room_at_the_requested_resolution() {
        let mut p = Vec::new();
        let mut idx = Vec::new();
        for i in 0..2000u32 {
            let o = Vec3::new(i as f32 * 3.0, 0.0, 0.0);
            p.extend([o, o + Vec3::X, o + Vec3::Y]);
            idx.extend([i * 3, i * 3 + 1, i * 3 + 2]);
        }
        let mut m = Mesh::from_parts(p, None, Vec::new(), idx, "m").unwrap();
        let before = m.clone();
        assert!(auto_unwrap(&mut m, 4.0, 128).is_err());
        assert_eq!(m, before);
        auto_unwrap(&mut m, 4.0, 512).unwrap();
        assert!(m.uvs.iter().all(|uv| (0.0..=1.0).contains(&uv.x) && (0.0..=1.0).contains(&uv.y)));
    }

    #[test]
    fn rejected_meshes_are_left_unchanged() {
        let mut two_materials = quad();
        two_materials.materials = vec!["a".into(), "b".into()];
        two_materials.submeshes = vec![submesh(0, 0, 6), submesh(1, 3, 3)];
        let mut nan_normal = quad();
        nan_normal.normals = vec![Vec3::INFINITY; 4];
        let mut short_colors = quad();
        short_colors.colors = vec![Vec4::ONE; 2];
        let mut range = quad();
        range.submeshes = vec![submesh(0, 6, 3)];
        let mut nan_position = quad();
        nan_position.positions[2] = Vec3::INFINITY;
        for (name, mut m) in [
            ("two materials", two_materials),
            ("infinite normal", nan_normal),
            ("short colors", short_colors),
            ("range", range),
            ("infinite position", nan_position),
        ] {
            m.uvs.clear();
            let before = m.clone();
            assert!(auto_unwrap(&mut m, 4.0, 256).is_err(), "{name}");
            assert_eq!(m, before, "{name}");
        }
    }

    #[test]
    fn size_limits_are_checked_before_anything_else() {
        // Indices out of range as well: the limit is the error reported.
        let mut m = quad();
        m.indices = vec![0, 1, 9];
        m.submeshes = vec![submesh(0, 0, u32::MAX)];
        let before = m.clone();
        let r = auto_unwrap(&mut m, 4.0, 256);
        assert!(matches!(r, Err(MeshOpsError::TooLarge { .. })), "{r:?}");
        assert_eq!(m, before);
    }

    #[test]
    fn small_charts_far_from_the_origin_keep_their_shape() {
        // A right triangle with 16-unit legs at 1e8, where an f32 position is 8 units apart.
        let o = Vec3::splat(1e8);
        let p = vec![o, o + Vec3::X * 16.0, o + Vec3::Y * 16.0];
        let mut m = Mesh::from_parts(p, None, Vec::new(), vec![0, 1, 2], "m").unwrap();
        auto_unwrap(&mut m, 4.0, 256).unwrap();
        let (a, b, c) = (m.uvs[m.indices[0] as usize], m.uvs[m.indices[1] as usize], m.uvs[m.indices[2] as usize]);
        let (e1, e2) = (b - a, c - a);
        assert!(e1.length() > 0.1 && (e1.length() - e2.length()).abs() < 1e-3, "legs {e1} and {e2}");
        assert!(e1.dot(e2).abs() < 1e-3, "legs {e1} and {e2} are not at a right angle");
    }

    fn uv_box(m: &Mesh, vertices: impl Iterator<Item = u32>) -> (Vec2, Vec2) {
        vertices.fold((Vec2::ONE, Vec2::ZERO), |(lo, hi), v| (lo.min(m.uvs[v as usize]), hi.max(m.uvs[v as usize])))
    }

    #[test]
    fn padding_below_resolution_16_is_measured_at_the_requested_resolution() {
        let eps = 1e-5;
        let mut one = quad();
        auto_unwrap(&mut one, 2.0, 8).unwrap();
        let (lo, hi) = uv_box(&one, one.indices.iter().copied());
        assert!(lo.min_element() >= 2.0 / 8.0 - eps && hi.max_element() <= 1.0 - 2.0 / 8.0 + eps, "box {lo} {hi}");

        let mut two = quad();
        two.positions.extend([Vec3::X * 3.0, Vec3::X * 4.0, Vec3::new(4.0, 1.0, 0.0), Vec3::new(3.0, 1.0, 0.0)]);
        two.indices.extend([4, 5, 6, 4, 6, 7]);
        two.submeshes[0].count = 12;
        assert_eq!(auto_unwrap(&mut two, 1.0, 8).unwrap(), 2);
        let (a_lo, a_hi) = uv_box(&two, two.indices[..6].iter().copied());
        let (b_lo, b_hi) = uv_box(&two, two.indices[6..].iter().copied());
        for (lo, hi) in [(a_lo, a_hi), (b_lo, b_hi)] {
            assert!(lo.min_element() >= 1.0 / 8.0 - eps && hi.max_element() <= 1.0 - 1.0 / 8.0 + eps, "box {lo} {hi}");
        }
        let gap = (b_lo - a_hi).max(a_lo - b_hi).max_element();
        assert!(gap >= 2.0 / 8.0 - eps, "charts {a_lo} {a_hi} and {b_lo} {b_hi} are {gap} apart");
    }

    #[test]
    fn zero_resolution_is_rejected_unchanged() {
        let mut m = quad();
        let before = m.clone();
        let message = auto_unwrap(&mut m, 2.0, 0).unwrap_err().to_string();
        assert!(message.contains("resolution must be at least 1"), "{message}");
        assert_eq!(m, before);
    }

    #[test]
    fn padding_that_fills_the_square_does_not_replace_the_mesh() {
        let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::Y], None, Vec::new(), vec![0, 1, 2], "m").unwrap();
        let before = m.clone();
        assert!(auto_unwrap(&mut m, 128.0, 256).is_err());
        assert_eq!(m, before);
        auto_unwrap(&mut m, 128.0, 512).unwrap();
        let (a, b, c) = (m.uvs[m.indices[0] as usize], m.uvs[m.indices[1] as usize], m.uvs[m.indices[2] as usize]);
        assert!((b - a).length() > 1e-4 && (c - a).length() > 1e-4, "uvs {a} {b} {c}");
    }

    #[test]
    fn a_small_chart_that_rounds_away_next_to_its_padding_is_refused() {
        // The unit chart sets a scale near 250 texels per unit, where 1e-18 units add nothing
        // to 8 texels of padding.
        let sizes = [DVec2::ONE, DVec2::splat(1e-18)];
        let err = pack(&sizes, &[true, true], 256.0, 4.0).unwrap_err();
        assert!(err.to_string().contains("too small"), "{err}");
        // Padding alone fills this square, so the padding error stays.
        let err = pack(&[DVec2::ONE, DVec2::ONE, DVec2::ONE, DVec2::splat(0.5)], &[true; 4], 16.0, 4.0).unwrap_err();
        assert!(err.to_string().contains("padding"), "{err}");
        // The same box from a chart whose faces have no area, such as a collinear face that
        // rounding turned to a diagonal, needs no room.
        assert!(pack(&sizes, &[true, false], 256.0, 4.0).is_ok());
        // Scale 248 does not fit and 124 rounds the small chart away, but 200 fits it.
        let (scale, _, _) = pack(&[DVec2::ONE, DVec2::splat(5e-18)], &[true, true], 256.0, 4.0).unwrap();
        assert!(scale > 124.0 && scale < 248.0, "scale {scale}");
        assert!(pack(&[DVec2::ONE, DVec2::splat(1e-3)], &[true, true], 256.0, 4.0).is_ok());
    }
}
