//! What is long: a transcript, an event of it and a single message. A client on the wire
//! gets all of it, as one in the host's process does.

use std::path::Path;
use std::sync::Arc;

use maki_agent::session::StoredSession;
use maki_protocol::{
    Command, CommittedMessage, OpenSession, PromptInput, SessionApi, SessionId, StartConfig,
    ThreadView,
};
use maki_providers::{ContentBlock, Message, Role};
use maki_server::HostSettings;
use maki_server::testing::{ScriptedProvider, Turn, Watch, scripted_host};
use maki_storage::StateDir;
use maki_storage::sessions::SessionClaim;
use tempfile::TempDir;

use super::{FIRST, OPEN_FAILED, REPLY, SEND_FAILED, guarded, key, remote_host, subscriber};
use crate::front;
use crate::testing::{NO_LATENCY, Pipes};

const MIB: usize = 1024 * 1024;
/// Of 1 MiB each.
const MESSAGES: usize = 40;
/// Many times what a catch-up puts in one event.
const HUGE: usize = 33 * MIB;
const LETTER: &str = "x";
const SIGNATURE: &str = "signed";
const NOT_WHOLE: &str = "the client has another transcript than the host";

/// Keeps a session of `messages` where the host of `state` looks for it.
fn store(state: &TempDir, cwd: &Path, messages: Vec<Message>) -> SessionId {
    let storage = StateDir::from_path(state.path().to_path_buf());
    let model = ScriptedProvider::model().spec();
    let mut stored = StoredSession::new(&model, &cwd.to_string_lossy());
    for message in messages {
        stored.push_message(message);
    }
    let claim = SessionClaim::acquire(stored.id, &storage).unwrap();
    stored.save(&claim, &storage).unwrap();
    SessionId(stored.id.to_string())
}

/// Prompts and replies of 1 MiB each, of which the model reads little, or the host would
/// sum them up. The first reply thought ahead of it, under a
/// signature that a new frame voids.
fn long_transcript() -> Vec<Message> {
    let mut messages: Vec<Message> = (0..MESSAGES)
        .map(|nth| Message {
            role: match nth % 2 {
                0 => Role::User,
                _ => Role::Assistant,
            },
            content: vec![ContentBlock::Text {
                text: LETTER.into(),
            }]
            .into(),
            display_text: Some(LETTER.repeat(MIB)),
            ..Message::default()
        })
        .collect();
    let thought = ContentBlock::Thinking {
        thinking: LETTER.into(),
        signature: Some(SIGNATURE.into()),
        reasoning_id: None,
        progress_update: false,
    };
    Arc::make_mut(&mut messages[1].content).insert(0, thought);
    messages
}

async fn resume(api: &dyn SessionApi, id: SessionId) {
    let resume = OpenSession::Resume {
        id,
        cwd: None,
        policy: front::policy(false, false),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    api.open(resume).await.expect(OPEN_FAILED);
}

/// Comparing by `assert_eq` would print megabytes.
fn assert_same(ours: &ThreadView, theirs: &ThreadView) {
    assert_eq!(
        ours.transcript.len(),
        theirs.transcript.len(),
        "{NOT_WHOLE}"
    );
    assert!(ours == theirs, "{NOT_WHOLE}");
}

#[tokio::test(start_paused = true)]
async fn a_long_transcript_opens_whole() {
    let cwd = TempDir::new().unwrap();
    let (host, state) = scripted_host(Vec::new(), HostSettings::default());
    let session = store(&state, cwd.path(), long_transcript());
    let pipes = Pipes::new(host.clone(), NO_LATENCY);
    guarded(async {
        let remote = remote_host(&pipes).await;
        resume(&remote, session.clone()).await;

        let far = Watch::attach(&remote, &session, subscriber()).await;

        let near = Watch::attach(&*host, &session, subscriber()).await;
        assert_eq!(near.view.root.transcript.len(), MESSAGES);
        assert_same(&far.view.root, &near.view.root);
    })
    .await;
}

/// Sends `text` from a client in the host's process while another watches from afar, on
/// one stream all along. Returns what each of them has once the run is over.
async fn prompted(messages: Vec<Message>, text: String) -> (ThreadView, ThreadView) {
    let cwd = TempDir::new().unwrap();
    let (host, state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
    let session = store(&state, cwd.path(), messages);
    let pipes = Pipes::new(host.clone(), NO_LATENCY);
    guarded(async {
        let remote = remote_host(&pipes).await;
        resume(&remote, session.clone()).await;
        let mut far = Watch::attach(&remote, &session, subscriber()).await;
        let mut near = Watch::attach(&*host, &session, subscriber()).await;

        let input = PromptInput {
            text,
            images: Vec::new(),
        };
        host.send(&near.id, key(FIRST), Command::Prompt { input })
            .await
            .expect(SEND_FAILED);
        near.run_ended().await;
        far.run_ended().await;
        (far.view.root, near.view.root)
    })
    .await
}

/// The first run of a stored session starts a frame, which rewrites the transcript as
/// the thinking in it loses its signature. A live rewrite is one event.
#[tokio::test(start_paused = true)]
async fn a_long_rewrite_arrives_on_the_stream() {
    let (far, near) = prompted(long_transcript(), REPLY.into()).await;

    assert!(near.transcript.len() > MESSAGES);
    assert_same(&far, &near);
}

#[tokio::test(start_paused = true)]
async fn a_huge_message_arrives_whole() {
    let huge = LETTER.repeat(HUGE);

    let (far, near) = prompted(vec![Message::user(REPLY.into())], huge.clone()).await;

    let is_huge = |told: &CommittedMessage| told.message.user_text() == Some(huge.as_str());
    assert!(near.transcript.iter().any(is_huge), "{NOT_WHOLE}");
    assert_same(&far, &near);
}
