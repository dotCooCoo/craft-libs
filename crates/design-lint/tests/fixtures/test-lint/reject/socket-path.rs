use std::os::unix::net::{UnixDatagram, UnixListener, UnixListener as Server};

fn serve(path: &Path) -> UnixListener {
    UnixListener::bind(path).unwrap()
}

struct Peer(Server);

impl Peer {
    fn new(path: &Path) -> Self {
        Self(Server::bind(path).unwrap())
    }
}

#[test]
fn a_client_connects() {
    let path = std::env::temp_dir().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let datagram = [path.join("d")].iter().map(UnixDatagram::bind).count();
    assert!(UnixListener::bind(&path).is_err(), "{listener:?} {datagram}");
}
