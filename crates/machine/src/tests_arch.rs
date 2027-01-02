//! Tests for the driver architecture: registry, jobs, protocols, transports.

use super::*;
use crate::protocol::parse_grbl_status;

fn square_paths() -> Vec<Vec<(f64, f64)>> {
    vec![vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]]
}

fn reg() -> &'static DeviceRegistry {
    assert!(DeviceRegistry::builtin_error().is_none(), "{:?}", DeviceRegistry::builtin_error());
    DeviceRegistry::builtin()
}

fn vinyl_job(caps: &Capabilities) -> CutJob {
    CutSettings::for_caps(caps, &Media::by_id(102).unwrap()).to_job(&square_paths(), &PlotOptions::default(), false)
}

#[test]
fn builtin_registry_parses_and_covers_every_model() {
    let r = reg();
    assert!(r.machines().len() >= 40);
    for m in Model::ALL {
        let caps = m.caps().expect("every Model has a registry row");
        assert_eq!(Model::by_id(&caps.id), Some(*m));
    }
    let pro = r.by_id("cameo-4-pro").unwrap();
    assert_eq!(pro.usb_ids(), Some((0x0b4d, 0x1139)));
    assert_eq!(pro.force.as_ref().map(|f| (f.min, f.max)), Some((1, 33)));
    assert!(pro.roll_feed && pro.overcut && pro.multi_pass);
    assert_eq!(r.by_firmware("CAMEO 4 PLUS V1.0").map(|c| c.id.as_str()), Some("cameo-4-plus"));
    assert_eq!(r.by_usb(0x3844, 0x0001).map(|c| c.id.as_str()), Some("cameo-5-alpha"));
}

#[test]
fn cricut_slots_exist_but_never_encode() {
    let r = reg();
    for id in ["cricut-joy", "cricut-explore-3", "cricut-maker-3", "cricut-venture"] {
        let caps = r.by_id(id).unwrap();
        assert_eq!(caps.protocol, ProtocolId::Unsupported);
        assert!(!caps.encodable());
        let job = vinyl_job(caps);
        let err = dry_run(caps, &job).unwrap_err();
        assert!(err.to_string().contains("not implemented"), "{err}");
        let mut d = MachineDriver::new(caps.clone(), Box::new(MockTransport::default()));
        assert!(d.send(&job, &mut NoHooks).is_err());
    }
}

#[test]
fn user_tables_add_and_override_machines() {
    let extra = r#"
[[machine]]
id = "my-roland"
name = "Roland GX-24 (HP-GL)"
vendor = "Roland"
protocol = "hpgl"
cut_width_mm = 584.0
tools = ["drag-blade"]

[[machine]]
id = "cameo-4"
name = "CAMEO 4 (my calibrated limits)"
protocol = "silhouette-cameo4"
cut_width_mm = 300.0
cut_length_mm = 3000.0
tools = ["autoblade"]
force = { min = 1, max = 20, unit = "steps" }
"#;
    let r = reg().with_overrides(extra).unwrap();
    let roland = r.by_id("my-roland").unwrap();
    let job = CutJob { operations: vec![Operation { holder: 1, paths: square_paths(), ..Operation::default() }], ..CutJob::default() };
    let p = dry_run(roland, &job).unwrap();
    assert_eq!(p.transcript().first().map(String::as_str), Some("IN;"));
    assert_eq!(r.by_id("cameo-4").and_then(|c| c.force.as_ref()).map(|f| f.max), Some(20));
    // Bad tables are errors, not panics.
    assert!(reg().with_overrides("[[machine]]\nid = \"x\"").is_err());
    assert!(DeviceRegistry::from_toml("[[machine]]\nid=\"a\"\nname=\"a\"\nprotocol=\"hpgl\"\nusb=\"zz\"").is_err());
    assert!(DeviceRegistry::from_toml("[[machine]]\nid=\"a\"\nname=\"a\"\nprotocol=\"warp-drive\"").is_err());
}

