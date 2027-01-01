//! The ways to a session: a new one, a stored one and a copy. All that is refused is refused
//! here, before anything is set up, and [`LocalHost::spawn`] starts what is left.

use std::fmt::Display;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::session::{Resumed, StoredSession};
use maki_config::ModelPolicy;
use maki_protocol::{
    ApiError, McpServerConfig, Mode, OpenSession, Policy, QuestionMode, RejectCode, SessionId,
    SessionInfo, StartConfig,
};
use maki_providers::model::Model;
use maki_storage::id::SessionRef;
use maki_storage::sessions::{SessionClaim, StoredMode, StoredThinking};
use tokio::time::timeout;
use tracing::warn;

use super::driver::Driver;
use super::hosted::Hosted;
use super::paths::{Plans, named_plan};
use super::runnable_mode;
use super::shutdown::SHUTDOWN_LIMIT;
use super::stored;
use super::{LocalHost, blocking, rejected, session_ref, storage_error};
use crate::services::mcp;

const SESSION_EXISTS: &str = "a session already has this id";
const BAD_SESSION_ID: &str = "not a session id";
const BAD_THINKING: &str = "not a thinking setting";
const NOT_ALLOWED: &str = "the model policy does not allow it";

/// What a client asked a session to start with, once nothing of it is refused.
pub(super) struct Start {
    pub(super) model_policy: Arc<ModelPolicy>,
    pub(super) model: Option<Model>,
    pub(super) thinking: Option<StoredThinking>,
    pub(super) mode: Option<Mode>,
    pub(super) fast: Option<bool>,
    pub(super) workflow: Option<bool>,
    pub(super) yolo: Option<bool>,
    pub(super) context_window: Option<u32>,
    pub(super) plans: Arc<Plans>,
    pub(super) policy: Policy,
    pub(super) mcp_servers: Vec<McpServerConfig>,
}

impl LocalHost {
    /// [`SessionApi::open`] for a tab whose session the last host of this process had. Nobody
    /// picked it just now, so `maki -c` goes on with the same one as before.
    pub async fn open_again(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        self.open_as(req, false).await
    }

    pub(super) async fn open_as(
        &self,
        req: OpenSession,
        is_pick: bool,
    ) -> Result<SessionInfo, ApiError> {
        match req {
            OpenSession::New {
                id,
                cwd,
                policy,
                config,
                mcp_servers,
            } => {
                let cwd = self.in_folder(cwd).await?;
                let (resumed, claim) = self.claim_new(id).await?;
                let start = self.admit(config, policy, mcp_servers, None).await?;
                self.spawn(cwd, resumed, claim, false, start).await
            }
            OpenSession::Resume {
                id,
                cwd,
                policy,
                config,
                mcp_servers,
            } => {
                let cwd = match cwd {
                    Some(cwd) => Some(self.in_folder(cwd).await?),
                    None => None,
                };
                // The frame it opened with holds (decision 6).
                if let Some(hosted) = self.live(&id)
                    && self.stays(&id, &hosted).await
                {
                    return Ok(self.session_info(id, &hosted));
                }
                let reference = session_ref(&id)?;
                let stored = reference.id();
                if self.live(&id).is_some() {
                    return Err(ApiError::AlreadyOpen { session: id });
                }
                let unsaved = self.writer.unsaved(stored);
                let is_on_disk = unsaved.is_none();
                let (session, claim) = match unsaved {
                    Some((session, claim)) => (Arc::unwrap_or_clone(session), claim),
                    None => {
                        let storage = self.params.storage.clone();
                        blocking(move || StoredSession::claim_and_load(stored, &storage))
                            .await?
                            .map_err(|e| storage_error(&id, &e))?
                    }
                };
                let cwd = match cwd {
                    Some(cwd) => cwd,
                    None => self.in_folder(PathBuf::from(&session.cwd)).await?,
                };
                let planned = session.meta.plan_path.clone().map(PathBuf::from);
                let start = self.admit(config, policy, mcp_servers, planned).await?;
                // There is somebody to ask, so a person opened it.
                if is_pick && matches!(start.policy.questions, QuestionMode::Ask) {
                    let (claim, cwd) = (claim.clone(), cwd.clone());
                    blocking(move || stored::note_opened(&claim, &cwd)).await?;
                }
                let resumed = Resumed::stored(reference, session);
                self.spawn(cwd, resumed, claim, is_on_disk, start).await
            }
            OpenSession::Fork {
                source,
                id,
                cwd,
                at,
                policy,
                config,
                mcp_servers,
            } => {
                let cwd = match cwd {
                    Some(cwd) => Some(self.in_folder(cwd).await?),
                    None => self.params.settings.folder.clone(),
                };
                // The plan it copies from its source goes where plans are kept, so
                // it knows none elsewhere.
                let mut start = self.admit(config, policy, mcp_servers, None).await?;
                let (cwd, resumed, claim) = self.fork(&source, id, cwd, at).await?;
                // No client knows that copy, so one that asks for plan mode without a
                // file goes on with it.
                let copy = resumed.session.as_ref();
                let is_planning = copy.is_some_and(|copy| copy.meta.mode == Some(StoredMode::Plan));
                if is_planning && start.mode == Some(Mode::Plan { path: None }) {
                    start.mode = None;
                }
                self.spawn(cwd, resumed, claim, true, start).await
            }
        }
    }

