//! Grbl-style G-code for lasers and knife/pen CNCs, from a `CutJob`. Force is
//! the spindle/laser power `S` (Grbl `$30`, default 0–1000), speed the feed in
//! mm/min. The lines are written by `craft-gcode`; its `grbl` module has
//! the real-time commands (`?` status, `!` feed hold, `~` resume, `0x18` soft
//! reset) and the reply parsers. This file maps the job onto them (y-up flip,
//! per-operation feed and power) and runs the send-response session.

use std::time::Duration;

use super::{DriverEvent, MachineStatus, Protocol, SendReport, SessionHooks, refused};
use crate::transport::collect;
use crate::{Capabilities, Command, CutJob, CutProgram, Framing, MachineError, ProtocolId, Transport};
use craft_gcode::grbl::{self, Ack, State};
use craft_gcode::{Settings, Writer};

/// Feed used when an operation leaves speed to the machine (the G-code
/// exporter's documented default), or the nearest feed in the machine's
/// range; `G1` without a feed is a Grbl error.
const DEFAULT_FEED: u32 = 1000;
/// Reads to wait for one line's `ok`.
const ACK_READS: usize = 30;

/// How long the controller may take to answer the line that switches the tool off.
const TOOL_OFF_WAIT: Duration = Duration::from_secs(2);
/// How long the rest of a startup line that has begun may take.
const STARTUP_WAIT: Duration = Duration::from_secs(2);

/// What became of the last line when a job is abandoned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastLine {
    /// The controller answered it, or none was sent.
    Answered,
    /// Its answer can still arrive.
    Unanswered,
    /// The write failed, so a part of the line can be in the controller's buffer.
    Cut,
}

/// A failed send: the cause, and where the last line stood.
type Failure = (MachineError, LastLine);

fn text(reply: &[u8]) -> String {
    String::from_utf8_lossy(reply).into_owned()
}

/// What the controller said about a line, once the line that says it is complete.
fn full_ack(reply: &[u8]) -> Option<Ack> {
    let end = reply.iter().rposition(|b| *b == b'\n')?;
    grbl::parse_ack(&text(reply.get(..=end)?))
}

/// The answers to job lines in `reply`, in the order of the lines: each line gets one `ok` or `error`.
fn answers(reply: &str) -> impl Iterator<Item = &str> {
    reply.lines().map(str::trim).filter(|l| *l == "ok" || l.starts_with("error"))
}

/// Switches the laser or spindle off after a failed send. Returns `cause` with what is known
/// about the tool added to its text.
fn abort(t: &mut dyn Transport, (cause, last): Failure) -> MachineError {
    // A failed write can leave the first part of a line behind, which can be a shorter move. The
    // controller refuses a line with an asterisk in it as a whole, so that move is not run. The
    // bracket ends a comment that the part can stop in. A move before a `;` comment is complete.
    let lead = if last == LastLine::Cut { ")*\n" } else { "" };
    let note = match t.write(format!("{lead}{}\n", grbl::TOOL_OFF).as_bytes()) {
        Err(_) => "M5 could not be sent: the laser or spindle may still be on",
        Ok(_) if tool_off_confirmed(t, last) => "the controller accepted M5, which switches the laser or spindle off",
        Ok(_) => "M5 was sent, check that the laser or spindle is off",
    };
    let add = |e: String| format!("{e}; {note}");
    match cause {
        MachineError::Transport(e) => MachineError::Transport(add(e)),
        MachineError::Protocol(e) => MachineError::Protocol(add(e)),
        MachineError::Limit(e) => MachineError::Limit(add(e)),
        MachineError::Config(e) => MachineError::Config(add(e)),
        MachineError::Unsupported(e) => MachineError::Unsupported(add(e)),
    }
}

/// Reads the answer to the tool-off line, so that it does not answer a later job's line. Only an
/// `ok` that can't belong to an earlier line counts.
fn tool_off_confirmed(t: &mut dyn Transport, last: LastLine) -> bool {
    // How many lines before the tool-off line can still get their answer.
    let earlier = match last {
        LastLine::Answered => 0,
        LastLine::Unanswered => 1,
        // The line, when all of it arrived, and the asterisk.
        LastLine::Cut => 2,
    };
    let mut reply = Vec::new();
    let complete = |r: &[u8]| r.ends_with(b"\n") && answers(&text(r)).nth(earlier).is_some();
    let read = collect(t, &mut reply, Some(TOOL_OFF_WAIT), &complete);
    last != LastLine::Cut && read.is_ok() && answers(&text(&reply)).nth(earlier) == Some("ok")
}

