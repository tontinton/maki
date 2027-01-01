//! A terminal over the wire, with a real shell at its end. What ends one is tested at the host.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use maki_protocol::{
    ApiError, Bytes, OpenTerminal, RunOutcome, SessionApi, SessionId, SubscribeRequest,
    Subscription, Terminal, TerminalInput, TerminalOutput, TerminalProgram, TerminalSize,
};
use maki_server::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};
use maki_server::{HostParams, LocalHost, TerminalPrograms};
use maki_storage::StateDir;
use tempfile::TempDir;
use tokio::task::yield_now;
use tokio::time::timeout;

use super::{
    FIRST, OPEN_FAILED, REPLY, SUBSCRIBE_FAILED, key, new_session, prompt, remote_host,
    subscribe_request, subscriber,
};
use crate::remote_host::RemoteHost;
use crate::testing::{NO_LATENCY, Pipes};

const SHELL: &str = "shell";
const EXECUTABLE: u32 = 0o755;
const TERM: &str = "xterm";
const READY: &str = "ready";
/// Hands back all it gets.
const ECHOES: &str = "stty raw -echo\nprintf ready\nexec cat";
const FLOODS: &str = "exec yes";
/// Many times what may be on its way.
const ROUNDS: usize = 64;
/// These run on real time, as the shell does.
const REAL_GUARD: Duration = Duration::from_secs(30);
const HUNG: &str = "what the test waited for never came";
const NOT_A_FLOOD: &str = "the shell prints nothing";
/// A few pieces of 4 KiB on each leg.
const HELD_MAX: usize = 128 * 1024;
const HOARDED: &str = "nothing stopped the shell while nobody read it";
const OUTLIVED: &str = "the shell outlived the link of its client";

struct Rig {
    host: Arc<LocalHost>,
    pipes: Arc<Pipes>,
    remote: RemoteHost,
    session: SessionId,
    watch: Watch,
    _dirs: [TempDir; 2],
}

impl Rig {
    async fn new(script: &str) -> Self {
        let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let shell = state.path().join(SHELL);
        fs::write(&shell, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&shell, Permissions::from_mode(EXECUTABLE)).unwrap();
        let stack = ScriptedStack::new(ScriptedProvider::new(vec![Turn::Text(REPLY)]));
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = Arc::new(LocalHost::new(HostParams {
            terminals: Some(TerminalPrograms {
                maki: shell.clone(),
                shell,
            }),
            ..HostParams::new(Arc::new(stack), storage)
        }));
        let pipes = Pipes::new(host.clone(), NO_LATENCY);
        let remote = remote_host(&pipes).await;
        let opened = remote.open(new_session(cwd.path())).await;
        let session = opened.expect(OPEN_FAILED).id;
        let watch = Watch::attach(&remote, &session, subscriber()).await;
        Self {
            host,
            pipes,
            remote,
            session,
            watch,
            _dirs: [cwd, state],
        }
    }

    async fn terminal(&self) -> Terminal {
        let open = OpenTerminal {
            program: TerminalProgram::Shell,
            term: TERM.into(),
            size: TerminalSize {
                rows: 24,
                columns: 80,
            },
        };
        let opened = self.remote.terminal(&self.watch.id, open).await;
        opened.expect(OPEN_FAILED)
    }

    /// The client takes its subscription over on the link of `remote`.
    async fn is_back_on(&self, remote: &RemoteHost) -> Subscription {
        let request = SubscribeRequest {
            rebind: Some(self.watch.id.clone()),
            ..subscribe_request(&self.session)
        };
        remote.subscribe(request).await.expect(SUBSCRIBE_FAILED)
    }

    /// An open terminal is the only work there is.
    async fn has_no_terminal(&self) {
        let gone = async {
            while self.host.is_busy().await {
                yield_now().await;
            }
        };
        timeout(REAL_GUARD, gone).await.expect(OUTLIVED);
    }
}

async fn read(terminal: &mut Terminal, len: usize) -> Vec<u8> {
    let mut read = Vec::new();
    let reading = async {
        while read.len() < len {
            match terminal.output.recv().await {
                Some(TerminalOutput::Printed(Bytes(bytes))) => read.extend(bytes),
                end => panic!("{end:?} after {read:?}"),
            }
        }
    };
    timeout(REAL_GUARD, reading).await.expect(HUNG);
    read
}

