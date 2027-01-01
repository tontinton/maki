//! How a tab gets its session again on the next host: after a `/reload` in this process, and
//! after any other host ended. And how a user has such a host end, for it to read its config
//! anew.

use std::sync::Arc;
use std::time::Duration;

use maki_protocol::{
    ApiError, Ending, ListFilter, LiveState, Mode, OpenSession, RejectCode, SessionApi, SessionId,
    SessionInfo, SessionSummary, StartConfig, TrustGrant,
};
use tokio::time::Instant;

use crate::app::session::policy;
use crate::app::{ALREADY_TRUSTED_MSG, NOTHING_TO_TRUST_MSG, clean, trusted_words};
use crate::{OpenedTab, TabLeft};

const LOST_SETTING: &str = "A tab could not keep a setting:";
/// A host that is gone this soon after it was asked for the session may have died of it.
const SHORT_LIFE: Duration = Duration::from_secs(60);
/// That many in a row did, and the next one would too.
pub(crate) const SHORT_LIVES_MAX: u32 = 5;
const DIES_EACH_TIME: &str = "the host ended each time right after it was asked for the session";
const NOT_RENEWED: &str = "Not reloaded, as the host still works";
const NOT_SAVED: &str = "Not reloaded, or it would be lost, as the disk of the host did not take it \
    yet. The host stays and goes on trying, so type /reload again once the disk works:";
const IN_THE_BACKGROUND: &str = "in the background, see /tasks, or in a terminal";
const UNTITLED: &str = "a new session";

/// How long the hosts lasted that a tab had one after the other.
#[derive(Clone, Copy, Default)]
pub(crate) struct Lives {
    /// When this one was asked for the session. `None` if it may end as it likes, like the
    /// first one, or one that the user has end.
    since: Option<Instant>,
    /// How many in a row were short.
    short: u32,
}

impl Lives {
    pub(crate) fn begin(&mut self) {
        self.since = Some(Instant::now());
    }

    /// The host is gone. Fails if no other one is worth a try.
    pub(crate) fn end(&mut self) -> Result<(), ApiError> {
        let since = self.since.take();
        let is_short = since.is_some_and(|since| since.elapsed() < SHORT_LIFE);
        self.short = if is_short { self.short + 1 } else { 0 };
        match self.short < SHORT_LIVES_MAX {
            true => Ok(()),
            false => Err(ApiError::Internal {
                message: DIES_EACH_TIME.into(),
            }),
        }
    }
}

/// `/reload` on another host, or `/trust` if that `trusts` the folder of a session. Each client
/// of the host has its sessions opened again on the next one. Returns what the user has to hear.
pub(crate) async fn renew(
    host: Arc<dyn SessionApi>,
    trusts: Option<SessionId>,
) -> Result<Option<String>, ApiError> {
    let mut said = None;
    if let Some(session) = trusts {
        said = Some(match host.trust(session).await? {
            TrustGrant::Granted { files } => trusted_words(&files),
            TrustGrant::AlreadyTrusted => return Ok(Some(ALREADY_TRUSTED_MSG.into())),
            TrustGrant::NothingToTrust => return Ok(Some(NOTHING_TO_TRUST_MSG.into())),
        });
    }
    let stays = match host.end_if_idle().await? {
        Ending::Ends => return Ok(said),
        Ending::Unsaved(titles) => clean(&format!("{NOT_SAVED} {}", titles.join(", "))),
        Ending::Works => {
            let live = ListFilter {
                live_only: true,
                ..ListFilter::default()
            };
            at_work(&host.list(live).await?)
        }
    };
    Ok(Some(match said {
        Some(said) => format!("{said}. {stays}"),
        None => stays,
    }))
}

/// A list says nothing of background tasks.
fn at_work(live: &[SessionSummary]) -> String {
    let works = |session: &&SessionSummary| {
        let state = session.state.as_ref();
        state.is_some_and(|state| *state != LiveState::Idle)
    };
    let titles = live.iter().filter(works);
    let titles = titles.map(|session| session.title.as_deref().unwrap_or(UNTITLED));
    let titles: Vec<&str> = titles.collect();
    match titles.is_empty() {
        true => format!("{NOT_RENEWED} {IN_THE_BACKGROUND}"),
        false => clean(&format!("{NOT_RENEWED} on: {}", titles.join(", "))),
    }
}

/// A tab on its session again, and what the user has to hear of a setting that is gone.
pub type Reopened = (OpenedTab, Option<String>);

