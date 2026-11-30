//! Bounding volume hierarchy over a mesh's triangles: closest-hit and any-hit ray casts, and
//! box queries (used by picking, baking and brush stamps).
//!
//! Triangles with a non-finite corner are left out, and a query with a non-finite origin,
//! direction or point, a zero direction, a NaN distance or a NaN box finds nothing.

use glam::{DVec3, Vec3, Vec3A};

use crate::Mesh;

#[derive(Clone, Copy, Debug)]
struct Node {
    lo: Vec3A,
    hi: Vec3A,
    /// Leaf: first triangle in `order`; inner: index of the left child (right = left + 1).
    first: u32,
    /// Triangles in a leaf; 0 for inner nodes.
    count: u32,
}

/// A ray hit: distance, triangle and barycentrics (weights of vertices 1 and 2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub t: f32,
    pub tri: u32,
    pub u: f32,
    pub v: f32,
}

#[derive(Clone, Debug)]
pub struct Bvh {
    nodes: Vec<Node>,
    /// Triangle vertices in BVH order.
    tris: Vec<[Vec3; 3]>,
    /// Original triangle index of each entry in `tris`.
    order: Vec<u32>,
}

const LEAF: usize = 4;

/// Most triangles one tree holds: its node indices (up to twice the triangle count) are `u32`.
pub const MAX_BVH_TRIANGLES: usize = (u32::MAX / 2) as usize;

/// Traversal stack of (node, entry distance): inline for typical depths (no allocation per
/// ray), spilling to the heap for degenerate trees.
struct Stack {
    inline: [(u32, f32); 64],
    len: usize,
    spill: Vec<(u32, f32)>,
}

impl Default for Stack {
    fn default() -> Self {
        Stack { inline: [(0, 0.0); 64], len: 0, spill: Vec::new() }
    }
}

impl Stack {
    fn push(&mut self, v: (u32, f32)) {
        match self.inline.get_mut(self.len) {
            Some(slot) if self.spill.is_empty() => {
                *slot = v;
                self.len += 1;
            }
            _ => self.spill.push(v),
        }
    }

    fn pop(&mut self) -> Option<(u32, f32)> {
        self.spill.pop().or_else(|| {
            self.len = self.len.checked_sub(1)?;
            self.inline.get(self.len).copied()
        })
    }
}
const BINS: usize = 12;

fn grow(lo: &mut Vec3, hi: &mut Vec3, p: Vec3) {
    *lo = lo.min(p);
    *hi = hi.max(p);
}

fn area(lo: Vec3, hi: Vec3) -> f32 {
    let d = (hi - lo).max(Vec3::ZERO);
    d.x * d.y + d.y * d.z + d.z * d.x
}

/// The centroid of a triangle; thirds first when the sum would overflow.
fn centroid(t: &[Vec3; 3]) -> Vec3 {
    let c = (t[0] + t[1] + t[2]) / 3.0;
    if c.is_finite() { c } else { t[0] / 3.0 + t[1] / 3.0 + t[2] / 3.0 }
}

impl Bvh {
    /// The tree over a mesh's triangles. Triangles with a non-finite corner or an index out of
    /// range are left out, as is every triangle past [`MAX_BVH_TRIANGLES`].
    pub fn new(mesh: &Mesh) -> Bvh {
        let triangle_count = mesh.triangle_count().min(MAX_BVH_TRIANGLES);
        let mut tris = Vec::with_capacity(triangle_count);
        let mut ids: Vec<u32> = Vec::with_capacity(triangle_count);

        for triangle in 0..triangle_count {
            let Some([a, b, c]) = mesh.tri(triangle) else { continue };
            let (Some(a), Some(b), Some(c)) = (mesh.positions.get(a), mesh.positions.get(b), mesh.positions.get(c)) else { continue };
            if a.is_finite() && b.is_finite() && c.is_finite() {
                tris.push([*a, *b, *c]);
                ids.push(triangle as u32);
            }
        }

        if tris.is_empty() {
            return Bvh { nodes: Vec::new(), tris, order: ids };
        }

        let mut order: Vec<u32> = (0..tris.len() as u32).collect();
        let centroids: Vec<Vec3> = tris.iter().map(centroid).collect();

        let mut nodes = vec![Node { lo: Vec3A::ZERO, hi: Vec3A::ZERO, first: 0, count: tris.len() as u32 }];
        let mut stack = vec![0usize];

        while let Some(node_index) = stack.pop() {
            let Node { first, count, .. } = nodes[node_index];
            let (start, count) = (first as usize, count as usize);
            let (mut bounds_min, mut bounds_max) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
            let (mut centroid_min, mut centroid_max) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));

            for &triangle in &order[start..start + count] {
                for position in tris[triangle as usize] {
                    grow(&mut bounds_min, &mut bounds_max, position);
                }
                grow(&mut centroid_min, &mut centroid_max, centroids[triangle as usize]);
            }

            nodes[node_index].lo = bounds_min.into();
            nodes[node_index].hi = bounds_max.into();

            if count <= LEAF {
                continue;
            }

            let centroid_extent = centroid_max - centroid_min;
            let bin_of = |triangle: u32, axis: usize| {
                let offset = centroids[triangle as usize][axis] - centroid_min[axis];
                ((offset / centroid_extent[axis] * BINS as f32) as usize).min(BINS - 1)
            };

