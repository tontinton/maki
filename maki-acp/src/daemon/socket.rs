//! The daemon's socket, the only way in. Only its owner reaches it: it sits
//! in a directory only the owner may enter and is the owner's alone, the
//! daemon refuses a peer of another user, and a client refuses a socket, or
//! a daemon behind it, of another user. There is no fallback to a shared
//! place like `/tmp`, where another user could have made the socket first.

use std::env;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use rustix::process::getuid;
use thiserror::Error;
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

const RUNTIME_DIR_ENV: &str = "XDG_RUNTIME_DIR";
const SOCKET_DIR: &str = "maki";
const SOCKET_NAME: &str = "serve.sock";
/// Beside the socket and named after its whole file name, `serve.sock.lock`
/// for `serve.sock`, so it is never the socket itself and two sockets that
/// differ only in extension never share a lock.
const LOCK_SUFFIX: &str = ".lock";
const PRIVATE_DIR_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;
const LOCK_MODE: u32 = 0o600;
/// What lets anyone but the owner in.
const SHARED_BITS: u32 = 0o077;
const PERMISSION_BITS: u32 = 0o777;

#[derive(Debug, Error)]
pub enum SocketError {
    #[error(
        "$XDG_RUNTIME_DIR is not set, so maki serve has no private place for its socket. Set `serve.socket` in the global init.lua to a path in a directory only you can enter"
    )]
    NoRuntimeDir,
    #[error("the socket path must be absolute and name a file: {0}")]
    BadPath(PathBuf),
    #[error(
        "{path} must be a directory of yours that nobody else may enter (it has mode {mode:o} and owner uid {uid}). If it is yours, run `chmod 700 {path}`"
    )]
    OpenDir { path: PathBuf, mode: u32, uid: u32 },
    #[error(
        "{path} is no socket of yours that only you may use (it has mode {mode:o} and owner uid {uid}), refusing to talk to it"
    )]
    ForeignSocket { path: PathBuf, mode: u32, uid: u32 },
    #[error("the process behind {path} runs as uid {peer}, not as you (uid {own}), refusing it")]
    ForeignDaemon { path: PathBuf, peer: u32, own: u32 },
    #[error("a process of uid {peer} connected, only uid {own} may")]
    ForeignPeer { peer: u32, own: u32 },
    #[error("maki serve already runs on {0}")]
    InUse(PathBuf),
    #[error(
        "a maki serve holds the lock of {0} but does not answer there, so no other can start. Stop that process, or wait until it exits"
    )]
    LockHeld(PathBuf),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl SocketError {
    /// Nothing listens there: no daemon runs, which is no failure.
    pub fn is_absent(&self) -> bool {
        matches!(
            self,
            Self::Io { source, .. } if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
        )
    }

    /// Somebody else is behind the socket, or could be, which no later try
    /// changes.
    fn is_unsafe(&self) -> bool {
        matches!(
            self,
            Self::OpenDir { .. }
                | Self::ForeignSocket { .. }
                | Self::ForeignDaemon { .. }
                | Self::ForeignPeer { .. }
        )
    }
}

/// `PermissionDenied` for a dialer, so that it gives up on it.
impl From<SocketError> for io::Error {
    fn from(error: SocketError) -> Self {
        let kind = match error.is_unsafe() {
            true => io::ErrorKind::PermissionDenied,
            false => io::ErrorKind::Other,
        };
        Self::new(kind, error)
    }
}

/// `configured`, or `$XDG_RUNTIME_DIR/maki/serve.sock`.
pub fn socket_path(configured: Option<&Path>) -> Result<PathBuf, SocketError> {
    let path = match configured {
        Some(path) => path.to_path_buf(),
        None => env::var_os(RUNTIME_DIR_ENV)
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join(SOCKET_DIR).join(SOCKET_NAME))
            .ok_or(SocketError::NoRuntimeDir)?,
    };
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(SocketError::BadPath(path));
    }
    Ok(path)
}

pub fn own_uid() -> u32 {
    getuid().as_raw()
}

/// The daemon's socket while it serves. Dropping it removes the socket,
/// unless another daemon has put its own there since.
pub struct Bound {
    pub listener: UnixListener,
    path: PathBuf,
    /// The socket's identity, to tell ours from one put in its place.
    dev: u64,
    ino: u64,
    /// Held while it serves, so a second daemon never replaces a live one's
    /// socket, even between its check and its bind.
    _lock: File,
}