impl TabLeft {
    fn session(&self) -> SessionId {
        SessionId(self.id.to_string())
    }

    /// Asks for its session as the file has it, with the settings in there, in the folder of the
    /// tab. None of its settings goes along, least of all a yolo, as the rules that were there
    /// with it may be gone.
    pub fn resume(&self) -> OpenSession {
        OpenSession::Resume {
            id: self.session(),
            cwd: Some(self.cwd.clone()),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        }
    }

    fn on(&self, session: SessionInfo) -> OpenedTab {
        OpenedTab {
            input: self.input.clone(),
            ..session.into()
        }
    }

    /// Goes on with what `host` said to [`Self::resume`]. A session that never had a message
    /// has no file, and starts anew under its id.
    pub async fn reopened(
        &self,
        host: &dyn SessionApi,
        resumed: Result<SessionInfo, ApiError>,
    ) -> Result<Reopened, ApiError> {
        match resumed {
            Ok(session) => Ok((self.on(session), None)),
            Err(ApiError::NotFound { .. }) if !self.has_messages => {
                self.anew(host, Some(self.session())).await
            }
            Err(error) => Err(error),
        }
    }

    /// A session with nothing in it but what the tab had, less what the host does not take any
    /// more, like the model of a package that is gone.
    pub async fn anew(
        &self,
        host: &dyn SessionApi,
        id: Option<SessionId>,
    ) -> Result<Reopened, ApiError> {
        let mut config = self.config.clone();
        if let Some(Mode::Plan { path }) = &mut config.mode {
            // Most blank tabs have only the name of a file yet, and the next name does as well.
            // So it does for a file of another machine.
            path.take_if(|path| !path.exists());
        }
        let mut notice = None;
        loop {
            let request = OpenSession::New {
                id: id.clone(),
                cwd: self.cwd.clone(),
                policy: policy(),
                config: config.clone(),
                mcp_servers: Vec::new(),
            };
            let error = match host.open(request).await {
                Ok(session) => {
                    let draft = Some(self.draft.clone());
                    let tab = OpenedTab {
                        draft,
                        ..self.on(session)
                    };
                    return Ok((tab, notice));
                }
                Err(error) => error,
            };
            let mut fewer = config.clone();
            let why = match &error {
                ApiError::Rejected {
                    code: RejectCode::UnknownModel,
                    message,
                } => {
                    fewer.model = None;
                    message
                }
                ApiError::Rejected {
                    code: RejectCode::InvalidValue,
                    message,
                } => {
                    fewer = StartConfig::default();
                    message
                }
                _ => return Err(error),
            };
            if fewer == config {
                return Err(error);
            }
            config = fewer;
            notice = Some(clean(&format!("{LOST_SETTING} {why}")));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use maki_protocol::{
        Command, CommandAck, CommandKey, Draft, HostInfo, SameProcess, SessionTotals,
        SubscribeRequest, Subscription, SubscriptionId,
    };
    use maki_storage::id::MakiId;
    use test_case::test_case;
    use tokio::time::{sleep, timeout};

    use crate::app::tests::test_app;
    use crate::event_loop::open_again;

    use super::*;

    const A_DAY: Duration = Duration::from_secs(24 * 60 * 60);
    const TITLE: &str = "fix the build";
    const FILE: &str = ".maki/init.lua";
    const GONE: &str = "the process died";

    /// A host that is gone some time after each request to open a session.
    #[derive(Default)]
    struct Stub {
        lasts: Duration,
        asked: AtomicU32,
        /// `None` for one that ends.
        stays: Option<Ending>,
        live: Vec<SessionSummary>,
        ended: AtomicU32,
    }

    #[async_trait]
    impl SessionApi for Stub {
        async fn open(&self, _req: OpenSession) -> Result<SessionInfo, ApiError> {
            self.asked.fetch_add(1, Ordering::Relaxed);
            sleep(self.lasts).await;
            Err(ApiError::Transport {
                message: GONE.into(),
            })
        }

        async fn list(&self, _filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
            Ok(self.live.clone())
        }

        async fn trust(&self, _id: SessionId) -> Result<TrustGrant, ApiError> {
            let files = vec![FILE.to_owned()];
            Ok(TrustGrant::Granted { files })
        }

        async fn end_if_idle(&self) -> Result<Ending, ApiError> {
            self.ended.fetch_add(1, Ordering::Relaxed);
            Ok(self.stays.clone().unwrap_or(Ending::Ends))
        }

        async fn send(
            &self,
            _sub: &SubscriptionId,
            _key: CommandKey,
            _cmd: Command,
        ) -> Result<CommandAck, ApiError> {
            unreachable!()
        }

        async fn subscribe(&self, _req: SubscribeRequest) -> Result<Subscription, ApiError> {
            unreachable!()
        }

        async fn detach(&self, _sub: &SubscriptionId) -> Result<(), ApiError> {
            unreachable!()
        }

        async fn close(&self, _id: SessionId) -> Result<SessionTotals, ApiError> {
            unreachable!()
        }

        async fn delete(&self, _id: SessionId) -> Result<(), ApiError> {
            unreachable!()
        }

        fn info(&self) -> HostInfo {
            HostInfo::default()
        }
    }

    /// One that lasts may have died of anything else, and the next one is worth a try.
    #[test_case(Duration::from_secs(1), Some(SHORT_LIVES_MAX) ; "of_the_session")]
    #[test_case(SHORT_LIFE, None ; "of_something_else")]
    #[tokio::test(start_paused = true)]
    async fn a_host_that_dies_at_each_open_is_given_up(lasts: Duration, asked: Option<u32>) {
        let host = Arc::new(Stub {
            lasts,
            ..Stub::default()
        });
        let left = TabLeft {
            id: MakiId::generate(),
            cwd: FILE.into(),
            config: StartConfig::default(),
            draft: Draft::default(),
            input: None,
            has_messages: true,
            is_worth_a_return: true,
        };

        let opening = open_again(
            Arc::clone(&host) as _,
            Arc::new(SameProcess),
            left,
            Lives::default(),
        );
        let opened = timeout(A_DAY, opening).await;

        let is_given_up = matches!(opened, Ok(Err(ApiError::Internal { .. })));
        assert_eq!(is_given_up, asked.is_some());
        let times = host.asked.load(Ordering::Relaxed);
        assert_eq!(asked.unwrap_or(times), times);
    }

    fn unsaved() -> Ending {
        Ending::Unsaved(vec![TITLE.into()])
    }

    fn live(state: LiveState) -> Vec<SessionSummary> {
        vec![SessionSummary {
            id: SessionId(TITLE.into()),
            cwd: FILE.into(),
            title: Some(TITLE.into()),
            updated_at: None,
            state: Some(state),
            needs_input: false,
        }]
    }

    /// Others may work there, so he hears on what.
    #[test_case(None, LiveState::Idle, None ; "nothing_works")]
    #[test_case(Some(Ending::Works), LiveState::Running, Some(TITLE) ; "a_run")]
    #[test_case(Some(Ending::Works), LiveState::RequiresAction, Some(TITLE) ; "a_question")]
    #[test_case(Some(Ending::Works), LiveState::Idle, Some(IN_THE_BACKGROUND) ; "a_background_task")]
    #[test_case(Some(unsaved()), LiveState::Idle, Some(TITLE) ; "a_disk_that_took_no_session")]
    #[tokio::test]
    async fn a_reload_there_says_what_holds_it_up(
        stays: Option<Ending>,
        state: LiveState,
        names: Option<&str>,
    ) {
        let host = Arc::new(Stub {
            stays,
            live: live(state),
            ..Stub::default()
        });

        let said = renew(host, None).await.unwrap();

        assert_eq!(said.is_some(), names.is_some(), "{said:?}");
        let said = said.unwrap_or_default();
        assert!(said.contains(names.unwrap_or_default()), "{said}");
    }

    #[tokio::test]
    async fn a_trust_there_says_what_it_covers_and_reloads() {
        let host = Arc::new(Stub::default());

        let said = renew(Arc::clone(&host) as _, Some(SessionId(TITLE.into()))).await;

        assert_eq!(said, Ok(Some(trusted_words(&[FILE.to_owned()]))));
        assert_eq!(host.ended.load(Ordering::Relaxed), 1);
    }

    /// Its rules went with the host, and one of them may have been a deny. The file says what
    /// of its settings comes back.
    #[test]
    fn a_stored_session_is_asked_for_without_the_yolo_of_its_tab() {
        let left = TabLeft {
            config: StartConfig {
                yolo: Some(true),
                ..StartConfig::default()
            },
            ..test_app().tab_left()
        };
        let OpenSession::Resume { id, config, .. } = left.resume() else {
            panic!("a tab goes on with its session");
        };
        assert_eq!(id.0, left.id.to_string());
        assert_eq!(config, StartConfig::default());
    }
}
