//! A silent BLE read leaves the current command outstanding. Registration and status
//! may keep reading it, but a different command must never inherit its late reply.
use crate::{ESC_STATUS, ESC_TOOL_SETUP, MachineError, silhouette};

#[derive(Default)]
enum Query {
    Status,
    OneShot,
    #[default]
    Other,
}

#[derive(Default)]
pub(super) struct Reply {
    query: Query,
    waiting: bool,
    /// Part of the reply has arrived, so silence after it ends the reply.
    answered: bool,
}

impl Reply {
    pub(super) fn start(&mut self, data: &[u8]) -> Result<(), MachineError> {
        if self.waiting {
            return Err(MachineError::Transport("Bluetooth LE cutter reply still pending. Reconnect before sending another command.".into()));
        }
        self.query = if data == ESC_STATUS.as_bytes() {
            Query::Status
        } else if data == silhouette::VERSION_QUERY || data == ESC_TOOL_SETUP.as_bytes() {
            Query::OneShot
        } else {
            Query::Other
        };
        self.answered = false;
        Ok(())
    }

    /// Takes note of what one read returned. Empty means that nothing arrived in time.
    pub(super) fn received(&mut self, bytes: &[u8]) -> Result<(), MachineError> {
        // Padding can arrive well before the reply it belongs to.
        self.answered |= bytes.iter().any(|b| *b != b' ');
        self.waiting = !self.answered;
        if self.waiting && bytes.is_empty() && matches!(self.query, Query::OneShot) {
            return Err(MachineError::Transport("Bluetooth LE cutter query timed out. Check the cutter and reconnect.".into()));
        }
        Ok(())
    }

    pub(super) fn status_pending(&self) -> bool {
        matches!(self.query, Query::Status) && self.waiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceStatus, MockTransport, Transport, query_status};

    #[derive(Default)]
    struct Delayed {
        link: MockTransport,
        reply: Reply,
    }
    impl Transport for Delayed {
        fn describe(&self) -> String {
            "delayed BLE".into()
        }
        fn write(&mut self, data: &[u8]) -> Result<usize, MachineError> {
            self.reply.start(data)?;
            self.link.write(data)
        }
        fn status_pending(&self) -> bool {
            self.reply.status_pending()
        }
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, MachineError> {
            let n = self.link.read(buf)?;
            self.reply.received(&buf[..n])?;
            Ok(n)
        }
    }

    #[test]
    fn silence_continues_the_same_status_query_but_blocks_unrelated_writes() {
        let mut t = Delayed { link: MockTransport::with_replies(&[b"", b"1\x03", b"0\x03"]), ..Default::default() };
        assert!(matches!(query_status(&mut t).unwrap(), DeviceStatus::Unknown(_)));
        assert!(t.write(b"FG\x03").is_err());
        assert_eq!(query_status(&mut t).unwrap(), DeviceStatus::Moving);
        assert_eq!(t.link.written, ESC_STATUS.as_bytes());
        assert_eq!(query_status(&mut t).unwrap(), DeviceStatus::Ready);
        assert_eq!(t.link.written.len(), 2 * ESC_STATUS.len());
    }

    #[test]
    fn silence_after_a_reply_without_an_end_mark_leaves_the_link_usable() {
        let mut t = Delayed { link: MockTransport::with_replies(&[b"CAMEO 4", b" V1.20", b"", b"0", b"", b"1\x03"]), ..Default::default() };
        assert_eq!(crate::query_version(&mut t).unwrap(), "CAMEO 4 V1.20");
        assert_eq!(query_status(&mut t).unwrap(), DeviceStatus::Ready);
        assert!(!t.status_pending());
        assert_eq!(query_status(&mut t).unwrap(), DeviceStatus::Moving);
        assert_eq!(t.link.written, [silhouette::VERSION_QUERY, ESC_STATUS.as_bytes(), ESC_STATUS.as_bytes()].concat());
    }

    #[test]
    fn silent_ble_probe_and_tool_query_report_transport_errors() {
        let mut probe = Delayed::default();
        assert!(matches!(crate::DeviceRegistry::builtin().probe(&mut probe), Err(MachineError::Transport(_))));
        assert!(query_status(&mut probe).is_err());
        assert!(matches!(crate::query_tools(&mut Delayed::default()), Err(MachineError::Transport(_))));
    }

    #[test]
    fn delayed_registration_can_finish_without_allowing_a_status_query_in_between() {
        let mut t = Delayed { link: MockTransport::with_replies(&[b"", b"    ", b"", b"0\x03"]), ..Default::default() };
        t.write(b"registration").unwrap();
        let mut buf = [0; 16];
        // Neither silence nor padding is the result.
        for n in [0, 4, 0] {
            assert_eq!(t.read(&mut buf).unwrap(), n);
            assert!(query_status(&mut t).is_err());
        }
        assert_eq!(t.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"0\x03");
        assert!(t.write(b"next").is_ok());
    }
}
