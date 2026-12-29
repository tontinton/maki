//! How a process that exits leaves its host: nothing of a session may be
//! only in memory by then.

use std::time::Duration;

use futures::future::join_all;
use maki_agent::SessionEndReason;
use maki_protocol::EndReason;
use tokio::time::timeout;
use tracing::warn;

use super::{LocalHost, Request, WRITER_DRAIN, request};

/// Room for a run to stop and then for the last write. `maki serve stop` and the relay
/// of maki-acp kill a process 40 seconds after they asked it to end, so this has to stay
/// below that.
const SHUTDOWN_LIMIT: Duration = WRITER_DRAIN.saturating_add(Duration::from_secs(5));

impl LocalHost {
    /// Ends every session and waits until each is on disk and its plugins
    /// heard `SessionEnd`. Dropping the host ends them too, but nobody can
    /// wait for that. `false` if one still hangs after [`SHUTDOWN_LIMIT`].
    pub async fn shutdown(&self) -> bool {
        let sessions: Vec<_> = {
            let sessions = self.registry.sessions();
            let live = sessions.iter();
            live.map(|(id, hosted)| (id.clone(), hosted.requests.clone()))
                .collect()
        };
        let ends = sessions.iter().map(|(id, requests)| {
            request(requests, id, |reply| Request::Close {
                plugins: SessionEndReason::Shutdown,
                reason: EndReason::Shutdown,
                reply,
            })
        });
        let all_ended = timeout(SHUTDOWN_LIMIT, join_all(ends)).await.is_ok();
        if !all_ended {
            let hanging = self.registry.live();
            warn!(?hanging, limit = ?SHUTDOWN_LIMIT, "sessions outlived the shutdown");
        }
        all_ended
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use maki_agent::session::StoredSession;
    use maki_agent::tools::ToolRegistry;
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{
        AskKinds, Attendance, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey,
        ExcludedTools, OpenSession, Policy, PromptInput, QuestionMode, SessionApi, SessionEvent,
        StartConfig, Subscriber,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use tokio::time::Instant;

    use super::*;
    use crate::host::{HostParams, HostSettings};
    use crate::lua::LuaHost;
    use crate::testing::sessions::{hosts_fall_behind, hosts_go_on};
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch, local_host};

    const PLUGIN: &str = "shutdown-tests";
    const CLIENT: &str = "shutdown-tests";
    const KEY: &str = "k-1";
    const PROMPT: &str = "go";
    const PARTIAL: &str = "half a reply";
    const HEARD_FILE: &str = "heard";
    const SHUTDOWN_REASON: &str = "shutdown";
    const HANG_GUARD: Duration = Duration::from_secs(60 * 60);
    const HELD_UP: &str = "a session that hangs held up the exit";
    const NOT_SAVED: &str = "a session is not on disk after the shutdown";
    const NOT_ENDED: &str = "a healthy session did not end in time";
    const HANG_UNTOLD: &str = "the shutdown does not say that a session hangs";

    /// A session whose model streamed [`PARTIAL`] and now says nothing.
    async fn streaming(host: &LocalHost, cwd: &Path) -> Watch {
        let open = OpenSession::New {
            id: None,
            cwd: cwd.to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let subscriber = Subscriber {
            attendance: Attendance::Interactive,
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        let mut watch = Watch::attach(host, &session, subscriber).await;
        let input = PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        };
        host.send(&watch.id, CommandKey(KEY.into()), Command::Prompt { input })
            .await
            .unwrap();
        watch
            .find(|event| matches!(event.event, SessionEvent::MessageChunk { .. }).then_some(()))
            .await;
        watch
    }

    fn saved_replies(storage: &StateDir) -> usize {
        let stored = StoredSession::list_all(storage).expect(NOT_SAVED);
        let stored = stored.into_iter();
        stored
            .filter(|summary| {
                let session = StoredSession::load(summary.id, storage).expect(NOT_SAVED);
                let mut texts = session.messages().iter().map(|m| m.first_text_content());
                texts.any(|text| text.is_some_and(|text| text.starts_with(PARTIAL)))
            })
            .count()
    }

    #[tokio::test]
    async fn every_session_is_saved_and_its_plugins_hear_the_end() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let heard = cwd.path().join(HEARD_FILE);
        let source = format!(
            r#"maki.api.create_autocmd("SessionEnd", {{ callback = function(ev)
  maki.fs.append({heard:?}, ev.data.reason .. "\n")
end }})"#
        );
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(Arc::clone(&registry), Interaction::None, true).unwrap();
        plugins.load_source(PLUGIN, &source).unwrap();
        let provider = ScriptedProvider::new(vec![Turn::Stall(PARTIAL), Turn::Stall(PARTIAL)]);
        let stack = ScriptedStack::with_registry(provider, registry);
        let host = LocalHost::new(HostParams {
            lua: Some(LuaHost::shared(plugins.event_handle())),
            ..HostParams::new(Arc::new(stack), storage.clone())
        });
        let _first = streaming(&host, cwd.path()).await;
        let _second = streaming(&host, cwd.path()).await;

        assert!(host.shutdown().await, "{NOT_ENDED}");

        assert_eq!(saved_replies(&storage), 2, "{NOT_SAVED}");
        let heard = fs::read_to_string(heard).unwrap();
        assert_eq!(
            heard.lines().collect::<Vec<_>>(),
            [SHUTDOWN_REASON, SHUTDOWN_REASON]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_hangs_holds_up_neither_the_others_nor_the_exit() {
        let (state, cwd) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(vec![Turn::Stall(PARTIAL), Turn::Stall(PARTIAL)]);
        let host = local_host(provider, storage.clone(), HostSettings::default());
        let _hangs = streaming(&host, cwd.path()).await;
        hosts_fall_behind();
        let _healthy = streaming(&host, cwd.path()).await;
        let started = Instant::now();

        let all_ended = timeout(HANG_GUARD, host.shutdown()).await.expect(HELD_UP);

        assert!(!all_ended, "{HANG_UNTOLD}");
        assert!(started.elapsed() <= SHUTDOWN_LIMIT, "{HELD_UP}");
        assert_eq!(saved_replies(&storage), 1, "{NOT_SAVED}");
        hosts_go_on();
    }
}