/// Sends the program line by line, each after the `ok` for the one before. Returns the bytes sent.
fn stream_lines(t: &mut dyn Transport, program: &CutProgram, total: usize, hooks: &mut dyn SessionHooks) -> Result<usize, Failure> {
    // An `ok` for an earlier job must not answer the first line. A startup line that failed
    // leaves the controller in another state than the job expects.
    let mut waiting = t.take_waiting().map_err(|e| (e, LastLine::Answered))?;
    let unfinished = |r: &[u8]| r.rsplit(|b| *b == b'\n').next().is_some_and(|l| l.trim_ascii_start().starts_with(b">"));
    if unfinished(&waiting) {
        collect(t, &mut waiting, Some(STARTUP_WAIT), &|r| !unfinished(r)).map_err(|e| (e, LastLine::Answered))?;
    }
    let incomplete = unfinished(&waiting);
    let waiting = text(&waiting);
    for line in waiting.lines().map(str::trim).filter(|l| l.starts_with('>')) {
        if grbl::parse_ack(line) == Some(Ack::Rejected) {
            return Err((MachineError::Protocol(format!("the controller's startup line failed: {line}")), LastLine::Answered));
        }
    }
    if incomplete {
        return Err((MachineError::Protocol("the controller's startup report is incomplete".to_string()), LastLine::Answered));
    }
    let mut bytes = 0;
    for cmd in &program.commands {
        let line = cmd.to_ascii();
        bytes += t.write(format!("{line}\n").as_bytes()).map_err(|e| (e, LastLine::Cut))?;
        let mut reply = Vec::new();
        let mut ack = None;
        for _ in 0..ACK_READS {
            if !collect(t, &mut reply, None, &|r| full_ack(r).is_some()).map_err(|e| (e, LastLine::Unanswered))? {
                hooks.wait();
                continue;
            }
            ack = grbl::parse_ack(&text(&reply));
            if ack.is_some() {
                break;
            }
        }
        let reply = text(&reply);
        match ack {
            Some(Ack::Ok) => hooks.event(DriverEvent::Sent { bytes, total }),
            Some(Ack::Rejected) => {
                let last = if answers(&reply).next().is_some() { LastLine::Answered } else { LastLine::Unanswered };
                return Err((MachineError::Protocol(format!("controller rejected `{line}`: {}", reply.trim())), last));
            }
            None => return Err((MachineError::Protocol(format!("no `ok` for `{line}`")), LastLine::Unanswered)),
        }
    }
    Ok(bytes)
}

pub struct GcodeProtocol;

/// Decode a Grbl status report (`<Idle|MPos:…>`).
pub fn parse_grbl_status(reply: &str) -> MachineStatus {
    match grbl::parse_status(reply) {
        None => MachineStatus::Unknown(reply.trim().to_string()),
        Some(State::Idle) => MachineStatus::Ready,
        Some(State::Run | State::Jog | State::Home) => MachineStatus::Busy,
        Some(State::Hold | State::Door) => MachineStatus::Paused,
        Some(State::Alarm) => MachineStatus::Error("alarm".to_string()),
        Some(State::Check) => MachineStatus::Unknown("Check".to_string()),
        Some(State::Sleep) => MachineStatus::Unknown("Sleep".to_string()),
        Some(State::Other(word)) => MachineStatus::Unknown(word),
    }
}

impl Protocol for GcodeProtocol {
    fn id(&self) -> ProtocolId {
        ProtocolId::Gcode
    }

    fn encode(&self, caps: &Capabilities, job: &CutJob) -> Result<CutProgram, MachineError> {
        let default_feed = caps.speed.as_ref().map_or(DEFAULT_FEED, |r| DEFAULT_FEED.min(r.max).max(r.min));
        let Some(prepared) = job.neutral().prepare().map_err(refused)? else {
            return Ok(CutProgram::default());
        };
        let bb = prepared.bbox_mm;
        let (dm, rm) = (job.origin_down_mm, job.origin_right_mm);
        let mut w = Writer::bare(Settings::default()).map_err(refused)?;
        for (op, paths) in job.operations.iter().zip(&prepared.operations) {
            let feed = op.settings.speed.unwrap_or(default_feed);
            w.set_feed(f64::from(feed)).map_err(refused)?;
            let power = op.settings.force.unwrap_or(0);
            for path in paths {
                // G-code is y-up: flip about the design's bottom edge.
                let pts: Vec<(f64, f64)> = path.iter().map(|&(x, y)| (x + rm, bb.2 - y + dm)).collect();
                w.contour(&pts, false, power).map_err(refused)?;
            }
        }
        let commands = w.finish().lines().map(|l| Command::Raw(l.to_string())).collect();
        Ok(CutProgram { commands, bbox_mm: Some(bb), framing: Framing::Newline, registration_wait: None })
    }

    fn status(&self, t: &mut dyn Transport) -> Result<MachineStatus, MachineError> {
        t.write(&[grbl::STATUS_QUERY])?;
        let mut reply = Vec::new();
        let report = |r: &[u8]| r.iter().position(|b| *b == b'<').and_then(|at| r.get(at..)).map(<[u8]>::to_vec);
        collect(t, &mut reply, None, &|r| report(r).is_some_and(|r| r.contains(&b'>')))?;
        // An `ok` for an earlier line can come before the report.
        Ok(parse_grbl_status(&text(&report(&reply).unwrap_or(reply))))
    }

    fn pause(&self, t: &mut dyn Transport) -> Result<(), MachineError> {
        t.write(&[grbl::FEED_HOLD]).map(|_| ())
    }

    fn resume(&self, t: &mut dyn Transport) -> Result<(), MachineError> {
        t.write(&[grbl::CYCLE_START]).map(|_| ())
    }

    fn cancel(&self, t: &mut dyn Transport) -> Result<(), MachineError> {
        t.write(&[grbl::SOFT_RESET]).map(|_| ())
    }

    /// Send-response streaming: one line, wait for `ok`. Any failure sends
    /// `M5`, and the error says whether the controller accepted it.
    fn send(
        &self,
        t: &mut dyn Transport,
        _caps: &Capabilities,
        program: &CutProgram,
        hooks: &mut dyn SessionHooks,
    ) -> Result<SendReport, MachineError> {
        let total = program.to_stream().len();
        if !t.interactive() {
            let bytes = t.write(&program.to_stream())?;
            hooks.event(DriverEvent::Sent { bytes, total });
            hooks.event(DriverEvent::Done);
            return Ok(SendReport { version: None, bytes });
        }
        let bytes = stream_lines(t, program, total, hooks).map_err(|failure| abort(t, failure))?;
        hooks.event(DriverEvent::Done);
        Ok(SendReport { version: None, bytes })
    }
}
