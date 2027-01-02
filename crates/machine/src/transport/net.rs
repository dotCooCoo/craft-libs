//! TCP transport: network cutters and plotters behind a raw socket (port
//! 9100-style print servers, serial-to-Ethernet bridges, Grbl over Wi-Fi).

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use super::collect::stopwatch;
use super::{Transport, WAITING_LIMIT};
use crate::MachineError;

pub struct TcpTransport {
    stream: Option<TcpStream>,
    addr: String,
    timeout: Duration,
}

impl TcpTransport {
    pub fn connect(addr: &str, timeout: Duration) -> Result<Self, MachineError> {
        let err = |e: std::io::Error| MachineError::Transport(format!("tcp {addr}: {e}"));
        let targets: Vec<SocketAddr> = addr.to_socket_addrs().map_err(err)?.collect();
        let stream = connect_any(&targets, timeout).map_err(err)?;
        stream.set_read_timeout(Some(timeout)).map_err(err)?;
        stream.set_write_timeout(Some(timeout)).map_err(err)?;
        Ok(TcpTransport { stream: Some(stream), addr: addr.to_string(), timeout })
    }

    fn stream(&mut self) -> Result<&mut TcpStream, MachineError> {
        self.stream.as_mut().ok_or_else(|| MachineError::Transport(format!("tcp {}: closed", self.addr)))
    }
}

/// Connects to the first of `targets` that answers. Each gets an equal share of the time that is
/// left of `timeout`. When none answers, the error is that of the last one.
fn connect_any(targets: &[SocketAddr], timeout: Duration) -> std::io::Result<TcpStream> {
    let elapsed = stopwatch();
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no address");
    for (i, target) in targets.iter().enumerate() {
        let untried = u32::try_from(targets.len() - i).unwrap_or(u32::MAX);
        let share = timeout.saturating_sub(elapsed()) / untried;
        // A timeout of zero is an error of its own.
        match TcpStream::connect_timeout(target, share.max(Duration::from_millis(1))) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn timed_out(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
}

impl Transport for TcpTransport {
    fn write(&mut self, data: &[u8]) -> Result<usize, MachineError> {
        let addr = self.addr.clone();
        self.stream()?.write_all(data).map(|()| data.len()).map_err(|e| MachineError::Transport(format!("tcp {addr}: {e}")))
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, MachineError> {
        let timeout = self.timeout;
        self.read_timeout(buf, timeout)
    }

    fn take_waiting(&mut self) -> Result<Vec<u8>, MachineError> {
        let addr = self.addr.clone();
        let stream = self.stream()?;
        let err = |e: std::io::Error| MachineError::Transport(format!("tcp {addr}: {e}"));
        stream.set_nonblocking(true).map_err(err)?;
        let mut taken = Vec::new();
        let mut buf = [0u8; 256];
        let mut result = Ok(());
        while taken.len() < WAITING_LIMIT {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => taken.extend_from_slice(buf.get(..n).unwrap_or_default()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if timed_out(&e) => break,
                Err(e) => {
                    result = Err(err(e));
                    break;
                }
            }
        }
        stream.set_nonblocking(false).map_err(err)?;
        result.map(|()| taken)
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, MachineError> {
        let addr = self.addr.clone();
        let stream = self.stream()?;
        let err = |e: std::io::Error| MachineError::Transport(format!("tcp {addr}: {e}"));
        stream.set_read_timeout(Some(timeout)).map_err(err)?;
        match stream.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if timed_out(&e) => Ok(0),
            Err(e) => Err(err(e)),
        }
    }

    fn is_open(&self) -> bool {
        self.stream.is_some()
    }

    fn close(&mut self) -> Result<(), MachineError> {
        if let Some(s) = self.stream.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("tcp:{}", self.addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_round_trip_with_a_local_echo_peer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 3];
            s.read_exact(&mut buf).unwrap();
            s.write_all(b"0\x03").unwrap();
            buf
        });
        let mut t = TcpTransport::connect(&addr, Duration::from_secs(60)).unwrap();
        t.write(b"\x1b\x05\x03").unwrap();
        let mut buf = [0u8; 8];
        let n = t.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"0\x03");
        assert_eq!(peer.join().unwrap(), *b"\x1b\x05\x03");
        t.close().unwrap();
        assert!(!t.is_open());
        assert!(t.write(b"x").is_err());
    }

    /// A local address that nothing listens on.
    fn closed_port() -> SocketAddr {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
    }

    #[test]
    fn every_address_of_a_host_is_tried() {
        let limit = Duration::from_secs(60);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        let stream = connect_any(&[closed_port(), open], limit).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), open);
        assert!(connect_any(&[closed_port(), closed_port()], limit).is_err());
        assert_eq!(connect_any(&[], limit).unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn waiting_input_is_taken_without_waiting_for_more() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut t = TcpTransport::connect(&listener.local_addr().unwrap().to_string(), Duration::from_secs(60)).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        assert!(t.take_waiting().unwrap().is_empty());
        peer.write_all(b"ok").unwrap();
        // Goes on once both bytes have arrived, and leaves them there.
        while t.stream().unwrap().peek(&mut [0u8; 2]).unwrap() < 2 {}
        assert_eq!(t.take_waiting().unwrap(), b"ok");
        // Reads wait again afterwards, and nothing of the old answer is left.
        peer.write_all(b"0\x03").unwrap();
        let mut reply = Vec::new();
        while !reply.ends_with(b"\x03") {
            let mut buf = [0u8; 8];
            let n = t.read(&mut buf).unwrap();
            assert!(n > 0);
            reply.extend_from_slice(&buf[..n]);
        }
        assert_eq!(reply, b"0\x03");
    }
}
