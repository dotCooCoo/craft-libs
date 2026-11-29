//! Work limits, the transparent-pass split and projection at the ends of the `f32` range.

use craft_raster3d::{Limits, Material, RenderError, Scene, Vertex, try_render};

use crate::{limits, quad_scene};

const WHITE: [f32; 4] = [1.0; 4];
const FAR: [f32; 4] = [0.25, 0.5, 0.75, 1.0];

#[test]
fn a_material_with_an_opacity_below_one_is_transparent() {
    let m = |opacity: f32| Material { opacity, ..Material::default() }.transparent();
    assert!(!m(1.0));
    assert!(m(0.9995));
    assert!(m(0.5));
}

/// Two screen-filling quads; the nearer one is a masked material whose alpha fails the cutoff, so
/// every pixel is discarded and the search for a surviving fragment visits the farther quad.
fn discarding_scene(w: u32, h: u32) -> Scene {
    let (fw, fh) = (w as f32, h as f32);
    let mut s = quad_scene(w, h, &[([0.0, 0.0, fw, fh], 100.0, FAR), ([0.0, 0.0, fw, fh], 50.0, WHITE)]);
    s.materials[1].alpha_mode = 1;
    s.materials[1].base[3] = 0.0;
    s
}

#[test]
fn the_search_under_discarded_pixels_counts_toward_the_work_limit() {
    let s = discarding_scene(4, 4);
    // Setup charges the bounding box plus one for each of the four triangles.
    let setup = 4 * (16 + 1);
    let t = try_render(&s, &limits(|l| l.max_work = u64::MAX)).unwrap();
    assert_eq!(t.color[0], FAR);
    assert!(matches!(
        try_render(&s, &limits(|l| l.max_work = setup)),
        Err(RenderError::TooMuchWork { limit, needed }) if limit == setup && needed == setup + 1
    ));
    // Without a discarded pixel the render stays within the setup charge.
    let mut kept = s;
    kept.materials[1].base[3] = 1.0;
    let t = try_render(&kept, &limits(|l| l.max_work = setup)).unwrap();
    assert_eq!(t.color[0], WHITE);
}

#[test]
fn the_work_count_of_the_search_under_discarded_pixels_does_not_depend_on_the_bands() {
    // Two bands of 16 rows; each band's first farther triangle makes 64 tests, so band 0 alone
    // passes the limit.
    let s = discarding_scene(4, 32);
    let setup = 4 * (4 * 32 + 1);
    assert!(matches!(
        try_render(&s, &limits(|l| l.max_work = setup)),
        Err(RenderError::TooMuchWork { limit, needed }) if limit == setup && needed == setup + 1
    ));
    // The search makes the same number of tests in each band. A limit that holds one band's tests
    // but not both is passed only by the bands together.
    let band = discarding_scene(4, 16);
    let per_band = (1..).find(|&n| try_render(&band, &limits(|l| l.max_work = 4 * (4 * 16 + 1) + n)).is_ok()).unwrap_or(0);
    let limit = setup + per_band;
    assert!(matches!(
        try_render(&s, &limits(|l| l.max_work = limit)),
        Err(RenderError::TooMuchWork { limit: l, needed }) if l == limit && needed == limit + 1
    ));
    assert!(try_render(&s, &limits(|l| l.max_work = setup + 2 * per_band)).is_ok());
}

/// A double-sided unlit triangle on a `w` × `h` raster whose clip z equals its clip w, so it lies
/// on the near plane (ndc depth 1); `corners` are (ndc x, ndc y) and `cw` is the clip w of all three.
fn near_plane_triangle(w: u32, h: u32, corners: [[f32; 2]; 3], cw: f32) -> Scene {
    let mut s = quad_scene(w, h, &[]);
    s.materials.push(Material { unlit: true, double_sided: true, ..Material::default() });
    s.clip = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    for [x, y] in corners {
        s.vertices.push(Vertex { pos: [x * cw, y * cw, cw], normal: [0.0, 0.0, -1.0], uv: [0.0; 2], tangent: [1.0, 0.0, 0.0, 1.0], material: 0 });
    }
    s.indices = vec![0, 1, 2];
    s.opaque_count = 3;
    s
}

