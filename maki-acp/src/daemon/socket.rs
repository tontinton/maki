//! Where the host of a folder is reached: a socket, a lock and a log of one name in
//! `<state>/hosts/`. The socket is the only way in, and only its owner gets there: it sits
//! in a directory only the owner may enter and is the owner's alone, the host refuses a
//! peer of another user, and a client refuses a socket, or a host behind it, of another
//! user. There is no fallback to a shared place like `/tmp`, where another user could have
//! made the socket first.

use std::fs::{self, DirBuilder, Metadata, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process;

use maki_storage::StateDir;
use maki_storage::lock::{Lock, LockError};
use maki_storage::paths::fnv1a_64;
use rustix::process::getuid;
use rustix::system::uname;
use thiserror::Error;
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

use crate::native::WIRE;

const HOSTS_DIR: &str = "hosts";
const SOCKET_EXTENSION: &str = "sock";
/// No longer than the one it takes the place of.
const NEW_EXTENSION: &str = "new";
const LOCK_EXTENSION: &str = "lock";
const LOG_EXTENSION: &str = "log";
const AGENT_EXTENSION: &str = "agent";
/// A Mac takes another node name with each network, and a new one would hide a host that
/// runs. Elsewhere it keeps the machines apart that share a home over NFS.
const NODE_NAME_STAYS: bool = cfg!(not(target_os = "macos"));
const PRIVATE_DIR_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;
/// What lets anyone but the owner in.
const SHARED_BITS: u32 = 0o077;
const PERMISSION_BITS: u32 = 0o777;
const WIRE_RADIX: u32 = 16;

#[derive(Debug, Error)]
pub enum SocketError {
    #[error("the socket path must be absolute and name a file: {0}")]
    BadPath(PathBuf),
    #[error("the path of the socket is too long, set XDG_STATE_HOME to a shorter one: {0}")]
    TooLong(PathBuf),
    #[error(
        "{path} must be a directory of yours that nobody else may enter (it has mode {mode:o} and owner uid {uid}). If it is yours, run `chmod 700 {path}`"
    )]
    OpenDir { path: PathBuf, mode: u32, uid: u32 },
    #[error(
        "{path} is no socket of yours that only you may use (it has mode {mode:o} and owner uid {uid}), refusing to talk to it"
    )]
    ForeignSocket { path: PathBuf, mode: u32, uid: u32 },
    #[error("the process behind {path} runs as uid {peer}, not as you (uid {own}), refusing it")]
    ForeignHost { path: PathBuf, peer: u32, own: u32 },
    #[error("a process of uid {peer} connected, only uid {own} may")]
    ForeignPeer { peer: u32, own: u32 },
    #[error("a maki host holds the lock of {0} and does not answer there, so no other can start")]
    Held(PathBuf),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl SocketError {
    /// Nothing listens there: no host runs, which is no failure.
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
    pub(super) fn is_unsafe(&self) -> bool {
        matches!(
            self,
            Self::OpenDir { .. }
                | Self::ForeignSocket { .. }
                | Self::ForeignHost { .. }
                | Self::ForeignPeer { .. }
        )
    }
}

/// The files of one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    socket: PathBuf,
}

/// Who holds the lock of a place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    /// What it speaks, see [`Holder::is_of_this_wire`]. `None` for a build that says nothing
    /// of it.
    pub wire: Option<u64>,
    pub folder: PathBuf,
}

impl Holder {
    pub(super) fn is_of_this_wire(&self) -> bool {
        self.wire == Some(WIRE)
    }

    /// The folder comes last, as its name may hold anything.
    fn parse(record: &str) -> Option<Self> {
        let (process, folder) = record.split_once('\n')?;
        let (pid, wire) = process.split_once(' ').unwrap_or((process, ""));
        Some(Self {
            pid: pid.parse().ok()?,
            wire: u64::from_str_radix(wire, WIRE_RADIX).ok(),
            folder: folder.into(),
        })
    }
}

