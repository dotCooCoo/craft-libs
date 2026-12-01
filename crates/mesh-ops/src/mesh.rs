//! The internal triangle mesh.

use glam::{DVec3, Vec2, Vec3, Vec4};

use crate::{Limits, MeshOpsError, Result, check_limit, reserved, try_filled, try_vec};

/// An edge by the bits of its two end positions, the lower one first
type EdgePositions = ([u32; 3], [u32; 3]);
/// The position and UV bits of a corner [`Mesh::wire_edges`] matches twins by.
type WireCorner = (Option<[u32; 3]>, Option<[u32; 2]>);
/// The two corners of an edge, smaller first.
type WireEnds = (WireCorner, WireCorner);

/// A contiguous index range drawn with one material.
#[derive(Clone, Debug, PartialEq)]
pub struct SubMesh {
    pub name: String,
    pub material: usize,
    /// First index (into [`Mesh::indices`]) and index count.
    pub start: u32,
    pub count: u32,
}

/// Triangle mesh in world space. UVs use the glTF convention (origin top-left, v down).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mesh {
    pub positions: Vec<Vec3>,
    pub normals: Vec<Vec3>,
    /// xyz tangent, w bitangent sign.
    pub tangents: Vec<Vec4>,
    pub uvs: Vec<Vec2>,
    /// RGBA vertex colors in 0..1 (glTF: linear; OBJ, PLY: as stored): one per vertex, or empty.
    pub colors: Vec<Vec4>,
    pub indices: Vec<u32>,
    /// Index ranges per material and part (node / object); `name` is the part name.
    pub submeshes: Vec<SubMesh>,
    pub materials: Vec<String>,
    /// Per triangle, bit `i` set when edge `i` (corner `i` to corner `i + 1`) is a diagonal the
    /// importer added to split a polygon, which wireframes leave out. Empty: every edge is real.
    pub diagonals: Vec<u8>,
}

/// Hard cap on mesh size accepted from files (triangles).
pub const MAX_TRIANGLES: usize = 20_000_000;

/// Positions and UVs whose largest magnitude lies between the reciprocal of this and this go
/// into normal, tangent and unwrap arithmetic as they are. Others are divided by the largest
/// magnitude first, so edge lengths, cross products, their products with UVs and the squares of
/// those neither overflow nor underflow. The results depend only on directions, which a uniform
/// scale keeps.
const SAFE_MAGNITUDE: f32 = 1e6;

/// The smallest value [`Mesh::radius`] returns.
const MIN_RADIUS: f32 = 1e-4;

/// MikkTSpace accepts at most this many triangles around one welded vertex.
/// Meshes above this crate's limit use the per-corner fallback.
pub const MAX_MIKKTSPACE_VALENCE: usize = 2_048;

/// Most comparisons MikkTSpace may make welding corners, for which tangents come from it. It
/// compares corners pairwise in buckets that its f32 midpoint cannot split, so `k` corners in
/// one bucket can cost about `k²` comparisons; the sum of `k²` over the buckets stays within
/// this. This crate's own value: the 6,144 corners at the pole of
/// a sphere with 2,048 segments take about 3.8e7.
pub const MAX_MIKKTSPACE_WELD_WORK: u64 = 1 << 27;

/// The vertex copies [`Mesh::try_compute_tangents_splitting`] may make for different tangent
/// frames.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Split {
    /// Copies while the vertex count stays within this; a copy past it is `TooLarge`.
    UpTo(usize),
    /// No copies: a vertex that needs one is an `Invalid` error naming it.
    Refuse,
}

/// `v` at unit length, normalized in `f64`, so a squared length that overflows `f32` or is
/// subnormal there keeps the direction. `None` for a zero or non-finite vector.
pub(crate) fn unit(v: Vec3) -> Option<Vec3> {
    unit_f64(v.as_dvec3()).map(|u| u.as_vec3())
}

/// The index range of a submesh, when it starts and ends on a triangle boundary inside `len`
/// indices.
pub(crate) fn submesh_range(s: &SubMesh, len: usize) -> Option<std::ops::Range<usize>> {
    let end = u64::from(s.start) + u64::from(s.count);
    (s.start.is_multiple_of(3) && s.count.is_multiple_of(3) && end <= len as u64).then_some(s.start as usize..end as usize)
}

/// `listed + add` triangle visits, or `TooLarge` when that is over [`Limits::max_triangles`]
/// (`got` is `u64::MAX` when the sum overflows).
fn within_triangle_limit(listed: u64, add: usize, limits: &Limits) -> Result<u64> {
    let (got, limit) = (listed.saturating_add(add as u64), limits.max_triangles as u64);
    if got > limit { Err(MeshOpsError::TooLarge { what: "triangle count", got, limit }) } else { Ok(got) }
}

/// The parts of each of `ranges` that no earlier one holds: in the order of `ranges`, and
/// ascending within each, so every value the ranges hold comes once, from the first range that
/// holds it. Memory and time grow with the number of ranges, not with their lengths.
fn first_listings(ranges: &[std::ops::Range<usize>]) -> Result<Vec<std::ops::Range<usize>>> {
    listings(ranges, false, "wire edges")
}

/// The parts of `ranges` that each value comes from: the first range that holds it, or the last
/// when `last` is set. The parts are in the order of `ranges` and ascending within each.
fn listings(ranges: &[std::ops::Range<usize>], last: bool, what: &'static str) -> Result<Vec<std::ops::Range<usize>>> {
    use std::cmp::Reverse;
    // The heap keeps the range that owns the current point on top.
    let rank = |i: usize| if last { usize::MAX - i } else { i };
    // Range starts in ascending order, and every start and end once, ascending.
    let mut starts = try_vec(ranges.len(), what)?;
    let mut points = try_vec(ranges.len().saturating_mul(2), what)?;
    for (i, r) in ranges.iter().enumerate().filter(|(_, r)| r.start < r.end) {
        starts.push((r.start, i));
        points.extend([r.start, r.end]);
    }
    starts.sort_unstable();
    points.sort_unstable();
    points.dedup();

    // Sweep the points, keeping the ranges that hold the current point with the earliest on top.
    let mut active = std::collections::BinaryHeap::new();
    reserved(active.try_reserve(starts.len()), what)?;
    let mut parts: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
    let mut next = starts.iter().peekable();
    for (k, &p) in points.iter().enumerate() {
        while let Some(&(_, i)) = next.next_if(|(s, _)| *s == p) {
            active.push(Reverse(rank(i)));
        }
        while active.peek().is_some_and(|Reverse(i)| ranges.get(rank(*i)).is_none_or(|r| r.end <= p)) {
            active.pop();
        }
        let (Some(&Reverse(owner)), Some(&end)) = (active.peek(), points.get(k + 1)) else { continue };
        let owner = rank(owner);
        match parts.last_mut() {
            Some((last, part)) if *last == owner && part.end == p => part.end = end,
            _ => {
                reserved(parts.try_reserve(1), what)?;
                parts.push((owner, p..end));
            }
        }
    }
    parts.sort_unstable_by_key(|(owner, part)| (*owner, part.start));
    let mut out = try_vec(parts.len(), what)?;
    out.extend(parts.into_iter().map(|(_, part)| part));
    Ok(out)
}

/// Whether an array of `len` entries has one per vertex of a mesh with `n` vertices. A mesh
/// without vertices has no attributes to pass on to a mesh it is appended to.
fn per_vertex(len: usize, n: usize) -> bool {
    n > 0 && len == n
}

/// The centroid of a triangle's three UVs, summed in f64: the centroid of finite UVs is finite
/// even when their f32 sum would overflow.
fn uv_centroid(uvs: [Vec2; 3]) -> Vec2 {
    (uvs.iter().map(Vec2::as_dvec2).sum::<glam::DVec2>() / 3.0).as_vec2()
}

/// A copy of `from` in a reserved array, or `OutOfMemory` naming `what`. Copying a `Copy` element
/// does not allocate; [`try_names`] and [`try_submeshes`] copy elements that own a string.
fn try_copy<T: Copy>(from: &[T], what: &'static str) -> Result<Vec<T>> {
    let mut v = try_vec(from.len(), what)?;
    v.extend_from_slice(from);
    Ok(v)
}

/// A copy of `name` in a reserved string, or `OutOfMemory` naming `what`.
fn try_name(name: &str, what: &'static str) -> Result<String> {
    let mut s = String::new();
    reserved(s.try_reserve_exact(name.len()), what)?;
    #[cfg(test)]
    tests::name_copy(what)?;
    s.push_str(name);
    Ok(s)
}

/// Copies of `names`, each in a reserved string, or `OutOfMemory` naming `what`.
fn try_names(names: &[String], what: &'static str) -> Result<Vec<String>> {
    let mut v = try_vec(names.len(), what)?;
    for name in names {
        v.push(try_name(name, what)?);
    }
    Ok(v)
}

/// Copies of `submeshes` with their names in reserved strings, or `OutOfMemory` naming `what`.
fn try_submeshes(submeshes: &[SubMesh], what: &'static str) -> Result<Vec<SubMesh>> {
    let mut v = try_vec(submeshes.len(), what)?;
    for s in submeshes {
        v.push(SubMesh { name: try_name(&s.name, what)?, material: s.material, start: s.start, count: s.count });
    }
    Ok(v)
}

/// `Invalid` unless the index count is a multiple of 3, every index names one of `positions` and
/// every position is finite. Positions are `Vec3` or `[f32; 3]`.
pub(crate) fn check_triangles<V: Copy + Into<Vec3>>(positions: &[V], indices: &[u32]) -> Result<()> {
    let n = positions.len();
    if !indices.len().is_multiple_of(3) {
        return Err(MeshOpsError::Invalid("index count is not a multiple of 3".into()));
    }
    if let Some(bad) = indices.iter().find(|&&i| i as usize >= n) {
        return Err(MeshOpsError::Invalid(format!("index {bad} out of range ({n} vertices)")));
    }
    if positions.iter().any(|&p| !p.into().is_finite()) {
        return Err(MeshOpsError::Invalid("non-finite position".into()));
    }
    Ok(())
}

/// The cross product of the edges of the triangle `a, b, c` in `f64`: twice its area times its
/// unit normal, on the side from which its corners run counterclockwise. The edges are taken from
/// the corner opposite the longest edge, so the two shorter edges keep their direction when a
/// difference of corners far apart rounds: for corners `(2^80, 2^80, 0)`, `(0, 0, 0)` and
/// `(0, 1, 0)` the edges from the first corner round to one direction, and the edges from the
/// third corner give -Z. A component no larger than the rounding the edges can carry (a thin
/// triangle whose short edges both round, such as corners `(2^80, 2^80, 0)`, `(0, -1, 0)` and
/// `(-2^80, -2^80, 0)`) is computed again from the exact products of the corners.
pub(crate) fn face_cross(a: DVec3, b: DVec3, c: DVec3) -> DVec3 {
    let (ab, bc, ca) = (b - a, c - b, a - c);
    let (ab2, bc2, ca2) = (ab.length_squared(), bc.length_squared(), ca.length_squared());
    let (u, v) = if ab2 >= bc2 && ab2 >= ca2 {
        (ca, -bc)
    } else if bc2 >= ca2 {
        (ab, -ca)
    } else {
        (bc, -ab)
    };
    let fast = u.cross(v);
    // Component k is u_i v_j - u_j v_i. Each edge difference rounds once, and each product and
    // their difference once more, so its error stays below a few `f64` steps of
    // |u_i v_j| + |u_j v_i|. A bound of zero means both products are exactly zero.
    let component = |k: usize| {
        let (i, j) = ((k + 1) % 3, (k + 2) % 3);
        let bound = 8.0 * f64::EPSILON * ((u[i] * v[j]).abs() + (u[j] * v[i]).abs());
        if bound > 0.0 && fast[k].abs() <= bound { exact_cross_component([a[i], a[j]], [b[i], b[j]], [c[i], c[j]]) } else { fast[k] }
    };
    DVec3::new(component(0), component(1), component(2))
}

/// `(b - a) × (c - a)` of three points in a plane, as `a × b + b × c + c × a`: each of the six
/// products is split into its rounded value and its rounding error, and the twelve parts are
/// added exactly ([`exact_sum`]), so the sign is exact and the value rounds about once.
fn exact_cross_component(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    let products = [(a[0], b[1]), (-a[1], b[0]), (b[0], c[1]), (-b[1], c[0]), (c[0], a[1]), (-c[1], a[0])];
    let mut terms = [0.0f64; 12];
    for (k, (x, y)) in products.into_iter().enumerate() {
        let p = x * y;
        terms[2 * k] = p;
        terms[2 * k + 1] = x.mul_add(y, -p);
    }
    exact_sum(&terms)
}

/// `a + b` and the rounding error of that sum (Knuth's two-sum).
pub(crate) fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

/// The sum of `N` terms, kept exactly as an expansion of non-overlapping parts (Shewchuk's
/// grow-expansion, <https://people.eecs.berkeley.edu/~jrs/papers/robustr.pdf>) and added from the
/// smallest part up: the sign is exact and the value is the exact sum rounded about once.
pub(crate) fn exact_sum<const N: usize>(terms: &[f64; N]) -> f64 {
    let mut parts = [0.0f64; N];
    for (len, &t) in terms.iter().enumerate() {
        let mut q = t;
        for p in &mut parts[..len] {
            let (s, e) = two_sum(q, *p);
            *p = e;
            q = s;
        }
        parts[len] = q;
    }
    parts.iter().sum()
}

/// The unit normal of the triangle `a, b, c`, on the side from which its corners run
/// counterclockwise, or +Z when the triangle has no area. The cross product of its edges is
/// taken in `f64` with [`face_cross`], where it neither overflows nor rounds to zero for finite
/// `f32` corners.
pub(crate) fn face_normal(a: Vec3, b: Vec3, c: Vec3) -> Vec3 {
    face_cross(a.as_dvec3(), b.as_dvec3(), c.as_dvec3()).try_normalize().map_or(Vec3::Z, |n| n.as_vec3())
}

/// A mesh with one vertex per triangle corner, as [`flat_corners`] makes it.
pub(crate) struct FlatCorners {
    pub positions: Vec<Vec3>,
    /// The [`face_normal`] of each vertex's triangle.
    pub normals: Vec<Vec3>,
    /// `0, 1, 2, ...`: the triangles in the input's order.
    pub indices: Vec<u32>,
    /// The input vertex each vertex copies.
    pub source: Vec<u32>,
}

/// One vertex per corner of the triangles `indices` lists, with its triangle's [`face_normal`].
/// The counts are checked against `limits` (the output has a vertex per index) and the
/// triangles with [`check_triangles`] before any memory is reserved. Positions are `Vec3` or
/// `[f32; 3]`, read where a triangle uses them.
pub(crate) fn flat_corners<V: Copy + Into<Vec3>>(positions: &[V], indices: &[u32], limits: &Limits) -> Result<FlatCorners> {
    check_limit("vertex count", positions.len(), limits.max_vertices)?;
    check_limit("triangle count", indices.len() / 3, limits.max_triangles)?;
    check_limit("vertex count", indices.len(), limits.max_vertices)?;
    let count = u32::try_from(indices.len()).map_err(|_| MeshOpsError::Invalid("index count does not fit in u32".into()))?;
    check_triangles(positions, indices)?;
    let mut out = FlatCorners {
        positions: try_vec(indices.len(), "positions")?,
        normals: try_vec(indices.len(), "normals")?,
        indices: try_vec(indices.len(), "indices")?,
        source: try_vec(indices.len(), "vertex sources")?,
    };
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let (Some(&pa), Some(&pb), Some(&pc)) = (positions.get(a as usize), positions.get(b as usize), positions.get(c as usize)) else {
            return Err(MeshOpsError::Invalid(format!("triangle ({a}, {b}, {c}) is out of range ({} vertices)", positions.len())));
        };
        let (pa, pb, pc) = (pa.into(), pb.into(), pc.into());
        let normal = face_normal(pa, pb, pc);
        out.positions.extend([pa, pb, pc]);
        out.normals.extend([normal; 3]);
        out.source.extend([a, b, c]);
    }
    out.indices.extend(0..count);
    Ok(out)
}

/// The value of `values` for each of `source`, or an empty array when `values` is empty.
fn gather<T: Copy>(values: &[T], source: &[u32], what: &'static str) -> Result<Vec<T>> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = try_vec(source.len(), what)?;
    for &s in source {
        let value = values.get(s as usize).ok_or_else(|| MeshOpsError::Invalid(format!("vertex {s} has no {what}")))?;
        out.push(*value);
    }
    Ok(out)
}

impl Mesh {
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    /// Axis-aligned bounds of the finite positions (zero box when there are none). Non-finite
    /// positions are left out, so one cannot turn the box into NaN or hide a coordinate.
    pub fn bounds(&self) -> (Vec3, Vec3) {
        self.positions
            .iter()
            .filter(|p| p.is_finite())
            .fold(None, |b: Option<(Vec3, Vec3)>, p| Some(b.map_or((*p, *p), |(lo, hi)| (lo.min(*p), hi.max(*p)))))
            .unwrap_or((Vec3::ZERO, Vec3::ZERO))
    }

    /// Bounding-sphere radius around the bounds center, at least 1e-4. Bounds wider than
    /// `f32::MAX` give `f32::MAX`.
    pub fn radius(&self) -> f32 {
        let (lo, hi) = self.bounds();
        let half = hi * 0.5 - lo * 0.5;
        let largest = half.abs().max_element();
        let length = if largest > SAFE_MAGNITUDE { (half / largest).length() * largest } else { (hi - lo).length() * 0.5 };
        length.clamp(MIN_RADIUS, f32::MAX)
    }

    /// Vertex indices of triangle `t`.
    pub fn tri(&self, t: usize) -> Option<[usize; 3]> {
        let start = t.checked_mul(3)?;
        let i = self.indices.get(start..start.checked_add(3)?)?;
        Some([i[0] as usize, i[1] as usize, i[2] as usize])
    }

