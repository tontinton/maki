//! The round trip budgets: what a client a far host away still gets, at no
//! latency and at [`REMOTE_LATENCY`], measured on tokio's paused clock.

use std::iter;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use maki_protocol::{
    CancelTarget, Command, ResumePoint, Seq, Sequenced, SessionApi, SessionEvent, SessionId,
    SubscribeRequest, Subscription, SubscriptionId, ToolCallId, ToolStatus,
};
use maki_server::testing::{
    CHATTY_LINE_GAP, Case, Turn, Watch, body_lines, chatty_call, chatty_line, scripted_host,
};
use maki_server::{HostSettings, every_case};
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::Instant;

use super::{
    CLOSE_FAILED, DRAFT, FEED_CAPACITY, FIRST, OPEN_FAILED, REPLY, SECOND, SEND_FAILED,
    STREAM_ENDED, SUBSCRIBE_FAILED, guarded, key, new_session, prompt, remote_host, run_case,
    subscribe_request, subscriber,
};
use crate::remote_host::RemoteHost;
use crate::testing::{NO_LATENCY, Pipes, REMOTE_LATENCY};

const LIVE_CALL: &str = "toolu_chatty";
const CHATTY_LINES: usize = 100;
/// Half way, so the rest is still to come and some of it on the wire.
const CUT_AT: usize = CHATTY_LINES / 2;
/// Below the lines left after [`CUT_AT`], which a cut at
/// [`REMOTE_LATENCY`] leaves to the rebind's catch-up, so a catch-up that
/// counted against it would cost the stream.
const REBIND_FEED_CAPACITY: usize = (CHATTY_LINES - CUT_AT) / 4;
/// Frames a second, at least, in which a chatty call's output reaches a
/// remote subscriber. A client that waited a round trip per frame would
/// get about three at [`REMOTE_LATENCY`], so only a stream clears it.
const FRAME_RATE_FLOOR: u32 = 25;
const ONE_SECOND: Duration = Duration::from_secs(1);
const DRAFTS: usize = 3;
const ACK_OVERTOOK: &str = "the ack overtook the command's events";
const STALE: &str = "the stream yielded an event at or below its resume point";
const LOST: &str = "the subscriber folded other lines than the call wrote";
const BELOW_FLOOR: &str = "live output reached the subscriber below the frame rate floor";
const STALLED: &str = "live output stalled longer than a frame at the floor rate";
const BURST: &str = "live output reached the subscriber in a burst, not as it was written";
const NOT_EXACT: &str = "the catch-up is not the logged events after the resume point";
const DETACH_FAILED: &str = "the subscription detaches";

every_case! {
    #[tokio::test(start_paused = true)]
    async fn the_api_suite_passes_at_remote_latency(case: Case) {
        run_case(case, REMOTE_LATENCY).await;
    }
}

/// The host puts a command's events on the stream before it acks, and the
/// wire keeps that order however far the host is, so the ack finds them
/// read already (decision 15).
#[test_case(NO_LATENCY ; "no_latency")]
#[test_case(REMOTE_LATENCY ; "remote_latency")]
#[tokio::test(start_paused = true)]
async fn a_commands_events_reach_the_stream_before_its_ack(latency: Duration) {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, latency);
    guarded(async {
        let remote = remote_host(&pipes, FEED_CAPACITY).await;
        let session = remote
            .open(new_session(cwd.path()))
            .await
            .expect(OPEN_FAILED)
            .id;
        let mut watch = Watch::attach(&remote, &session, subscriber()).await;

        for nth in 0..DRAFTS {
            let draft = Command::SetDraft {
                text: format!("{DRAFT} {nth}"),
                writers: None,
            };
            remote
                .send(&watch.id, key(&format!("{FIRST}-{nth}")), draft)
                .await
                .expect(SEND_FAILED);
            let drafted = watch
                .ready()
                .iter()
                .any(|event| matches!(event.event, SessionEvent::Draft { .. }));
            assert!(drafted, "{ACK_OVERTOOK}");
        }

        remote.close(session).await.expect(CLOSE_FAILED);
    })
    .await;
}

