//! The internal triangle mesh.

use glam::{DVec3, Vec2, Vec3, Vec4};

use crate::{GeomError, Result};

/// An edge by the bits of its two end positions, the lower one first
type EdgePositions = ([u32; 3], [u32; 3]);

/// A wireframe corner: its source identity and position and UV bits, or `None` for missing data.
type WireCorner = (u32, Option<[u32; 3]>, Option<[u32; 2]>);

/// The two corners of a wireframe edge, the lower one first.
type WireEnds = (WireCorner, WireCorner);

#[derive(Default)]
pub(crate) struct WireSourceMap(std::collections::HashMap<u32, u32>);

impl WireSourceMap {
    pub(crate) fn remap(&mut self, source: u32) -> u32 {
        let next = self.0.len() as u32;
        *self.0.entry(source).or_insert(next)
    }
}

/// A contiguous index range drawn with one material.
#[derive(Clone, Debug, PartialEq)]
pub struct SubMesh {
    pub name: String,
    pub material: usize,
    /// First index (into [`Mesh::indices`]) and index count.
    pub start: u32,
    pub count: u32,
}

/// A material's base color (what a color-map bake transfers): `factor` (linear RGBA) times an
/// optional texture sampled at the mesh UVs.
#[derive(Clone, Debug, PartialEq)]
pub struct BaseColor {
    pub factor: Vec4,
    pub width: u32,
    pub height: u32,
    /// `width × height` RGBA8 texels (color sRGB-encoded, alpha linear), rows top → bottom like
    /// the UVs' v; empty without a texture.
    pub texels: Vec<[u8; 4]>,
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
    /// Source vertex identities for matching polygon diagonals after vertex splitting.
    /// Each identity is less than the vertex count. The array has one entry per vertex,
    /// or is empty when each vertex index is its identity. Copies keep their source identity.
    /// Callers that split vertices themselves must set this field to preserve shared source identities.
    pub wire_sources: Vec<u32>,
}

/// Hard cap on mesh size accepted from files (triangles).
pub const MAX_TRIANGLES: usize = 20_000_000;

/// `Invalid` unless the index count is a multiple of 3, the triangles are at most
/// [`MAX_TRIANGLES`], every index names one of `positions` and every position is finite. Reads
/// the slices only, so it runs before any copy is made.
pub(crate) fn check_triangles(positions: &[Vec3], indices: &[u32]) -> Result<()> {
    let n = positions.len();
    if !indices.len().is_multiple_of(3) {
        return Err(GeomError::Invalid("index count is not a multiple of 3".into()));
    }
    if indices.len() / 3 > MAX_TRIANGLES {
        return Err(GeomError::Invalid(format!("mesh has more than {MAX_TRIANGLES} triangles")));
    }
    if let Some(bad) = indices.iter().find(|&&i| i as usize >= n) {
        return Err(GeomError::Invalid(format!("index {bad} out of range ({n} vertices)")));
    }
    if positions.iter().any(|p| !p.is_finite()) {
        return Err(GeomError::Invalid("mesh has non-finite positions".into()));
    }
    Ok(())
}

/// A component of [`face_cross`] computed from rounded edges is kept when its magnitude is more
/// than this times the sum of the magnitudes of its two products. The rounding error of such a
/// component is at most `(3 + 16ε)ε` times that sum (`ε = 2^-53`; Shewchuk, "Adaptive Precision
/// Floating-Point Arithmetic and Fast Robust Geometric Predicates", 1997, the bound for `orient2d`),
/// so a kept component is within about `2^-20` of its exact value. This crate's own value.
const FAST_CROSS_MARGIN: f64 = 1.0 / (1u64 << 30) as f64;

/// The cross product of the edges of the triangle `a, b, c` in `f64`: twice its area times its
/// unit normal, on the side from which its corners run counterclockwise. The edges are taken from
/// the corner opposite the longest edge, so the two shorter edges keep their direction when a
/// difference of corners far apart rounds: for corners `(2^80, 2^80, 0)`, `(0, 0, 0)` and
/// `(0, 1, 0)` the edges from the first corner round to one direction, and the edges from the
/// third corner give -Z. A component whose two products cancel past [`FAST_CROSS_MARGIN`] is
/// computed again from the corners with [`exact_cross_component`], so a component the rounded
/// edges lose keeps its sign: for corners `(2^80, 2^80, 0)`, `(2^-80, 0, 0)` and `(1, 1, 0)` every
/// pair of edges rounds to one direction, and the exact product `-1 + 2^-80` gives -Z.
fn face_cross(a: Vec3, b: Vec3, c: Vec3) -> DVec3 {
    let (da, db, dc) = (a.as_dvec3(), b.as_dvec3(), c.as_dvec3());
    let (ab, bc, ca) = (db - da, dc - db, da - dc);
    let (ab2, bc2, ca2) = (ab.length_squared(), bc.length_squared(), ca.length_squared());
    let (u, v) = if ab2 >= bc2 && ab2 >= ca2 {
        (ca, -bc)
    } else if bc2 >= ca2 {
        (ab, -ca)
    } else {
        (bc, -ab)
    };
    let (u, v, corners) = (u.to_array(), v.to_array(), [a.to_array(), b.to_array(), c.to_array()]);
    // Component k of u × v is u[i] v[j] - u[j] v[i] for the axes (i, j) that follow k.
    let component = |i: usize, j: usize| {
        let (Some(&ui), Some(&uj), Some(&vi), Some(&vj)) = (u.get(i), u.get(j), v.get(i), v.get(j)) else { return 0.0 };
        let (p, q) = (ui * vj, uj * vi);
        let (d, sum) = (p - q, p.abs() + q.abs());
        if sum == 0.0 || d.abs() > FAST_CROSS_MARGIN * sum { d } else { exact_cross_component(corners, i, j) }
    };
    DVec3::new(component(1, 2), component(2, 0), component(0, 1))
}

/// The component of the cross product of the triangle `corners` along the axis that follows the
/// axes `i` and `j`, as `a × b + b × c + c × a`. Each product of two `f32` values is exact in
/// `f64`, and their sum is kept exactly as an expansion of non-overlapping `f64` parts
/// (Shewchuk's `grow_expansion`), so the result is the exact component rounded once more. `f32`
/// products stay within `2^-298` and `2^256`, where `f64` neither underflows nor overflows.
fn exact_cross_component(corners: [[f32; 3]; 3], i: usize, j: usize) -> f64 {
    let mut parts = [0.0f64; 6];
    let mut len = 0;
    let mut term = |x: f64| {
        let mut carry = x;
        let mut kept = 0;
        for k in 0..len {
            let Some(&part) = parts.get(k) else { break };
            let (sum, err) = two_sum(carry, part);
            if err != 0.0 {
                if let Some(slot) = parts.get_mut(kept) {
                    *slot = err;
                }
                kept += 1;
            }
            carry = sum;
        }
        if let Some(slot) = parts.get_mut(kept) {
            *slot = carry;
        }
        len = kept + 1;
    };
    for k in 0..3 {
        let (Some(p), Some(q)) = (corners.get(k), corners.get((k + 1) % 3)) else { continue };
        let (Some(&pi), Some(&pj), Some(&qi), Some(&qj)) = (p.get(i), p.get(j), q.get(i), q.get(j)) else { continue };
        term(f64::from(pi) * f64::from(qj));
        term(-(f64::from(pj) * f64::from(qi)));
    }
    // The parts grow in magnitude, so the smaller ones are added first.
    parts.iter().take(len).sum()
}

/// `a + b` rounded, and the error of that rounding: the two add up to `a + b` exactly (Knuth's
/// two-sum).
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let sum = a + b;
    let b_part = sum - a;
    let a_part = sum - b_part;
    (sum, (a - a_part) + (b - b_part))
}

/// The unit normal of the triangle `a, b, c`, on the side from which its corners run
/// counterclockwise, or +Z when the triangle has no area. The cross product of its edges is
/// taken in `f64` with [`face_cross`], where it neither overflows nor rounds to zero for finite
/// `f32` corners.
fn face_normal(a: Vec3, b: Vec3, c: Vec3) -> Vec3 {
    face_cross(a, b, c).try_normalize().map_or(Vec3::Z, |n| n.as_vec3())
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
/// The triangles are checked with [`check_triangles`] on the borrowed slices before any memory
/// is reserved.
pub(crate) fn flat_corners(positions: &[Vec3], indices: &[u32]) -> Result<FlatCorners> {
    check_triangles(positions, indices)?;
    let count = u32::try_from(indices.len()).map_err(|_| GeomError::Invalid("index count does not fit in u32".into()))?;
    let mut out = FlatCorners {
        positions: corner_buffer(indices.len(), "positions")?,
        normals: corner_buffer(indices.len(), "normals")?,
        indices: corner_buffer(indices.len(), "indices")?,
        source: corner_buffer(indices.len(), "sources")?,
    };
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let (Some(&pa), Some(&pb), Some(&pc)) = (positions.get(a as usize), positions.get(b as usize), positions.get(c as usize)) else {
            return Err(GeomError::Invalid(format!("triangle ({a}, {b}, {c}) is out of range ({} vertices)", positions.len())));
        };
        let normal = face_normal(pa, pb, pc);
        out.positions.extend([pa, pb, pc]);
        out.normals.extend([normal; 3]);
        out.source.extend([a, b, c]);
    }
    out.indices.extend(0..count);
    Ok(out)
}

fn corner_buffer<T>(n: usize, what: &str) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|e| GeomError::Invalid(format!("flat {what} of {n} corners: {e}")))?;
    Ok(v)
}

