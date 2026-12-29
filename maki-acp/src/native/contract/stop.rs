//! A host that goes with its process, as `maki acp` serves one: once the
//! client's input ends, serving returns only when the sessions are on disk,
//! since the process exits right after.

use std::path::Path;
use std::sync::Arc;

use maki_agent::session::StoredSession;
use maki_protocol::testing::FakeHost;
use maki_protocol::{
    Command, CommandAck, HostInfo, OpenSession, PromptInput, QueueItemId, Sequenced, SessionEvent,
    SessionId, SessionInfo, StartConfig, SubscriptionId,
};
use maki_providers::{ContentBlock, Role};
use maki_server::testing::{ScriptedProvider, Turn, guarded_call, local_host};
use maki_server::{HostSettings, LocalHost};
use maki_storage::StateDir;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use super::{
    FIRST, GUARDED_CALL, KEPT_STREAM, PROMPT, REPLY, SECOND, SESSION, SUBSCRIPTION, guarded, key,
    move_away, new_session, prompt, subscribe_params, to_value,
};
use crate::connection::{ID, METHOD, PARAMS, RESULT};
use crate::front::{self, INITIALIZE};
use crate::native::{EVENT, Event, OPEN, SEND, SUBSCRIBE, SendParams, Subscribed, initialize};
use crate::server::{Service, serve_on};
use crate::testing::{NO_LATENCY, Pipes, RawPeer, StuckMoves, pipe, request};

const PARTIAL: &str = "half a reply";
const QUEUED: &str = "and then the docs";
const SERVE_FAILED: &str = "serving ends cleanly at the end of input";
const NOT_SAVED: &str = "the process may exit before the session is on disk";
const CUT_SHORT: &str = "the file lacks what the client saw last";
const UNANSWERED: &str = "the file has a call without its result";
const NOT_QUEUED: &str = "the prompt did not wait behind the run";
const RAN_UNSEEN: &str = "a prompt that waited is in the file as if it ran";
const NOT_ONCE: &str = "a prompt sent again after the stop must run once";

/// A native client of a host that goes as it leaves.
struct Client {
    peer: RawPeer,
    served: JoinHandle<color_eyre::Result<()>>,
    calls: u64,
    session: SessionId,
    subscription: SubscriptionId,
}

impl Client {
    async fn start(host: LocalHost, cwd: &Path, open: OpenSession) -> Self {
        let (reader, writer, peer) = pipe();
        let host = Arc::new(host);
        let service = Service {
            host: host.clone(),
            own: Some(host),
            launch_dir: cwd.to_path_buf(),
            child_env: Vec::new(),
            relay: false,
            background: false,
            home: None,
        };
        let mut client = Self {
            peer,
            served: tokio::spawn(serve_on(service, reader, writer)),
            calls: 0,
            session: SessionId(String::new()),
            subscription: SubscriptionId(String::new()),
        };
        client.call::<Value>(INITIALIZE, initialize()).await;
        let info: SessionInfo = client.call(OPEN, to_value(open)).await;
        client.session = info.id;
        let subscribe = subscribe_params(KEPT_STREAM, &client.session);
        let subscribed: Subscribed = client.call(SUBSCRIBE, subscribe).await;
        client.subscription = subscribed.id;
        client
    }

    /// Skips the events before the answer.
    async fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> T {
        self.calls += 1;
        let id = json!(self.calls);
        self.peer.send(&request(id.clone(), method, params)).await;
        loop {
            let mut message = self.peer.recv().await;
            if message.get(METHOD).is_none() && message[ID] == id {
                return serde_json::from_value(message[RESULT].take()).unwrap();
            }
        }
    }

    async fn send(&mut self, name: &str, command: Command) -> CommandAck {
        let params = SendParams {
            subscription: self.subscription.clone(),
            key: key(name),
            command,
        };
        self.call(SEND, to_value(params)).await
    }

    async fn sees(&mut self, wanted: impl Fn(&SessionEvent) -> bool) {
        loop {
            let mut message = self.peer.recv().await;
            if message[METHOD] != EVENT {
                continue;
            }
            let event: Event<Sequenced> = serde_json::from_value(message[PARAMS].take()).unwrap();
            if wanted(&event.sequenced.event) {
                return;
            }
        }
    }

    /// Ends the client's input. What the file has the moment serving returns is
    /// all that an exit leaves.
    async fn leave(mut self, storage: &StateDir) -> StoredSession {
        self.peer.close_output().await;
        self.served.await.unwrap().expect(SERVE_FAILED);
        StoredSession::load(self.session.0.parse().unwrap(), storage).expect(NOT_SAVED)
    }
}

fn host(script: Vec<Turn>, storage: &StateDir) -> LocalHost {
    let settings = HostSettings::default();
    local_host(ScriptedProvider::new(script), storage.clone(), settings)
}

fn queued() -> Command {
    Command::Prompt {
        input: PromptInput {
            text: QUEUED.into(),
            images: Vec::new(),
        },
    }
}