/// A stream resumed from any point a client can hold, its catch-up's end or
/// a later event (decision 21), replays exactly the logged events after it
/// and ends that replay at the head of the log.
#[test_case(NO_LATENCY ; "no_latency")]
#[test_case(REMOTE_LATENCY ; "remote_latency")]
#[tokio::test(start_paused = true)]
async fn a_resumed_stream_replays_exactly_what_came_after_its_resume_point(latency: Duration) {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
    let pipes = Pipes::new(host, latency);
    guarded(async {
        let remote = remote_host(&pipes, FEED_CAPACITY).await;
        let session = remote
            .open(new_session(cwd.path()))
            .await
            .expect(OPEN_FAILED)
            .id;
        let mut stayed = Watch::attach(&remote, &session, subscriber()).await;
        remote
            .send(&stayed.id, key(FIRST), prompt())
            .await
            .expect(SEND_FAILED);
        stayed.run_ended().await;
        let probe = Watch::attach(&remote, &session, subscriber()).await;
        let mut head = detach_to_head(&remote, &mut stayed, &probe.id).await;
        let resume_points = stayed.replayed_at().0..=head.0;

        for at in resume_points {
            let request = SubscribeRequest {
                resume: Some(ResumePoint {
                    epoch: stayed.epoch.clone(),
                    seq: Seq(at),
                }),
                ..subscribe_request(&session)
            };
            let Subscription {
                id,
                resumed,
                mut events,
                ..
            } = remote.subscribe(request).await.expect(SUBSCRIBE_FAILED);
            assert!(resumed, "{NOT_EXACT} {at}");
            let mut replayed = Vec::new();
            let complete = loop {
                let event = events.next().await.expect(STREAM_ENDED);
                if matches!(event.event, SessionEvent::ReplayComplete) {
                    break event.seq;
                }
                replayed.push(event.seq);
            };
            let after: Vec<Seq> = (at + 1..=head.0).map(Seq).collect();
            assert_eq!(replayed, after, "{NOT_EXACT} {at}");
            assert_eq!(complete, head, "{NOT_EXACT} {at}");
            head = detach_to_head(&remote, &mut stayed, &id).await;
        }

        remote.close(session).await.expect(CLOSE_FAILED);
    })
    .await;
}

/// A connection cut while a chatty call streams, with frames still on the
/// wire: the client subscribes again from the last event it took, and never reads
/// one at or below it again. What the cut lost comes back from the log, in
/// a catch-up longer than the feed holds.
#[test_case(NO_LATENCY ; "no_latency")]
#[test_case(REMOTE_LATENCY ; "remote_latency")]
#[tokio::test(start_paused = true)]
async fn a_client_that_comes_back_never_reads_past_events_again(latency: Duration) {
    guarded(async {
        let mut chatty = Chatty::start(latency, REBIND_FEED_CAPACITY).await;
        chatty.read_lines(CUT_AT).await;
        chatty.pipes.cut();
        let (remote, session) = (&chatty.remote, &chatty.session);
        chatty.watch.rejoin(remote, session, subscriber()).await;
        chatty.read_lines(CHATTY_LINES).await;

        let mut watermark = chatty.watch.replayed_at();
        for seq in chatty.watch.seen.iter().map(|event| event.seq) {
            assert!(seq > watermark, "{STALE}: {seq:?} after {watermark:?}");
            watermark = seq;
        }
        assert_eq!(
            body_lines(&chatty.watch.view, LIVE_CALL),
            written(),
            "{LOST}"
        );
        chatty.stop().await;
    })
    .await;
}

/// A chatty `bash` reaches a remote subscriber as it writes: at no less
/// than [`FRAME_RATE_FLOOR`] frames a second from the call's start, with
/// no gap longer than a frame at that rate, however far the host is, and
/// with no line lost. A stream that held the output back and sent it in
/// one burst fails the gap and its length.
#[test_case(NO_LATENCY ; "no_latency")]
#[test_case(REMOTE_LATENCY ; "remote_latency")]
#[tokio::test(start_paused = true)]
async fn live_output_streams_above_the_frame_rate_floor(latency: Duration) {
    guarded(async {
        let mut chatty = Chatty::start(latency, FEED_CAPACITY).await;
        chatty.watch.find(call_running).await;
        let started = Instant::now();
        let frames = chatty.read_lines(CHATTY_LINES).await;
        let streamed = frames.last().map_or(Duration::ZERO, |last| *last - started);
        let arrivals: Vec<Instant> = iter::once(started).chain(frames.iter().copied()).collect();
        let longest_gap = arrivals
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .max()
            .unwrap_or_default();
        let count = frames.len() as u32;

        assert!(
            ONE_SECOND * count >= streamed * FRAME_RATE_FLOOR,
            "{BELOW_FLOOR}: {count} frames in {streamed:?}"
        );
        assert!(
            longest_gap <= ONE_SECOND / FRAME_RATE_FLOOR,
            "{STALLED}: {longest_gap:?}"
        );
        assert!(
            streamed >= CHATTY_LINE_GAP * (CHATTY_LINES as u32 - 1),
            "{BURST}: {streamed:?}"
        );
        assert_eq!(
            body_lines(&chatty.watch.view, LIVE_CALL),
            written(),
            "{LOST}"
        );
        chatty.stop().await;
    })
    .await;
}

