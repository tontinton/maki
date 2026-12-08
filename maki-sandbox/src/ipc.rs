use maki_fs::JobStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::OnceLock;
use tracing::debug;

use crate::error::SandboxError;

const PROTOCOL_DEBUG_ENV: &str = "MAKI_PROTOCOL_DEBUG";
const PROTOCOL_DEBUG_FD_ENV: &str = "MAKI_PROTOCOL_DEBUG_FD";
static PROTOCOL_LOG: OnceLock<Option<std::sync::Mutex<std::fs::File>>> = OnceLock::new();
static PROTOCOL_LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Initialize protocol debug logging from `MAKI_PROTOCOL_DEBUG` or inherited `MAKI_PROTOCOL_DEBUG_FD`.
/// When set to a filename, the process appends all IPC messages it sends/receives.
pub fn init_protocol_log_from_env() {
    let _ = PROTOCOL_LOG_PATH.get_or_init(|| {
        let raw = PathBuf::from(std::env::var_os(PROTOCOL_DEBUG_ENV)?);
        let abs = if raw.is_absolute() {
            raw
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("/"))
                .join(raw)
        };
        // Keep the env in sync so children (bwrap/native exec) resolve the same path.
        unsafe {
            std::env::set_var(PROTOCOL_DEBUG_ENV, &abs);
        }
        Some(abs)
    });
    let _ = PROTOCOL_LOG.get_or_init(|| {
        if let Some(fd) = std::env::var(PROTOCOL_DEBUG_FD_ENV)
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
        {
            // Safety: fd is inherited from parent and refers to an open file.
            let file = unsafe { <std::fs::File as FromRawFd>::from_raw_fd(fd) };
            return Some(std::sync::Mutex::new(file));
        }
        let abs = PROTOCOL_LOG_PATH.get().cloned().flatten()?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(abs)
            .ok()?;
        Some(std::sync::Mutex::new(file))
    });
}

/// Returns the protocol log file fd to inherit across exec, if enabled.
pub fn protocol_log_fd() -> Option<i32> {
    let file = PROTOCOL_LOG.get()?.as_ref()?;
    let guard = file.lock().ok()?;
    Some(AsRawFd::as_raw_fd(&*guard))
}

/// Host path of the protocol log file, if configured.
pub fn protocol_log_path() -> Option<PathBuf> {
    PROTOCOL_LOG_PATH.get().cloned().flatten()
}

