//! The tab's host until the TUI moves onto maki-server's `LocalHost`. It
//! starts the tab's queue one run at a time on the tab's [`AttachedRuntime`],
//! while the run in flight steers on what queues up meanwhile straight off
//! the queue, and it passes the tab's [`TabStream`] on to the tab.

use std::sync::Arc;

use maki_agent::mcp::config::McpServerStatus;
use maki_agent::mcp::oauth::{self, Interaction};
use maki_agent::{AgentEvent, CancelToken, Envelope, McpCommand, McpHandle, SharedMessages};
use maki_server::AttachedRuntime;
use maki_server::persist::HostFacts;
use maki_storage::StateDir;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{info, warn};

use super::shared_queue::QueueReceiver;

/// What every runtime of the tab says, kept by the tab rather than by any
/// runtime: a call moved to the background and a subagent a plugin adopted
/// outlive the runtime that started them, so they keep reporting here after
/// a respawn. One host reads it at a time.
#[derive(Clone)]
pub(super) struct TabStream {
    tx: UnboundedSender<Envelope>,
    rx: Arc<Mutex<UnboundedReceiver<Envelope>>>,
}

impl Default for TabStream {
    fn default() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
        }
    }
}

impl TabStream {
    /// Where a runtime of the tab speaks.
    pub(super) fn sender(&self) -> UnboundedSender<Envelope> {
        self.tx.clone()
    }
}

pub(super) struct TabHost {
    queue: QueueReceiver,
    queue_changed: Receiver<()>,
    stream: Arc<Mutex<UnboundedReceiver<Envelope>>>,
    agent_tx: UnboundedSender<Envelope>,
    teardown: CancelToken,
    /// The last run that ended, until the tab hears the queue drained or the
    /// next run starts.
    ended: Option<u64>,
    /// What this host knows about the session better than the tab, kept
    /// current from everything it relays.
    facts: Arc<HostFacts>,
    /// The runtime's transcript, as the host finishes the session with it.
    history: SharedMessages,
}

impl TabHost {
    pub(super) fn new(
        queue: QueueReceiver,
        queue_changed: Receiver<()>,
        stream: &TabStream,
        agent_tx: UnboundedSender<Envelope>,
        teardown: CancelToken,
        facts: Arc<HostFacts>,
        history: SharedMessages,
    ) -> Self {
        Self {
            queue,
            queue_changed,
            stream: Arc::clone(&stream.rx),
            agent_tx,
            teardown,
            ended: None,
            facts,
            history,
        }
    }

    /// Serves until teardown, which stops the runtime too. After a respawn
    /// the old host holds the stream until its own teardown, so this one
    /// waits for it. What the old runtime still says then reaches the tab
    /// through this host, and the tab drops it by run id.
    ///
    /// Once the runtime stopped, the host finishes the session: what the
    /// runtime said as it stopped is measured, and the tab's last
    /// checkpoint, which came before, is written again with the transcript
    /// the runtime left, a cancelled run's cut-off note in it.
    pub(super) async fn serve(mut self, runtime: AttachedRuntime) {
        let teardown = self.teardown.clone();
        let mut events = tokio::select! {
            biased;
            () = teardown.cancelled() => None,
            events = Arc::clone(&self.stream).lock_owned() => Some(events),
        };
        if let Some(events) = &mut events {
            self.dispatch(&runtime);
            loop {
                tokio::select! {
                    biased;
                    () = teardown.cancelled() => break,
                    () = runtime.ended() => break,
                    envelope = events.recv() => match envelope {
                        Some(envelope) => self.relay(envelope, &runtime),
                        None => break,
                    },
                    changed = self.queue_changed.recv() => match changed {
                        Some(()) => self.dispatch(&runtime),
                        None => break,
                    },
                }
            }
        }
        runtime.shut_down().await;
        if let Some(events) = &mut events {
            while let Ok(envelope) = events.try_recv() {
                self.facts.observe(&envelope);
                let _ = self.agent_tx.send(envelope);
            }
        }
        self.facts.settle(&self.history.load_full()).await;
    }

    /// Only the ending of the run in flight frees the runtime: a stray one,
    /// like a run an older runtime of the tab was on, ends nothing.
    fn relay(&mut self, envelope: Envelope, runtime: &AttachedRuntime) {
        let run_id = envelope.run_id;
        let ends_run = envelope.subagent.is_none()
            && matches!(
                envelope.event,
                AgentEvent::Done { .. } | AgentEvent::Error { .. }
            );
        // Before the tab hears it, so no checkpoint the event prompts reads
        // a measure older than the transcript it adopts.
        self.facts.observe(&envelope);
        let _ = self.agent_tx.send(envelope);
        if ends_run && self.queue.end_run(run_id) {
            self.ended = Some(run_id);
            self.dispatch(runtime);
        }
    }

    /// An idle runtime gets the next run. With none left, the tab hears the
    /// queue drained, once per run that ended.
    fn dispatch(&mut self, runtime: &AttachedRuntime) {
        if let Some((run_id, input)) = self.queue.take_run() {
            self.ended = None;
            // Fails only once the runtime ended, which ends the host next.
            let _ = runtime.send_as(run_id, input);
            return;
        }
        let agent_tx = &self.agent_tx;
        if let Some(run_id) = self.ended
            && self.queue.publish_if_empty(|| {
                let _ = agent_tx.send(Envelope {
                    event: AgentEvent::QueueDrained,
                    subagent: None,
                    run_id,
                });
            })
        {
            self.ended = None;
        }
    }
}

/// Logs in to the servers that need it once MCP is up, in the background.
pub(super) async fn authenticate_mcp(mcp: McpHandle, teardown: CancelToken) {
    if teardown.race(mcp.ready()).await.is_ok() {
        spawn_oauth_for_needs_auth(&mcp);
    }
}

fn spawn_oauth_for_needs_auth(handle: &McpHandle) {
    let snapshot = handle.reader().load().clone();
    for info in snapshot.infos.iter() {
        let McpServerStatus::NeedsAuth { ref url } = info.status else {
            continue;
        };
        let Some(ref server_url) = info.url else {
            continue;
        };
        let handle = handle.clone();
        let server_name = info.name.clone();
        let server_url = server_url.clone();
        let www_auth = url.clone();
        let oauth_config = info.oauth.clone();
        let ca_file = info.ca_file.clone();
        tokio::spawn(async move {
            let storage = match StateDir::resolve() {
                Ok(s) => s,
                Err(e) => {
                    warn!(server = %server_name, error = %e, "cannot resolve storage for OAuth");
                    return;
                }
            };
            if let Err(e) = oauth::authenticate(
                &server_name,
                &server_url,
                www_auth.as_deref(),
                &storage,
                Interaction::Background,
                oauth_config,
                ca_file.as_deref(),
            )
            .await
            {
                warn!(server = %server_name, error = %e, "background OAuth failed");
                return;
            }
            handle.send(McpCommand::Reconnect {
                server: server_name.clone(),
            });
            info!(server = %server_name, "MCP server authenticated via OAuth");
        });
    }
}