/// A remote client `latency` away, subscribed to a session whose run makes
/// a chatty call.
struct Chatty {
    pipes: Arc<Pipes>,
    remote: RemoteHost,
    session: SessionId,
    watch: Watch,
    _dirs: [TempDir; 2],
}

impl Chatty {
    /// `feed_capacity` is the remote client's.
    async fn start(latency: Duration, feed_capacity: usize) -> Self {
        let cwd = TempDir::new().unwrap();
        let script = vec![chatty_call(LIVE_CALL, CHATTY_LINES), Turn::Text(REPLY)];
        let (host, state) = scripted_host(script, HostSettings::default());
        let pipes = Pipes::new(host, latency);
        let remote = remote_host(&pipes, feed_capacity).await;
        let session = remote
            .open(new_session(cwd.path()))
            .await
            .expect(OPEN_FAILED)
            .id;
        let watch = Watch::attach(&remote, &session, subscriber()).await;
        remote
            .send(&watch.id, key(FIRST), prompt())
            .await
            .expect(SEND_FAILED);
        Self {
            pipes,
            remote,
            session,
            watch,
            _dirs: [cwd, state],
        }
    }

    /// Reads until the call's body holds `lines` lines, and gives the time
    /// each frame that brought them arrived.
    async fn read_lines(&mut self, lines: usize) -> Vec<Instant> {
        let mut frames = Vec::new();
        while body_lines(&self.watch.view, LIVE_CALL).len() < lines {
            self.watch.find(live_frame).await;
            frames.push(Instant::now());
        }
        frames
    }

    /// The call works until it is stopped, and its run ends only then.
    async fn stop(mut self) {
        let stop = Command::Cancel {
            target: CancelTarget::Tool {
                call: ToolCallId(LIVE_CALL.into()),
            },
        };
        self.remote
            .send(&self.watch.id, key(SECOND), stop)
            .await
            .expect(SEND_FAILED);
        self.watch.run_ended().await;
        self.remote.close(self.session).await.expect(CLOSE_FAILED);
    }
}

fn written() -> Vec<String> {
    (0..CHATTY_LINES).map(chatty_line).collect()
}

fn live_frame(event: &Sequenced) -> Option<()> {
    let SessionEvent::ToolBody { call, .. } = &event.event else {
        return None;
    };
    (event.origin.is_none() && call.0 == LIVE_CALL).then_some(())
}

fn call_running(event: &Sequenced) -> Option<()> {
    let SessionEvent::ToolCall { call } = &event.event else {
        return None;
    };
    (event.origin.is_none() && call.id.0 == LIVE_CALL && call.status == ToolStatus::Running)
        .then_some(())
}

/// Each subscribe and detach logs a `Clients`, so the head of an idle
/// session's log moves with them. A client that stayed knows it once it
/// read the `Clients` of the detach.
async fn detach_to_head(
    api: &dyn SessionApi,
    stayed: &mut Watch,
    subscription: &SubscriptionId,
) -> Seq {
    api.detach(subscription).await.expect(DETACH_FAILED);
    stayed.find(|event| left(event, subscription)).await
}

/// The `seq` of the `Clients` that `subscription` left by its detach.
fn left(event: &Sequenced, subscription: &SubscriptionId) -> Option<Seq> {
    let SessionEvent::Clients { clients } = &event.event else {
        return None;
    };
    let gone = !clients
        .iter()
        .any(|client| client.subscription == *subscription);
    (event.by.as_ref() == Some(subscription) && gone).then_some(event.seq)
}