async fn end(terminal: &mut Terminal) -> Option<Result<i32, ApiError>> {
    let reading = async {
        loop {
            match terminal.output.recv().await {
                Some(TerminalOutput::Printed(_)) => {}
                Some(TerminalOutput::Ended(ended)) => return Some(ended),
                None => return None,
            }
        }
    };
    timeout(REAL_GUARD, reading).await.expect(HUNG)
}

/// Also bytes that are no text, and more of them than may be on their way.
#[tokio::test]
async fn a_terminal_carries_every_byte_both_ways() {
    let rig = Rig::new(ECHOES).await;
    let mut terminal = rig.terminal().await;
    assert_eq!(read(&mut terminal, READY.len()).await, READY.as_bytes());
    let every_byte: Vec<u8> = (0..=u8::MAX).collect();

    for _ in 0..ROUNDS {
        let keys = Bytes(every_byte.clone());
        let typed = terminal.input.send(TerminalInput::Keys { keys });
        typed.await.expect(HUNG);
        assert_eq!(read(&mut terminal, every_byte.len()).await, every_byte);
    }
}

#[tokio::test]
async fn the_exit_code_comes_behind_the_last_words() {
    let rig = Rig::new("printf ready\nexit 7").await;
    let mut terminal = rig.terminal().await;
    assert_eq!(read(&mut terminal, READY.len()).await, READY.as_bytes());
    assert_eq!(end(&mut terminal).await, Some(Ok(7)));
}

/// Nobody reads the terminal, and the session goes on beside it. The shell waits meanwhile, and
/// goes on once somebody reads. Nor does the client hoard what comes, which shows once the link
/// is gone.
#[tokio::test]
async fn a_flood_holds_up_no_event() {
    let mut rig = Rig::new(FLOODS).await;
    let mut terminal = rig.terminal().await;
    assert!(!read(&mut terminal, 1).await.is_empty(), "{NOT_A_FLOOD}");

    let sent = rig.remote.send(&rig.watch.id, key(FIRST), prompt());
    timeout(REAL_GUARD, sent).await.expect(HUNG).unwrap();
    let ended = timeout(REAL_GUARD, rig.watch.run_ended()).await;

    let (outcome, _) = ended.expect(HUNG);
    assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
    read(&mut terminal, 2 * HELD_MAX).await;
    rig.pipes.cut();
    let hoarded = async {
        let mut len = 0;
        while let Some(TerminalOutput::Printed(Bytes(bytes))) = terminal.output.recv().await {
            len += bytes.len();
        }
        len
    };
    let hoarded = timeout(REAL_GUARD, hoarded).await.expect(HUNG);
    assert!(hoarded <= HELD_MAX, "{HOARDED}: {hoarded}");
}

#[tokio::test]
async fn a_lost_link_ends_the_terminal_on_both_sides() {
    let rig = Rig::new(FLOODS).await;
    let mut terminal = rig.terminal().await;
    read(&mut terminal, 1).await;

    rig.pipes.cut();

    let ended = end(&mut terminal).await;
    let is_lost = matches!(ended, Some(Err(ApiError::Transport { .. })));
    assert!(is_lost, "{ended:?}");
    rig.has_no_terminal().await;
}

/// The first link froze, so the host hears of no end of it. Nothing tells it from one on which
/// the client only is silent.
#[tokio::test]
async fn a_client_that_is_back_on_another_link_has_no_terminal_on_the_last() {
    let rig = Rig::new(ECHOES).await;
    let mut terminal = rig.terminal().await;
    read(&mut terminal, READY.len()).await;

    let next = remote_host(&rig.pipes).await;
    let _back = rig.is_back_on(&next).await;

    rig.has_no_terminal().await;
}

/// As after it fell behind, and his shell has nothing to do with that.
#[tokio::test]
async fn a_client_that_subscribes_again_on_its_link_keeps_its_terminal() {
    let rig = Rig::new(ECHOES).await;
    let mut terminal = rig.terminal().await;
    read(&mut terminal, READY.len()).await;

    let _back = rig.is_back_on(&rig.remote).await;

    let keys = Bytes(READY.into());
    let typed = terminal.input.send(TerminalInput::Keys { keys });
    typed.await.expect(HUNG);
    assert_eq!(read(&mut terminal, READY.len()).await, READY.as_bytes());
}
