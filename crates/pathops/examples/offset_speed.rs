use craft_geom::PathData;
use craft_pathops::{Cap, Join, outline_stroke, try_offset_path};
use kurbo::BezPath;

fn points(i: usize) -> Vec<(f64, f64)> {
    let (x, y) = ((i % 64) as f64 * 60.0, (i / 64) as f64 * 60.0);
    let round = |v: f64| (v * 100.0).round() / 100.0;
    (0..25)
        .map(|k| {
            let kf = k as f64;
            (round(x + kf * 2.0), round(y + 20.0 + 12.0 * (kf * 0.6 + i as f64).sin() + (k * 7 % 5) as f64 * 0.3))
        })
        .collect()
}

fn lines(i: usize) -> PathData {
    let mut p = BezPath::new();
    for (k, pt) in points(i).into_iter().enumerate() {
        if k == 0 { p.move_to(pt) } else { p.line_to(pt) }
    }
    PathData::from_bezpath(&p)
}

fn smooth(i: usize) -> PathData {
    let pts = points(i);
    let at = |k: isize| pts[k.clamp(0, pts.len() as isize - 1) as usize];
    let mut p = BezPath::new();
    p.move_to(pts[0]);
    for k in 0..pts.len() as isize - 1 {
        let (a, b, c, d) = (at(k - 1), at(k), at(k + 1), at(k + 2));
        p.curve_to((b.0 + (c.0 - a.0) / 6.0, b.1 + (c.1 - a.1) / 6.0), (c.0 - (d.0 - b.0) / 6.0, c.1 - (d.1 - b.1) / 6.0), c);
    }
    PathData::from_bezpath(&p)
}

fn main() {
    let count = 2000;
    for (name, make) in [("lines", lines as fn(usize) -> PathData), ("smooth", smooth)] {
        let paths: Vec<PathData> = (0..count).map(make).collect();
        for op in ["offset", "outline"] {
            let mut best = f64::MAX;
            let mut anchors = 0;
            for _ in 0..5 {
                anchors = 0;
                let start = std::time::Instant::now();
                for p in &paths {
                    let out = if op == "offset" { try_offset_path(p, 3.0, Join::Miter, 4.0).unwrap_or_default() } else { outline_stroke(p, 2.0, Cap::Butt, Join::Miter, 4.0) };
                    anchors += out.subpaths.iter().map(|s| s.anchors.len()).sum::<usize>();
                }
                best = best.min(start.elapsed().as_secs_f64());
            }
            use std::hash::{Hash, Hasher};
            let mut h = std::hash::DefaultHasher::new();
            for p in &paths {
                let out = if op == "offset" { try_offset_path(p, 3.0, Join::Miter, 4.0).unwrap_or_default() } else { outline_stroke(p, 2.0, Cap::Butt, Join::Miter, 4.0) };
                format!("{out:?}").hash(&mut h);
            }
            println!("{name} {op} {:.1} ms, {anchors} anchors, art {:x}", best * 1000.0, h.finish());
        }
    }
}
