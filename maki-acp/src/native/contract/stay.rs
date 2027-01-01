//! A client that goes on without its host: [`RemoteHost::connect_to_stay`]
//! dials for as long as the client is there, and says how the link is.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::future::join;
use maki_protocol::{ApiError, LinkState, SessionApi, SessionEvent, SessionView, Subscription};
use maki_server::HostSettings;
use maki_server::testing::{Turn, Watch, scripted_host};
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::watch;
use tokio::time::{Instant, sleep};

use super::{
    CONNECT_FAILED, FIRST, OPEN_FAILED, REPLY, RESUME_DIVERGED, SECOND, SEND_FAILED,
    SUBSCRIBE_FAILED, V1_OFFERED, acp, expect, greet, guarded, key, new_session, prompt, refuse,
    scripted, subscribe_request, subscriber,
};
use crate::front::INITIALIZE;
use crate::remote_host::{Dialer, FAILED_FOR, FAILED_MAX, PEER, RemoteHost, Unreached, no_host};
use crate::testing::{NO_LATENCY, Pipes};

const HOUR: Duration = Duration::from_secs(60 * 60);
/// The longest wait between two dials.
const CAP: Duration = Duration::from_secs(5);
/// Shorter than any wait between two dials.
const TICK: Duration = Duration::from_millis(1);
/// How far the waits before [`CAP`] is reached move the count of dials.
const RAMP: usize = 10;
const NOT_UP: &str = "a fresh connection is not shown as up";
const NOT_DOWN: &str = "the link is not down since the cut";
const STREAM_KEPT: &str = "the stream did not end with its link";
const NO_END: &str = "the link never came to the state waited for";
const NOT_GONE: &str = "a host that refuses the client was not given up on";
const BUSY: &str = "the host was dialed without a pause";
const GAVE_UP: &str = "the host was no longer dialed";
const BROKEN: &str = "its config does not load";
const OUTLIVED: &str = "a handshake outlived the client that made it";

async fn stay(dialer: Arc<dyn Dialer>) -> RemoteHost {
    RemoteHost::connect_to_stay(dialer)
        .await
        .expect(CONNECT_FAILED)
}

async fn until(
    link: &mut watch::Receiver<LinkState>,
    is: impl Fn(&LinkState) -> bool,
) -> LinkState {
    link.wait_for(|state| is(state))
        .await
        .expect(NO_END)
        .clone()
}

fn is_gone(state: &LinkState) -> bool {
    matches!(state, LinkState::Gone(_))
}

/// Whoever reads one subscribes again, however short the outage is.
#[test_case(false ; "for_a_moment")]
#[test_case(true ; "for_long")]
#[tokio::test(start_paused = true)]
async fn a_lost_link_ends_every_stream_at_once(is_away: bool) {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = stay(pipes.clone()).await;
    let opened = remote.open(new_session(cwd.path())).await;
    let session = opened.expect(OPEN_FAILED).id;
    let mut streams = Vec::new();
    for _ in 0..2 {
        let subscribed = remote.subscribe(subscribe_request(&session)).await;
        streams.push(subscribed.expect(SUBSCRIBE_FAILED).events);
    }

    let cut = Instant::now();
    match is_away {
        true => pipes.unplug(io::ErrorKind::ConnectionRefused),
        false => pipes.cut(),
    }
    for stream in streams {
        guarded(stream.for_each(|_| async {})).await;
    }
    assert_eq!(cut.elapsed(), Duration::ZERO, "{STREAM_KEPT}");
}

/// Past the grace the host let the subscription go. The client is told since
/// when it is offline, subscribes while it still is, and folds to what a client
/// that never left sees.
#[tokio::test(start_paused = true)]
async fn a_client_that_stays_comes_back_after_the_grace() {
    let cwd = TempDir::new().unwrap();
    let script = vec![Turn::Text(REPLY), Turn::Text(REPLY)];
    let (host, _state) = scripted_host(script, HostSettings::default());
    let pipes = Pipes::new(host.clone(), NO_LATENCY);
    let remote = stay(pipes.clone()).await;
    let mut link = remote.link();
    assert_eq!(*link.borrow_and_update(), LinkState::Up, "{NOT_UP}");
    let session = remote
        .open(new_session(cwd.path()))
        .await
        .expect(OPEN_FAILED)
        .id;
    let _watched = remote
        .subscribe(subscribe_request(&session))
        .await
        .expect(SUBSCRIBE_FAILED);

    let cut = Instant::now();
    pipes.unplug(io::ErrorKind::ConnectionRefused);
    let mut local = Watch::attach(&*host, &session, subscriber()).await;
    host.send(&local.id, key(FIRST), prompt())
        .await
        .expect(SEND_FAILED);
    local.run_ended().await;
    sleep(HOUR).await;
    let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
    assert_eq!(
        *link.borrow_and_update(),
        LinkState::Down {
            since: cut,
            why: Some(format!("{PEER}: {refused}")),
        },
        "{NOT_DOWN}"
    );

    let plug_in = async {
        sleep(CAP).await;
        pipes.plug_in();
    };
    let back = remote.subscribe(subscribe_request(&session));
    let (back, ()) = guarded(join(back, plug_in)).await;
    let Subscription { id, mut events, .. } = back.expect(SUBSCRIBE_FAILED);
    assert_eq!(*link.borrow_and_update(), LinkState::Up, "{NOT_UP}");
    remote
        .send(&id, key(SECOND), prompt())
        .await
        .expect(SEND_FAILED);
    local.run_ended().await;

    let stayed = Watch::attach(&*host, &session, subscriber()).await;
    let mut view = SessionView::default();
    let mut is_live = false;
    while let Some(event) = events.next().await {
        view.apply(&event);
        is_live |= matches!(event.event, SessionEvent::ReplayComplete);
        if is_live && event.seq >= stayed.replayed_at() {
            break;
        }
    }
    assert_eq!(view, stayed.view, "{RESUME_DIVERGED}");
}