#[test]
fn multi_operation_jobs_retool_between_operations() {
    let caps = reg().by_id("cameo-4").unwrap();
    let job = CutJob {
        operations: vec![
            Operation {
                kind: OpKind::Draw,
                tool: Some(ToolKind::Pen),
                holder: 2,
                paths: square_paths(),
                settings: OpSettings { force: Some(10), speed: Some(10), ..OpSettings::default() },
                ..Operation::default()
            },
            Operation {
                kind: OpKind::Cut,
                tool: Some(ToolKind::AutoBlade),
                holder: 1,
                paths: square_paths(),
                settings: OpSettings { force: Some(20), speed: Some(5), depth: Some(3), passes: 2, ..OpSettings::default() },
                ..Operation::default()
            },
        ],
        mat: Mat::Cameo12x12,
        ..CutJob::default()
    };
    let lines = dry_run(caps, &job).unwrap().transcript();
    let j: Vec<&String> = lines.iter().filter(|l| l.starts_with('J')).collect();
    assert_eq!(j, ["J2", "J1"]);
    assert_eq!(lines.iter().filter(|l| l.starts_with("TG")).count(), 1);
    assert!(lines.iter().any(|l| l == "FC0,1,2"), "pen gets no blade offset");
    assert!(lines.iter().any(|l| l == "TF3,1"));
    assert_eq!(lines.iter().filter(|l| l.as_str() == "M0,0").count(), 3);
    let mut bad = job.clone();
    bad.operations[1].settings.force = Some(34);
    assert!(dry_run(caps, &bad).is_err());
}

#[test]
fn transport_specs_parse() {
    assert_eq!(TransportSpec::parse("usb").unwrap(), TransportSpec::Usb(None));
    assert_eq!(TransportSpec::parse("usb:1-4").unwrap(), TransportSpec::Usb(Some("1-4".into())));
    assert_eq!(TransportSpec::parse("/dev/ttyACM0@115200").unwrap(), TransportSpec::Serial { path: "/dev/ttyACM0".into(), baud: 115200 });
    assert_eq!(TransportSpec::parse("serial:COM3").unwrap(), TransportSpec::Serial { path: "COM3".into(), baud: 9600 });
    assert_eq!(TransportSpec::parse("tcp:10.0.0.5:9100").unwrap(), TransportSpec::Tcp("10.0.0.5:9100".into()));
    assert!(TransportSpec::parse("tcp:nohost").is_err());
    assert!(TransportSpec::parse("file:").is_err());
    assert!(TransportSpec::parse("serial:/dev/x@fast").is_err());
}

#[test]
fn spool_transport_skips_the_handshake() {
    let path = std::env::temp_dir().join(format!("stencilcraft-spool-{}.gpgl", std::process::id()));
    let caps = reg().by_id("cameo-4-pro").unwrap();
    let job = vinyl_job(caps);
    let t = TransportSpec::File(path.display().to_string()).open().unwrap();
    let mut d = MachineDriver::new(caps.clone(), t);
    let report = d.send(&job, &mut NoHooks).unwrap();
    d.close().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), report.bytes);
    assert!(bytes.starts_with(b"TG9\x03"), "no ESC init on a spool");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn driver_reports_events_and_status() {
    struct Log(Vec<DriverEvent>);
    impl SessionHooks for Log {
        fn event(&mut self, e: DriverEvent) {
            self.0.push(e);
        }
    }
    let caps = reg().by_id("cameo-4-pro").unwrap();
    let job = vinyl_job(caps);
    let mock = MockTransport::with_replies(&[b"CAMEO 4 PRO V1.02\x03", b"    1\x03", b"    0\x03", b"    2\x03"]);
    let mut d = MachineDriver::new(caps.clone(), Box::new(mock));
    let mut log = Log(Vec::new());
    d.send(&job, &mut log).unwrap();
    assert_eq!(log.0.first(), Some(&DriverEvent::Identified("CAMEO 4 PRO V1.02".into())));
    assert!(log.0.contains(&DriverEvent::Status(MachineStatus::Busy)));
    assert_eq!(log.0.last(), Some(&DriverEvent::Done));
    assert_eq!(d.status().unwrap(), MachineStatus::MediaUnloaded);
    // GP-GL has no documented pause.
    assert!(matches!(d.pause(), Err(MachineError::Unsupported(_))));
}