/// The value of `values` for each of `source`, or an empty array when `values` is empty.
fn gather<T: Copy>(values: &[T], source: &[u32], what: &'static str) -> Result<Vec<T>> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = corner_buffer(source.len(), what)?;
    for &s in source {
        let value = values.get(s as usize).ok_or_else(|| GeomError::Invalid(format!("vertex {s} has no {what}")))?;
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

    /// Axis-aligned bounds (zero box for an empty mesh).
    pub fn bounds(&self) -> (Vec3, Vec3) {
        if self.positions.is_empty() {
            return (Vec3::ZERO, Vec3::ZERO);
        }
        self.positions.iter().fold((Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)), |(lo, hi), p| (lo.min(*p), hi.max(*p)))
    }

    /// Bounding-sphere radius around the bounds center (at least a small epsilon).
    pub fn radius(&self) -> f32 {
        let (lo, hi) = self.bounds();
        ((hi - lo).length() * 0.5).max(1e-4)
    }

    /// Vertex indices of triangle `t`.
    pub fn tri(&self, t: usize) -> Option<[usize; 3]> {
        let i = self.indices.get(t * 3..t * 3 + 3)?;
        Some([i[0] as usize, i[1] as usize, i[2] as usize])
    }

    /// Returns each wireframe vertex pair once, with the smaller index first, per material in
    /// `0..materials.len().max(1)`. A polygon diagonal ([`Mesh::diagonals`]) stays hidden when
    /// another triangle hides the same source edge with matching positions and UVs.
    /// Vertex splitting, including [`Mesh::try_flat_normals`], preserves source identities in
    /// [`Mesh::wire_sources`]. A diagonal split by a UV seam stays visible on both sides.
    pub fn wire_edges(&self) -> Vec<Vec<(u32, u32)>> {
        if self.wire_sources.is_empty() {
            return (0..self.materials.len().max(1))
                .map(|m| {
                    let mut edges: Vec<((u32, u32), bool, u8)> = Vec::new();
                    let mut at: std::collections::HashMap<(u32, u32), usize> = std::collections::HashMap::new();
                    for t in self.triangles_of(m) {
                        let Some(v) = self.indices.get(t * 3..t * 3 + 3) else { continue };
                        let hidden = self.diagonals.get(t).copied().unwrap_or(0);
                        let mut counted: [Option<usize>; 3] = [None; 3];
                        for (i, (a, b)) in [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])].into_iter().enumerate() {
                            let key = (a.min(b), a.max(b));
                            let real = hidden >> i & 1 == 0;
                            let e = *at.entry(key).or_insert_with(|| {
                                edges.push((key, false, 0));
                                edges.len() - 1
                            });
                            let Some((_, r, n)) = edges.get_mut(e) else { continue };
                            *r |= real;
                            if real || counted.contains(&Some(e)) {
                                continue;
                            }
                            if let Some(slot) = counted.get_mut(i) {
                                *slot = Some(e);
                            }
                            *n = n.saturating_add(1);
                        }
                    }
                    edges.into_iter().filter(|&(_, real, n)| real || n == 1).map(|(key, _, _)| key).collect()
                })
                .collect();
        }
        (0..self.materials.len().max(1))
            .map(|m| {
                // Edge → real in some triangle, in first-seen order.
                let mut edges: Vec<((u32, u32), bool)> = Vec::new();
                let mut at: std::collections::HashMap<(u32, u32), usize> = std::collections::HashMap::new();
                // Corners of a diagonal → triangles that hide an edge between such corners.
                let mut twins: std::collections::HashMap<WireEnds, u8> = std::collections::HashMap::new();
                for t in self.triangles_of(m) {
                    let Some(v) = self.indices.get(t * 3..t * 3 + 3) else { continue };
                    let hidden = self.diagonals.get(t).copied().unwrap_or(0);
                    // The corners of the edges this triangle hides, each counted once per triangle.
                    let mut counted: [Option<WireEnds>; 3] = [None; 3];
                    for (i, (a, b)) in [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])].into_iter().enumerate() {
                        let key = (a.min(b), a.max(b));
                        let real = hidden >> i & 1 == 0;
                        let e = *at.entry(key).or_insert_with(|| {
                            edges.push((key, false));
                            edges.len() - 1
                        });
                        let Some((_, r)) = edges.get_mut(e) else { continue };
                        *r |= real;
                        if real {
                            continue;
                        }
                        let ends = self.wire_ends(key);
                        if counted.contains(&Some(ends)) {
                            continue;
                        }
                        if let Some(slot) = counted.get_mut(i) {
                            *slot = Some(ends);
                        }
                        let n = twins.entry(ends).or_insert(0);
                        *n = n.saturating_add(1);
                    }
                }
                edges.into_iter().filter(|&(key, real)| real || twins.get(&self.wire_ends(key)).copied() == Some(1)).map(|(k, _)| k).collect()
            })
            .collect()
    }

    pub(crate) fn wire_source(&self, index: u32) -> u32 {
        self.wire_sources.get(index as usize).copied().unwrap_or(index)
    }

    fn wire_ends(&self, (a, b): (u32, u32)) -> WireEnds {
        // Signed zero is the same position or UV on either side of a split vertex.
        let bits = |value: f32| if value == 0.0 { 0 } else { value.to_bits() };
        let corner = |index: u32| -> WireCorner {
            (
                self.wire_source(index),
                self.positions.get(index as usize).map(|p| p.to_array().map(bits)),
                self.uvs.get(index as usize).map(|uv| uv.to_array().map(bits)),
            )
        };
        let (ca, cb) = (corner(a), corner(b));
        if ca <= cb { (ca, cb) } else { (cb, ca) }
    }

    pub(crate) fn validate_wire_sources(&self) -> Result<()> {
        let n = self.positions.len();
        if !self.wire_sources.is_empty() && self.wire_sources.len() != n {
            return Err(GeomError::Invalid(format!("{} wire sources for {n} vertices", self.wire_sources.len())));
        }
        if let Some(bad) = self.wire_sources.iter().find(|&&source| source as usize >= n) {
            return Err(GeomError::Invalid(format!("wire source {bad} out of range ({n} vertices)")));
        }
        Ok(())
    }

    /// Edges where the UV layout splits: two triangles meet there in 3D but not in UV space, per material in `0..materials.len().max(1)`.
    /// An edge between two vertices at one position is not listed, and a triangle with two corners at one position
    /// connects its two other edges in UV space, as the corners of a pole row do.
    pub fn uv_seam_edges(&self) -> Vec<Vec<(u32, u32)>> {
        // Signed zero denotes the same position on either side of an imported seam
        let bits = |position: Vec3| position.to_array().map(|coordinate| if coordinate == 0.0 { 0 } else { coordinate.to_bits() });
        let mut seams = vec![Vec::new(); self.materials.len().max(1)];
        // Match across materials before grouping the lines for texture-set visibility
        let mut sides: std::collections::HashMap<EdgePositions, Vec<(u32, u32, usize)>> = std::collections::HashMap::new();
        // A triangle with two corners at one position joins its two edges to the third corner in UV space
        let mut joins: std::collections::HashMap<EdgePositions, Vec<[(u32, u32); 2]>> = std::collections::HashMap::new();
        let canonical = |from: u32, to: u32, from_bits: [u32; 3], to_bits: [u32; 3]| {
            if from_bits <= to_bits { ((from_bits, to_bits), (from, to)) } else { ((to_bits, from_bits), (to, from)) }
        };
        for material in 0..seams.len() {
            for triangle in self.triangles_of(material) {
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
                            joins.entry(edge).or_default().push([first, second]);
                        }
                        continue;
                    }
                    let (edge, pair) = canonical(corners[a], corners[b], corner_bits[a], corner_bits[b]);
                    sides.entry(edge).or_default().push((pair.0, pair.1, material));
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
                        edges.push((from.min(to), from.max(to)));
                    }
                }
            }
        }
        for edges in &mut seams {
            edges.sort_unstable();
            edges.dedup();
        }

        seams
    }

    /// Material of triangle `t`.
    pub fn material_of(&self, t: usize) -> Option<usize> {
        let idx = (t * 3) as u32;
        self.submeshes.iter().find(|s| idx >= s.start && idx < s.start.saturating_add(s.count)).map(|s| s.material)
    }

    /// Triangle index range belonging to material `m` (all submeshes of that material).
    pub fn triangles_of(&self, m: usize) -> impl Iterator<Item = usize> + '_ {
        self.submeshes.iter().filter(move |s| s.material == m).flat_map(|s| (s.start / 3) as usize..((s.start + s.count) / 3) as usize)
    }

    /// Checks that attribute arrays agree and every index and wire source is in range.
    pub fn validate(&self) -> Result<()> {
        let n = self.positions.len();
        if self.normals.len() != n || self.uvs.len() != n || self.tangents.len() != n {
            return Err(GeomError::Invalid(format!(
                "attribute counts differ: {} positions, {} normals, {} uvs, {} tangents",
                n,
                self.normals.len(),
                self.uvs.len(),
                self.tangents.len()
            )));
        }
        if !self.colors.is_empty() && self.colors.len() != n {
            return Err(GeomError::Invalid(format!("{} vertex colors for {n} vertices", self.colors.len())));
        }
        self.validate_wire_sources()?;
        if !self.indices.len().is_multiple_of(3) {
            return Err(GeomError::Invalid("index count is not a multiple of 3".into()));
        }
        if self.triangle_count() > MAX_TRIANGLES {
            return Err(GeomError::Invalid(format!("mesh has more than {MAX_TRIANGLES} triangles")));
        }
        if let Some(bad) = self.indices.iter().find(|i| **i as usize >= n) {
            return Err(GeomError::Invalid(format!("index {bad} out of range ({n} vertices)")));
        }
        if self.positions.iter().any(|p| !p.is_finite()) {
            return Err(GeomError::Invalid("mesh has non-finite positions".into()));
        }
        for s in &self.submeshes {
            if s.start as usize + s.count as usize > self.indices.len() || s.material >= self.materials.len().max(1) {
                return Err(GeomError::Invalid(format!("submesh {} is out of range", s.name)));
            }
        }
        Ok(())
    }

    /// Area-weighted smooth normals over the index buffer.
    pub fn compute_normals(&mut self) {
        let mut normals = vec![Vec3::ZERO; self.positions.len()];
        for &[a, b, c] in self.indices.as_chunks::<3>().0 {
            let (a, b, c) = (a as usize, b as usize, c as usize);
            let (Some(pa), Some(pb), Some(pc)) = (self.positions.get(a), self.positions.get(b), self.positions.get(c)) else { continue };
            let face = (*pb - *pa).cross(*pc - *pa);
            for v in [a, b, c] {
                if let Some(x) = normals.get_mut(v) {
                    *x += face;
                }
            }
        }

        self.normals = normals.into_iter().map(|v| v.try_normalize().unwrap_or(Vec3::Y)).collect();
    }

    /// Flat normals: every triangle corner gets its own vertex, with its triangle's unit normal
    /// (on the side from which its corners run counterclockwise, from the cross product of its
    /// edges in `f64`) and the UV and color of the vertex it copies. A triangle without area gets
    /// +Z. The indices become `0, 1, 2, ...`, so submeshes, materials and polygon diagonals
    /// keep their triangles, and vertices no triangle uses are dropped. When the mesh has one
    /// tangent per vertex, tangents are computed again for the new normals
    /// ([`Mesh::compute_tangents`], from zero UVs when the mesh has none, and the UVs stay
    /// empty); otherwise they stay empty.
    ///
    /// An index count that is not a multiple of 3, more than [`MAX_TRIANGLES`] triangles, an
    /// index or wire source past the last vertex, or a non-finite position, UV or color is `Invalid`.
    /// UVs, colors, tangents or wire sources that are neither empty nor one per vertex are also
    /// `Invalid`. Failure to reserve memory for the expanded corner buffers is also `Invalid`.
    /// The mesh stays unchanged on error.
    pub fn try_flat_normals(&mut self) -> Result<()> {
        let n = self.positions.len();
        for (what, len) in [("UVs", self.uvs.len()), ("vertex colors", self.colors.len()), ("tangents", self.tangents.len())] {
            if len != 0 && len != n {
                return Err(GeomError::Invalid(format!("{len} {what} for {n} vertices")));
            }
        }
        self.validate_wire_sources()?;
        if self.uvs.iter().any(|v| !v.is_finite()) || self.colors.iter().any(|v| !v.is_finite()) {
            return Err(GeomError::Invalid("non-finite UV or color".into()));
        }
        let mut corners = flat_corners(&self.positions, &self.indices)?;
        let uvs = gather(&self.uvs, &corners.source, "UVs")?;
        let colors = gather(&self.colors, &corners.source, "colors")?;
        for source in &mut corners.source {
            *source = self.wire_source(*source);
        }
        if corners.source.iter().any(|&source| source as usize >= corners.positions.len()) {
            let mut source_ids = WireSourceMap::default();
            let count = corners.source.len();
            source_ids
                .0
                .try_reserve(count.min(self.positions.len()))
                .map_err(|e| GeomError::Invalid(format!("flat wire sources of {count} corners: {e}")))?;
            for source in &mut corners.source {
                *source = source_ids.remap(*source);
            }
        }
        let mut flat = Mesh {
            wire_sources: corners.source,
            uvs,
            colors,
            positions: corners.positions,
            normals: corners.normals,
            indices: corners.indices,
            ..Mesh::default()
        };
        if !self.tangents.is_empty() {
            let count = flat.positions.len();
            flat.tangents = corner_buffer(count, "tangents")?;
            flat.tangents.resize(count, Vec4::new(1.0, 0.0, 0.0, 1.0));
            if flat.uvs.len() != count {
                flat.uvs = corner_buffer(count, "UVs")?;
                flat.uvs.resize(count, Vec2::ZERO);
            }
            flat.finish_tangents();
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

    /// MikkTSpace tangents (falls back to per-triangle tangents if generation fails).
    pub fn compute_tangents(&mut self) {
        self.tangents = vec![Vec4::new(1.0, 0.0, 0.0, 1.0); self.positions.len()];
        if self.normals.len() != self.positions.len() {
            self.compute_normals();
        }
        if self.uvs.len() != self.positions.len() {
            self.uvs = vec![Vec2::ZERO; self.positions.len()];
        }
        self.finish_tangents();
    }

    fn finish_tangents(&mut self) {
        // mikktspace crashes (out-of-bounds) when every triangle is degenerate; skip it then.
        let (mut lo, mut hi) = (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY));
        for p in self.indices.as_chunks::<3>().0.iter().flatten().filter_map(|&i| self.positions.get(i as usize)) {
            lo = lo.min(*p);
            hi = hi.max(*p);
        }
        let usable = (hi - lo).is_finite() && !crate::unwrap::all_triangles_degenerate(self);
        let mut g = Mikk { mesh: self };
        if !usable || !mikktspace::generate_tangents(&mut g) {
            self.simple_tangents();
        }
        for (t, n) in self.tangents.iter_mut().zip(&self.normals) {
            // Orthonormalize against the normal; repair degenerate results.
            let v = t.truncate();
            let o = (v - *n * n.dot(v)).try_normalize().unwrap_or_else(|| n.any_orthonormal_vector());
            *t = o.extend(if t.w < 0.0 { -1.0 } else { 1.0 });
        }
    }

    fn simple_tangents(&mut self) {
        self.tangents.fill(Vec4::ZERO);
        for &[a, b, c] in self.indices.as_chunks::<3>().0 {
            let (a, b, c) = (a as usize, b as usize, c as usize);
            let (Some(pa), Some(pb), Some(pc)) = (self.positions.get(a), self.positions.get(b), self.positions.get(c)) else { continue };
            let (Some(ua), Some(ub), Some(uc)) = (self.uvs.get(a), self.uvs.get(b), self.uvs.get(c)) else { continue };
            let (e1, e2) = (pb.as_dvec3() - pa.as_dvec3(), pc.as_dvec3() - pa.as_dvec3());
            let (d1, d2) = (ub.as_dvec2() - ua.as_dvec2(), uc.as_dvec2() - ua.as_dvec2());
            let determinant = d1.x * d2.y - d2.x * d1.y;
            if determinant.abs() < 1e-12 {
                continue;
            }

            let tangent = (e1 * d2.y - e2 * d1.y) / determinant;
            let bitangent = (e2 * d1.x - e1 * d2.x) / -determinant;
            let Some(tangent) = tangent.try_normalize() else { continue };
            for v in [a, b, c] {
                if let Some(t) = self.tangents.get_mut(v) {
                    let normal = self.normals.get(v).copied().unwrap_or(Vec3::Y).as_dvec3();
                    let w = if normal.cross(tangent).dot(bitangent) < 0.0 { -1.0 } else { 1.0 };
                    *t += tangent.as_vec3().extend(w);
                }
            }
        }

        for tangent in &mut self.tangents {
            *tangent = tangent.truncate().try_normalize().unwrap_or(Vec3::X).extend(if tangent.w < 0.0 { -1.0 } else { 1.0 });
        }
    }

    /// The UV tiles material `m` covers: integer parts of its triangles' UV centroids (v down),
    /// ascending. Non-finite UVs are skipped.
    pub fn uv_tiles(&self, m: usize) -> std::collections::BTreeSet<(i32, i32)> {
        self.triangles_of(m)
            .filter_map(|t| {
                let [a, b, c] = self.tri(t)?;
                let uv = (*self.uvs.get(a)? + *self.uvs.get(b)? + *self.uvs.get(c)?) / 3.0;
                uv.is_finite().then(|| (uv.x.floor() as i32, uv.y.floor() as i32))
            })
            .collect()
    }

    /// Remap the UVs of material `m`'s triangles with `f`. Vertices they share with other
    /// materials are duplicated first, so the other triangles keep their UVs.
    pub fn map_material_uvs(&mut self, m: usize, f: impl Fn(Vec2) -> Vec2) {
        self.map_material_uvs_with(m, |_, uv| f(uv));
    }

    /// [`Mesh::map_material_uvs`] where `f` also gets the UV centroid of the first of the
    /// material's triangles using the vertex: piecewise maps (UV tiles of different sizes) then
    /// place a vertex on a tile border with its own triangle's tile.
    pub fn map_material_uvs_with(&mut self, m: usize, f: impl Fn(Vec2, Vec2) -> Vec2) {
        let material_triangles: Vec<usize> = self.triangles_of(m).collect();
        let mut in_material = vec![false; self.triangle_count()];
        for t in &material_triangles {
            if let Some(x) = in_material.get_mut(*t) {
                *x = true;
            }
        }

        let mut shared = vec![false; self.positions.len()];
        for (_, tri) in self.indices.as_chunks::<3>().0.iter().enumerate().filter(|(t, _)| !in_material.get(*t).copied().unwrap_or(false)) {
            for v in tri {
                if let Some(s) = shared.get_mut(*v as usize) {
                    *s = true;
                }
            }
        }

        let mut duplicates = std::collections::HashMap::new();
        for k in material_triangles.iter().flat_map(|t| t * 3..t * 3 + 3) {
            let Some(&v) = self.indices.get(k) else { continue };
            let v = if shared.get(v as usize).copied().unwrap_or(false) {
                *duplicates.entry(v).or_insert_with(|| self.duplicate_vertex(v as usize))
            } else {
                v
            };
            if let Some(i) = self.indices.get_mut(k) {
                *i = v;
            }
        }

        // (vertex, centroid of its first triangle), each vertex once
        let mut vertices = Vec::with_capacity(material_triangles.len() * 3);
        for t in &material_triangles {
            let Some(tri) = self.tri(*t) else { continue };
            let centroid = tri.iter().map(|v| self.uvs.get(*v).copied().unwrap_or_default()).sum::<Vec2>() / 3.0;
            vertices.extend(tri.map(|v| (v, centroid)));
        }

        vertices.sort_by_key(|(v, _)| *v);
        vertices.dedup_by_key(|(v, _)| *v);
        for (v, centroid) in vertices {
            if let Some(uv) = self.uvs.get_mut(v) {
                *uv = f(centroid, *uv);
            }
        }
    }

    /// Append a copy of vertex `v`; returns its index.
    fn duplicate_vertex(&mut self, v: usize) -> u32 {
        let i = self.positions.len() as u32;
        if self.wire_sources.is_empty() {
            self.wire_sources.extend(0..i);
        }
        self.wire_sources.push(self.wire_source(v as u32));
        self.positions.push(self.positions.get(v).copied().unwrap_or_default());
        self.normals.push(self.normals.get(v).copied().unwrap_or(Vec3::Y));
        self.tangents.push(self.tangents.get(v).copied().unwrap_or(Vec4::new(1.0, 0.0, 0.0, 1.0)));
        self.uvs.push(self.uvs.get(v).copied().unwrap_or_default());
        if !self.colors.is_empty() {
            self.colors.push(self.colors.get(v).copied().unwrap_or(Vec4::ONE));
        }
        i
    }

    /// Appends `other`, offsetting indices and wire sources by this mesh's vertex count.
    /// Its submeshes keep their material indices shifted by this mesh's material count.
    /// Invalid wire sources in `other` fall back to vertex indices for the whole array.
    /// This mesh's existing wire sources are preserved without validation. Call [`Mesh::validate`] to check them.
    pub fn append(&mut self, other: &Mesh) {
        let base = self.positions.len() as u32;
        let ibase = self.indices.len() as u32;
        let mbase = self.materials.len();
        if !(self.wire_sources.is_empty() && other.wire_sources.is_empty()) {
            let valid_other_sources = other.validate_wire_sources().is_ok();
            if self.wire_sources.is_empty() {
                self.wire_sources = (0..base).collect();
            }
            self.wire_sources.extend((0..other.positions.len() as u32).map(|index| {
                let source = if valid_other_sources { other.wire_source(index) } else { index };
                source + base
            }));
        }
        self.positions.extend_from_slice(&other.positions);
        self.normals.extend_from_slice(&other.normals);
        self.tangents.extend_from_slice(&other.tangents);
        self.uvs.extend_from_slice(&other.uvs);
        if !(self.colors.is_empty() && other.colors.is_empty()) {
            // Vertices of the side without colors become white.
            self.colors.resize(base as usize, Vec4::ONE);
            self.colors.extend(other.colors.iter().copied().chain(std::iter::repeat(Vec4::ONE)).take(other.positions.len()));
        }
        if !(self.diagonals.is_empty() && other.diagonals.is_empty()) {
            self.diagonals.resize(ibase as usize / 3, 0);
            self.diagonals.extend(other.diagonals.iter().copied().chain(std::iter::repeat(0)).take(other.triangle_count()));
        }
        self.indices.extend(other.indices.iter().map(|i| i + base));
        self.materials.extend(other.materials.iter().cloned());
        self.submeshes.extend(other.submeshes.iter().map(|s| SubMesh {
            name: s.name.clone(),
            material: s.material + mbase,
            start: s.start + ibase,
            count: s.count,
        }));
    }

    /// Splits each triangle into four at its edge midpoints. Each indexed edge has one shared midpoint.
    /// Attributes are interpolated and submesh ranges keep their triangles.
    /// Each child triangle keeps the diagonal marks of its parent edge halves.
    /// Valid nonempty wire sources are preserved. Midpoints share sources only when their parent
    /// edges carry a diagonal mark at subdivision time and have matching source identities,
    /// positions and UVs, with signed zero treated as zero.
    /// With preserved sources, a parent hidden edge loses its mark only when its corners
    /// match each other or another hidden edge in the same triangle has matching ends,
    /// and those ends are counted once in every material containing the triangle.
    /// Corners match by source identity, position and UV, with signed zero treated as zero.
    /// If overlapping material ranges give a degenerate edge a twin in one material but
    /// not another, its mark is kept for all materials and its halves can become hidden
    /// in the material without a parent twin.
    /// Empty or invalid wire sources produce empty wire sources in the result.
    pub fn subdivided(&self) -> Mesh {
        let preserve_sources = !self.wire_sources.is_empty() && self.validate_wire_sources().is_ok();
        let any_marks = self.diagonals.iter().any(|&hidden| hidden != 0);
        let mut visible_diagonals = Vec::new();
        if (self.wire_sources.is_empty() || preserve_sources) && any_marks {
            let triangles = self.indices.as_chunks::<3>().0;
            let mut candidates = vec![0_u8; triangles.len()];
            let mut candidate_ends = std::collections::HashSet::<WireEnds>::new();
            for (k, t) in triangles.iter().enumerate() {
                let hidden = self.diagonals.get(k).copied().unwrap_or(0);
                if hidden & 0b111 == 0 {
                    continue;
                }
                let ends = [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])].map(|edge| self.wire_ends(edge));
                for (i, &edge) in ends.iter().enumerate() {
                    if hidden >> i & 1 != 0
                        && (edge.0 == edge.1 || ends.iter().enumerate().any(|(j, &other)| j != i && hidden >> j & 1 != 0 && other == edge))
                    {
                        candidates[k] |= 1 << i;
                        candidate_ends.insert(edge);
                    }
                }
            }
            if !candidate_ends.is_empty() {
                visible_diagonals = vec![0_u8; triangles.len()];
                let mut vetoed_diagonals = vec![0_u8; triangles.len()];
                let mut material_triangles = vec![Vec::new(); self.materials.len().max(1)];
                for submesh in &self.submeshes {
                    let Some(material) = material_triangles.get_mut(submesh.material) else { continue };
                    material.push((submesh.start / 3) as usize..(((submesh.start + submesh.count) / 3) as usize).min(triangles.len()));
                }
                for material in material_triangles {
                    let mut twins = std::collections::HashMap::<WireEnds, u8>::new();
                    for k in material.iter().cloned().flatten() {
                        let t = &triangles[k];
                        let hidden = self.diagonals.get(k).copied().unwrap_or(0);
                        let mut counted = [None; 3];
                        for (i, edge) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])].into_iter().enumerate() {
                            if hidden >> i & 1 == 0 {
                                continue;
                            }
                            let ends = self.wire_ends(edge);
                            if counted.contains(&Some(ends)) {
                                continue;
                            }
                            counted[i] = Some(ends);
                            if candidate_ends.contains(&ends) {
                                let count = twins.entry(ends).or_default();
                                *count = count.saturating_add(1);
                            }
                        }
                    }
                    for k in material.iter().cloned().flatten() {
                        let hidden = candidates[k];
                        if hidden == 0 {
                            continue;
                        }
                        let t = &triangles[k];
                        let ends = [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])].map(|edge| self.wire_ends(edge));
                        for (i, &edge) in ends.iter().enumerate() {
                            if hidden >> i & 1 == 0 {
                                continue;
                            }
                            if twins.get(&edge).copied().unwrap_or(0) == 1 {
                                visible_diagonals[k] |= 1 << i;
                            } else {
                                vetoed_diagonals[k] |= 1 << i;
                            }
                        }
                    }
                }
                for (visible, vetoed) in visible_diagonals.iter_mut().zip(vetoed_diagonals) {
                    *visible &= !vetoed;
                }
            }
        }
        let mut m = Mesh { indices: Vec::with_capacity(self.indices.len() * 4), diagonals: Vec::new(), ..self.clone() };
        if !preserve_sources {
            m.wire_sources.clear();
        }
        let has = |len: usize| len == self.positions.len();
        let (has_n, has_t, has_uv, has_c) = (has(self.normals.len()), has(self.tangents.len()), has(self.uvs.len()), has(self.colors.len()));
        let mut mids = std::collections::HashMap::new();
        let identity_sources = self.wire_sources.iter().enumerate().all(|(index, &source)| source as usize == index);
        let mut marked_edges = std::collections::HashSet::new();
        if preserve_sources && !identity_sources && any_marks {
            for (t, &hidden) in self.indices.as_chunks::<3>().0.iter().zip(&self.diagonals) {
                for (i, (a, b)) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])].into_iter().enumerate() {
                    if hidden >> i & 1 != 0 {
                        marked_edges.insert((a.min(b), a.max(b)));
                    }
                }
            }
        }
        let mut mid_sources = std::collections::HashMap::new();
        let mut mid = |m: &mut Mesh, a: u32, b: u32| -> u32 {
            *mids.entry((a.min(b), a.max(b))).or_insert_with(|| {
                let (i, j) = (a as usize, b as usize);
                m.positions.push((self.positions[i] + self.positions[j]) * 0.5);
                if has_n {
                    m.normals.push((self.normals[i] + self.normals[j]).normalize_or_zero());
                }
                if has_t {
                    let (ti, tj) = (self.tangents[i], self.tangents[j]);
                    m.tangents.push((ti.truncate() + tj.truncate()).normalize_or_zero().extend(ti.w));
                }
                if has_uv {
                    m.uvs.push((self.uvs[i] + self.uvs[j]) * 0.5);
                }
                if has_c {
                    m.colors.push((self.colors[i] + self.colors[j]) * 0.5);
                }
                let midpoint = (m.positions.len() - 1) as u32;
                if preserve_sources {
                    let source = if marked_edges.contains(&(a.min(b), a.max(b))) {
                        *mid_sources.entry(self.wire_ends((a, b))).or_insert(midpoint)
                    } else {
                        midpoint
                    };
                    m.wire_sources.push(source);
                }
                midpoint
            })
        };
        // Each child keeps the hidden bits of the halves of the parent's edges it has; the edges
        // inside the parent are real.
        let mut diagonals = Vec::with_capacity(if self.diagonals.is_empty() { 0 } else { self.diagonals.len().saturating_mul(4) });
        for (k, t) in self.indices.as_chunks::<3>().0.iter().enumerate() {
            if t.iter().any(|&i| i as usize >= self.positions.len()) {
                continue;
            }
            let (a, b, c) = (t[0], t[1], t[2]);
            let (ab, bc, ca) = (mid(&mut m, a, b), mid(&mut m, b, c), mid(&mut m, c, a));
            m.indices.extend_from_slice(&[a, ab, ca, ab, b, bc, ca, bc, c, ab, bc, ca]);
            if !self.diagonals.is_empty() {
                let h = self.diagonals.get(k).copied().unwrap_or(0) & !visible_diagonals.get(k).copied().unwrap_or(0);
                diagonals.extend_from_slice(&[h & 0b101, h & 0b011, h & 0b110, 0]);
            }
        }
        m.diagonals = diagonals;
        for s in &mut m.submeshes {
            s.start *= 4;
            s.count *= 4;
        }
        m
    }

    /// Uniformly scale and translate so the mesh is centered with the given bounding radius.
    pub fn normalize_to(&mut self, radius: f32) {
        let (lo, hi) = self.bounds();
        let c = (lo + hi) * 0.5;
        let s = radius / self.radius();
        for p in &mut self.positions {
            *p = (*p - c) * s;
        }
    }

    /// A single-material mesh from raw attributes; computes missing normals and tangents.
    pub fn from_parts(positions: Vec<Vec3>, normals: Option<Vec<Vec3>>, uvs: Vec<Vec2>, indices: Vec<u32>, material: &str) -> Result<Mesh> {
        let count = indices.len() as u32;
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
            wire_sources: Vec::new(),
        };
        if m.normals.len() != m.positions.len() {
            m.compute_normals();
        }
        m.compute_tangents();
        m.validate()?;
        Ok(m)
    }
}

