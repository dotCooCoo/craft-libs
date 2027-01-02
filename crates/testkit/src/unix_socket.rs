//! Unix sockets of tests, in folders whose path has any length.
//!
//! The address of a Unix socket holds a path of at most 107 bytes on Linux and 103 on macOS. A test cannot know how long
//! the path of the temporary folder is. [`listen`] and [`datagram`] bind a socket at a path that can be longer.
//! [`ShortFolder`] gives a folder a short path, for a client that connects to a socket in it.
//!
//! A short path goes through a link in a new folder in `/tmp`. Only a path that is too long gets one.

use std::io;
use std::ops::Deref;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::temp::{RANDOM_CHARS, TempDir};

/// The longest path that a socket is bound at as it is, in bytes. It fits the address of every system, and an instance
/// record of `craft-ipc`.
const MAX_SOCKET_PATH: usize = 100;

/// The longest path that [`ShortFolder`] keeps, in bytes.
const MAX_FOLDER_PATH: usize = 50;

/// A path of at most 50 bytes to a folder.
///
/// It is the path of the folder itself when that is short enough, and otherwise a link to the folder. The link is removed
/// when this value is dropped, and the folder stays. Keep the value as long as something connects through its path.
#[derive(Debug)]
pub struct ShortFolder {
    path: PathBuf,
    /// The folder that holds the link.
    _link: Option<TempDir>,
}

impl ShortFolder {
    /// Gives the folder at `folder` a short path.
    ///
    /// # Errors
    ///
    /// The error from the file system when `folder` has a long path and does not exist, or when the link cannot be made
    /// in `/tmp`.
    pub fn new(folder: &Path) -> io::Result<Self> {
        if folder.as_os_str().len() <= MAX_FOLDER_PATH { Ok(Self { path: folder.to_owned(), _link: None }) } else { Self::link(folder) }
    }

    /// The short path of the folder.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn link(folder: &Path) -> io::Result<Self> {
        let target = std::fs::canonicalize(folder)?;
        let link = TempDir::new_in("s", Path::new("/tmp"), RANDOM_CHARS)?;
        // `link.path()` is canonical, and the folder that `/tmp` stands for can have a long path.
        let name = link.path().file_name().ok_or_else(|| io::Error::other("the new folder in /tmp has no name"))?;
        let path = Path::new("/tmp").join(name).join("d");
        std::os::unix::fs::symlink(target, &path)?;
        Ok(Self { path, _link: Some(link) })
    }
}

/// Binds a listener at `path`, whose folder can have a path of any length.
///
/// The address that the listener reports for itself can be another path to the same socket.
///
/// # Errors
///
/// The error of `UnixListener::bind`, such as `AddrInUse` when something exists at `path`, and `InvalidInput` when the
/// path is long and ends in `/` or `/.`, or the name of the socket alone has more than about 50 bytes. The errors of
/// [`ShortFolder::new`] when the path is long.
pub fn listen(path: &Path) -> io::Result<UnixListener> {
    let (path, _folder) = short_path(path)?;
    // test/socket-path: allow(the path is short here)
    UnixListener::bind(path)
}

/// A datagram socket that [`datagram`] bound. A receiver can answer to the address that it gets with a datagram of this
/// socket, as long as this value or a clone of it exists.
#[derive(Debug)]
pub struct Datagram {
    socket: UnixDatagram,
    /// The folder that the address of the socket goes through.
    folder: Arc<Option<ShortFolder>>,
}

impl Datagram {
    /// A second handle of the same socket, which has the same address.
    ///
    /// # Errors
    ///
    /// Those of `UnixDatagram::try_clone`.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self { socket: self.socket.try_clone()?, folder: Arc::clone(&self.folder) })
    }
}

impl Deref for Datagram {
    type Target = UnixDatagram;

    fn deref(&self) -> &UnixDatagram {
        &self.socket
    }
}

/// Binds a datagram socket at `path`, whose folder can have a path of any length.
///
/// # Errors
///
/// Those of [`listen`].
pub fn datagram(path: &Path) -> io::Result<Datagram> {
    let (path, folder) = short_path(path)?;
    // test/socket-path: allow(the path is short here)
    Ok(Datagram { socket: UnixDatagram::bind(path)?, folder: Arc::new(folder) })
}