            // Reuse each triangle's bounds across all three axes
            let mut axis_bins = [[(0u32, Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)); BINS]; 3];

            for &triangle in &order[start..start + count] {
                let [a, b, c] = tris[triangle as usize];
                let (triangle_min, triangle_max) = (a.min(b).min(c), a.max(b).max(c));

                for axis in 0..3 {
                    if centroid_extent[axis] <= 1e-12 {
                        continue;
                    }

                    let bin = &mut axis_bins[axis][bin_of(triangle, axis)];
                    bin.0 += 1;
                    bin.1 = bin.1.min(triangle_min);
                    bin.2 = bin.2.max(triangle_max);
                }
            }

            let mut best_axis = 0;
            let mut best_split = 0;
            let mut best_cost = f32::MAX;

            for axis in 0..3 {
                if centroid_extent[axis] <= 1e-12 {
                    continue;
                }

                let bins = axis_bins[axis];

                // Cache right bounds once and advance the left bounds per split
                let mut suffix = bins;
                for i in (0..BINS - 1).rev() {
                    suffix[i] = (suffix[i].0 + suffix[i + 1].0, suffix[i].1.min(suffix[i + 1].1), suffix[i].2.max(suffix[i + 1].2));
                }

                let (mut left_count, mut left_min, mut left_max) = (0u32, Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));

                for split in 1..BINS {
                    let bin = bins[split - 1];
                    left_count += bin.0;
                    left_min = left_min.min(bin.1);
                    left_max = left_max.max(bin.2);

                    let (right_count, right_min, right_max) = suffix[split];
                    if left_count == 0 || right_count == 0 {
                        continue;
                    }

                    let cost = left_count as f32 * area(left_min, left_max) + right_count as f32 * area(right_min, right_max);
                    if cost < best_cost {
                        best_cost = cost;
                        best_axis = axis;
                        best_split = split;
                    }
                }
            }

            let node_order = &mut order[start..start + count];
            let left_count = if best_split == 0 || best_cost >= count as f32 * area(bounds_min, bounds_max) {
                // Split by count when SAH cannot help, including tied centroids
                let axis = if centroid_extent.x >= centroid_extent.y && centroid_extent.x >= centroid_extent.z {
                    0
                } else if centroid_extent.y >= centroid_extent.z {
                    1
                } else {
                    2
                };

                let mid = count / 2;
                node_order.select_nth_unstable_by(mid, |&a, &b| centroids[a as usize][axis].total_cmp(&centroids[b as usize][axis]));
                mid
            } else {
                let mut left_count = 0;

                for i in 0..node_order.len() {
                    if bin_of(node_order[i], best_axis) < best_split {
                        node_order.swap(left_count, i);
                        left_count += 1;
                    }
                }

                left_count
            };

            if left_count == 0 || left_count == count {
                continue;
            }

            let left_child = nodes.len();
            nodes.push(Node { lo: Vec3A::ZERO, hi: Vec3A::ZERO, first, count: left_count as u32 });
            nodes.push(Node { lo: Vec3A::ZERO, hi: Vec3A::ZERO, first: first + left_count as u32, count: (count - left_count) as u32 });

            nodes[node_index].first = left_child as u32;
            nodes[node_index].count = 0;

            stack.push(left_child);
            stack.push(left_child + 1);
        }

        let sorted = order.iter().map(|t| tris[*t as usize]).collect();
        // The triangle indices replace the positions in `order` one by one.
        for t in &mut order {
            *t = ids[*t as usize];
        }
        Bvh { nodes, tris: sorted, order }
    }

    pub fn is_empty(&self) -> bool {
        self.tris.is_empty()
    }

    /// The flattened tree (for GPU traversal), root first: bounds, then for a leaf the range
    /// `first..first + count` of [`Bvh::triangles`], for an inner node (`count` 0) the children
    /// `first` and `first + 1`. A tree without triangles has no nodes.
    pub fn nodes(&self) -> impl ExactSizeIterator<Item = (Vec3, Vec3, u32, u32)> + '_ {
        self.nodes.iter().map(|n| (n.lo.into(), n.hi.into(), n.first, n.count))
    }

    /// Triangle vertices in BVH order, and the original triangle index of each.
    pub fn triangles(&self) -> (&[[Vec3; 3]], &[u32]) {
        (&self.tris, &self.order)
    }

    fn slab(lo: Vec3A, hi: Vec3A, o: Vec3A, inv: DVec3, tmax: f32) -> Option<f32> {
        // The differences are taken in f64: `lo - o` of two finite f32 values can exceed f32::MAX.
        // `inv` is the f64 reciprocal of the direction, since 1 / d overflows f32 for |d| < 2.9e-39.
        let o = o.as_dvec3();
        let t0 = (lo.as_dvec3() - o) * inv;
        let t1 = (hi.as_dvec3() - o) * inv;
        // A ray lying in a slab plane gives 0·∞ = NaN: it is inside that slab, so the axis does
        // not bound the hit.
        let open = t0.is_nan_mask() | t1.is_nan_mask();
        let tn = DVec3::select(open, DVec3::NEG_INFINITY, t0.min(t1)).max_element().max(0.0);
        let tf = DVec3::select(open, DVec3::INFINITY, t0.max(t1)).min_element().min(f64::from(tmax));
        let margin = 4.0 * f64::from(f32::EPSILON) * tn.abs().max(tf.abs()).min(f64::MAX);
        if tn - margin > tf + margin {
            return None;
        }
        // The entry distance is rounded down to f32 so a node is never entered late.
        let entry = (tn - margin).max(0.0);
        let mut t = entry as f32;
        if f64::from(t) > entry {
            t = t.next_down();
        }
        Some(t)
    }

    /// Möller–Trumbore, double sided.
    fn hit_tri(t: &[Vec3; 3], o: Vec3, d: Vec3) -> Option<(f32, f32, f32)> {
        const NEAR: f32 = 1e-4;
        let e1 = t[1] - t[0];
        let e2 = t[2] - t[0];
        let p = d.cross(e2);
        let det = e1.dot(p);
        if !det.is_finite() || det.abs() <= 1e-6 * e1.length() * p.length() {
            return Self::hit_tri_wide(t, o, d);
        }
        let inv = 1.0 / det;
        if !inv.is_finite() {
            return Self::hit_tri_wide(t, o, d);
        }
        let s = o - t[0];
        let u = s.dot(p) * inv;
        let q = s.cross(e1);
        let v = d.dot(q) * inv;
        let w = 1.0 - u - v;
        if !(u.is_finite() && v.is_finite() && w.is_finite()) {
            return Self::hit_tri_wide(t, o, d);
        }
        if u.min(v).min(w) < -NEAR {
            return None;
        }
        if u.min(v).min(w) <= NEAR {
            return Self::hit_tri_wide(t, o, d);
        }
        let tt = e2.dot(q) * inv;
        if !tt.is_finite() {
            return Self::hit_tri_wide(t, o, d);
        }
        (tt > 0.0).then_some((tt, u, v))
    }

    fn hit_tri_wide(t: &[Vec3; 3], o: Vec3, d: Vec3) -> Option<(f32, f32, f32)> {
        const EDGE: f64 = 1e-9;
        let (a, b, c) = (t[0].as_dvec3(), t[1].as_dvec3(), t[2].as_dvec3());
        let (o, d) = (o.as_dvec3(), d.as_dvec3());
        let (e1, e2) = (b - a, c - a);
        let p = d.cross(e2);
        let det = e1.dot(p);
        let products = e1.abs().dot(glam::DVec3::new(
            (d.y * e2.z).abs() + (d.z * e2.y).abs(),
            (d.z * e2.x).abs() + (d.x * e2.z).abs(),
            (d.x * e2.y).abs() + (d.y * e2.x).abs(),
        ));
        if let Some(hit) = Self::hit_tri_wide_fast([a, o, d], [e1, e2, p], det, products) {
            return hit;
        }
        let (e1, e2, s) = (exact_sub(b, a), exact_sub(c, a), exact_sub(o, a));
        let d = [vec![d.x], vec![d.y], vec![d.z]];
        let p = exact_cross(&d, &e2);
        let det = expansion_value(&exact_dot(&e1, &p));
        if det == 0.0 {
            return None;
        }
        let inv = 1.0 / det;
        let u = expansion_value(&exact_dot(&s, &p)) * inv;
        let q = exact_cross(&s, &e1);
        let v = expansion_value(&exact_dot(&d, &q)) * inv;
        if u < -EDGE || v < -EDGE || u + v > 1.0 + EDGE {
            return None;
        }
        let numerator = expansion_value(&exact_dot(&e2, &q));
        if numerator == 0.0 || numerator.is_sign_positive() != inv.is_sign_positive() {
            return None;
        }
        let tt = numerator * inv;
        let distance = tt as f32;
        (distance > 0.0 && distance.is_finite()).then_some((distance, u as f32, v as f32))
    }

    /// The f64 answer of [`Self::hit_tri_wide`], or `None` when its forward error bound leaves an
    /// edge test, the sign of the distance or the f32 rounding of a result in doubt.
    fn hit_tri_wide_fast([a, o, d]: [DVec3; 3], [e1, e2, p]: [DVec3; 3], det: f64, products: f64) -> Option<Option<(f32, f32, f32)>> {
        if products == 0.0 {
            return Some(None);
        }
        const EDGE: f64 = 1e-9;
        let eps = f64::EPSILON;
        let s = o - a;
        let q = s.cross(e1);
        // Magnitudes of the rounded differences and of each cross-product component's terms.
        let (sm, e1m, e2m, dm) = (o.abs() + a.abs(), e1.abs() + eps * e1.abs(), e2.abs() + eps * e2.abs(), d.abs());
        let cross_m = |x: DVec3, y: DVec3| DVec3::new(x.y * y.z + x.z * y.y, x.z * y.x + x.x * y.z, x.x * y.y + x.y * y.x);
        let (pm, qm) = (cross_m(dm, e2m), cross_m(sm, e1m));
        let det_err = 8.0 * eps * products;
        let err = |m: f64| 16.0 * eps * m;
        let (nu, nv, nt) = (s.dot(p), d.dot(q), e2.dot(q));
        let (eu, ev, et) = (err(sm.dot(pm)), err(dm.dot(qm)), err(e2m.dot(qm)));
        let adet = det.abs() - det_err;
        if adet.is_nan() || adet <= 0.0 {
            return None;
        }
        let (u, v) = (nu / det, nv / det);
        let (bu, bv) = ((eu + u.abs() * det_err) / adet, (ev + v.abs() * det_err) / adet);
        if !(bu.is_finite() && bv.is_finite()) {
            return None;
        }
        let clear = |value: f64, bound: f64, edge: f64| value - bound > edge || value + bound < edge;
        if !clear(u, bu, -EDGE) || !clear(v, bv, -EDGE) || !clear(u + v, bu + bv, 1.0 + EDGE) {
            return None;
        }
        if u < -EDGE || v < -EDGE || u + v > 1.0 + EDGE {
            return Some(None);
        }
        if nt.abs() <= et {
            return None;
        }
        if nt.is_sign_positive() != det.is_sign_positive() {
            return Some(None);
        }
        let tt = nt / det;
        let bt = (et + tt.abs() * det_err) / adet;
        // Every value inside a bound rounds to the same f32 as the f64 estimate, so the exact
        // answer does too. The bound is widened by the rounding of the divisions above.
        let settled = |value: f64, bound: f64| {
            let bound = bound + 4.0 * eps * value.abs();
            bound.is_finite() && (value - bound) as f32 == value as f32 && (value + bound) as f32 == value as f32
        };
        if !(settled(tt, bt) && settled(u, bu) && settled(v, bv)) {
            return None;
        }
        let distance = tt as f32;
        Some((distance > 0.0 && distance.is_finite()).then_some((distance, u as f32, v as f32)))
    }

    fn traverse(&self, o: Vec3, d: Vec3, mut tmax: f32, any: bool, filter: &dyn Fn(u32) -> bool) -> Option<Hit> {
        if !o.is_finite() || !d.is_finite() || d == Vec3::ZERO || tmax.is_nan() {
            return None;
        }
        let root = self.nodes.first().filter(|_| !self.tris.is_empty())?;
        let (oa, inv) = (Vec3A::from(o), DVec3::ONE / d.as_dvec3());
        let mut best = None;
        let mut stack = Stack::default();
        stack.push((0, Self::slab(root.lo, root.hi, oa, inv, tmax)?));
        // Entries carry their entry distance: nodes behind a closer hit are skipped unopened.
        while let Some((ni, tn)) = stack.pop() {
            let Some(n) = self.nodes.get(ni as usize).filter(|_| tn <= tmax) else { continue };
            if n.count > 0 {
                let (f, c) = (n.first as usize, n.count as usize);
                for i in f..(f + c).min(self.tris.len()) {
                    let (Some(tri), Some(&orig)) = (self.tris.get(i), self.order.get(i)) else { continue };
                    if let Some((t, u, v)) = Self::hit_tri(tri, o, d)
                        && t < tmax
                        && filter(orig)
                    {
                        tmax = t;
                        best = Some(Hit { t, tri: orig, u, v });
                        if any {
                            return best;
                        }
                    }
                }
            } else {
                // Visit the nearer child first.
                let (l, r) = (n.first, n.first + 1);
                let dl = self.nodes.get(l as usize).and_then(|c| Self::slab(c.lo, c.hi, oa, inv, tmax));
                let dr = self.nodes.get(r as usize).and_then(|c| Self::slab(c.lo, c.hi, oa, inv, tmax));
                match (dl, dr) {
                    (Some(a), Some(b)) if a <= b => {
                        stack.push((r, b));
                        stack.push((l, a));
                    }
                    (Some(a), Some(b)) => {
                        stack.push((l, a));
                        stack.push((r, b));
                    }
                    (Some(a), None) => stack.push((l, a)),
                    (None, Some(b)) => stack.push((r, b)),
                    (None, None) => {}
                }
            }
        }
        best
    }

    /// Closest hit along `o + t·d` for `t` in (0, tmax).
    pub fn closest(&self, o: Vec3, d: Vec3, tmax: f32) -> Option<Hit> {
        self.traverse(o, d, tmax, false, &|_| true)
    }

    /// Closest hit on triangles accepted by `filter` (original triangle index).
    pub fn closest_filtered(&self, o: Vec3, d: Vec3, tmax: f32, filter: &dyn Fn(u32) -> bool) -> Option<Hit> {
        self.traverse(o, d, tmax, false, filter)
    }

    /// Whether anything is hit before `tmax` (occlusion rays).
    pub fn occluded(&self, o: Vec3, d: Vec3, tmax: f32) -> bool {
        self.traverse(o, d, tmax, true, &|_| true).is_some()
    }

    /// The point nearest to `p` within `max_dist` on a triangle accepted by `filter` (original
    /// index): a [`Hit`] with the distance in `t` and the barycentrics of vertices 1 and 2.
    pub fn nearest(&self, p: Vec3, max_dist: f32, filter: &dyn Fn(u32) -> bool) -> Option<Hit> {
        let root = self.nodes.first().filter(|_| !self.tris.is_empty() && p.is_finite())?;
        // Squared distances are taken in f64: past about 1.8e19 they overflow f32.
        let pd = p.as_dvec3();
        let box_d2 = |n: &Node| (n.lo.as_dvec3() - pd).max(pd - n.hi.as_dvec3()).max(DVec3::ZERO).length_squared();
        // The stack keeps f32 squared box distances, rounded down and capped at f32::MAX so no
        // node is skipped early.
        let down = |d2: f64| {
            let mut t = (d2 as f32).min(f32::MAX);
            if f64::from(t) > d2 {
                t = t.next_down();
            }
            t
        };
        let max_dist = f64::from(max_dist);
        // The best squared distance with bounds that hold the exact value, and the corners of
        // the best triangle when that distance is to its face.
        let (mut best_d2, mut best_low, mut best_high) = (max_dist * max_dist, max_dist * max_dist, max_dist * max_dist);
        let (mut best_face, mut best): (Option<[DVec3; 3]>, Option<Hit>) = (None, None);
        let mut stack = Stack::default();
        stack.push((0, down(box_d2(root))));
        while let Some((ni, d2)) = stack.pop() {
            let Some(n) = self.nodes.get(ni as usize).filter(|_| f64::from(d2) <= best_high) else { continue };
            if n.count > 0 {
                for i in n.first as usize..(n.first as usize + n.count as usize).min(self.tris.len()) {
                    let (Some(tri), Some(&orig)) = (self.tris.get(i), self.order.get(i)) else { continue };
                    if !filter(orig) {
                        continue;
                    }
                    let corners = [tri[0].as_dvec3(), tri[1].as_dvec3(), tri[2].as_dvec3()];
                    let (q, u, v, face_d2) = closest_on_triangle_distance(pd, corners);
                    let (dd, low, high, face, nearer) = match face_d2 {
                        // The exact comparison runs only when the f64 bounds overlap the best
                        // distance's bounds: against the best face, or against the f64 limit.
                        Some((d2, low, high)) => {
                            let nearer = high < best_low
                                || (low < best_high
                                    && match best_face {
                                        Some(other) => plane_distance_closer(pd, corners, other),
                                        None => plane_distance_less(pd, corners, best_d2),
                                    });
                            (d2, low, high, Some(corners), nearer)
                        }
                        None => {
                            let d2 = (q - pd).length_squared();
                            let nearer = match best_face {
                                Some(other) => {
                                    let low = (d2 * (1.0 - 8.0 * f64::EPSILON)).next_down().max(0.0);
                                    let high = (d2 * (1.0 + 8.0 * f64::EPSILON)).next_up();
                                    high < best_low || (low < best_high && d2.is_finite() && point_distance_closer(pd, q, other))
                                }
                                None => d2 < best_d2,
                            };
                            (d2, d2, d2, None, nearer)
                        }
                    };
                    if nearer {
                        (best_d2, best_low, best_high, best_face) = (dd, low, high, face);
                        best = Some(Hit { t: dd.sqrt() as f32, tri: orig, u: u as f32, v: v as f32 });
                    }
                }
            } else {
                // Push the farther child first so the nearer one is searched first.
                let child = |c: u32| self.nodes.get(c as usize).map(|n| (c, down(box_d2(n))));
                let (Some(l), Some(r)) = (child(n.first), child(n.first + 1)) else { continue };
                let (near, far) = if l.1 <= r.1 { (l, r) } else { (r, l) };
                stack.push(far);
                stack.push(near);
            }
        }
        best
    }

    /// Call `f` with every triangle (original index) whose bounds overlap the box. A box with a
    /// NaN coordinate, or a lower corner past the upper corner on any axis, overlaps nothing.
    pub fn query_box(&self, lo: Vec3, hi: Vec3, mut f: impl FnMut(u32)) {
        if lo.is_nan() || hi.is_nan() || lo.cmpgt(hi).any() {
            return;
        }
        let mut stack = vec![0u32];
        while let Some(i) = stack.pop() {
            let Some(n) = self.nodes.get(i as usize) else { continue };
            if self.tris.is_empty() || n.hi.cmplt(lo.into()).any() || n.lo.cmpgt(hi.into()).any() {
                continue;
            }
            if n.count > 0 {
                for k in n.first as usize..(n.first + n.count) as usize {
                    let (Some(t), Some(o)) = (self.tris.get(k), self.order.get(k)) else { continue };
                    let tlo = t[0].min(t[1]).min(t[2]);
                    let thi = t[0].max(t[1]).max(t[2]);
                    if !(thi.cmplt(lo).any() || tlo.cmpgt(hi).any()) {
                        f(*o);
                    }
                }
            } else {
                stack.push(n.first);
                stack.push(n.first + 1);
            }
        }
    }
}