impl Place {
    /// Of the host of `folder`, which is canonical.
    pub fn of(state: &StateDir, folder: &Path) -> Result<Self, SocketError> {
        let node = uname();
        let node = node.nodename().to_bytes_with_nul();
        let node = if NODE_NAME_STAYS { node } else { &[] };
        let hash = fnv1a_64(&[node, folder.as_os_str().as_bytes()].concat());
        let name = format!("{hash:016x}.{SOCKET_EXTENSION}");
        Self::at(state.path().join(HOSTS_DIR).join(name))
    }

    pub fn at(socket: PathBuf) -> Result<Self, SocketError> {
        if !socket.is_absolute() || socket.file_name().is_none() {
            return Err(SocketError::BadPath(socket));
        }
        match SocketAddr::from_pathname(&socket) {
            Ok(_) => Ok(Self { socket }),
            Err(_) => Err(SocketError::TooLong(socket)),
        }
    }

    /// Every place of this machine that a host runs at, with its holder.
    pub async fn held(state: &StateDir) -> Vec<(Self, Holder)> {
        let files = fs::read_dir(state.path().join(HOSTS_DIR));
        let files = files.into_iter().flatten().flatten();
        let mut held = Vec::new();
        for file in files.map(|file| file.path()) {
            if file.extension().is_none_or(|name| name != LOCK_EXTENSION) {
                continue;
            }
            let Ok(place) = Self::at(file.with_extension(SOCKET_EXTENSION)) else {
                continue;
            };
            if let Some(holder) = place.holder().await
                && Self::of(state, &holder.folder).is_ok_and(|own| own == place)
            {
                held.push((place, holder));
            }
        }
        held.sort_by(|(_, a), (_, b)| a.folder.cmp(&b.folder));
        held
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn log(&self) -> PathBuf {
        self.socket.with_extension(LOG_EXTENSION)
    }

    /// Where the host finds the ssh agent of a client.
    pub(super) fn agent(&self) -> PathBuf {
        self.socket.with_extension(AGENT_EXTENSION)
    }

    fn lock(&self) -> PathBuf {
        self.socket.with_extension(LOCK_EXTENSION)
    }

    /// Makes the directory of these files, private to the user.
    pub(crate) fn make_dir(&self) -> Result<(), SocketError> {
        let dir = parent(&self.socket)?;
        match DirBuilder::new()
            .recursive(true)
            .mode(PRIVATE_DIR_MODE)
            .create(dir)
        {
            Ok(()) => check_dir(dir, &metadata(dir)?, own_uid()),
            Err(e) => Err(io_error(dir, e)),
        }
    }

    /// `None` if no host runs there. The kernel lets go of the lock of one that died.
    pub async fn holder(&self) -> Option<Holder> {
        let lock = self.lock();
        let is_held = lock.exists()
            && match Lock::acquire(&lock) {
                Ok(_) => false,
                Err(LockError::Held { .. }) => true,
                Err(LockError::Io { .. }) => connect(&self.socket).await.is_ok(),
            };
        if !is_held {
            return None;
        }
        Holder::parse(&fs::read_to_string(lock).ok()?)
    }

    /// The lock of the host of `folder`, taken without waiting. `None` while another one
    /// holds it.
    pub(crate) fn take(&self, folder: &Path) -> Result<Option<Taken>, SocketError> {
        self.make_dir()?;
        let path = self.lock();
        let lock = match Lock::acquire(&path) {
            Ok(lock) => Some(lock),
            Err(LockError::Held { .. }) => return Ok(None),
            // Like a session on such a file system. Two starts within a moment can then
            // fight over the socket.
            Err(LockError::Io { source, .. }) => {
                warn!(error = %source, path = %path.display(), "cannot lock the host's folder");
                None
            }
        };
        let record = format!("{} {WIRE:x}\n{}", process::id(), folder.display());
        fs::write(&path, record).map_err(|e| io_error(&path, e))?;
        Ok(Some(Taken { _lock: lock }))
    }
}

/// A place while one host has it.
pub(crate) struct Taken {
    _lock: Option<Lock>,
}

pub fn own_uid() -> u32 {
    getuid().as_raw()
}

/// A socket while somebody serves it. Dropping it removes the socket, unless another process
/// has put its own there since.
pub(crate) struct Bound {
    pub(crate) listener: UnixListener,
    path: PathBuf,
    /// The socket's identity, to tell ours from one put in its place.
    dev: u64,
    ino: u64,
}

impl Bound {
    /// Whether whoever connects to the path gets here.
    pub(super) fn is_own(&self) -> bool {
        metadata(&self.path).is_ok_and(|meta| meta.dev() == self.dev && meta.ino() == self.ino)
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        if !self.is_own() {
            return;
        }
        if let Err(error) = fs::remove_file(&self.path) {
            warn!(socket = %self.path.display(), %error, "could not remove the socket");
        }
    }
}

/// Binds the socket of a [`Taken`] place, so one that is there was left by a host that
/// died. A file or a directory anyone else could reach is refused.
pub(crate) fn listen(place: &Place, _taken: &Taken) -> Result<Bound, SocketError> {
    let (path, own) = (place.socket(), own_uid());
    match fs::symlink_metadata(path) {
        Ok(meta) => check_socket(path, &meta, own)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(path, e)),
    }
    bind(&path.with_extension(NEW_EXTENSION), path)
}