    /// The edges wireframes draw: each vertex pair once (smaller index first), leaving out
    /// polygon diagonals ([`Mesh::diagonals`]) unless only one triangle hides an edge between
    /// corners at those positions with those UVs (a UV seam split it from its twin), per material
    /// in `0..materials.len().max(1)`. Twins are matched by position and UV, so a diagonal stays
    /// hidden when each of its triangles has its own copies of the vertices, as after
    /// [`Mesh::try_flat_normals`]; two coincident polygons whose diagonals have no twin of their
    /// own, at the same positions with the same UVs, hide each other's diagonal. A triangle that
    /// several submeshes of one material list counts once for an edge. The triangles the
    /// submeshes list (a triangle counts again for each submesh that lists it) over
    /// [`Limits::max_triangles`] are `TooLarge`.
    pub fn wire_edges(&self, limits: &Limits) -> Result<Vec<Vec<(u32, u32)>>> {
        // Signed zero is the same position or UV on either side of a split vertex.
        let bits = |value: f32| if value == 0.0 { 0 } else { value.to_bits() };
        let corner = |index: u32| -> WireCorner {
            (self.positions.get(index as usize).map(|p| p.to_array().map(bits)), self.uvs.get(index as usize).map(|uv| uv.to_array().map(bits)))
        };
        let groups = self.ranges_by_material(limits)?;
        let mut out = try_vec(groups.len(), "wire edges")?;
        for ranges in &groups {
            // Edge → (real in some triangle, its corners), in first-seen order.
            let mut edges: Vec<((u32, u32), bool, WireEnds)> = Vec::new();
            let mut at: std::collections::HashMap<(u32, u32), usize> = std::collections::HashMap::new();
            // Corners of a diagonal → triangles that hide an edge between such corners.
            let mut twins: std::collections::HashMap<WireEnds, u8> = std::collections::HashMap::new();
            // Each listed triangle once, where its first submesh lists it.
            for r in first_listings(ranges)? {
                for t in r {
                    let Some(v) = self.indices.get(t * 3..t * 3 + 3) else { continue };
                    let hidden = self.diagonals.get(t).copied().unwrap_or(0);
                    for (i, (a, b)) in [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])].into_iter().enumerate() {
                        let key = (a.min(b), a.max(b));
                        let real = hidden >> i & 1 == 0;
                        let (ca, cb) = (corner(a), corner(b));
                        let ends = if ca <= cb { (ca, cb) } else { (cb, ca) };
                        let e = match at.get(&key) {
                            Some(&e) => e,
                            None => {
                                reserved(edges.try_reserve(1), "wire edges")?;
                                reserved(at.try_reserve(1), "wire edges")?;
                                edges.push((key, false, ends));
                                at.insert(key, edges.len() - 1);
                                edges.len() - 1
                            }
                        };
                        if let Some((_, r, _)) = edges.get_mut(e) {
                            *r |= real;
                        }
                        if !real {
                            reserved(twins.try_reserve(1), "wire edges")?;
                            let n = twins.entry(ends).or_insert(0);
                            *n = n.saturating_add(1);
                        }
                    }
                }
            }
            let mut kept = try_vec(edges.len(), "wire edges")?;
            kept.extend(edges.into_iter().filter(|(_, real, ends)| *real || twins.get(ends).copied() == Some(1)).map(|(k, ..)| k));
            out.push(kept);
        }
        Ok(out)
    }

    /// Edges where the UV layout splits: two triangles meet there in 3D but not in UV space, per
    /// material in `0..materials.len().max(1)`. An edge between two vertices at one position is
    /// not listed, and a triangle with two corners at one position connects its two other edges
    /// in UV space, as the corners of a pole row do. The triangles the submeshes list (a triangle
    /// counts again for each submesh that lists it) over [`Limits::max_triangles`] are
    /// `TooLarge`.
    pub fn uv_seam_edges(&self, limits: &Limits) -> Result<Vec<Vec<(u32, u32)>>> {
        // Signed zero denotes the same position on either side of an imported seam
        let bits = |position: Vec3| position.to_array().map(|coordinate| if coordinate == 0.0 { 0 } else { coordinate.to_bits() });
        let groups = self.ranges_by_material(limits)?;
        let mut seams: Vec<Vec<(u32, u32)>> = try_filled(groups.len(), Vec::new(), "UV seams")?;
        // Match across materials before grouping the lines for texture-set visibility
        let mut sides: std::collections::HashMap<EdgePositions, Vec<(u32, u32, usize)>> = std::collections::HashMap::new();
        // A triangle with two corners at one position joins its two edges to the third corner in UV space
        let mut joins: std::collections::HashMap<EdgePositions, Vec<[(u32, u32); 2]>> = std::collections::HashMap::new();
        let canonical = |from: u32, to: u32, from_bits: [u32; 3], to_bits: [u32; 3]| {
            if from_bits <= to_bits { ((from_bits, to_bits), (from, to)) } else { ((to_bits, from_bits), (to, from)) }
        };
        for (material, ranges) in groups.iter().enumerate() {
            // Each listed triangle once, where its first submesh lists it.
            for triangle in first_listings(ranges)?.into_iter().flatten() {
                let Some(corners) = self.indices.get(triangle * 3..triangle * 3 + 3) else { continue };
                let Some(corner_bits) =
                    corners.iter().map(|&corner| self.positions.get(corner as usize).map(|p| bits(*p))).collect::<Option<Vec<_>>>()
                else {
                    continue;
                };

                for (a, b) in [(0, 1), (1, 2), (2, 0)] {
                    // An edge between two vertices at one position has no length to draw
                    if corner_bits[a] == corner_bits[b] {
                        let c = 3 - a - b;
                        if corner_bits[c] != corner_bits[a] {
                            let (edge, first) = canonical(corners[a], corners[c], corner_bits[a], corner_bits[c]);
                            let (_, second) = canonical(corners[b], corners[c], corner_bits[b], corner_bits[c]);
                            reserved(joins.try_reserve(1), "UV seams")?;
                            let list = joins.entry(edge).or_default();
                            reserved(list.try_reserve(1), "UV seams")?;
                            list.push([first, second]);
                        }
                        continue;
                    }
                    let (edge, pair) = canonical(corners[a], corners[b], corner_bits[a], corner_bits[b]);
                    reserved(sides.try_reserve(1), "UV seams")?;
                    let list = sides.entry(edge).or_default();
                    reserved(list.try_reserve(1), "UV seams")?;
                    list.push((pair.0, pair.1, material));
                }
            }
        }

        let uv = |index: u32| self.uvs.get(index as usize).copied();
        for (edge, pairs) in sides {
            // Group the UV layouts of this edge, joining the layouts a collapsed triangle connects
            let mut layouts = Vec::new();
            for &(from, to, _) in &pairs {
                if !layouts.contains(&(uv(from), uv(to))) {
                    layouts.push((uv(from), uv(to)));
                }
            }
            let mut group: Vec<usize> = (0..layouts.len()).collect();
            for [first, second] in joins.get(&edge).into_iter().flatten() {
                let find = |(from, to): (u32, u32)| layouts.iter().position(|layout| *layout == (uv(from), uv(to)));
                if let (Some(first), Some(second)) = (find(*first), find(*second)) {
                    let (kept, merged) = (group[first], group[second]);
                    for g in &mut group {
                        if *g == merged {
                            *g = kept;
                        }
                    }
                }
            }

            if group.iter().any(|&g| g != group[0]) {
                for (from, to, material) in pairs {
                    if let Some(edges) = seams.get_mut(material) {
                        reserved(edges.try_reserve(1), "UV seams")?;
                        edges.push((from.min(to), from.max(to)));
                    }
                }
            }
        }
        for edges in &mut seams {
            edges.sort_unstable();
            edges.dedup();
        }

        Ok(seams)
    }

    /// Material of triangle `t`.
    pub fn material_of(&self, t: usize) -> Option<usize> {
        let idx = u64::try_from(t.checked_mul(3)?).ok()?;
        self.submeshes.iter().find(|s| idx >= u64::from(s.start) && idx < u64::from(s.start) + u64::from(s.count)).map(|s| s.material)
    }

    /// Triangle index range belonging to material `m` (all submeshes of that material), within
    /// the index buffer.
    pub fn triangles_of(&self, m: usize) -> impl Iterator<Item = usize> + '_ {
        self.submeshes.iter().filter(move |s| s.material == m).flat_map(move |s| self.listed(s))
    }

    /// The triangles of submesh `s` within the index buffer, as [`Mesh::triangles_of`] visits
    /// them.
    fn listed(&self, s: &SubMesh) -> std::ops::Range<usize> {
        let end = (u64::from(s.start) + u64::from(s.count)).min(self.indices.len() as u64);
        (s.start / 3) as usize..(end / 3) as usize
    }

    /// Material `m`'s triangles as ranges in listing order, each triangle once: at its first
    /// listing, or at its last when `last` is set. The memory used grows with the number of `m`'s
    /// submeshes, not with how many triangles they list.
    pub(crate) fn listings_of(&self, m: usize, last: bool, what: &'static str) -> Result<Vec<std::ops::Range<usize>>> {
        let mut ranges = Vec::new();
        for s in self.submeshes.iter().filter(|s| s.material == m) {
            reserved(ranges.try_reserve(1), what)?;
            ranges.push(self.listed(s));
        }
        listings(&ranges, last, what)
    }

    /// How many triangles [`Mesh::triangles_of`] visits for material `m` (a triangle counts again
    /// for each submesh that lists it), or `TooLarge` when that is over [`Limits::max_triangles`].
    fn listed_of(&self, m: usize, limits: &Limits) -> Result<usize> {
        let mut listed = 0u64;
        for s in self.submeshes.iter().filter(|s| s.material == m) {
            listed = within_triangle_limit(listed, self.listed(s).len(), limits)?;
        }
        // At most `max_triangles`, a usize.
        Ok(listed as usize)
    }

    /// Whether a submesh of a material other than `m` lists a triangle that a submesh of `m`
    /// lists. The memory used grows with the number of `m`'s submeshes, not with the mesh.
    fn listed_by_other(&self, m: usize) -> Result<bool> {
        let mut own = Vec::new();
        for s in self.submeshes.iter().filter(|s| s.material == m) {
            let r = self.listed(s);
            if r.start < r.end {
                reserved(own.try_reserve(1), "material triangles")?;
                own.push(r);
            }
        }
        if own.is_empty() {
            return Ok(false);
        }
        own.sort_unstable_by_key(|r| r.start);
        // Merge overlapping and touching ranges, so the ends ascend with the starts.
        let mut merged: Vec<std::ops::Range<usize>> = try_vec(own.len(), "material triangles")?;
        for r in own {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        Ok(self.submeshes.iter().filter(|s| s.material != m).any(|s| {
            let r = self.listed(s);
            // The first merged range that ends after `r` starts overlaps `r` when it starts before `r` ends.
            let i = merged.partition_point(|x| x.end <= r.start);
            r.start < r.end && merged.get(i).is_some_and(|x| x.start < r.end)
        }))
    }

    /// The triangle ranges of each material in `0..materials.len().max(1)`, in submesh order,
    /// from one pass over the submeshes. The triangles they list (a triangle counts again for
    /// each submesh that lists it) over [`Limits::max_triangles`] are `TooLarge`, before any
    /// memory is reserved.
    fn ranges_by_material(&self, limits: &Limits) -> Result<Vec<Vec<std::ops::Range<usize>>>> {
        let materials = self.materials.len().max(1);
        let mut listed = 0u64;
        for s in self.submeshes.iter().filter(|s| s.material < materials) {
            listed = within_triangle_limit(listed, self.listed(s).len(), limits)?;
        }
        let mut groups = try_vec(materials, "submesh ranges")?;
        groups.resize_with(materials, Vec::new);
        for s in &self.submeshes {
            if let Some(group) = groups.get_mut(s.material) {
                reserved(group.try_reserve(1), "submesh ranges")?;
                group.push(self.listed(s));
            }
        }
        Ok(groups)
    }

    /// Check that attribute arrays agree, every value is finite, every index is in range and
    /// every submesh covers whole triangles inside the index buffer.
    pub fn validate(&self) -> Result<()> {
        let n = self.positions.len();
        if self.normals.len() != n || self.uvs.len() != n || self.tangents.len() != n {
            return Err(MeshOpsError::Invalid(format!(
                "attribute counts differ: {} positions, {} normals, {} uvs, {} tangents",
                n,
                self.normals.len(),
                self.uvs.len(),
                self.tangents.len()
            )));
        }
        if !self.colors.is_empty() && self.colors.len() != n {
            return Err(MeshOpsError::Invalid(format!("{} vertex colors for {n} vertices", self.colors.len())));
        }
        if !self.indices.len().is_multiple_of(3) {
            return Err(MeshOpsError::Invalid("index count is not a multiple of 3".into()));
        }
        if self.triangle_count() > MAX_TRIANGLES {
            return Err(MeshOpsError::Invalid(format!("mesh has more than {MAX_TRIANGLES} triangles")));
        }
        if let Some(bad) = self.indices.iter().find(|i| **i as usize >= n) {
            return Err(MeshOpsError::Invalid(format!("index {bad} out of range ({n} vertices)")));
        }
        if self.positions.iter().any(|p| !p.is_finite()) {
            return Err(MeshOpsError::Invalid("mesh has non-finite positions".into()));
        }
        if self.normals.iter().any(|v| !v.is_finite())
            || self.uvs.iter().any(|v| !v.is_finite())
            || self.tangents.iter().any(|v| !v.is_finite())
            || self.colors.iter().any(|v| !v.is_finite())
        {
            return Err(MeshOpsError::Invalid("mesh has non-finite normals, UVs, tangents or colors".into()));
        }
        for s in &self.submeshes {
            if submesh_range(s, self.indices.len()).is_none() || s.material >= self.materials.len().max(1) {
                return Err(MeshOpsError::Invalid(format!("submesh {} is out of range", s.name)));
            }
        }
        Ok(())
    }

    /// Area-weighted smooth normals over the index buffer, as [`Mesh::try_compute_normals`]
    /// computes them. A triangle with an index past the last vertex is skipped, and a vertex
    /// whose sum is not finite gets +Y. Leaves the normals unchanged when the memory for them
    /// cannot be reserved.
    pub fn compute_normals(&mut self) {
        if let Ok(normals) = self.smooth_normals() {
            self.normals = normals;
        }
    }

    /// Area-weighted smooth normals, one per vertex: each triangle adds the cross product of its
    /// edges, twice its area times its unit normal, to its three vertices, and each sum is brought
    /// to unit length. Vertices are told apart by index, so two vertices at one position (a UV
    /// seam) keep their own normals; [`crate::weld`] gives the ids to merge them first. A vertex
    /// no triangle uses, or whose sum is zero, gets +Y. Tangents are left as they are; call
    /// [`Mesh::try_compute_tangents`] for tangents that follow the new normals.
    ///
    /// An index count that is not a multiple of 3, an index past the last vertex or a non-finite
    /// position is `Invalid`, and a failed reservation is `OutOfMemory`, each with the mesh
    /// unchanged.
    pub fn try_compute_normals(&mut self) -> Result<()> {
        check_triangles(&self.positions, &self.indices)?;
        self.normals = self.smooth_normals()?;
        Ok(())
    }

    /// Flat normals: every triangle corner gets its own vertex, with its triangle's unit normal
    /// (on the side from which its corners run counterclockwise, from the cross product of its
    /// edges in `f64`) and the UV and color of the vertex it copies. A triangle without area gets
    /// +Z. The indices become `0, 1, 2, ...`, so submeshes, materials and polygon diagonals
    /// keep their triangles, and vertices no triangle uses are dropped. When the mesh has one
    /// tangent per vertex, tangents are computed again for the new normals
    /// ([`Mesh::try_compute_tangents`], from zero UVs when the mesh has none, and the UVs stay
    /// empty); otherwise they stay empty.
    ///
    /// An index count that is not a multiple of 3, an index past the last vertex, a non-finite
    /// position, UV or color, or UVs, colors or tangents that are neither empty nor one per vertex
    /// are `Invalid`. More output vertices (one per corner) than [`Limits::max_vertices`], or more
    /// triangles than [`Limits::max_triangles`], are `TooLarge`, and a failed reservation is
    /// `OutOfMemory`. Every error leaves the mesh unchanged.
    pub fn try_flat_normals(&mut self, limits: &Limits) -> Result<()> {
        let n = self.positions.len();
        for (what, len) in [("UVs", self.uvs.len()), ("vertex colors", self.colors.len()), ("tangents", self.tangents.len())] {
            if len != 0 && len != n {
                return Err(MeshOpsError::Invalid(format!("{len} {what} for {n} vertices")));
            }
        }
        if self.uvs.iter().any(|v| !v.is_finite()) || self.colors.iter().any(|v| !v.is_finite()) {
            return Err(MeshOpsError::Invalid("non-finite UV or color".into()));
        }
        let corners = flat_corners(&self.positions, &self.indices, limits)?;
        let mut flat = Mesh {
            uvs: gather(&self.uvs, &corners.source, "UVs")?,
            colors: gather(&self.colors, &corners.source, "colors")?,
            positions: corners.positions,
            normals: corners.normals,
            indices: corners.indices,
            ..Mesh::default()
        };
        if per_vertex(self.tangents.len(), n) {
            flat.try_compute_tangents()?;
            // Tangents for a mesh without UVs come from zero UVs, which the mesh does not keep.
            if self.uvs.is_empty() {
                flat.uvs = Vec::new();
            }
        }
        flat.submeshes = std::mem::take(&mut self.submeshes);
        flat.materials = std::mem::take(&mut self.materials);
        flat.diagonals = std::mem::take(&mut self.diagonals);
        *self = flat;
        Ok(())
    }

    /// The normals [`Mesh::compute_normals`] stores. The face products ([`face_cross`]) are
    /// summed in `f64`, where the cross product of any two `f32` edges neither overflows nor
    /// rounds to zero, so a small face far from the origin keeps its normal.
    pub(crate) fn smooth_normals(&self) -> Result<Vec<Vec3>> {
        let mut sums = try_filled(self.positions.len(), DVec3::ZERO, "normals")?;
        for &[a, b, c] in self.indices.as_chunks::<3>().0 {
            let (a, b, c) = (a as usize, b as usize, c as usize);
            let (Some(pa), Some(pb), Some(pc)) = (self.positions.get(a), self.positions.get(b), self.positions.get(c)) else { continue };
            let face = face_cross(pa.as_dvec3(), pb.as_dvec3(), pc.as_dvec3());
            for v in [a, b, c] {
                if let Some(x) = sums.get_mut(v) {
                    *x += face;
                }
            }
        }
        let mut normals = try_vec(sums.len(), "normals")?;
        normals.extend(sums.into_iter().map(|v| v.try_normalize().map_or(Vec3::Y, |n| n.as_vec3())));
        Ok(normals)
    }

    /// MikkTSpace tangents with per-corner f64 UV-gradient fallback. A mesh with
    /// an index out of range, a non-finite position or UV, a largest absolute position or UV component
    /// outside 1e-6 to 1e6 (zero is fine), only degenerate triangles, more than
    /// [`MAX_MIKKTSPACE_VALENCE`] noncollapsed triangles around one vertex or noncollapsed corners
    /// whose welding would take more than [`MAX_MIKKTSPACE_WELD_WORK`] comparisons does not go to MikkTSpace. Missing
    /// normals are computed and missing UVs are zero. A non-finite normal counts as +Y.
    ///
    /// The indices and the vertex count do not change. Each vertex gets the frame of the first
    /// corner that uses it; a vertex no triangle uses gets +X made perpendicular to its normal.
    /// Faces with coincident corners stay in the mesh but are omitted from MikkTSpace. Their
    /// corners reuse a generated frame for the same vertex when one is available.
    /// Edge-connected regions containing a face whose f32 UV gradients overflow, underflow or reverse the UV orientation use the fallback.
    /// Both paths read the stored UVs with v up, so an unmirrored glTF mapping (v down) gets
    /// `w = +1`. The generated corner frames of a triangle with usable UV
    /// gradients share one handedness sign. The stored per-vertex frames need not: a vertex shared
    /// by mirrored triangles keeps the first one's frame. [`Mesh::compute_tangents_split`] keeps
    /// both sides of a mirrored seam when the mesh passes its input checks (indices in range, an
    /// index count that is a multiple of 3, and no colors or one color per vertex) and each copy's
    /// index fits in `u32`.
    ///
    /// When memory for the normals, UVs, corner frames or tangents runs out, the mesh is left
    /// unchanged; [`Mesh::try_compute_tangents`] reports it.
    pub fn compute_tangents(&mut self) {
        let _ = self.tangents_or_oom();
    }

    /// [`Mesh::compute_tangents`], or `OutOfMemory` before any array of the mesh changes.
    fn tangents_or_oom(&mut self) -> Result<()> {
        let n = self.positions.len();
        if self.all_faces_collapsed() {
            let new_normals = if self.normals.len() != n { self.missing_normals()? } else { None };
            let new_uvs = if self.uvs.len() != n { Some(tangent_buffer(n, Vec2::ZERO, "UVs")?) } else { None };
            let mut tangents = tangent_buffer(n, Vec4::new(1.0, 0.0, 0.0, 1.0), "tangents")?;
            for &index in &self.indices {
                tangents[index as usize].w = -1.0;
            }
            for (tangent, normal) in tangents.iter_mut().zip(new_normals.as_deref().unwrap_or(&self.normals)) {
                let normal = tangent_normal(*normal);
                *tangent = orthonormal(&[normal], 0, *tangent);
            }
            if let Some(normals) = new_normals {
                self.normals = normals;
            }
            if let Some(uvs) = new_uvs {
                self.uvs = uvs;
            }
            self.tangents = tangents;
            return Ok(());
        }
        let mut tangents = tangent_buffer(n, Vec4::ZERO, "tangents")?;
        let corners = self.try_corner_tangents()?;
        for (&index, &t) in self.indices.iter().zip(&corners) {
            if let Some(slot) = tangents.get_mut(index as usize)
                && *slot == Vec4::ZERO
            {
                *slot = t;
            }
        }
        drop(corners);
        for (vertex, tangent) in tangents.iter_mut().enumerate() {
            if *tangent == Vec4::ZERO {
                let normal = tangent_normal(self.normals[vertex]);
                *tangent = orthonormal(&[normal], 0, Vec4::new(1.0, 0.0, 0.0, 1.0));
            }
        }
        self.tangents = tangents;
        Ok(())
    }

    /// Smooth normals for a mesh that lacks them, `None` when they cannot be computed (the
    /// normals then stay as they are), or `OutOfMemory`.
    fn missing_normals(&self) -> Result<Option<Vec<Vec3>>> {
        match self.smooth_normals() {
            Ok(normals) => Ok(Some(normals)),
            Err(e @ MeshOpsError::OutOfMemory(_)) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Whether every index is in range and every triangle has coincident corners.
    fn all_faces_collapsed(&self) -> bool {
        let n = self.positions.len();
        let (triangles, trailing_indices) = self.indices.as_chunks::<3>();
        triangles.iter().all(|vertices| {
            let [Some(a), Some(b), Some(c)] = vertices.map(|index| self.positions.get(index as usize)) else { return false };
            a == b || a == c || b == c
        }) && trailing_indices.iter().all(|&index| (index as usize) < n)
    }

    /// The tangents of [`Mesh::compute_tangents`], with a vertex split where its corners get
    /// different frames (UVs mirrored across it). The first frame stays on the vertex; every
    /// further frame gets a copy of the vertex (position, normal, UV and color), and the corners
    /// with that frame use the copy. A copy whose index would not fit in `u32` is not made, and
    /// those corners keep the first frame. Corners that share a frame get bit-identical tangents.
    ///
    /// This changes the indices and can add vertices. The result lists, in order, the original
    /// vertex each copy was made from, so per-vertex data held outside the mesh can be extended
    /// to match: copy `i` is vertex `old_count + i`.
    ///
    /// [`Mesh::wire_edges`] matches the two sides of a polygon diagonal by position and UV, so a
    /// hidden diagonal stays hidden when its endpoints are split.
    /// Out-of-range indices, an index buffer length that is not a multiple of 3, or a nonempty
    /// colors array whose length differs from the vertex count leave the topology unchanged, compute
    /// tangents with [`Mesh::compute_tangents`], and return an empty list.
    pub fn compute_tangents_split(&mut self) -> Vec<u32> {
        self.try_compute_tangents_splitting(Split::UpTo(usize::MAX)).unwrap_or_default()
    }

    /// [`Mesh::compute_tangents`], or `OutOfMemory` with the mesh unchanged when the memory for
    /// its main arrays (a frame per corner, the normals and UVs it reads or fills in, and the
    /// tangents) cannot be allocated. MikkTSpace's own working memory is not allocated this way.
    pub fn try_compute_tangents(&mut self) -> Result<()> {
        self.tangents_or_oom()
    }

    /// [`Mesh::compute_tangents_split`] with `split` deciding what happens at the first copy a
    /// split would make that `split` does not allow: `TooLarge` for a copy past
    /// [`Split::UpTo`], `Invalid` naming the vertex for [`Split::Refuse`]. The error leaves the
    /// mesh unchanged.
    pub(crate) fn try_compute_tangents_splitting(&mut self, split: Split) -> Result<Vec<u32>> {
        if !self.indices.len().is_multiple_of(3)
            || self.indices.iter().any(|&index| index as usize >= self.positions.len())
            || (!self.colors.is_empty() && self.colors.len() != self.positions.len())
            || self.all_faces_collapsed()
        {
            self.tangents_or_oom()?;
            return Ok(Vec::new());
        }
        let n = self.positions.len();
        // `try_corner_tangents` fills in missing normals and UVs; an error later puts these back.
        let old_normals = if self.normals.len() != n { Some(try_copy(&self.normals, "normals")?) } else { None };
        let old_uvs = if self.uvs.len() != n { Some(try_copy(&self.uvs, "UVs")?) } else { None };
        let mut out = try_filled(n, Vec4::ZERO, "tangents")?;
        let mut indices = try_copy(&self.indices, "indices")?;
        let corners = self.try_corner_tangents()?;
        let bits = frame_bits;
        let mut copies: Vec<(u32, Vec4)> = Vec::new();
        let mut copy_of: std::collections::HashMap<(u32, [u32; 4]), u32> = std::collections::HashMap::new();
        let mut failed = None;
        for (index, &t) in indices.iter_mut().zip(&corners) {
            let v = *index;
            let Some(slot) = out.get_mut(v as usize) else { continue };
            if *slot == Vec4::ZERO {
                *slot = t;
            } else if bits(*slot) != bits(t) {
                if let Some(&copy) = copy_of.get(&(v, bits(t))) {
                    *index = copy;
                } else if let Ok(copy) = u32::try_from(n + copies.len()) {
                    let allowed = match split {
                        Split::UpTo(max_vertices) => check_limit("vertex count", (copy as usize).saturating_add(1), max_vertices),
                        Split::Refuse => Err(MeshOpsError::Invalid(format!("vertex {v} is shared by triangles with different tangent frames"))),
                    };
                    if let Err(e) =
                        allowed.and_then(|()| reserved(copies.try_reserve(1), "tangents")).and_then(|()| reserved(copy_of.try_reserve(1), "tangents"))
                    {
                        failed = Some(e);
                        break;
                    }
                    copies.push((v, t));
                    copy_of.insert((v, bits(t)), copy);
                    *index = copy;
                }
            }
        }
        drop(corners);
        // Reserve the vertex arrays for the copies too, so that an error comes before any change.
        let extra = copies.len();
        let has_colors = self.colors.len() == n;
        let mut sources: Vec<u32> = Vec::new();
        let failed = failed.or_else(|| {
            [
                reserved(sources.try_reserve_exact(extra), "tangents"),
                reserved(out.try_reserve(extra), "tangents"),
                reserved(self.positions.try_reserve(extra), "positions"),
                reserved(self.normals.try_reserve(extra), "normals"),
                reserved(self.uvs.try_reserve(extra), "UVs"),
                if has_colors { reserved(self.colors.try_reserve(extra), "colors") } else { Ok(()) },
            ]
            .into_iter()
            .find_map(Result::err)
        });
        if let Some(e) = failed {
            if let Some(normals) = old_normals {
                self.normals = normals;
            }
            if let Some(uvs) = old_uvs {
                self.uvs = uvs;
            }
            return Err(e);
        }
        self.indices = indices;

        // A vertex no triangle uses gets +X made perpendicular to its normal.
        for (v, tangent) in out.iter_mut().enumerate() {
            if *tangent == Vec4::ZERO {
                let normal = tangent_normal(self.normals.get(v).copied().unwrap_or(Vec3::Y));
                *tangent = orthonormal(&[normal], 0, Vec4::new(1.0, 0.0, 0.0, 1.0));
            }
        }
        out.extend(copies.iter().map(|(_, t)| *t));
        for &(v, _) in &copies {
            let v = v as usize;
            self.positions.push(self.positions.get(v).copied().unwrap_or_default());
            self.normals.push(self.normals.get(v).copied().unwrap_or(Vec3::Y));
            self.uvs.push(self.uvs.get(v).copied().unwrap_or_default());
            if has_colors {
                self.colors.push(self.colors.get(v).copied().unwrap_or(Vec4::ONE));
            }
        }
        self.tangents = out;
        sources.extend(copies.iter().map(|&(v, _)| v));
        Ok(sources)
    }

    /// The tangent frame of every triangle corner, orthonormal to its vertex normal, as
    /// [`Mesh::compute_tangents`] computes them. Missing normals are computed and missing UVs are
    /// set to zero first.
    #[cfg(test)]
    fn corner_tangents(&mut self) -> Vec<Vec4> {
        self.try_corner_tangents().unwrap_or_default()
    }

    /// [`Mesh::corner_tangents`], or `OutOfMemory` before the normals or UVs change.
    fn try_corner_tangents(&mut self) -> Result<Vec<Vec4>> {
        let n = self.positions.len();
        let new_normals = if self.normals.len() != n { self.missing_normals()? } else { None };
        let new_uvs = if self.uvs.len() != n { Some(tangent_buffer(n, Vec2::ZERO, "UVs")?) } else { None };
        let (stored_normals, stored_uvs) = (new_normals.as_deref().unwrap_or(&self.normals), new_uvs.as_deref().unwrap_or(&self.uvs));
        let mut normals = tangent_vec(stored_normals.len(), "normals")?;
        normals.extend(stored_normals.iter().copied().map(tangent_normal));
        let mut uvs = tangent_vec(stored_uvs.len(), "UVs")?;
        uvs.extend(tangent_uvs(stored_uvs));
        let mut corners = tangent_buffer(self.indices.len(), Vec4::ZERO, "tangents")?;

        // MikkTSpace receives noncollapsed faces with valid indices and bounded attributes.
        let usable = in_safe_range(self.positions.iter().flat_map(|p| p.to_array()))
            && in_safe_range(uvs.iter().flat_map(|uv| uv.to_array()))
            && self.indices.iter().all(|&i| (i as usize) < n);
        let mut g = Mikk {
            positions: &self.positions,
            normals: &normals,
            uvs: &uvs,
            indices: &self.indices,
            corners: &mut corners,
            faces: if usable { Mikk::noncollapsed_faces(&self.positions, &self.indices) } else { None },
        };
        let affordable = usable && g.face_count() != 0 && g.affordable();
        let face_count = g.face_count();
        let mut fallback_faces: Vec<usize> = if affordable {
            (0..g.face_count())
                .map(|face| g.original_face(face))
                .filter(|&face| !mikk_uvs_safe(&self.positions, &uvs, &self.indices[face * 3..face * 3 + 3]))
                .collect()
        } else {
            Vec::new()
        };
        if !fallback_faces.is_empty() {
            let welded = tangent_vertex_ids(&self.positions, &normals, &uvs, self.indices.iter().copied());
            let eligible = g.faces.clone().unwrap_or_else(|| (0..self.indices.len() / 3).collect());
            fallback_faces = connected_fallback_faces(&welded, &eligible, &fallback_faces);
            let mut faces = g.faces.take().unwrap_or_else(|| (0..self.indices.len() / 3).collect());
            faces.retain(|face| fallback_faces.binary_search(face).is_err());
            g.faces = Some(faces);
        }
        if !(affordable && g.face_count() != 0 && (g.face_count() == face_count || g.affordable()) && mikktspace::generate_tangents(&mut g)) {
            fill_simple_tangents(&self.positions, &normals, &uvs, &self.indices, g.corners);
            g.fill_collapsed_corners();
        } else {
            let fallback_indices: Vec<u32> = fallback_faces.iter().flat_map(|&face| self.indices[face * 3..face * 3 + 3].iter().copied()).collect();
            let fallback = simple_tangents(&self.positions, &normals, &uvs, &fallback_indices);
            for (slot, face) in fallback_faces.into_iter().enumerate() {
                let start = face * 3;
                g.corners[start..start + 3].copy_from_slice(&fallback[slot * 3..slot * 3 + 3]);
            }
            if g.faces.is_some() {
                g.fill_collapsed_corners();
            }
        }

        for (t, v) in corners.iter_mut().zip(&self.indices) {
            *t = orthonormal(&normals, *v as usize, *t);
        }
        if let Some(normals) = new_normals {
            self.normals = normals;
        }
        if let Some(uvs) = new_uvs {
            self.uvs = uvs;
        }
        Ok(corners)
    }

    /// The UV tiles material `m` covers: integer parts of its triangles' UV centroids (v down),
    /// ascending, each once. Non-finite UVs are skipped, and a tile outside the `i32` range is
    /// `Invalid`. The triangles the material's submeshes
    /// list (a triangle counts again for each submesh that lists it) over
    /// [`Limits::max_triangles`] are `TooLarge`, and a reservation that fails is `OutOfMemory`.
    ///
    /// A centroid gives the same tile here as the centroid [`Mesh::map_material_uvs_with`] passes
    /// to its callback, rounded to `f32` the same way.
    pub fn uv_tiles(&self, m: usize, limits: &Limits) -> Result<Vec<(i32, i32)>> {
        self.listed_of(m, limits)?;
        // Each tile is kept once, so the memory follows the tiles, not the triangles.
        let mut seen = std::collections::HashSet::new();
        // The tile is the floor of the f32 centroid, as `map_material_uvs_with` rounds it. -2^31
        // and 2^31 are exact in f32; a floor in [-2^31, 2^31) fits in i32.
        let tile = |x: f32| {
            let f = x.floor();
            (-2_147_483_648.0..2_147_483_648.0).contains(&f).then_some(f as i32)
        };
        for t in self.listings_of(m, false, "UV tiles")?.into_iter().flatten() {
            let Some(uv) = self.tri(t).and_then(|[a, b, c]| Some(uv_centroid([*self.uvs.get(a)?, *self.uvs.get(b)?, *self.uvs.get(c)?]))) else {
                continue;
            };
            if !uv.is_finite() {
                continue;
            }
            let (Some(x), Some(y)) = (tile(uv.x), tile(uv.y)) else {
                return Err(MeshOpsError::Invalid(format!("UV centroid {uv} is outside the i32 tile range")));
            };
            if !seen.contains(&(x, y)) {
                reserved(seen.try_reserve(1), "UV tiles")?;
                seen.insert((x, y));
            }
        }
        let mut tiles = try_vec(seen.len(), "UV tiles")?;
        tiles.extend(seen);
        // Sorting in place allocates nothing.
        tiles.sort_unstable();
        Ok(tiles)
    }

    /// Remap the UVs of material `m`'s triangles with `f`. Vertices they share with other
    /// materials are duplicated first, so the other triangles keep their UVs. Errors as
    /// [`Mesh::map_material_uvs_with`].
    pub fn map_material_uvs(&mut self, m: usize, f: impl Fn(Vec2) -> Vec2, limits: &Limits) -> Result<()> {
        self.remap_material_uvs(m, false, |_, uv| f(uv), limits)
    }

    /// [`Mesh::map_material_uvs`] where `f` also gets the UV centroid of the triangle each corner
    /// belongs to: piecewise maps (UV tiles of different sizes) then place a corner on a tile
    /// border with its own triangle's tile. A vertex whose corners map to different UVs is split,
    /// one copy per distinct UV; signed zeros compare equal.
    ///
    /// The triangles the material's submeshes list (a triangle counts again for each submesh that
    /// lists it), or the mesh's triangles, over [`Limits::max_triangles`] are `TooLarge`, as are
    /// the mesh's vertices with the copies of its shared and split ones over
    /// [`Limits::max_vertices`]. A mesh without one UV per vertex (no UVs, or a different count)
    /// and a triangle that a submesh of another material also lists are `Invalid`, both before
    /// `f` runs, and a reservation that fails is `OutOfMemory`. Every error leaves the mesh
    /// unchanged; only the vertex count with the split copies is checked after `f` runs.
    ///
    /// Tangents are copied with their vertices and not recomputed. After a map that rotates,
    /// mirrors or skews the UVs, call [`Mesh::try_compute_tangents`] for tangent frames that
    /// follow the new UVs.
    pub fn map_material_uvs_with(&mut self, m: usize, f: impl Fn(Vec2, Vec2) -> Vec2, limits: &Limits) -> Result<()> {
        self.remap_material_uvs(m, true, f, limits)
    }

    /// Calls `f` once per corner when `per_corner` is set, otherwise once per vertex.
    fn remap_material_uvs(&mut self, m: usize, per_corner: bool, f: impl Fn(Vec2, Vec2) -> Vec2, limits: &Limits) -> Result<()> {
        let listed = self.listed_of(m, limits)?;
        let n = self.positions.len();
        check_limit("vertex count", n, limits.max_vertices)?;
        if self.uvs.len() != n {
            return Err(MeshOpsError::Invalid(format!("{} UVs for {n} vertices", self.uvs.len())));
        }
        // The per-triangle mask below has one entry for every triangle of the mesh.
        check_limit("triangle count", self.triangle_count(), limits.max_triangles)?;
        if self.listed_by_other(m)? {
            return Err(MeshOpsError::Invalid("triangle belongs to more than one material".into()));
        }
        let mut material_triangles = try_vec(listed, "material triangles")?;
        material_triangles.extend(self.triangles_of(m));
        let mut in_material = try_filled(self.triangle_count(), false, "material triangles")?;
        for t in &material_triangles {
            if let Some(x) = in_material.get_mut(*t) {
                *x = true;
            }
        }

        // (vertex, place of its triangle's first corner, centroid of its triangle), three per
        // triangle. Reserved before the mesh changes, and sorted in place without allocating.
        let mut vertices = try_vec(if per_corner { 0 } else { listed.saturating_mul(3) }, "material vertices")?;
        // Per vertex: NOT_SHARED, SHARED with a triangle outside the material, or COPIED when it
        // is shared and a triangle of the material uses it, so it gets one copy.
        const NOT_SHARED: u8 = 0;
        const SHARED: u8 = 1;
        const COPIED: u8 = 2;
        let what = "material vertices";
        let mut shared = try_filled(n, NOT_SHARED, what)?;
        for (_, tri) in self.indices.as_chunks::<3>().0.iter().enumerate().filter(|(t, _)| !in_material.get(*t).copied().unwrap_or(false)) {
            for v in tri {
                if let Some(s) = shared.get_mut(*v as usize) {
                    *s = SHARED;
                }
            }
        }
        let mut copied = 0usize;
        for k in material_triangles.iter().flat_map(|t| t * 3..t * 3 + 3) {
            if let Some(s) = self.indices.get(k).and_then(|v| shared.get_mut(*v as usize))
                && *s == SHARED
            {
                *s = COPIED;
                copied += 1;
            }
        }

        let corner_uvs = if per_corner {
            material_triangles.sort_unstable();
            material_triangles.dedup();
            Some(CornerUvs::plan(self, &material_triangles, &f)?)
        } else {
            None
        };

        // The vertices with their copies over `max_vertices` are `TooLarge`. The copies' storage
        // is reserved before the mesh changes; only the copies whose index fits in u32 are made.
        let copied = copied.saturating_add(corner_uvs.as_ref().map_or(0, |c| c.splits.len()));
        check_limit("vertex count", n.saturating_add(copied), limits.max_vertices)?;
        let copies = copied.min(usize::try_from(u64::from(u32::MAX) + 1).unwrap_or(usize::MAX).saturating_sub(n));
        reserved(self.positions.try_reserve(copies), what)?;
        if self.normals.len() == n {
            reserved(self.normals.try_reserve(copies), what)?;
        }
        if self.tangents.len() == n {
            reserved(self.tangents.try_reserve(copies), what)?;
        }
        if self.uvs.len() == n {
            reserved(self.uvs.try_reserve(copies), what)?;
        }
        if self.colors.len() == n {
            reserved(self.colors.try_reserve(copies), what)?;
        }
        let mut duplicates = std::collections::HashMap::new();
        reserved(duplicates.try_reserve(copies), what)?;
        for k in material_triangles.iter().flat_map(|t| t * 3..t * 3 + 3) {
            let Some(&v) = self.indices.get(k) else { continue };
            let v = if shared.get(v as usize) == Some(&COPIED) {
                match duplicates.get(&v) {
                    Some(&copy) => copy,
                    // A vertex past u32::MAX cannot be indexed: the triangle keeps the shared one.
                    None => match self.duplicate_vertex(v as usize) {
                        Some(copy) => *duplicates.entry(v).or_insert(copy),
                        None => v,
                    },
                }
            } else {
                v
            };
            if let Some(i) = self.indices.get_mut(k) {
                *i = v;
            }
        }

        if let Some(corner_uvs) = corner_uvs {
            corner_uvs.apply(self);
            return Ok(());
        }

        for t in &material_triangles {
            let Some(tri) = self.tri(*t) else { continue };
            let centroid = uv_centroid(tri.map(|v| self.uvs.get(v).copied().unwrap_or_default()));
            let place = vertices.len();
            vertices.extend(tri.map(|v| (v, place, centroid)));
        }

        // Each vertex once, with the centroid of the first triangle using it.
        vertices.sort_unstable_by_key(|&(v, place, _)| (v, place));
        vertices.dedup_by_key(|(v, _, _)| *v);
        for (v, _, centroid) in vertices {
            if let Some(uv) = self.uvs.get_mut(v) {
                *uv = f(centroid, *uv);
            }
        }
        Ok(())
    }

    /// Append a copy of vertex `v`; returns its index, or `None` when the new index would not
    /// fit in `u32`. Normals, tangents, UVs and colors are copied where the mesh has one per
    /// vertex; an array without one per vertex is left as it is.
    fn duplicate_vertex(&mut self, v: usize) -> Option<u32> {
        let n = self.positions.len();
        let i = u32::try_from(n).ok()?;
        self.positions.push(self.positions.get(v).copied().unwrap_or_default());
        if self.normals.len() == n {
            self.normals.push(self.normals.get(v).copied().unwrap_or(Vec3::Y));
        }
        if self.tangents.len() == n {
            self.tangents.push(self.tangents.get(v).copied().unwrap_or(Vec4::new(1.0, 0.0, 0.0, 1.0)));
        }
        if self.uvs.len() == n {
            self.uvs.push(self.uvs.get(v).copied().unwrap_or_default());
        }
        if self.colors.len() == n {
            self.colors.push(self.colors.get(v).copied().unwrap_or(Vec4::ONE));
        }
        Some(i)
    }

    /// Append `other`, offsetting indices; its submeshes keep their material indices shifted by
    /// this mesh's material count. Leaves this mesh unchanged when [`Mesh::try_append`] fails.
    pub fn append(&mut self, other: &Mesh) {
        let _ = self.try_append(other);
    }

    /// [`Mesh::append`], or an error when `other` has an index count that is not a multiple of 3,
    /// an index out of range, a submesh that does not start and end on a triangle inside its
    /// indices or a submesh whose material is not in its material list (material 0 when the list
    /// is empty), or when a rebased index or submesh range would not fit in `u32`. When only one
    /// side has normals, UVs or
    /// tangents for every vertex, the other side gets them (computed normals and tangents, zero
    /// UVs, tangents from [`Mesh::compute_tangents`]), so the attribute arrays stay as long as the
    /// positions. A side with submeshes and no material list gets
    /// one unnamed material. A reservation that fails is `OutOfMemory`. Every error leaves this
    /// mesh unchanged.
    pub fn try_append(&mut self, other: &Mesh) -> Result<()> {
        if !other.indices.len().is_multiple_of(3) {
            return Err(MeshOpsError::Invalid("index count is not a multiple of 3".into()));
        }
        if let Some(bad) = other.indices.iter().find(|&&i| i as usize >= other.positions.len()) {
            return Err(MeshOpsError::Invalid(format!("index {bad} out of range ({} vertices)", other.positions.len())));
        }
        if let Some(s) = other.submeshes.iter().find(|s| submesh_range(s, other.indices.len()).is_none()) {
            return Err(MeshOpsError::Invalid(format!("submesh {} is out of range", s.name)));
        }
        // The rule of `validate`: a mesh without a material list uses material 0.
        if let Some(s) = other.submeshes.iter().find(|s| s.material >= other.materials.len().max(1)) {
            return Err(MeshOpsError::Invalid(format!("submesh {} uses material {}, which is not listed", s.name, s.material)));
        }
        let too_large = |what| MeshOpsError::Invalid(format!("the appended {what} do not fit in u32"));
        u32::try_from(self.positions.len()).map_err(|_| too_large("vertices"))?;
        let vertices = self.positions.len().checked_add(other.positions.len()).ok_or(too_large("vertices"))?;
        // The last vertex index is `vertices - 1`.
        if vertices > 0 && u32::try_from(vertices - 1).is_err() {
            return Err(too_large("vertices"));
        }
        let ibase = u32::try_from(self.indices.len()).map_err(|_| too_large("indices"))?;
        let index_count = self.indices.len().checked_add(other.indices.len()).ok_or(too_large("indices"))?;
        u32::try_from(index_count).map_err(|_| too_large("indices"))?;
        // Submeshes of a mesh without a material list use material 0, which gets an unnamed entry
        // so that it stays apart from the other mesh's materials.
        let unnamed = |m: &Mesh| m.materials.is_empty() && !m.submeshes.is_empty();
        let (self_unnamed, other_unnamed) = (unnamed(self), unnamed(other));
        let mbase = self.materials.len() + usize::from(self_unnamed);
        let mut submeshes = try_vec(other.submeshes.len(), "submeshes")?;
        for s in &other.submeshes {
            let start = s.start.checked_add(ibase).ok_or(too_large("submeshes"))?;
            start.checked_add(s.count).ok_or(too_large("submeshes"))?;
            let material = s.material.checked_add(mbase).ok_or(too_large("submeshes"))?;
            submeshes.push(SubMesh { name: try_name(&s.name, "submeshes")?, material, start, count: s.count });
        }
        let names = try_names(&other.materials, "materials")?;

        let complete = |m: &Mesh| {
            (
                per_vertex(m.normals.len(), m.positions.len()),
                per_vertex(m.uvs.len(), m.positions.len()),
                per_vertex(m.tangents.len(), m.positions.len()),
            )
        };
        let ((sn, su, st), (on, ou, ot)) = (complete(self), complete(other));
        let need_tangents = st || ot;
        let (need_normals, need_uvs) = (sn || on || need_tangents, su || ou || need_tangents);
        // A side that lacks an attribute the result needs is filled in on a copy of its vertex
        // arrays, so an error leaves both meshes unchanged.
        let filled = |m: &Mesh, (has_normals, has_uvs, has_tangents): (bool, bool, bool)| -> Result<Option<Mesh>> {
            if (has_normals || !need_normals) && (has_uvs || !need_uvs) && (has_tangents || !need_tangents) {
                return Ok(None);
            }
            let mut w = m.vertex_copy()?;
            if need_normals && !has_normals {
                w.normals = w.smooth_normals()?;
            }
            if need_uvs && !has_uvs {
                w.uvs = try_filled(w.positions.len(), Vec2::ZERO, "UVs")?;
            }
            if need_tangents && !has_tangents {
                w.try_compute_tangents()?;
            }
            Ok(Some(w))
        };
        let other_filled = filled(other, (on, ou, ot))?;
        let mut self_filled = filled(self, (sn, su, st))?;
        let o = other_filled.as_ref().unwrap_or(other);
        let base = self_filled.as_ref().map_or(self.positions.len(), |w| w.positions.len());
        let has_colors = !(self.colors.is_empty() && other.colors.is_empty());
        let has_diagonals = !(self.diagonals.is_empty() && other.diagonals.is_empty());

        // Reserve every array before changing any of them: reserving leaves their contents as
        // they are.
        let wanted = |on: bool, len: usize| if on { len } else { 0 };
        let diagonals = wanted(has_diagonals, (ibase as usize / 3 + other.triangle_count()).saturating_sub(self.diagonals.len()));
        reserved(self.diagonals.try_reserve(diagonals), "diagonals")?;
        let materials = other.materials.len() + usize::from(self_unnamed) + usize::from(other_unnamed);
        reserved(self.materials.try_reserve(materials), "materials")?;
        reserved(self.submeshes.try_reserve(submeshes.len()), "submeshes")?;
        let target: &mut Mesh = match self_filled.as_mut() {
            Some(w) => w,
            None => self,
        };
        reserved(target.positions.try_reserve(o.positions.len()), "positions")?;
        reserved(target.normals.try_reserve(wanted(need_normals, o.normals.len())), "normals")?;
        reserved(target.tangents.try_reserve(wanted(need_tangents, o.tangents.len())), "tangents")?;
        reserved(target.uvs.try_reserve(wanted(need_uvs, o.uvs.len())), "UVs")?;
        let colors = wanted(has_colors, (base + o.positions.len()).saturating_sub(target.colors.len()));
        reserved(target.colors.try_reserve(colors), "colors")?;
        reserved(target.indices.try_reserve(o.indices.len()), "indices")?;

        if let Some(w) = self_filled {
            self.positions = w.positions;
            self.normals = w.normals;
            self.tangents = w.tangents;
            self.uvs = w.uvs;
            self.colors = w.colors;
            self.indices = w.indices;
        }
        let base = base as u32;
        self.positions.extend_from_slice(&o.positions);
        if need_normals {
            self.normals.extend_from_slice(&o.normals);
        } else {
            self.normals.clear();
        }
        if need_tangents {
            self.tangents.extend_from_slice(&o.tangents);
        } else {
            self.tangents.clear();
        }
        if need_uvs {
            self.uvs.extend_from_slice(&o.uvs);
        } else {
            self.uvs.clear();
        }
        if has_colors {
            // Vertices of the side without colors become white.
            self.colors.resize(base as usize, Vec4::ONE);
            self.colors.extend(o.colors.iter().copied().chain(std::iter::repeat(Vec4::ONE)).take(o.positions.len()));
        }
        if has_diagonals {
            self.diagonals.resize(ibase as usize / 3, 0);
            self.diagonals.extend(other.diagonals.iter().copied().chain(std::iter::repeat(0)).take(other.triangle_count()));
        }
        self.indices.extend(o.indices.iter().map(|i| i + base));
        if self_unnamed {
            self.materials.push(String::new());
        }
        self.materials.extend(names);
        if other_unnamed {
            self.materials.push(String::new());
        }
        self.submeshes.extend(submeshes);
        Ok(())
    }

    /// A mesh holding reserved copies of this mesh's vertex attributes and indices, and nothing
    /// else, or `OutOfMemory`.
    fn vertex_copy(&self) -> Result<Mesh> {
        Ok(Mesh {
            positions: try_copy(&self.positions, "positions")?,
            normals: try_copy(&self.normals, "normals")?,
            tangents: try_copy(&self.tangents, "tangents")?,
            uvs: try_copy(&self.uvs, "UVs")?,
            colors: try_copy(&self.colors, "colors")?,
            indices: try_copy(&self.indices, "indices")?,
            ..Mesh::default()
        })
    }

    /// Uniformly scale and translate so the mesh is centered with the given bounding radius. A
    /// radius that is not a finite positive number, or is so large that a corner of the bounds
    /// would pass `f32::MAX`, leaves the mesh unchanged. The center, the scale and each moved
    /// position are computed in `f64` and rounded once, so the bounds of the result are the
    /// requested radius around the origin to `f32` precision even where the center or the size
    /// is not exact in `f32` (corners at x = 16777216 and 16777218 go to -1 and 1).
    pub fn normalize_to(&mut self, radius: f32) {
        if !(radius.is_finite() && radius > 0.0) {
            return;
        }
        let (lo, hi) = self.bounds();
        let (lo, hi) = (lo.as_dvec3(), hi.as_dvec3());
        let c = (lo + hi) * 0.5;
        let length = ((hi - lo) * 0.5).length();
        if length == 0.0 {
            // Every finite position is the center.
            for p in &mut self.positions {
                *p = (p.as_dvec3() - c).as_vec3();
            }
            return;
        }
        let s = f64::from(radius) / length;
        let moved = |p: Vec3| ((p.as_dvec3() - c) * s).as_vec3();
        if !(moved(lo.as_vec3()).is_finite() && moved(hi.as_vec3()).is_finite()) {
            return;
        }
        for p in &mut self.positions {
            *p = moved(*p);
        }
    }

    /// A single-material mesh from raw attributes; computes missing normals and tangents. `uvs`
    /// may be empty; UVs or normals given with another length than `positions` are `Invalid`.
    pub fn from_parts(positions: Vec<Vec3>, normals: Option<Vec<Vec3>>, uvs: Vec<Vec2>, indices: Vec<u32>, material: &str) -> Result<Mesh> {
        Self::from_parts_capped(positions, normals, uvs, indices, material, MAX_TRIANGLES)
    }

    /// [`Mesh::from_parts`] with the triangle cap as a parameter, so a test can reach it with a
    /// small mesh.
    fn from_parts_capped(
        positions: Vec<Vec3>,
        normals: Option<Vec<Vec3>>,
        uvs: Vec<Vec2>,
        indices: Vec<u32>,
        material: &str,
        max_triangles: usize,
    ) -> Result<Mesh> {
        if let Some(bad) = indices.iter().find(|&&i| i as usize >= positions.len()) {
            return Err(MeshOpsError::Invalid(format!("index {bad} out of range ({} vertices)", positions.len())));
        }
        let n = positions.len();
        for (what, len) in [("normals", normals.as_ref().map(Vec::len)), ("UVs", Some(uvs.len()).filter(|len| *len != 0))] {
            if let Some(len) = len.filter(|len| *len != n) {
                return Err(MeshOpsError::Invalid(format!("{len} {what} for {n} vertices")));
            }
        }
        let count = u32::try_from(indices.len()).map_err(|_| MeshOpsError::Invalid("index count does not fit in u32".into()))?;
        // The triangle cap of `validate`, checked before the normals and tangents are computed.
        if indices.len() / 3 > max_triangles {
            return Err(MeshOpsError::Invalid(format!("mesh has more than {max_triangles} triangles")));
        }
        let mut m = Mesh {
            normals: normals.unwrap_or_default(),
            uvs,
            positions,
            indices,
            tangents: Vec::new(),
            colors: Vec::new(),
            submeshes: vec![SubMesh { name: material.into(), material: 0, start: 0, count }],
            materials: vec![material.into()],
            diagonals: Vec::new(),
        };
        if m.normals.len() != m.positions.len() {
            m.try_compute_normals()?;
        }
        m.try_compute_tangents()?;
        m.validate()?;
        Ok(m)
    }

    /// A single-material mesh from plain slices, checked against `limits`: the counts, every
    /// index, every value finite, and normals and UVs (when given) one per position. Leaves
    /// normals, UVs and tangents empty when they are not given.
    pub fn from_slices(
        positions: &[[f32; 3]],
        normals: Option<&[[f32; 3]]>,
        uvs: Option<&[[f32; 2]]>,
        indices: &[u32],
        limits: &Limits,
    ) -> Result<Mesh> {
        check_limit("vertex count", positions.len(), limits.max_vertices)?;
        if !indices.len().is_multiple_of(3) {
            return Err(MeshOpsError::Invalid("index count is not a multiple of 3".into()));
        }
        check_limit("triangle count", indices.len() / 3, limits.max_triangles)?;
        let count = u32::try_from(indices.len()).map_err(|_| MeshOpsError::Invalid("index count does not fit in u32".into()))?;
        if let Some(bad) = indices.iter().find(|&&i| i as usize >= positions.len()) {
            return Err(MeshOpsError::Invalid(format!("index {bad} out of range ({} vertices)", positions.len())));
        }
        let n = positions.len();
        for (what, len) in [("normals", normals.map(<[_]>::len)), ("UVs", uvs.map(<[_]>::len))] {
            if let Some(len) = len.filter(|len| *len != n) {
                return Err(MeshOpsError::Invalid(format!("{len} {what} for {n} vertices")));
            }
        }
        let finite = |v: &[f32]| v.iter().all(|x| x.is_finite());
        if !positions.iter().all(|p| finite(p)) {
            return Err(MeshOpsError::Invalid("non-finite position".into()));
        }
        if !normals.unwrap_or_default().iter().all(|p| finite(p)) {
            return Err(MeshOpsError::Invalid("non-finite normal".into()));
        }
        if !uvs.unwrap_or_default().iter().all(|p| finite(p)) {
            return Err(MeshOpsError::Invalid("non-finite UV".into()));
        }

        let mut mesh = Mesh {
            submeshes: vec![SubMesh { name: "default".into(), material: 0, start: 0, count }],
            materials: vec!["default".into()],
            ..Mesh::default()
        };
        mesh.positions = try_vec(n, "positions")?;
        mesh.positions.extend(positions.iter().map(|p| Vec3::from_array(*p)));
        if let Some(normals) = normals {
            mesh.normals = try_vec(n, "normals")?;
            mesh.normals.extend(normals.iter().map(|p| Vec3::from_array(*p)));
        }
        if let Some(uvs) = uvs {
            mesh.uvs = try_vec(n, "UVs")?;
            mesh.uvs.extend(uvs.iter().map(|p| Vec2::from_array(*p)));
        }
        mesh.indices = try_vec(indices.len(), "indices")?;
        mesh.indices.extend_from_slice(indices);
        Ok(mesh)
    }

    /// Each triangle split into four at its edge midpoints, shared between neighbors. Leaves an
    /// unchanged copy when [`Mesh::try_subdivided`] fails.
    pub fn subdivided(&self) -> Mesh {
        self.try_subdivided(&Limits::default()).unwrap_or_else(|_| self.clone())
    }

    /// [`Mesh::subdivided`] for a mesh that passes the index and submesh checks of
    /// [`Mesh::validate`], with the result checked against `limits`. Normals, tangents, UVs and
    /// colors are interpolated when the mesh has one per vertex; submeshes keep their triangles
    /// and polygon diagonals stay hidden on the halves of their edges.
    pub fn try_subdivided(&self, limits: &Limits) -> Result<Mesh> {
        let n = self.positions.len();
        if !self.indices.len().is_multiple_of(3) {
            return Err(MeshOpsError::Invalid("index count is not a multiple of 3".into()));
        }
        if let Some(bad) = self.indices.iter().find(|&&i| i as usize >= n) {
            return Err(MeshOpsError::Invalid(format!("index {bad} out of range ({n} vertices)")));
        }
        for s in &self.submeshes {
            if submesh_range(s, self.indices.len()).is_none() || s.material >= self.materials.len().max(1) {
                return Err(MeshOpsError::Invalid(format!("submesh {} is out of range", s.name)));
            }
        }
        let triangles = self.triangle_count();
        let out_triangles = triangles.checked_mul(4).ok_or(MeshOpsError::Invalid("too many triangles".into()))?;
        check_limit("triangle count", out_triangles, limits.max_triangles)?;
        check_limit("vertex count", n, limits.max_vertices)?;
        // Each triangle adds at most three midpoints; shared edges add fewer.
        let most_vertices = n.saturating_add(triangles.saturating_mul(3));
        let out_indices = out_triangles.checked_mul(3).ok_or(MeshOpsError::Invalid("too many indices".into()))?;
        let fits = |count: usize| u32::try_from(count).is_ok();
        if !fits(out_indices) || !fits(most_vertices) {
            return Err(MeshOpsError::Invalid("the subdivided mesh does not fit in u32 indices".into()));
        }

        // Diagonals stay empty here and are built below when the input has them. The loop below
        // reserves room for each triangle's midpoints before adding them.
        let mut m = Mesh {
            positions: try_copy(&self.positions, "positions")?,
            normals: try_copy(&self.normals, "normals")?,
            tangents: try_copy(&self.tangents, "tangents")?,
            uvs: try_copy(&self.uvs, "UVs")?,
            colors: try_copy(&self.colors, "colors")?,
            indices: try_vec(out_indices, "indices")?,
            submeshes: try_submeshes(&self.submeshes, "submeshes")?,
            materials: try_names(&self.materials, "materials")?,
            diagonals: Vec::new(),
        };
        let has = |len: usize| len == n;
        let (has_n, has_t, has_uv, has_c) = (has(self.normals.len()), has(self.tangents.len()), has(self.uvs.len()), has(self.colors.len()));
        let mut mids: std::collections::HashMap<(u32, u32), u32> = std::collections::HashMap::new();
        // Midpoints in f64, rounded once: (a + b) * 0.5 overflows in f32 for coordinates near
        // f32::MAX, and a * 0.5 + b * 0.5 rounds each half of a subnormal coordinate away.
        let mid = |m: &mut Mesh, mids: &mut std::collections::HashMap<(u32, u32), u32>, a: u32, b: u32| -> u32 {
            *mids.entry((a.min(b), a.max(b))).or_insert_with(|| {
                let (i, j) = (a as usize, b as usize);
                let half = |x: Vec3, y: Vec3| (x.as_dvec3() + y.as_dvec3()) * 0.5;
                m.positions.push(half(self.positions[i], self.positions[j]).as_vec3());
                // Directions are normalized before the one rounding to `f32`.
                if has_n {
                    m.normals.push(unit_f64(half(self.normals[i], self.normals[j])).map_or(Vec3::ZERO, |u| u.as_vec3()));
                }
                if has_t {
                    let (ti, tj) = (self.tangents[i], self.tangents[j]);
                    m.tangents.push(unit_f64(half(ti.truncate(), tj.truncate())).map_or(Vec3::ZERO, |u| u.as_vec3()).extend(ti.w));
                }
                if has_uv {
                    m.uvs.push(((self.uvs[i].as_dvec2() + self.uvs[j].as_dvec2()) * 0.5).as_vec2());
                }
                if has_c {
                    m.colors.push(((self.colors[i].as_dvec4() + self.colors[j].as_dvec4()) * 0.5).as_vec4());
                }
                // At most n + 3 × triangles vertices, checked to fit above.
                (m.positions.len() - 1) as u32
            })
        };
        let oom = |_| MeshOpsError::OutOfMemory("subdivided vertices");
        for &[a, b, c] in self.indices.as_chunks::<3>().0 {
            // A triangle adds at most three midpoints.
            mids.try_reserve(3).map_err(oom)?;
            m.positions.try_reserve(3).map_err(oom)?;
            if has_n {
                m.normals.try_reserve(3).map_err(oom)?;
            }
            if has_t {
                m.tangents.try_reserve(3).map_err(oom)?;
            }
            if has_uv {
                m.uvs.try_reserve(3).map_err(oom)?;
            }
            if has_c {
                m.colors.try_reserve(3).map_err(oom)?;
            }
            let (ab, bc, ca) = (mid(&mut m, &mut mids, a, b), mid(&mut m, &mut mids, b, c), mid(&mut m, &mut mids, c, a));
            // Checked per triangle, so the result stops growing at most three vertices past the limit.
            check_limit("vertex count", m.positions.len(), limits.max_vertices)?;
            m.indices.extend_from_slice(&[a, ab, ca, ab, b, bc, ca, bc, c, ab, bc, ca]);
        }
        // Children 0 to 2 keep the halves of the parent's edges; child 3 and the edges between
        // children are new, real edges.
        if !self.diagonals.is_empty() {
            m.diagonals = try_vec(out_triangles, "diagonals")?;
            for t in 0..triangles {
                let d = self.diagonals.get(t).copied().unwrap_or(0);
                m.diagonals.extend_from_slice(&[d & 0b101, d & 0b011, d & 0b110, 0]);
            }
        }
        for s in &mut m.submeshes {
            // Validated above: whole triangles inside an index buffer that fits in u32 after × 4.
            s.start *= 4;
            s.count *= 4;
        }
        Ok(m)
    }
}

/// The bit pattern of a tangent frame with `-0.0` read as `0.0`, so frames that compare equal
/// share a vertex.
fn frame_bits(t: Vec4) -> [u32; 4] {
    t.to_array().map(|component| if component == 0.0 { 0 } else { component.to_bits() })
}

fn tangent_normal(normal: Vec3) -> Vec3 {
    normal.as_dvec3().try_normalize().map(|normal| normal.as_vec3()).unwrap_or(Vec3::Y)
}

/// Tangent `t` orthonormalized against the normal of vertex `v`, with degenerate results repaired.
fn orthonormal(normals: &[Vec3], v: usize, t: Vec4) -> Vec4 {
    let n = normals.get(v).copied().unwrap_or(Vec3::Y);
    let (d, normal) = (t.truncate().as_dvec3(), n.as_dvec3());
    let cross = normal.cross(d);
    let o = if cross.is_finite() && cross != DVec3::ZERO {
        let projected = cross.cross(normal);
        projected.try_normalize().map(|o| o.as_vec3())
    } else {
        None
    }
    .unwrap_or_else(|| n.any_orthonormal_vector());
    o.extend(if t.w < 0.0 { -1.0 } else { 1.0 })
}

fn tangent_vertex_ids(positions: &[Vec3], normals: &[Vec3], uvs: &[Vec2], indices: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let bits = |value: f32| if value == 0.0 { 0 } else { value.to_bits() };
    let mut vertices = std::collections::HashMap::new();
    indices
        .into_iter()
        .map(|index| {
            let index = index as usize;
            let (Some(p), Some(n), Some(uv)) = (positions.get(index), normals.get(index), uvs.get(index)) else { return u32::MAX };
            let attributes = [p.x, p.y, p.z, n.x, n.y, n.z, uv.x, uv.y].map(bits);
            let next = vertices.len() as u32;
            *vertices.entry(attributes).or_insert(next)
        })
        .collect()
}

fn connected_fallback_faces(indices: &[u32], eligible: &[usize], seeds: &[usize]) -> Vec<usize> {
    let vertex_count = indices.iter().copied().max().map_or(0, |index| index as usize + 1);
    let mut offsets = vec![0usize; vertex_count + 1];
    for &face in eligible {
        for &vertex in &indices[face * 3..face * 3 + 3] {
            offsets[vertex as usize + 1] += 1;
        }
    }
    for vertex in 1..offsets.len() {
        offsets[vertex] += offsets[vertex - 1];
    }
    let mut incidents = vec![0usize; eligible.len() * 3];
    let mut cursor = offsets.clone();
    for &face in eligible {
        for &vertex in &indices[face * 3..face * 3 + 3] {
            incidents[cursor[vertex as usize]] = face;
            cursor[vertex as usize] += 1;
        }
    }
    drop(cursor);
    let mut selected = vec![false; indices.len() / 3];
    let mut faces = seeds.to_vec();
    for &face in seeds {
        selected[face] = true;
    }
    let mut next = 0;
    let mut visited_edges = std::collections::HashSet::new();
    while let Some(&face) = faces.get(next) {
        next += 1;
        let vertices = &indices[face * 3..face * 3 + 3];
        for edge in 0..3 {
            let (a, b) = (vertices[edge] as usize, vertices[(edge + 1) % 3] as usize);
            if !visited_edges.insert((a.min(b), a.max(b))) {
                continue;
            }
            let vertex = if offsets[a + 1] - offsets[a] <= offsets[b + 1] - offsets[b] { a } else { b };
            for &other in &incidents[offsets[vertex]..offsets[vertex + 1]] {
                if !selected[other] {
                    let triangle = &indices[other * 3..other * 3 + 3];
                    if triangle.contains(&(a as u32)) && triangle.contains(&(b as u32)) {
                        selected[other] = true;
                        faces.push(other);
                    }
                }
            }
        }
    }
    faces.sort_unstable();
    faces
}

/// Per-corner tangents from f64 triangle UV gradients.
/// The UVs that MikkTSpace and the fallback receive. They expect OpenGL texture coordinates
/// (v up); our UVs are glTF (v down). With v negated, the bitangent `cross(N, T) * w` points up
/// the image, as glTF requires. Negating keeps differences in v that `1 - v` would round away.
fn tangent_uvs(uvs: &[Vec2]) -> impl Iterator<Item = Vec2> + '_ {
    uvs.iter().map(|uv| Vec2::new(uv.x, -uv.y))
}

/// An empty array with room for `len` elements, or `OutOfMemory` naming `what`.
fn tangent_vec<T>(len: usize, what: &'static str) -> Result<Vec<T>> {
    #[cfg(test)]
    tests::tangent_allocation(what)?;
    try_vec(len, what)
}

/// `len` copies of `value`, or `OutOfMemory` naming `what`.
fn tangent_buffer<T: Clone>(len: usize, value: T, what: &'static str) -> Result<Vec<T>> {
    let mut v = tangent_vec(len, what)?;
    v.resize(len, value);
    Ok(v)
}

fn simple_tangents(positions: &[Vec3], normals: &[Vec3], uvs: &[Vec2], indices: &[u32]) -> Vec<Vec4> {
    let mut corners = vec![Vec4::ZERO; indices.len()];
    fill_simple_tangents(positions, normals, uvs, indices, &mut corners);
    corners
}

fn wide_cross_difference(x: [f32; 3], y: [f32; 3]) -> f64 {
    let [ax, bx, cx] = x.map(f64::from);
    let [ay, by, cy] = y.map(f64::from);
    let products = [ax * by, -ay * bx, bx * cy, -by * cx, cx * ay, -cy * ax];
    let mut expansion = [0.0; 6];
    let mut length = 0;
    for mut product in products {
        let mut next = 0;
        for index in 0..length {
            let term = expansion[index];
            let sum = product + term;
            let rounded_term = sum - product;
            let error = (product - (sum - rounded_term)) + (term - rounded_term);
            if error != 0.0 {
                expansion[next] = error;
                next += 1;
            }
            product = sum;
        }
        expansion[next] = product;
        length = next + 1;
    }
    expansion[..length].iter().sum()
}

fn wide_uv_origin(uvs: [Vec2; 3]) -> (usize, f64) {
    let determinant = wide_cross_difference(uvs.map(|uv| uv.x), uvs.map(|uv| uv.y));
    let (mut origin, mut conditioning) = (0, -1.0);
    for corner in 0..3 {
        let a = uvs[(corner + 1) % 3].as_dvec2() - uvs[corner].as_dvec2();
        let b = uvs[(corner + 2) % 3].as_dvec2() - uvs[corner].as_dvec2();
        let scale = (a.x * b.y).abs() + (a.y * b.x).abs();
        let quality = if scale > 0.0 { determinant.abs() / scale } else { 0.0 };
        if quality > conditioning {
            (origin, conditioning) = (corner, quality);
        }
    }
    (origin, determinant)
}

fn fallback_gradients(positions: &[Vec3], uvs: &[Vec2], indices: &[u32]) -> Option<(DVec3, DVec3, DVec3, f64)> {
    let &[a, b, c] = indices else { return None };
    let (a, b, c) = (a as usize, b as usize, c as usize);
    let (origin, determinant) = wide_uv_origin([*uvs.get(a)?, *uvs.get(b)?, *uvs.get(c)?]);
    let vertices = [a, b, c];
    let (a, b, c) = (vertices[origin], vertices[(origin + 1) % 3], vertices[(origin + 2) % 3]);
    let (pa, pb, pc) = (positions.get(a)?, positions.get(b)?, positions.get(c)?);
    if pa == pb || pa == pc || pb == pc {
        return None;
    }
    let (ua, ub, uc) = (uvs.get(a)?, uvs.get(b)?, uvs.get(c)?);
    let (e1, e2) = (pb.as_dvec3() - pa.as_dvec3(), pc.as_dvec3() - pa.as_dvec3());
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let u = [ua.x, ub.x, uc.x];
    let v = [ua.y, ub.y, uc.y];
    let components = [[pa.x, pb.x, pc.x], [pa.y, pb.y, pc.y], [pa.z, pb.z, pc.z]];
    let tangent = DVec3::from_array(components.map(|p| wide_cross_difference(p, v))) / determinant;
    let bitangent = DVec3::from_array(components.map(|p| wide_cross_difference(u, p))) / determinant;
    (tangent.is_finite() && bitangent.is_finite()).then_some((tangent, bitangent, e1.cross(e2), determinant))
}

/// A UV's bits, with both signed zeros as 0.
fn uv_key(uv: Vec2) -> [u32; 2] {
    uv.to_array().map(|x| if x == 0.0 { 0 } else { x.to_bits() })
}

/// The new UV of every corner of some triangles, computed before any UV is replaced, and the
/// vertices whose corners map to more than one UV.
struct CornerUvs {
    /// (index position, vertex, new UV) per corner.
    corners: Vec<(usize, usize, Vec2)>,
    /// The key of the first new UV of each vertex.
    first: Vec<Option<[u32; 2]>>,
    /// (vertex, UV key) → its copy, once made, for every further distinct UV of a vertex.
    splits: std::collections::HashMap<(usize, [u32; 2]), Option<u32>>,
}

impl CornerUvs {
    /// Calls `f` with each corner's triangle UV centroid and UV, for each of `triangles`.
    fn plan(mesh: &Mesh, triangles: &[usize], f: &impl Fn(Vec2, Vec2) -> Vec2) -> Result<CornerUvs> {
        let what = "material vertices";
        let mut plan = CornerUvs {
            corners: try_vec(triangles.len().saturating_mul(3), what)?,
            first: try_filled(mesh.positions.len(), None, what)?,
            splits: std::collections::HashMap::new(),
        };
        for &t in triangles {
            let Some(tri) = mesh.tri(t) else { continue };
            let centroid = uv_centroid(tri.map(|v| mesh.uvs.get(v).copied().unwrap_or_default()));
            for (k, v) in (t * 3..t * 3 + 3).zip(tri) {
                let uv = f(centroid, mesh.uvs.get(v).copied().unwrap_or_default());
                plan.corners.push((k, v, uv));
                let key = uv_key(uv);
                match plan.first.get_mut(v) {
                    Some(slot @ None) => *slot = Some(key),
                    Some(Some(first)) if *first != key && !plan.splits.contains_key(&(v, key)) => {
                        reserved(plan.splits.try_reserve(1), what)?;
                        plan.splits.insert((v, key), None);
                    }
                    _ => {}
                }
            }
        }
        Ok(plan)
    }

    /// Writes the new UVs, giving a corner whose UV differs from its vertex's first one a copy of
    /// the vertex it now indexes. A shared vertex's copy keeps its UV, so the planned UVs hold
    /// for it. The copies' storage is reserved by the caller.
    fn apply(mut self, mesh: &mut Mesh) {
        for (k, v, uv) in self.corners {
            let Some(&current) = mesh.indices.get(k) else { continue };
            let key = uv_key(uv);
            let target = if self.first.get(v).copied().flatten() == Some(key) {
                current
            } else {
                match self.splits.get_mut(&(v, key)) {
                    Some(Some(copy)) => *copy,
                    Some(slot @ None) => {
                        // A vertex past u32::MAX cannot be indexed: the corner keeps its vertex.
                        let Some(copy) = mesh.duplicate_vertex(current as usize) else { continue };
                        *slot = Some(copy);
                        copy
                    }
                    None => current,
                }
            };
            if let Some(i) = mesh.indices.get_mut(k) {
                *i = target;
            }
            if let Some(x) = mesh.uvs.get_mut(target as usize) {
                *x = uv;
            }
        }
    }
}

/// `v` scaled to unit length, or `None` when it is zero or not finite. It divides by the largest
/// component first, so a finite vector whose squared length overflows `f64` keeps its direction.
fn unit_f64(v: DVec3) -> Option<DVec3> {
    let largest = v.abs().max_element();
    if largest > 0.0 && largest.is_finite() { (v / largest).try_normalize() } else { None }
}

fn fill_simple_tangents(positions: &[Vec3], normals: &[Vec3], uvs: &[Vec2], indices: &[u32], corners: &mut [Vec4]) {
    corners.fill(Vec4::ZERO);
    let mut valid_faces = Vec::new();
    let mut gradients = Vec::new();
    for (face, vertices) in indices.as_chunks::<3>().0.iter().enumerate() {
        let Some((tangent, bitangent, _, determinant)) = fallback_gradients(positions, uvs, vertices) else { continue };
        valid_faces.push(face);
        gradients.push((tangent, bitangent, determinant));
        for corner in 0..3 {
            let t = unit_f64(tangent).map(|t| t.as_vec3()).unwrap_or(Vec3::X);
            let w = if determinant.is_sign_negative() { -1.0 } else { 1.0 };
            corners[face * 3 + corner] = t.extend(w);
        }
    }
    fn root(parents: &mut [usize], mut at: usize) -> usize {
        while parents[at] != at {
            parents[at] = parents[parents[at]];
            at = parents[at];
        }
        at
    }
    let mut parents: Vec<usize> = (0..valid_faces.len() * 3).collect();
    let welded = tangent_vertex_ids(positions, normals, uvs, valid_faces.iter().flat_map(|&face| indices[face * 3..face * 3 + 3].iter().copied()));
    let mut edges = std::collections::HashMap::new();
    let mut overflow = std::collections::HashMap::new();
    for (slot, &face) in valid_faces.iter().enumerate() {
        for edge in 0..3 {
            let (mut a, mut b) = (slot * 3 + edge, slot * 3 + (edge + 1) % 3);
            let reversed = usize::from(welded[a] > welded[b]);
            if welded[a] > welded[b] {
                std::mem::swap(&mut a, &mut b);
            }
            let key = (welded[a], welded[b], corners[face * 3 + a % 3].w < 0.0, corners[face * 3 + b % 3].w < 0.0);
            // The first waiting occurrence of each direction stays inline; later ones queue in `overflow`.
            let pending: &mut [Option<(usize, usize)>; 2] = edges.entry(key).or_insert([None, None]);
            if let Some((previous_a, previous_b)) = pending[1 - reversed].take() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) = overflow.entry((key, 1 - reversed)) {
                    let queue: &mut std::collections::VecDeque<_> = entry.get_mut();
                    pending[1 - reversed] = queue.pop_front();
                    if queue.is_empty() {
                        entry.remove();
                    }
                }
                if pending.iter().all(Option::is_none) {
                    edges.remove(&key);
                }
                for (current, previous) in [(a, previous_a), (b, previous_b)] {
                    let (a, b) = (root(&mut parents, current), root(&mut parents, previous));
                    parents[a.max(b)] = a.min(b);
                }
            } else if pending[reversed].is_none() {
                pending[reversed] = Some((a, b));
            } else {
                overflow.entry((key, reversed)).or_insert_with(std::collections::VecDeque::new).push_back((a, b));
            }
        }
    }
    drop(edges);
    drop(overflow);
    drop(welded);
    let mut sums = std::collections::HashMap::<usize, DVec3>::new();
    for (slot, &face) in valid_faces.iter().enumerate() {
        let (tangent, ..) = gradients[slot];
        let triangle = &indices[face * 3..face * 3 + 3];
        for corner in 0..3 {
            let normal = normals.get(triangle[corner] as usize).copied().unwrap_or(Vec3::Y).as_dvec3();
            let project = |v: DVec3| v - normal * normal.dot(v);
            let direction = unit_f64(project(tangent)).unwrap_or(DVec3::ZERO);
            let origin = positions[triangle[corner] as usize].as_dvec3();
            let a = project(positions[triangle[(corner + 1) % 3] as usize].as_dvec3() - origin).try_normalize().unwrap_or(DVec3::ZERO);
            let b = project(positions[triangle[(corner + 2) % 3] as usize].as_dvec3() - origin).try_normalize().unwrap_or(DVec3::ZERO);
            let weight = if a == DVec3::ZERO || b == DVec3::ZERO { std::f64::consts::FRAC_PI_2 } else { a.cross(b).length().atan2(a.dot(b)) };
            *sums.entry(root(&mut parents, slot * 3 + corner)).or_default() += direction * weight;
        }
    }
    for (slot, &face) in valid_faces.iter().enumerate() {
        let (gradient, bitangent, _) = gradients[slot];
        for local in 0..3 {
            let index = face * 3 + local;
            let corner = &mut corners[index];
            if let Some(tangent) = sums.get(&root(&mut parents, slot * 3 + local)).and_then(|sum| sum.try_normalize()) {
                let normal = normals.get(indices[index] as usize).copied().unwrap_or(Vec3::Y).as_dvec3();
                let tangent = (tangent - normal * normal.dot(tangent)).normalize_or_zero();
                let gradient = gradient - normal * normal.dot(gradient);
                let bitangent = bitangent - normal * normal.dot(bitangent);
                if tangent.dot(gradient) > 0.0 && (normal.cross(tangent) * f64::from(corner.w)).dot(bitangent) > 0.0 {
                    *corner = tangent.as_vec3().extend(corner.w);
                }
            }
        }
    }
}

