//! What is longer than one line of the wire: a transcript, an event of it and a
//! single message. A client on the wire ends up with all of it, or is told what it
//! does not get, and one in the host's process never notices the wire.

use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use maki_agent::session::StoredSession;
use maki_protocol::testing::FakeHost;
use maki_protocol::{
    Command, CommittedMessage, HostInfo, Mode, OpenSession, PromptInput, QueueItem, QueueItemId,
    QueuedWork, ResumePoint, Seq, Sequenced, SessionApi, SessionEvent, SessionId, SessionInfo,
    SessionView, StartConfig, SubscribeRequest, Subscription, ThreadView, ToolCall, ToolCallId,
    ToolOutput, ToolStatus,
};
use maki_providers::{ContentBlock, Message, Role};
use maki_server::HostSettings;
use maki_server::testing::{ScriptedProvider, Turn, Watch, scripted_host};
use maki_storage::StateDir;
use maki_storage::sessions::SessionClaim;
use tempfile::TempDir;
use test_case::test_case;

use super::{
    FEED_CAPACITY, FIRST, GUARDED_CALL, OPEN_FAILED, REPLY, SECOND, SEND_FAILED, SESSION,
    SUBSCRIBE_FAILED, drafted, guarded, key, remote_host, subscribe_request, subscriber,
};
use crate::connection::MAX_LINE_BYTES;
use crate::front;
use crate::testing::{NO_LATENCY, Pipes};

const MIB: usize = 1024 * 1024;
/// More than a line holds, of messages that each fit one many times.
const MESSAGES: usize = 40;
const LETTER: &str = "x";
const SIGNATURE: &str = "signed";
const NOT_WHOLE: &str = "the client has another transcript than the host";
const NOT_ENDED: &str = "the stream went on without the event that fits no line";
const ENDED_AGAIN: &str = "the stream that came back ended too";
const NOT_NAMED: &str = "nothing says how large the message left out is";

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
            }],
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
    messages[1].content.insert(0, thought);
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

/// Reads `subscription` up to the end of its catch-up, or to its own end.
async fn catch_up(subscription: &mut Subscription) -> SessionView {
    let mut view = SessionView::default();
    while let Some(told) = subscription.events.next().await {
        view.apply(&told);
        if matches!(told.event, SessionEvent::ReplayComplete) {
            break;
        }
    }
    view
}