/// A path to the same place as `path` that a socket can be bound at while the folder exists.
fn short_path(path: &Path) -> io::Result<(PathBuf, Option<ShortFolder>)> {
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok((path.to_owned(), None));
    }
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the path of the socket has no file name"));
    };
    // `file_name` leaves out a `/` or `/.` at the end, which asks for a folder.
    if !path.as_os_str().as_bytes().ends_with(name.as_bytes()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the path of the socket ends like that of a folder"));
    }
    let folder = ShortFolder::link(folder)?;
    Ok((folder.path().join(name), Some(folder)))
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::net::UnixStream;

    use super::*;

    /// A new folder in `root` whose path has `length` bytes.
    fn folder_of(root: &TempDir, length: usize) -> PathBuf {
        let name = length - root.path().as_os_str().len() - 1;
        let folder = root.path().join("f".repeat(name));
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(folder.as_os_str().len(), length);
        folder
    }

    fn short_root() -> TempDir {
        TempDir::new_in("r", Path::new("/tmp"), RANDOM_CHARS).unwrap()
    }

    #[test]
    fn a_client_reaches_a_socket_in_a_folder_with_a_long_path() {
        // The path of the socket is two bytes longer: the longest one that is bound as it is, the first longer one, and
        // one that no system takes.
        for length in [MAX_SOCKET_PATH - 2, MAX_SOCKET_PATH - 1, 150] {
            let root = short_root();
            let folder = folder_of(&root, length);
            let path = folder.join("s");
            let listener = listen(&path).unwrap();
            assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_socket(), "{length}");

            let short = ShortFolder::new(&folder).unwrap();
            let mut client = UnixStream::connect(short.path().join("s")).unwrap();
            client.write_all(b"hi").unwrap();
            drop(client);
            let mut text = String::new();
            listener.accept().unwrap().0.read_to_string(&mut text).unwrap();
            assert_eq!(text, "hi", "{length}");

            assert_eq!(listen(&path).unwrap_err().kind(), io::ErrorKind::AddrInUse, "{length}");
        }
    }

    #[test]
    fn datagram_sockets_in_a_folder_with_a_long_path_answer_each_other() {
        let root = short_root();
        let folder = folder_of(&root, 150);
        let (first, receiver) = (datagram(&folder.join("a")).unwrap(), datagram(&folder.join("b")).unwrap());
        // A clone keeps the address of the first handle, also when that handle is gone.
        let sender = first.try_clone().unwrap();
        drop(first);
        let short = ShortFolder::new(&folder).unwrap();
        sender.send_to(b"hi", short.path().join("b")).unwrap();
        let mut bytes = [0; 8];
        let (length, from) = receiver.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..length], b"hi");
        receiver.send_to(b"yes", from.as_pathname().unwrap()).unwrap();
        let length = sender.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..length], b"yes");
    }

    #[test]
    fn only_a_long_path_gets_a_link_which_goes_away_alone() {
        let root = short_root();
        let kept = folder_of(&root, MAX_FOLDER_PATH);
        assert_eq!(ShortFolder::new(&kept).unwrap().path(), kept);

        let long = folder_of(&root, MAX_FOLDER_PATH + 1);
        std::fs::write(long.join("file"), b"kept").unwrap();
        let short = ShortFolder::new(&long).unwrap();
        let path = short.path().to_owned();
        assert!(path.as_os_str().len() <= MAX_FOLDER_PATH, "{}", path.display());
        // On macOS, `/tmp` is a link to `/private/tmp`.
        assert!(path.starts_with("/tmp"), "{}", path.display());
        assert_eq!(std::fs::read(path.join("file")).unwrap(), b"kept");
        drop(short);
        assert!(std::fs::symlink_metadata(&path).is_err(), "the link is left");
        assert_eq!(std::fs::read(long.join("file")).unwrap(), b"kept");
    }

    #[test]
    fn a_missing_folder_and_a_wrong_socket_name_are_errors() {
        let root = short_root();
        let folder = folder_of(&root, 150);
        for name in ["s/", "s/."] {
            assert_eq!(listen(&folder.join(name)).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{name}");
            assert!(std::fs::symlink_metadata(folder.join("s")).is_err(), "{name} made a socket");
        }
        let missing = root.path().join("m".repeat(150));
        assert_eq!(ShortFolder::new(&missing).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(listen(&missing.join("s")).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(listen(&root.path().join("s".repeat(150))).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