/// Returns the nearest point and weights of vertices 1 and 2, using double-double arithmetic when f64 signs are uncertain.
/// A triangle with zero area gives a non-finite point and is never nearest.
#[cfg(test)]
fn closest_on_triangle(p: DVec3, t: [DVec3; 3]) -> (DVec3, f64, f64) {
    let (q, u, v, _) = closest_on_triangle_distance(p, t);
    (q, u, v)
}

/// The nearest point, the weights of vertices 1 and 2, and for a point inside the face the
/// squared plane distance with its bounds from [`plane_distance`].
type FaceHit = (DVec3, f64, f64, Option<(f64, f64, f64)>);

#[inline]
fn closest_on_triangle_distance(p: DVec3, t: [DVec3; 3]) -> FaceHit {
    // The fast path declines every triangle whose f64 normal is zero.
    match closest_on_triangle_fast(p, t) {
        Some(hit) => hit,
        None => closest_on_triangle_exact(p, t),
    }
}

/// [`closest_on_triangle_distance`] in double-double arithmetic, for the points and triangles
/// whose f64 signs are uncertain.
#[cold]
#[inline(never)]
fn closest_on_triangle_exact(p: DVec3, t: [DVec3; 3]) -> FaceHit {
    // The exact check runs only when the f64 normal is zero, as it is for a repeated vertex or exactly collinear corners.
    if (t[1] - t[0]).cross(t[2] - t[0]) == DVec3::ZERO && dd_cross(dd_sub(t[1], t[0]), dd_sub(t[2], t[0])).iter().all(|c| c.0 == 0.0 && c.1 == 0.0) {
        return (DVec3::NAN, f64::NAN, f64::NAN, None);
    }
    let [a, b, c] = t;
    let (ab, ac) = (b - a, c - a);
    let (ab_exact, ac_exact, ap_exact) = (dd_sub(b, a), dd_sub(c, a), dd_sub(p, a));
    let n = dd_cross(ab_exact, ac_exact);
    let area = |x: [Dd; 3], y: [Dd; 3]| dd_dot(n, dd_cross(x, y));
    let (d1, d2) = (dd_dot(ab_exact, ap_exact), dd_dot(ac_exact, ap_exact));
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, 0.0, 0.0, None);
    }
    let bp_exact = dd_sub(p, b);
    let d3 = dd_dot(ab_exact, bp_exact);
    let d4_minus_d3 = dd_dot(dd_sub(c, b), bp_exact);
    if d3 >= 0.0 && d4_minus_d3 <= 0.0 {
        return (b, 1.0, 0.0, None);
    }
    let vc = area(ap_exact, bp_exact);
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 && d1 - d3 > 0.0 {
        let v = d1 / (d1 - d3);
        return (a + ab * v, v, 0.0, None);
    }
    let cp_exact = dd_sub(p, c);
    let d6 = dd_dot(ac_exact, cp_exact);
    let d5_minus_d6 = dd_dot(dd_sub(b, c), cp_exact);
    if d6 >= 0.0 && d5_minus_d6 <= 0.0 {
        return (c, 0.0, 1.0, None);
    }
    let vb = area(cp_exact, ap_exact);
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 && d2 - d6 > 0.0 {
        let w = d2 / (d2 - d6);
        return (a + ac * w, 0.0, w, None);
    }
    let va = area(bp_exact, cp_exact);
    if va <= 0.0 && d4_minus_d3 >= 0.0 && d5_minus_d6 >= 0.0 && d4_minus_d3 + d5_minus_d6 > 0.0 {
        let w = d4_minus_d3 / (d4_minus_d3 + d5_minus_d6);
        return (b + (c - b) * w, 1.0 - w, w, None);
    }
    let sum = va + vb + vc;
    let (v, w) = (vb / sum, vc / sum);
    (a + ab * v + ac * w, v, w, Some(plane_distance(p, t)))
}

#[inline]
fn closest_on_triangle_fast(p: DVec3, t: [DVec3; 3]) -> Option<FaceHit> {
    let [a, b, c] = t;
    let (ab, ac, ap, bp, cp, cb) = (b - a, c - a, p - a, p - b, p - c, c - b);
    // The face weights use the cross-product areas, which do not cancel on long, thin triangles.
    // When all three are positive beyond their error bounds, the point projects inside the face
    // and the region tests below are skipped.
    let n = ab.cross(ac);
    if n == DVec3::ZERO {
        return None;
    }
    let (va, vb, vc) = (n.dot(bp.cross(cp)), n.dot(cp.cross(ap)), n.dot(ap.cross(bp)));
    let cross_m = |x: DVec3, y: DVec3| DVec3::new(x.y * y.z + x.z * y.y, x.z * y.x + x.x * y.z, x.x * y.y + x.y * y.x);
    let nm = cross_m(ab.abs(), ac.abs());
    // Each difference is within one ulp, each cross-product component within about 4ε of its
    // magnitude, and the dot product adds 3ε.
    let area_error = |x: DVec3, y: DVec3| 16.0 * f64::EPSILON * nm.dot(cross_m(x.abs(), y.abs()));
    let face = |va: f64, vb: f64, vc: f64| {
        let denom = 1.0 / (va + vb + vc);
        let (v, w) = (vb * denom, vc * denom);
        Some((a + ab * v + ac * w, v, w, Some(plane_distance_settled(p, t, plane_distance_bounds_of(ab, ac, ap, n)))))
    };
    if va > area_error(bp, cp) && vb > area_error(cp, ap) && vc > area_error(ap, bp) {
        return face(va, vb, vc);
    }
    // One bound serves every dot product of two of these differences: with `l` the largest
    // component of any of them, `|x|·|y| <= 3·l²`. The bound covers the rounding of both
    // differences, the products and the summation.
    let l = ab.abs().max(ac.abs()).max(ap.abs()).max(bp.abs()).max(cp.abs()).max(cb.abs()).max_element();
    let error = 24.0 * f64::EPSILON * l * l;
    let dot = |x: DVec3, y: DVec3| (x.dot(y), error);
    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    let (v1, v2) = (certain_sign(d1)?, certain_sign(d2)?);
    if v1 <= 0.0 && v2 <= 0.0 {
        return Some((a, 0.0, 0.0, None));
    }
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    let v3 = certain_sign(d3)?;
    let bc = dot(cb, bp);
    let bc_value = certain_sign(bc)?;
    if v3 >= 0.0 && bc_value <= 0.0 {
        return Some((b, 1.0, 0.0, None));
    }
    let region_vc = certain_sign(bounded_determinant(d1, d4, d3, d2))?;
    if region_vc <= 0.0 && v1 >= 0.0 && v3 <= 0.0 {
        let v = v1 / (v1 - v3);
        return Some((a + ab * v, v, 0.0, None));
    }
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    let v6 = certain_sign(d6)?;
    let cb_value = certain_sign(dot(-cb, cp))?;
    if v6 >= 0.0 && cb_value <= 0.0 {
        return Some((c, 0.0, 1.0, None));
    }
    let region_vb = certain_sign(bounded_determinant(d5, d2, d1, d6))?;
    if region_vb <= 0.0 && v2 >= 0.0 && v6 <= 0.0 {
        let w = v2 / (v2 - v6);
        return Some((a + ac * w, 0.0, w, None));
    }
    let region_va = certain_sign(bounded_determinant(d3, d6, d5, d4))?;
    if region_va <= 0.0 && bc_value >= 0.0 && cb_value >= 0.0 {
        let w = bc_value / (bc_value + cb_value);
        return Some((b + cb * w, 1.0 - w, w, None));
    }
    // The determinants above only pick the region.
    face(va, vb, vc)
}