#[test]
fn a_triangle_on_the_near_plane_whose_reciprocal_w_is_subnormal_is_drawn() {
    // 1/w of 3 × 2^126 is subnormal in f32, and z × (1/w) rounds above 1.
    let render = |cw: f32| {
        let s = near_plane_triangle(4, 4, [[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0]], cw);
        try_render(&s, &Limits::default()).unwrap().color.iter().map(|c| c[3]).collect::<Vec<_>>()
    };
    let covered = render(1.0);
    assert!(covered.contains(&1.0), "{covered:?}");
    assert_eq!(render(3.0 * 2.0f32.powi(126)), covered);
}

#[test]
fn a_collinear_triangle_whose_winding_rounds_away_from_zero_draws_nothing() {
    // The fan's area sum rounds to a nonzero value, but the screen area at the pixel test is 0.
    let mut s = quad_scene(3, 5, &[]);
    s.materials.push(Material { unlit: true, double_sided: true, ..Material::default() });
    s.clip = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    for x in [0.016598381, 112.83168, 3.7000703e-7] {
        s.vertices.push(Vertex { pos: [x, x, 0.5], normal: [0.0, 0.0, -1.0], uv: [0.0; 2], tangent: [1.0, 0.0, 0.0, 1.0], material: 0 });
    }
    s.indices = vec![0, 1, 2];
    s.opaque_count = 3;
    let t = try_render(&s, &Limits::default()).unwrap();
    assert!(t.color.iter().all(|c| c[3] == 0.0), "{:?}", t.color);
}

#[test]
fn a_depth_crossing_that_overflows_f32_is_still_clipped_in_f64() {
    // The edges to the third corner cross the far plane with a depth difference that overflows
    // f32, so the polygon is clipped again in f64, which keeps the left pixel center inside.
    let mut s = quad_scene(2, 1, &[]);
    s.materials.push(Material { unlit: true, double_sided: true, ..Material::default() });
    s.clip = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1e38]];
    for pos in [[-6.099998e37, 8e37, 5e37], [-6.099998e37, -8e37, 5e37], [2.4799903e37, 0.0, -3.4e38]] {
        s.vertices.push(Vertex { pos, normal: [0.0, 0.0, -1.0], uv: [0.0; 2], tangent: [1.0, 0.0, 0.0, 1.0], material: 0 });
    }
    s.indices = vec![0, 1, 2];
    s.opaque_count = 3;
    let t = try_render(&s, &Limits::default()).unwrap();
    assert_eq!(t.color[0][3], 1.0);
}

#[test]
fn a_clipped_near_plane_edge_with_rounded_depth_below_one_keeps_the_first_color() {
    // Both generated corners have z = 1 - 2^-24 before snapping and lie along screen row 2.
    let mut s = quad_scene(5, 5, &[]);
    s.materials.push(Material { unlit: true, double_sided: true, ..Material::default() });
    s.materials.push(Material { base: [1.0, 0.0, 0.0, 1.0], unlit: true, double_sided: true, ..Material::default() });
    s.clip = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let corners = [[-1.0, -0.5, 0.0], [0.0, 2623.5002, 5248.0], [1.0, -0.5, 0.0], [-1.0, -1.0, 1.0], [3.0, -1.0, 1.0], [-1.0, 3.0, 1.0]];
    for (i, pos) in corners.into_iter().enumerate() {
        s.vertices.push(Vertex { pos, normal: [0.0, 0.0, -1.0], uv: [0.0; 2], tangent: [1.0, 0.0, 0.0, 1.0], material: (i / 3) as u32 });
    }
    s.indices = vec![0, 1, 2];
    s.opaque_count = 3;
    let first = try_render(&s, &Limits::default()).unwrap();
    for x in 0..5 {
        assert_eq!(first.color[2 * 5 + x], WHITE, "first triangle at column {x}");
    }
    s.indices.extend([3, 4, 5]);
    s.opaque_count = 6;
    let t = try_render(&s, &Limits::default()).unwrap();
    for x in 0..5 {
        assert_eq!(t.color[2 * 5 + x], WHITE, "overlapping triangles at column {x}");
    }
}