impl Bound {
    /// Whether the socket it bound is still at its path. Something like
    /// logind removing the runtime dir takes it away under a live daemon,
    /// which no client can reach from then on. An error says nothing of the
    /// socket, like a passing I/O failure, so it reads as neither.
    pub fn in_place(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) => Ok(meta.dev() == self.dev && meta.ino() == self.ino),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        if !matches!(self.in_place(), Ok(true)) {
            return;
        }
        if let Err(error) = fs::remove_file(&self.path) {
            warn!(socket = %self.path.display(), %error, "could not remove the socket");
        }
    }
}

/// Binds the daemon's socket, mode 0600 in a directory made 0700 if it was
/// missing. A socket left by a daemon that died is replaced. A daemon that
/// still serves holds the lock beside the socket, so a second one is
/// refused, as is a directory or socket anyone else could reach.
pub async fn listen(path: &Path) -> Result<Bound, SocketError> {
    let own = own_uid();
    let dir = parent(path)?;
    match DirBuilder::new().mode(PRIVATE_DIR_MODE).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_error(dir, e)),
    }
    check_dir(dir, &metadata(dir)?, own)?;
    let held = lock(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            check_socket(path, &meta, own)?;
            fs::remove_file(path).map_err(|e| io_error(path, e))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(path, e)),
    }
    let listener = UnixListener::bind(path).map_err(|e| io_error(path, e))?;
    fs::set_permissions(path, Permissions::from_mode(SOCKET_MODE))
        .map_err(|e| io_error(path, e))?;
    let bound = metadata(path)?;
    Ok(Bound {
        listener,
        path: path.to_path_buf(),
        dev: bound.dev(),
        ino: bound.ino(),
        _lock: held,
    })
}

/// The daemon's lock beside `socket`, taken without waiting: a daemon that
/// holds it serves there.
fn lock(socket: &Path) -> Result<File, SocketError> {
    let path = lock_path(socket)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(LOCK_MODE)
        .open(&path)
        .map_err(|e| io_error(&path, e))?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(errno) if errno == Errno::WOULDBLOCK => Err(SocketError::InUse(socket.to_path_buf())),
        Err(errno) => Err(io_error(&path, errno.into())),
    }
}

fn lock_path(socket: &Path) -> Result<PathBuf, SocketError> {
    let mut name = socket
        .file_name()
        .ok_or_else(|| SocketError::BadPath(socket.to_path_buf()))?
        .to_os_string();
    name.push(LOCK_SUFFIX);
    Ok(socket.with_file_name(name))
}

/// Connects only to a socket of the user's own, in a directory nobody else
/// may enter, with a daemon of the user's own behind it. Anything else could
/// be another user's fake daemon, which would read every prompt.
pub async fn connect(path: &Path) -> Result<UnixStream, SocketError> {
    let own = own_uid();
    let dir = parent(path)?;
    check_dir(dir, &metadata(dir)?, own)?;
    check_socket(path, &metadata(path)?, own)?;
    let stream = UnixStream::connect(path)
        .await
        .map_err(|e| io_error(path, e))?;
    let peer = stream.peer_cred().map_err(|e| io_error(path, e))?.uid();
    if peer != own {
        return Err(SocketError::ForeignDaemon {
            path: path.to_path_buf(),
            peer,
            own,
        });
    }
    Ok(stream)
}

/// The daemon's check of each connection, by `SO_PEERCRED`.
pub(crate) fn check_peer(peer: u32, own: u32) -> Result<(), SocketError> {
    if peer == own {
        return Ok(());
    }
    Err(SocketError::ForeignPeer { peer, own })
}

/// What the checks read of a file, so a test can make up its owner.
#[derive(Debug)]
struct Owned {
    uid: u32,
    mode: u32,
}

impl Owned {
    fn of(meta: &Metadata) -> Self {
        Self {
            uid: meta.uid(),
            mode: meta.mode() & PERMISSION_BITS,
        }
    }

    fn private_to(&self, own: u32) -> bool {
        self.uid == own && self.mode & SHARED_BITS == 0
    }
}

/// A link is refused: what it points at could change under the check.
fn check_dir(path: &Path, meta: &Metadata, own: u32) -> Result<(), SocketError> {
    check_private_dir(path, meta.is_dir(), Owned::of(meta), own)
}

fn check_socket(path: &Path, meta: &Metadata, own: u32) -> Result<(), SocketError> {
    check_private_socket(path, meta.file_type().is_socket(), Owned::of(meta), own)
}

fn check_private_dir(path: &Path, is_dir: bool, owned: Owned, own: u32) -> Result<(), SocketError> {
    if is_dir && owned.private_to(own) {
        return Ok(());
    }
    Err(SocketError::OpenDir {
        path: path.to_path_buf(),
        mode: owned.mode,
        uid: owned.uid,
    })
}