/// Of what is just over it.
fn line_size() -> String {
    format!("{} MiB", MAX_LINE_BYTES / MIB + 1)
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
async fn a_transcript_longer_than_a_line_opens_whole() {
    let cwd = TempDir::new().unwrap();
    let (host, state) = scripted_host(Vec::new(), HostSettings::default());
    let session = store(&state, cwd.path(), long_transcript());
    let pipes = Pipes::new(host.clone(), cwd.path(), NO_LATENCY);
    guarded(async {
        let remote = remote_host(&pipes, FEED_CAPACITY).await;
        resume(&remote, session.clone()).await;

        let far = Watch::attach(&remote, &session, subscriber()).await;

        let near = Watch::attach(&*host, &session, subscriber()).await;
        assert_eq!(near.view.root.transcript.len(), MESSAGES);
        assert_same(&far.view.root, &near.view.root);
    })
    .await;
}

/// Sends `text` from a client in the host's process while another watches from afar.
/// Returns what each of them has once the run is over.
async fn prompted(messages: Vec<Message>, text: String) -> (ThreadView, ThreadView) {
    let cwd = TempDir::new().unwrap();
    let (host, state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
    let session = store(&state, cwd.path(), messages);
    let pipes = Pipes::new(host.clone(), cwd.path(), NO_LATENCY);
    guarded(async {
        let remote = remote_host(&pipes, FEED_CAPACITY).await;
        resume(&remote, session.clone()).await;
        let mut far = remote
            .subscribe(subscribe_request(&session))
            .await
            .expect(SUBSCRIBE_FAILED);
        catch_up(&mut far).await;
        let mut near = Watch::attach(&*host, &session, subscriber()).await;
        let joined = near.replayed_at();

        let input = PromptInput {
            text,
            images: Vec::new(),
        };
        host.send(&near.id, key(FIRST), Command::Prompt { input })
            .await
            .expect(SEND_FAILED);
        near.run_ended().await;

        let mut last = Seq(0);
        while let Some(told) = far.events.next().await {
            last = told.seq;
            assert!(
                !matches!(told.event, SessionEvent::RunEnded { .. }),
                "{NOT_ENDED}"
            );
        }
        let request = SubscribeRequest {
            resume: Some(ResumePoint {
                epoch: far.epoch.clone(),
                seq: last.max(joined),
            }),
            rebind: Some(far.id.clone()),
            ..subscribe_request(&session)
        };
        let mut far = remote.subscribe(request).await.expect(SUBSCRIBE_FAILED);
        let mut view = catch_up(&mut far).await;

        let draft = Command::SetDraft {
            text: REPLY.into(),
            writers: None,
        };
        remote
            .send(&far.id, key(SECOND), draft)
            .await
            .expect(SEND_FAILED);
        while view.draft != REPLY {
            view.apply(&far.events.next().await.expect(ENDED_AGAIN));
        }
        (view.root, near.view.root)
    })
    .await
}

/// The first run of a stored session starts a frame, which rewrites the transcript as
/// the thinking in it loses its signature.
#[tokio::test(start_paused = true)]
async fn a_rewrite_longer_than_a_line_comes_back_in_pieces() {
    let (far, near) = prompted(long_transcript(), REPLY.into()).await;

    assert!(near.transcript.len() > MESSAGES);
    assert_same(&far, &near);
}

#[tokio::test(start_paused = true)]
async fn a_message_longer_than_a_line_is_named_and_the_rest_is_whole() {
    let said = |text: &str| Message::user(text.into());
    let huge = LETTER.repeat(MAX_LINE_BYTES + 1);

    let (far, mut near) = prompted(vec![said(REPLY)], huge.clone()).await;

    let text = |told: &CommittedMessage| told.message.user_text().unwrap_or_default().to_owned();
    let at = near.transcript.iter().position(|told| text(told) == huge);
    let at = at.expect(NOT_WHOLE);
    let stand_in = far.transcript[at].clone();
    assert!(text(&stand_in).contains(&line_size()), "{NOT_NAMED}");
    assert_eq!(stand_in.id, near.transcript[at].id);
    near.transcript[at] = stand_in;
    assert_same(&far, &near);
}

fn long_call() -> SessionEvent {
    let output = ToolOutput {
        text: LETTER.repeat(MAX_LINE_BYTES),
        content: None,
        instructions: Vec::new(),
        images: Vec::new(),
    };
    SessionEvent::ToolCall {
        call: ToolCall {
            id: ToolCallId(GUARDED_CALL.into()),
            tool: LETTER.into(),
            status: ToolStatus::Done,
            summary: None,
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: false,
            parts: Vec::new(),
            output: Some(Arc::new(output)),
            header: None,
            duration_ms: None,
            moved_at: None,
            ended_at: None,
        },
    }
}

/// Together they are too long, and each went to the host in a line of its own.
fn long_queue() -> SessionEvent {
    let queued = |id: &str| QueueItem {
        id: QueueItemId(id.into()),
        by: None,
        work: QueuedWork::Prompt {
            input: PromptInput {
                text: LETTER.repeat(MAX_LINE_BYTES / 2),
                images: Vec::new(),
            },
            mode: Mode::Build,
            workflow: false,
            command: None,
        },
        steer: false,
    };
    SessionEvent::Queue {
        items: [FIRST, SECOND].map(queued).into(),
    }
}

/// The names of what is left out, as a client reads them.
fn stands_in(event: &SessionEvent) -> Option<&str> {
    match event {
        SessionEvent::Notice { text } => Some(text),
        SessionEvent::ToolCall { call } if call.id.0 == GUARDED_CALL => {
            call.output.as_ref().map(|output| output.text.as_str())
        }
        _ => None,
    }
}

/// A live one costs the client its stream once. What it comes back to holds the event
/// again, and must not cost it the next one too. A daemon runs the prompts of a queue it
/// read, so these are never told with another text.
#[test_case(long_call() ; "a_call")]
#[test_case(long_queue() ; "a_queue")]
#[tokio::test(start_paused = true)]
async fn an_event_that_fits_no_line_ends_one_stream_only(event: SessionEvent) {
    let cwd = TempDir::new().unwrap();
    let session = SessionId(SESSION.into());
    let info = SessionInfo {
        id: session.clone(),
        cwd: cwd.path().to_path_buf(),
        history_cwd: None,
        host: HostInfo::default(),
    };
    let fake = Arc::new(FakeHost::new(info, Vec::new()));
    let pipes = Pipes::new(fake.clone(), cwd.path(), NO_LATENCY);
    guarded(async {
        let remote = remote_host(&pipes, FEED_CAPACITY).await;
        let request = subscribe_request(&session);
        let mut first = remote
            .subscribe(request.clone())
            .await
            .expect(SUBSCRIBE_FAILED);
        catch_up(&mut first).await;

        fake.push(Sequenced {
            event,
            ..drafted(1)
        });
        assert!(first.events.next().await.is_none(), "{NOT_ENDED}");

        let mut second = remote.subscribe(request).await.expect(SUBSCRIBE_FAILED);
        let told = second.events.next().await.expect(ENDED_AGAIN);
        let text = stands_in(&told.event).expect(NOT_NAMED);
        assert!(text.contains(&line_size()), "{NOT_NAMED}: {text}");
        catch_up(&mut second).await;
        fake.push(drafted(2));
        assert_eq!(
            second.events.next().await,
            Some(drafted(2)),
            "{ENDED_AGAIN}"
        );
    })
    .await;
}