/// Binds the name the host finds an agent by, whoever had it. Several clients may do so at
/// once, so each has a name of its own for the new socket.
pub(super) fn listen_as_agent(place: &Place) -> Result<Bound, SocketError> {
    place.make_dir()?;
    let new = format!("{AGENT_EXTENSION}-{}", process::id());
    bind(&place.socket.with_extension(new), &place.agent())
}

/// A client refuses a socket that is open to others, as a new one is for a moment. So it is
/// bound as `new` and gets to its `path` once it is private.
fn bind(new: &Path, path: &Path) -> Result<Bound, SocketError> {
    let _ = fs::remove_file(new);
    let listener = UnixListener::bind(new).map_err(|e| io_error(new, e))?;
    fs::set_permissions(new, Permissions::from_mode(SOCKET_MODE))
        .and_then(|()| fs::rename(new, path))
        .map_err(|e| io_error(path, e))?;
    let bound = metadata(path)?;
    Ok(Bound {
        listener,
        path: path.to_path_buf(),
        dev: bound.dev(),
        ino: bound.ino(),
    })
}

/// Connects only to a socket of the user's own, in a directory nobody else
/// may enter, with a host of the user's own behind it. Anything else could
/// be another user's fake host, which would read every prompt.
pub(crate) async fn connect(path: &Path) -> Result<UnixStream, SocketError> {
    let own = own_uid();
    let dir = parent(path)?;
    check_dir(dir, &metadata(dir)?, own)?;
    check_socket(path, &metadata(path)?, own)?;
    let stream = UnixStream::connect(path)
        .await
        .map_err(|e| io_error(path, e))?;
    let peer = stream.peer_cred().map_err(|e| io_error(path, e))?.uid();
    if peer != own {
        return Err(SocketError::ForeignHost {
            path: path.to_path_buf(),
            peer,
            own,
        });
    }
    Ok(stream)
}