fn check_private_socket(
    path: &Path,
    is_socket: bool,
    owned: Owned,
    own: u32,
) -> Result<(), SocketError> {
    if is_socket && owned.private_to(own) {
        return Ok(());
    }
    Err(SocketError::ForeignSocket {
        path: path.to_path_buf(),
        mode: owned.mode,
        uid: owned.uid,
    })
}

fn parent(path: &Path) -> Result<&Path, SocketError> {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| SocketError::BadPath(path.to_path_buf()))
}

fn metadata(path: &Path) -> Result<Metadata, SocketError> {
    fs::symlink_metadata(path).map_err(|e| io_error(path, e))
}

fn io_error(path: &Path, source: io::Error) -> SocketError {
    SocketError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener as StdListener;

    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const OTHER_UID_OFFSET: u32 = 1;
    const SOCKET_FILE: &str = "serve.sock";
    const SOCKET_FILE_A: &str = "/run/maki/serve.a";
    const SOCKET_FILE_B: &str = "/run/maki/serve.b";
    const LINKED_DIR: &str = "linked";
    const NESTED_DIR: &str = "maki";
    const MOVED_DIR: &str = "moved";
    const OPEN_DIR_MODE: u32 = 0o755;
    const SHARED_SOCKET_MODE: u32 = 0o666;
    const REFUSED: &str = "the check let it through";
    const LISTENS: &str = "the daemon binds its socket";
    const REACHED: &str = "the client reaches its own daemon";
    const NOT_IN_PLACE: &str = "the socket the daemon just bound is not in place";
    const READS_AS_KNOWN: &str = "a failed check reads as the socket kept or lost";
    const STILL_IN_PLACE: &str = "a socket taken away still reads as in place";

    fn other_uid() -> u32 {
        own_uid().wrapping_add(OTHER_UID_OFFSET)
    }

    #[test]
    fn a_peer_of_another_user_is_refused() {
        assert!(check_peer(own_uid(), own_uid()).is_ok());
        assert!(matches!(
            check_peer(other_uid(), own_uid()),
            Err(SocketError::ForeignPeer { .. })
        ));
    }

    #[test_case(other_uid(), SOCKET_MODE, true ; "another_owner")]
    #[test_case(own_uid(), SHARED_SOCKET_MODE, true ; "others_may_connect")]
    #[test_case(own_uid(), SOCKET_MODE, false ; "not_a_socket")]
    fn a_socket_not_private_to_us_is_refused(uid: u32, mode: u32, is_socket: bool) {
        let owned = Owned { uid, mode };
        let checked = check_private_socket(Path::new(SOCKET_FILE), is_socket, owned, own_uid());
        assert!(
            matches!(checked, Err(SocketError::ForeignSocket { .. })),
            "{REFUSED}"
        );
    }

    #[test_case(other_uid(), PRIVATE_DIR_MODE, true ; "another_owner")]
    #[test_case(own_uid(), OPEN_DIR_MODE, true ; "others_may_enter")]
    #[test_case(own_uid(), PRIVATE_DIR_MODE, false ; "a_link")]
    fn a_directory_not_private_to_us_is_refused(uid: u32, mode: u32, is_dir: bool) {
        let owned = Owned { uid, mode };
        let checked = check_private_dir(Path::new(NESTED_DIR), is_dir, owned, own_uid());
        assert!(
            matches!(checked, Err(SocketError::OpenDir { .. })),
            "{REFUSED}"
        );
    }

    #[test_case("relative/serve.sock" ; "relative")]
    #[test_case("/" ; "no_file")]
    fn a_socket_path_must_be_an_absolute_file(configured: &str) {
        assert!(matches!(
            socket_path(Some(Path::new(configured))),
            Err(SocketError::BadPath(_))
        ));
    }

    #[test_case("/run/maki/serve.sock", "/run/maki/serve.sock.lock" ; "the_default")]
    #[test_case("/run/maki/serve.lock", "/run/maki/serve.lock.lock" ; "a_socket_named_like_a_lock")]
    #[test_case("/run/maki/serve", "/run/maki/serve.lock" ; "no_extension")]
    fn the_lock_is_never_the_socket(socket: &str, expected: &str) {
        assert_eq!(lock_path(Path::new(socket)).unwrap(), Path::new(expected));
    }

    #[test]
    fn sockets_differing_in_extension_take_their_own_locks() {
        let first = lock_path(Path::new(SOCKET_FILE_A)).unwrap();
        let second = lock_path(Path::new(SOCKET_FILE_B)).unwrap();
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn the_daemon_makes_its_socket_private_and_its_owner_reaches_it() {
        let root = TempDir::new().unwrap();
        let path = root.path().join(NESTED_DIR).join(SOCKET_FILE);

        let _listener = listen(&path).await.expect(LISTENS);

        let dir_mode = fs::metadata(path.parent().unwrap()).unwrap().mode() & PERMISSION_BITS;
        let socket_mode = fs::symlink_metadata(&path).unwrap().mode() & PERMISSION_BITS;
        assert_eq!(dir_mode, PRIVATE_DIR_MODE);
        assert_eq!(socket_mode, SOCKET_MODE);
        connect(&path).await.expect(REACHED);
        assert!(matches!(listen(&path).await, Err(SocketError::InUse(_))));
    }

    /// Only the daemon that bound the socket removes it, so one that stops
    /// late never takes away the socket of the daemon that replaced it.
    #[test_case(false ; "its_own")]
    #[test_case(true ; "not_one_put_in_its_place")]
    #[tokio::test]
    async fn a_stopping_daemon_removes_only_its_own_socket(replaced: bool) {
        let root = TempDir::new().unwrap();
        let path = root.path().join(NESTED_DIR).join(SOCKET_FILE);
        let bound = listen(&path).await.expect(LISTENS);
        let _replacement = replaced.then(|| {
            fs::remove_file(&path).unwrap();
            StdListener::bind(&path).unwrap()
        });

        drop(bound);

        assert_eq!(fs::symlink_metadata(&path).is_ok(), replaced);
    }

    #[test_case(false ; "removed")]
    #[test_case(true ; "replaced")]
    #[tokio::test]
    async fn a_socket_taken_from_under_the_daemon_is_no_longer_in_place(replaced: bool) {
        let root = TempDir::new().unwrap();
        let path = root.path().join(NESTED_DIR).join(SOCKET_FILE);
        let bound = listen(&path).await.expect(LISTENS);
        assert!(bound.in_place().unwrap(), "{NOT_IN_PLACE}");

        fs::remove_file(&path).unwrap();
        let _replacement = replaced.then(|| StdListener::bind(&path).unwrap());

        assert!(!bound.in_place().unwrap(), "{STILL_IN_PLACE}");
    }

    /// A loop of links on the way to the socket fails the check for root
    /// too, where a closed directory would not.
    #[tokio::test]
    async fn a_socket_that_cannot_be_checked_is_not_lost() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join(NESTED_DIR);
        let moved = root.path().join(MOVED_DIR);
        let bound = listen(&dir.join(SOCKET_FILE)).await.expect(LISTENS);

        fs::rename(&dir, &moved).unwrap();
        symlink(&dir, &dir).unwrap();
        assert!(bound.in_place().is_err(), "{READS_AS_KNOWN}");

        fs::remove_file(&dir).unwrap();
        fs::rename(&moved, &dir).unwrap();
        assert!(bound.in_place().unwrap(), "{NOT_IN_PLACE}");
    }

    #[tokio::test]
    async fn a_client_refuses_a_socket_others_can_reach() {
        let root = TempDir::new().unwrap();
        let path = root.path().join(NESTED_DIR).join(SOCKET_FILE);
        let _listener = listen(&path).await.expect(LISTENS);

        fs::set_permissions(&path, Permissions::from_mode(SHARED_SOCKET_MODE)).unwrap();
        assert!(matches!(
            connect(&path).await,
            Err(SocketError::ForeignSocket { .. })
        ));

        fs::set_permissions(&path, Permissions::from_mode(SOCKET_MODE)).unwrap();
        fs::set_permissions(
            path.parent().unwrap(),
            Permissions::from_mode(OPEN_DIR_MODE),
        )
        .unwrap();
        assert!(matches!(
            connect(&path).await,
            Err(SocketError::OpenDir { .. })
        ));
    }

    #[tokio::test]
    async fn a_socket_directory_behind_a_link_is_refused() {
        let root = TempDir::new().unwrap();
        let real = root.path().join(NESTED_DIR);
        fs::create_dir(&real).unwrap();
        let linked = root.path().join(LINKED_DIR);
        symlink(&real, &linked).unwrap();

        let refused = listen(&linked.join(SOCKET_FILE)).await;
        assert!(matches!(refused, Err(SocketError::OpenDir { .. })));
    }

    #[tokio::test]
    async fn nothing_listening_reads_as_absent() {
        let root = TempDir::new().unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(PRIVATE_DIR_MODE)).unwrap();
        let missing = connect(&root.path().join(SOCKET_FILE)).await.unwrap_err();
        assert!(missing.is_absent(), "{missing}");
    }
}
