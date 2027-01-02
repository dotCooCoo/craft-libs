//! Reads one reply from a transport that may hand it over in pieces.

use std::time::Duration;

use super::Transport;
use crate::MachineError;

/// Most bytes one call of [`collect`] reads. Replies are well under 100 bytes.
pub(crate) const REPLY_LIMIT: usize = 256;
/// How long the next piece of a reply may take. A reply without its end mark is complete after this.
const REPLY_GAP: Duration = Duration::from_millis(500);
/// How long a reply may take from its first piece to its last.
const REPLY_DEADLINE: Duration = Duration::from_secs(3);

/// The time since this call.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn stopwatch() -> impl Fn() -> Duration {
    let start = std::time::Instant::now();
    move || start.elapsed()
}

/// The standard clock panics in a browser, where no transport blocks: [`REPLY_LIMIT`] alone ends a reply there.
#[cfg(target_arch = "wasm32")]
pub(crate) fn stopwatch() -> impl Fn() -> Duration {
    || Duration::ZERO
}

/// Appends what arrives to `reply` until `done` accepts it, nothing follows for [`REPLY_GAP`],
/// [`REPLY_LIMIT`] bytes are read or [`REPLY_DEADLINE`] has passed. The first read waits for
/// `first`, or for the transport's own timeout. Returns whether anything arrived.
pub(crate) fn collect(
    t: &mut dyn Transport,
    reply: &mut Vec<u8>,
    first: Option<Duration>,
    done: &dyn Fn(&[u8]) -> bool,
) -> Result<bool, MachineError> {
    collect_timed(t, reply, first, done, &stopwatch())
}

fn collect_timed(
    t: &mut dyn Transport,
    reply: &mut Vec<u8>,
    first: Option<Duration>,
    done: &dyn Fn(&[u8]) -> bool,
    elapsed: &dyn Fn() -> Duration,
) -> Result<bool, MachineError> {
    let mut chunk = [0u8; REPLY_LIMIT];
    let mut room = REPLY_LIMIT;
    let mut wait = first;
    let mut began = None;
    loop {
        let buf = chunk.get_mut(..room).unwrap_or_default();
        let n = match wait {
            Some(timeout) => t.read_timeout(buf, timeout)?,
            None => t.read(buf)?,
        };
        if n == 0 {
            return Ok(began.is_some());
        }
        reply.extend_from_slice(buf.get(..n).unwrap_or_default());
        room = room.saturating_sub(n);
        let now = elapsed();
        let left = REPLY_DEADLINE.saturating_sub(now.saturating_sub(*began.get_or_insert(now)));
        if room == 0 || left.is_zero() || done(reply) {
            return Ok(true);
        }
        wait = Some(left.min(REPLY_GAP));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockTransport;
    use std::cell::Cell;

    #[test]
    fn a_reply_ends_at_its_mark_at_silence_at_the_limit_or_at_the_deadline() {
        let marked = |r: &[u8]| r.contains(&b'>');
        let second = Duration::from_secs(1);
        let long = [b'a'; 100];
        for (name, replies, step, expected, unread) in [
            ("end mark", vec![b"<I".as_slice(), b"dle>", b"next"], Duration::ZERO, b"<Idle>".to_vec(), 1),
            ("silence", vec![b"<I".as_slice(), b"", b"dle>"], Duration::ZERO, b"<I".to_vec(), 1),
            ("nothing", vec![b"".as_slice(), b"<Idle>"], Duration::ZERO, Vec::new(), 1),
            ("limit", vec![long.as_slice(); 4], Duration::ZERO, vec![b'a'; REPLY_LIMIT], 1),
            ("deadline", vec![b"a".as_slice(), b"b", b"c", b"d", b"e", b"f"], second, b"abcd".to_vec(), 2),
        ] {
            let mut t = MockTransport::with_replies(&replies);
            let clock = Cell::new(Duration::ZERO);
            let elapsed = || {
                clock.set(clock.get() + step);
                clock.get()
            };
            let mut reply = Vec::new();
            let arrived = collect_timed(&mut t, &mut reply, None, &marked, &elapsed).unwrap();
            assert_eq!(arrived, !expected.is_empty(), "{name}");
            assert_eq!(reply, expected, "{name}");
            assert_eq!(t.replies.len(), unread, "{name}");
        }
    }
}