#[test]
fn triangles_on_the_near_plane_keep_the_first_color_across_projection_paths() {
    // The first triangle projects in f32 (w = 4/13) and the second in f64 (1/w of 2^-130
    // overflows f32); both lie at depth 1, so the second does not draw over the first.
    let corners = [[-1.0, -1.0], [1.0, -1.0], [-1.0, 1.0]];
    let mut s = near_plane_triangle(4, 4, corners, 4.0 / 13.0);
    let first = try_render(&s, &Limits::default()).unwrap();
    assert!(first.color.contains(&WHITE));
    s.materials.push(Material { base: [1.0, 0.0, 0.0, 1.0], unlit: true, double_sided: true, ..Material::default() });
    let second = near_plane_triangle(4, 4, corners, 2.0f32.powi(-65) * 2.0f32.powi(-65));
    s.vertices.extend(second.vertices.iter().map(|v| Vertex { material: 1, ..*v }));
    s.indices.extend([3, 4, 5]);
    s.opaque_count = 6;
    let t = try_render(&s, &Limits::default()).unwrap();
    assert_eq!(t.color, first.color);
}

#[test]
fn a_pixel_of_a_triangle_on_the_near_plane_keeps_depth_one_after_interpolation() {
    // The f32 weights at the pixel center sum to 1 + 2^-23.
    let u = 2.0f32.powi(-25);
    let s = near_plane_triangle(1, 1, [[-0.25, -0.25 + u], [0.75 - 2.0 * u, -0.25 + u], [-0.25, 0.75 + 4.0 * u]], 1.0);
    let t = try_render(&s, &Limits::default()).unwrap();
    assert_eq!(t.color[0][3], 1.0);
}

#[test]
fn a_very_thin_triangle_with_unequal_depths_keeps_its_color_under_a_near_plane_triangle() {
    // The thin triangle's edge weights at the pixel center sum to 1 - 4e-8; normalized, its
    // depth there rounds to 1, so the later triangle at depth 1 does not replace it.
    let mut s = quad_scene(1, 1, &[]);
    s.materials.push(Material { unlit: true, double_sided: true, ..Material::default() });
    s.materials.push(Material { base: [1.0, 0.0, 0.0, 1.0], unlit: true, double_sided: true, ..Material::default() });
    s.clip = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let corners = [
        [0.01306, -0.01306, f32::from_bits(1.0f32.to_bits() - 1)],
        [-0.00005083264, 0.000050832637, 1.0],
        [-0.000046079742, 0.000046079746, 1.0],
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [0.0, 1.0, 1.0],
    ];
    for (i, pos) in corners.into_iter().enumerate() {
        s.vertices.push(Vertex { pos, normal: [0.0, 0.0, -1.0], uv: [0.0; 2], tangent: [1.0, 0.0, 0.0, 1.0], material: (i / 3) as u32 });
    }
    s.indices = vec![0, 1, 2, 3, 4, 5];
    s.opaque_count = 6;
    let t = try_render(&s, &Limits::default()).unwrap();
    assert_eq!(t.color[0], WHITE);
}

#[test]
fn a_triangle_with_corners_of_very_different_w_covers_the_pixels_of_its_top_edge() {
    // The raster is 4 × 4. The top edge runs from pixel center (0.5, 0.5) to (3.5, 0.5) at clip
    // w = 2^30 and the third corner is at (2, 3) with w = 2^-130, so the ratio of the edge
    // corners' 1/w to the third corner's is 2^-160, which `f32` cannot hold.
    let render = |big: f32, tiny: f32| {
        let mut s = quad_scene(4, 4, &[]);
        s.materials.push(Material { unlit: true, double_sided: true, ..Material::default() });
        s.clip = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 0.5, 0.0], [0.0, 0.0, 1.0, 0.0]];
        for pos in [[-0.75 * big, 0.75 * big, big], [0.75 * big, 0.75 * big, big], [0.0, -0.5 * tiny, tiny]] {
            s.vertices.push(Vertex { pos, normal: [0.0, 0.0, -1.0], uv: [0.0; 2], tangent: [1.0, 0.0, 0.0, 1.0], material: 0 });
        }
        s.indices = vec![0, 1, 2];
        s.opaque_count = 3;
        try_render(&s, &Limits::default()).unwrap().color.iter().map(|c| c[3]).collect::<Vec<_>>()
    };
    let covered = render(1.0, 1.0);
    assert_eq!(covered.iter().filter(|&&a| a == 1.0).count(), 5, "{covered:?}");
    // `powi` with a negative exponent inverts a power that overflows, so 2^-130 is built from two factors.
    assert_eq!(render(2.0f32.powi(30), 2.0f32.powi(-65) * 2.0f32.powi(-65)), covered);
}