fn mikk_uvs_safe(positions: &[Vec3], uvs: &[Vec2], indices: &[u32]) -> bool {
    let [a, b, c] = indices else { return false };
    let (a, b, c) = (*a as usize, *b as usize, *c as usize);
    let (d1, d2) = (uvs[b] - uvs[a], uvs[c] - uvs[a]);
    let (_, wide_determinant) = wide_uv_origin([uvs[a], uvs[b], uvs[c]]);
    let determinant = d1.perp_dot(d2);
    if wide_determinant == 0.0 {
        return determinant == 0.0;
    }
    if determinant.abs() <= f32::MIN_POSITIVE
        || !determinant.is_finite()
        || !determinant.recip().is_finite()
        || determinant.is_sign_negative() != wide_determinant.is_sign_negative()
    {
        return false;
    }
    let (e1, e2) = (positions[b] - positions[a], positions[c] - positions[a]);
    let tangent = e1 * d2.y - e2 * d1.y;
    let bitangent = e2 * d1.x - e1 * d2.x;
    let Some((wide_tangent, wide_bitangent, _, _)) = fallback_gradients(positions, uvs, indices) else { return false };
    [tangent, bitangent, tangent / determinant, bitangent / determinant]
        .into_iter()
        .all(|v| v.length_squared().is_finite() && v.length_squared() > 0.0)
        && (tangent / determinant).as_dvec3().dot(wide_tangent) > 0.0
        && (bitangent / determinant).as_dvec3().dot(wide_bitangent) > 0.0
}

/// Whether the values are finite and their largest magnitude is zero or lies between the
/// reciprocal of [`SAFE_MAGNITUDE`] and it.
fn in_safe_range(values: impl Iterator<Item = f32>) -> bool {
    let mut largest = 0.0_f32;
    for c in values {
        if !c.is_finite() {
            return false;
        }
        largest = largest.max(c.abs());
    }
    largest == 0.0 || (1.0 / SAFE_MAGNITUDE..=SAFE_MAGNITUDE).contains(&largest)
}