#[test]
fn gcode_protocol_encodes_and_controls_grbl() {
    let caps = reg().by_id("grbl-laser").unwrap();
    let job = CutJob {
        operations: vec![Operation {
            tool: Some(ToolKind::Laser),
            holder: 1,
            paths: vec![vec![(0.0, 0.0), (10.0, 0.0), (10.0, 5.0)]],
            settings: OpSettings { force: Some(800), speed: Some(1200), ..OpSettings::default() },
            ..Operation::default()
        }],
        media_size_mm: Some((400.0, 400.0)),
        ..CutJob::default()
    };
    assert_eq!(
        dry_run(caps, &job).unwrap().transcript(),
        vec!["G21", "G90", "G17", "M5", "G0 X0 Y5", "M4 S800", "G1 X10 Y5 F1200", "G1 X10 Y0 F1200", "M5", "G0 X0 Y0"]
    );
    let mut over = job.clone();
    over.operations[0].settings.force = Some(1001);
    assert!(dry_run(caps, &over).is_err());
    // Send-response streaming: every line acked; an error reply stops with M5.
    let acks: Vec<&[u8]> = vec![b"ok\r\n"; 10];
    let mut d = MachineDriver::new(caps.clone(), Box::new(MockTransport::with_replies(&acks)));
    d.send(&job, &mut NoHooks).unwrap();
    let mut d = MachineDriver::new(caps.clone(), Box::new(MockTransport::with_replies(&[b"ok\r\n", b"error:22\r\n"])));
    let err = d.send(&job, &mut NoHooks).unwrap_err();
    assert!(err.to_string().contains("error:22"));
    assert_eq!(parse_grbl_status("<Hold:0|MPos:0,0,0>"), MachineStatus::Paused);
    assert_eq!(parse_grbl_status("<Idle|MPos:0,0,0>"), MachineStatus::Ready);
    let mut mock = MockTransport::default();
    let p = protocol_for(ProtocolId::Gcode);
    p.pause(&mut mock).unwrap();
    p.resume(&mut mock).unwrap();
    p.cancel(&mut mock).unwrap();
    assert_eq!(mock.written, b"!~\x18".to_vec());
}

#[test]
fn probing_identifies_a_machine_over_any_transport() {
    let mut mock = MockTransport::with_replies(&[b"CAMEO 5 ALPHA PLUS V1.0\x03"]);
    let found = reg().probe(&mut mock).unwrap();
    assert_eq!(found.map(|c| c.id.as_str()), Some("cameo-5-alpha-plus"));
    assert_eq!(mock.written, b"\x1b\x04FG\x03".to_vec());
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Vec<(f64, f64)> {
    vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)]
}

fn travel(paths: &[Vec<(f64, f64)>]) -> f64 {
    let mut head = (0.0, 0.0);
    let mut total = 0.0;
    for p in paths {
        let (Some(&a), Some(&b)) = (p.first(), p.last()) else {
            continue;
        };
        total += (a.0 - head.0).hypot(a.1 - head.1);
        head = b;
    }
    total
}

#[test]
fn interior_contours_are_cut_before_their_outline() {
    let outer = rect(0.0, 0.0, 100.0, 100.0);
    let hole = rect(40.0, 40.0, 20.0, 20.0);
    let dot = rect(45.0, 45.0, 5.0, 5.0);
    for order in [CutOrder::None, CutOrder::Speed, CutOrder::Roller] {
        let got = order_paths(vec![outer.clone(), hole.clone(), dot.clone()], order, true);
        assert_eq!(got, vec![dot.clone(), hole.clone(), outer.clone()], "{order:?}");
    }
    // Off + no sort keeps document order.
    let got = order_paths(vec![outer.clone(), hole.clone()], CutOrder::None, false);
    assert_eq!(got, vec![outer, hole]);
}

#[test]
fn roller_order_is_monotonic_in_the_feed_axis() {
    let paths: Vec<_> = [70.0, 10.0, 50.0, 30.0, 90.0].iter().enumerate().map(|(i, &y)| rect(i as f64 * 15.0, y, 10.0, 5.0)).collect();
    let got = order_paths(paths, CutOrder::Roller, true);
    let tops: Vec<f64> = got.iter().map(|p| p[0].1).collect();
    assert_eq!(tops, vec![10.0, 30.0, 50.0, 70.0, 90.0]);
}

#[test]
fn speed_order_reduces_travel_versus_no_sort() {
    // A scattered grid in a deliberately bad document order.
    let paths: Vec<_> = (0..25)
        .map(|i| {
            let k = (i * 7) % 25;
            rect(f64::from(k % 5) * 30.0, f64::from(k / 5) * 30.0, 5.0, 5.0)
        })
        .collect();
    let none = order_paths(paths.clone(), CutOrder::None, true);
    let speed = order_paths(paths, CutOrder::Speed, true);
    assert_eq!(none.len(), speed.len());
    assert!(travel(&speed) < travel(&none) * 0.5, "{} vs {}", travel(&speed), travel(&none));
}