fn is_chunk(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::MessageChunk { .. })
}

fn asked(stored: &StoredSession, text: &str) -> usize {
    let messages = stored.messages().iter();
    messages
        .filter(|message| message.user_text() == Some(text))
        .count()
}

/// Whether a reply starts with `text`. A run cut short adds a note to it.
fn replied(stored: &StoredSession, text: &str) -> bool {
    let mut messages = stored.messages().iter();
    messages.any(|message| {
        message.role == Role::Assistant
            && message
                .first_text_content()
                .is_some_and(|said| said.starts_with(text))
    })
}

#[tokio::test(start_paused = true)]
async fn a_run_that_streams_is_saved_before_the_host_goes() {
    let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let storage = StateDir::from_path(state.path().to_path_buf());
    let host = host(vec![Turn::Stall(PARTIAL)], &storage);
    guarded(async {
        let mut client = Client::start(host, cwd.path(), new_session(cwd.path())).await;
        client.send(FIRST, prompt()).await;
        client.sees(is_chunk).await;

        let stored = client.leave(&storage).await;

        assert_eq!(asked(&stored, PROMPT), 1, "{CUT_SHORT}");
        assert!(replied(&stored, PARTIAL), "{CUT_SHORT}");
    })
    .await;
}

/// A host like this keeps no queue on disk. The client still has the prompt
/// and sends it again, which must neither find it half done nor lose it.
#[tokio::test(start_paused = true)]
async fn a_prompt_that_waits_as_the_host_goes_runs_once_when_sent_again() {
    let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let storage = StateDir::from_path(state.path().to_path_buf());
    let first = host(vec![Turn::Stall(PARTIAL)], &storage);
    let second = host(vec![Turn::Text(REPLY)], &storage);
    guarded(async {
        let mut client = Client::start(first, cwd.path(), new_session(cwd.path())).await;
        let session = client.session.clone();
        client.send(FIRST, prompt()).await;
        client.sees(is_chunk).await;
        let ack = client.send(SECOND, queued()).await;
        let item = QueueItemId(SECOND.into());
        assert_eq!(ack, CommandAck::Queued { item }, "{NOT_QUEUED}");

        let stored = client.leave(&storage).await;
        assert!(replied(&stored, PARTIAL), "{CUT_SHORT}");
        assert_eq!(asked(&stored, QUEUED), 0, "{RAN_UNSEEN}");

        let resume = OpenSession::Resume {
            id: session,
            cwd: None,
            policy: front::policy(false, false),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let mut client = Client::start(second, cwd.path(), resume).await;
        client.send(SECOND, queued()).await;
        client
            .sees(|event| matches!(event, SessionEvent::RunEnded { .. }))
            .await;
        let stored = client.leave(&storage).await;
        assert!(replied(&stored, PARTIAL), "{CUT_SHORT}");
        assert_eq!(asked(&stored, QUEUED), 1, "{NOT_ONCE}");
        assert!(replied(&stored, REPLY), "{NOT_ONCE}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_run_that_asks_is_saved_with_its_call_answered() {
    let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let storage = StateDir::from_path(state.path().to_path_buf());
    let host = host(vec![guarded_call(GUARDED_CALL)], &storage);
    guarded(async {
        let mut client = Client::start(host, cwd.path(), new_session(cwd.path())).await;
        client.send(FIRST, prompt()).await;
        client
            .sees(|event| matches!(event, SessionEvent::Ask { .. }))
            .await;

        let stored = client.leave(&storage).await;

        let blocks = stored.messages().iter().flat_map(|message| &message.content);
        let is_answer = |block: &ContentBlock| {
            matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == GUARDED_CALL)
        };
        let answers = blocks.filter(|block| is_answer(block)).count();
        assert_eq!(answers, 1, "{UNANSWERED}");
    })
    .await;
}

/// Like a move whose plugin hangs. The call holds the host, so without a limit
/// the exit waits for the call, and the call for the end of its session.
#[tokio::test(start_paused = true)]
async fn a_call_that_is_never_answered_holds_up_no_exit() {
    let cwd = TempDir::new().unwrap();
    let info = SessionInfo {
        id: SessionId(SESSION.into()),
        cwd: cwd.path().to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    let stuck = Arc::new(StuckMoves(Arc::new(FakeHost::new(info, Vec::new()))));
    let service = Pipes::new(stuck, cwd.path(), NO_LATENCY).service();
    let (reader, writer, mut peer) = pipe();
    let served = tokio::spawn(serve_on(service, reader, writer));
    peer.send(&request(json!(0), INITIALIZE, initialize()))
        .await;
    peer.recv().await;
    let params = SendParams {
        subscription: SubscriptionId(SUBSCRIPTION.into()),
        key: key(FIRST),
        command: move_away(),
    };
    peer.send(&request(json!(1), SEND, to_value(params))).await;

    peer.close_output().await;

    guarded(served).await.unwrap().expect(SERVE_FAILED);
}