/// The arrays MikkTSpace reads, and the tangent of every triangle corner it writes.
struct Mikk<'a> {
    positions: &'a [Vec3],
    normals: &'a [Vec3],
    uvs: &'a [Vec2],
    indices: &'a [u32],
    corners: &'a mut [Vec4],
    faces: Option<Vec<usize>>,
}

impl Mikk<'_> {
    fn face_count(&self) -> usize {
        self.faces.as_ref().map_or(self.indices.len() / 3, Vec::len)
    }

    fn original_face(&self, face: usize) -> usize {
        self.faces.as_ref().map_or(face, |faces| faces.get(face).copied().unwrap_or(0))
    }

    fn vi(&self, face: usize, vert: usize) -> usize {
        let original = self.original_face(face);
        self.indices.get(original * 3 + vert).copied().unwrap_or(0) as usize
    }

    fn noncollapsed_faces(positions: &[Vec3], indices: &[u32]) -> Option<Vec<usize>> {
        let mut remap: Option<Vec<usize>> = None;
        for (face, vertices) in indices.as_chunks::<3>().0.iter().enumerate() {
            let kept = match vertices.map(|vertex| positions.get(vertex as usize)) {
                [Some(a), Some(b), Some(c)] => a != b && a != c && b != c,
                _ => false,
            };
            if kept {
                if let Some(faces) = &mut remap {
                    faces.push(face);
                }
            } else if remap.is_none() {
                remap = Some((0..face).collect());
            }
        }
        remap
    }

    fn fill_collapsed_corners(&mut self) {
        if !self.indices.iter().zip(self.corners.iter()).any(|(&index, &tangent)| (index as usize) < self.positions.len() && tangent == Vec4::ZERO) {
            return;
        }
        let generated_faces: Vec<usize> = self
            .corners
            .as_chunks::<3>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, corners)| corners.iter().all(|corner| *corner != Vec4::ZERO))
            .map(|(face, _)| face)
            .collect();
        let bits = |value: f32| if value == 0.0 { 0 } else { value.to_bits() };
        let attributes = |index: usize| {
            let (p, n, uv) = (self.positions[index], self.normals[index], self.uvs[index]);
            [p.x, p.y, p.z, n.x, n.y, n.z, uv.x, uv.y].map(bits)
        };
        let mut first = vec![None; self.positions.len()];
        for &face in &generated_faces {
            for vertex in 0..3 {
                let corner = face * 3 + vertex;
                let index = self.indices[corner] as usize;
                if index >= self.positions.len() {
                    continue;
                }
                first[index].get_or_insert(self.corners[corner]);
            }
        }
        let generated_count = generated_faces.len() * 3;
        let index_generated = generated_count <= self.indices.len() - generated_count;
        let mut welded: std::collections::HashMap<[u32; 8], Option<Vec4>> = if index_generated {
            std::collections::HashMap::new()
        } else {
            self.indices
                .iter()
                .zip(self.corners.iter())
                .filter(|&(index, tangent)| (*index as usize) < self.positions.len() && *tangent == Vec4::ZERO && first[*index as usize].is_none())
                .map(|(&index, _)| (attributes(index as usize), None))
                .collect()
        };
        if index_generated || !welded.is_empty() {
            for &face in &generated_faces {
                for vertex in 0..3 {
                    let corner = face * 3 + vertex;
                    let index = self.indices[corner] as usize;
                    if index >= self.positions.len() {
                        continue;
                    }
                    let key = attributes(index);
                    if index_generated {
                        welded.entry(key).or_insert(Some(self.corners[corner]));
                    } else if let Some(frame) = welded.get_mut(&key) {
                        frame.get_or_insert(self.corners[corner]);
                    }
                }
            }
        }
        for (&index, tangent) in self.indices.iter().zip(self.corners.iter_mut()) {
            if index as usize >= self.positions.len() {
                continue;
            }
            if *tangent == Vec4::ZERO
                && let Some(Some(frame)) = first.get(index as usize)
            {
                *tangent = *frame;
            } else if *tangent == Vec4::ZERO
                && let Some(Some(frame)) = welded.get(&attributes(index as usize))
            {
                *tangent = *frame;
            }
        }
        self.fill_corners_from_neighbors(&generated_faces);
    }

    /// Gives each corner [`Mikk::fill_collapsed_corners`] found no frame for, in order: the frame
    /// of a generated face across an edge of its own face (the same two vertex indices), the
    /// frame of a generated corner at the same position, the first frame another corner of its
    /// face has, and otherwise MikkTSpace's default frame.
    fn fill_corners_from_neighbors(&mut self, generated_faces: &[usize]) {
        const DEFAULT: Vec4 = Vec4::new(1.0, 0.0, 0.0, -1.0);
        let n = self.positions.len();
        let open = |indices: &[u32; 3], corners: &[Vec4; 3]| indices.iter().zip(corners).any(|(&index, &t)| (index as usize) < n && t == Vec4::ZERO);
        let faces = || self.indices.as_chunks::<3>().0.iter().zip(self.corners.as_chunks::<3>().0);
        if !faces().any(|(indices, corners)| open(indices, corners)) {
            return;
        }
        let bits = |value: f32| if value == 0.0 { 0 } else { value.to_bits() };
        let position = |index: u32| self.positions.get(index as usize).map(|p| p.to_array().map(bits));
        let edges = |[a, b, c]: [u32; 3]| [(a.min(b), a.max(b)), (b.min(c), b.max(c)), (c.min(a), c.max(a))];
        // Only the edges and positions of faces with an open corner are looked up.
        let mut at_edge: std::collections::HashMap<(u32, u32), Option<Vec4>> = std::collections::HashMap::new();
        let mut at_position: std::collections::HashMap<[u32; 3], Option<Vec4>> = std::collections::HashMap::new();
        for (indices, _) in faces().filter(|(indices, corners)| open(indices, corners)) {
            for edge in edges(*indices) {
                at_edge.insert(edge, None);
            }
            for key in indices.iter().filter_map(|&index| position(index)) {
                at_position.insert(key, None);
            }
        }
        for &face in generated_faces {
            let (Some(indices), Some(corners)) = (self.indices.as_chunks::<3>().0.get(face), self.corners.as_chunks::<3>().0.get(face)) else {
                continue;
            };
            for (edge, frame) in edges(*indices).into_iter().zip(corners) {
                if let Some(slot) = at_edge.get_mut(&edge) {
                    slot.get_or_insert(*frame);
                }
            }
            for (&index, frame) in indices.iter().zip(corners) {
                if let Some(slot) = position(index).and_then(|key| at_position.get_mut(&key)) {
                    slot.get_or_insert(*frame);
                }
            }
        }
        let position_donor = |index: u32| position(index).and_then(|key| at_position.get(&key).copied().flatten());
        let (triangles, _) = self.indices.as_chunks::<3>();
        for (indices, corners) in triangles.iter().zip(self.corners.as_chunks_mut::<3>().0) {
            if !indices.iter().zip(corners.iter()).any(|(&index, &t)| (index as usize) < n && t == Vec4::ZERO) {
                continue;
            }
            let adjacent = edges(*indices).into_iter().find_map(|edge| at_edge.get(&edge).copied().flatten());
            let neighbor = corners.iter().copied().find(|&t| t != Vec4::ZERO).or_else(|| indices.iter().find_map(|&index| position_donor(index)));
            // One handedness for the whole face, from its first donor: donors at different
            // positions can have opposite signs.
            let w = adjacent.or(neighbor).map_or(DEFAULT.w, |t| t.w);
            for (&index, corner) in indices.iter().zip(corners.iter_mut()) {
                if (index as usize) < n && *corner == Vec4::ZERO {
                    *corner = adjacent.or_else(|| position_donor(index)).or(neighbor).unwrap_or(DEFAULT).truncate().extend(w);
                }
            }
        }
    }

    /// Whether MikkTSpace's work on this input stays bounded: at most
    /// [`MAX_MIKKTSPACE_VALENCE`] triangles around one vertex, which it visits recursively, one
    /// call per triangle, and at most [`MAX_MIKKTSPACE_WELD_WORK`] for welding.
    fn affordable(&self) -> bool {
        let (valence, weld_work) = self.welding();
        valence <= MAX_MIKKTSPACE_VALENCE && weld_work <= MAX_MIKKTSPACE_WELD_WORK
    }

    /// The most triangles that share one vertex as MikkTSpace sees it, and the sum of the squared
    /// corner counts of its unsplit buckets. It welds corners whose position, normal and UV, as this
    /// type passes them, are equal (0 and -0 alike).
    fn welding(&self) -> (usize, u64) {
        use mikktspace::Geometry;
        let bits = |x: f32| if x == 0.0 { 0 } else { x.to_bits() };
        let mut count: std::collections::HashMap<[u32; 8], usize> = std::collections::HashMap::new();
        let mut positions = Vec::with_capacity(self.num_faces() * 3);
        let mut most = 0;
        for face in 0..self.num_faces() {
            for vert in 0..3 {
                let ([px, py, pz], [nx, ny, nz], [u, v]) = (self.position(face, vert), self.normal(face, vert), self.tex_coord(face, vert));
                let c = count.entry([px, py, pz, nx, ny, nz, u, v].map(bits)).or_insert(0);
                *c += 1;
                most = most.max(*c);
                positions.push((0usize, Vec3::new(px, py, pz)));
            }
        }
        fn bounds(positions: &[(usize, Vec3)]) -> (Vec3, Vec3, usize) {
            let (lo, hi) = positions.iter().fold((Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)), |(lo, hi), &(_, p)| (lo.min(p), hi.max(p)));
            let d = hi - lo;
            let axis = if d.y > d.x && d.y > d.z {
                1
            } else if d.z > d.x {
                2
            } else {
                0
            };
            (lo, hi, axis)
        }
        fn bucket_work(positions: &mut [(usize, Vec3)], depth: usize) -> u64 {
            if positions.len() < 2 {
                return positions.len() as u64;
            }
            let (lo, hi, axis) = bounds(positions);
            let midpoint = 0.5 * (hi[axis] + lo[axis]);
            // Remaining buckets at the depth limit count every possible pair.
            if depth == 64 || midpoint <= lo[axis] || midpoint >= hi[axis] {
                let k = positions.len() as u64;
                return k.saturating_mul(k);
            }
            let mut split = 0;
            for next in 0..positions.len() {
                if positions[next].1[axis] < midpoint {
                    positions.swap(split, next);
                    split += 1;
                }
            }
            let (left, right) = positions.split_at_mut(split);
            bucket_work(left, depth + 1).saturating_add(bucket_work(right, depth + 1))
        }
        let (lo, hi, axis) = bounds(&positions);
        for (cell, position) in &mut positions {
            *cell = ((2048.0 * ((position[axis] - lo[axis]) / (hi[axis] - lo[axis]))) as usize).min(2047);
        }
        positions.sort_unstable_by_key(|&(cell, _)| cell);
        let mut remaining = positions.as_mut_slice();
        let mut work = 0u64;
        while let Some(&(cell, _)) = remaining.first() {
            let end = remaining.partition_point(|&(next, _)| next == cell);
            let (bucket, rest) = remaining.split_at_mut(end);
            work = work.saturating_add(bucket_work(bucket, 0));
            remaining = rest;
        }
        (most, work)
    }
}