fn protocol_log(direction: &str, label: &str, payload: &str) {
    let Some(Some(file)) = PROTOCOL_LOG.get() else {
        return;
    };
    let Ok(mut file) = file.lock() else {
        return;
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    // Single write to reduce interleaving across processes.
    let line = format!(
        "{{\"ts_ms\":{ts},\"pid\":{pid},\"dir\":\"{direction}\",\"kind\":\"{label}\",\"msg\":{payload}}}\n"
    );
    let _ = std::io::Write::write_all(&mut *file, line.as_bytes());
    let _ = std::io::Write::flush(&mut *file);
}

/// Log a protocol/debug event (not a message send/recv).
pub fn protocol_log_event(kind: &str, detail: &str) {
    let escaped =
        serde_json::to_string(detail).unwrap_or_else(|_| "\"<unserializable>\"".to_string());
    protocol_log("event", kind, &escaped);
}

pub const HANDSHAKE_VERSION: u32 = 2;
pub const MAX_MSG_LEN: usize = 16 * 1024 * 1024;

/// Identifies one request a sandbox is serving. Handed out by
/// [`Sandbox::next_run`](crate::Sandbox::next_run) and opaque outside this
/// crate, so the id a caller labels its own bookkeeping with is the same id
/// the child echoes and the parent routes on.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct RunId(pub(crate) u64);

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RunId({})", self.0)
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Handshake {
    pub name: String,
    pub version: u32,
}

/// Send a JSON-encoded [`Handshake`] over the socket.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if serialization or the socket write fails.
pub fn send_handshake(sock: &mut UnixStream, name: &str) -> Result<(), SandboxError> {
    let msg = Handshake {
        name: name.to_string(),
        version: HANDSHAKE_VERSION,
    };
    let data = serde_json::to_vec(&msg)
        .map_err(|e| SandboxError::Ipc(format!("handshake serialize: {e}")))?;
    write_message(sock, &data)
}

/// Receive and validate a [`Handshake`] from the socket.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if the message cannot be read or
/// deserialized, or its version does not match [`HANDSHAKE_VERSION`].
pub fn recv_handshake(sock: &mut UnixStream) -> Result<String, SandboxError> {
    let data = read_message(sock)?;
    let hs: Handshake = serde_json::from_slice(&data)
        .map_err(|e| SandboxError::Ipc(format!("handshake deserialize: {e}")))?;
    if hs.version != HANDSHAKE_VERSION {
        return Err(SandboxError::Ipc(format!(
            "handshake version mismatch: expected {}, got {}",
            HANDSHAKE_VERSION, hs.version
        )));
    }
    Ok(hs.name)
}

pub const SYNC_READY: &[u8] = b"ready";
pub const SYNC_GO: &[u8] = b"go";

/// Send a raw sync message (see [`SYNC_READY`] / [`SYNC_GO`]).
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if the socket write fails.
pub fn send_sync(sock: &mut UnixStream, msg: &[u8]) -> Result<(), SandboxError> {
    sock.write_all(msg)
        .map_err(|e| SandboxError::Ipc(format!("sync send: {e}")))
}

/// Receive a raw sync message, expecting `expected`.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if the read fails or the received bytes
/// differ from `expected`.
pub fn recv_sync(sock: &mut UnixStream, expected: &[u8]) -> Result<(), SandboxError> {
    let mut buf = vec![0u8; expected.len()];
    sock.read_exact(&mut buf)
        .map_err(|e| SandboxError::Ipc(format!("sync recv: {e}")))?;
    if buf[..] != *expected {
        return Err(SandboxError::Ipc(format!(
            "unexpected sync message: expected {:?}, got {:?}",
            std::str::from_utf8(expected).unwrap_or("?"),
            std::str::from_utf8(&buf).unwrap_or("?")
        )));
    }
    Ok(())
}

/// Messages sent by the parent to the persistent sandbox child.
///
/// Every request carries a [`RunId`]; the child echoes it in the matching
/// response so the parent routes results by id.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub enum ParentMsg {
    #[serde(rename = "exit")]
    Exit,
    #[serde(rename = "ls")]
    Ls { run: RunId, path: String },
    #[serde(rename = "pwd")]
    Pwd { run: RunId },
    #[serde(rename = "cd")]
    Cd { run: RunId, path: String },
    /// Run a command. The child answers with an [`ExecLine`](ChildMsg::ExecLine)
    /// per output line while the command runs, then the exit code.
    #[serde(rename = "exec")]
    Exec {
        run: RunId,
        command: String,
        /// Sandbox-side working directory for the command. Never touches
        /// host paths: the caller translates before sending.
        workdir: Option<String>,
        /// Kill the command after this many seconds. `None` runs without a
        /// hard timeout (interactive use).
        timeout_secs: Option<u64>,
    },
    /// A filesystem operation executed inside the namespace.
    #[serde(rename = "fs")]
    Fs { run: RunId, op: FsOp },
}

/// Messages sent by the sandbox child to the parent.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub enum ChildMsg {
    /// Outcome of the child's one-time namespace and mount setup, sent before
    /// it enters the request loop. The parent waits for it, so a sandbox that
    /// could not isolate fails at construction instead of looking usable.
    /// Carries the child's own error so the parent rebuilds the same variant,
    /// which is how "this host cannot sandbox" stays distinguishable from a
    /// sandbox that broke.
    ///
    /// Failures after this point need no message: the child just exits and the
    /// parent's read fails, which already fails every pending waiter.
    #[serde(rename = "setup")]
    Setup { error: Option<SandboxError> },
    #[serde(rename = "ls_result")]
    LsResult { run: RunId, entries: Vec<DirEntry> },
    #[serde(rename = "pwd_result")]
    PwdResult { run: RunId, path: String },
    #[serde(rename = "cd_result")]
    CdResult {
        run: RunId,
        /// Why the directory could not be entered, which is a failure of the
        /// call rather than output of a command.
        error: Option<String>,
    },
    /// One output line of a running command, sent as it arrives. `run` is the
    /// `Exec` that asked for it, so the caller watches one run and not the
    /// whole child.
    #[serde(rename = "exec_line")]
    ExecLine {
        run: RunId,
        stream: JobStream,
        line: String,
    },
    /// The end of a command: no more lines are coming for this `run`.
    #[serde(rename = "exec_result")]
    ExecResult { run: RunId, exit_code: i32 },
    #[serde(rename = "fs_result")]
    FsResult { run: RunId, result: FsResult },
}