    /// Every refusal comes from here, before the factory starts MCP servers,
    /// before a plan file exists and before a fork is written. `planned` is the
    /// plan file the session was stored with.
    async fn admit(
        &self,
        config: StartConfig,
        policy: Policy,
        mcp_servers: Vec<McpServerConfig>,
        planned: Option<PathBuf>,
    ) -> Result<Start, ApiError> {
        mcp::check(&mcp_servers)?;
        let thinking = config.thinking.as_deref().map(parse_thinking).transpose()?;
        let model_policy = self.params.factory.model_policy();
        let model = match &config.model {
            // The user of a TUI waits for his screen.
            Some(spec) if self.params.is_tui => Some(model_now(spec, &model_policy)?),
            Some(spec) => Some(resolve_model(spec, &model_policy).await?),
            None => None,
        };
        let plans = Plans::new(self.params.storage.clone(), planned);
        let path = match config.mode.as_ref().and_then(named_plan) {
            Some(plan) => Some(plans.check(plan).await),
            None => None,
        };
        let mode = config.mode.map(|mode| runnable_mode(mode, path));
        Ok(Start {
            model_policy,
            model,
            thinking,
            mode: mode.transpose()?,
            fast: config.fast,
            workflow: config.workflow,
            yolo: config.yolo,
            context_window: config.context_window,
            plans,
            policy,
            mcp_servers,
        })
    }

    /// A fresh session, under the id the client proposed if it did. An id
    /// that is live here, claimed by another process or stored is taken.
    pub(super) async fn claim_new(
        &self,
        id: Option<SessionId>,
    ) -> Result<(Resumed, SessionClaim), ApiError> {
        let storage = self.params.storage.clone();
        let Some(id) = id else {
            let claim = SessionClaim::fresh(&storage);
            return Ok((Resumed::empty(SessionRef::from(claim.id())), claim));
        };
        let taken = rejected(
            RejectCode::SessionExists,
            &format!("{SESSION_EXISTS}: {id}"),
        );
        let reference: SessionRef = id
            .0
            .parse()
            .map_err(|_| rejected(RejectCode::InvalidValue, &format!("{BAD_SESSION_ID}: {id}")))?;
        if self.live(&id).is_some() {
            return Err(taken);
        }
        let proposed = reference.id();
        let claim = blocking(move || {
            let claim = SessionClaim::acquire(proposed, &storage).ok()?;
            (!StoredSession::exists(proposed, &storage)).then_some(claim)
        })
        .await?
        .ok_or(taken)?;
        Ok((Resumed::empty(reference), claim))
    }

    /// Whether the live session goes on, which it then does at least until its next client
    /// left. For one on its way out this waits, as its last write and its claim go with it.
    async fn stays(&self, id: &SessionId, hosted: &Hosted) -> bool {
        let stays = hosted.ask(Driver::stay).await;
        if matches!(stays, Ok(true)) {
            return true;
        }
        let gone = timeout(SHUTDOWN_LIMIT, hosted.requests.closed()).await;
        if gone.is_err() {
            warn!(session = %id, "a session on its way out holds up its next open");
        }
        false
    }
}

/// Like `/model`: a spec the policy does not allow, or no provider serves
/// once the catalog is warm, is refused.
pub(super) async fn resolve_model(spec: &str, policy: &ModelPolicy) -> Result<Model, ApiError> {
    Model::from_spec_with_policy(spec, policy)
        .await
        .map_err(|e| rejected(RejectCode::UnknownModel, &format!("{spec}: {e}")))
}

/// Like [`resolve_model`] without warming the catalog, for an open that must not wait
/// behind it.
fn model_now(spec: &str, policy: &ModelPolicy) -> Result<Model, ApiError> {
    let refused =
        |reason: &dyn Display| rejected(RejectCode::UnknownModel, &format!("{spec}: {reason}"));
    if !policy.allows(spec) {
        return Err(refused(&NOT_ALLOWED));
    }
    Model::from_spec(spec).map_err(|e| refused(&e))
}

pub(super) fn parse_thinking(setting: &str) -> Result<StoredThinking, ApiError> {
    StoredThinking::parse_setting(setting)
        .map_err(|e| rejected(RejectCode::InvalidValue, &format!("{BAD_THINKING}: {e}")))
}