#[test]
fn closed_overcut_extends_past_the_start_by_its_length() {
    let sq = rect(0.0, 0.0, 10.0, 10.0);
    let ext = extend_closed(&sq, 2.5);
    assert_eq!(ext.len(), sq.len() + 1);
    assert_eq!(ext.last(), Some(&(2.5, 0.0)));
    // Longer than the first segment: wraps onto the next one.
    assert_eq!(extend_closed(&sq, 12.0).last(), Some(&(10.0, 2.0)));
    // Open paths are untouched.
    let open = vec![(0.0, 0.0), (10.0, 0.0)];
    assert_eq!(extend_closed(&open, 2.0), open);
    // Bounded at validation.
    let caps = reg().by_id("cameo-4").unwrap();
    let mut job = vinyl_job(caps);
    for bad in [f64::NAN, -1.0, MAX_CLOSED_OVERCUT_MM + 0.1] {
        job.closed_overcut_mm = bad;
        assert!(dry_run(caps, &job).is_err(), "{bad}");
    }
    job.closed_overcut_mm = 1.0;
    let with = dry_run(caps, &job).unwrap();
    job.closed_overcut_mm = 0.0;
    let without = dry_run(caps, &job).unwrap();
    assert_eq!(with.transcript().len(), without.transcript().len() + 1);
}

#[test]
fn mirror_flips_about_the_media_centre_at_job_build_time() {
    let caps = reg().by_id("cameo-4").unwrap();
    let mut job = vinyl_job(caps);
    job.media_size_mm = Some((200.0, 300.0));
    job.mirror = true;
    let built = apply_job_settings(caps, &job).unwrap();
    let xs: Vec<f64> = built.operations[0].paths[0].iter().map(|p| p.0).collect();
    assert_eq!(xs, vec![200.0, 190.0, 190.0, 200.0, 200.0]);
    // The job itself (and so the document) is untouched.
    assert_eq!(job.operations[0].paths, square_paths());
    dry_run(caps, &job).unwrap();
    // Mirroring with print-and-cut marks is refused.
    job.registration =
        Some(Registration { width_mm: 150.0, length_mm: 150.0, origin_right_mm: 0.0, origin_down_mm: 0.0, search: false, quad: false });
    assert!(dry_run(caps, &job).is_err());
}

fn path_len(paths: &[Vec<(f64, f64)>]) -> f64 {
    paths.iter().flat_map(|p| p.windows(2)).map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1)).sum()
}

#[test]
fn weld_on_cut_removes_the_doubled_overlap() {
    // Two 20 mm squares overlapping by 10 mm: 160 mm of cut, 100 mm welded.
    let two = vec![rect(0.0, 0.0, 20.0, 20.0), rect(10.0, 0.0, 20.0, 20.0)];
    let welded = weld_paths(two.clone());
    assert_eq!(welded.len(), 1);
    assert!((path_len(&welded) - 100.0).abs() < 1e-6, "{}", path_len(&welded));
    // A ring keeps its hole; an open path passes through.
    let ring = vec![rect(0.0, 0.0, 30.0, 30.0), rect(10.0, 10.0, 10.0, 10.0), vec![(40.0, 0.0), (50.0, 0.0)]];
    let w = weld_paths(ring.clone());
    assert_eq!(w.len(), 3);
    assert!((path_len(&w) - path_len(&ring)).abs() < 1e-6);
    // Through the job: off by default, one path when on; the job is untouched.
    let caps = reg().by_id("cameo-4").unwrap();
    let mut job = vinyl_job(caps);
    job.operations[0].paths = two.clone();
    let moves = |j: &CutJob| {
        let t = dry_run(caps, j).unwrap().transcript();
        t.iter().filter(|l| l.starts_with('M')).count()
    };
    let without = moves(&job);
    job.weld = true;
    let built = apply_job_settings(caps, &job).unwrap();
    assert_eq!(built.operations[0].paths.len(), 1);
    assert_eq!(moves(&job), without - 1, "one path to cut, not two");
    assert_eq!(job.operations[0].paths, two);
}