/// A host upgraded while the client was away is no host any more.
#[tokio::test(start_paused = true)]
async fn a_client_that_stays_gives_up_on_an_incompatible_host() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let (remote, ()) = join(stay(dialer), greet(&mut first)).await;
    let mut link = remote.link();
    drop(first);
    guarded(refuse(&mut second, acp(1))).await;
    let gone = guarded(until(&mut link, is_gone)).await;
    let LinkState::Gone(ApiError::Incompatible { message }) = gone else {
        panic!("{NOT_GONE}: {gone:?}");
    };
    assert!(message.contains(V1_OFFERED), "{message}");
}

#[tokio::test(start_paused = true)]
async fn a_host_that_does_not_let_the_client_in_is_given_up_on() {
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = stay(pipes.clone()).await;
    let mut link = remote.link();

    pipes.unplug(io::ErrorKind::PermissionDenied);

    guarded(until(&mut link, is_gone)).await;
    assert_eq!(pipes.dials(), 2, "{NOT_GONE}");
}

/// One that came up in between starts the count over, and so does no route to it. An update takes a
/// moment, however often it is dialed meanwhile.
#[tokio::test(start_paused = true)]
async fn a_host_that_fails_each_time_is_given_up_on() {
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = stay(pipes.clone()).await;
    let mut link = remote.link();
    let broken = Unreached::Failed(no_host(&BROKEN));
    for _ in 0..2 {
        let dialed = pipes.dials();
        pipes.turn_away(broken.clone());
        sleep(FAILED_FOR - TICK).await;
        assert!(pipes.dials() - dialed >= FAILED_MAX as usize, "{GAVE_UP}");
        pipes.plug_in();
        guarded(until(&mut link, |state| *state == LinkState::Up)).await;
    }
    pipes.unplug(io::ErrorKind::ConnectionRefused);
    sleep(HOUR).await;

    pipes.turn_away(broken);

    let turned_away = Instant::now();
    let gone = guarded(until(&mut link, is_gone)).await;
    assert_eq!(gone, LinkState::Gone(no_host(&BROKEN)));
    assert!(turned_away.elapsed() <= FAILED_FOR + CAP * 2, "{NOT_GONE}");
}

/// Neither a host that is away nor one that takes each dial and hangs up is
/// dialed more often than the longest wait allows.
#[test_case(false ; "away")]
#[test_case(true ; "hangs_up")]
#[tokio::test(start_paused = true)]
async fn a_lost_host_is_dialed_with_pauses(hangs_up: bool) {
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let pipes = Pipes::new(host, NO_LATENCY);
    let remote = stay(pipes.clone()).await;
    let mut link = remote.link();
    let started = Instant::now();

    if !hangs_up {
        pipes.unplug(io::ErrorKind::ConnectionRefused);
        sleep(HOUR).await;
    }
    while started.elapsed() < HOUR {
        until(&mut link, |state| *state == LinkState::Up).await;
        pipes.cut();
        link.changed().await.expect(NO_END);
    }

    let paced = (HOUR.as_secs() / CAP.as_secs()) as usize;
    assert!(pipes.dials() <= paced + RAMP, "{BUSY}: {}", pipes.dials());
    assert!(
        pipes.dials() >= paced - RAMP,
        "{GAVE_UP}: {}",
        pipes.dials()
    );
}

/// Dropped halfway through a handshake, it hangs up on that host too, and
/// whoever still watches the link reads the end.
#[tokio::test(start_paused = true)]
async fn nothing_outlives_a_dropped_client() {
    let (dialer, [mut first, mut second]) = scripted::<2>();
    let left = Arc::downgrade(&dialer);
    let (remote, ()) = join(stay(dialer), greet(&mut first)).await;
    let mut link = remote.link();
    drop(first);
    guarded(expect(&mut second, INITIALIZE)).await;

    drop(remote);

    guarded(async { while second.next().await.is_some() {} }).await;
    assert_eq!(left.strong_count(), 0, "{OUTLIVED}");
    guarded(until(&mut link, is_gone)).await;
}