/// The host's check of each connection, by `SO_PEERCRED`.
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
    use std::collections::BTreeSet;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener as StdListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::runtime::Runtime;

    use super::*;

    const OTHER_UID_OFFSET: u32 = 1;
    const BINDS: usize = 500;
    const SOCKET_FILE: &str = "0123456789abcdef.sock";
    const FOLDER: &str = "/srv/app";
    const OTHER_FOLDER: &str = "/srv/lib";
    /// 32 characters, as long as a name of a user gets on Linux.
    const LONG_HOME: &str = "/Users/abcdefghijklmnopqrstuvwxyzabcdef";
    const STATE: &str = ".local/state/maki";
    /// What `sun_path` of macOS holds, without the NUL at its end.
    const MAC_PATH_MAX: usize = 103;
    const TOO_LONG: usize = 200;
    const OPEN_DIR_MODE: u32 = 0o755;
    const SHARED_SOCKET_MODE: u32 = 0o666;
    const REFUSED: &str = "the check let it through";
    const LISTENS: &str = "the host binds its socket";
    const REACHED: &str = "the client reaches its own host";
    const TAKEN: &str = "nobody else holds the lock";
    const TWICE: &str = "two hosts got the lock of one folder";

    fn other_uid() -> u32 {
        own_uid().wrapping_add(OTHER_UID_OFFSET)
    }

    fn place(root: &TempDir) -> Place {
        Place::of(
            &StateDir::from_path(root.path().to_path_buf()),
            Path::new(FOLDER),
        )
        .unwrap()
    }

    fn serve(place: &Place) -> (Taken, Bound) {
        let taken = place.take(Path::new(FOLDER)).unwrap().expect(TAKEN);
        let bound = listen(place, &taken).expect(LISTENS);
        (taken, bound)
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
        let checked = check_private_dir(Path::new(HOSTS_DIR), is_dir, owned, own_uid());
        assert!(
            matches!(checked, Err(SocketError::OpenDir { .. })),
            "{REFUSED}"
        );
    }

    #[test_case("relative/host.sock" ; "relative")]
    #[test_case("/" ; "no_file")]
    fn a_socket_path_must_be_an_absolute_file(path: &str) {
        assert!(matches!(
            Place::at(path.into()),
            Err(SocketError::BadPath(_))
        ));
    }

    #[test]
    fn the_socket_of_a_long_home_fits_on_a_mac() {
        let state = StateDir::from_path(Path::new(LONG_HOME).join(STATE));
        let place = Place::of(&state, Path::new(FOLDER)).unwrap();
        let len = place.socket().as_os_str().len();
        assert!(len <= MAC_PATH_MAX, "{len}");
    }

    #[test]
    fn a_path_too_long_for_a_socket_is_named() {
        let state = Path::new("/").join("x".repeat(TOO_LONG));
        let refused = Place::of(&StateDir::from_path(state.clone()), Path::new(FOLDER));
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(&*state.to_string_lossy()), "{refused}");
    }

    #[test]
    fn each_folder_has_files_of_its_own() {
        let state = StateDir::from_path(LONG_HOME.into());
        let of = |folder| Place::of(&state, Path::new(folder)).unwrap();
        assert_eq!(of(FOLDER), of(FOLDER));
        assert_ne!(of(FOLDER), of(OTHER_FOLDER));
    }

    #[tokio::test]
    async fn a_host_makes_its_socket_private_and_its_owner_reaches_it() {
        let root = TempDir::new().unwrap();
        let place = place(&root);

        let _served = serve(&place);

        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & PERMISSION_BITS;
        assert_eq!(mode(place.socket().parent().unwrap()), PRIVATE_DIR_MODE);
        assert_eq!(mode(place.socket()), SOCKET_MODE);
        connect(place.socket()).await.expect(REACHED);
    }

    /// A client that polls for it would take it for the socket of somebody else.
    #[test]
    fn a_socket_is_private_from_the_start() {
        let root = TempDir::new().unwrap();
        let place = place(&root);
        let runtime = Runtime::new().unwrap();
        let _in_runtime = runtime.enter();
        let is_over = AtomicBool::new(false);
        thread::scope(|scope| {
            let looks = scope.spawn(|| {
                let mut modes = BTreeSet::new();
                while !is_over.load(Ordering::Relaxed) {
                    let meta = fs::symlink_metadata(place.socket());
                    modes.extend(meta.map(|meta| meta.mode() & PERMISSION_BITS));
                }
                modes
            });
            for _ in 0..BINDS {
                drop(serve(&place));
            }
            is_over.store(true, Ordering::Relaxed);
            let modes = looks.join().unwrap();
            assert!(modes.iter().all(|mode| *mode == SOCKET_MODE), "{modes:?}");
        });
    }

    /// One that crashed leaves its socket and its lock file, and the kernel lets go of the
    /// lock.
    #[tokio::test]
    async fn one_host_holds_a_folder_until_it_ends() {
        let root = TempDir::new().unwrap();
        let (place, folder) = (place(&root), Path::new(FOLDER));
        let state = StateDir::from_path(root.path().to_path_buf());
        assert!(Place::held(&state).await.is_empty());

        let (taken, bound) = serve(&place);
        assert!(place.take(folder).unwrap().is_none(), "{TWICE}");
        let holder = Holder {
            pid: process::id(),
            wire: Some(WIRE),
            folder: folder.into(),
        };
        assert_eq!(Place::held(&state).await, [(place.clone(), holder)]);

        fs::remove_file(place.socket()).unwrap();
        drop((taken, bound));
        StdListener::bind(place.socket()).unwrap();
        fs::set_permissions(place.socket(), Permissions::from_mode(SOCKET_MODE)).unwrap();
        assert!(Place::held(&state).await.is_empty());
        let stale = connect(place.socket()).await.unwrap_err();
        assert!(stale.is_absent(), "{stale}");

        let _next = serve(&place);
        connect(place.socket()).await.expect(REACHED);
    }

    /// A build that says nothing of its wire is another one, and `maki serve stop` still
    /// finds it.
    #[test_case(&format!("7 {WIRE:x}\n/srv/a\nb c"), true ; "this_wire")]
    #[test_case(&format!("7 {:x}\n/srv/a\nb c", WIRE + 1), false ; "another_wire")]
    #[test_case("7\n/srv/a\nb c", false ; "no_wire")]
    fn a_lock_file_names_the_wire_of_its_host(record: &str, is_of_this_wire: bool) {
        let holder = Holder::parse(record).unwrap();
        assert_eq!((holder.pid, &*holder.folder), (7, Path::new("/srv/a\nb c")));
        assert_eq!(holder.is_of_this_wire(), is_of_this_wire);
    }

    /// Only the host that bound the socket removes it, as on a file system without locks.
    #[test_case(false ; "its_own")]
    #[test_case(true ; "not_one_put_in_its_place")]
    #[tokio::test]
    async fn a_stopping_host_removes_only_its_own_socket(replaced: bool) {
        let root = TempDir::new().unwrap();
        let place = place(&root);
        let (_taken, bound) = serve(&place);
        let _replacement = replaced.then(|| {
            fs::remove_file(place.socket()).unwrap();
            StdListener::bind(place.socket()).unwrap()
        });

        drop(bound);

        assert_eq!(fs::symlink_metadata(place.socket()).is_ok(), replaced);
    }

    #[tokio::test]
    async fn a_client_refuses_a_socket_others_can_reach() {
        let root = TempDir::new().unwrap();
        let place = place(&root);
        let _served = serve(&place);
        let set = |path: &Path, mode| {
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        };

        set(place.socket(), SHARED_SOCKET_MODE);
        assert!(matches!(
            connect(place.socket()).await,
            Err(SocketError::ForeignSocket { .. })
        ));

        set(place.socket(), SOCKET_MODE);
        set(place.socket().parent().unwrap(), OPEN_DIR_MODE);
        assert!(matches!(
            connect(place.socket()).await,
            Err(SocketError::OpenDir { .. })
        ));
    }

    #[tokio::test]
    async fn a_directory_behind_a_link_is_refused() {
        let (root, real) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        fs::set_permissions(real.path(), Permissions::from_mode(PRIVATE_DIR_MODE)).unwrap();
        symlink(real.path(), root.path().join(HOSTS_DIR)).unwrap();

        let refused = place(&root).take(Path::new(FOLDER));
        assert!(matches!(refused, Err(SocketError::OpenDir { .. })));
    }

    #[tokio::test]
    async fn nothing_listening_reads_as_absent() {
        let root = TempDir::new().unwrap();
        let missing = connect(place(&root).socket()).await.unwrap_err();
        assert!(missing.is_absent(), "{missing}");
    }
}