fn two_layers() -> Vec<LayerPaths> {
    vec![
        LayerPaths { name: "Line #ff0000".into(), color: Some("#ff0000".into()), paths: vec![rect(0.0, 0.0, 10.0, 10.0)] },
        LayerPaths { name: "score".into(), color: None, paths: vec![rect(20.0, 0.0, 10.0, 10.0)] },
    ]
}

#[test]
fn cut_by_layer_skips_assigns_holders_and_overrides() {
    let caps = reg().by_id("cameo-4").unwrap();
    // No settings: one operation, as before.
    let mut job = vinyl_job(caps);
    job.split_layers(two_layers(), &[]).unwrap();
    assert_eq!(job.operations.len(), 1);
    assert_eq!(job.operations[0].paths.len(), 2);
    // Skip a layer by colour: its paths drop out.
    let mut job = vinyl_job(caps);
    let skip = LayerSettings::parse("#FF0000:skip").unwrap();
    job.split_layers(two_layers(), &[skip]).unwrap();
    assert_eq!(job.operations.len(), 1);
    assert_eq!(job.operations[0].paths, vec![rect(20.0, 0.0, 10.0, 10.0)]);
    // Tool 2 with its own passes/force/speed reaches the transcript.
    let mut job = vinyl_job(caps);
    let ls = LayerSettings::parse("score:tool=2,passes=2,force=7,speed=3").unwrap();
    job.split_layers(two_layers(), &[ls]).unwrap();
    assert_eq!(job.operations.len(), 2);
    let lines = dry_run(caps, &job).unwrap().transcript();
    let j: Vec<&String> = lines.iter().filter(|l| l.starts_with('J')).collect();
    assert_eq!(j, ["J1", "J2"]);
    assert!(lines.iter().any(|l| l == "FX7,2"), "{lines:?}");
    assert!(lines.iter().any(|l| l == "!3,2"), "{lines:?}");
    // Bad overrides are refused with the layer named; unknown layers too.
    for spec in ["score:passes=50", "score:tool=3", "score:force=999"] {
        let mut job = vinyl_job(caps);
        job.split_layers(two_layers(), &[LayerSettings::parse(spec).unwrap()]).unwrap();
        let err = dry_run(caps, &job).unwrap_err().to_string();
        assert!(err.contains("layer score"), "{spec}: {err}");
    }
    let mut job = vinyl_job(caps);
    let missing = LayerSettings::parse("nope:skip").unwrap();
    assert!(job.split_layers(two_layers(), &[missing]).is_err());
    for spec in ["noname", "a:passes=x", "a:colour=1"] {
        assert!(LayerSettings::parse(spec).is_err(), "{spec}");
    }
}

#[test]
fn an_override_matches_its_id_in_any_case() {
    let row = |id: &str| format!("[[machine]]\nid = \"{id}\"\nname = \"mine\"\nprotocol = \"silhouette-cameo4\"\ncut_width_mm = 200.0\n");
    for id in ["Cameo-4", " cameo-4 "] {
        let r = reg().with_overrides(&row(id)).unwrap();
        assert_eq!(r.machines().len(), reg().machines().len());
        for asked in ["cameo-4", "CAMEO-4 "] {
            let caps = r.by_id(asked).unwrap();
            assert_eq!((caps.id.as_str(), caps.cut_width_mm), ("cameo-4", Some(200.0)));
        }
    }
    let twice = format!("{}{}", row("mine"), row("Mine"));
    assert!(matches!(reg().with_overrides(&twice), Err(MachineError::Config(m)) if m.contains("duplicated")));
}

#[test]
fn a_range_the_protocol_cannot_send_is_refused() {
    for (protocol, setting, sent) in [
        ("gpgl", "force", false),
        ("gpgl", "speed", true),
        ("dmpl", "force", false),
        ("dmpl", "speed", false),
        ("hpgl", "force", true),
        ("hpgl", "speed", true),
        ("gcode", "force", true),
    ] {
        let row = format!("[[machine]]\nid = \"mine\"\nname = \"mine\"\nprotocol = \"{protocol}\"\n{setting} = {{ min = 1, max = 300 }}\n");
        match reg().with_overrides(&row) {
            Ok(_) => assert!(sent, "{protocol} {setting}"),
            Err(MachineError::Config(m)) => assert!(!sent && m.contains(setting) && m.contains("panel"), "{protocol} {setting}: {m}"),
            Err(e) => panic!("{protocol} {setting}: {e}"),
        }
    }
}