fn plane_distance_terms(p: DVec3, [a, b, c]: [DVec3; 3]) -> (Vec<f64>, Vec<f64>) {
    let n = exact_cross(&exact_sub(b, a), &exact_sub(c, a));
    (exact_dot(&n, &exact_sub(p, a)), exact_dot(&n, &n))
}

/// The f64 distance from `p` to the triangle's plane with bounds `(estimate, low, high)` that
/// hold the exact distance, from a forward error bound on the f64 normal and offset.
fn plane_distance_bounds(p: DVec3, [a, b, c]: [DVec3; 3]) -> (f64, f64, f64) {
    let (e1, e2, ap) = (b - a, c - a, p - a);
    plane_distance_bounds_of(e1, e2, ap, e1.cross(e2))
}

/// [`plane_distance_bounds`] from the rounded differences `e1 = b - a`, `e2 = c - a`,
/// `ap = p - a` and the normal `n = e1 × e2` computed from them. Each rounded difference is
/// within one ulp of the exact one, so its magnitude grown by `1 + ε` bounds the exact one.
fn plane_distance_bounds_of(e1: DVec3, e2: DVec3, ap: DVec3, n: DVec3) -> (f64, f64, f64) {
    let eps = f64::EPSILON;
    let (e1m, e2m, apm) = (e1.abs() * (1.0 + eps), e2.abs() * (1.0 + eps), ap.abs() * (1.0 + eps));
    let nm = DVec3::new(e1m.y * e2m.z + e1m.z * e2m.y, e1m.z * e2m.x + e1m.x * e2m.z, e1m.x * e2m.y + e1m.y * e2m.x);
    let (offset, norm) = (n.dot(ap), n.dot(n));
    let (offset_err, norm_err) = (16.0 * eps * nm.dot(apm), 32.0 * eps * nm.dot(nm));
    // With δ the relative error of the norm, the exact length of the normal is within a factor
    // `1 ± δ` of `√norm` (the square root and the products add a few ε), and for δ ≤ 1/2,
    // `1 / (1 + δ) >= 1 - δ` and `1 / (1 - δ) <= 1 + 2δ`.
    let inv = 1.0 / norm.sqrt();
    let rel = norm_err * inv * inv;
    let (distance, spread) = (offset.abs() * inv, offset_err * inv);
    let low = (distance - spread).max(0.0) * (1.0 - rel) * (1.0 - 8.0 * eps);
    let high = (distance + spread) * (1.0 + 2.0 * rel) * (1.0 + 8.0 * eps);
    if rel <= 0.5 && distance.is_finite() && high.is_finite() { (distance, low, high) } else { (f64::NAN, 0.0, f64::INFINITY) }
}

/// The squared plane distance with squared bounds that hold the exact value, computed exactly
/// when the distances at the two bounds round to different f32 values.
fn plane_distance(p: DVec3, t: [DVec3; 3]) -> (f64, f64, f64) {
    plane_distance_settled(p, t, plane_distance_bounds(p, t))
}

/// [`plane_distance`] from distance bounds already taken.
fn plane_distance_settled(p: DVec3, t: [DVec3; 3], (estimate, low, high): (f64, f64, f64)) -> (f64, f64, f64) {
    let eps = f64::EPSILON;
    let (low2, high2) = (low * low * (1.0 - 2.0 * eps), high * high * (1.0 + 2.0 * eps));
    // f32 rounding is monotonic, so equal ends mean every distance between them, the exact one
    // included, gives the same f32 distance.
    if high.is_finite() && low as f32 == high as f32 {
        (estimate * estimate, low2, high2)
    } else {
        let (distance, zero) = plane_distance_squared(p, t);
        if zero {
            return (0.0, 0.0, 0.0);
        }
        // The rounded expansion sums, square, and quotient have a combined error below eight ulps.
        let (mut exact_low, mut exact_high) = (distance, distance);
        for _ in 0..8 {
            exact_low = exact_low.next_down().max(0.0);
            exact_high = exact_high.next_up();
        }
        (distance, low2.max(exact_low), high2.min(exact_high))
    }
}

#[cold]
#[inline(never)]
fn plane_distance_squared(p: DVec3, t: [DVec3; 3]) -> (f64, bool) {
    let (offset, norm) = plane_distance_terms(p, t);
    let zero = offset.iter().all(|&term| term == 0.0);
    let offset = expansion_value(&offset);
    (offset * offset / expansion_value(&norm), zero)
}

/// Whether `p` is exactly nearer the plane of `t` than the plane of `other`.
#[cold]
#[inline(never)]
fn plane_distance_closer(p: DVec3, t: [DVec3; 3], other: [DVec3; 3]) -> bool {
    let (offset, norm) = plane_distance_terms(p, t);
    let (other_offset, other_norm) = plane_distance_terms(p, other);
    if expansion_value(&offset) == 0.0 {
        return expansion_value(&other_offset) != 0.0;
    }
    if expansion_value(&other_offset) == 0.0 {
        return false;
    }
    product_sum_negative(&[(&offset, &offset, &other_norm, 1), (&other_offset, &other_offset, &norm, -1)])
}

#[cold]
#[inline(never)]
fn point_distance_closer(p: DVec3, q: DVec3, other: [DVec3; 3]) -> bool {
    let (offset, norm) = plane_distance_terms(p, other);
    let [x, y, z] = exact_sub(q, p);
    product_sum_negative(&[(&x, &x, &norm, 1), (&y, &y, &norm, 1), (&z, &z, &norm, 1), (&offset, &offset, &[1.0], -1)])
}

/// Three expansions whose product is added to the sum, and the sign it is added with.
type ProductTerm<'a> = (&'a [f64], &'a [f64], &'a [f64], i128);