/// A filesystem operation the child executes natively inside the namespace.
///
/// Except where noted, `path` is an absolute path translated by the calling
/// process (host → sandbox) before this message is built.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op")]
pub enum FsOp {
    #[serde(rename = "read")]
    Read {
        path: String,
        /// Upper bound on bytes returned; larger files error out.
        max_bytes: u64,
    },
    #[serde(rename = "read_line_window")]
    ReadLineWindow {
        path: String,
        /// 1-based line to start at; negative counts back from the end.
        offset: i64,
        limit: Option<u64>,
        /// Upper bound on the returned window.
        max_bytes: u64,
    },
    #[serde(rename = "read_byte_window")]
    ReadByteWindow {
        path: String,
        /// Byte to start at; negative counts back from the end.
        offset: i64,
        len: Option<u64>,
        /// Upper bound on the returned window.
        max_bytes: u64,
    },
    #[serde(rename = "read_line_page")]
    ReadLinePage {
        path: String,
        /// 1-based line to start at.
        offset: u64,
        limit: Option<u64>,
        max_line_bytes: Option<u64>,
        /// Read on past the page to count every line in the file.
        count: bool,
        /// Upper bound on the returned page.
        max_bytes: u64,
    },
    #[serde(rename = "metadata")]
    Metadata { path: String },
    #[serde(rename = "dir")]
    Dir { path: String, depth: u32 },
    #[serde(rename = "exists")]
    Exists { path: String },
    /// Content is base64-encoded bytes.
    #[serde(rename = "write")]
    Write { path: String, content: String },
    /// Content is base64-encoded bytes.
    #[serde(rename = "append")]
    Append { path: String, content: String },
    /// Content is base64-encoded bytes.
    #[serde(rename = "atomic_write")]
    AtomicWrite { path: String, content: String },
    #[serde(rename = "remove")]
    Remove { path: String, recursive: bool },
    #[serde(rename = "rename")]
    Rename { from: String, to: String },
    #[serde(rename = "mkdir")]
    Mkdir { path: String, parents: bool },
    /// Absolute search root plus one or more glob patterns.
    #[serde(rename = "glob")]
    Glob {
        path: String,
        patterns: Vec<String>,
        gitignore: bool,
        sort_mtime: bool,
        limit: Option<usize>,
    },
    #[serde(rename = "grep")]
    Grep {
        path: Option<String>,
        pattern: String,
        include: Option<String>,
        exclude: Option<String>,
        context_before: usize,
        context_after: usize,
        limit: usize,
        max_line_bytes: usize,
    },
}

/// Result of an [`FsOp`]. Byte payloads stay base64 so JSON messages with
/// binary content stay compact.
#[derive(Serialize, Deserialize, Debug)]
pub enum FsResult {
    #[serde(rename = "ok")]
    Ok(FsReply),
    #[serde(rename = "error")]
    Err(String),
}

