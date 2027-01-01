//! Times `stroke_region` on saved outlines and on copies of a round outline.
//! usage: trial CASE ...   A case is a file of path data, or COPIESxSEGMENTS[:STEP[:WAVE]].
//! ROUNDS gives how often each one is timed.

use std::f64::consts::TAU;
use std::time::Instant;

use craft_pathops::stroke_region;
use kurbo::{Affine, BezPath, Point};

/// A round outline of `n` curves, with waves of the height `wave` on it.
fn outline(n: usize, wave: f64) -> BezPath {
    let at = |t: f64| {
        let r = 50.0 * (1.0 + wave * (t * (n / 8) as f64).cos());
        Point::new(r * t.cos(), r * t.sin())
    };
    let mut bp = BezPath::new();
    bp.move_to(at(0.0));
    for i in 0..n {
        let (a, b) = (TAU * i as f64 / n as f64, TAU * (i + 1) as f64 / n as f64);
        let end = if i + 1 == n { at(0.0) } else { at(b) };
        let (p, q) = (a + (b - a) / 3.0, a + (b - a) * 2.0 / 3.0);
        bp.curve_to(at(p), at(q), end);
    }
    bp.close_path();
    bp
}

fn case(name: &str) -> BezPath {
    if let Ok(text) = std::fs::read_to_string(name) {
        return BezPath::from_svg(&text).expect("path data");
    }
    let mut parts = name.split(':');
    let (copies, segments) = parts.next().and_then(|s| s.split_once('x')).expect("COPIESxSEGMENTS");
    let step: f64 = parts.next().map_or(0.0, |s| s.parse().expect("a step"));
    let wave: f64 = parts.next().map_or(0.0, |s| s.parse().expect("a wave"));
    let one = outline(segments.parse().expect("segments"), wave);
    (0..copies.parse::<usize>().expect("copies")).flat_map(|i| (Affine::translate((step * i as f64, 0.0)) * &one).elements().to_vec()).collect()
}

fn cpu() -> f64 {
    // User seconds of this thread's process, which the load of the host changes less than the time on the wall.
    let text = std::fs::read_to_string("/proc/self/schedstat").unwrap_or_default();
    text.split(' ').next().and_then(|n| n.parse::<f64>().ok()).unwrap_or(0.0) / 1e6
}

fn main() {
    let rounds: usize = std::env::var("ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(3);
    for name in std::env::args().skip(1) {
        let bp = case(&name);
        let (mut least, mut wall, mut made) = (f64::INFINITY, f64::INFINITY, 0);
        let mut of = String::new();
        for _ in 0..rounds {
            let (begun, before) = (Instant::now(), cpu());
            let region = stroke_region(std::slice::from_ref(&bp));
            least = least.min(cpu() - before);
            wall = wall.min(begun.elapsed().as_secs_f64() * 1e3);
            made = region.subpaths.iter().map(|sp| sp.anchors.len()).sum();
            let area: f64 = region.subpaths.iter().map(|sp| sp.signed_area()).sum();
            of = format!("contours {} area {:.6} of {} segments", region.subpaths.len(), area.abs(), bp.segments().count());
        }
        let short = name.rsplit('/').take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("/");
        println!("{short} {least:.2} {wall:.2} {made} {of}");
    }
}