#[test]
fn a_custom_profile_cuts_on_the_model_its_firmware_names() {
    let program = CutProgram { commands: vec![Command::Raw("M0,0".into())], framing: Framing::Etx, ..CutProgram::default() };
    for (protocol, firmware, version, accepted) in [
        ("silhouette-cameo4", Some("CAMEO 4"), "CAMEO 4 V1.20", true),
        ("silhouette-cameo4", Some("Cameo 4"), "CAMEO 4 V1.20", true),
        ("silhouette-cameo4", Some("CAMEO 4 V1.20"), "CAMEO 4 V1.20", true),
        ("silhouette-cameo4", Some("CAMEO 4 V1.20"), "CAMEO 4 V1.30", false),
        ("silhouette-cameo4", Some("CAMEO 4"), "CAMEO 4 PRO V1.02", false),
        ("silhouette-cameo4", Some("CAMEO"), "CAMEO 4 V1.20", false),
        ("silhouette-cameo4", None, "CAMEO 4 V1.20", false),
        ("silhouette-legacy", Some("CAMEO 4"), "CAMEO 4 V1.20", false),
    ] {
        let firmware_line = firmware.map(|f| format!("firmware = \"{f}\"\n")).unwrap_or_default();
        let row = format!("[[machine]]\nid = \"my-cameo\"\nname = \"mine\"\nprotocol = \"{protocol}\"\n{firmware_line}");
        let r = reg().with_overrides(&row).unwrap();
        let caps = r.by_id("my-cameo").unwrap();
        let mut mock = MockTransport::with_replies(&[format!("{version}\x03").as_bytes(), b"0\x03"]);
        let sent = protocol_for(caps.protocol).send(&mut mock, caps, &program, &mut NoHooks);
        assert_eq!(mock.written.ends_with(b"M0,0\x03"), accepted, "{firmware:?} {version}");
        match sent {
            Ok(_) => assert!(accepted, "{firmware:?} {version}"),
            Err(e) => assert!(!accepted && e.to_string().contains("encoded for my-cameo"), "{firmware:?} {version}: {e}"),
        }
    }
}

#[test]
fn a_job_without_a_speed_gets_a_feed_the_machine_allows() {
    for (range, feed) in [(Some((1500, 2000)), "F1500"), (Some((10, 500)), "F500"), (Some((1, 60000)), "F1000"), (None, "F1000")] {
        let mut caps = reg().by_id("grbl-laser").unwrap().clone();
        caps.speed = range.map(|(min, max)| Range { min, max, unit: String::new() });
        let op = Operation { tool: Some(ToolKind::Laser), holder: 1, paths: square_paths(), ..Operation::default() };
        let job = CutJob { operations: vec![op], media_size_mm: Some((400.0, 400.0)), ..CutJob::default() };
        let lines = dry_run(&caps, &job).unwrap().transcript();
        let cuts: Vec<&String> = lines.iter().filter(|l| l.starts_with("G1 ")).collect();
        assert!(!cuts.is_empty() && cuts.iter().all(|l| l.ends_with(&format!(" {feed}"))), "{range:?}: {lines:?}");
    }
    // A range without a feed that moves the machine is refused when the table is read.
    let row = "[[machine]]\nid = \"mine\"\nname = \"mine\"\nprotocol = \"gcode\"\nspeed = { min = 0, max = 0 }\n";
    assert!(matches!(reg().with_overrides(row), Err(MachineError::Config(m)) if m.contains("speed range")));
}

/// A scripted link on which the numbered reads and writes (from 1) fail. A failing write still
/// delivers the first half of its bytes. `waiting` is input that has arrived before the session.
#[derive(Default)]
struct Faulty {
    link: MockTransport,
    reads: usize,
    writes: usize,
    bad_read: usize,
    bad_write: usize,
    waiting: Vec<u8>,
}

impl Transport for Faulty {
    fn write(&mut self, data: &[u8]) -> Result<usize, MachineError> {
        self.writes += 1;
        if self.writes == self.bad_write {
            self.link.write(&data[..data.len() / 2])?;
            return Err(MachineError::Transport("write failed".into()));
        }
        self.link.write(data)
    }
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, MachineError> {
        if !self.waiting.is_empty() {
            let n = buf.len().min(self.waiting.len());
            buf[..n].copy_from_slice(&self.waiting[..n]);
            self.waiting.drain(..n);
            return Ok(n);
        }
        self.reads += 1;
        if self.reads == self.bad_read { Err(MachineError::Transport("read failed".into())) } else { self.link.read(buf) }
    }
    fn take_waiting(&mut self) -> Result<Vec<u8>, MachineError> {
        Ok(std::mem::take(&mut self.waiting))
    }
}