struct Mikk<'a> {
    mesh: &'a mut Mesh,
}

impl Mikk<'_> {
    fn vi(&self, face: usize, vert: usize) -> usize {
        self.mesh.indices.get(face * 3 + vert).copied().unwrap_or(0) as usize
    }
}

impl mikktspace::Geometry for Mikk<'_> {
    fn num_faces(&self) -> usize {
        self.mesh.indices.len() / 3
    }
    fn num_vertices_of_face(&self, _face: usize) -> usize {
        3
    }
    fn position(&self, face: usize, vert: usize) -> [f32; 3] {
        self.mesh.positions.get(self.vi(face, vert)).copied().unwrap_or_default().to_array()
    }
    fn normal(&self, face: usize, vert: usize) -> [f32; 3] {
        self.mesh.normals.get(self.vi(face, vert)).copied().unwrap_or(Vec3::Y).to_array()
    }
    fn tex_coord(&self, face: usize, vert: usize) -> [f32; 2] {
        // MikkTSpace expects OpenGL texture coordinates (v up); our UVs are glTF (v down). With
        // v flipped, the bitangent `cross(N, T) * w` points up the image, as glTF requires.
        let uv = self.mesh.uvs.get(self.vi(face, vert)).copied().unwrap_or_default();
        [uv.x, 1.0 - uv.y]
    }
    fn set_tangent_encoded(&mut self, tangent: [f32; 4], face: usize, vert: usize) {
        let i = self.vi(face, vert);
        if let Some(t) = self.mesh.tangents.get_mut(i) {
            *t = Vec4::from_array(tangent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn tangent_generation_ignores_unused_position_bounds() {
        let far = f32::MAX * 0.75;
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::new(-far, 0.0, 0.0), Vec3::new(far, 0.0, 0.0)],
            normals: vec![Vec3::Z; 5],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO, Vec2::ZERO],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        mesh.compute_tangents();
        for tangent in &mesh.tangents[..3] {
            assert_eq!(tangent.w, -1.0);
        }
    }

    #[test]
    fn tangent_generation_handles_overflowing_position_bounds() {
        let far = f32::MAX * 0.75;
        for (flat, swapped_uvs) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut mesh = Mesh {
                positions: vec![Vec3::new(-far, 0.0, 0.0), Vec3::new(far, 0.0, 0.0), if swapped_uvs { Vec3::new(-far, 1.0, 0.0) } else { Vec3::Y }],
                normals: vec![Vec3::Z; 3],
                uvs: if swapped_uvs { vec![Vec2::ZERO, Vec2::Y, Vec2::X] } else { vec![Vec2::ZERO, Vec2::X, Vec2::Y] },
                tangents: vec![Vec4::ZERO; 3],
                indices: vec![0, 1, 2],
                ..Mesh::default()
            };
            let positions = mesh.positions.clone();
            if flat {
                mesh.try_flat_normals().unwrap();
            } else {
                mesh.compute_tangents();
            }
            assert_eq!(mesh.positions, positions);
            assert_eq!(mesh.tangents.len(), mesh.positions.len());
            for (tangent, normal) in mesh.tangents.iter().zip(&mesh.normals) {
                assert!(tangent.is_finite());
                assert!((tangent.truncate().length() - 1.0).abs() < 1e-5);
                assert!(tangent.truncate().dot(*normal).abs() < 1e-5);
                assert!((tangent.truncate() - if swapped_uvs { Vec3::Y } else { Vec3::X }).length() < 1e-5);
                assert_eq!(tangent.w, if swapped_uvs { 1.0 } else { -1.0 });
            }
        }
    }

    #[test]
    fn fallback_tangent_handedness_matches_mikktspace() {
        let mut mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            normals: vec![Vec3::Z; 3],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y],
            tangents: vec![Vec4::ZERO; 3],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        assert!(mikktspace::generate_tangents(&mut Mikk { mesh: &mut mesh }));
        let expected = mesh.tangents.clone();
        assert!(expected.iter().all(|tangent| tangent.w == -1.0));
        mesh.simple_tangents();
        for (actual, expected) in mesh.tangents.iter().zip(expected) {
            assert!((actual.truncate() - expected.truncate()).length() < 1e-5);
            assert_eq!(actual.w, expected.w);
        }
    }

    #[test]
    fn wire_edges_leave_out_polygon_diagonals() {
        let mut m = quad();
        assert_eq!(m.wire_edges(), vec![vec![(0, 1), (1, 2), (0, 2), (2, 3), (0, 3)]], "triangles show every edge");
        // Edge 2 of (0, 1, 2) and edge 0 of (0, 2, 3) split the quad.
        m.diagonals = vec![0b100, 0b001];
        assert_eq!(m.wire_edges(), vec![vec![(0, 1), (1, 2), (2, 3), (0, 3)]]);
        // A diagonal whose twin a seam split off (vertex 4 copies vertex 0) stays.
        let mut seam = m.clone();
        seam.indices[3] = 4;
        assert_eq!(seam.wire_edges()[0].len(), 6);
        // Appending keeps each side's diagonals on its own triangles.
        let mut a = Mesh::from_parts(m.positions.clone(), None, m.uvs.clone(), vec![0, 1, 2], "A").unwrap();
        a.append(&m);
        assert_eq!(a.diagonals, vec![0, 0b100, 0b001]);
        assert_eq!(crate::primitives::plane(1.0, 2).wire_edges()[0].len(), 12, "a 2×2 grid of quads has 12 edges");
        // Subdividing hides both halves of the diagonal and nothing else: 16 edges less 2.
        let sub = m.subdivided();
        assert_eq!(sub.diagonals.len(), sub.triangle_count());
        let edges = &sub.wire_edges()[0];
        assert_eq!(edges.len(), 14);
        assert!(edges.iter().all(|&(a, b)| !matches!((a, b), (0, 6) | (2, 6))), "diagonal halves {edges:?}");
    }

    #[test]
    fn wire_edges_count_a_triangle_once_per_hidden_edge_pair() {
        // Edges 0 and 1 of the degenerate triangle join the same two positions and UVs. One
        // triangle hides an edge between those corners, so it has no twin and both edges show.
        let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::ZERO], None, vec![Vec2::ZERO; 3], vec![0, 1, 2], "Default").unwrap();
        m.wire_sources = vec![0, 1, 0];
        m.diagonals = vec![0b011];
        assert_eq!(m.wire_edges(), vec![vec![(0, 1), (1, 2), (0, 2)]]);
    }

    #[test]
    fn subdivision_keeps_grid_diagonal_marks() {
        let mesh = crate::primitives::plane(2.0, 64);
        assert!(mesh.diagonals.iter().any(|&hidden| hidden != 0));
        let expected: Vec<_> = mesh.diagonals.iter().flat_map(|&h| [h & 0b101, h & 0b011, h & 0b110, 0]).collect();
        let subdivided = mesh.subdivided();
        assert_eq!(subdivided.diagonals, expected);
    }

    #[test]
    fn subdivision_shows_every_edge_of_a_degenerate_triangle() {
        let mut m = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::ZERO], None, vec![Vec2::ZERO; 3], vec![0, 1, 2], "Default").unwrap();
        m.wire_sources = vec![0, 1, 0];
        m.diagonals = vec![0b011];
        let subdivided = m.subdivided();
        subdivided.validate().unwrap();
        assert_eq!(subdivided.diagonals, vec![0; 4]);
        assert_eq!(subdivided.wire_edges(), vec![vec![(0, 3), (3, 5), (0, 5), (1, 3), (1, 4), (3, 4), (4, 5), (2, 4), (2, 5)]]);
    }

    #[test]
    fn subdivision_keeps_degenerate_edges_visible_with_a_shared_second_edge() {
        for degenerate_first in [false, true] {
            let (indices, diagonals, start) =
                if degenerate_first { (vec![0, 1, 2, 1, 2, 3], vec![0b011, 0], 0) } else { (vec![1, 2, 3, 0, 1, 2], vec![0, 0b011], 12) };
            let mut mesh = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X, Vec3::ZERO, Vec3::Y], None, vec![Vec2::ZERO; 4], indices, "Default").unwrap();
            mesh.wire_sources = vec![0, 1, 0, 3];
            mesh.diagonals = diagonals;
            let subdivided = mesh.subdivided();
            subdivided.validate().unwrap();
            let edges = &subdivided.wire_edges()[0];
            let mut expected = std::collections::HashSet::new();
            for t in subdivided.indices[start..start + 12].as_chunks::<3>().0 {
                for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                    expected.insert((a.min(b), a.max(b)));
                }
            }
            assert_eq!(expected.len(), 9);
            assert!(expected.iter().all(|edge| edges.contains(edge)), "missing degenerate edges with degenerate_first={degenerate_first}: {edges:?}");
        }
    }

    #[test]
    fn subdivision_keeps_diagonal_marks_outside_submesh_ranges() {
        let mut mesh = quad();
        mesh.wire_sources = vec![0, 1, 2, 3];
        mesh.diagonals = vec![0b100, 0b001];
        mesh.submeshes[0].count = 0;
        mesh.validate().unwrap();
        let subdivided = mesh.subdivided();
        subdivided.validate().unwrap();
        assert_eq!(subdivided.diagonals, vec![0b100, 0, 0b100, 0, 0b001, 0b001, 0, 0]);
    }

    #[test]
    fn subdivision_keeps_diagonal_marks_across_material_regrouping() {
        let mut mesh = quad();
        mesh.wire_sources = vec![0, 1, 2, 3];
        mesh.diagonals = vec![0b100, 0b001];
        mesh.materials.push("Other".into());
        mesh.submeshes[0].count = 3;
        mesh.submeshes.push(SubMesh { name: "Other".into(), material: 1, start: 3, count: 3 });
        mesh.validate().unwrap();
        let mut subdivided = mesh.subdivided();
        subdivided.validate().unwrap();
        let midpoint = subdivided.indices[2];
        for (triangle, mark) in [(0, 0b100), (2, 0b100), (4, 0b001), (5, 0b001)] {
            assert_ne!(subdivided.diagonals[triangle] & mark, 0);
        }
        let edges = subdivided.wire_edges();
        for (material, endpoint) in [(0, 0_u32), (0, 2), (1, 0), (1, 2)] {
            assert!(edges[material].contains(&(endpoint.min(midpoint), endpoint.max(midpoint))));
        }
        for submesh in &mut subdivided.submeshes {
            submesh.material = 0;
        }
        subdivided.validate().unwrap();
        let edges = &subdivided.wire_edges()[0];
        for endpoint in [0_u32, 2] {
            assert!(!edges.contains(&(endpoint.min(midpoint), endpoint.max(midpoint))));
        }
    }

    #[test]
    fn subdivision_keeps_split_diagonal_twins_in_their_material() {
        let mut mesh = quad();
        mesh.diagonals = vec![0b100, 0b001];
        mesh.try_flat_normals().unwrap();
        let expected = mesh.subdivided().wire_edges()[0].clone();
        mesh.indices.extend_from_slice(&[0, 4, 3]);
        mesh.diagonals.push(0b011);
        mesh.materials.push("Other".into());
        mesh.submeshes.push(SubMesh { name: "Other".into(), material: 1, start: 6, count: 3 });
        mesh.validate().unwrap();
        assert_eq!(mesh.wire_edges()[0].len(), 4);
        let subdivided = mesh.subdivided();
        subdivided.validate().unwrap();
        assert_eq!(subdivided.wire_edges()[0], expected);
    }

    #[test]
    fn subdivision_keeps_split_diagonal_twins_with_a_coincident_edge_in_the_same_material() {
        let mut mesh = quad();
        mesh.diagonals = vec![0b100, 0b001];
        mesh.try_flat_normals().unwrap();
        mesh.indices.extend_from_slice(&[0, 4, 3]);
        mesh.diagonals.push(0b011);
        mesh.submeshes[0].count += 3;
        mesh.validate().unwrap();
        assert!(!mesh.wire_edges()[0].contains(&(3, 4)));
        let subdivided = mesh.subdivided();
        subdivided.validate().unwrap();
        let edges = &subdivided.wire_edges()[0];
        for (start, endpoints) in [(0, [0_u32, 2]), (12, [3, 4]), (24, [0, 4])] {
            let midpoint = subdivided.indices[start + if start == 0 { 2 } else { 1 }];
            for endpoint in endpoints {
                assert!(!edges.contains(&(endpoint.min(midpoint), endpoint.max(midpoint))));
            }
        }
    }

    #[test]
    fn subdivision_keeps_unpaired_collapsed_hidden_edge_halves_visible() {
        for indices in [vec![0, 1, 2], vec![0, 0, 2]] {
            let mut mesh = Mesh::from_parts(vec![Vec3::ZERO, Vec3::ZERO, Vec3::X], None, vec![Vec2::ZERO; 3], indices, "Default").unwrap();
            mesh.wire_sources = vec![0, 0, 2];
            mesh.diagonals = vec![0b001];
            assert!(mesh.wire_edges()[0].contains(&(mesh.indices[0], mesh.indices[1])));
            let subdivided = mesh.subdivided();
            subdivided.validate().unwrap();
            let midpoint = subdivided.indices[1];
            let edges = &subdivided.wire_edges()[0];
            for endpoint in [mesh.indices[0], mesh.indices[1]] {
                assert!(edges.contains(&(endpoint.min(midpoint), endpoint.max(midpoint))));
            }
        }
    }

    #[test]
    fn subdivision_drops_empty_or_invalid_wire_sources() {
        for sources in [vec![], vec![0, 1], vec![0, 1, 2, 3, 0], vec![0, 1, 2, 4], vec![0, 1, 2, u32::MAX]] {
            let mut mesh = quad();
            mesh.wire_sources = sources;
            let subdivided = mesh.subdivided();
            assert!(subdivided.wire_sources.is_empty());
            subdivided.validate().unwrap();
        }
    }

    #[test]
    fn subdivision_keeps_visible_diagonal_halves_with_implicit_sources() {
        let mut mesh = Mesh::from_parts(vec![Vec3::ZERO, Vec3::X], None, vec![Vec2::ZERO; 2], vec![0, 1, 0], "Default").unwrap();
        mesh.diagonals = vec![0b011];
        assert!(mesh.wire_sources.is_empty());
        assert!(mesh.wire_edges()[0].contains(&(0, 1)));
        let subdivided = mesh.subdivided();
        assert!(subdivided.wire_sources.is_empty());
        let midpoint = subdivided.indices[1];
        let edges = &subdivided.wire_edges()[0];
        for endpoint in [0, 1] {
            assert!(edges.contains(&(endpoint.min(midpoint), endpoint.max(midpoint))));
        }
    }

    #[test]
    fn subdivision_uses_midpoint_indices_as_sources_without_diagonal_marks() {
        for diagonals in [vec![], vec![0; 2]] {
            let mut mesh = quad();
            mesh.try_flat_normals().unwrap();
            mesh.diagonals = diagonals;
            let subdivided = mesh.subdivided();
            assert!(subdivided.positions.len() > mesh.positions.len());
            assert_eq!(subdivided.wire_sources.len(), subdivided.positions.len());
            for (index, &source) in subdivided.wire_sources.iter().enumerate().skip(mesh.positions.len()) {
                assert_eq!(source as usize, index);
            }
        }
    }

    #[test]
    fn subdivision_keeps_uv_seams_when_midpoint_uvs_round_together() {
        let mut mesh = quad();
        mesh.diagonals = vec![0b100, 0b001];
        mesh.try_flat_normals().unwrap();
        mesh.uvs[0] = Vec2::X;
        mesh.uvs[2] = Vec2::ZERO;
        mesh.uvs[3] = Vec2::X;
        mesh.uvs[4] = Vec2::new(1e-8, 0.0);
        assert_eq!(mesh.wire_edges()[0].len(), 6);
        let subdivided = mesh.subdivided();
        subdivided.validate().unwrap();
        let (left, right) = (subdivided.indices[2], subdivided.indices[13]);
        assert_eq!(subdivided.uvs[left as usize], subdivided.uvs[right as usize]);
        let edges = &subdivided.wire_edges()[0];
        for (a, b) in [(0, left), (2, left), (3, right), (4, right)] {
            assert!(edges.contains(&(a.min(b), a.max(b))), "missing seam half ({a}, {b}): {edges:?}");
        }
    }

    #[test]
    fn wire_edges_keep_coincident_disconnected_polygon_seams() {
        let quad = quad();
        let source = [0, 1, 2, 0, 2, 3];
        let mut seam = Mesh::from_parts(
            source.iter().map(|&v| quad.positions[v]).collect(),
            None,
            source.iter().map(|&v| quad.uvs[v]).collect(),
            (0..6).collect(),
            "Default",
        )
        .unwrap();
        seam.diagonals = vec![0b100, 0b001];
        seam.uvs[3] = Vec2::new(0.9, 0.9);
        let mut mesh = seam.clone();
        mesh.append(&seam);
        mesh.materials.truncate(1);
        for submesh in &mut mesh.submeshes {
            submesh.material = 0;
        }
        let expected = vec![vec![(0, 1), (1, 2), (0, 2), (3, 4), (4, 5), (3, 5), (6, 7), (7, 8), (6, 8), (9, 10), (10, 11), (9, 11)]];
        assert_eq!(mesh.wire_edges(), expected);
        for _ in 0..2 {
            mesh.try_flat_normals().unwrap();
            assert_eq!(mesh.wire_edges(), expected);
        }
    }

    #[test]
    fn wire_edges_preserve_source_edges_through_append_and_subdivision() {
        let mut quad = quad();
        quad.diagonals = vec![0b100, 0b001];
        let mut flat = quad.clone();
        flat.try_flat_normals().unwrap();
        for (mut mesh, other) in [(quad.clone(), flat.clone()), (flat.clone(), quad), (flat.clone(), flat)] {
            mesh.append(&other);
            mesh.materials.truncate(1);
            for submesh in &mut mesh.submeshes {
                submesh.material = 0;
            }
            assert_eq!(mesh.wire_edges()[0].len(), 8);
            mesh.try_flat_normals().unwrap();
            assert_eq!(mesh.wire_edges()[0].len(), 8);
            let mut subdivided = mesh.subdivided();
            assert_eq!(subdivided.wire_edges()[0].len(), 28);
            subdivided.try_flat_normals().unwrap();
            assert_eq!(subdivided.wire_edges()[0].len(), 40);
        }
    }

    #[test]
    fn subdivided_keeps_split_diagonals_hidden() {
        let mut quad = quad();
        quad.diagonals = vec![0b100, 0b001];
        let expected_count = quad.subdivided().wire_edges()[0].len();
        quad.try_flat_normals().unwrap();
        let subdivided = quad.subdivided();
        subdivided.validate().unwrap();
        let edges = &subdivided.wire_edges()[0];
        let on_diagonal = |p: Vec3| p.z == 0.0 && p.x == p.y && (0.0..=1.0).contains(&p.x);
        assert!(edges.iter().all(|&(a, b)| !on_diagonal(subdivided.positions[a as usize]) || !on_diagonal(subdivided.positions[b as usize])));
        assert_eq!(edges.len(), expected_count);
    }

    #[test]
    fn subdivision_matches_midpoint_sources_only_on_marked_edges() {
        let mesh = Mesh {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::ZERO, Vec3::X, Vec3::Y],
            uvs: vec![Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO, Vec2::X, Vec2::Y],
            indices: vec![0, 1, 2, 0, 1, 2, 3, 4, 5],
            wire_sources: vec![0, 1, 2, 0, 1, 2],
            diagonals: vec![0, 0b001, 0b001],
            materials: vec!["Default".into()],
            submeshes: vec![SubMesh { name: "Default".into(), material: 0, start: 0, count: 9 }],
            ..Mesh::default()
        };
        let subdivided = mesh.subdivided();
        let first_marked = subdivided.indices[1];
        let second_marked = subdivided.indices[25];
        assert_eq!(first_marked, subdivided.indices[13]);
        assert_eq!(subdivided.wire_source(first_marked), subdivided.wire_source(second_marked));
        for offset in [2, 5, 26, 29] {
            let midpoint = subdivided.indices[offset];
            assert_eq!(subdivided.wire_source(midpoint), midpoint);
        }
        let mut expected = subdivided.clone();
        for (first, second) in [(2, 26), (5, 29)] {
            expected.wire_sources[subdivided.indices[second] as usize] = subdivided.indices[first];
        }
        assert_eq!(subdivided.wire_edges(), expected.wire_edges());
    }

    #[test]
    fn wire_sources_reject_out_of_range_ids() {
        for source in [4, u32::MAX] {
            let mut mesh = quad();
            mesh.wire_sources = vec![0, 1, 2, source];
            let before = mesh.clone();
            assert!(matches!(mesh.validate(), Err(GeomError::Invalid(_))));
            assert!(matches!(mesh.try_flat_normals(), Err(GeomError::Invalid(_))));
            assert_eq!(mesh, before);
        }
    }

    #[test]
    fn append_preserves_destination_wire_sources_and_falls_back_for_invalid_other_sources() {
        let sources = [Vec::new(), vec![0, 1, 2, 3], vec![0, 0, 4, 3], vec![2, 1, u32::MAX, 3], vec![2, 1], vec![0, 1, 2, 3, 0]];
        for destination_sources in &sources {
            for other_sources in &sources {
                let mut mesh = quad();
                mesh.wire_sources = destination_sources.clone();
                let valid_destination = mesh.validate().is_ok();
                let mut other = quad();
                other.wire_sources = other_sources.clone();
                let before = other.clone();
                let base = mesh.vertex_count() as u32;
                mesh.append(&other);
                if valid_destination {
                    mesh.validate().unwrap();
                }
                if destination_sources.is_empty() && other_sources.is_empty() {
                    assert!(mesh.wire_sources.is_empty());
                } else {
                    let mut expected = if destination_sources.is_empty() { (0..base).collect() } else { destination_sources.clone() };
                    expected.extend([base, base + 1, base + 2, base + 3]);
                    assert_eq!(mesh.wire_sources, expected);
                }
                assert_eq!(other, before);
            }
        }
    }

    #[test]
    fn wire_edges_preserve_bounded_source_ids_through_append_and_subdivision() {
        let mut quad = quad();
        quad.diagonals = vec![0b100, 0b001];
        let mut flat = quad.clone();
        flat.try_flat_normals().unwrap();
        let mut sparse = flat.clone();
        let source_ids = [5, 0, 4, 2];
        for source in &mut sparse.wire_sources {
            *source = source_ids[*source as usize];
        }
        sparse.validate().unwrap();
        assert_eq!(sparse.wire_edges(), flat.wire_edges());
        let subdivided = sparse.subdivided();
        subdivided.validate().unwrap();
        assert_eq!(subdivided.diagonals.len(), subdivided.triangle_count());
        assert_eq!(subdivided.wire_sources.len(), subdivided.positions.len());
        assert_eq!(subdivided.wire_edges(), flat.subdivided().wire_edges());

        for (left_split, right_split) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut actual = if left_split { sparse.clone() } else { quad.clone() };
            let other = if right_split { &sparse } else { &quad };
            let base = actual.positions.len();
            let sources = (0..base as u32).map(|index| actual.wire_source(index)).collect::<Vec<_>>();
            actual.append(other);
            actual.validate().unwrap();
            assert_eq!((0..base as u32).map(|index| actual.wire_source(index)).collect::<Vec<_>>(), sources);
            for index in 0..other.positions.len() as u32 {
                assert_eq!(actual.wire_source(base as u32 + index), base as u32 + other.wire_source(index));
            }

            let mut expected = if left_split { flat.clone() } else { quad.clone() };
            expected.append(if right_split { &flat } else { &quad });
            for mesh in [&mut actual, &mut expected] {
                mesh.materials.truncate(1);
                for submesh in &mut mesh.submeshes {
                    submesh.material = 0;
                }
            }
            assert_eq!(actual.wire_edges(), expected.wire_edges());
            let subdivided = actual.subdivided();
            subdivided.validate().unwrap();
            assert_eq!(subdivided.wire_edges(), expected.subdivided().wire_edges());
        }
    }

    #[test]
    fn uv_seams_are_where_the_uv_layout_splits() {
        let mesh = quad();
        assert_eq!(mesh.uv_seam_edges(), vec![Vec::<(u32, u32)>::new()], "one UV island has no seam");

        // Vertex 4 copies vertex 0's position with another UV: the diagonal (0, 2) / (4, 2) is cut
        let mut seam = mesh.clone();
        seam.positions.push(seam.positions[0]);
        seam.normals.push(seam.normals[0]);
        seam.tangents.push(seam.tangents[0]);
        seam.uvs.push(Vec2::new(0.9, 0.9));
        seam.indices[3] = 4;
        assert_eq!(seam.uv_seam_edges(), vec![vec![(0, 2), (2, 4)]]);

        // The same split with the same UV is a hard edge, not a seam
        let mut hard = seam.clone();
        hard.uvs[4] = hard.uvs[0];
        assert_eq!(hard.uv_seam_edges(), vec![Vec::<(u32, u32)>::new()]);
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
        assert_eq!(mesh.uv_seam_edges(), vec![vec![(0, 2), (2, 4)]]);
    }

    #[test]
    fn uv_seams_skip_edges_between_vertices_at_one_position() {
        let (segments, rings) = (3, 2);
        let mesh = crate::primitives::sphere(1.0, segments, rings);
        let seams = mesh.uv_seam_edges();
        assert!(
            seams[0].iter().all(|&(from, to)| mesh.positions[from as usize] != mesh.positions[to as usize]),
            "zero-length seam edges at a pole: {seams:?}"
        );
        // Only the meridian where u = 0 meets u = 1 is a seam: columns 0 and 3, with the collapsed pole triangles
        assert_eq!(seams, vec![vec![(0, 4), (2, 7), (3, 7), (4, 8), (4, 9), (7, 11)]]);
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

        assert_eq!(mesh.uv_seam_edges(), vec![vec![(0, 2)], vec![(2, 4)]]);
        mesh.uvs[4] = mesh.uvs[0];
        assert_eq!(mesh.uv_seam_edges(), vec![Vec::<(u32, u32)>::new(); 2], "a material boundary alone is not a UV seam");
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
        m.map_material_uvs(1, |uv| uv + Vec2::X);
        m.validate().unwrap();
        assert_eq!(m.vertex_count(), 6, "the two shared vertices are split");
        assert_eq!(&m.indices[..3], &before.indices[..3]);
        for k in 0..3 {
            let (old, new) = (before.indices[k] as usize, m.indices[k] as usize);
            assert_eq!(m.uvs[new], before.uvs[old], "material a keeps its UVs");
            let (old, new) = (before.indices[3 + k] as usize, m.indices[3 + k] as usize);
            assert_eq!((m.uvs[new], m.positions[new]), (before.uvs[old] + Vec2::X, before.positions[old]));
        }
        assert_eq!(m.uv_tiles(1).into_iter().collect::<Vec<_>>(), vec![(1, 0)]);
        assert_eq!(m.uv_tiles(0).into_iter().collect::<Vec<_>>(), vec![(0, 0)]);
    }

    /// A cube from -1 to 1: eight shared corners (bit 0 of the index is +X, bit 1 +Y, bit 2 +Z)
    /// and two triangles per face, counterclockwise seen from outside.
    fn cube_corners() -> (Vec<Vec3>, Vec<u32>) {
        let positions = (0..8u32).map(|i| Vec3::from_array([0, 1, 2].map(|axis| if i >> axis & 1 == 1 { 1.0 } else { -1.0 }))).collect();
        let quads = [[0, 4, 6, 2], [1, 3, 7, 5], [0, 1, 5, 4], [2, 6, 7, 3], [0, 2, 3, 1], [4, 5, 7, 6]];
        (positions, quads.iter().flat_map(|[a, b, c, d]| [*a, *b, *c, *a, *c, *d]).collect())
    }

    fn flat(positions: &[Vec3], indices: &[u32]) -> crate::FlatNormals {
        crate::flat_normals(positions, indices).unwrap()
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
            let center = corners.iter().map(|&v| positions[v as usize]).sum::<Vec3>() / 3.0;
            let axis = (0..3).max_by(|&a, &b| center[a].abs().total_cmp(&center[b].abs())).unwrap();
            let mut face = Vec3::ZERO;
            face[axis] = center[axis].signum();
            assert_eq!(*n, face, "corner {k}");
        }
    }

    #[test]
    fn a_zero_area_flat_triangle_gets_z_and_makes_no_nan() {
        // A unit square in the YZ plane facing +X, a triangle along its edge from vertex 0 through
        // vertex 1 to vertex 4, and a triangle with a repeated corner.
        let positions = [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 1.0], [0.0, 0.0, 1.0], [0.0, 2.0, 0.0]].map(Vec3::from_array);
        let f = flat(&positions, &[0, 1, 2, 0, 2, 3, 0, 1, 4, 2, 2, 3]);
        let expected = [Vec3::X; 6].into_iter().chain([Vec3::Z; 6]).collect::<Vec<_>>();
        assert_eq!(f.normals, expected);
    }

    #[test]
    fn flat_normals_of_an_empty_mesh_are_empty() {
        assert_eq!(
            crate::flat_normals(&[], &[]).unwrap(),
            crate::FlatNormals { positions: vec![], normals: vec![], indices: vec![], source: vec![] }
        );
        // A vertex without triangles is left out.
        assert!(crate::flat_normals(&[Vec3::new(1.0, 2.0, 3.0)], &[]).unwrap().positions.is_empty());
        let mut m = Mesh::default();
        m.try_flat_normals().unwrap();
        assert_eq!(m, Mesh::default());
    }

    #[test]
    fn flat_normals_reject_bad_indices_and_non_finite_positions() {
        let good = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]].map(Vec3::from_array);
        let nan = [[0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], [0.0, 1.0, 0.0]].map(Vec3::from_array);
        let infinite = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, f32::INFINITY, 0.0]].map(Vec3::from_array);
        let malformed: [(&[Vec3], &[u32]); 5] =
            [(&good, &[0, 1, 3]), (&good, &[0, 1, 2, 0]), (&good, &[0, 1, 2, 2, 1]), (&nan, &[0, 1, 2]), (&infinite, &[0, 1, 2])];
        for (positions, indices) in malformed {
            assert!(matches!(crate::flat_normals(positions, indices), Err(GeomError::Invalid(_))), "{positions:?} {indices:?}");
            let mut m = Mesh { positions: positions.to_vec(), normals: vec![Vec3::X; 3], indices: indices.to_vec(), ..Mesh::default() };
            // Debug output compares NaN positions too.
            let before = format!("{m:?}");
            assert!(matches!(m.try_flat_normals(), Err(GeomError::Invalid(_))), "{positions:?} {indices:?}");
            assert_eq!(format!("{m:?}"), before);
        }
    }

    #[test]
    fn flat_normals_reject_malformed_indices_and_unreferenced_non_finite_positions() {
        // An index buffer malformed only at its end, and a non-finite position no triangle uses.
        let positions = vec![Vec3::ONE; 4];
        let mut indices = vec![0, 1, 2];
        indices.push(0);
        assert!(matches!(crate::flat_normals(&positions, &indices), Err(GeomError::Invalid(m)) if m.contains("multiple of 3")));
        indices.extend([0, 4]);
        assert!(matches!(crate::flat_normals(&positions, &indices), Err(GeomError::Invalid(m)) if m.contains("out of range")));
        let mut far = positions.clone();
        far[3].x = f32::NAN;
        assert!(matches!(crate::flat_normals(&far, &indices[..3]), Err(GeomError::Invalid(m)) if m.contains("non-finite")));
        let mut unreferenced = Mesh { positions: far, indices: indices[..3].to_vec(), ..Mesh::default() };
        // NaN is not equal to itself, so the mesh is compared by its printed form.
        let unchanged = format!("{unreferenced:?}");
        assert!(matches!(unreferenced.try_flat_normals(), Err(GeomError::Invalid(m)) if m.contains("non-finite")));
        assert_eq!(format!("{unreferenced:?}"), unchanged);
        let mut m = Mesh { positions, indices, ..Mesh::default() };
        let before = m.clone();
        assert!(matches!(m.try_flat_normals(), Err(GeomError::Invalid(_))));
        assert_eq!(m, before);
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
        m.try_flat_normals().unwrap();
        m.validate().unwrap();
        assert_eq!(m.indices, (0..6).collect::<Vec<u32>>());
        for (k, s) in [0, 1, 2, 0, 2, 3].into_iter().enumerate() {
            assert_eq!((m.positions[k], m.uvs[k], m.colors[k], m.normals[k]), (before.positions[s], before.uvs[s], before.colors[s], Vec3::Z));
            assert!((m.tangents[k] - quad().tangents[s]).length() < 1e-4, "{:?}", m.tangents[k]);
        }
        assert_eq!((&m.submeshes, &m.materials, &m.diagonals), (&before.submeshes, &before.materials, &before.diagonals));
        // A mesh without tangents, UVs or colors gets none.
        let mut bare = Mesh { positions: before.positions.clone(), indices: before.indices.clone(), ..Mesh::default() };
        bare.try_flat_normals().unwrap();
        assert_eq!((bare.normals.len(), bare.uvs.len(), bare.colors.len(), bare.tangents.len()), (6, 0, 0, 0));
        // A mesh with tangents and no UVs keeps tangents and gets no UVs.
        let mut no_uvs = Mesh { uvs: Vec::new(), ..before };
        no_uvs.try_flat_normals().unwrap();
        assert_eq!((no_uvs.uvs.len(), no_uvs.tangents.len()), (0, 6));
    }

    #[test]
    fn flat_normals_reject_short_or_non_finite_vertex_data() {
        let changes: [fn(&mut Mesh); 4] =
            [|m| m.uvs.truncate(3), |m| m.colors = vec![Vec4::ONE; 2], |m| m.tangents.truncate(3), |m| m.uvs[0].x = f32::NAN];
        for (k, change) in changes.into_iter().enumerate() {
            let mut m = quad();
            change(&mut m);
            let before = format!("{m:?}");
            assert!(matches!(m.try_flat_normals(), Err(GeomError::Invalid(_))), "change {k}");
            assert_eq!(format!("{m:?}"), before, "change {k}");
        }
    }

    #[test]
    fn flat_normals_preserve_sources_that_fit_after_dropping_vertices() {
        for unused_vertex in [false, true] {
            for explicit_sources in [false, true] {
                let mut m = quad();
                m.indices = vec![2, 1, 0, 2, 0, 3];
                if unused_vertex {
                    m.positions.push(Vec3::ZERO);
                    m.normals.push(Vec3::Z);
                    m.uvs.push(Vec2::ZERO);
                    m.tangents.push(Vec4::new(1.0, 0.0, 0.0, 1.0));
                }
                if explicit_sources {
                    m.wire_sources = vec![3, 2, 1, 0];
                    if unused_vertex {
                        m.wire_sources.push(4);
                    }
                }
                let expected: Vec<u32> = m.indices.iter().map(|&index| m.wire_source(index)).collect();
                m.try_flat_normals().unwrap();
                m.validate().unwrap();
                assert_eq!(m.wire_sources, expected);
            }
        }
    }

    #[test]
    fn flat_normals_renumber_sources_after_dropping_unused_vertices() {
        for explicit_sources in [false, true] {
            let mut positions = vec![Vec3::ZERO; 7];
            positions.extend(quad().positions);
            let mut m = Mesh::from_parts(positions, None, Vec::new(), vec![7, 8, 9, 7, 9, 10], "Default").unwrap();
            m.diagonals = vec![0b100, 0b001];
            if explicit_sources {
                m.wire_sources = vec![0, 1, 2, 3, 4, 5, 6, 10, 8, 9, 7];
            }
            m.validate().unwrap();
            m.try_flat_normals().unwrap();
            m.validate().unwrap();
            assert_eq!(m.wire_sources, vec![0, 1, 2, 0, 2, 3]);
            assert_eq!(m.wire_edges(), vec![vec![(0, 1), (1, 2), (4, 5), (3, 5)]]);
        }
    }

    #[test]
    fn flat_normals_keep_polygon_diagonals_hidden_in_wireframes() {
        let mut m = quad();
        m.diagonals = vec![0b100, 0b001];
        assert_eq!(m.wire_edges()[0].len(), 4);
        m.try_flat_normals().unwrap();
        // Vertices 3 and 4 copy the diagonal's corners 0 and 2; the four sides are drawn once each.
        assert_eq!(m.wire_edges(), vec![vec![(0, 1), (1, 2), (4, 5), (3, 5)]]);
        // A diagonal whose copies have other UVs on one side is a seam and is drawn on both sides.
        let mut seam = m.clone();
        seam.uvs[3] = Vec2::new(0.9, 0.9);
        assert_eq!(seam.wire_edges(), vec![vec![(0, 1), (1, 2), (0, 2), (3, 4), (4, 5), (3, 5)]]);
        // A drawn edge of another triangle is no twin: only the first triangle hides the edge.
        let mut lone = m.clone();
        lone.diagonals = vec![0b100, 0];
        assert_eq!(lone.wire_edges()[0].len(), 6);
    }

    #[test]
    fn flat_normals_keep_a_short_side_next_to_far_corners() {
        // The edges from the first corner both round to (-2^80, -2^80, 0) in f64.
        let far = 2.0f32.powi(80);
        let positions = [Vec3::new(far, far, 0.0), Vec3::ZERO, Vec3::Y];
        for indices in [[0, 1, 2], [1, 2, 0], [2, 0, 1]] {
            assert_eq!(flat(&positions, &indices).normals, vec![Vec3::NEG_Z; 3], "{indices:?}");
        }
    }

    #[test]
    fn flat_normals_keep_terms_that_differences_of_corners_lose() {
        // Every difference of two corners rounds in f64 to a multiple of (1, 1, 0), so the edges
        // from any corner are parallel. The exact cross product is (0, 0, -1 + 2^-80).
        let far = 2.0f32.powi(80);
        let positions = [[far, far, 0.0], [far.recip(), 0.0, 0.0], [1.0, 1.0, 0.0]];
        for indices in [[0, 1, 2], [1, 2, 0], [2, 0, 1]] {
            assert_eq!(flat(&positions.map(Vec3::from_array), &indices).normals, vec![Vec3::NEG_Z; 3], "{indices:?}");
        }
        // The same triangle turned so that its normal is -X and then -Y.
        let turned = |f: fn([f32; 3]) -> [f32; 3]| positions.map(|p| Vec3::from_array(f(p)));
        assert_eq!(flat(&turned(|[x, y, z]| [z, x, y]), &[0, 1, 2]).normals, vec![Vec3::NEG_X; 3]);
        assert_eq!(flat(&turned(|[x, y, z]| [y, z, x]), &[0, 1, 2]).normals, vec![Vec3::NEG_Y; 3]);
    }
}