/// Successful [`FsOp`] reply.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "reply")]
pub enum FsReply {
    /// Read result: base64-encoded bytes.
    #[serde(rename = "bytes")]
    Bytes { data: String },
    /// Structured payload (metadata table, dir entries, exists bool, glob
    /// paths, grep entries). Paths inside are sandbox-side absolute paths;
    /// the caller translates them back to the host view.
    #[serde(rename = "value")]
    Value { payload: Value },
    /// Write/append/atomic_write/remove/rename/mkdir succeeded.
    #[serde(rename = "done")]
    Done,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

fn write_message(sock: &mut UnixStream, data: &[u8]) -> Result<(), SandboxError> {
    let len: u32 = data
        .len()
        .try_into()
        .map_err(|_| SandboxError::Ipc("message too large".into()))?;
    let header = len.to_be_bytes();
    sock.write_all(&header)
        .map_err(|e| SandboxError::Ipc(format!("write header: {e}")))?;
    sock.write_all(data)
        .map_err(|e| SandboxError::Ipc(format!("write payload: {e}")))?;
    Ok(())
}

fn read_message(sock: &mut UnixStream) -> Result<Vec<u8>, SandboxError> {
    let mut header = [0u8; 4];
    sock.read_exact(&mut header)
        .map_err(|e| SandboxError::Ipc(format!("read header: {e}")))?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_MSG_LEN {
        return Err(SandboxError::Ipc(format!(
            "message too large: {len} bytes (max {MAX_MSG_LEN})"
        )));
    }
    let mut buf = vec![0u8; len];
    sock.read_exact(&mut buf)
        .map_err(|e| SandboxError::Ipc(format!("read payload: {e}")))?;
    Ok(buf)
}

/// Send a [`ChildMsg`] to the parent process over the IPC socket.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if serialization or the socket write fails.
pub fn send_child_msg(sock: &mut UnixStream, msg: &ChildMsg) -> Result<(), SandboxError> {
    let label = child_msg_label(msg);
    let data = serde_json::to_vec(msg)
        .map_err(|e| SandboxError::Ipc(format!("serialize child msg: {e}")))?;
    let payload = serde_json::to_string(msg).unwrap_or_else(|_| "\"<unserializable>\"".to_string());
    protocol_log("send", label, &payload);
    let r = write_message(sock, &data);
    let pid = std::process::id();
    debug!(pid = %pid, msg = %label, ok = r.is_ok(), "ipc: child send");
    r
}

/// Receive a [`ChildMsg`] from the parent process over the IPC socket.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if the message cannot be read or
/// deserialized.
pub fn recv_child_msg(sock: &mut UnixStream) -> Result<ChildMsg, SandboxError> {
    let data = read_message(sock)?;
    let msg: ChildMsg = serde_json::from_slice(&data)
        .map_err(|e| SandboxError::Ipc(format!("deserialize child msg: {e}")))?;
    let payload =
        serde_json::to_string(&msg).unwrap_or_else(|_| "\"<unserializable>\"".to_string());
    protocol_log("recv", child_msg_label(&msg), &payload);
    debug!(pid = %std::process::id(), msg = ?msg, "ipc: child recv");
    Ok(msg)
}

/// Send a [`ParentMsg`] to the child process over the IPC socket.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if serialization or the socket write fails.
pub fn send_parent_msg(sock: &mut UnixStream, msg: &ParentMsg) -> Result<(), SandboxError> {
    let label = parent_msg_label(msg);
    let data = serde_json::to_vec(msg)
        .map_err(|e| SandboxError::Ipc(format!("serialize parent msg: {e}")))?;
    let payload = serde_json::to_string(msg).unwrap_or_else(|_| "\"<unserializable>\"".to_string());
    protocol_log("send", label, &payload);
    let r = write_message(sock, &data);
    debug!(pid = %std::process::id(), msg = %label, ok = r.is_ok(), "ipc: parent send");
    r
}

/// Send an exit signal to the child process.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if the socket write fails.
pub fn send_exit(sock: &mut UnixStream) -> Result<(), SandboxError> {
    send_parent_msg(sock, &ParentMsg::Exit)
}

/// Receive a [`ParentMsg`] from the child process over the IPC socket.
///
/// # Errors
///
/// Returns [`SandboxError::Ipc`] if the message cannot be read or
/// deserialized.
pub fn recv_parent_msg(sock: &mut UnixStream) -> Result<ParentMsg, SandboxError> {
    let data = read_message(sock)?;
    let msg: ParentMsg = serde_json::from_slice(&data)
        .map_err(|e| SandboxError::Ipc(format!("deserialize parent msg: {e}")))?;
    let payload =
        serde_json::to_string(&msg).unwrap_or_else(|_| "\"<unserializable>\"".to_string());
    protocol_log("recv", parent_msg_label(&msg), &payload);
    debug!(pid = %std::process::id(), msg = ?msg, "ipc: parent recv");
    Ok(msg)
}

fn child_msg_label(msg: &ChildMsg) -> &'static str {
    match msg {
        ChildMsg::Setup { .. } => "setup",
        ChildMsg::LsResult { .. } => "ls_result",
        ChildMsg::PwdResult { .. } => "pwd_result",
        ChildMsg::CdResult { .. } => "cd_result",
        ChildMsg::ExecLine { .. } => "exec_line",
        ChildMsg::ExecResult { .. } => "exec_result",
        ChildMsg::FsResult { .. } => "fs_result",
    }
}