impl mikktspace::Geometry for Mikk<'_> {
    fn num_faces(&self) -> usize {
        self.face_count()
    }
    fn num_vertices_of_face(&self, _face: usize) -> usize {
        3
    }
    fn position(&self, face: usize, vert: usize) -> [f32; 3] {
        (self.positions.get(self.vi(face, vert)).copied().unwrap_or_default()).to_array()
    }
    fn normal(&self, face: usize, vert: usize) -> [f32; 3] {
        self.normals.get(self.vi(face, vert)).copied().unwrap_or(Vec3::Y).to_array()
    }
    fn tex_coord(&self, face: usize, vert: usize) -> [f32; 2] {
        let uv = self.uvs.get(self.vi(face, vert)).copied().unwrap_or_default();
        [uv.x, uv.y]
    }
    fn set_tangent_encoded(&mut self, tangent: [f32; 4], face: usize, vert: usize) {
        // One tangent per corner: corners of a vertex can get different frames.
        let original = self.original_face(face);
        if let Some(t) = self.corners.get_mut(original * 3 + vert) {
            *t = Vec4::from_array(tangent);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn removing_unsafe_uv_faces_rechecks_weld_work() {
        let next = f32::from_bits(1.0f32.to_bits() + 1);
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X * 2.0, Vec3::Y],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::ZERO; 3],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        for corner in 0..12_000 {
            mesh.indices.push(mesh.positions.len() as u32);
            mesh.positions.push(Vec3::new(if corner % 2 == 0 { 1.0 } else { next }, corner as f32 * 1e-12, 0.0));
            mesh.normals.push(Vec3::Z);
            mesh.uvs.push(Vec2::ZERO);
        }
        let probe = mesh.vertex_count() as u32;
        let probe_corner = mesh.indices.len();
        mesh.positions.extend([Vec3::new(0.5, 0.25, 0.0), Vec3::new(0.5, 0.25, 1.0), Vec3::new(0.75, 0.5, 0.0), Vec3::new(0.25, 0.25, 0.0)]);
        mesh.normals.extend([Vec3::Z; 4]);
        mesh.uvs.extend([Vec2::ZERO, Vec2::ONE, Vec2::X, -Vec2::X]);
        mesh.indices.extend([probe, probe + 1, probe + 2, probe + 1, probe, probe + 3]);
        let base = mesh.vertex_count() as u32;
        mesh.positions.extend([Vec3::X * (2.0 * next), Vec3::new(2.0, 0.5, 0.0), Vec3::new(2.0, 1.0, 0.0)]);
        mesh.normals.extend([Vec3::Z; 3]);
        mesh.uvs.extend([Vec2::ZERO, Vec2::X, Vec2::Y * 1e-30]);
        mesh.indices.extend([base, base + 1, base + 2]);
        let mut corners = vec![Vec4::ZERO; mesh.indices.len()];
        let mut g =
            Mikk { positions: &mesh.positions, normals: &mesh.normals, uvs: &mesh.uvs, indices: &mesh.indices, corners: &mut corners, faces: None };
        assert!(g.affordable());
        let unsafe_face = mesh.triangle_count() - 1;
        assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, &mesh.indices[unsafe_face * 3..]));
        g.faces = Some((0..unsafe_face).collect());
        assert!(!g.affordable());
        let indices = mesh.indices.clone();
        let vertex_count = mesh.vertex_count();
        let actual = mesh.corner_tangents();
        assert!(actual[probe_corner + 4].truncate().dot(Vec3::X) > 0.99999, "the final weld budget must select fallback for the whole mesh");
        assert_eq!(mesh.indices, indices);
        assert_eq!(mesh.vertex_count(), vertex_count);
    }

    #[test]
    fn exactly_collinear_uvs_stay_degenerate_under_cyclic_permutations() {
        let s = 5.0 * 2.0f32.powi(-56);
        let uvs = [Vec2::ZERO, Vec2::new(1.0, 3.0), Vec2::new(s, 3.0 * s)];
        for indices in [[0, 1, 2], [1, 2, 0], [2, 0, 1]] {
            let rotated = indices.map(|index| uvs[index as usize]);
            assert_eq!(wide_uv_origin(rotated).1, 0.0, "exactly collinear stored UVs must have zero orientation");
            assert!(fallback_gradients(&[Vec3::ZERO, Vec3::X, Vec3::Y], &uvs, &indices).is_none());
            let mut perturbed = rotated;
            let corner = indices.iter().position(|&index| index == 2).unwrap();
            perturbed[corner].y = f32::from_bits(perturbed[corner].y.to_bits() + 1);
            assert!(wide_uv_origin(perturbed).1 > 0.0);
        }
    }

    #[test]
    fn exactly_collinear_uvs_with_rounded_orientation_use_fallback() {
        let scales = [5.0 * 2.0f32.powi(-23), 1.0, 2.0f32.powi(-73)];
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            normals: vec![Vec3::Z; 3],
            uvs: scales.map(|scale| Vec2::new(scale, 3.0 * scale)).to_vec(),
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        assert_eq!(wide_uv_origin([mesh.uvs[0], mesh.uvs[1], mesh.uvs[2]]).1, 0.0);
        assert!((mesh.uvs[1] - mesh.uvs[0]).perp_dot(mesh.uvs[2] - mesh.uvs[0]) < 0.0);
        assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, &mesh.indices), "rounded orientation must reject exactly collinear UVs");
        let indices = mesh.indices.clone();
        let vertex_count = mesh.vertex_count();
        mesh.compute_tangents();
        assert!(
            mesh.tangents.iter().all(|&tangent| tangent == Vec4::new(1.0, 0.0, 0.0, -1.0)),
            "degenerate UVs keep the default frame: {:?}",
            mesh.tangents
        );
        assert_eq!(mesh.indices, indices);
        assert_eq!(mesh.vertex_count(), vertex_count);
    }

    #[test]
    fn zero_projected_incident_edges_receive_right_angle_weight() {
        let positions = [Vec3::ZERO, Vec3::Z, Vec3::new(1.0, 1.0, 0.0), -Vec3::X];
        let normals = [Vec3::Z; 4];
        let uvs = [Vec2::ZERO, Vec2::ONE, Vec2::X, -Vec2::X];
        let corners = simple_tangents(&positions, &normals, &uvs, &[0, 1, 2, 1, 0, 3]);
        let expected = (Vec3::new(1.0, 1.0, 0.0).normalize() + Vec3::X).normalize();
        assert!(corners[0].truncate().dot(expected) > 0.99999, "a vanished projected edge must contribute a right-angle weight");
    }

    #[test]
    fn fallback_smoothing_projects_gradients_and_corner_edges() {
        let mut reference = Mesh {
            positions: vec![Vec3::ZERO, Vec3::Y, Vec3::new(1.0, 0.0, 4.0), Vec3::new(-1.0, -2.0, -1.0)],
            normals: vec![-Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::X, -Vec2::X],
            indices: vec![0, 1, 2, 1, 0, 3],
            ..Mesh::default()
        };
        let mut translated = reference.clone();
        for position in &mut translated.positions {
            position.x += 2_000_000.0;
        }
        let (expected, actual) = (reference.corner_tangents(), translated.corner_tangents());
        for corner in 0..6 {
            assert!(expected[corner].truncate().dot(actual[corner].truncate()) > 0.99999, "{corner}: {:?} {:?}", expected[corner], actual[corner]);
        }
        translated.compute_tangents();
        assert_eq!(translated.indices, reference.indices);
        assert_eq!(translated.vertex_count(), reference.vertex_count());
    }

    #[test]
    fn fallback_smoothing_does_not_reverse_a_projected_gradient() {
        let positions = vec![Vec3::ZERO, Vec3::new(-10.0, 1.0, 0.0), Vec3::new(1.0, 0.0, 100.0), Vec3::new(1.0, -1.0, -10.0)];
        let normals = vec![Vec3::Z; 4];
        let uvs = vec![Vec2::ZERO, Vec2::Y, Vec2::X, -Vec2::X];
        let corners = simple_tangents(&positions, &normals, &uvs, &[0, 2, 1, 0, 1, 3]);
        assert!(corners[0].truncate().dot(Vec3::X) > 0.0);
    }

    #[test]
    fn tiny_uv_edges_keep_their_frame_under_cyclic_permutations() {
        for indices in [vec![0, 1, 2], vec![1, 2, 0], vec![2, 0, 1]] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                normals: vec![Vec3::Z; 3],
                uvs: vec![Vec2::ZERO, Vec2::ONE, Vec2::new(-1e-20, 0.0)],
                indices,
                ..Mesh::default()
            };
            assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, &mesh.indices));
            let corners = simple_tangents(&mesh.positions, &mesh.normals, &mesh.uvs, &mesh.indices);
            for tangent in corners {
                assert!(tangent.truncate().dot(-Vec3::Y) > 0.999, "{:?}: {tangent:?}", mesh.indices);
                assert!(tangent.w > 0.0);
            }
            let indices = mesh.indices.clone();
            mesh.compute_tangents();
            for tangent in &mesh.tangents {
                assert!(tangent.truncate().dot(-Vec3::Y) > 0.999, "{indices:?}: {tangent:?}");
            }
            assert_eq!(mesh.indices, indices);
            assert_eq!(mesh.vertex_count(), 3);
        }
    }

    #[test]
    fn unsplittable_distinct_positions_exceed_the_weld_work_bound() {
        let mut cluster = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X * 2.0, Vec3::Y],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::ZERO; 3],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        let next = f32::from_bits(1.0f32.to_bits() + 1);
        for corner in 0..12_000 {
            cluster.indices.push(cluster.positions.len() as u32);
            cluster.positions.push(Vec3::new(if corner % 2 == 0 { 1.0 } else { next }, corner as f32 * 1e-12, 0.0));
            cluster.normals.push(Vec3::Z);
            cluster.uvs.push(Vec2::ZERO);
        }
        for (mesh, affordable) in [(quad(), true), (cluster, false)] {
            let mut corners = vec![Vec4::ZERO; mesh.indices.len()];
            let g = Mikk {
                positions: &mesh.positions,
                normals: &mesh.normals,
                uvs: &mesh.uvs,
                indices: &mesh.indices,
                corners: &mut corners,
                faces: Mikk::noncollapsed_faces(&mesh.positions, &mesh.indices),
            };
            assert_eq!(g.affordable(), affordable);
        }
    }

    #[test]
    fn fallback_smoothing_is_invariant_to_gradient_magnitude() {
        let mut reference = Mesh {
            positions: vec![Vec3::ZERO, Vec3::Y, Vec3::X, Vec3::new(-1.0, -10.0, 0.0)],
            normals: vec![-Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::X, -Vec2::X],
            indices: vec![0, 1, 2, 1, 0, 3],
            ..Mesh::default()
        };
        let mut tiny = reference.clone();
        tiny.uvs[3] = -Vec2::X * 1e-20;
        let (reference, tiny) = (reference.corner_tangents(), tiny.corner_tangents());
        for corner in 0..6 {
            let (expected, actual) = (reference[corner], tiny[corner]);
            assert!(expected.truncate().dot(actual.truncate()) > 0.999, "{corner}: {expected:?} {actual:?}");
        }
    }

    #[test]
    fn fallback_keeps_mikktspace_face_signs_with_opposed_vertex_normals() {
        let mut reference = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            normals: vec![Vec3::Z, -Vec3::Z, Vec3::Z],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        let mut tiny = reference.clone();
        for uv in &mut tiny.uvs {
            *uv *= 1e-30;
        }
        let (reference, tiny) = (reference.corner_tangents(), tiny.corner_tangents());
        assert!(reference.iter().all(|tangent| tangent.w == reference[0].w));
        for corner in 0..3 {
            assert_eq!(tiny[corner].w, reference[corner].w);
        }
    }

    #[test]
    fn ill_conditioned_uvs_keep_their_orientation_sign() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::new(-1.0, 1.0, 0.0)],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::ZERO, Vec2::ONE, Vec2::X * 1e-20],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        let determinant = (mesh.uvs[1].as_dvec2() - mesh.uvs[0].as_dvec2()).perp_dot(mesh.uvs[2].as_dvec2() - mesh.uvs[0].as_dvec2());
        assert!(determinant < 0.0);
        mesh.compute_tangents();
        assert!(mesh.tangents.iter().all(|tangent| tangent.w > 0.0));
    }

    #[test]
    fn rounded_uv_determinant_does_not_reverse_handedness() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::new(0.0, 0.1), Vec2::new(0.1, 0.6), Vec2::new(0.03, 0.25)],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        let determinant = (mesh.uvs[1] - mesh.uvs[0]).perp_dot(mesh.uvs[2] - mesh.uvs[0]);
        let wide_determinant = (mesh.uvs[1].as_dvec2() - mesh.uvs[0].as_dvec2()).perp_dot(mesh.uvs[2].as_dvec2() - mesh.uvs[0].as_dvec2());
        assert_ne!(determinant.is_sign_negative(), wide_determinant.is_sign_negative());
        assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, &mesh.indices));
        mesh.compute_tangents();
        for tangent in &mesh.tangents {
            assert_ne!(tangent.w.is_sign_negative(), wide_determinant.is_sign_negative());
        }
    }

    #[test]
    fn regional_fallback_keeps_a_valid_nearly_parallel_uv_gradient() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::Y, Vec3::new(-1.0, 1.0, 0.0), -Vec3::X],
            normals: vec![Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::new(1.0, 1e-13), Vec2::Y * 1e-30],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Mesh::default()
        };
        assert!(mesh.corner_tangents()[1].truncate().dot(Vec3::Y) > 0.99);
    }

    #[test]
    fn tiny_projected_tangents_have_unit_length() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::new(1.0, 3e-23, 0.0), Vec3::Y],
            normals: vec![Vec3::X; 3],
            uvs: vec![Vec2::ZERO, Vec2::X * 1e-30, Vec2::Y * 1e-30],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        for tangent in mesh.corner_tangents() {
            assert!((tangent.truncate().length() - 1.0).abs() < 1e-6, "{tangent:?}");
            assert!(tangent.truncate().dot(Vec3::Y) > 0.999);
        }
        mesh.compute_tangents();
        for tangent in mesh.tangents {
            assert!((tangent.truncate().length() - 1.0).abs() < 1e-6, "{tangent:?}");
            assert!(tangent.truncate().dot(Vec3::Y) > 0.999);
        }
    }

    #[test]
    fn tangents_parallel_to_a_rounded_normal_use_the_perpendicular_fallback() {
        let normal = Vec3::new(3.0, 4.0, 0.0) / 5.0;
        let tangent = orthonormal(&[tangent_normal(normal)], 0, normal.extend(1.0));
        assert!(tangent.truncate().dot(normal).abs() < 1e-6, "{tangent:?}");
        assert!((tangent.truncate().length() - 1.0).abs() < 1e-6);
        for perpendicular in [1e-7, 1e-13] {
            let small = orthonormal(&[Vec3::X], 0, Vec4::new(1.0, 0.0, perpendicular, 1.0));
            assert!(small.truncate().dot(Vec3::Z) > 0.999, "{small:?}");
        }
        let normal = tangent_normal(Vec3::new(1.0, 32.0, 0.0));
        let tangent = orthonormal(&[normal], 0, Vec3::new(0.03123475, 0.999512, 1e-24).extend(1.0));
        assert!((tangent.truncate().length() - 1.0).abs() < 1e-6, "{tangent:?}");
        assert!(tangent.truncate().dot(Vec3::Z) > 0.999, "{tangent:?}");
        assert!(tangent.truncate().dot(normal).abs() < 1e-6, "{tangent:?}");
    }

    #[test]
    fn tiny_normals_keep_tangents_perpendicular() {
        for indices in [vec![0, 1, 2], vec![0, 0, 0], Vec::new()] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ONE],
                normals: vec![Vec3::X * 3e-23; 4],
                uvs: vec![Vec2::ZERO, Vec2::X * 1e-30, Vec2::Y * 1e-30, Vec2::ONE],
                indices,
                ..Mesh::default()
            };
            for tangent in mesh.corner_tangents() {
                assert!(tangent.truncate().dot(Vec3::X).abs() < 1e-6, "{tangent:?}");
                assert!((tangent.truncate().length() - 1.0).abs() < 1e-6);
            }
            mesh.compute_tangents();
            for tangent in mesh.tangents {
                assert!(tangent.truncate().dot(Vec3::X).abs() < 1e-6, "{tangent:?}");
                assert!((tangent.truncate().length() - 1.0).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn fallback_smoothing_does_not_reverse_an_adjacent_bitangent() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(-1.0, -1.0, 0.0)],
            normals: vec![Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::ONE * 1e-20, Vec2::Y * 1e-20, Vec2::new(2e-20, 1e-20)],
            indices: vec![0, 1, 2, 0, 3, 1],
            ..Mesh::default()
        };
        for face in mesh.indices.as_chunks::<3>().0 {
            assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, face));
            let (_, _, _, determinant) = fallback_gradients(&mesh.positions, &mesh.uvs, face).expect("nondegenerate UV gradients");
            assert!(determinant > 0.0);
        }
        let corners = mesh.corner_tangents();
        assert_eq!(corners[0].w, corners[3].w);
        for &tangent in &corners[0..3] {
            assert!((Vec3::Z.cross(tangent.truncate()) * tangent.w).dot(Vec3::Y) < 0.0);
        }
    }

    #[test]
    fn fallback_adjacency_ignores_incomplete_triangles() {
        let positions = vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X * 10.0, Vec3::X * 11.0, Vec3::new(10.0, 1.0, 0.0)];
        let uvs = vec![Vec2::ZERO, Vec2::Y * 1e-30, Vec2::X * 1e-30, Vec2::ZERO, Vec2::X, Vec2::Y];
        let indices = vec![0, 1, 2, 3, 4, 5, 0, 1];
        let mut mesh =
            Mesh { positions: positions.clone(), normals: vec![Vec3::Z; 6], uvs: uvs.clone(), indices: indices.clone(), ..Mesh::default() };
        mesh.compute_tangents();
        let result = Mesh::from_parts(positions, Some(vec![Vec3::Z; 6]), uvs, indices, "m");
        assert!(result.is_err());
    }

    #[test]
    fn fallback_boundaries_share_frames_across_equivalent_edge_vertices() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::ZERO, Vec3::new(1.0, 1.0, 0.0), Vec3::Y],
            normals: vec![Vec3::Z; 6],
            uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::splat(1e-19), Vec2::ZERO, Vec2::splat(1e-19), Vec2::X * 1e-19],
            indices: vec![0, 1, 2, 3, 4, 5],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert_eq!(corners[0], corners[3]);
        assert_eq!(corners[2], corners[4]);
    }

    #[test]
    fn a_numerical_fallback_boundary_preserves_continuous_edge_frames() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Y],
            normals: vec![Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::splat(1e-19), Vec2::X * 1e-19],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert_eq!(corners[0], corners[3]);
        assert_eq!(corners[2], corners[4]);
    }

    #[test]
    fn an_isolated_uv_outlier_only_selects_its_island_for_fallback() {
        let mut indices = Vec::new();
        for face in 0..1001u32 {
            indices.extend([face * 3, face * 3 + 1, face * 3 + 2]);
        }
        let eligible: Vec<usize> = (0..1001).collect();
        assert_eq!(connected_fallback_faces(&indices, &eligible, &[1000]), vec![1000]);
    }

    #[test]
    fn subnormal_uv_determinants_use_the_wide_fallback() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X * 2.0, Vec3::X * 3.0, Vec3::new(2.0, 1.0, 0.0)],
            normals: vec![Vec3::Z; 6],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO, Vec2::Y * 1e-19, Vec2::X * 1e-19],
            indices: vec![0, 1, 2, 3, 4, 5],
            ..Mesh::default()
        };
        assert!(mesh.corner_tangents()[3].truncate().dot(Vec3::Y) > 0.99);
    }

    #[test]
    fn fallback_faces_touching_only_at_a_vertex_keep_their_directions() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, -Vec3::X * 1e-40, -Vec3::Y * 1e-40],
            normals: vec![Vec3::Z; 5],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::X * 1e-30, Vec2::Y * 1e-30],
            indices: vec![0, 1, 2, 0, 3, 4],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert!(corners[0].truncate().dot(Vec3::X) > 0.99);
        assert!(corners[3].truncate().dot(-Vec3::X) > 0.99);
    }

    #[test]
    fn collapsed_fallback_faces_with_distinct_uvs_reuse_complete_frames() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ZERO],
            normals: vec![Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::Y * 1e-30, Vec2::X * 1e-30, Vec2::Y * 1e-30],
            indices: vec![0, 1, 2, 0, 3, 2],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert_eq!(corners[3], corners[0]);
    }

    #[test]
    fn tiny_mikk_numerators_keep_their_uv_direction() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::Y, Vec3::X * 1e-6],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y * 1e-25],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        mesh.compute_tangents();
        assert!(mesh.tangents.iter().all(|t| t.truncate().dot(Vec3::Y) > 0.99));
    }

    #[test]
    fn canceled_mikk_gradients_keep_their_uv_direction() {
        let mut mesh = Mesh {
            positions: vec![Vec3::new(-1.0, 0.0, 0.0), Vec3::new(-0.7, 0.0, 0.0), Vec3::new(-0.4, 1e-11, 0.0)],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::new(0.0, 0.1), Vec2::new(1.0, 0.4), Vec2::new(0.0, 0.7)],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, &mesh.indices));
        let corners = mesh.corner_tangents();
        assert!(corners.iter().all(|tangent| tangent.x > 0.0));
    }

    #[test]
    fn fallback_smooths_continuous_same_handed_edges() {
        let mut mesh = quad();
        for p in &mut mesh.positions {
            p.x += 2_000_000.0;
        }
        mesh.uvs = vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::new(0.0, 2.0)];
        let corners = mesh.corner_tangents();
        assert_eq!(corners[0], corners[3]);
        assert_eq!(corners[2], corners[4]);
    }

    #[test]
    fn fallback_nonmanifold_edge_pairs_keep_distinct_frames() {
        // Interleaved and grouped face orders pair the same faces across the shared edge.
        let orders = [
            (vec![0, 1, 2, 1, 0, 3, 0, 1, 4, 1, 0, 5], [[0, 4, 6, 10], [1, 3, 7, 9]]),
            (vec![0, 1, 2, 0, 1, 4, 1, 0, 3, 1, 0, 5], [[0, 7, 3, 10], [1, 6, 4, 9]]),
        ];
        for (indices, groups) in orders {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::new(1.0, 1.0, 0.0), Vec3::Y, Vec3::X, Vec3::Y * 1.5, Vec3::new(1.4, -0.3, 0.0)],
                normals: vec![Vec3::Z; 6],
                uvs: vec![Vec2::ZERO, Vec2::ONE, Vec2::Y, Vec2::X, Vec2::Y, Vec2::X],
                indices,
                ..Mesh::default()
            };
            for position in &mut mesh.positions {
                position.x += 2_000_000.0;
            }
            assert!(!in_safe_range(mesh.positions.iter().flat_map(|p| p.to_array())));
            let corners = mesh.corner_tangents();
            for [first, partner, second, second_partner] in groups {
                assert!(corners[first].w * corners[second].w > 0.0);
                assert!(corners[first].truncate().dot(corners[partner].truncate()) > 0.99999);
                assert!(corners[second].truncate().dot(corners[second_partner].truncate()) > 0.99999);
                assert!(corners[first].truncate().dot(corners[second].truncate()) > 0.8);
                assert!((corners[first].truncate() - corners[second].truncate()).length() > 0.2);
            }
        }
    }

    #[test]
    fn fallback_gradient_numerators_preserve_small_terms() {
        let mut mesh = Mesh {
            positions: vec![Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, 1.0, 0.0), Vec3::new(1e-20, 0.0, 0.0)],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::new(-1.0, -1.0), Vec2::ONE, Vec2::new(0.0, 1e-20)],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        assert!(!mikk_uvs_safe(&mesh.positions, &mesh.uvs, &mesh.indices));
        let corners = mesh.corner_tangents();
        assert!(corners.iter().all(|tangent| tangent.truncate().dot(Vec3::Y) > 0.0));
    }

    #[test]
    fn collapsed_corners_reuse_tiny_uv_fallback_frames() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ZERO],
            normals: vec![Vec3::Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::Y * 1e-30, Vec2::X * 1e-30, Vec2::ZERO],
            indices: vec![0, 1, 2, 0, 3, 2],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert_eq!(corners[0], corners[3]);
        assert!(corners[4].truncate().dot(Vec3::Y) > 0.99);
    }

    #[test]
    fn collapsed_corners_reuse_frames_with_out_of_range_triangles() {
        for copies in [1, 8] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ZERO],
                normals: vec![Vec3::Z; 4],
                uvs: vec![Vec2::ZERO, Vec2::Y * 1e-30, Vec2::X * 1e-30, Vec2::ZERO],
                indices: [0, 1, 2].repeat(copies),
                ..Mesh::default()
            };
            mesh.indices.extend([0, 3, 2, 99, 99, 99]);
            let corners = mesh.corner_tangents();
            for &tangent in &corners[copies * 3..copies * 3 + 3] {
                assert_eq!(tangent, corners[0]);
                assert_eq!(tangent.w, 1.0);
            }
            assert!(corners[copies * 3 + 3..].iter().all(|tangent| tangent.is_finite() && tangent.w == 1.0));
        }
    }

    #[test]
    fn a_repaired_face_gets_one_handedness_from_donors_of_opposite_signs() {
        // Faces 0 and 1 are generated with opposite signs; face 2 shares no edge with them and
        // takes its frames from the positions of vertices 2 and 3.
        let positions = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::NEG_Y, Vec3::Y, Vec3::NEG_Y, Vec3::new(5.0, 0.0, 0.0)];
        let normals = [Vec3::Z; 7];
        let uvs = [Vec2::ZERO; 7];
        let indices = [0, 1, 2, 1, 0, 3, 4, 5, 6];
        let (minus, plus) = (Vec3::X.extend(-1.0), Vec3::X.extend(1.0));
        let mut corners = vec![minus, minus, minus, plus, plus, plus, Vec4::ZERO, Vec4::ZERO, Vec4::ZERO];
        let mut g = Mikk { positions: &positions, normals: &normals, uvs: &uvs, indices: &indices, corners: &mut corners, faces: None };
        g.fill_corners_from_neighbors(&[0, 1]);
        assert_eq!(&corners[..6], &[minus, minus, minus, plus, plus, plus], "the donors keep their signs");
        assert!(corners[6..].iter().all(|t| t.w == corners[6].w && *t != Vec4::ZERO), "{:?}", &corners[6..]);
    }

    #[test]
    fn collapsed_corner_repair_skips_invalid_donors_and_recipients() {
        for copies in [1, 8] {
            let positions = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ZERO];
            let normals = [Vec3::Z; 4];
            let uvs = [Vec2::ZERO, Vec2::Y, Vec2::X, Vec2::ZERO];
            let mut indices = [0, 1, 2].repeat(copies);
            indices.extend([99, 0, 1, 0, 3, 2, 99, 99, 99]);
            let frame = Vec3::Y.extend(-1.0);
            let mut corners = vec![frame; copies * 3 + 3];
            corners.extend([Vec4::ZERO; 6]);
            let mut g = Mikk { positions: &positions, normals: &normals, uvs: &uvs, indices: &indices, corners: &mut corners, faces: None };
            g.fill_collapsed_corners();
            assert_eq!(corners[copies * 3], frame);
            assert_eq!(&corners[copies * 3 + 3..copies * 3 + 6], &[frame; 3]);
            assert_eq!(&corners[copies * 3 + 6..], &[Vec4::ZERO; 3]);
        }
    }

    #[test]
    fn tangent_frames_follow_stored_uv_gradients() {
        for offset in [0.0, 2_000_000.0] {
            for scale in [1.0, 1e-30] {
                for orientation in [-1.0, 1.0] {
                    let mut mesh = Mesh {
                        positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y].into_iter().map(|p| p + Vec3::X * offset).collect(),
                        normals: vec![Vec3::Z; 3],
                        uvs: vec![Vec2::ZERO, Vec2::X * scale, Vec2::Y * (scale * orientation)],
                        indices: vec![0, 1, 2],
                        ..Mesh::default()
                    };
                    mesh.compute_tangents();
                    for tangent in mesh.tangents {
                        assert!(tangent.truncate().dot(Vec3::X) > 0.99, "{offset} {scale} {orientation}: {tangent:?}");
                        let bitangent = Vec3::Z.cross(tangent.truncate()) * tangent.w;
                        assert!(bitangent.dot(-Vec3::Y * orientation) > 0.99, "{offset} {scale} {orientation}: {tangent:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn translated_mirrored_faces_keep_separate_corner_frames() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0)].into_iter().map(|p| p + Vec3::X * 2_000_000.0).collect(),
            normals: vec![Vec3::Z; 4],
            uvs: vec![Vec2::new(0.0, 1.0), Vec2::ONE, Vec2::ZERO, Vec2::new(1.0, 2.0)],
            indices: vec![0, 1, 2, 1, 3, 2],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert!(corners[1].w * corners[3].w < 0.0);
        assert!(corners[2].w * corners[5].w < 0.0);
    }

    #[test]
    fn tiny_uv_islands_do_not_receive_the_ordinary_islands_frame() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X * 2.0, Vec3::X * 3.0, Vec3::new(2.0, 1.0, 0.0)],
            normals: vec![Vec3::Z; 6],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO, Vec2::Y * 1e-30, Vec2::X * 1e-30],
            indices: vec![0, 1, 2, 3, 4, 5],
            ..Mesh::default()
        };
        mesh.compute_tangents();
        assert!(mesh.tangents[0].truncate().dot(Vec3::X) > 0.99);
        assert!(mesh.tangents[3].truncate().dot(Vec3::Y) > 0.99);
    }

    #[test]
    fn unmatched_collapsed_corners_keep_the_mikktspace_default_frame() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z, Vec3::Z, Vec3::Z + Vec3::X],
            normals: vec![Vec3::Z; 6],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO, Vec2::X, Vec2::Y],
            indices: vec![0, 1, 2, 3, 4, 5],
            ..Mesh::default()
        };
        mesh.compute_tangents();
        for corner in 3..6 {
            assert_eq!(mesh.tangents[mesh.indices[corner] as usize], Vec4::new(1.0, 0.0, 0.0, -1.0));
        }
    }

    #[test]
    fn collapsed_corners_reuse_frames_from_matching_vertex_attributes() {
        for extra_valid_face in [false, true] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ZERO],
                normals: vec![Vec3::Z; 4],
                uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::X, Vec2::ZERO],
                indices: vec![0, 1, 2, 3, 3, 1],
                ..Mesh::default()
            };
            if extra_valid_face {
                mesh.indices.extend_from_slice(&[0, 1, 2]);
            }
            mesh.compute_tangents();
            assert_eq!(mesh.tangents[mesh.indices[0] as usize], mesh.tangents[mesh.indices[3] as usize]);
        }
    }

    #[test]
    fn collapsed_faces_do_not_force_valid_corner_frames_into_fallback() {
        let angle = 0.1f32;
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(angle.cos(), angle.sin(), 0.0), Vec3::new(-angle.sin(), angle.cos(), 0.0)],
            normals: vec![Vec3::Z; 5],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::X, Vec2::Y],
            indices: vec![0, 1, 2, 0, 3, 4],
            ..Mesh::default()
        };
        for _ in 0..=MAX_MIKKTSPACE_VALENCE {
            let duplicate = mesh.positions.len() as u32;
            mesh.positions.push(Vec3::ZERO);
            mesh.normals.push(Vec3::Z);
            mesh.uvs.push(Vec2::ZERO);
            mesh.indices.extend_from_slice(&[0, duplicate, 1]);
        }
        let corners = mesh.corner_tangents();
        assert_ne!(corners[0], corners[3]);
        assert_eq!(corners[0].w, corners[3].w);
    }

    #[test]
    fn collapsed_corners_reuse_shared_generated_frames() {
        let angle = 0.1f32;
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(angle.cos(), angle.sin(), 0.0), Vec3::new(-angle.sin(), angle.cos(), 0.0)],
            normals: vec![Vec3::Z; 5],
            uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::X, Vec2::Y, Vec2::X],
            indices: vec![0, 0, 1, 0, 1, 2, 0, 3, 4],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        assert_eq!(corners[0], corners[3]);
        assert_eq!(corners[1], corners[3]);
        assert_eq!(corners[2], corners[4]);
        assert_ne!(corners[3], corners[6]);
        assert!(corners.iter().all(|tangent| tangent.is_finite()));
    }

    #[test]
    fn same_handed_corner_frames_keep_distinct_directions() {
        let angle = 0.1f32;
        let x = Vec3::new(angle.cos(), angle.sin(), 0.0);
        let y = Vec3::new(-angle.sin(), angle.cos(), 0.0);
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, x, y],
            normals: vec![Vec3::Z; 5],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::X, Vec2::Y],
            indices: vec![0, 1, 2, 0, 3, 4],
            ..Mesh::default()
        };
        let corners = mesh.corner_tangents();
        let (first, second) = (corners[0], corners[3]);
        assert_eq!(first.w, second.w);
        assert!(first.truncate().dot(second.truncate()) > 0.99);
        assert!((first.truncate() - second.truncate()).length() > 0.05);
    }

    use super::*;

    thread_local! {
        /// Name copies that succeed before the next one fails as out of memory; `None` lets every
        /// copy succeed.
        static NAME_COPIES_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    /// Let `copies` name copies on this thread succeed and fail the next one, or none with `None`.
    fn fail_name_copy_after(copies: Option<usize>) {
        NAME_COPIES_LEFT.with(|left| left.set(copies));
    }

    thread_local! {
        /// Tangent arrays that are allocated before the next one fails; `None` lets every one succeed.
        static TANGENT_ALLOCATIONS_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    /// `OutOfMemory` naming `what` when the countdown of [`TANGENT_ALLOCATIONS_LEFT`] reaches zero.
    pub(super) fn tangent_allocation(what: &'static str) -> Result<()> {
        TANGENT_ALLOCATIONS_LEFT.with(|left| match left.get() {
            Some(0) => {
                left.set(None);
                Err(MeshOpsError::OutOfMemory(what))
            }
            Some(k) => {
                left.set(Some(k - 1));
                Ok(())
            }
            None => Ok(()),
        })
    }

    #[test]
    fn a_failed_tangent_allocation_leaves_the_mesh_unchanged() {
        let quad = || Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Y],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        };
        // A collapsed mesh takes the other path, which allocates its arrays the same way.
        let collapsed = || Mesh { positions: vec![Vec3::ZERO, Vec3::ZERO, Vec3::X], indices: vec![0, 1, 2], ..Default::default() };
        for (name, make) in [("quad", &quad as &dyn Fn() -> Mesh), ("collapsed", &collapsed)] {
            let mut failures = 0;
            for k in 0..10 {
                for split in [false, true] {
                    let mut mesh = make();
                    let before = mesh.clone();
                    TANGENT_ALLOCATIONS_LEFT.with(|left| left.set(Some(k)));
                    let result =
                        if split { mesh.try_compute_tangents_splitting(Split::UpTo(usize::MAX)).map(drop) } else { mesh.try_compute_tangents() };
                    let pending = TANGENT_ALLOCATIONS_LEFT.with(|left| left.replace(None));
                    if pending.is_none() {
                        assert!(matches!(result, Err(MeshOpsError::OutOfMemory(_))), "{name} {k} {split}: {result:?}");
                        assert_eq!(mesh, before, "{name} {k} {split}");
                        failures += 1;
                    } else {
                        assert!(result.is_ok(), "{name} {k} {split}: {result:?}");
                        assert_eq!(mesh.tangents.len(), mesh.positions.len(), "{name} {k} {split}");
                    }
                }
            }
            assert!(failures >= 3, "{name}: {failures}");
        }
    }

    /// `OutOfMemory` naming `what` when [`fail_name_copy_after`] says this name copy fails.
    pub(super) fn name_copy(what: &'static str) -> Result<()> {
        NAME_COPIES_LEFT.with(|left| match left.get() {
            Some(0) => {
                left.set(None);
                Err(MeshOpsError::OutOfMemory(what))
            }
            Some(k) => {
                left.set(Some(k - 1));
                Ok(())
            }
            None => Ok(()),
        })
    }

    fn quad() -> Mesh {
        Mesh::from_parts(
            vec![Vec3::new(0.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), Vec3::new(1.0, 1.0, 0.0), Vec3::new(0.0, 1.0, 0.0)],
            None,
            vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(1.0, 0.0), Vec2::new(0.0, 0.0)],
            vec![0, 1, 2, 0, 2, 3],
            "Default",
        )
        .unwrap()
    }

    #[test]
    fn normals_and_tangents_of_a_quad() {
        let m = quad();
        for n in &m.normals {
            assert!((*n - Vec3::Z).length() < 1e-5);
        }
        for t in &m.tangents {
            assert!((t.truncate() - Vec3::X).length() < 1e-4, "{t:?}");
        }
        assert_eq!(m.material_of(1), Some(0));
        assert_eq!(m.triangles_of(0).collect::<Vec<_>>(), vec![0, 1]);
    }

    #[test]
    fn collapsed_tangents_match_corner_frames_and_preserve_unused_vertices() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::ZERO, Vec3::Y, Vec3::Z],
            normals: vec![Vec3::new(2.0, 3.0, 4.0), Vec3::X, Vec3::NAN, Vec3::new(1.0, 2.0, 3.0)],
            indices: vec![0, 1, 2, 2, 0, 1, 1, 1, 1],
            ..Mesh::default()
        };
        let mut reference = mesh.clone();
        let corners = reference.corner_tangents();
        mesh.compute_tangents();
        assert_eq!(mesh.indices, reference.indices);
        assert_eq!(mesh.positions, reference.positions);
        assert_eq!(mesh.uvs, reference.uvs);
        assert_eq!(mesh.tangents.len(), mesh.positions.len());
        for vertex in 0..mesh.positions.len() {
            let expected = reference.indices.iter().position(|&index| index as usize == vertex).map_or_else(
                || {
                    let normal = tangent_normal(reference.normals[vertex]);
                    orthonormal(&[normal], 0, Vec4::new(1.0, 0.0, 0.0, 1.0))
                },
                |corner| corners[corner],
            );
            assert_eq!(mesh.tangents[vertex], expected, "vertex {vertex}");
        }
        assert!(mesh.tangents[..3].iter().all(|tangent| tangent.w == -1.0));
        assert_eq!(mesh.tangents[3].w, 1.0);
    }

    #[test]
    fn a_vertex_with_mirrored_frames_is_split() {
        // Triangle (0, 1, 2) has u growing with x. Triangle (1, 3, 2) has the opposite UV
        // orientation, so vertices 1 and 2 need one tangent frame for each triangle.
        let corners = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0)];
        let mut m = Mesh::from_parts(
            corners.to_vec(),
            None,
            vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(0.0, 0.0), Vec2::new(1.0, 2.0)],
            vec![0, 1, 2, 1, 3, 2],
            "Default",
        )
        .unwrap();
        assert_eq!(m.positions.len(), 4, "compute_tangents does not split");
        assert_eq!(m.compute_tangents_split(), [1, 2]);
        assert_eq!(m.positions.len(), 6, "vertices 1 and 2 each get a copy");
        assert_eq!((m.normals.len(), m.uvs.len(), m.tangents.len()), (6, 6, 6));
        let signs = |t: usize| m.indices[t * 3..t * 3 + 3].iter().map(|&i| m.tangents[i as usize].w).collect::<Vec<_>>();
        assert!(signs(0).iter().all(|w| *w == signs(0)[0]), "{:?}", signs(0));
        assert!(signs(1).iter().all(|w| *w == signs(1)[0]), "{:?}", signs(1));
        assert_ne!(signs(0)[0], signs(1)[0]);
        let originals = [0, 1, 2, 3, 1, 2];
        for (i, p) in m.positions.iter().enumerate() {
            assert_eq!(*p, corners[originals[i]], "vertex {i}");
        }
        m.validate().unwrap();
    }

    #[test]
    fn split_tangents_preserve_first_frames_and_fill_unused_vertices() {
        for mirrored in [false, true] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0), Vec3::Z],
                normals: vec![Vec3::Z, Vec3::Z, Vec3::Z, Vec3::Z, Vec3::X],
                uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, if mirrored { Vec2::new(1.0, -1.0) } else { Vec2::ONE }, Vec2::ZERO],
                indices: vec![0, 1, 2, 1, 3, 2, 1, 3, 2],
                ..Mesh::default()
            };
            let original_indices = mesh.indices.clone();
            let corners = mesh.clone().corner_tangents();
            let mut expected = mesh.clone();
            expected.compute_tangents();
            let copies = mesh.compute_tangents_split();
            assert_eq!(&mesh.tangents[..expected.positions.len()], expected.tangents.as_slice());
            assert_eq!(mesh.tangents.len(), mesh.positions.len());
            assert!(mesh.tangents.iter().all(|tangent| tangent.w.abs() == 1.0));
            for (corner, &index) in mesh.indices.iter().enumerate() {
                assert_eq!(mesh.tangents[index as usize], corners[corner]);
            }
            if mirrored {
                assert_eq!(copies, [1, 2]);
                assert_eq!(&mesh.indices[3..6], &mesh.indices[6..9]);
            } else {
                assert!(copies.is_empty());
                assert_eq!(mesh.indices, original_indices);
            }
        }
    }

    #[test]
    fn split_tangents_preserve_tiny_unused_vertex_normals() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z],
            // The squared length underflows to zero in f32.
            normals: vec![Vec3::Z, Vec3::Z, Vec3::Z, Vec3::X * 1e-23],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        let mut expected = mesh.clone();
        expected.compute_tangents();
        mesh.compute_tangents_split();
        let tangent = mesh.tangents[3].truncate();
        assert!((tangent.length() - 1.0).abs() < 1e-6);
        assert!(tangent.dot(Vec3::X).abs() < 1e-6);
        assert_eq!(mesh.tangents[3], expected.tangents[3]);
    }

    #[test]
    fn signed_zero_frames_share_vertices_and_copies() {
        for earlier_frame in [false, true] {
            let scale = 1e-30;
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0), Vec3::new(1.0, 1.0, 0.0), Vec3::new(2.0, 0.0, 0.0)],
                normals: vec![Vec3::Z; 6],
                uvs: vec![Vec2::ZERO, Vec2::X * scale, Vec2::Y * scale, Vec2::ONE * scale, Vec2::X * (2.0 * scale), Vec2::ONE * scale],
                indices: vec![0, 2, 1, 2, 3, 1],
                ..Mesh::default()
            };
            if earlier_frame {
                mesh.indices.splice(0..0, [1, 4, 5]);
            }
            let offset = if earlier_frame { 3 } else { 0 };
            let corners = mesh.clone().corner_tangents();
            assert_eq!(corners[offset + 2], corners[offset + 5]);
            assert_eq!(frame_bits(Vec4::new(1.0, 0.0, -0.0, -1.0)), frame_bits(Vec4::new(1.0, -0.0, 0.0, -1.0)));
            assert_ne!(frame_bits(Vec4::new(1.0, 0.0, 0.0, -1.0)), frame_bits(Vec4::new(1.0, f32::MIN_POSITIVE, 0.0, -1.0)));
            let original = mesh.indices.clone();
            let copies = mesh.compute_tangents_split();
            if earlier_frame {
                assert_eq!(copies, [1]);
            } else {
                assert!(copies.is_empty());
                assert_eq!(mesh.indices, original);
            }
            assert_eq!(mesh.indices[offset + 2], mesh.indices[offset + 5]);
            assert_eq!(mesh.indices[offset + 1], mesh.indices[offset + 3]);
        }
    }

    #[test]
    fn split_vertices_keep_their_colors() {
        let mut m = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0)],
            uvs: vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(0.0, 0.0), Vec2::new(1.0, 2.0)],
            colors: (0..4).map(|i| Vec4::splat(i as f32 / 4.0)).collect(),
            indices: vec![0, 1, 2, 1, 3, 2],
            materials: vec!["Default".into()],
            submeshes: vec![SubMesh { name: "Default".into(), material: 0, start: 0, count: 6 }],
            ..Mesh::default()
        };
        m.compute_tangents_split();
        assert_eq!(m.positions.len(), 6);
        assert_eq!(m.colors, [0, 1, 2, 3, 1, 2].map(|i| Vec4::splat(i as f32 / 4.0)));
        m.validate().unwrap();
    }

    #[test]
    fn mismatched_colors_do_not_become_valid_after_splitting() {
        for color_count in [1, 3, 5, 6] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0)],
                normals: vec![Vec3::Z; 4],
                uvs: vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(0.0, 0.0), Vec2::new(1.0, 2.0)],
                colors: (0..color_count).map(|i| Vec4::splat(i as f32 / 4.0)).collect(),
                indices: vec![0, 1, 2, 1, 3, 2],
                materials: vec!["Default".into()],
                submeshes: vec![SubMesh { name: "Default".into(), material: 0, start: 0, count: 6 }],
                ..Mesh::default()
            };
            let mut valid = mesh.clone();
            valid.colors.clear();
            assert_eq!(valid.compute_tangents_split(), [1, 2]);
            valid.validate().unwrap();
            let mut expected = mesh.clone();
            expected.compute_tangents();
            assert!(mesh.compute_tangents_split().is_empty());
            assert_eq!(mesh, expected);
            assert!(mesh.validate().is_err());
        }
    }

    #[test]
    fn collapsed_meshes_are_not_split() {
        let mut m = Mesh { positions: vec![Vec3::ZERO, Vec3::X], indices: vec![0, 0, 1, 1, 1, 0], ..Mesh::default() };
        assert!(m.compute_tangents_split().is_empty());
        assert_eq!((m.positions.len(), m.tangents.len()), (2, 2));
    }

    #[test]
    fn invalid_indices_do_not_become_tangent_copies() {
        for suffix in [vec![0], vec![0, 1], vec![4], vec![4, 0, 1], vec![5, 0, 1]] {
            let mut mesh = Mesh {
                positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0)],
                normals: vec![Vec3::Z; 4],
                uvs: vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(0.0, 0.0), Vec2::new(1.0, 2.0)],
                indices: vec![0, 1, 2, 1, 3, 2],
                ..Mesh::default()
            };
            let mut valid = mesh.clone();
            assert!(!valid.compute_tangents_split().is_empty());
            mesh.indices.extend(suffix);
            let mut expected = mesh.clone();
            expected.compute_tangents();
            assert!(mesh.compute_tangents_split().is_empty());
            assert_eq!(mesh, expected);
            assert!(mesh.validate().is_err());
        }
    }

    #[test]
    fn split_tangents_match_the_corner_frames() {
        let angle = 0.1f32;
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(angle.cos(), angle.sin(), 0.0), Vec3::new(-angle.sin(), angle.cos(), 0.0)],
            normals: vec![Vec3::Z; 5],
            uvs: vec![Vec2::ZERO, Vec2::Y, Vec2::X, Vec2::Y, Vec2::X],
            indices: vec![0, 0, 1, 0, 1, 2, 0, 3, 4],
            ..Mesh::default()
        };
        let corners = mesh.clone().corner_tangents();
        mesh.compute_tangents_split();
        assert_eq!(mesh.positions.len(), 6);
        assert_eq!(mesh.indices[0], mesh.indices[3]);
        assert_ne!(mesh.indices[3], mesh.indices[6]);
        for (corner, &index) in mesh.indices.iter().enumerate() {
            assert_eq!(mesh.tangents[index as usize], corners[corner], "corner {corner}");
        }
    }

    #[test]
    fn mirrored_frames_keep_the_indices_and_vertex_count() {
        // Triangle (0, 1, 2) has u growing with x. Triangle (1, 3, 2) has the opposite UV
        // orientation, so vertices 1 and 2 have one corner frame for each triangle.
        let mut m = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(1.0, 1.0, 0.0), Vec3::Z],
            normals: vec![Vec3::Z, Vec3::Z, Vec3::Z, Vec3::Z, Vec3::X],
            uvs: vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(0.0, 0.0), Vec2::new(1.0, 2.0), Vec2::ZERO],
            indices: vec![0, 1, 2, 1, 3, 2],
            ..Mesh::default()
        };
        let corners = m.clone().corner_tangents();
        assert!(corners[1].w * corners[3].w < 0.0);
        m.compute_tangents();
        assert_eq!(m.indices, [0, 1, 2, 1, 3, 2]);
        assert_eq!((m.positions.len(), m.normals.len(), m.uvs.len(), m.tangents.len()), (5, 5, 5, 5));
        assert!(m.tangents[4].is_finite());
        assert!(m.tangents[4].truncate().dot(Vec3::X).abs() < 1e-6);
        assert!((m.tangents[4].truncate().length() - 1.0).abs() < 1e-6);
        assert_eq!((m.tangents[1], m.tangents[2], m.tangents[3]), (corners[1], corners[2], corners[4]));
    }

    #[test]
    fn tangents_keep_their_direction_when_the_squared_gradient_overflows_f64() {
        // The UV gradient along X is about -2e159, so its squared length overflows f64.
        let mut m = Mesh {
            positions: vec![Vec3::ZERO, Vec3::new(0.0, 1e38, 0.0), Vec3::new(1e38, 0.0, 0.0)],
            normals: vec![Vec3::NEG_Z; 3],
            uvs: vec![Vec2::ZERO, Vec2::new(f32::from_bits(1), 3e38), Vec2::new(0.0, 1e-38)],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        m.compute_tangents();
        for t in &m.tangents {
            assert!((t.truncate() - Vec3::NEG_X).length() < 1e-4, "{t:?}");
        }
    }

    #[test]
    fn an_overflowing_uv_gradient_joins_the_average_at_a_shared_edge() {
        // The first face's tangent is about -2e159 along X and the second face's is +Y, so the
        // shared corners average to a direction between them.
        let mut m = Mesh {
            positions: vec![Vec3::ZERO, Vec3::new(0.0, 1e38, 0.0), Vec3::new(1e38, 0.0, 0.0), Vec3::new(0.0, -1e38, 0.0)],
            normals: vec![Vec3::NEG_Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::new(f32::from_bits(1), 3e38), Vec2::new(0.0, 1e-38), Vec2::new(-1.0, 0.0)],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Mesh::default()
        };
        m.compute_tangents();
        for t in [m.tangents[0], m.tangents[2]] {
            assert!(t.x < -0.3 && t.y > 0.3, "{t:?}");
        }
    }

    #[test]
    fn an_overflowing_uv_gradient_keeps_its_face_tangent_when_the_average_opposes_it() {
        // At vertex 2 the second face's wider corner pulls the average toward +X, against the
        // first face's tangent of about -2e159 along X, so the first face's corner keeps its own.
        let mut m = Mesh {
            positions: vec![Vec3::ZERO, Vec3::new(0.0, 1e38, 0.0), Vec3::new(1e38, 0.0, 0.0), Vec3::new(5e37, -3e38, 0.0)],
            normals: vec![Vec3::NEG_Z; 4],
            uvs: vec![Vec2::ZERO, Vec2::new(f32::from_bits(1), 3e38), Vec2::new(0.0, 1e-38), Vec2::new(-1.0, 1e-30)],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Mesh::default()
        };
        m.compute_tangents();
        assert!((m.tangents[2].truncate() - Vec3::NEG_X).length() < 1e-4, "{:?}", m.tangents[2]);
    }

    #[test]
    fn listings_give_each_triangle_once_at_its_first_or_last_listing() {
        let mut m = quad();
        let listing = |start: u32, count: u32| SubMesh { name: "s".into(), material: 0, start, count };
        m.submeshes = vec![listing(0, 6), listing(0, 3), listing(3, 3), listing(0, 6)];
        assert_eq!(m.listings_of(0, false, "test").unwrap(), vec![0..2]);
        assert_eq!(m.listings_of(0, true, "test").unwrap(), vec![0..2]);
        m.submeshes = vec![listing(3, 3), listing(0, 6)];
        assert_eq!(m.listings_of(0, false, "test").unwrap(), vec![1..2, 0..1]);
        assert_eq!(m.listings_of(0, true, "test").unwrap(), vec![0..2]);
        m.submeshes = vec![listing(0, 3), listing(3, 3), listing(0, 3)];
        assert_eq!(m.listings_of(0, true, "test").unwrap(), vec![1..2, 0..1]);
        assert!(m.listings_of(1, true, "test").unwrap().is_empty());
        // 100,000 listings of every triangle still give each triangle once.
        m.submeshes = vec![listing(0, 6); 100_000];
        assert_eq!(m.listings_of(0, true, "test").unwrap(), vec![0..2]);
    }

    #[test]
    fn tangents_stay_finite_for_non_finite_input() {
        let mut m = quad();
        m.normals[0] = Vec3::NAN;
        m.normals[1] = Vec3::splat(f32::INFINITY);
        m.compute_tangents();
        assert!(m.tangents.iter().all(|t| t.is_finite() && (t.truncate().length() - 1.0).abs() < 1e-4), "{:?}", m.tangents);

        let mut m = quad();
        m.uvs[2] = Vec2::new(f32::NAN, 0.0);
        m.positions[1].x = f32::INFINITY;
        m.compute_tangents();
        assert!(m.tangents.iter().all(|t| t.is_finite()), "{:?}", m.tangents);
    }

    #[test]
    fn unmirrored_quad_keeps_a_positive_bitangent_sign() {
        // glTF UVs (v down) on a quad facing +Z: u follows +X and v decreases along +Y, so the
        // bitangent `cross(N, T) * w` must point up the image (+Y), which needs w = +1.
        let quad = || {
            Mesh::from_parts(
                vec![Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Y],
                Some(vec![Vec3::Z; 4]),
                vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO],
                vec![0, 1, 2, 0, 2, 3],
                "Default",
            )
            .unwrap()
        };
        let mut split = quad();
        assert!(split.compute_tangents_split().is_empty());
        for m in [quad(), split] {
            assert_eq!(m.tangents.len(), 4);
            for t in &m.tangents {
                assert!((t.truncate() - Vec3::X).length() < 1e-4 && t.w == 1.0, "{t:?}");
            }
        }
    }

    #[test]
    fn far_and_tiny_triangles_keep_their_tangent() {
        for edge in [1e-20_f32, 1e20] {
            let m = Mesh::from_parts(
                vec![Vec3::ZERO, Vec3::new(edge, 0.0, 0.0), Vec3::new(0.0, edge, 0.0)],
                Some(vec![Vec3::Z; 3]),
                vec![Vec2::new(0.0, 1.0), Vec2::new(1.0, 1.0), Vec2::new(0.0, 0.0)],
                vec![0, 1, 2],
                "Default",
            )
            .unwrap();
            for t in &m.tangents {
                assert!((t.truncate() - Vec3::X).length() < 1e-4 && t.w == 1.0, "edge {edge}: {t:?}");
            }
        }
    }

    #[test]
    fn fallback_tangents_agree_with_mikktspace() {
        // Each mesh is the quad with its UVs flipped one way; the fallback sets the same
        // direction and bitangent sign MikkTSpace does.
        for flip in [Vec2::new(1.0, 1.0), Vec2::new(-1.0, 1.0), Vec2::new(1.0, -1.0)] {
            let mut m = quad();
            for uv in &mut m.uvs {
                *uv = Vec2::new(uv.x * flip.x, uv.y * flip.y);
            }
            m.compute_tangents();
            let fallback = simple_tangents(&m.positions, &m.normals, &tangent_uvs(&m.uvs).collect::<Vec<_>>(), &m.indices);
            assert_eq!(m.tangents.len(), 4);
            for (&index, simple) in m.indices.iter().zip(&fallback) {
                let mikk = m.tangents[index as usize];
                assert!((mikk.truncate() - simple.truncate()).length() < 1e-4, "flip {flip}: {mikk:?} {simple:?}");
                assert_eq!(mikk.w, simple.w, "flip {flip}");
            }
        }
    }

    #[test]
    fn fallback_tangents_use_tiny_uv_differences() {
        // u grows with y and v with x, over a range of 1e-7: the UV determinant is -1e-14.
        let s = 1e-7_f32;
        let positions = [Vec3::ZERO, Vec3::X, Vec3::Y];
        let uvs = [Vec2::ZERO, Vec2::new(0.0, s), Vec2::new(s, 0.0)];
        for t in simple_tangents(&positions, &[Vec3::Z; 3], &uvs, &[0, 1, 2]) {
            assert!((t.truncate() - Vec3::Y).length() < 1e-4, "{t:?}");
        }
    }

    #[test]
    fn a_fan_around_one_vertex_skips_mikktspace() {
        for (k, affordable) in [(MAX_MIKKTSPACE_VALENCE, true), (MAX_MIKKTSPACE_VALENCE + 1, false)] {
            let mut positions = vec![Vec3::ZERO];
            for i in 0..=k {
                let a = i as f32 / k as f32 * std::f32::consts::TAU;
                positions.push(Vec3::new(a.cos(), a.sin(), 0.0));
            }
            let indices: Vec<u32> = (0..k as u32).flat_map(|i| [0, i + 1, i + 2]).collect();
            let (normals, uvs) = (vec![Vec3::Z; positions.len()], vec![Vec2::ZERO; positions.len()]);
            let mut corners = vec![Vec4::ZERO; indices.len()];
            let g = Mikk {
                positions: &positions,
                normals: &normals,
                uvs: &uvs,
                indices: &indices,
                corners: &mut corners,
                faces: Mikk::noncollapsed_faces(&positions, &indices),
            };
            assert_eq!(g.affordable(), affordable, "{k} triangles");
        }
    }

    #[test]
    fn wire_edges_leave_out_polygon_diagonals() {
        let l = Limits::default();
        let mut m = quad();
        assert_eq!(m.wire_edges(&l).unwrap(), vec![vec![(0, 1), (1, 2), (0, 2), (2, 3), (0, 3)]], "triangles show every edge");
        // Edge 2 of (0, 1, 2) and edge 0 of (0, 2, 3) split the quad.
        m.diagonals = vec![0b100, 0b001];
        assert_eq!(m.wire_edges(&l).unwrap(), vec![vec![(0, 1), (1, 2), (2, 3), (0, 3)]]);
        // A diagonal whose twin a seam split off (vertex 4 copies vertex 0) stays.
        let mut seam = m.clone();
        seam.indices[3] = 4;
        assert_eq!(seam.wire_edges(&l).unwrap()[0].len(), 6);
        // Appending keeps each side's diagonals on its own triangles.
        let mut a = Mesh::from_parts(m.positions.clone(), None, m.uvs.clone(), vec![0, 1, 2], "A").unwrap();
        a.append(&m);
        assert_eq!(a.diagonals, vec![0, 0b100, 0b001]);
        assert_eq!(crate::primitives::plane(1.0, 2).wire_edges(&l).unwrap()[0].len(), 12, "a 2×2 grid of quads has 12 edges");
        // Subdividing hides both halves of the diagonal and nothing else: 16 edges less 2.
        let sub = m.try_subdivided(&l).unwrap();
        assert_eq!(sub.diagonals.len(), sub.triangle_count());
        let edges = &sub.wire_edges(&l).unwrap()[0];
        assert_eq!(edges.len(), 14);
        assert!(edges.iter().all(|&(a, b)| !matches!((a, b), (0, 6) | (2, 6))), "diagonal halves {edges:?}");
    }

    #[test]
    fn unrelated_coincident_edges_do_not_hide_seam_exposed_diagonals() {
        let mut mesh = quad();
        mesh.positions.extend([mesh.positions[0], mesh.positions[0], mesh.positions[2], Vec3::Z]);
        // Vertex 4 is across a UV seam from vertex 0; edge 5-6 lies on the diagonal with its UVs.
        mesh.uvs.extend([Vec2::splat(3.0), mesh.uvs[0], mesh.uvs[2], Vec2::ZERO]);
        mesh.indices = vec![0, 1, 2, 4, 2, 3, 5, 6, 7];
        mesh.submeshes[0].count = mesh.indices.len() as u32;
        mesh.diagonals = vec![0b100, 0b001, 0];
        assert_eq!(mesh.wire_edges(&Limits::default()).unwrap(), vec![vec![(0, 1), (1, 2), (0, 2), (2, 4), (2, 3), (3, 4), (5, 6), (6, 7), (5, 7)]]);
    }

    #[test]
    fn uv_seams_are_where_the_uv_layout_splits() {
        let l = Limits::default();
        let mesh = quad();
        assert_eq!(mesh.uv_seam_edges(&l).unwrap(), vec![Vec::<(u32, u32)>::new()], "one UV island has no seam");

        // Vertex 4 copies vertex 0's position with another UV: the diagonal (0, 2) / (4, 2) is cut
        let mut seam = mesh.clone();
        seam.positions.push(seam.positions[0]);
        seam.normals.push(seam.normals[0]);
        seam.tangents.push(seam.tangents[0]);
        seam.uvs.push(Vec2::new(0.9, 0.9));
        seam.indices[3] = 4;
        assert_eq!(seam.uv_seam_edges(&l).unwrap(), vec![vec![(0, 2), (2, 4)]]);

        // The same split with the same UV is a hard edge, not a seam
        let mut hard = seam.clone();
        hard.uvs[4] = hard.uvs[0];
        assert_eq!(hard.uv_seam_edges(&l).unwrap(), vec![Vec::<(u32, u32)>::new()]);
    }

    #[test]
    fn uv_seams_join_positions_with_opposite_signed_zero() {
        let mut mesh = quad();
        mesh.positions.push(Vec3::new(-0.0, 0.0, 0.0));
        mesh.normals.push(mesh.normals[0]);
        mesh.tangents.push(mesh.tangents[0]);
        mesh.uvs.push(Vec2::new(0.9, 0.9));
        mesh.indices[3] = 4;
        assert_eq!(mesh.positions[0], mesh.positions[4]);
        assert_eq!(mesh.uv_seam_edges(&Limits::default()).unwrap(), vec![vec![(0, 2), (2, 4)]]);
    }

    #[test]
    fn uv_seams_skip_edges_between_vertices_at_one_position() {
        let (segments, rings) = (3, 2);
        let mesh = crate::primitives::try_sphere(1.0, segments, rings, &Limits::default()).unwrap();
        let seams = mesh.uv_seam_edges(&Limits::default()).unwrap();
        assert!(
            seams[0].iter().all(|&(from, to)| mesh.positions[from as usize] != mesh.positions[to as usize]),
            "zero-length seam edges at a pole: {seams:?}"
        );
        // Only the meridian where u = 0 meets u = 1 is a seam: columns 0 and 3, with the collapsed
        // pole triangles.
        assert_eq!(seams, vec![vec![(0, 4), (2, 7), (3, 7), (4, 8), (4, 9), (7, 11)]]);

        // A pole with a triangle without area in its cell: three copies of the pole, with
        // different UVs, joined by edges of no length.
        let pole = Vec3::Y;
        let (a, b) = (Vec3::X, Vec3::Z);
        let mut fan = Mesh {
            positions: vec![pole, pole, pole, a, b],
            uvs: vec![Vec2::ZERO, Vec2::new(0.5, 0.0), Vec2::X, Vec2::new(0.0, 1.0), Vec2::ONE],
            indices: vec![0, 3, 4, 0, 4, 1, 1, 4, 2],
            ..Mesh::default()
        };
        fan.submeshes = vec![SubMesh { name: "m".into(), material: 0, start: 0, count: 9 }];
        let seams = fan.uv_seam_edges(&Limits::default()).unwrap();
        assert!(seams[0].iter().all(|&(from, to)| fan.positions[from as usize] != fan.positions[to as usize]), "{seams:?}");
        // Edges 0-4, 1-4 and 2-4 join the same positions with different UVs, but the triangles
        // 0-4-1 and 1-4-2 have two corners at the pole and connect them in UV space, as the
        // corners of a pole row do, so none of them is a seam.
        assert_eq!(seams, vec![Vec::<(u32, u32)>::new()]);
        // Without the triangles that connect them, the three layouts of the edge are a seam.
        fan.indices = vec![0, 3, 4, 2, 4, 3];
        fan.submeshes[0].count = 6;
        assert_eq!(fan.uv_seam_edges(&Limits::default()).unwrap(), vec![vec![(0, 3), (0, 4), (2, 3), (2, 4)]]);
    }

    #[test]
    fn uv_seams_between_materials_belong_to_both_materials() {
        let mut mesh = quad();
        mesh.positions.push(mesh.positions[0]);
        mesh.normals.push(mesh.normals[0]);
        mesh.tangents.push(mesh.tangents[0]);
        mesh.uvs.push(Vec2::new(0.9, 0.9));
        mesh.indices[3] = 4;
        mesh.materials.push("second".into());
        mesh.submeshes[0].count = 3;
        mesh.submeshes.push(SubMesh { name: "second".into(), material: 1, start: 3, count: 3 });

        let l = Limits::default();
        assert_eq!(mesh.uv_seam_edges(&l).unwrap(), vec![vec![(0, 2)], vec![(2, 4)]]);
        mesh.uvs[4] = mesh.uvs[0];
        assert_eq!(mesh.uv_seam_edges(&l).unwrap(), vec![Vec::<(u32, u32)>::new(); 2], "a material boundary alone is not a UV seam");
    }

    #[test]
    fn material_uvs_leave_absent_attributes_absent() {
        // UVs only, two materials sharing the diagonal's vertices 0 and 2.
        let uvs = [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        let mut m = Mesh::from_slices(&positions, None, Some(&uvs), &[0, 1, 2, 0, 2, 3], &Limits::default()).unwrap();
        m.materials = vec!["a".into(), "b".into()];
        m.submeshes =
            vec![SubMesh { name: "a".into(), material: 0, start: 0, count: 3 }, SubMesh { name: "b".into(), material: 1, start: 3, count: 3 }];
        m.map_material_uvs(1, |uv| uv * 0.5, &Limits::default()).unwrap();
        assert_eq!(m.positions.len(), 6, "vertices 0 and 2 are copied for material 1");
        assert_eq!(m.uvs.len(), 6);
        assert!(m.normals.is_empty() && m.tangents.is_empty() && m.colors.is_empty(), "{m:?}");
    }

    #[test]
    fn validate_catches_bad_indices() {
        let mut m = quad();
        m.indices[0] = 99;
        assert!(m.validate().is_err());
        let mut m = quad();
        m.uvs.pop();
        assert!(m.validate().is_err());
    }

    #[test]
    fn append_offsets_indices_and_materials() {
        let mut a = quad();
        let b = quad();
        a.append(&b);
        assert_eq!(a.indices[6], 4);
        assert_eq!(a.submeshes[1].material, 1);
        assert_eq!(a.submeshes[1].start, 6);
        a.validate().unwrap();
        // Colors on one side only: the other side's vertices become white.
        let mut red = quad();
        red.colors = vec![Vec4::new(1.0, 0.0, 0.0, 1.0); 4];
        a.append(&red);
        assert_eq!(a.colors.len(), 12);
        assert_eq!((a.colors[0], a.colors[8]), (Vec4::ONE, Vec4::new(1.0, 0.0, 0.0, 1.0)));
        a.append(&quad());
        assert_eq!(a.colors[15], Vec4::ONE);
        a.validate().unwrap();
        a.colors.pop();
        assert!(a.validate().is_err());
    }

    #[test]
    fn material_uvs_remap_and_split_shared_vertices() {
        // quad(): two triangles sharing an edge; put the second in its own material.
        let mut m = quad();
        m.materials = vec!["a".into(), "b".into()];
        m.submeshes =
            vec![SubMesh { name: "a".into(), material: 0, start: 0, count: 3 }, SubMesh { name: "b".into(), material: 1, start: 3, count: 3 }];
        let before = m.clone();
        let l = Limits::default();
        m.map_material_uvs(1, |uv| uv + Vec2::X, &l).unwrap();
        m.validate().unwrap();
        assert_eq!(m.vertex_count(), 6, "the two shared vertices are split");
        assert_eq!(&m.indices[..3], &before.indices[..3]);
        for k in 0..3 {
            let (old, new) = (before.indices[k] as usize, m.indices[k] as usize);
            assert_eq!(m.uvs[new], before.uvs[old], "material a keeps its UVs");
            let (old, new) = (before.indices[3 + k] as usize, m.indices[3 + k] as usize);
            assert_eq!((m.uvs[new], m.positions[new]), (before.uvs[old] + Vec2::X, before.positions[old]));
        }
        assert_eq!(m.uv_tiles(1, &l).unwrap().into_iter().collect::<Vec<_>>(), vec![(1, 0)]);
        assert_eq!(m.uv_tiles(0, &l).unwrap().into_iter().collect::<Vec<_>>(), vec![(0, 0)]);
    }

    #[test]
    fn material_uvs_pass_each_corner_the_centroid_of_its_triangle() {
        // A fan of triangles t = (0, t + 1, t + 2): vertex 0 is in every triangle, and vertex
        // v >= 2 is in triangles v - 2 and v - 1.
        let fan = 40u32;
        let positions = (0..=fan + 1).map(|i| Vec3::new(i as f32, (i * i) as f32, 0.0)).collect();
        let uvs: Vec<Vec2> = (0..=fan + 1).map(|i| Vec2::new(i as f32, 0.5 * i as f32 + 0.25)).collect();
        let indices = (0..fan).flat_map(|t| [0, t + 1, t + 2]).collect();
        let mut m = Mesh::from_parts(positions, None, uvs.clone(), indices, "a").unwrap();
        let centroid = |t: u32| (uvs[0] + uvs[t as usize + 1] + uvs[t as usize + 2]) / 3.0;
        m.map_material_uvs_with(0, |c, _| c, &Limits::default()).unwrap();
        m.validate().unwrap();
        for t in 0..fan {
            for v in m.tri(t as usize).unwrap() {
                assert_eq!(m.uvs[v], centroid(t), "triangle {t}");
            }
        }
        // Vertex 0 gets a copy for each triangle after the first, and each of vertices 2..=fan
        // one for its second triangle.
        assert_eq!(m.vertex_count() as u32, (fan + 2) + (fan - 1) + (fan - 1));
    }

    #[test]
    fn material_uvs_split_vertices_on_a_tile_border() {
        // Two triangles share the edge at u = 1; the first lies in tile 0, the second in tile 1.
        let positions = vec![Vec3::new(0.5, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), Vec3::new(1.0, 1.0, 0.0), Vec3::new(1.5, 0.0, 0.0)];
        let uvs = vec![Vec2::new(0.5, 0.0), Vec2::new(1.0, 0.0), Vec2::new(1.0, 1.0), Vec2::new(1.5, 0.0)];
        let mut m = Mesh::from_parts(positions, None, uvs, vec![0, 1, 2, 1, 3, 2], "m").unwrap();
        // Tile 0 packs into 0..0.5 and tile 1 into 0.6..1.1.
        let l = Limits::default();
        m.map_material_uvs_with(0, |c, uv| if c.x < 1.0 { uv * 0.5 } else { (uv - Vec2::X) * 0.5 + Vec2::new(0.6, 0.0) }, &l).unwrap();
        m.validate().unwrap();
        assert_eq!(m.vertex_count(), 6, "the two border vertices are split");
        let u = |t: usize| m.tri(t).unwrap().map(|v| m.uvs[v].x);
        assert_eq!(u(0), [0.25, 0.5, 0.5]);
        assert_eq!(u(1), [0.6, 0.85, 0.6]);
        // The split copies count against the vertex limit, and the mesh is left unchanged.
        let mut m = Mesh::from_parts(
            vec![Vec3::new(0.5, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), Vec3::new(1.0, 1.0, 0.0), Vec3::new(1.5, 0.0, 0.0)],
            None,
            vec![Vec2::new(0.5, 0.0), Vec2::new(1.0, 0.0), Vec2::new(1.0, 1.0), Vec2::new(1.5, 0.0)],
            vec![0, 1, 2, 1, 3, 2],
            "m",
        )
        .unwrap();
        let before = m.clone();
        let five = Limits { max_vertices: 5, ..Limits::default() };
        let r = m.map_material_uvs_with(0, |c, uv| if c.x < 1.0 { uv * 0.5 } else { uv }, &five);
        assert_eq!(r, Err(MeshOpsError::TooLarge { what: "vertex count", got: 6, limit: 5 }));
        assert_eq!(m, before);
    }

    #[test]
    fn material_uvs_keep_vertices_shared_when_the_map_agrees() {
        let mut m = quad();
        let count = m.vertex_count();
        m.map_material_uvs_with(0, |_, uv| uv * 0.5, &Limits::default()).unwrap();
        m.validate().unwrap();
        assert_eq!(m.vertex_count(), count);
    }

    #[test]
    fn uv_centroids_of_large_finite_uvs_stay_finite() {
        // Three UVs of 1.5e38 sum past f32::MAX; their centroid is 1.5e38.
        let big = Vec2::splat(1.5e38);
        let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::Y], None, vec![big; 3], vec![0, 1, 2], "a").unwrap();
        let l = Limits::default();
        // Its tile is past i32, so it is an error rather than a saturated tile.
        assert!(matches!(m.uv_tiles(0, &l), Err(MeshOpsError::Invalid(_))));
        m.map_material_uvs_with(0, |c, _| c, &l).unwrap();
        assert_eq!(m.uvs, vec![big; 3]);
        // -2^31 is the lowest tile that fits; 2^31 is past the highest.
        let edge = |uv: Vec2| Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::Y], None, vec![uv; 3], vec![0, 1, 2], "a").unwrap();
        assert_eq!(edge(Vec2::new(-2_147_483_648.0, 0.0)).uv_tiles(0, &l).unwrap(), vec![(i32::MIN, 0)]);
        assert!(matches!(edge(Vec2::new(0.0, 2_147_483_648.0)).uv_tiles(0, &l), Err(MeshOpsError::Invalid(_))));
        // Tiles come from the f32 centroid the mapping callback sees: 1 - 2^-24, 1 and 1 average
        // just under 1, which rounds to 1 in both.
        let near = vec![Vec2::new(1.0 - 2f32.powi(-24), 0.0), Vec2::X, Vec2::X];
        let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::Y], None, near, vec![0, 1, 2], "a").unwrap();
        assert_eq!(m.uv_tiles(0, &l).unwrap(), vec![(1, 0)]);
        m.map_material_uvs_with(0, |c, _| c.floor(), &l).unwrap();
        assert_eq!(m.uvs, vec![Vec2::new(1.0, 0.0); 3]);
    }

    /// One triangle in UV tile (0, 0) that `listings` submeshes of material 0 all list.
    fn listed_triangle(listings: usize) -> Mesh {
        let uvs = vec![Vec2::new(0.1, 0.1), Vec2::new(0.9, 0.1), Vec2::new(0.1, 0.9)];
        let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::Y], None, uvs, vec![0, 1, 2], "a").unwrap();
        m.submeshes = vec![SubMesh { name: "a".into(), material: 0, start: 0, count: 3 }; listings];
        m
    }

    fn at_most(triangles: usize) -> Limits {
        Limits { max_triangles: triangles, ..Limits::default() }
    }

    fn too_many(got: u64, limit: u64) -> MeshOpsError {
        MeshOpsError::TooLarge { what: "triangle count", got, limit }
    }

    #[test]
    fn listed_triangles_bound_wire_edges() {
        let m = listed_triangle(5);
        m.validate().unwrap();
        assert_eq!(m.wire_edges(&at_most(4)), Err(too_many(5, 4)));
        assert_eq!(too_many(5, 4).to_string(), "triangle count 5 is over the limit of 4");
        assert_eq!(m.wire_edges(&at_most(5)).unwrap(), vec![vec![(0, 1), (1, 2), (0, 2)]]);
    }

    #[test]
    fn listed_triangles_bound_uv_seams() {
        let m = listed_triangle(5);
        assert_eq!(m.uv_seam_edges(&at_most(4)), Err(too_many(5, 4)));
        assert_eq!(m.uv_seam_edges(&at_most(5)).unwrap(), vec![Vec::<(u32, u32)>::new()]);
    }

    #[test]
    fn listed_triangles_bound_uv_tiles() {
        let m = listed_triangle(5);
        assert_eq!(m.uv_tiles(0, &at_most(4)), Err(too_many(5, 4)));
        assert_eq!(m.uv_tiles(0, &at_most(5)).unwrap().into_iter().collect::<Vec<_>>(), vec![(0, 0)]);
    }

    #[test]
    fn material_mapping_bounds_split_vertices() {
        // quad(): the second triangle in its own material shares two vertices with the first.
        let mut m = quad();
        m.materials = vec!["a".into(), "b".into()];
        m.submeshes =
            vec![SubMesh { name: "a".into(), material: 0, start: 0, count: 3 }, SubMesh { name: "b".into(), material: 1, start: 3, count: 3 }];
        let before = m.clone();
        let calls = std::cell::Cell::new(0);
        let f = |uv: Vec2| {
            calls.set(calls.get() + 1);
            uv + Vec2::X
        };
        let vertices = |max_vertices| Limits { max_vertices, ..Limits::default() };
        for limit in [4, 5] {
            let too_large = MeshOpsError::TooLarge { what: "vertex count", got: 6, limit: limit as u64 };
            assert_eq!(m.map_material_uvs(1, f, &vertices(limit)), Err(too_large));
            assert_eq!((calls.get(), &m), (0, &before), "nothing is mapped or changed");
        }
        m.map_material_uvs(1, f, &vertices(6)).unwrap();
        assert_eq!((calls.get(), m.vertex_count()), (3, 6));
        m.validate().unwrap();

        // A mesh over the limit without any shared vertex.
        let mut one = listed_triangle(1);
        let before = one.clone();
        assert_eq!(one.map_material_uvs(0, f, &vertices(2)), Err(MeshOpsError::TooLarge { what: "vertex count", got: 3, limit: 2 }));
        assert_eq!((calls.get(), &one), (3, &before));
        one.map_material_uvs(0, f, &vertices(3)).unwrap();
        assert_eq!((calls.get(), one.vertex_count()), (6, 3));
    }

    #[test]
    fn listed_triangles_bound_material_mapping() {
        let mut m = listed_triangle(5);
        let before = m.clone();
        let calls = std::cell::Cell::new(0);
        let f = |uv: Vec2| {
            calls.set(calls.get() + 1);
            uv + Vec2::X
        };
        assert_eq!(m.map_material_uvs(0, f, &at_most(4)), Err(too_many(5, 4)));
        assert_eq!((calls.get(), &m), (0, &before), "nothing is mapped or changed");
        m.map_material_uvs(0, f, &at_most(5)).unwrap();
        assert_eq!(calls.get(), 3, "each vertex is mapped once");
        m.validate().unwrap();
        assert_eq!(m.uvs, before.uvs.iter().map(|uv| *uv + Vec2::X).collect::<Vec<_>>());
    }

    #[test]
    fn repeated_listing_keeps_single_hidden_edge() {
        let mut once = listed_triangle(1);
        once.diagonals = vec![0b001];
        let mut twice = once.clone();
        twice.submeshes.push(twice.submeshes[0].clone());
        let edges = once.wire_edges(&at_most(1)).unwrap();
        assert_eq!(edges, vec![vec![(0, 1), (1, 2), (0, 2)]], "a hidden edge with one triangle stays");
        assert_eq!(twice.wire_edges(&at_most(2)).unwrap(), edges);

        // A quad whose diagonal a seam split (vertex 4 copies vertex 0 with another UV): each half
        // keeps its diagonal, also when a second submesh lists the second half again.
        let mut seam = quad();
        seam.positions.push(seam.positions[0]);
        seam.normals.push(seam.normals[0]);
        seam.tangents.push(seam.tangents[0]);
        seam.uvs.push(Vec2::new(0.9, 0.9));
        seam.indices[3] = 4;
        seam.diagonals = vec![0b100, 0b001];
        let edges = seam.wire_edges(&at_most(2)).unwrap();
        assert_eq!(edges[0].len(), 6, "{edges:?}");
        seam.submeshes.push(SubMesh { name: "again".into(), material: 0, start: 3, count: 3 });
        assert_eq!(seam.wire_edges(&at_most(3)).unwrap(), edges);
        // A copy with the same UV is not a seam, so the diagonal stays hidden.
        seam.uvs[4] = seam.uvs[0];
        assert_eq!(seam.wire_edges(&at_most(3)).unwrap()[0].len(), 4);
    }

    #[test]
    fn first_listings_of_overlapping_ranges() {
        // A repeated range, the gaps around and between earlier ranges, a range touching an
        // earlier one, a range over all of them and an empty range.
        let ranges = [10..20, 10..20, 30..40, 5..45, 45..50, 0..60, 7..7];
        assert_eq!(first_listings(&ranges).unwrap(), vec![10..20, 30..40, 5..10, 20..30, 40..45, 45..50, 0..5, 50..60]);
        // A later range inside an earlier one adds nothing; an earlier range inside a later one
        // splits it.
        assert_eq!(first_listings(&[0..10, 2..4]).unwrap(), vec![0..10]);
        assert_eq!(first_listings(&[2..4, 0..10]).unwrap(), vec![2..4, 0..2, 4..10]);
        assert_eq!(first_listings(&[]).unwrap(), Vec::<std::ops::Range<usize>>::new());
    }

    #[test]
    fn mapping_rejects_cross_material_triangle_overlap() {
        let mut m = listed_triangle(1);
        m.materials.push("b".into());
        m.submeshes.push(SubMesh { name: "b".into(), material: 1, start: 0, count: 3 });
        m.validate().unwrap();
        let before = m.clone();
        let calls = std::cell::Cell::new(0);
        let result = m.map_material_uvs(
            0,
            |uv| {
                calls.set(calls.get() + 1);
                uv
            },
            &Limits::default(),
        );
        assert_eq!(result, Err(MeshOpsError::Invalid("triangle belongs to more than one material".into())));
        assert_eq!((calls.get(), &m), (0, &before), "nothing is mapped or changed");

        // Material a lists both triangles of a quad; b lists the second one, after a range of a
        // that ends where b starts.
        let mut quad2 = quad();
        quad2.materials = vec!["a".into(), "b".into()];
        let sub = |material, start| SubMesh { name: String::new(), material, start, count: 3 };
        quad2.submeshes = vec![sub(0, 0), sub(1, 3)];
        assert_eq!(quad2.listed_by_other(0), Ok(false), "adjacent ranges do not overlap");
        quad2.submeshes.push(sub(0, 3));
        let invalid = Err(MeshOpsError::Invalid("triangle belongs to more than one material".into()));
        assert_eq!(quad2.map_material_uvs(0, |uv| uv, &Limits::default()), invalid);
        assert_eq!(quad2.map_material_uvs(1, |uv| uv, &Limits::default()), invalid);
    }

    #[test]
    fn material_uv_maps_need_one_uv_per_vertex() {
        // Two materials share the quad's diagonal, so a map would copy two vertices.
        let mut two = quad();
        two.materials = vec!["a".into(), "b".into()];
        two.submeshes =
            vec![SubMesh { name: String::new(), material: 0, start: 0, count: 3 }, SubMesh { name: String::new(), material: 1, start: 3, count: 3 }];
        assert_eq!(two.uvs.len(), 4);
        for uvs in [Vec::new(), vec![Vec2::ZERO; 5]] {
            let mut m = two.clone();
            m.uvs = uvs;
            let before = m.clone();
            let calls = std::cell::Cell::new(0);
            let result = m.map_material_uvs_with(
                0,
                |_, _| {
                    calls.set(calls.get() + 1);
                    Vec2::ONE
                },
                &Limits::default(),
            );
            assert!(matches!(result, Err(MeshOpsError::Invalid(_))), "{} UVs: {result:?}", before.uvs.len());
            assert_eq!((calls.get(), &m), (0, &before));
        }
        let mut whole = two.clone();
        whole.map_material_uvs(0, |_| Vec2::ONE, &Limits::default()).unwrap();
        assert_eq!(whole.positions.len(), 6);
        assert!(whole.indices[..3].iter().all(|&v| whole.uvs[v as usize] == Vec2::ONE));
        for (new, old) in whole.indices[3..].iter().zip(&two.indices[3..]) {
            assert_eq!(whole.uvs[*new as usize], two.uvs[*old as usize]);
        }
    }

    #[test]
    fn edges_group_submesh_ranges_by_material_in_order() {
        // Material b lists triangle 1, then triangle 0; material c lists none.
        let mut m = quad();
        m.materials = vec!["a".into(), "b".into(), "c".into()];
        m.submeshes = vec![
            SubMesh { name: "b".into(), material: 1, start: 3, count: 3 },
            SubMesh { name: "a".into(), material: 0, start: 0, count: 3 },
            SubMesh { name: "b".into(), material: 1, start: 0, count: 3 },
        ];
        assert_eq!(m.ranges_by_material(&at_most(3)).unwrap(), vec![vec![0..1], vec![1..2, 0..1], vec![]]);
        assert_eq!(m.ranges_by_material(&at_most(2)), Err(too_many(3, 2)));
        assert_eq!(m.wire_edges(&at_most(3)).unwrap(), vec![vec![(0, 1), (1, 2), (0, 2)], vec![(0, 2), (2, 3), (0, 3), (0, 1), (1, 2)], vec![]]);
        assert_eq!(m.uv_seam_edges(&at_most(3)).unwrap(), vec![Vec::<(u32, u32)>::new(); 3]);
    }

    #[test]
    fn subdivision_shares_edge_midpoints() {
        let m = quad().subdivided();
        // 4 corners + 5 edge midpoints (the diagonal is shared), 8 triangles.
        assert_eq!((m.positions.len(), m.triangle_count()), (9, 8));
        assert_eq!(m.uvs.len(), 9);
        assert_eq!((m.submeshes[0].start, m.submeshes[0].count), (0, 24));
        m.validate().unwrap();
    }

    /// An index past the last vertex reads as the origin in MikkTSpace's callbacks. With two
    /// positions at the origin and one missing, the degenerate-mesh guard (which sees the missing
    /// vertex as different) let it through while MikkTSpace saw every triangle as degenerate and
    /// underflowed: a panic in debug builds, an out-of-bounds walk in release.
    #[test]
    fn from_parts_refuses_an_out_of_range_index_without_crashing() {
        let positions = vec![Vec3::ZERO, Vec3::X];
        let uvs = vec![Vec2::ZERO, Vec2::X];
        let e = Mesh::from_parts(positions, None, uvs, vec![0, 1, 2], "M").unwrap_err();
        assert!(e.to_string().contains("out of range"), "{e}");
    }

    /// `from_parts` refuses a mesh over its triangle cap before it computes normals and tangents.
    /// With a cap of one triangle, a two-triangle mesh is refused, though `validate` passes it.
    #[test]
    fn from_parts_checks_the_triangle_cap_before_computing_attributes() {
        let positions = vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ONE];
        let uvs = vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ONE];
        let e = Mesh::from_parts_capped(positions, None, uvs, vec![0, 1, 2, 1, 3, 2], "M", 1).unwrap_err();
        assert!(e.to_string().contains("more than 1 triangles"), "{e}");
    }

    #[test]
    fn tangents_of_a_mesh_with_an_out_of_range_index_fall_back_without_crashing() {
        for indices in [vec![0, 1, 2], vec![0, 0, 2], vec![0, 1, 5, 0, 1, 1]] {
            let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::Y], None, vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![0, 1, 2], "M").unwrap();
            m.positions.truncate(2);
            m.normals.truncate(2);
            m.uvs.truncate(2);
            m.indices = indices;
            m.compute_tangents();
            assert_eq!(m.tangents.len(), 2);
            assert!(m.tangents.iter().all(|t| t.is_finite()), "{:?}", m.tangents);
        }
    }

    #[test]
    fn submesh_ranges_and_append_reject_overflow() {
        // A submesh whose end passes u32::MAX: no triangles, and no overflow.
        let mut m = quad();
        m.submeshes[0] = SubMesh { name: "far".into(), material: 0, start: u32::MAX - 2, count: 6 };
        assert_eq!(m.triangles_of(0).count(), 0);
        assert_eq!(m.material_of(1), None);

        // Rebasing a submesh past u32::MAX is an error that leaves the mesh as it was.
        let mut far = quad();
        far.submeshes[0].start = u32::MAX - 5;
        let mut a = quad();
        let before = a.clone();
        assert!(a.try_append(&far).is_err());
        a.append(&far);
        assert_eq!(a, before);
    }

    #[test]
    fn tangents_reject_non_finite_and_survive_extreme_positions() {
        let quad_at = |s: f32| [[0.0, 0.0, 0.0], [s, 0.0, 0.0], [s, s, 0.0], [0.0, s, 0.0]];
        let normals = [[0.0, 0.0, 1.0]; 4];
        let uvs = [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]];
        let indices = [0, 1, 2, 0, 2, 3];
        let limits = Limits::default();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut positions = quad_at(1.0);
            positions[2][1] = bad;
            assert!(crate::tangents(&positions, &normals, &uvs, &indices, &limits).is_err(), "{bad}");
            let mut normal = normals;
            normal[1][0] = bad;
            assert!(crate::tangents(&quad_at(1.0), &normal, &uvs, &indices, &limits).is_err(), "normal {bad}");
            let mut uv = uvs;
            uv[3][1] = bad;
            assert!(crate::tangents(&quad_at(1.0), &normals, &uv, &indices, &limits).is_err(), "uv {bad}");
            // The Mesh form falls back instead of handing the value to MikkTSpace.
            let mut m = Mesh { positions: positions.iter().map(|p| Vec3::from_array(*p)).collect(), indices: indices.to_vec(), ..Mesh::default() };
            m.compute_tangents();
            assert_eq!(m.tangents.len(), 4);
        }
        // Near f32::MAX the edge products overflow unless the positions are scaled first.
        for s in [3e38f32, 1e30, 1e9, 1e6, 1e-6, 1e-9, 1e-30] {
            let t = crate::tangents(&quad_at(s), &normals, &uvs, &indices, &limits).unwrap();
            for t in &t {
                assert!((Vec4::from_array(*t) - Vec4::new(1.0, 0.0, 0.0, 1.0)).length() < 1e-4, "scale {s}: {t:?}");
            }
            let n = crate::smooth_normals(&quad_at(s), &indices, &limits).unwrap();
            assert!(n.iter().all(|n| (Vec3::from_array(*n) - Vec3::Z).length() < 1e-5), "scale {s}: {n:?}");
        }
        let large_uvs = uvs.map(|uv| [uv[0] * 3e38, uv[1] * 3e38]);
        let t = crate::tangents(&quad_at(1.0), &normals, &large_uvs, &indices, &limits).unwrap();
        assert!(t.iter().all(|t| (Vec4::from_array(*t) - Vec4::new(1.0, 0.0, 0.0, 1.0)).length() < 1e-4), "{t:?}");
        // The largest positions and UVs that are not divided first.
        let edge_uvs = uvs.map(|uv| [uv[0] * 1e6, uv[1] * 1e6]);
        let t = crate::tangents(&quad_at(1e6), &normals, &edge_uvs, &indices, &limits).unwrap();
        assert!(t.iter().all(|t| (Vec4::from_array(*t) - Vec4::new(1.0, 0.0, 0.0, 1.0)).length() < 1e-4), "{t:?}");
    }

    #[test]
    fn tangents_stay_finite_beside_a_non_finite_normal() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut m = quad();
            m.normals[1] = Vec3::new(bad, 0.0, 1.0);
            m.compute_tangents();
            assert_eq!(m.tangents.len(), 4, "{bad}");
            for (v, t) in m.tangents.iter().enumerate() {
                assert!(t.is_finite() && t.w.abs() == 1.0, "{bad}, vertex {v}: {t:?}");
                assert!((t.truncate().length() - 1.0).abs() < 1e-5, "{bad}, vertex {v}: {t:?}");
            }
        }
    }

    #[test]
    fn normals_of_many_large_triangles_at_one_vertex_do_not_overflow() {
        // Twenty copies of one triangle: the summed face normal at each corner is 2e19 long, and
        // its square is past f32::MAX.
        let positions = [[0.0, 0.0, 0.0], [1e9, 0.0, 0.0], [0.0, 1e9, 0.0]];
        let indices = [0u32, 1, 2].repeat(20);
        let n = crate::smooth_normals(&positions, &indices, &Limits::default()).unwrap();
        assert!(n.iter().all(|n| (Vec3::from_array(*n) - Vec3::Z).length() < 1e-6), "{n:?}");
        // The same sum normalizes without the division, as it does for a vector whose square
        // rounds to zero.
        assert_eq!(unit(Vec3::new(0.0, 0.0, 2e19)), Some(Vec3::Z));
        // A squared length that is subnormal in `f32`.
        assert_eq!(unit(Vec3::new(5.0 * 2f32.powi(-77), 0.0, 0.0)), Some(Vec3::X));
        assert_eq!(unit(Vec3::new(-1e-25, 0.0, 0.0)), Some(Vec3::NEG_X));
        assert_eq!((unit(Vec3::ZERO), unit(Vec3::new(f32::NAN, 0.0, 0.0)), unit(Vec3::new(f32::INFINITY, 0.0, 0.0))), (None, None, None));
    }

    #[test]
    fn subdivided_midpoint_directions_are_normalized_before_rounding() {
        // The two normals nearly cancel; their midpoint points along +X, with a component that
        // rounds to zero in `f32`.
        let tiny = f32::from_bits(1);
        let mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            normals: vec![Vec3::new(tiny, 1.0, 0.0), Vec3::NEG_Y, Vec3::Z],
            tangents: vec![Vec4::new(tiny, 1.0, 0.0, 1.0), Vec4::new(0.0, -1.0, 0.0, 1.0), Vec4::X.with_w(1.0)],
            indices: vec![0, 1, 2],
            submeshes: vec![SubMesh { name: "m".into(), start: 0, count: 3, material: 0 }],
            materials: vec!["m".into()],
            ..Default::default()
        };
        let out = mesh.try_subdivided(&Limits::default()).unwrap();
        // Vertex 3 is the midpoint of the edge from 0 to 1.
        assert_eq!(out.normals[3], Vec3::X);
        assert_eq!(out.tangents[3], Vec4::new(1.0, 0.0, 0.0, 1.0));
    }

    /// A cube from -1 to 1: eight shared corners (bit 0 of the index is +X, bit 1 +Y, bit 2 +Z)
    /// and two triangles per face, counterclockwise seen from outside.
    fn cube_corners() -> (Vec<[f32; 3]>, Vec<u32>) {
        let positions = (0..8u32).map(|i| [0, 1, 2].map(|axis| if i >> axis & 1 == 1 { 1.0 } else { -1.0 })).collect();
        let quads = [[0, 4, 6, 2], [1, 3, 7, 5], [0, 1, 5, 4], [2, 6, 7, 3], [0, 2, 3, 1], [4, 5, 7, 6]];
        (positions, quads.iter().flat_map(|[a, b, c, d]| [*a, *b, *c, *a, *c, *d]).collect())
    }

    /// A UV sphere of radius 1 around the origin, counterclockwise seen from outside: a vertex at
    /// each pole and `segments` vertices on each of `rings - 1` rings. With `seam`, every ring
    /// repeats its first vertex at its end, as a UV seam needs; the third value lists the
    /// vertices on the seam.
    fn uv_sphere(segments: u32, rings: u32, seam: bool) -> (Vec<[f32; 3]>, Vec<u32>, Vec<usize>) {
        let columns = segments + u32::from(seam);
        let at = |ring: u32, column: u32| 1 + (ring - 1) * columns + if seam { column } else { column % segments };
        let south = 1 + (rings - 1) * columns;
        let mut positions = vec![[0.0, 1.0, 0.0]];
        let mut on_seam = Vec::new();
        for ring in 1..rings {
            let theta = std::f32::consts::PI * ring as f32 / rings as f32;
            for column in 0..columns {
                // The repeated vertex at the end of a ring is at the same position as the first.
                let phi = std::f32::consts::TAU * (column % segments) as f32 / segments as f32;
                if seam && (column == 0 || column == segments) {
                    on_seam.push(positions.len());
                }
                positions.push([theta.sin() * phi.cos(), theta.cos(), theta.sin() * phi.sin()]);
            }
        }
        positions.push([0.0, -1.0, 0.0]);
        let mut indices = Vec::new();
        for column in 0..segments {
            indices.extend([0, at(1, column + 1), at(1, column)]);
            for ring in 1..rings - 1 {
                let (a, b, c, d) = (at(ring, column), at(ring, column + 1), at(ring + 1, column), at(ring + 1, column + 1));
                indices.extend([a, b, d, a, d, c]);
            }
            indices.extend([south, at(rings - 1, column), at(rings - 1, column + 1)]);
        }
        (positions, indices, on_seam)
    }

    fn smooth(positions: &[[f32; 3]], indices: &[u32]) -> Vec<Vec3> {
        crate::smooth_normals(positions, indices, &Limits::default()).unwrap().into_iter().map(Vec3::from_array).collect()
    }

    fn flat(positions: &[[f32; 3]], indices: &[u32]) -> crate::FlatNormals {
        crate::flat_normals(positions, indices, &Limits::default()).unwrap()
    }

    #[test]
    fn flat_normals_of_a_cube_are_its_face_normals() {
        let (positions, indices) = cube_corners();
        let f = flat(&positions, &indices);
        assert_eq!(f.indices, (0..36).collect::<Vec<u32>>());
        assert_eq!(f.source, indices);
        for (k, n) in f.normals.iter().enumerate() {
            assert_eq!(f.positions[k], positions[f.source[k] as usize]);
            // The face's center lies on the axis it faces.
            let corners = &indices[k / 3 * 3..k / 3 * 3 + 3];
            let center = corners.iter().map(|&v| Vec3::from_array(positions[v as usize])).sum::<Vec3>() / 3.0;
            let axis = (0..3).max_by(|&a, &b| center[a].abs().total_cmp(&center[b].abs())).unwrap();
            let mut face = Vec3::ZERO;
            face[axis] = center[axis].signum();
            assert_eq!(Vec3::from_array(*n), face, "corner {k}");
        }
    }

    #[test]
    fn smooth_normals_of_a_sphere_point_outward() {
        let (positions, indices, _) = uv_sphere(32, 16, false);
        for (p, n) in positions.iter().zip(smooth(&positions, &indices)) {
            let p = Vec3::from_array(*p);
            assert!((n.length() - 1.0).abs() < 1e-6, "{n}");
            assert!(n.dot(p) > 0.995, "{p} {n}");
        }
        let f = flat(&positions, &indices);
        for (corners, normals) in f.positions.chunks(3).zip(f.normals.chunks(3)) {
            let center = corners.iter().map(|p| Vec3::from_array(*p)).sum::<Vec3>().normalize();
            assert!(Vec3::from_array(normals[0]).dot(center) > 0.99, "{center} {:?}", normals[0]);
        }
    }

    #[test]
    fn a_zero_area_triangle_adds_nothing_and_makes_no_nan() {
        // A unit square in the YZ plane facing +X, a triangle along its edge from vertex 0 through
        // vertex 1 to vertex 4, and a triangle with a repeated corner.
        let positions = [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 1.0], [0.0, 0.0, 1.0], [0.0, 2.0, 0.0]];
        let square = [0, 1, 2, 0, 2, 3];
        let with_degenerate = [0, 1, 2, 0, 2, 3, 0, 1, 4, 2, 2, 3];
        let normals = smooth(&positions, &with_degenerate);
        assert_eq!(normals, smooth(&positions, &square));
        assert_eq!(normals, vec![Vec3::X, Vec3::X, Vec3::X, Vec3::X, Vec3::Y]);
        let f = flat(&positions, &with_degenerate);
        let expected = [[1.0, 0.0, 0.0]; 6].into_iter().chain([[0.0, 0.0, 1.0]; 6]).collect::<Vec<_>>();
        assert_eq!(f.normals, expected);
    }

    #[test]
    fn normals_of_an_empty_mesh_are_empty() {
        let l = Limits::default();
        assert_eq!(crate::smooth_normals(&[], &[], &l).unwrap(), Vec::<[f32; 3]>::new());
        assert_eq!(
            crate::flat_normals(&[], &[], &l).unwrap(),
            crate::FlatNormals { positions: vec![], normals: vec![], indices: vec![], source: vec![] }
        );
        // A vertex without triangles gets +Y from the smooth builder and is left out by the flat one.
        assert_eq!(crate::smooth_normals(&[[1.0, 2.0, 3.0]], &[], &l).unwrap(), vec![[0.0, 1.0, 0.0]]);
        assert!(crate::flat_normals(&[[1.0, 2.0, 3.0]], &[], &l).unwrap().positions.is_empty());
        let mut m = Mesh::default();
        m.try_flat_normals(&l).unwrap();
        m.try_compute_normals().unwrap();
        assert_eq!(m, Mesh::default());
    }

    #[test]
    fn normal_builders_reject_bad_indices_and_non_finite_positions() {
        let l = Limits::default();
        let good = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let nan = [[0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let infinite = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, f32::INFINITY, 0.0]];
        let cases: [(&[[f32; 3]], &[u32]); 5] =
            [(&good, &[0, 1, 3]), (&good, &[0, 1, 2, 0]), (&good, &[0, 1, 2, 2, 1]), (&nan, &[0, 1, 2]), (&infinite, &[0, 1, 2])];
        for (positions, indices) in cases {
            assert!(matches!(crate::smooth_normals(positions, indices, &l), Err(MeshOpsError::Invalid(_))), "{positions:?} {indices:?}");
            assert!(matches!(crate::flat_normals(positions, indices, &l), Err(MeshOpsError::Invalid(_))), "{positions:?} {indices:?}");
            let mut m = Mesh {
                positions: positions.iter().map(|p| Vec3::from_array(*p)).collect(),
                normals: vec![Vec3::X; 3],
                indices: indices.to_vec(),
                ..Mesh::default()
            };
            // Debug output compares NaN positions too.
            let before = format!("{m:?}");
            assert!(matches!(m.try_compute_normals(), Err(MeshOpsError::Invalid(_))), "{positions:?} {indices:?}");
            assert!(matches!(m.try_flat_normals(&l), Err(MeshOpsError::Invalid(_))), "{positions:?} {indices:?}");
            assert_eq!(format!("{m:?}"), before);
        }
        // `compute_normals` skips a triangle with an index out of range.
        let mut m = Mesh { positions: good.iter().map(|p| Vec3::from_array(*p)).collect(), indices: vec![0, 1, 2, 0, 1, 3], ..Mesh::default() };
        m.compute_normals();
        assert_eq!(m.normals, vec![Vec3::Z; 3]);
    }

    #[test]
    fn flat_normals_check_the_output_against_the_limits() {
        // Two triangles over four vertices make six output vertices.
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        let indices = [0, 1, 2, 0, 2, 3];
        let five = Limits { max_vertices: 5, ..Limits::default() };
        let over = Err(MeshOpsError::TooLarge { what: "vertex count", got: 6, limit: 5 });
        assert_eq!(crate::flat_normals(&positions, &indices, &five), over);
        let mut m = quad();
        let before = m.clone();
        assert_eq!(m.try_flat_normals(&five), over.map(|_: crate::FlatNormals| ()));
        assert_eq!(m, before);
        let one = Limits { max_triangles: 1, ..Limits::default() };
        assert_eq!(m.try_flat_normals(&one), Err(MeshOpsError::TooLarge { what: "triangle count", got: 2, limit: 1 }));
        assert_eq!(m, before);
        assert!(crate::flat_normals(&positions, &indices, &Limits { max_vertices: 6, ..Limits::default() }).is_ok());
    }

    #[test]
    fn flat_normals_carry_vertex_data_and_compute_tangents_again() {
        // The quad's two triangles in two materials, its diagonal hidden, and tangents that no
        // longer match its normals.
        let mut m = quad();
        m.materials = vec!["a".into(), "b".into()];
        m.submeshes = vec![
            SubMesh { name: "first".into(), material: 0, start: 0, count: 3 },
            SubMesh { name: "second".into(), material: 1, start: 3, count: 3 },
        ];
        m.diagonals = vec![0b100, 0b001];
        m.colors = (0..4).map(|i| Vec4::new(i as f32 / 4.0, 0.5, 0.25, 1.0)).collect();
        m.tangents = vec![Vec4::new(0.0, 1.0, 0.0, 1.0); 4];
        let before = m.clone();
        m.try_flat_normals(&Limits::default()).unwrap();
        m.validate().unwrap();
        assert_eq!(m.indices, (0..6).collect::<Vec<u32>>());
        for (k, s) in [0, 1, 2, 0, 2, 3].into_iter().enumerate() {
            assert_eq!((m.positions[k], m.uvs[k], m.colors[k], m.normals[k]), (before.positions[s], before.uvs[s], before.colors[s], Vec3::Z));
            assert!((m.tangents[k] - quad().tangents[s]).length() < 1e-4, "{:?}", m.tangents[k]);
        }
        assert_eq!((&m.submeshes, &m.materials, &m.diagonals), (&before.submeshes, &before.materials, &before.diagonals));
        // A mesh without tangents, UVs or colors gets none.
        let mut bare = Mesh { positions: before.positions.clone(), indices: before.indices.clone(), ..Mesh::default() };
        bare.try_flat_normals(&Limits::default()).unwrap();
        assert_eq!((bare.normals.len(), bare.uvs.len(), bare.colors.len(), bare.tangents.len()), (6, 0, 0, 0));
        // A mesh with tangents and no UVs keeps tangents and gets no UVs.
        let mut no_uvs = Mesh { uvs: Vec::new(), ..before };
        no_uvs.try_flat_normals(&Limits::default()).unwrap();
        assert_eq!((no_uvs.uvs.len(), no_uvs.tangents.len()), (0, 6));
    }

    #[test]
    fn flat_normals_keep_polygon_diagonals_hidden_in_wireframes() {
        let l = Limits::default();
        let mut m = quad();
        m.diagonals = vec![0b100, 0b001];
        assert_eq!(m.wire_edges(&l).unwrap()[0].len(), 4);
        m.try_flat_normals(&l).unwrap();
        // Vertices 3 and 4 copy the diagonal's corners 0 and 2; the four sides are drawn once each.
        assert_eq!(m.wire_edges(&l).unwrap(), vec![vec![(0, 1), (1, 2), (4, 5), (3, 5)]]);
        // A diagonal whose copies have other UVs on one side is a seam and is drawn on both sides.
        let mut seam = m.clone();
        seam.uvs[3] = Vec2::new(0.9, 0.9);
        assert_eq!(seam.wire_edges(&l).unwrap(), vec![vec![(0, 1), (1, 2), (0, 2), (3, 4), (4, 5), (3, 5)]]);
        // A drawn edge of another triangle is no twin: only the first triangle hides the edge.
        let mut lone = m.clone();
        lone.diagonals = vec![0b100, 0];
        assert_eq!(lone.wire_edges(&l).unwrap()[0].len(), 6);
    }

    #[test]
    fn a_normal_shared_across_a_seam_comes_from_the_welded_positions() {
        // Vertices 0 and 1 share a position; only vertex 1 is on the triangle, which faces +Z.
        let l = Limits::default();
        let positions = [[0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let indices = [1, 2, 3];
        let ids = crate::weld(&positions, &l).unwrap();
        assert_eq!(ids, vec![0, 0, 1, 2]);
        let mut welded = Vec::new();
        for (v, &id) in ids.iter().enumerate() {
            if id as usize == welded.len() {
                welded.push(positions[v]);
            }
        }
        let welded_indices = indices.map(|i| ids[i as usize]);
        let normals = crate::smooth_normals(&welded, &welded_indices, &l).unwrap();
        let shared = ids.iter().map(|&id| normals[id as usize]).collect::<Vec<_>>();
        assert_eq!(shared, vec![[0.0, 0.0, 1.0]; 4]);
        // The original positions with the ids as indices read the wrong corners.
        assert_eq!(crate::smooth_normals(&positions, &welded_indices, &l).unwrap()[0], [0.0, 1.0, 0.0]);
    }

    #[test]
    fn normals_keep_a_short_side_next_to_far_corners() {
        // The edges from the first corner both round to (-2^80, -2^80, 0) in f64.
        let far = 2.0f32.powi(80);
        let positions = [[far, far, 0.0], [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        for indices in [[0, 1, 2], [1, 2, 0], [2, 0, 1]] {
            assert_eq!(flat(&positions, &indices).normals, vec![[0.0, 0.0, -1.0]; 3], "{indices:?}");
            assert_eq!(smooth(&positions, &indices), vec![-Vec3::Z; 3], "{indices:?}");
        }
    }

    #[test]
    fn flat_normals_reject_short_or_non_finite_vertex_data() {
        let changes: [fn(&mut Mesh); 4] =
            [|m| m.uvs.truncate(3), |m| m.colors = vec![Vec4::ONE; 2], |m| m.tangents.truncate(3), |m| m.uvs[0].x = f32::NAN];
        for (k, change) in changes.into_iter().enumerate() {
            let mut m = quad();
            change(&mut m);
            let before = format!("{m:?}");
            assert!(matches!(m.try_flat_normals(&Limits::default()), Err(MeshOpsError::Invalid(_))), "change {k}");
            assert_eq!(format!("{m:?}"), before, "change {k}");
        }
    }

    /// TextureCraft `geom`'s `Mesh::compute_normals`, written out for comparison: edge cross
    /// products summed per vertex index in `f32`, +Y where a sum has no direction.
    fn texturecraft_smooth(p: &[Vec3], indices: &[u32]) -> Vec<Vec3> {
        let mut sums = vec![Vec3::ZERO; p.len()];
        for t in indices.as_chunks::<3>().0 {
            let face = f32_cross(p, t);
            for v in t {
                sums[*v as usize] += face;
            }
        }
        sums.into_iter().map(|s| s.try_normalize().unwrap_or(Vec3::Y)).collect()
    }

    /// The cross product of the edges of triangle `t`, in `f32`.
    fn f32_cross(p: &[Vec3], t: &[u32; 3]) -> Vec3 {
        let [a, b, c] = t.map(|i| p[i as usize]);
        (b - a).cross(c - a)
    }

    /// TextureCraft's mesh import, written out for comparison: the same sums over welded
    /// vertices, so the copies of a vertex on a UV seam share one normal.
    fn texturecraft_welded(p: &[Vec3], indices: &[u32]) -> Vec<Vec3> {
        let weld = crate::unwrap::weld_ids(p).unwrap();
        let mut sums = vec![Vec3::ZERO; p.len()];
        for t in indices.as_chunks::<3>().0 {
            let face = f32_cross(p, t);
            for v in t {
                sums[weld[*v as usize] as usize] += face;
            }
        }
        weld.iter().map(|w| sums[*w as usize].try_normalize().unwrap_or(Vec3::Y)).collect()
    }

    /// EffectCraft `model`'s unit length: only for a length above 1e-20 that is finite.
    fn effectcraft_unit(v: Vec3) -> Option<Vec3> {
        let length = v.dot(v).sqrt();
        (length > 1e-20 && length.is_finite()).then(|| v / length)
    }

    /// EffectCraft `model`'s `Primitive::compute_normals`, written out for comparison: `f32` sums
    /// per vertex index, +Z where a sum has no direction.
    fn effectcraft_smooth(p: &[Vec3], indices: &[u32]) -> Vec<Vec3> {
        let mut sums = vec![Vec3::ZERO; p.len()];
        for t in indices.as_chunks::<3>().0 {
            let face = f32_cross(p, t);
            for v in t {
                sums[*v as usize] += face;
            }
        }
        sums.into_iter().map(|s| effectcraft_unit(s).unwrap_or(Vec3::Z)).collect()
    }

    /// EffectCraft `model`'s `Primitive::flat_normals`, written out for comparison: positions,
    /// normals and source vertices of the corners, +Z for a face without direction.
    fn effectcraft_flat(p: &[Vec3], indices: &[u32]) -> (Vec<Vec3>, Vec<Vec3>, Vec<u32>) {
        let (mut positions, mut normals, mut source) = (Vec::new(), Vec::new(), Vec::new());
        for t in indices.as_chunks::<3>().0 {
            let normal = effectcraft_unit(f32_cross(p, t)).unwrap_or(Vec3::Z);
            for v in t {
                positions.push(p[*v as usize]);
                normals.push(normal);
                source.push(*v);
            }
        }
        (positions, normals, source)
    }

    /// The vertices whose normals in `a` and `b` are more than about 0.1° apart.
    fn apart(a: &[Vec3], b: &[Vec3]) -> Vec<usize> {
        assert_eq!(a.len(), b.len());
        (0..a.len()).filter(|&v| a[v].dot(b[v]) < 1.0 - 2e-6).collect()
    }

    /// A mesh for the comparison with the app builders, and where its normals are expected to
    /// differ from theirs.
    struct Case {
        name: &'static str,
        positions: Vec<[f32; 3]>,
        indices: Vec<u32>,
        /// Vertices whose sum has no direction: +Y here and in TextureCraft, +Z in EffectCraft.
        no_direction: Vec<usize>,
        /// Vertices on a UV seam, which TextureCraft's import welds.
        seam: Vec<usize>,
        /// Triangles whose `f32` cross product overflows or underflows, which the apps give a
        /// fallback direction and this crate, working in `f64`, its real normal.
        extreme: Vec<usize>,
    }

    fn comparison_cases() -> Vec<Case> {
        let (cube_positions, cube_indices) = cube_corners();
        let (sphere_positions, sphere_indices, _) = uv_sphere(16, 8, false);
        let (seam_positions, seam_indices, seam) = uv_sphere(16, 8, true);
        let none = Vec::new;
        vec![
            Case { name: "cube", positions: cube_positions, indices: cube_indices, no_direction: none(), seam: none(), extreme: none() },
            Case { name: "sphere", positions: sphere_positions, indices: sphere_indices, no_direction: none(), seam: none(), extreme: none() },
            Case { name: "sphere with a seam", positions: seam_positions, indices: seam_indices, no_direction: none(), seam, extreme: none() },
            Case {
                // A square, a triangle along its edge out to vertex 4, a triangle with a repeated
                // corner, and vertex 5, which no triangle uses.
                name: "zero-area triangles",
                positions: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 1.0], [0.0, 0.0, 1.0], [0.0, 2.0, 0.0], [5.0, 5.0, 5.0]],
                indices: vec![0, 1, 2, 0, 2, 3, 0, 1, 4, 2, 2, 3],
                no_direction: vec![4, 5],
                seam: none(),
                extreme: none(),
            },
            Case {
                // Three triangles on the edge from vertex 0 to vertex 1.
                name: "non-manifold edge",
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.5, 1.0, 0.0], [0.5, -0.5, 0.8], [0.5, -0.5, -0.8]],
                indices: vec![0, 1, 2, 1, 0, 3, 0, 1, 4],
                no_direction: none(),
                seam: none(),
                extreme: none(),
            },
            Case {
                // One triangle listed with both windings.
                name: "opposite windings",
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                indices: vec![0, 1, 2, 0, 2, 1],
                no_direction: vec![0, 1, 2],
                seam: none(),
                extreme: none(),
            },
            Case {
                // Triangles facing +X with sides of 1e-15 and 1e20.
                name: "tiny and huge triangles",
                positions: vec![[0.0, 0.0, 0.0], [0.0, 1e-15, 0.0], [0.0, 0.0, 1e-15], [1.0, 0.0, 0.0], [1.0, 1e20, 0.0], [1.0, 0.0, 1e20]],
                indices: vec![0, 1, 2, 3, 4, 5],
                no_direction: none(),
                seam: none(),
                extreme: vec![0, 1],
            },
        ]
    }

    #[test]
    fn normal_builders_differ_from_texturecraft_and_effectcraft_only_where_expected() {
        let l = Limits::default();
        for case in comparison_cases() {
            let p: Vec<Vec3> = case.positions.iter().map(|p| Vec3::from_array(*p)).collect();
            let extreme_vertices: Vec<usize> = case.extreme.iter().flat_map(|t| case.indices[t * 3..t * 3 + 3].iter().map(|v| *v as usize)).collect();
            let sorted = |mut v: Vec<usize>| {
                v.sort_unstable();
                v.dedup();
                v
            };
            let ours = smooth(&case.positions, &case.indices);
            assert!(ours.iter().all(|n| (n.length() - 1.0).abs() < 1e-6), "{}: {ours:?}", case.name);
            assert_eq!(apart(&ours, &texturecraft_smooth(&p, &case.indices)), sorted(extreme_vertices.clone()), "{}", case.name);
            assert_eq!(
                apart(&ours, &effectcraft_smooth(&p, &case.indices)),
                sorted([case.no_direction.clone(), extreme_vertices.clone()].concat()),
                "{}",
                case.name
            );
            assert_eq!(
                apart(&ours, &texturecraft_welded(&p, &case.indices)),
                sorted([case.seam.clone(), extreme_vertices.clone()].concat()),
                "{}",
                case.name
            );

            // Welding first, then copying each id's normal back, shares the normal across a seam.
            let ids = crate::weld(&case.positions, &l).unwrap();
            let mut first = Vec::new();
            for (v, id) in ids.iter().enumerate() {
                if *id as usize == first.len() {
                    first.push(case.positions[v]);
                }
            }
            let welded_indices: Vec<u32> = case.indices.iter().map(|v| ids[*v as usize]).collect();
            let by_id = smooth(&first, &welded_indices);
            let scattered: Vec<Vec3> = ids.iter().map(|id| by_id[*id as usize]).collect();
            assert_eq!(apart(&scattered, &texturecraft_welded(&p, &case.indices)), sorted(extreme_vertices.clone()), "{}", case.name);

            let f = flat(&case.positions, &case.indices);
            let (positions, normals, source) = effectcraft_flat(&p, &case.indices);
            assert_eq!(f.positions.iter().map(|p| Vec3::from_array(*p)).collect::<Vec<_>>(), positions, "{}", case.name);
            assert_eq!(f.source, source, "{}", case.name);
            let extreme_corners: Vec<usize> = case.extreme.iter().flat_map(|t| t * 3..t * 3 + 3).collect();
            let normals_here: Vec<Vec3> = f.normals.iter().map(|n| Vec3::from_array(*n)).collect();
            assert!(normals_here.iter().all(|n| (n.length() - 1.0).abs() < 1e-6), "{}: {normals_here:?}", case.name);
            assert_eq!(apart(&normals_here, &normals), extreme_corners, "{}", case.name);
        }
        // Working in `f64`, the tiny and huge triangles keep their real normal.
        let case = comparison_cases().pop().unwrap();
        assert_eq!(smooth(&case.positions, &case.indices), vec![Vec3::X; 6]);
        assert_eq!(flat(&case.positions, &case.indices).normals, vec![[1.0, 0.0, 0.0]; 6]);
    }

    #[test]
    fn bounds_reject_non_finite_positions() {
        let mut m = quad();
        m.positions[1] = Vec3::new(f32::NAN, 5.0, 0.0);
        m.positions[2] = Vec3::new(9.0, f32::INFINITY, 0.0);
        assert_eq!(m.bounds(), (Vec3::ZERO, Vec3::new(0.0, 1.0, 0.0)), "only the finite corners count");
        assert!(crate::bounds(&[[0.0, 0.0, 0.0], [f32::NAN, 1.0, 1.0]]).is_err());
        assert!(crate::bounds(&[[0.0, 0.0, 0.0], [1.0, f32::INFINITY, 1.0]]).is_err());
        assert_eq!(crate::bounds(&[[1.0, -2.0, 3.0], [-1.0, 2.0, 0.0]]).unwrap(), Some(([-1.0, -2.0, 0.0], [1.0, 2.0, 3.0])));
        assert_eq!(crate::bounds(&[]).unwrap(), None);
    }

    #[test]
    fn validate_rejects_unaligned_and_overflowing_submeshes() {
        for (start, count) in [(1, 3), (0, 4), (u32::MAX - 2, 6), (u32::MAX, u32::MAX), (3, 6)] {
            let mut m = quad();
            m.submeshes[0].start = start;
            m.submeshes[0].count = count;
            assert!(m.validate().is_err(), "start {start}, count {count}");
        }
        let mut m = quad();
        m.normals[0] = Vec3::NAN;
        assert!(m.validate().is_err(), "non-finite normal");
        let mut m = quad();
        m.uvs[0] = Vec2::new(0.0, f32::INFINITY);
        assert!(m.validate().is_err(), "non-finite UV");
    }

    #[test]
    fn append_keeps_attributes_aligned() {
        // A mesh without tangents gets them; one without normals or UVs gets computed normals
        // and zero UVs.
        let mut bare = quad();
        bare.tangents.clear();
        let mut a = quad();
        a.append(&bare);
        a.validate().unwrap();
        assert_eq!((a.positions.len(), a.tangents.len()), (8, 8));
        let mut bare = quad();
        bare.normals.clear();
        bare.uvs.clear();
        bare.tangents.clear();
        let mut b = quad();
        b.append(&bare);
        b.validate().unwrap();
        assert_eq!(b.uvs[4..], [Vec2::ZERO; 4]);
        assert!((b.normals[5] - Vec3::Z).length() < 1e-5);
        // Neither side has tangents: the result has none either.
        let mut c = quad();
        c.tangents.clear();
        c.append(&bare);
        assert_eq!((c.positions.len(), c.normals.len(), c.uvs.len(), c.tangents.len()), (8, 8, 8, 0));
        // An empty mesh has no attributes to pass on: appending it to a mesh without tangents
        // leaves the mesh as it was, and the other way round the result has no tangents either.
        let mut d = quad();
        d.tangents.clear();
        let before = d.clone();
        d.append(&Mesh::default());
        assert_eq!(d, before);
        let mut e = Mesh::default();
        e.append(&before);
        assert_eq!((e.positions.len(), e.normals.len(), e.uvs.len(), e.tangents.len()), (4, 4, 4, 0));
        // An index past the other mesh's vertices would point into this one after rebasing.
        let mut broken = quad();
        broken.indices[0] = 4;
        assert!(quad().try_append(&broken).is_err());
        // A trailing index, and a submesh that does not end on a triangle, leave this mesh as it
        // was.
        let mut trailing = quad();
        trailing.indices.push(0);
        let mut m = quad();
        assert!(matches!(m.try_append(&trailing), Err(MeshOpsError::Invalid(_))));
        assert_eq!(m, quad());
        let mut ragged = quad();
        if let Some(s) = ragged.submeshes.first_mut() {
            s.count = 4;
        } else {
            ragged.submeshes.push(SubMesh { name: "a".into(), material: 0, start: 0, count: 4 });
        }
        assert!(matches!(m.try_append(&ragged), Err(MeshOpsError::Invalid(_))));
        assert_eq!(m, quad());
    }

    #[test]
    fn append_rejects_a_submesh_whose_material_is_not_listed() {
        // Material 2 of a mesh with two materials, and material 1 of a mesh without a list.
        for (materials, material) in [(vec!["a".to_string(), "b".to_string()], 2), (Vec::new(), 1)] {
            let mut other = quad();
            other.materials = materials;
            other.submeshes = vec![SubMesh { name: "s".into(), material, start: 0, count: 6 }];
            assert!(other.validate().is_err());
            let mut m = quad();
            assert!(matches!(m.try_append(&other), Err(MeshOpsError::Invalid(_))));
            assert_eq!(m, quad());
        }
    }

    #[test]
    fn append_fills_in_this_mesh_when_its_uvs_are_mirrored() {
        // UVs mirrored across the diagonal: this mesh's computed tangents keep its vertices, and
        // they keep their colors.
        let mut a = quad();
        a.normals.clear();
        a.tangents.clear();
        a.uvs[3] = Vec2::new(1.0, 1.0);
        a.colors = vec![Vec4::new(1.0, 0.0, 0.0, 1.0); 4];
        a.diagonals = vec![0b100, 0];
        let other = quad();
        a.try_append(&other).unwrap();
        a.validate().unwrap();
        let n = a.positions.len();
        assert_eq!(n, 8, "{n} vertices");
        assert_eq!((a.normals.len(), a.uvs.len(), a.tangents.len(), a.colors.len()), (n, n, n, n));
        assert!(a.colors[..n - 4].iter().all(|&c| c == Vec4::new(1.0, 0.0, 0.0, 1.0)), "{:?}", a.colors);
        assert_eq!(a.colors[n - 4..], [Vec4::ONE; 4]);
        assert_eq!(a.diagonals, vec![0b100, 0, 0, 0]);
        let base = (n - 4) as u32;
        assert_eq!(a.indices[6..], other.indices.iter().map(|i| i + base).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn append_keeps_unnamed_materials_apart() {
        // A submesh may use material 0 of an empty material list.
        let mut unnamed = quad();
        unnamed.materials.clear();
        unnamed.validate().unwrap();
        let mut a = unnamed.clone();
        a.append(&quad());
        a.validate().unwrap();
        assert_eq!(a.materials, vec![String::new(), "Default".to_string()]);
        assert_eq!((a.submeshes[0].material, a.submeshes[1].material), (0, 1));
        let mut b = quad();
        b.append(&unnamed);
        b.validate().unwrap();
        assert_eq!(b.materials, vec!["Default".to_string(), String::new()]);
        assert_eq!((b.submeshes[0].material, b.submeshes[1].material), (0, 1));
    }

    /// A quad whose two triangles are submeshes named `c` and `d`, with materials `a` and `b`.
    fn named_quad(a: String, b: String, c: String, d: String) -> Mesh {
        let mut m = quad();
        m.materials = vec![a, b];
        m.submeshes = vec![SubMesh { name: c, material: 1, start: 0, count: 3 }, SubMesh { name: d, material: 0, start: 3, count: 3 }];
        m
    }

    #[test]
    fn append_copies_long_names_in_order() {
        let long = |c: char| c.to_string().repeat(4096);
        let other = named_quad(long('a'), long('b'), long('c'), long('d'));
        let mut m = quad();
        m.materials.clear();
        m.try_append(&other).unwrap();
        m.validate().unwrap();
        assert_eq!(m.materials, vec![String::new(), long('a'), long('b')]);
        let submeshes = m.submeshes.iter().map(|s| (s.name.clone(), s.material, s.start, s.count)).collect::<Vec<_>>();
        assert_eq!(submeshes[1..], [(long('c'), 2, 6, 3), (long('d'), 1, 9, 3)]);
    }

    #[test]
    fn append_leaves_the_mesh_unchanged_when_a_name_copy_fails() {
        let other = named_quad("a".into(), "b".into(), "c".into(), "d".into());
        let mut m = quad();
        let before = m.clone();
        // The two submesh names are copied first, then the two material names.
        for (copies, what) in [(0, "submeshes"), (1, "submeshes"), (2, "materials"), (3, "materials")] {
            fail_name_copy_after(Some(copies));
            assert_eq!(m.try_append(&other), Err(MeshOpsError::OutOfMemory(what)), "after {copies} copies");
            assert_eq!(m, before, "after {copies} copies");
        }
        fail_name_copy_after(None);
        m.try_append(&other).unwrap();
        assert_eq!(m.materials, ["Default", "a", "b"]);
    }

    #[test]
    fn subdivision_reports_a_failed_name_copy() {
        let m = named_quad("a".into(), "b".into(), "c".into(), "d".into());
        // Both submesh names are copied before the material names.
        for (copies, what) in [(0, "submeshes"), (1, "submeshes"), (2, "materials"), (3, "materials")] {
            fail_name_copy_after(Some(copies));
            assert_eq!(m.try_subdivided(&Limits::default()), Err(MeshOpsError::OutOfMemory(what)), "after {copies} copies");
        }
        fail_name_copy_after(None);
        let s = m.try_subdivided(&Limits::default()).unwrap();
        assert_eq!((s.materials, s.submeshes.iter().map(|s| s.name.as_str()).collect::<Vec<_>>()), (m.materials, vec!["c", "d"]));
    }

    #[test]
    fn subdivision_preserves_large_finite_midpoints() {
        let mut m = quad();
        m.positions = vec![Vec3::new(3e38, 0.0, 0.0), Vec3::new(3e38, 3e38, 0.0), Vec3::new(-3e38, 3e38, 0.0), Vec3::new(-3e38, -3e38, 0.0)];
        m.uvs = vec![Vec2::new(3e38, 0.0), Vec2::new(3e38, 3e38), Vec2::ZERO, Vec2::ZERO];
        let s = m.try_subdivided(&Limits::default()).unwrap();
        assert!(s.positions.iter().all(|p| p.is_finite()), "{:?}", s.positions);
        assert!(s.uvs.iter().all(|p| p.is_finite()), "{:?}", s.uvs);
        assert!(s.positions.contains(&Vec3::new(3e38, 1.5e38, 0.0)));
    }

    #[test]
    fn subdivision_keeps_midpoint_normals_and_tangents_of_long_vectors() {
        let mut m = quad();
        // Edge 0-1: the sum's squared length overflows; edge 2-3: the sum itself overflows.
        m.normals = vec![Vec3::new(1e20, 0.0, 0.0), Vec3::new(1e20, 0.0, 0.0), Vec3::new(3e38, 0.0, 0.0), Vec3::new(3e38, 0.0, 0.0)];
        m.tangents = vec![Vec4::new(1e20, 0.0, 0.0, 1.0); 4];
        let s = m.try_subdivided(&Limits::default()).unwrap();
        assert_eq!(s.positions.len(), 9);
        for n in &s.normals[4..] {
            assert!((*n - Vec3::X).length() < 1e-6, "{:?}", s.normals);
        }
        for t in &s.tangents[4..] {
            assert!((*t - Vec4::new(1.0, 0.0, 0.0, 1.0)).length() < 1e-6, "{:?}", s.tangents);
        }
    }

    #[test]
    fn subdivision_keeps_the_input_vertices_and_materials() {
        let mut m = quad();
        m.colors = vec![Vec4::X, Vec4::Y, Vec4::Z, Vec4::W];
        let s = m.try_subdivided(&Limits::default()).unwrap();
        let n = m.positions.len();
        assert_eq!(s.positions[..n], m.positions[..]);
        assert_eq!(s.normals[..n], m.normals[..]);
        assert_eq!(s.tangents[..n], m.tangents[..]);
        assert_eq!(s.uvs[..n], m.uvs[..]);
        assert_eq!(s.colors[..n], m.colors[..]);
        assert_eq!(s.colors.len(), s.positions.len());
        assert_eq!(s.materials, m.materials);
        assert_eq!(s.submeshes.iter().map(|s| (&s.name, s.material)).collect::<Vec<_>>(), vec![(&m.submeshes[0].name, 0)]);
        // An input with no diagonals gives a result with none.
        assert!(m.diagonals.is_empty() && s.diagonals.is_empty());
    }

    #[test]
    fn subdivision_checks_submeshes_and_diagonals() {
        // Two materials, one triangle each: each keeps its own four children.
        let mut m = quad();
        m.materials = vec!["a".into(), "b".into()];
        m.submeshes =
            vec![SubMesh { name: "a".into(), material: 0, start: 0, count: 3 }, SubMesh { name: "b".into(), material: 1, start: 3, count: 3 }];
        m.diagonals = vec![0b100, 0b001];
        let s = m.try_subdivided(&Limits::default()).unwrap();
        s.validate().unwrap();
        assert_eq!(s.triangles_of(0).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        assert_eq!(s.triangles_of(1).collect::<Vec<_>>(), vec![4, 5, 6, 7]);
        assert_eq!(s.diagonals.len(), s.triangle_count());
        // The diagonal (0, 2) splits at vertex 6; both halves stay hidden. A subdivided quad has
        // 16 edges.
        let whole =
            Mesh { materials: vec!["a".into()], submeshes: vec![SubMesh { name: "a".into(), material: 0, start: 0, count: 24 }], ..s.clone() };
        let edges = &whole.wire_edges(&Limits::default()).unwrap()[0];
        assert!(!edges.contains(&(0, 6)) && !edges.contains(&(2, 6)), "{edges:?}");
        assert_eq!(edges.len(), 16 - 2, "{edges:?}");

        // A submesh that splits a triangle, ends past the indices or overflows is an error.
        for (start, count) in [(1, 3), (0, 9), (u32::MAX - 2, 6)] {
            let mut bad = quad();
            bad.submeshes[0].start = start;
            bad.submeshes[0].count = count;
            assert!(bad.try_subdivided(&Limits::default()).is_err(), "start {start}, count {count}");
            assert_eq!(bad.subdivided(), bad, "the infallible form leaves the mesh unchanged");
        }
        let mut bad = quad();
        bad.indices[1] = 9;
        assert!(bad.try_subdivided(&Limits::default()).is_err());
        // A submesh naming a material the mesh lacks fails, as it fails validate.
        let mut bad = quad();
        bad.submeshes[0].material = bad.materials.len().max(1);
        assert!(bad.validate().is_err());
        assert!(matches!(bad.try_subdivided(&Limits::default()), Err(MeshOpsError::Invalid(_))));
        assert_eq!(bad.subdivided(), bad);
        let small = Limits { max_triangles: 7, ..Limits::default() };
        assert!(quad().try_subdivided(&small).is_err());
        // The quad's two triangles share one of their six midpoints: 9 vertices, not 10.
        let exact = Limits { max_vertices: 9, ..Limits::default() };
        assert_eq!(quad().try_subdivided(&exact).unwrap().positions.len(), 9);
        let under = Limits { max_vertices: 8, ..Limits::default() };
        assert!(matches!(quad().try_subdivided(&under), Err(MeshOpsError::TooLarge { .. })));
    }

    #[test]
    fn tri_rejects_overflowing_triangle_index() {
        let m = quad();
        assert_eq!(m.tri(usize::MAX), None);
        assert_eq!(m.tri(usize::MAX / 3 + 1), None);
        assert_eq!(m.material_of(usize::MAX), None);
    }

    #[test]
    fn normalize_large_finite_meshes() {
        let mut m = quad();
        m.positions = vec![Vec3::new(-3e38, -3e38, 0.0), Vec3::new(3e38, -3e38, 0.0), Vec3::new(3e38, 3e38, 0.0), Vec3::new(-3e38, 3e38, 0.0)];
        assert!(m.radius().is_finite());
        m.normalize_to(2.0);
        assert!(m.positions.iter().all(|p| p.is_finite()), "{:?}", m.positions);
        assert!((m.radius() - 2.0).abs() < 1e-4, "{}", m.radius());
        assert!((m.positions[2] - Vec3::new(2.0, 2.0, 0.0).normalize() * 2.0).length() < 1e-4, "{:?}", m.positions);
        let before = m.clone();
        m.normalize_to(f32::NAN);
        m.normalize_to(-1.0);
        assert_eq!(m, before);
        // One vertex far from the origin moves to the center.
        let mut point = Mesh { positions: vec![Vec3::splat(3e38)], ..Mesh::default() };
        point.normalize_to(2.0);
        assert_eq!(point.positions, vec![Vec3::ZERO]);
    }

    #[test]
    fn normalize_handles_the_largest_radii_and_the_smallest_meshes() {
        // The unit quad has a radius of about 0.707, so f32::MAX divided by it passes f32::MAX;
        // its corners still fit.
        let mut unit = quad();
        unit.normalize_to(f32::MAX);
        let corner = unit.positions[2] / f32::MAX;
        assert!((corner - Vec3::new(1.0, 1.0, 0.0).normalize()).length() < 1e-4, "{:?}", unit.positions);
        unit.normalize_to(1e30);
        assert!(unit.positions.iter().all(|p| p.is_finite()), "{:?}", unit.positions);
        assert!((unit.radius() / 1e30 - 1.0).abs() < 1e-4, "{}", unit.radius());
        // A mesh smaller than the floor of `radius` reaches the requested radius too.
        for size in [1e-5f32, 1e-30] {
            let mut small = crate::primitives::plane(1.0, 2);
            for p in &mut small.positions {
                *p *= size;
            }
            small.normalize_to(1.0);
            assert!((small.radius() - 1.0).abs() < 1e-4, "{size}: {}", small.radius());
        }
        // A plane spanning ±0.001 is above the floor, and 1e38 divided by its radius passes
        // f32::MAX; its corners still fit.
        let mut tiny = crate::primitives::plane(0.002, 2);
        tiny.normalize_to(1e38);
        assert!(tiny.positions.iter().all(|p| p.is_finite()), "{:?}", tiny.positions);
        assert!((tiny.radius() / 1e38 - 1.0).abs() < 1e-4, "{}", tiny.radius());
        // A mesh already near f32::MAX reaches the largest radius: its corners fit.
        let mut wide = quad();
        wide.positions = vec![Vec3::new(-3e38, -3e38, 0.0), Vec3::new(3e38, -3e38, 0.0), Vec3::new(3e38, 3e38, 0.0), Vec3::new(-3e38, 3e38, 0.0)];
        wide.normalize_to(f32::MAX);
        let corner = wide.positions[2] / f32::MAX;
        assert!((corner - Vec3::new(1.0, 1.0, 0.0).normalize()).length() < 1e-4, "{:?}", wide.positions);
    }

    #[test]
    fn tangents_skip_mikktspace_when_dividing_makes_every_triangle_degenerate() {
        // Two different x coordinates near f32::MAX with the same quotient by the largest one.
        let largest = 3.1e38f32;
        let mut a = 1.6e38f32;
        let mut b = f32::from_bits(a.to_bits() + 1);
        for _ in 0..1000 {
            if a / largest == b / largest {
                break;
            }
            a = b;
            b = f32::from_bits(a.to_bits() + 1);
        }
        assert!(a != b && a / largest == b / largest, "{a} {b}");
        let positions = [[a, 0.0, 0.0], [b, 0.0, 0.0], [0.0, largest, 0.0]];
        let uvs = [[0.0, 1.0], [1.0, 1.0], [0.0, 0.0]];
        let t = crate::tangents(&positions, &[[0.0, 0.0, 1.0]; 3], &uvs, &[0, 1, 2], &Limits::default()).unwrap();
        assert_eq!(t.len(), 3);
        assert!(t.iter().flatten().all(|v| v.is_finite()), "{t:?}");
    }

    #[test]
    fn tangents_stay_perpendicular_to_very_long_normals() {
        let direction = Vec3::new(1.0, 0.0, 3.0).normalize();
        let expected = (Vec3::X - direction * direction.x).normalize().extend(1.0);
        // Normals near f32::MAX on a unit quad, and normals about 1e9 long on the largest quad
        // and UVs that are not divided: MikkTSpace multiplies the normal twice into their product.
        for (length, size) in [(1e38f32, 1.0f32), (3e8, 1e6)] {
            let positions = [[0.0, 0.0, 0.0], [size, 0.0, 0.0], [size, size, 0.0], [0.0, size, 0.0]];
            let uvs = [[0.0, size], [size, size], [size, 0.0], [0.0, 0.0]];
            let normal = [length, 0.0, 3.0 * length];
            let t = crate::tangents(&positions, &[normal; 4], &uvs, &[0, 1, 2, 0, 2, 3], &Limits::default()).unwrap();
            for t in &t {
                assert!((Vec4::from_array(*t) - expected).length() < 1e-3, "{length} {size}: {t:?}");
            }
        }
    }

    #[test]
    fn a_small_triangle_far_from_the_origin_keeps_its_normal_and_tangent() {
        // Unit edges along y and z at x = 1e24: divided by 1e24, their cross product underflows.
        let positions = [[1e24, 0.0, 0.0], [1e24, 1.0, 0.0], [1e24, 0.0, 1.0]];
        let l = Limits::default();
        for n in crate::smooth_normals(&positions, &[0, 1, 2], &l).unwrap() {
            assert_eq!(n, [1.0, 0.0, 0.0]);
        }
        // u grows along +y and v along +z: the bitangent points up the image, along -z, and
        // cross(+x, +y) = +z, so w is -1.
        let uvs = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        for t in crate::tangents(&positions, &[[1.0, 0.0, 0.0]; 3], &uvs, &[0, 1, 2], &l).unwrap() {
            assert!((Vec4::from_array(t) - Vec4::new(0.0, 1.0, 0.0, -1.0)).length() < 1e-5, "{t:?}");
        }
    }

    #[test]
    fn fallback_tangents_keep_edges_that_vanish_when_divided() {
        // Edges of 1e-10 at x = 1e38: divided by 1e38 in f32 they underflow to zero, so the
        // triangle counts as degenerate and the fallback computes its tangent.
        let positions = [[1e38, 0.0, 0.0], [1e38, 1e-10, 0.0], [1e38, 0.0, 1e-10]];
        // u grows along +z and v along +y: the tangent is +z, the bitangent points along -y, and
        // cross(+x, +z) = -y, so w is +1.
        let uvs = [[0.0, 0.0], [0.0, 1.0], [1.0, 0.0]];
        for t in crate::tangents(&positions, &[[1.0, 0.0, 0.0]; 3], &uvs, &[0, 1, 2], &Limits::default()).unwrap() {
            assert!((Vec4::from_array(t) - Vec4::new(0.0, 0.0, 1.0, 1.0)).length() < 1e-5, "{t:?}");
        }
    }

    /// Positions, normals, UVs and indices.
    type Slices = ([[f32; 3]; 4], [[f32; 3]; 4], [[f32; 2]; 4], [u32; 6]);

    /// Two triangles on vertices 0 and 1 whose UVs run in opposite directions: v grows toward +Y
    /// on the first and toward -Y on the second. Bitangents point up the image (glTF 2.0), so the
    /// first triangle's tangent frame has w = -1 and the second's w = +1.
    fn opposite_handedness() -> Slices {
        let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.0, 1.0]];
        (positions, [[0.0, 0.0, 1.0]; 4], uvs, [0, 1, 2, 1, 0, 3])
    }

    #[test]
    fn tangents_split_vertices_shared_by_opposite_frames() {
        let (positions, normals, uvs, indices) = opposite_handedness();
        let mut m = Mesh::from_slices(&positions, Some(&normals), Some(&uvs), &indices, &Limits::default()).unwrap();
        m.compute_tangents_split();
        m.validate().unwrap();
        // Vertices 0 and 1 get a copy each for the second triangle.
        assert_eq!(m.positions.len(), 6);
        for (t, w) in [(0, -1.0), (1, 1.0)] {
            for (k, v) in m.tri(t).unwrap().into_iter().enumerate() {
                let tangent = m.tangents[v];
                assert!((tangent - Vec3::X.extend(w)).length() < 1e-5, "triangle {t}, vertex {v}: {tangent}");
                let original = indices[t * 3 + k] as usize;
                assert_eq!((m.positions[v], m.uvs[v]), (Vec3::from_array(positions[original]), Vec2::from_array(uvs[original])));
            }
        }
        // The slice form returns one tangent per input vertex, which cannot hold both frames.
        assert!(matches!(crate::tangents(&positions, &normals, &uvs, &indices, &Limits::default()), Err(MeshOpsError::Invalid(_))));
    }

    #[test]
    fn tangent_splits_stop_at_the_first_copy_they_may_not_make() {
        let (positions, normals, uvs, indices) = opposite_handedness();
        // The second triangle's first corner, vertex 1, is the first to need a copy.
        let e = crate::tangents(&positions, &normals, &uvs, &indices, &Limits::default()).unwrap_err();
        assert_eq!(e.to_string(), "invalid mesh: vertex 1 is shared by triangles with different tangent frames");
        let mesh = Mesh::from_slices(&positions, Some(&normals), Some(&uvs), &indices, &Limits::default()).unwrap();
        // Room for one of the two copies: the second is `TooLarge` and the mesh stays as it was.
        let mut m = mesh.clone();
        let r = m.try_compute_tangents_splitting(Split::UpTo(5));
        assert!(matches!(r, Err(MeshOpsError::TooLarge { what: "vertex count", got: 6, limit: 5 })), "{r:?}");
        assert_eq!(m, mesh);
        let mut m = mesh.clone();
        m.try_compute_tangents_splitting(Split::UpTo(6)).unwrap();
        assert_eq!(m.positions.len(), 6);
    }

    #[test]
    fn tangents_of_a_fan_around_one_vertex_do_not_exhaust_the_stack() {
        // Every triangle shares vertex 0 with the same normal and UV; MikkTSpace would visit
        // the fan recursively, one call per triangle.
        let n = 200_000u32;
        let mut positions = vec![[0.0f32, 0.0, 0.0]];
        for i in 0..=n {
            let a = i as f32 / n as f32 * 6.0;
            positions.push([a.cos(), a.sin(), 0.0]);
        }
        let indices: Vec<u32> = (0..n).flat_map(|i| [0, i + 1, i + 2]).collect();
        let normals = vec![[0.0, 0.0, 1.0]; positions.len()];
        // With v growing down the image along -y the bitangent points along +y and w is +1; with
        // v mirrored to grow along +y, w is -1.
        for (v_along_y, w) in [(-0.5f32, 1.0f32), (0.5, -1.0)] {
            let uvs: Vec<[f32; 2]> = positions.iter().map(|p| [p[0] * 0.5 + 0.5, 0.5 + p[1] * v_along_y]).collect();
            let t = crate::tangents(&positions, &normals, &uvs, &indices, &Limits::default()).unwrap();
            assert_eq!(t.len(), positions.len());
            for t in &t {
                assert!((Vec4::from_array(*t) - Vec4::new(1.0, 0.0, 0.0, w)).length() < 1e-2, "w {w}: {t:?}");
            }
        }
    }

    #[test]
    fn fallback_tangents_have_the_handedness_mikktspace_gives() {
        // Small fans go to MikkTSpace; past the valence limit the same frames come from the
        // fallback, mirrored UVs included.
        let fan = |n: u32, v_along_y: f32| {
            let mut positions = vec![[0.0f32, 0.0, 0.0]];
            for i in 0..=n {
                let a = i as f32 / n as f32 * 6.0;
                positions.push([a.cos(), a.sin(), 0.0]);
            }
            let uvs: Vec<[f32; 2]> = positions.iter().map(|p| [0.5 - p[1] * 0.5, 0.5 + p[0] * v_along_y]).collect();
            let indices: Vec<u32> = (0..n).flat_map(|i| [0, i + 1, i + 2]).collect();
            let normals = vec![[0.0, 0.0, 1.0]; positions.len()];
            crate::tangents(&positions, &normals, &uvs, &indices, &Limits::default()).unwrap()
        };
        for v_along_y in [0.5, -0.5] {
            let (mikk, fallback) = (fan(16, v_along_y), fan(MAX_MIKKTSPACE_VALENCE as u32 + 1, v_along_y));
            let w = mikk[0][3];
            assert!(mikk.iter().chain(&fallback).all(|t| t[3] == w), "{v_along_y}: {:?} {:?}", mikk[0], fallback[0]);
            assert!((Vec4::from_array(fallback[0]) - Vec4::from_array(mikk[0])).length() < 1e-2, "{:?} {:?}", fallback[0], mikk[0]);
        }
    }

    #[test]
    fn tangents_keep_uv_differences_far_below_one() {
        // V differs by 1e-8 between two corners: 1 - v rounds both to 1, and u grows along +y.
        let m = Mesh::from_parts(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            Some(vec![Vec3::Z; 3]),
            vec![Vec2::new(0.0, 0.0), Vec2::new(0.0, 1e-8), Vec2::new(1.0, 0.0)],
            vec![0, 1, 2],
            "m",
        )
        .unwrap();
        for t in &m.tangents {
            assert!((t.truncate() - Vec3::Y).length() < 1e-5, "{t}");
        }
    }

    #[test]
    fn coincident_copies_with_different_uvs_skip_mikktspace() {
        // MikkTSpace compares the corners at one position with each other: this many copies of
        // one triangle at the same place would cost it about 3 × 7,000² / 2 comparisons.
        let copies = 7_000u32;
        let positions = [Vec3::ZERO, Vec3::X, Vec3::Y].repeat(copies as usize);
        let uvs: Vec<Vec2> = (0..copies).flat_map(|i| [Vec2::ZERO, Vec2::X, Vec2::Y].map(|uv| uv + Vec2::splat(i as f32))).collect();
        let indices: Vec<u32> = (0..copies * 3).collect();
        let normals = vec![Vec3::Z; positions.len()];
        // The fallback gives the copies their own frames: +X, with v growing down the image.
        let mut m = Mesh { positions, normals, uvs, indices, ..Mesh::default() };
        m.try_compute_tangents().unwrap();
        assert!(m.tangents.iter().all(|t| (*t - Vec4::new(1.0, 0.0, 0.0, -1.0)).length() < 1e-5));
    }

    #[test]
    fn fallback_tangents_split_vertices_shared_by_opposite_frames() {
        // The first triangle of `opposite_handedness` repeated past the valence limit sends the
        // mesh to the fallback; the mirrored second triangle still needs its own frame.
        let (positions, normals, uvs, pair) = opposite_handedness();
        let mut indices: Vec<u32> = pair[..3].repeat(MAX_MIKKTSPACE_VALENCE + 1);
        indices.extend_from_slice(&pair[3..]);
        assert!(matches!(crate::tangents(&positions, &normals, &uvs, &indices, &Limits::default()), Err(MeshOpsError::Invalid(_))));
        let mut m = Mesh::from_slices(&positions, Some(&normals), Some(&uvs), &indices, &Limits::default()).unwrap();
        m.compute_tangents_split();
        m.validate().unwrap();
        let last = m.triangle_count() - 1;
        for (t, w) in [(0, -1.0), (last, 1.0)] {
            for v in m.tri(t).unwrap() {
                let tangent = m.tangents[v];
                assert!((tangent - Vec3::X.extend(w)).length() < 1e-5, "triangle {t}, vertex {v}: {tangent}");
            }
        }
    }

    #[test]
    fn fallback_tangents_give_a_triangle_without_uv_area_one_handedness() {
        // Past the valence limit: vertices 0 and 1 carry both frames, and vertex 4 only the
        // mirrored one (from triangle 4-5-6). Triangle 0-1-4 has UVs on one line.
        let (p, normals, uv, pair) = opposite_handedness();
        let positions: Vec<[f32; 3]> = p.iter().copied().chain([[5.0, 3.0, 0.0], [6.0, 3.0, 0.0], [5.0, 4.0, 0.0]]).collect();
        let uvs: Vec<[f32; 2]> = uv.iter().copied().chain([[2.0, 0.0], [3.0, 0.0], [2.0, 1.0]]).collect();
        let normals = vec![normals[0]; positions.len()];
        let mut indices: Vec<u32> = pair[..3].repeat(MAX_MIKKTSPACE_VALENCE + 1);
        indices.extend_from_slice(&pair[3..]);
        indices.extend_from_slice(&[0, 1, 4, 4, 5, 6]);
        let mut m = Mesh::from_slices(&positions, Some(&normals), Some(&uvs), &indices, &Limits::default()).unwrap();
        m.try_compute_tangents().unwrap();
        m.validate().unwrap();
        let flat = m.triangle_count() - 2;
        let w: Vec<f32> = m.tri(flat).unwrap().into_iter().map(|v| m.tangents[v].w).collect();
        assert!(w.iter().all(|&x| x == w[0]), "{w:?}");
    }

    #[test]
    fn fallback_tangents_keep_a_small_uv_triangle_s_frame() {
        // Past the valence limit vertex 0 has only the mirrored frame. Triangle 0-4-5 faces +Z,
        // with edges +Y and -X and UV edges (1e-7, 0) and (0, -1e-7): its UV area is about 5e-15
        // and its frame is +Y with w = +1.
        let (p, normals, uv, pair) = opposite_handedness();
        let positions: Vec<[f32; 3]> = p.iter().copied().chain([[0.0, 1.0, 0.0], [-1.0, 0.0, 0.0]]).collect();
        let uvs: Vec<[f32; 2]> = uv.iter().copied().chain([[1e-7, 0.0], [0.0, -1e-7]]).collect();
        let normals = vec![normals[0]; positions.len()];
        let mut indices: Vec<u32> = pair[..3].repeat(MAX_MIKKTSPACE_VALENCE + 1);
        indices.extend_from_slice(&[0, 4, 5]);
        let mut m = Mesh::from_slices(&positions, Some(&normals), Some(&uvs), &indices, &Limits::default()).unwrap();
        m.compute_tangents_split();
        m.validate().unwrap();
        let small = m.triangle_count() - 1;
        for v in m.tri(small).unwrap() {
            let t = m.tangents[v];
            assert!((t - Vec3::Y.extend(1.0)).length() < 1e-5, "vertex {v}: {t}");
        }
        // One tangent per vertex cannot hold vertex 0's two frames.
        assert!(matches!(crate::tangents(&positions, &normals, &uvs, &indices, &Limits::default()), Err(MeshOpsError::Invalid(_))));
    }

    #[test]
    fn uv_tiles_keep_no_room_for_repeated_tiles() {
        let m = listed_triangle(1000);
        let tiles = m.uv_tiles(0, &Limits::default()).unwrap();
        assert_eq!(tiles, vec![(0, 0)]);
        assert!(tiles.capacity() < 16, "{}", tiles.capacity());
    }

    #[test]
    fn normals_of_a_thin_triangle_whose_short_edges_round_keep_their_side() {
        // (b - a) × (c - a) has z = -2^81, but -1 - 2^80 rounds to -2^80 and the f64 cross of the
        // rounded edges is 0.
        let m = 2f32.powi(80);
        let positions = [[m, m, 0.0], [0.0, -1.0, 0.0], [-m, -m, 0.0]];
        let indices = [0, 1, 2];
        for n in flat(&positions, &indices).normals {
            assert_eq!(n, [0.0, 0.0, -1.0]);
        }
        for n in smooth(&positions, &indices) {
            assert_eq!(n, Vec3::NEG_Z);
        }
        assert_eq!(face_normal(Vec3::from_array(positions[0]), Vec3::from_array(positions[1]), Vec3::from_array(positions[2])), Vec3::NEG_Z);
    }

    #[test]
    fn normalize_reaches_the_radius_where_the_center_rounds_in_f32() {
        // The center x = 16777217 is not an f32: rounded, the corners would go to -1 and 3 or -3
        // and 1.
        let mut m = Mesh { positions: vec![Vec3::new(16_777_216.0, 0.0, 0.0), Vec3::new(16_777_218.0, 0.0, 0.0)], ..Mesh::default() };
        m.normalize_to(1.0);
        assert_eq!(m.positions, vec![Vec3::new(-1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0)]);
    }

    #[test]
    fn material_mapping_checks_the_mesh_triangle_count() {
        // Material 0 lists one of the mesh's five triangles; the mask covers all five.
        let mut m = listed_triangle(1);
        m.indices = [0u32, 1, 2].repeat(5);
        m.submeshes[0].count = 3;
        let before = m.clone();
        assert_eq!(m.map_material_uvs(0, |uv| uv, &at_most(4)), Err(too_many(5, 4)));
        assert_eq!(m, before);
        m.map_material_uvs(0, |uv| uv, &at_most(5)).unwrap();
    }

    #[test]
    fn from_parts_rejects_attributes_of_another_length() {
        let positions = vec![Vec3::ZERO, Vec3::X, Vec3::Y];
        let short_uvs = Mesh::from_parts(positions.clone(), None, vec![Vec2::ZERO; 2], vec![0, 1, 2], "m");
        assert!(matches!(short_uvs, Err(MeshOpsError::Invalid(ref e)) if e == "2 UVs for 3 vertices"), "{short_uvs:?}");
        let long_normals = Mesh::from_parts(positions.clone(), Some(vec![Vec3::Z; 4]), Vec::new(), vec![0, 1, 2], "m");
        assert!(matches!(long_normals, Err(MeshOpsError::Invalid(ref e)) if e == "4 normals for 3 vertices"), "{long_normals:?}");
        // Empty UVs and omitted normals are allowed.
        Mesh::from_parts(positions, None, Vec::new(), vec![0, 1, 2], "m").unwrap();
    }

    #[test]
    fn subdivision_keeps_subnormal_coordinates() {
        // An edge at the smallest positive x: halving each end rounds it to zero.
        let x = f32::from_bits(1);
        let m = Mesh {
            positions: vec![Vec3::new(x, 0.0, 0.0), Vec3::new(x, 1.0, 0.0), Vec3::new(x, 0.0, 1.0)],
            uvs: vec![Vec2::new(x, 0.0), Vec2::new(x, 1.0), Vec2::new(x, 0.5)],
            colors: vec![Vec4::splat(x); 3],
            indices: vec![0, 1, 2],
            submeshes: vec![SubMesh { name: "m".into(), material: 0, start: 0, count: 3 }],
            materials: vec!["m".into()],
            ..Mesh::default()
        };
        let s = m.try_subdivided(&Limits::default()).unwrap();
        assert!(s.positions.iter().all(|p| p.x == x), "{:?}", s.positions);
        assert!(s.uvs.iter().all(|uv| uv.x == x), "{:?}", s.uvs);
        assert!(s.colors.iter().all(|c| *c == Vec4::splat(x)), "{:?}", s.colors);
    }
}