/// Whether the exact sum of the signed products is negative.
fn product_sum_negative(terms: &[ProductTerm<'_>]) -> bool {
    // Each finite f64 is a signed integer significand times a power of two.
    // The bins hold the exact product difference in base 2^32, starting at 2^-3222.
    // A product of three finite f64 values fits in the 6400 bits represented by these bins.
    let parts = |x: f64| {
        let bits = x.to_bits();
        let exponent = ((bits >> 52) & 0x7ff) as i32;
        let significand = (bits & ((1_u64 << 52) - 1)) | if exponent == 0 { 0 } else { 1_u64 << 52 };
        let sign = if x.is_sign_negative() { -1_i128 } else { 1_i128 };
        ([significand & 0xffff_ffff, significand >> 32], exponent.max(1) - 1075, sign)
    };
    let mut bins = [0_i128; 200];
    for &(a, b, c, sign) in terms {
        for &x in a {
            let (xs, xe, sx) = parts(x);
            for &y in b {
                let (ys, ye, sy) = parts(y);
                for &z in c {
                    let (zs, ze, sz) = parts(z);
                    let exponent = (xe + ye + ze + 3222) as usize;
                    for (i, &xl) in xs.iter().enumerate() {
                        for (j, &yl) in ys.iter().enumerate() {
                            for (k, &zl) in zs.iter().enumerate() {
                                let mut product = (u128::from(xl) * u128::from(yl) * u128::from(zl)) << (exponent % 32);
                                let mut bin = exponent / 32 + i + j + k;
                                while product != 0 {
                                    bins[bin] += sign * sx * sy * sz * (product & 0xffff_ffff) as i128;
                                    product >>= 32;
                                    bin += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut carry = 0_i128;
    for bin in bins {
        carry = (bin + carry).div_euclid(1_i128 << 32);
    }
    carry < 0
}

fn plane_distance_less(p: DVec3, t: [DVec3; 3], limit: f64) -> bool {
    if limit == f64::INFINITY {
        return true;
    }
    let (offset, norm) = plane_distance_terms(p, t);
    let mut difference = expansion_product(&offset, &offset);
    for term in expansion_product(&norm, &[limit]) {
        expansion_add(&mut difference, -term);
    }
    expansion_value(&difference) < 0.0
}

fn expansion_add(expansion: &mut Vec<f64>, mut term: f64) {
    let mut next = 0;
    for i in 0..expansion.len() {
        let (sum, error) = two_sum(term, expansion[i]);
        if error != 0.0 {
            expansion[next] = error;
            next += 1;
        }
        term = sum;
    }
    expansion.truncate(next);
    if term != 0.0 {
        expansion.push(term);
    }
}

fn expansion_product(a: &[f64], b: &[f64]) -> Vec<f64> {
    let mut result = Vec::new();
    for &x in a {
        for &y in b {
            let (hi, lo) = two_prod(x, y);
            expansion_add(&mut result, lo);
            expansion_add(&mut result, hi);
        }
    }
    result
}

fn expansion_value(expansion: &[f64]) -> f64 {
    expansion.iter().sum()
}

fn exact_sub(a: DVec3, b: DVec3) -> [Vec<f64>; 3] {
    dd_sub(a, b).map(|(hi, lo)| vec![lo, hi])
}

fn exact_cross(a: &[Vec<f64>; 3], b: &[Vec<f64>; 3]) -> [Vec<f64>; 3] {
    [(1, 2), (2, 0), (0, 1)].map(|(i, j)| {
        let mut result = expansion_product(&a[i], &b[j]);
        for term in expansion_product(&a[j], &b[i]) {
            expansion_add(&mut result, -term);
        }
        result
    })
}

fn exact_dot(a: &[Vec<f64>; 3], b: &[Vec<f64>; 3]) -> Vec<f64> {
    let mut result = Vec::new();
    for (x, y) in a.iter().zip(b) {
        for term in expansion_product(x, y) {
            expansion_add(&mut result, term);
        }
    }
    result
}

fn certain_sign((value, error): (f64, f64)) -> Option<f64> {
    (value.is_finite() && value.abs() > error).then_some(value)
}

fn bounded_determinant(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> (f64, f64) {
    let (ab, cd) = (a.0 * b.0, c.0 * d.0);
    let error = a.0.abs() * b.1 + b.0.abs() * a.1 + a.1 * b.1 + c.0.abs() * d.1 + d.0.abs() * c.1 + c.1 * d.1;
    (ab - cd, 2.0 * error + 8.0 * f64::EPSILON * (ab.abs() + cd.abs()))
}

/// A double-double value `hi + lo` with `|lo| <= ulp(hi) / 2`.
type Dd = (f64, f64);

fn two_sum(a: f64, b: f64) -> Dd {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

fn two_prod(a: f64, b: f64) -> Dd {
    let p = a * b;
    (p, a.mul_add(b, -p))
}

fn dd_add(x: Dd, y: Dd) -> Dd {
    let (s, e) = two_sum(x.0, y.0);
    two_sum(s, e + x.1 + y.1)
}

fn dd_mul(x: Dd, y: Dd) -> Dd {
    let (p, e) = two_prod(x.0, y.0);
    two_sum(p, e + x.0 * y.1 + x.1 * y.0)
}

fn dd_sub(u: DVec3, v: DVec3) -> [Dd; 3] {
    [two_sum(u.x, -v.x), two_sum(u.y, -v.y), two_sum(u.z, -v.z)]
}

/// The cross product of two double-double vectors.
fn dd_cross(u: [Dd; 3], v: [Dd; 3]) -> [Dd; 3] {
    let diff = |a: Dd, b: Dd, c: Dd, d: Dd| {
        let products = |a: f64, b: f64, c: f64, d: f64| {
            let (q, r) = two_prod(c, d);
            dd_add(two_prod(a, b), (-q, -r))
        };
        let hi = products(a.0, b.0, c.0, d.0);
        let mixed = dd_add(products(a.0, b.1, c.0, d.1), products(a.1, b.0, c.1, d.0));
        dd_add(dd_add(hi, mixed), products(a.1, b.1, c.1, d.1))
    };
    [diff(u[1], v[2], u[2], v[1]), diff(u[2], v[0], u[0], v[2]), diff(u[0], v[1], u[1], v[0])]
}

/// The dot product of two double-double vectors, rounded to f64.
fn dd_dot(u: [Dd; 3], v: [Dd; 3]) -> f64 {
    let s = dd_add(dd_add(dd_mul(u[0], v[0]), dd_mul(u[1], v[1])), dd_mul(u[2], v[2]));
    s.0 + s.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives;

    fn review_triangle(points: [Vec3; 3]) -> Bvh {
        Bvh::new(&Mesh { positions: points.to_vec(), indices: vec![0, 1, 2], ..Mesh::default() })
    }

    #[test]
    fn uncertain_ray_determinant_uses_exact_arithmetic() {
        let a = Vec3::new(0.0, 0.0, -(2.0_f32.powi(40) + 2.0_f32.powi(17)));
        let b = Vec3::new(0.0, 1.0, 2.0_f32.powi(16));
        let c = Vec3::new(0.0, 1.0, 2.0_f32.powi(16) - 2.0_f32.powi(-8));
        for points in [[a, b, c], [a, c, b]] {
            let bvh = review_triangle(points);
            let hit = bvh.closest(a - Vec3::X, Vec3::X, 2.0).unwrap();
            assert_eq!((hit.t, hit.u, hit.v), (1.0, 0.0, 0.0));
            assert!(bvh.occluded(a - Vec3::X, Vec3::X, 2.0));
        }
        assert!(Bvh::hit_tri_wide(&[a, b, b], a - Vec3::X, Vec3::X).is_none());
    }

    #[test]
    fn grouped_wide_ray_inputs_preserve_fast_hits_and_uncertain_fallback() {
        let ray = [DVec3::ZERO, DVec3::new(0.25, 0.25, 1.0), -DVec3::Z];
        let triangle = [DVec3::X, DVec3::Y, DVec3::X];
        assert_eq!(Bvh::hit_tri_wide_fast(ray, triangle, 1.0, 1.0), Some(Some((1.0, 0.25, 0.25))));
        assert_eq!(Bvh::hit_tri_wide_fast(ray, triangle, 0.0, 1.0), None);
        assert_eq!(Bvh::hit_tri_wide_fast(ray, triangle, 1.0, 2.0_f64.powi(53)), None);
    }

    #[test]
    fn coplanar_axis_rays_miss_without_exact_fallback() {
        let points = [Vec3::ZERO, Vec3::X, Vec3::Y];
        for direction in [Vec3::X, Vec3::Y, -Vec3::X, -Vec3::Y] {
            let d = direction.as_dvec3();
            let p = d.cross(DVec3::Y);
            let ray = [DVec3::ZERO, DVec3::new(0.25, 0.25, 0.0), d];
            assert_eq!(Bvh::hit_tri_wide_fast(ray, [DVec3::X, DVec3::Y, p], 0.0, 0.0), Some(None));
            assert!(Bvh::hit_tri_wide(&points, Vec3::new(0.25, 0.25, 0.0), direction).is_none());
        }
    }

    #[test]
    fn review_slab_accepts_an_exact_vertex_hit() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::X, Vec3::Y]);
        let hit = bvh.closest(Vec3::new(-1.0, 0.0, 41.0), Vec3::new(1.0, 0.0, -41.0), 2.0).unwrap();
        assert!((hit.t - 1.0).abs() < 1e-6);
        assert!(bvh.closest(Vec3::new(-1.0, -0.1, 41.0), Vec3::new(1.0, 0.0, -41.0), 2.0).is_none());
    }

    #[test]
    fn wide_ray_preserves_a_vertex_offset_beyond_f64_integer_precision() {
        let bvh = review_triangle([Vec3::new(1.0, 1.0, 0.0), Vec3::new(1.0, 2.0, 0.0), Vec3::ZERO]);
        let big = 2.0_f32.powi(53);
        let origin = Vec3::new(-big, 0.0, 1.0);
        let direction = Vec3::new(big, 0.0, -1.0);
        let hit = bvh.closest(origin, direction, 2.0).unwrap();
        assert_eq!((hit.t, hit.u, hit.v), (1.0, 0.0, 1.0));
        assert!(bvh.occluded(origin, direction, 2.0));
    }

    #[test]
    fn wide_ray_starting_at_a_vertex_has_no_positive_hit() {
        let k = 2.0_f32.powi(20);
        let c = Vec3::new(-1.0, -1.0 / k, k);
        let bvh = review_triangle([Vec3::new(k, 1.0, 1.0 / k), Vec3::new(-1.0 / k, k, 1.0 / k), c]);
        assert!(bvh.closest(c, Vec3::Z, f32::INFINITY).is_none());
        assert!(!bvh.occluded(c, Vec3::Z, f32::INFINITY));
    }

    #[test]
    fn nearest_face_excludes_the_exact_distance_cutoff() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::X, Vec3::new(0.0, 7.0, 0.0)]);
        let distance = 1.9_f32;
        let query = Vec3::new(0.25, 1.0, distance);
        assert!(bvh.nearest(query, distance, &|_| true).is_none());
        assert!(bvh.nearest(query, distance.next_down(), &|_| true).is_none());
        let hit = bvh.nearest(query, distance.next_up(), &|_| true).unwrap();
        assert_eq!(hit.t, distance);
    }

    #[test]
    fn nearest_fast_path_settles_clear_regions_in_f64() {
        let t = [DVec3::ZERO, DVec3::X, DVec3::Y];
        let (q, u, v, face) = closest_on_triangle_fast(DVec3::new(0.25, 0.25, 2.0), t).unwrap();
        assert_eq!((q, u, v), (DVec3::new(0.25, 0.25, 0.0), 0.25, 0.25));
        assert_eq!(face.map(|f| f.0), Some(4.0));
        assert_eq!(closest_on_triangle_fast(DVec3::new(-1.0, -1.0, 0.0), t), Some((DVec3::ZERO, 0.0, 0.0, None)));
        assert_eq!(closest_on_triangle_fast(DVec3::new(0.5, -1.0, 0.0), t), Some((DVec3::new(0.5, 0.0, 0.0), 0.5, 0.0, None)));
    }

    #[test]
    fn nearest_fast_path_defers_an_ambiguous_region_to_exact_arithmetic() {
        // The query lies on the line that separates the vertex region of `a` from the edge
        // region of `ab`, so the f64 sign of `ab · ap` is within its error bound of zero.
        let t = [DVec3::ZERO, DVec3::new(1.0, 0.0, 0.0), DVec3::new(0.0, 1.0, 0.0)];
        let p = DVec3::new(1e-300, -2.0, 0.0);
        assert_eq!(closest_on_triangle_fast(p, t), None);
        let (q, u, v) = closest_on_triangle(p, t);
        assert_eq!((q, u, v), (DVec3::new(1e-300, 0.0, 0.0), 1e-300, 0.0));
        let bvh = review_triangle([Vec3::ZERO, Vec3::X, Vec3::Y]);
        let hit = bvh.nearest(Vec3::new(0.0, -2.0, 0.0), 3.0, &|_| true).unwrap();
        assert_eq!((hit.t, hit.u, hit.v), (2.0, 0.0, 0.0));
    }

    #[test]
    fn nearest_face_keeps_the_exactly_nearer_of_two_rounded_ties() {
        // The query at z = 1 is nearer the plane at z = 2e-20.
        let (near, far) = (2e-20_f32, 1e-20_f32);
        let face = |z: f32| [Vec3::new(0.0, 0.0, z), Vec3::new(1.0, 0.0, z), Vec3::new(0.0, 1.0, z)];
        for (first, second) in [(near, far), (far, near)] {
            let positions = [face(first), face(second)].concat();
            let bvh = Bvh::new(&Mesh { positions, indices: (0..6).collect(), ..Mesh::default() });
            let hit = bvh.nearest(Vec3::new(0.25, 0.25, 1.0), 2.0, &|_| true).unwrap();
            assert_eq!(hit.tri, u32::from(first != near), "nearer plane at z = {near} is triangle {}", u32::from(first != near));
        }
    }

    #[test]
    fn exact_face_comparison_survives_large_triangles() {
        let s = 2.0_f64.powi(110);
        let face = |z: f64| [DVec3::new(0.0, 0.0, z), DVec3::new(s, 0.0, z), DVec3::new(0.0, s, z)];
        let p = DVec3::new(s / 4.0, s / 4.0, s);
        assert!(plane_distance_closer(p, face(2.0_f64.powi(60)), face(0.0)));
        assert!(!plane_distance_closer(p, face(0.0), face(2.0_f64.powi(60))));
    }

    #[test]
    fn exact_plane_distance_keeps_nearest_subtree_pruning() {
        let s = 2.0_f32.powi(30);
        let triangle = [Vec3::ZERO, Vec3::new(s, s, 0.0), Vec3::new(s, s, 1.0)];
        let query = Vec3::new(s / 2.0, s / 2.0 + 64.0, 0.25);
        let corners = triangle.map(|p| p.as_dvec3());
        let bounds = plane_distance_bounds(query.as_dvec3(), corners);
        assert!(bounds.0.is_nan());
        let (distance, low, high) = plane_distance(query.as_dvec3(), corners);
        assert!(high.is_finite() && low <= distance && distance <= high);

        let mut positions = triangle.to_vec();
        for i in 0..64 {
            let origin = Vec3::new(0.0, 0.0, 100.0 + i as f32);
            positions.extend([origin, origin + Vec3::X, origin + Vec3::Y]);
        }
        let indices = (0..positions.len() as u32).collect();
        let bvh = Bvh::new(&Mesh { positions, indices, ..Mesh::default() });
        let calls = std::cell::Cell::new(0);
        let hit = bvh
            .nearest(query, f32::INFINITY, &|_| {
                calls.set(calls.get() + 1);
                true
            })
            .unwrap();
        assert_eq!(hit.tri, 0);
        assert_eq!(hit.t, 2048.0_f64.sqrt() as f32);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn exact_face_comparison_preserves_distances_that_underflow_when_scaled() {
        let s = 2.0_f32.powi(120);
        let tiny = f32::from_bits(1);
        let face = |z: f32| [Vec3::new(s, 0.0, z), Vec3::new(0.0, s, 0.0), Vec3::new(tiny, 0.0, 0.0)];
        let query = Vec3::new(tiny, tiny, 0.0);
        let p = query.as_dvec3();
        let near = face(tiny).map(|p| p.as_dvec3());
        let far = face(2.0 * tiny).map(|p| p.as_dvec3());
        let flat = face(0.0).map(|p| p.as_dvec3());
        assert!(plane_distance_closer(p, flat, near));
        assert!(!plane_distance_closer(p, near, flat));
        assert!(!plane_distance_closer(p, flat, flat));
        assert!(plane_distance_closer(p, near, far));
        assert!(!plane_distance_closer(p, far, near));
        assert!(!plane_distance_closer(p, near, near));

        for (first, second) in [(tiny, 0.0), (0.0, tiny)] {
            let positions = [face(first), face(second)].concat();
            let bvh = Bvh::new(&Mesh { positions, indices: (0..6).collect(), ..Mesh::default() });
            let hit = bvh.nearest(query, 1.0, &|_| true).unwrap();
            assert_eq!(hit.tri, u32::from(first != 0.0));
            assert_eq!(hit.t, 0.0);
        }
    }

    #[test]
    fn nearest_vertex_and_edge_beat_an_exact_face_after_a_rounded_tie() {
        let z = -(2.0_f32.powi(-51) + 2.0_f32.powi(-54));
        let s = 2.0_f32.powi(40);
        let faces = [
            [Vec3::new(-1.0, 0.0, z), Vec3::new(1.0, 0.0, z), Vec3::new(0.0, 2.0, z)],
            [Vec3::new(s, 0.0, 16.0), Vec3::new(-s, 0.0, -16.0), Vec3::new(0.0, 1.0, -(2.0_f32.powi(-50) + 2.0_f32.powi(-54)))],
        ];
        let query = Vec3::new(0.0, 0.5, 1.0);
        let bvh = Bvh::new(&Mesh { positions: faces.concat(), indices: (0..6).collect(), ..Mesh::default() });
        assert_eq!(bvh.nearest(query, 2.0, &|_| true).unwrap().tri, 1);

        for triangle in [
            [Vec3::new(0.0, 0.5, 0.0), Vec3::new(1.0, 0.5, 0.0), Vec3::new(0.0, 1.5, 0.0)],
            [Vec3::new(-1.0, 0.5, 0.0), Vec3::new(1.0, 0.5, 0.0), Vec3::new(0.0, 1.5, -1.0)],
        ] {
            let positions = [faces[0], faces[1], triangle].concat();
            let bvh = Bvh::new(&Mesh { positions, indices: (0..9).collect(), ..Mesh::default() });
            let hit = bvh.nearest(query, 2.0, &|_| true).unwrap();
            assert_eq!(hit.tri, 2);
            assert_eq!(hit.t, 1.0);
        }
    }

    #[test]
    fn exact_zero_plane_distance_has_a_zero_upper_bound() {
        let corners = [DVec3::ZERO, DVec3::new(1.0, 0.0, 1.0), DVec3::new(0.0, 1.0, 1.0)];
        let query = DVec3::new(0.25, 0.25, 0.5);
        let (_, low, high) = plane_distance_bounds(query, corners);
        assert_ne!(low as f32, high as f32);
        assert_eq!(plane_distance(query, corners), (0.0, 0.0, 0.0));

        let s = 2.0_f64.powi(120);
        let tiny = f64::from(f32::from_bits(1));
        let corners = [DVec3::new(s, 0.0, tiny), DVec3::new(0.0, s, 0.0), DVec3::new(tiny, 0.0, 0.0)];
        let query = DVec3::new(tiny, tiny, 0.0);
        assert_eq!(plane_distance_squared(query, corners), (0.0, false));
        let (distance, low, high) = plane_distance_settled(query, corners, (f64::NAN, 0.0, f64::INFINITY));
        assert_eq!((distance, low), (0.0, 0.0));
        assert!(high > 0.0);
    }

    #[test]
    fn nearest_face_distance_does_not_depend_on_rounded_thirds() {
        let s = 2.0_f32.powi(30);
        let bvh = review_triangle([Vec3::ZERO, Vec3::new(s, 0.0, 0.0), Vec3::new(5.0 * s, 3.0 * s, 0.0)]);
        for z in [0.0, 5e-8] {
            let hit = bvh.nearest(Vec3::new(2.0 * s, s, z), 1e-7, &|_| true).unwrap();
            assert_eq!(hit.t, z);
            assert!((hit.u - 1.0 / 3.0).abs() < 1e-6 && (hit.v - 1.0 / 3.0).abs() < 1e-6);
        }
    }

    #[test]
    fn nearest_face_distance_preserves_small_terms_before_cancellation() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::new(8000001.0, 8000003.0, 6000007.0), Vec3::new(4000009.0, -8000003.0, 8000015.0)]);
        let query = Vec3::new(3000002.5, 2.0_f32.powi(-90), 3500005.5);
        assert!(bvh.nearest(query, 2.0_f32.powi(-95), &|_| true).is_none());
    }

    #[test]
    fn nearest_point_survives_products_that_overflow_f32() {
        // The region tests multiply four coordinates: (2.5e9)^2 · (1e10)^2 is past f32::MAX.
        let bvh = review_triangle([Vec3::ZERO, Vec3::X * 1e10, Vec3::Y * 1e10]);
        let hit = bvh.nearest(Vec3::new(2.5e9, 2.5e9, 1.0), 10.0, &|_| true).unwrap();
        assert!((hit.t - 1.0).abs() < 1e-3, "t = {}", hit.t);
        assert!((hit.u - 0.25).abs() < 1e-6 && (hit.v - 0.25).abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
    }

    #[test]
    fn slab_accepts_a_direction_whose_f32_reciprocal_overflows() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::X, Vec3::Y]);
        let hit = bvh.closest(Vec3::new(0.25, 0.25, -1e-39), Vec3::new(0.0, 0.0, 1e-39), 2.0).unwrap();
        assert!((hit.t - 1.0).abs() < 1e-5, "t = {}", hit.t);
    }

    #[test]
    fn nearest_point_stays_inside_a_long_thin_triangle() {
        // The dot-product form of vc cancels to zero here and projects onto AB at distance 0.25.
        let s = 2.0_f32.powi(65);
        let bvh = review_triangle([Vec3::ZERO, Vec3::new(s, 0.0, 0.0), Vec3::new(s, 1.0, 0.0)]);
        let hit = bvh.nearest(Vec3::new(s / 2.0, 0.25, 0.0), 0.125, &|_| true).unwrap();
        assert!(hit.t.abs() < 1e-6, "t = {}", hit.t);
        assert!((hit.u - 0.25).abs() < 1e-6 && (hit.v - 0.25).abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
    }

    #[test]
    fn nearest_point_far_off_the_plane_keeps_its_barycentrics() {
        // In plain f64 the signed areas come out as (4, 2, 4) instead of (2, 2, 4).
        let big = 2.0_f32.powi(52);
        let bvh = review_triangle([Vec3::new(0.0, -1.0, -1.0), Vec3::new(1.0, -1.0, -1.0), Vec3::new(0.0, 1.0, 1.0)]);
        let hit = bvh.nearest(Vec3::new(0.25, big, -big), 2.0 * big, &|_| true).unwrap();
        assert!((hit.u - 0.25).abs() < 1e-6 && (hit.v - 0.5).abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
        assert!((f64::from(hit.t) / (f64::from(big) * 2.0_f64.sqrt()) - 1.0).abs() < 1e-6, "t = {}", hit.t);
    }

    #[test]
    fn nearest_point_on_a_large_thin_triangle_is_found_within_a_tight_distance() {
        let s = 2.0_f32.powi(30);
        let bvh = review_triangle([Vec3::ZERO, Vec3::new(512.0, 0.1, 0.0) * s, Vec3::new(512.0, 1.0, 0.0) * s]);
        let hit = bvh.nearest(Vec3::new(256.0, 0.2, 0.0) * s, 1.0, &|_| true).unwrap();
        assert!(hit.t < 1.0, "t = {}", hit.t);
    }

    #[test]
    fn nearest_point_exactly_on_a_large_thin_triangle_has_zero_distance() {
        let (x, y, z) = (2.0_f32.powi(42), 2.0_f32.powi(14), 2.0_f32.powi(-9));
        let bvh = review_triangle([Vec3::new(3.0 * x, y, z), Vec3::new(0.0, -3.0 * y, 0.0), Vec3::new(-3.0 * x, -2.0 * y, 2.0 * z)]);
        let hit = bvh.nearest(Vec3::new(-0.75 * x, -1.5 * y, 1.25 * z), 0.001, &|_| true).unwrap();
        assert!((hit.u - 0.25).abs() < 1e-6 && (hit.v - 0.5).abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
    }

    #[test]
    fn nearest_point_on_a_large_face_reconstructs_the_query() {
        let s = 2.0_f32.powi(52);
        let bvh = review_triangle([Vec3::ZERO, Vec3::new(1.0, 5.0, 0.0) * s, Vec3::new(4.0, 3.0, 0.0) * s]);
        assert!(bvh.nearest(Vec3::new(1.0, 4.0, 0.0) * s, 1.0, &|_| true).is_some());
    }

    #[test]
    fn nearest_point_skips_a_triangle_with_a_repeated_vertex() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::ZERO, Vec3::X]);
        assert!(bvh.nearest(Vec3::X * 0.5, 1.0, &|_| true).is_none());
    }

    #[test]
    fn nearest_point_far_off_the_plane_stays_at_its_vertex() {
        let bvh = review_triangle([Vec3::new(8.0, 8.0, 10.0), Vec3::new(3.0, -3.0, 7.0), Vec3::new(10.0, -3.0, 4.0)]);
        let hit = bvh.nearest(Vec3::new(33.0, -36.0, 77.0) * 2.0_f32.powi(48), f32::MAX, &|_| true).unwrap();
        assert!((hit.u - 1.0).abs() < 1e-6 && hit.v.abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
        assert!(hit.u >= 0.0 && hit.v >= 0.0 && hit.u + hit.v <= 1.0, "u = {}, v = {}", hit.u, hit.v);
    }

    #[test]
    fn nearest_point_far_off_the_plane_stays_on_its_edge() {
        let big = 2.0_f32.powi(50);
        let bvh = review_triangle([Vec3::new(0.0, -3.0, 3.0), Vec3::new(0.0, 3.0, -3.0), Vec3::new(-1.0, -3.0, 1.0)]);
        let hit = bvh.nearest(Vec3::new(12.0, -6.0, -6.0) * big, f32::MAX, &|_| true).unwrap();
        assert!((hit.u - 0.5).abs() < 1e-6 && hit.v.abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
        let bvh = review_triangle([Vec3::new(0.0, 3.0, -3.0), Vec3::new(2.0, 3.0, -2.0), Vec3::new(-2.0, -3.0, 2.0)]);
        let hit = bvh.nearest(Vec3::new(-6.0, 12.0, 12.0) * big, f32::MAX, &|_| true).unwrap();
        assert!((hit.u - 0.5).abs() < 1e-6 && (hit.v - 0.5).abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
        let big = 2.0_f32.powi(52);
        let bvh = review_triangle([Vec3::new(0.0, 2.0, -1.0), Vec3::new(-1.0, 1.0, 1.0), Vec3::new(0.0, -2.0, 1.0)]);
        let hit = bvh.nearest(Vec3::new(6.0, 2.0, 4.0) * big, f32::MAX, &|_| true).unwrap();
        assert!(hit.u.abs() < 1e-6 && (hit.v - 0.5).abs() < 1e-6, "u = {}, v = {}", hit.u, hit.v);
    }

    #[test]
    fn nearest_point_finds_distances_whose_square_overflows_f32() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::X, Vec3::Y]);
        let hit = bvh.nearest(Vec3::new(0.25, 0.25, 1e20), 2e20, &|_| true).unwrap();
        assert!((hit.t / 1e20 - 1.0).abs() < 1e-6, "t = {}", hit.t);
        assert!(bvh.nearest(Vec3::new(0.25, 0.25, 1e20), 9e19, &|_| true).is_none());
    }

    #[test]
    fn slab_distances_that_overflow_f32_still_enter_the_box() {
        // lo.z - o.z is -4e38, past f32::MAX, while the hit distance 1e38 fits.
        let z = 2.0e38_f32;
        let bvh = review_triangle([Vec3::new(0.0, 0.0, z), Vec3::new(1.0, 0.0, z), Vec3::new(0.0, 1.0, z)]);
        let hit = bvh.closest(Vec3::new(0.25, 0.25, -z), Vec3::new(0.0, 0.0, 4.0), f32::MAX).unwrap();
        assert!((hit.t / 1.0e38 - 1.0).abs() < 1e-5, "t = {}", hit.t);
    }

    #[test]
    fn review_ray_intersections_preserve_large_scales() {
        let scale = 2.0_f32.powi(65);
        let bvh = review_triangle([Vec3::ZERO, Vec3::X * scale, Vec3::Z * scale]);
        let hit = bvh.closest(Vec3::new(scale / 4.0, 1.0, scale / 4.0), -Vec3::Y, 2.0).unwrap();
        assert_eq!((hit.t, hit.u, hit.v), (1.0, 0.25, 0.25));
    }

    #[test]
    fn review_ray_intersections_preserve_small_scales() {
        let scale = 2.0_f32.powi(-65);
        let bvh = review_triangle([Vec3::ZERO, Vec3::X * scale, Vec3::Z * scale]);
        let hit = bvh.closest(Vec3::new(scale / 4.0, 1.0, scale / 4.0), -Vec3::Y, 2.0).unwrap();
        assert_eq!((hit.t, hit.u, hit.v), (1.0, 0.25, 0.25));
    }

    #[test]
    fn positive_ray_distances_that_underflow_are_not_zero_hits() {
        let bvh = review_triangle([Vec3::ZERO, Vec3::X, Vec3::Y]);
        assert!(bvh.closest(Vec3::new(0.0, 0.25, 1e-10), Vec3::new(0.0, 0.0, -f32::MAX), 1.0).is_none());
    }

    #[test]
    fn nearest_point_matches_brute_force() {
        let m = primitives::builtin("torus").unwrap();
        let bvh = Bvh::new(&m);
        let mut seed = 7u32;
        let mut rnd = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * 4.0 - 2.0
        };
        for _ in 0..200 {
            let p = Vec3::new(rnd(), rnd(), rnd());
            let hit = bvh.nearest(p, f32::MAX, &|_| true).unwrap();
            let brute = (0..m.triangle_count())
                .map(|t| {
                    let [a, b, c] = m.tri(t).unwrap().map(|i| m.positions[i]);
                    (closest_on_triangle(p.as_dvec3(), [a.as_dvec3(), b.as_dvec3(), c.as_dvec3()]).0 - p.as_dvec3()).length() as f32
                })
                .fold(f32::MAX, f32::min);
            assert!((hit.t - brute).abs() < 1e-5, "{} vs {brute}", hit.t);
            let [a, b, c] = m.tri(hit.tri as usize).unwrap().map(|i| m.positions[i]);
            let q = a * (1.0 - hit.u - hit.v) + b * hit.u + c * hit.v;
            assert!(((q - p).length() - hit.t).abs() < 1e-4);
        }
        assert!(bvh.nearest(Vec3::splat(100.0), 1.0, &|_| true).is_none(), "out of range");
        assert!(bvh.nearest(Vec3::ZERO, f32::MAX, &|_| false).is_none(), "filtered out");
    }

    #[test]
    fn traversal_stack_spills_in_lifo_order() {
        let mut st = Stack::default();
        for v in 0..200 {
            st.push((v, v as f32));
        }
        assert!((0..200).rev().all(|v| st.pop() == Some((v, v as f32))));
        assert_eq!(st.pop(), None);
    }

    #[test]
    fn ray_hits_sphere_at_expected_distance() {
        let m = primitives::sphere(1.0, 64, 32);
        let bvh = Bvh::new(&m);
        let h = bvh.closest(Vec3::new(0.0, 0.0, 5.0), Vec3::NEG_Z, 100.0).unwrap();
        assert!((h.t - 4.0).abs() < 0.01, "{}", h.t);
        assert!(bvh.closest(Vec3::new(0.0, 3.0, 5.0), Vec3::NEG_Z, 100.0).is_none());
        // Rays lying exactly in a node's bounding plane (y = 0 is the equator) hit the front.
        // Axis-aligned rays lying in a node's bounding plane (y = 0) still find the front.
        for x in [-0.5f32, -0.4, 0.3] {
            let h = bvh.closest(Vec3::new(x, 0.0, 5.0), Vec3::NEG_Z, 100.0).unwrap();
            assert!(h.t < 5.0, "x {x}: hit the back at t {}", h.t);
        }
        // Rays through shared edges (the equator) hit the front, never slip through to the back.
        let m = primitives::sphere(1.0, 48, 24);
        let bvh = Bvh::new(&m);
        for i in 0..200 {
            let x = i as f32 / 100.0 - 1.0;
            let o = Vec3::new(0.0, 0.0, 5.0);
            let d = (Vec3::new(x * 0.9, 0.0, 0.0) - o).normalize();
            let h = bvh.closest(o, d, 100.0).unwrap();
            assert!(h.t < 5.0, "x {x}: hit the back at t {}", h.t);
        }
        assert!(bvh.occluded(Vec3::new(0.0, 0.0, 5.0), Vec3::NEG_Z, 10.0));
        assert!(!bvh.occluded(Vec3::new(0.0, 0.0, 5.0), Vec3::NEG_Z, 3.0));
    }

    #[test]
    fn matches_brute_force() {
        let m = primitives::material_ball();
        let bvh = Bvh::new(&m);
        for i in 0..200 {
            let a = i as f32 * 0.731;
            let o = Vec3::new(a.cos() * 6.0, (i as f32 * 0.37).sin() * 3.0 + 1.0, a.sin() * 6.0);
            let d = (Vec3::new(0.0, 1.0, 0.0) + Vec3::new((a * 3.1).sin(), (a * 1.7).cos(), (a * 2.3).sin()) * 0.6 - o).normalize();
            let fast = bvh.closest(o, d, 1e9).map(|h| h.t);
            let mut slow: Option<f32> = None;
            for t in 0..m.triangle_count() {
                let [x, y, z] = m.tri(t).unwrap();
                if let Some((tt, _, _)) = Bvh::hit_tri(&[m.positions[x], m.positions[y], m.positions[z]], o, d) {
                    slow = Some(slow.map_or(tt, |s: f32| s.min(tt)));
                }
            }
            match (fast, slow) {
                (Some(a), Some(b)) => assert!((a - b).abs() < 1e-4, "{a} {b}"),
                (None, None) => {}
                other => panic!("mismatch {other:?}"),
            }
        }
    }

    #[test]
    fn box_query_finds_overlapping_triangles() {
        let m = primitives::plane(2.0, 4);
        let bvh = Bvh::new(&m);
        let mut found = Vec::new();
        bvh.query_box(Vec3::new(-0.1, -0.1, -0.1), Vec3::new(0.1, 0.1, 0.1), |t| found.push(t));
        assert!(!found.is_empty() && found.len() <= 8, "{found:?}");
        let empty = Bvh::new(&Mesh::default());
        assert!(empty.closest(Vec3::ZERO, Vec3::X, 1.0).is_none());
    }

    #[test]
    fn large_coplanar_plate_does_not_degrade_leaf_sizes() {
        let mut positions = Vec::new();
        let mut indices = Vec::new();
        let w = 200.0f32;
        let h = 100.0f32;

        // Large plate at z = 0
        let b = positions.len() as u32;
        positions.extend_from_slice(&[Vec3::new(0.0, 0.0, 0.0), Vec3::new(w, 0.0, 0.0), Vec3::new(w, h, 0.0), Vec3::new(0.0, h, 0.0)]);
        indices.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);

        // 500 small triangles sitting at z = 0.5
        for i in 0..500 {
            let x = 20.0 + (i % 160) as f32;
            let y = 10.0 + ((i / 160) % 80) as f32;
            let idx = positions.len() as u32;
            positions.push(Vec3::new(x, y, 0.5));
            positions.push(Vec3::new(x + 0.5, y, 0.5));
            positions.push(Vec3::new(x, y + 0.5, 0.6));
            indices.extend_from_slice(&[idx, idx + 1, idx + 2]);
        }

        let mesh = Mesh {
            positions,
            normals: Vec::new(),
            uvs: Vec::new(),
            indices,
            tangents: Vec::new(),
            colors: Vec::new(),
            submeshes: Vec::new(),
            materials: Vec::new(),
            diagonals: Vec::new(),
        };

        let bvh = Bvh::new(&mesh);

        for (_, _, _, count) in bvh.nodes() {
            if count > 0 {
                assert!(count <= LEAF as u32, "leaf has too many triangles: {count}");
            }
        }

        // The foreground triangle is the closest hit
        let hit = bvh.closest(Vec3::new(20.1, 10.1, 10.0), Vec3::NEG_Z, 100.0).unwrap();
        assert!((hit.t - 9.5).abs() < 0.1, "hit t: {}", hit.t);
    }

    #[test]
    fn clustered_coplanar_fallback_partitions_nodes() {
        let mut positions = Vec::new();
        let mut indices = Vec::new();
        let w = 200.0f32;
        let h = 100.0f32;

        let b = positions.len() as u32;
        positions.extend_from_slice(&[Vec3::new(0.0, 0.0, 0.0), Vec3::new(w, 0.0, 0.0), Vec3::new(w, h, 0.0), Vec3::new(0.0, h, 0.0)]);
        indices.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);

        // Shared bins keep every SAH split as costly as an unsplit leaf
        for i in 0..500 {
            let x = 130.0 + (i % 10) as f32 * 0.1;
            let y = 64.0 + (i / 10) as f32 * 0.02;
            let idx = positions.len() as u32;
            positions.push(Vec3::new(x, y, 0.0));
            positions.push(Vec3::new(x + 0.01, y, 0.0));
            positions.push(Vec3::new(x, y + 0.01, 0.0));
            indices.extend_from_slice(&[idx, idx + 1, idx + 2]);
        }

        let mesh = Mesh {
            positions,
            normals: Vec::new(),
            uvs: Vec::new(),
            indices,
            tangents: Vec::new(),
            colors: Vec::new(),
            submeshes: Vec::new(),
            materials: Vec::new(),
            diagonals: Vec::new(),
        };

        let bvh = Bvh::new(&mesh);

        for (_, _, _, count) in bvh.nodes() {
            if count > 0 {
                assert!(count <= LEAF as u32, "leaf has too many triangles: {count}");
            }
        }
    }

    #[test]
    fn coincident_centroids_still_partition_large_and_small_triangles() {
        let mut mesh = Mesh::default();

        // Different triangle sizes share an exact centroid
        for i in 0..=500 {
            let size = if i == 0 { 100.0 } else { 0.01 + i as f32 * 0.0001 };
            let first = mesh.positions.len() as u32;
            mesh.positions.extend([Vec3::new(-size, -size, 0.0), Vec3::new(size, -size, 0.0), Vec3::new(0.0, 2.0 * size, 0.0)]);
            mesh.indices.extend([first, first + 1, first + 2]);
        }

        mesh.normals.resize(mesh.positions.len(), Vec3::Z);
        mesh.uvs.resize(mesh.positions.len(), glam::Vec2::ZERO);
        mesh.tangents.resize(mesh.positions.len(), glam::Vec4::new(1.0, 0.0, 0.0, 1.0));
        mesh.validate().unwrap();

        let bvh = Bvh::new(&mesh);

        for (_, _, _, count) in bvh.nodes() {
            assert!(count <= LEAF as u32, "leaf has too many triangles: {count}");
        }

        // The outer ray only hits the large triangle
        let origin = Vec3::new(50.0, 0.0, 10.0);
        let hit = bvh.closest(origin, Vec3::NEG_Z, 100.0).unwrap();
        assert_eq!(hit.tri, 0);
        assert_eq!(hit.t, 10.0);

        assert!(bvh.occluded(origin, Vec3::NEG_Z, 100.0));
        assert!(!bvh.occluded(origin, Vec3::NEG_Z, 5.0));

        // Median partitions preserve original triangle IDs
        let hit = bvh.closest_filtered(Vec3::new(0.0, 0.0, 10.0), Vec3::NEG_Z, 100.0, &|t| t == 500).unwrap();
        assert_eq!(hit.tri, 500);
        assert_eq!(hit.t, 10.0);
    }

    #[test]
    fn bvh_rejects_non_finite_queries_without_callbacks() {
        let m = primitives::plane(2.0, 4);
        let bvh = Bvh::new(&m);
        let mut calls = 0;
        bvh.query_box(Vec3::new(f32::NAN, -1.0, -1.0), Vec3::ONE, |_| calls += 1);
        bvh.query_box(Vec3::splat(-1.0), Vec3::new(1.0, f32::NAN, 1.0), |_| calls += 1);
        // A box whose lower corner is past its upper corner on one axis is empty, even where a
        // triangle spans both values.
        bvh.query_box(Vec3::new(0.3, -1.0, -1.0), Vec3::new(0.2, 1.0, 1.0), |_| calls += 1);
        bvh.query_box(Vec3::new(-1.0, -1.0, 0.3), Vec3::new(1.0, 1.0, 0.2), |_| calls += 1);
        assert_eq!(calls, 0);
        // An infinite box is a valid query and finds everything.
        bvh.query_box(Vec3::NEG_INFINITY, Vec3::INFINITY, |_| calls += 1);
        assert_eq!(calls, m.triangle_count());

        let (o, d) = (Vec3::new(0.0, 1.0, 0.0), Vec3::NEG_Y);
        assert!(bvh.closest(o, d, 10.0).is_some());
        let counted = std::cell::Cell::new(0);
        let filter = |_: u32| {
            counted.set(counted.get() + 1);
            true
        };
        for (o, d, tmax) in
            [(Vec3::NAN, d, 10.0), (o, Vec3::new(0.0, f32::NAN, 0.0), 10.0), (o, Vec3::ZERO, 10.0), (o, Vec3::NEG_INFINITY, 10.0), (o, d, f32::NAN)]
        {
            assert!(bvh.closest_filtered(o, d, tmax, &filter).is_none(), "{o} {d} {tmax}");
            assert!(!bvh.occluded(o, d, tmax));
        }
        assert_eq!(counted.get(), 0);
    }

    #[test]
    fn ray_hits_do_not_depend_on_the_size_of_the_triangle() {
        for exponent in [-10, -7, -3, 0, 3, 7, 10] {
            let s = 10f32.powi(exponent);
            let m = Mesh { positions: vec![Vec3::ZERO, Vec3::new(s, 0.0, 0.0), Vec3::new(0.0, 0.0, s)], indices: vec![0, 1, 2], ..Mesh::default() };
            let bvh = Bvh::new(&m);
            // Straight down onto the triangle, from one triangle size above it.
            let o = Vec3::new(0.25 * s, s, 0.25 * s);
            let hit = bvh.closest(o, Vec3::NEG_Y, f32::MAX).unwrap_or_else(|| panic!("no hit at 1e{exponent}"));
            assert!((hit.t / s - 1.0).abs() < 1e-4, "1e{exponent}: {hit:?}");
            assert!((hit.u - 0.25).abs() < 1e-4 && (hit.v - 0.25).abs() < 1e-4, "1e{exponent}: {hit:?}");
            assert!(bvh.occluded(o, Vec3::NEG_Y, 2.0 * s), "1e{exponent}");
            // Beside the triangle, and along its plane.
            assert!(bvh.closest(Vec3::new(0.75 * s, s, 0.75 * s), Vec3::NEG_Y, f32::MAX).is_none(), "1e{exponent}");
            assert!(bvh.closest(Vec3::new(-s, 0.0, 0.25 * s), Vec3::X, f32::MAX).is_none(), "1e{exponent}");
        }
    }

    #[test]
    fn a_tree_without_triangles_has_no_nodes() {
        assert_eq!(Bvh::new(&Mesh::default()).nodes().len(), 0);
        // Every triangle is left out: one corner is not finite.
        let rejected = Mesh { positions: vec![Vec3::ZERO, Vec3::X, Vec3::new(f32::NAN, 0.0, 0.0)], indices: vec![0, 1, 2], ..Mesh::default() };
        let bvh = Bvh::new(&rejected);
        assert_eq!(bvh.nodes().len(), 0);
        assert!(bvh.is_empty());
        assert!(bvh.closest(Vec3::Z, Vec3::NEG_Z, 10.0).is_none());
        assert!(bvh.nearest(Vec3::ZERO, 10.0, &|_| true).is_none());
        let mut found = 0;
        bvh.query_box(Vec3::splat(-1.0), Vec3::ONE, |_| found += 1);
        assert_eq!(found, 0);
    }

    #[test]
    fn bvh_leaves_out_non_finite_triangles_and_keeps_original_indices() {
        let mut m = primitives::plane(2.0, 4);
        // Vertex 0 is the corner of one triangle only.
        m.positions[0] = Vec3::new(f32::NAN, 0.0, 0.0);
        m.positions[24] = Vec3::new(0.0, f32::INFINITY, 0.0);
        // One triangle's index points past the vertices.
        let out_of_range = m.triangle_count() - 1;
        m.indices[out_of_range * 3] = m.positions.len() as u32;
        let skipped = |t: usize| m.tri(t).is_some_and(|c| c.contains(&0) || c.contains(&24) || c.iter().any(|&i| i >= m.positions.len()));
        let expected: Vec<_> = (0..m.triangle_count()).filter(|&t| !skipped(t)).map(|t| t as u32).collect();
        let bvh = Bvh::new(&m);
        let mut found = Vec::new();
        bvh.query_box(Vec3::splat(-10.0), Vec3::splat(10.0), |t| found.push(t));
        found.sort_unstable();
        assert_eq!(found, expected);
        for (lo, hi, _, _) in bvh.nodes() {
            assert!(lo.is_finite() && hi.is_finite(), "{lo} {hi}");
        }
        let (tris, order) = bvh.triangles();
        assert!(order.iter().all(|&t| !skipped(t as usize)));
        // Each triangle is stored with the corners of the mesh triangle its index names.
        for (corners, &t) in tris.iter().zip(order) {
            let [a, b, c] = m.tri(t as usize).unwrap();
            assert_eq!(*corners, [m.positions[a], m.positions[b], m.positions[c]]);
        }
    }
}