fn parent_msg_label(msg: &ParentMsg) -> &'static str {
    match msg {
        ParentMsg::Exit => "exit",
        ParentMsg::Ls { .. } => "ls",
        ParentMsg::Pwd { .. } => "pwd",
        ParentMsg::Cd { .. } => "cd",
        ParentMsg::Exec { .. } => "exec",
        ParentMsg::Fs { .. } => "fs",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().unwrap()
    }

    #[test]
    fn write_read_message_roundtrip() {
        let (mut tx, mut rx) = pair();
        let data = b"hello world";
        write_message(&mut tx, data).unwrap();
        let got = read_message(&mut rx).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn write_read_empty_message() {
        let (mut tx, mut rx) = pair();
        write_message(&mut tx, b"").unwrap();
        let got = read_message(&mut rx).unwrap();
        assert!(got.is_empty());
    }

    #[test]
    fn read_message_rejects_oversized() {
        let (mut tx, mut rx) = pair();
        let len = (u32::try_from(MAX_MSG_LEN).unwrap() + 1).to_be_bytes();
        tx.write_all(&len).unwrap();
        let err = read_message(&mut rx).unwrap_err();
        assert!(err.to_string().contains("message too large"));
    }

    #[test]
    fn handshake_roundtrip() {
        let (mut tx, mut rx) = pair();
        send_handshake(&mut tx, "maki-server").unwrap();
        let name = recv_handshake(&mut rx).unwrap();
        assert_eq!(name, "maki-server");
    }

    #[test]
    fn handshake_version_mismatch() {
        let (mut tx, mut rx) = pair();
        let hs = Handshake {
            name: "bad".into(),
            version: 999,
        };
        let data = serde_json::to_vec(&hs).unwrap();
        write_message(&mut tx, &data).unwrap();
        let err = recv_handshake(&mut rx).unwrap_err();
        assert!(err.to_string().contains("version mismatch"));
    }

    #[test]
    fn sync_roundtrip() {
        let (mut tx, mut rx) = pair();
        send_sync(&mut tx, SYNC_READY).unwrap();
        recv_sync(&mut rx, SYNC_READY).unwrap();
    }

    #[test]
    fn sync_wrong_message() {
        let (mut tx, mut rx) = pair();
        tx.write_all(SYNC_READY).unwrap();
        let err = recv_sync(&mut rx, SYNC_GO).unwrap_err();
        assert!(err.to_string().contains("unexpected sync"));
    }

    #[test]
    fn parent_msg_exit_roundtrip() {
        let (mut tx, mut rx) = pair();
        send_parent_msg(&mut tx, &ParentMsg::Exit).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        assert!(matches!(got, ParentMsg::Exit));
    }

    #[test]
    fn parent_msg_ls_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ParentMsg::Ls {
            run: RunId(8),
            path: "/tmp".into(),
        };
        send_parent_msg(&mut tx, &msg).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        match got {
            ParentMsg::Ls { run, path } => {
                assert_eq!(run, RunId(8));
                assert_eq!(path, "/tmp");
            }
            other => panic!("expected Ls, got {other:?}"),
        }
    }

    #[test]
    fn parent_msg_pwd_roundtrip() {
        let (mut tx, mut rx) = pair();
        send_parent_msg(&mut tx, &ParentMsg::Pwd { run: RunId(10) }).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        assert!(matches!(got, ParentMsg::Pwd { run: RunId(10) }));
    }

    #[test]
    fn parent_msg_cd_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ParentMsg::Cd {
            run: RunId(12),
            path: "/home".into(),
        };
        send_parent_msg(&mut tx, &msg).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        match got {
            ParentMsg::Cd { run, path } => {
                assert_eq!(run, RunId(12));
                assert_eq!(path, "/home");
            }
            other => panic!("expected Cd, got {other:?}"),
        }
    }

    #[test]
    fn parent_msg_exec_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ParentMsg::Exec {
            run: RunId(13),
            command: "ls -la".into(),
            workdir: Some("/home/maki/workspace/maki".into()),
            timeout_secs: Some(30),
        };
        send_parent_msg(&mut tx, &msg).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        match got {
            ParentMsg::Exec {
                run,
                command,
                workdir,
                timeout_secs,
            } => {
                assert_eq!(run, RunId(13));
                assert_eq!(command, "ls -la");
                assert_eq!(workdir.as_deref(), Some("/home/maki/workspace/maki"));
                assert_eq!(timeout_secs, Some(30));
            }
            other => panic!("expected Exec, got {other:?}"),
        }
    }

    #[test]
    fn parent_msg_fs_read_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ParentMsg::Fs {
            run: RunId(20),
            op: FsOp::Read {
                path: "/home/maki/workspace/a.txt".into(),
                max_bytes: 1024,
            },
        };
        send_parent_msg(&mut tx, &msg).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        match got {
            ParentMsg::Fs { run, op } => {
                assert_eq!(run, RunId(20));
                match op {
                    FsOp::Read { path, max_bytes } => {
                        assert_eq!(path, "/home/maki/workspace/a.txt");
                        assert_eq!(max_bytes, 1024);
                    }
                    other => panic!("expected FsOp::Read, got {other:?}"),
                }
            }
            other => panic!("expected Fs, got {other:?}"),
        }
    }

    #[test]
    fn parent_msg_fs_write_roundtrip() {
        let (mut tx, mut rx) = pair();
        let content = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"hi");
        let msg = ParentMsg::Fs {
            run: RunId(21),
            op: FsOp::Write {
                path: "/tmp/x".into(),
                content,
            },
        };
        send_parent_msg(&mut tx, &msg).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        match got {
            ParentMsg::Fs {
                run,
                op: FsOp::Write { path, content },
            } => {
                let got =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, content)
                        .unwrap();
                assert_eq!(run, RunId(21));
                assert_eq!(path, "/tmp/x");
                assert_eq!(got, b"hi");
            }
            other => panic!("expected Fs::Write, got {other:?}"),
        }
    }

    #[test]
    fn parent_msg_fs_grep_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ParentMsg::Fs {
            run: RunId(22),
            op: FsOp::Grep {
                path: Some("/home/maki/workspace/src".into()),
                pattern: "TODO".into(),
                include: Some("*.rs".into()),
                exclude: None,
                context_before: 1,
                context_after: 2,
                limit: 5,
                max_line_bytes: 100,
            },
        };
        send_parent_msg(&mut tx, &msg).unwrap();
        let got = recv_parent_msg(&mut rx).unwrap();
        match got {
            ParentMsg::Fs {
                run,
                op:
                    FsOp::Grep {
                        path,
                        pattern,
                        include,
                        exclude,
                        context_before,
                        context_after,
                        limit,
                        max_line_bytes,
                    },
            } => {
                assert_eq!(run, RunId(22));
                assert_eq!(path.as_deref(), Some("/home/maki/workspace/src"));
                assert_eq!(pattern, "TODO");
                assert_eq!(pattern, "TODO");
                assert_eq!(include.as_deref(), Some("*.rs"));
                assert_eq!(exclude, None);
                assert_eq!(context_before, 1);
                assert_eq!(context_after, 2);
                assert_eq!(limit, 5);
                assert_eq!(max_line_bytes, 100);
            }
            other => panic!("expected Fs::Grep, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_ls_result_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::LsResult {
            run: RunId(1),
            entries: vec![DirEntry {
                name: "src".into(),
                is_dir: true,
            }],
        };
        send_child_msg(&mut tx, &msg).unwrap();
        let got = recv_child_msg(&mut rx).unwrap();
        match got {
            ChildMsg::LsResult { run, entries } => {
                assert_eq!(run, RunId(1));
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].name, "src");
                assert!(entries[0].is_dir);
            }
            other => panic!("expected LsResult, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_pwd_result_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::PwdResult {
            run: RunId(2),
            path: "/home/maki/workspace".into(),
        };
        send_child_msg(&mut tx, &msg).unwrap();
        let got = recv_child_msg(&mut rx).unwrap();
        match got {
            ChildMsg::PwdResult { run, path } => {
                assert_eq!(run, RunId(2));
                assert_eq!(path, "/home/maki/workspace");
            }
            other => panic!("expected PwdResult, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_cd_result_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::CdResult {
            run: RunId(4),
            error: Some("no such directory".into()),
        };
        send_child_msg(&mut tx, &msg).unwrap();
        match recv_child_msg(&mut rx).unwrap() {
            ChildMsg::CdResult { run, error } => {
                assert_eq!(run, RunId(4));
                assert_eq!(error.as_deref(), Some("no such directory"));
            }
            other => panic!("expected CdResult, got {other:?}"),
        }
    }

    /// The stream tag has to survive the socket: it is what lets a caller act
    /// on a diagnostic without guessing from its text.
    #[test]
    fn child_msg_exec_line_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::ExecLine {
            run: RunId(5),
            stream: JobStream::Stderr,
            line: "warning".into(),
        };
        send_child_msg(&mut tx, &msg).unwrap();
        match recv_child_msg(&mut rx).unwrap() {
            ChildMsg::ExecLine { run, stream, line } => {
                assert_eq!(run, RunId(5));
                assert_eq!(stream, JobStream::Stderr);
                assert_eq!(line, "warning");
            }
            other => panic!("expected ExecLine, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_exec_result_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::ExecResult {
            run: RunId(6),
            exit_code: 3,
        };
        send_child_msg(&mut tx, &msg).unwrap();
        match recv_child_msg(&mut rx).unwrap() {
            ChildMsg::ExecResult { run, exit_code } => {
                assert_eq!(run, RunId(6));
                assert_eq!(exit_code, 3);
            }
            other => panic!("expected ExecResult, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_fs_result_bytes_roundtrip() {
        let (mut tx, mut rx) = pair();
        let data =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"\x00\xffhi");
        let msg = ChildMsg::FsResult {
            run: RunId(30),
            result: FsResult::Ok(FsReply::Bytes { data }),
        };
        send_child_msg(&mut tx, &msg).unwrap();
        let got = recv_child_msg(&mut rx).unwrap();
        match got {
            ChildMsg::FsResult { run, result } => match result {
                FsResult::Ok(FsReply::Bytes { data }) => {
                    let bytes =
                        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
                            .unwrap();
                    assert_eq!(run, RunId(30));
                    assert_eq!(bytes, b"\x00\xffhi");
                }
                other => panic!("expected FsResult::Ok(Bytes), got {other:?}"),
            },
            other => panic!("expected FsResult, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_fs_result_error_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::FsResult {
            run: RunId(31),
            result: FsResult::Err("permission denied".into()),
        };
        send_child_msg(&mut tx, &msg).unwrap();
        let got = recv_child_msg(&mut rx).unwrap();
        match got {
            ChildMsg::FsResult { run, result } => {
                assert_eq!(run, RunId(31));
                assert!(matches!(result, FsResult::Err(ref e) if e == "permission denied"));
            }
            other => panic!("expected FsResult, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_fs_result_done_roundtrip() {
        let (mut tx, mut rx) = pair();
        let msg = ChildMsg::FsResult {
            run: RunId(32),
            result: FsResult::Ok(FsReply::Done),
        };
        send_child_msg(&mut tx, &msg).unwrap();
        let got = recv_child_msg(&mut rx).unwrap();
        match got {
            ChildMsg::FsResult { run, result } => {
                assert_eq!(run, RunId(32));
                assert!(matches!(result, FsResult::Ok(FsReply::Done)));
            }
            other => panic!("expected FsResult, got {other:?}"),
        }
    }

    #[test]
    fn child_msg_label_all_variants() {
        assert_eq!(child_msg_label(&ChildMsg::Setup { error: None }), "setup");
        assert_eq!(
            child_msg_label(&ChildMsg::LsResult {
                run: RunId(0),
                entries: vec![]
            }),
            "ls_result"
        );
        assert_eq!(
            child_msg_label(&ChildMsg::PwdResult {
                run: RunId(0),
                path: String::new()
            }),
            "pwd_result"
        );
        assert_eq!(
            child_msg_label(&ChildMsg::CdResult {
                run: RunId(0),
                error: None
            }),
            "cd_result"
        );
        assert_eq!(
            child_msg_label(&ChildMsg::ExecLine {
                run: RunId(0),
                stream: JobStream::Stdout,
                line: String::new(),
            }),
            "exec_line"
        );
        assert_eq!(
            child_msg_label(&ChildMsg::ExecResult {
                run: RunId(0),
                exit_code: 0
            }),
            "exec_result"
        );
        assert_eq!(
            child_msg_label(&ChildMsg::FsResult {
                run: RunId(0),
                result: FsResult::Ok(FsReply::Done)
            }),
            "fs_result"
        );
    }

    #[test]
    fn setup_msg_roundtrip_ready() {
        let (mut tx, mut rx) = pair();
        send_child_msg(&mut tx, &ChildMsg::Setup { error: None }).unwrap();
        assert!(matches!(
            recv_child_msg(&mut rx).unwrap(),
            ChildMsg::Setup { error: None }
        ));
    }

    /// The parent rebuilds the child's error to decide whether the host simply
    /// cannot sandbox, so the variant has to survive the socket.
    #[test]
    fn setup_msg_preserves_isolation_unavailable() {
        let (mut tx, mut rx) = pair();
        send_child_msg(
            &mut tx,
            &ChildMsg::Setup {
                error: Some(SandboxError::IsolationUnavailable("denied".into())),
            },
        )
        .unwrap();
        let ChildMsg::Setup { error: Some(e) } = recv_child_msg(&mut rx).unwrap() else {
            panic!("expected a failed setup message");
        };
        assert!(
            e.is_isolation_unavailable(),
            "variant must survive the wire"
        );
        assert_eq!(
            e.to_string(),
            "filesystem isolation unavailable: unshare(CLONE_NEWNS) failed: denied"
        );
    }

    #[test]
    fn setup_msg_keeps_other_failures_distinguishable() {
        let (mut tx, mut rx) = pair();
        send_child_msg(
            &mut tx,
            &ChildMsg::Setup {
                error: Some(SandboxError::Mount("bad bind".into())),
            },
        )
        .unwrap();
        let ChildMsg::Setup { error: Some(e) } = recv_child_msg(&mut rx).unwrap() else {
            panic!("expected a failed setup message");
        };
        assert!(
            !e.is_isolation_unavailable(),
            "a broken mount is not host unavailability and must not be skipped"
        );
        assert!(matches!(e, SandboxError::Mount(_)), "got {e}");
    }

    #[test]
    fn parent_msg_label_all_variants() {
        assert_eq!(parent_msg_label(&ParentMsg::Exit), "exit");
        assert_eq!(
            parent_msg_label(&ParentMsg::Ls {
                run: RunId(0),
                path: String::new()
            }),
            "ls"
        );
        assert_eq!(parent_msg_label(&ParentMsg::Pwd { run: RunId(0) }), "pwd");
        assert_eq!(
            parent_msg_label(&ParentMsg::Cd {
                run: RunId(0),
                path: String::new()
            }),
            "cd"
        );
        assert_eq!(
            parent_msg_label(&ParentMsg::Exec {
                run: RunId(0),
                command: String::new(),
                workdir: None,
                timeout_secs: None
            }),
            "exec"
        );
        assert_eq!(
            parent_msg_label(&ParentMsg::Fs {
                run: RunId(0),
                op: FsOp::Exists {
                    path: String::new()
                }
            }),
            "fs"
        );
    }
}
