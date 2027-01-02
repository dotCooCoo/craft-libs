use std::net::{TcpListener, UdpSocket};

use craft_testkit::unix_socket::{self, ShortFolder};
use uds_windows::UnixListener;

#[test]
fn a_client_connects() {
    let folder = ShortFolder::new(&std::env::temp_dir()).unwrap();
    let listener = unix_socket::listen(&folder.path().join("s")).unwrap();
    let client = UnixStream::connect(folder.path().join("s")).unwrap();
    assert_eq!(client.peer_cred().unwrap(), listener.accept().unwrap().0.peer_cred().unwrap());
}

#[test]
fn other_sockets_have_no_path() {
    let (tcp, udp) = (TcpListener::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
    assert_ne!(tcp.local_addr().unwrap().port(), 0);
    assert_ne!(udp.local_addr().unwrap().port(), 0);
}

#[test]
fn a_socket_on_windows_has_no_helper() {
    let path = std::env::temp_dir().join("s");
    let first = UnixListener::bind(&path).unwrap();
    let second = uds_windows::UnixListener::bind(&path).unwrap_err();
    assert_eq!(second.kind(), ErrorKind::AddrInUse, "{first:?}");
}

#[test]
fn a_path_that_is_too_long_is_refused() {
    let path = std::env::temp_dir().join("s".repeat(150));
    // test/socket-path: allow(the test checks the error of a long path)
    let error = std::os::unix::net::UnixListener::bind(path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput, "{}", stringify!(net::UnixListener::bind(path)));
}