fn grbl_program(lines: &[&str]) -> CutProgram {
    CutProgram { commands: lines.iter().map(|l| Command::Raw((*l).into())).collect(), framing: Framing::Newline, ..CutProgram::default() }
}

#[test]
fn every_failed_grbl_send_switches_the_tool_off_and_says_what_is_known() {
    const ACCEPTED: &str = "the controller accepted M5, which switches the laser or spindle off";
    const CHECK: &str = "M5 was sent, check that the laser or spindle is off";
    const ON: &str = "M5 could not be sent: the laser or spindle may still be on";
    let transport = |e: &str| MachineError::Transport(e.into());
    let protocol = |e: &str| MachineError::Protocol(e.into());
    let silent = |then: &'static [u8]| [vec![b"ok\r\n".as_slice()], vec![b"".as_slice(); 30], vec![then]].concat();
    let ok = b"ok\r\n".as_slice();
    // Name, replies, failing read and write, what was written, the error.
    let cases = [
        ("read error", vec![ok, ok], 3, 0, "G21\nM4 S800\nG1 X9\nM5\n", transport(&format!("read failed; {CHECK}"))),
        ("read error, then both answers", vec![ok, b"ok\r\nok\r\n"], 2, 0, "G21\nM4 S800\nM5\n", transport(&format!("read failed; {ACCEPTED}"))),
        (
            "read error, then a rejected line and M5",
            vec![ok, b"error:22\r\nok\r\n"],
            2,
            0,
            "G21\nM4 S800\nM5\n",
            transport(&format!("read failed; {ACCEPTED}")),
        ),
        // The part of the line that arrived is made invalid, so that it is not run.
        ("write error", vec![ok, b"error:1\r\n", ok], 0, 2, "G21\nM4 S)*\nM5\n", transport(&format!("write failed; {CHECK}"))),
        (
            "rejected line",
            vec![ok, b"error:2", b"2\r\n", ok],
            0,
            0,
            "G21\nM4 S800\nM5\n",
            protocol(&format!("controller rejected `M4 S800`: error:22; {ACCEPTED}")),
        ),
        (
            "rejected M5",
            vec![ok, b"error:22\r\n", b"error:9\r\n"],
            0,
            0,
            "G21\nM4 S800\nM5\n",
            protocol(&format!("controller rejected `M4 S800`: error:22; {CHECK}")),
        ),
        ("alarm", vec![ok, b"ALARM:1\r\n", ok], 0, 0, "G21\nM4 S800\nM5\n", protocol(&format!("controller rejected `M4 S800`: ALARM:1; {CHECK}"))),
        ("no ok", silent(b""), 0, 0, "G21\nM4 S800\nM5\n", protocol(&format!("no `ok` for `M4 S800`; {CHECK}"))),
        ("one late ok", silent(b"ok\r\n"), 0, 0, "G21\nM4 S800\nM5\n", protocol(&format!("no `ok` for `M4 S800`; {CHECK}"))),
        ("no ok, no M5", silent(b""), 0, 3, "G21\nM4 S800\nM", protocol(&format!("no `ok` for `M4 S800`; {ON}"))),
    ];
    let caps = reg().by_id("grbl-laser").unwrap();
    for (name, replies, bad_read, bad_write, written, error) in cases {
        let mut t = Faulty { link: MockTransport::with_replies(&replies), bad_read, bad_write, ..Faulty::default() };
        let sent = protocol_for(ProtocolId::Gcode).send(&mut t, caps, &grbl_program(&["G21", "M4 S800", "G1 X9", "M5"]), &mut NoHooks);
        assert_eq!(sent, Err(error), "{name}");
        assert_eq!(String::from_utf8_lossy(&t.link.written), written, "{name}");
    }
}

#[test]
fn an_answer_to_an_earlier_job_does_not_answer_the_next() {
    let caps = reg().by_id("grbl-laser").unwrap();
    let gcode = protocol_for(ProtocolId::Gcode);
    let program = grbl_program(&["G21", "G90"]);
    let mut mock = MockTransport::with_replies(&[b"error:22\r\n", b"ok\r\n", b"error:9\r\n"]);
    assert!(gcode.send(&mut mock, caps, &program, &mut NoHooks).unwrap_err().to_string().contains("error:22"));
    assert!(gcode.send(&mut mock, caps, &program, &mut NoHooks).unwrap_err().to_string().contains("`G21`: error:9"));
    assert_eq!(mock.written, b"G21\nM5\nG21\nM5\n");

    // Input that waits before the first line: old answers are dropped, a failed startup line stops the job.
    // A startup line that has only begun is read to its end before the first line of the job.
    let ok = b"ok\r\n".as_slice();
    let cases = [
        ("error:22\r\nok\r\n>G54:ok\r\n", vec![ok, ok], "G21\nG90\n"),
        ("Grbl 1.1h\r\n>G54:error:9\r\n", vec![ok], "M5\n"),
        ("Grbl 1.1h\r\n>G54:error:", vec![b"9\r\n".as_slice(), ok], "M5\n"),
        (">G54:", vec![b"".as_slice(), ok], "M5\n"),
        (">G54:o", vec![b"k\r\n".as_slice(), ok, ok], "G21\nG90\n"),
        ("o", vec![b"k\r\n".as_slice(), b"error:9\r\n", ok], "G21\nM5\n"),
    ];
    for (waiting, replies, written) in cases {
        let mut t = Faulty { link: MockTransport::with_replies(&replies), waiting: waiting.into(), ..Faulty::default() };
        let sent = gcode.send(&mut t, caps, &program, &mut NoHooks);
        assert_eq!(sent.is_ok(), written == "G21\nG90\n", "{sent:?}");
        assert_eq!(String::from_utf8_lossy(&t.link.written), written);
    }
}

#[test]
fn a_late_answer_is_not_read_as_the_firmware_name() {
    let mut t = Faulty { link: MockTransport::with_replies(&[b"CAMEO 4 V1.20\x03"]), waiting: b"0\x03".to_vec(), ..Faulty::default() };
    assert_eq!(reg().probe(&mut t).unwrap().map(|m| m.id.as_str()), Some("cameo-4"));
}

#[test]
fn a_grbl_status_report_in_pieces_is_read_whole() {
    let cases: [(&[&[u8]], MachineStatus); 4] = [
        (&[b"<I", b"dle|MPos:0,0,0>"], MachineStatus::Ready),
        (&[b"ok\r\n", b"<Run|MPos:0,0,0>\r\n"], MachineStatus::Busy),
        (&[b"<Idle"], MachineStatus::Ready),
        (&[b"ok\r\n"], MachineStatus::Unknown("ok".into())),
    ];
    for (replies, status) in cases {
        assert_eq!(protocol_for(ProtocolId::Gcode).status(&mut MockTransport::with_replies(replies)).unwrap(), status, "{replies:?}");
    }
}

#[test]
fn grbl_startup_failure_does_not_advance_the_job() {
    #[derive(Default)]
    struct Log(Vec<DriverEvent>);
    impl SessionHooks for Log {
        fn event(&mut self, event: DriverEvent) {
            self.0.push(event);
        }
    }

    let caps = reg().by_id("grbl-laser").unwrap();
    let protocol = protocol_for(ProtocolId::Gcode);
    let program =
        CutProgram { commands: vec![Command::Raw("G21".into()), Command::Raw("G90".into())], framing: Framing::Newline, ..CutProgram::default() };
    for reply in [b">G54G20:error:9\r\n".as_slice(), b">:error:7\r\nok\r\n"] {
        let mut mock = MockTransport::with_replies(&[reply, b"ok\r\n"]);
        let mut log = Log::default();
        let err = protocol.send(&mut mock, caps, &program, &mut log).unwrap_err();
        assert!(err.to_string().contains("error:"));
        assert_eq!(mock.written, b"G21\nM5\n");
        assert!(!log.0.contains(&DriverEvent::Done));
    }

    // A startup success line is not the acknowledgement of the first job line:
    // the following error belongs to G21, and G90 is never sent.
    let mut mock = MockTransport::with_replies(&[b">G54G20:ok\r\n", b"error:9\r\n"]);
    let mut log = Log::default();
    let err = protocol.send(&mut mock, caps, &program, &mut log).unwrap_err();
    assert!(err.to_string().contains("`G21`"), "{err}");
    assert_eq!(mock.written, b"G21\nM5\n");
    assert!(!log.0.contains(&DriverEvent::Done));
}
