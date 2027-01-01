//! The one shape `maki.session.read()` returns. The session host fills it for a
//! session it runs, and [`SessionSnapshot::unhosted`] for any other.

use std::sync::Arc;

use maki_agent::agent::live_header;
use maki_agent::session::{SessionHeader, StoredSession};
use maki_providers::TokenUsage;
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::sessions::StoredMode;
use serde::Serialize;
use tokio::task::spawn_blocking;

pub const MODE_BUILD: &str = "build";
pub const MODE_PLAN: &str = "plan";
pub const STATUS_IDLE: &str = "idle";
pub const STATUS_WORKING: &str = "working";
pub const STATUS_NEEDS_INPUT: &str = "needs_input";
/// A session no runtime here has open, read from disk.
pub const STATUS_STORED: &str = "stored";

#[derive(Serialize)]
pub struct SessionSnapshot {
    pub id: String,
    /// Working directory the session runs against.
    pub cwd: String,
    /// Left out when the host has no title to give. Never filled with the
    /// session id, so a plugin can tell "no title" from a real one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Model spec as shown in the status bar (`provider/id`).
    pub model: String,
    /// [`MODE_BUILD`] or [`MODE_PLAN`].
    pub mode: &'static str,
    /// Spelled like the thinking setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// [`STATUS_IDLE`], [`STATUS_WORKING`], [`STATUS_NEEDS_INPUT`], or
    /// [`STATUS_STORED`].
    pub status: &'static str,
    /// Whether this is the session the user is looking at, or the one session
    /// its process runs.
    pub focused: bool,
    /// Unix seconds.
    pub updated_at: u64,
    /// Left out for a session no host runs, which queues nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<SessionQueueSnapshot>,
    /// Subagent turns included, their tokens are real spend on this session
    /// too.
    pub usage: TokenUsage,
    /// Main session only. A subagent fills its own window, not ours.
    pub context_size: u32,
    /// Left out for a stored session: the window belongs to a model that is
    /// only resolved when the session opens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// What the session bills, `None` on an unpriced model. No list price
    /// twin here, because `cost` is re-settled from stored usage when a
    /// session resumes and list price is not stored. Per turn list price
    /// lives on the `TurnEnd` autocmd instead.
    pub cost: Option<f64>,
}

impl SessionSnapshot {
    /// What the file says. Nothing runs it here, so no cost: that is settled
    /// against the model's rates when the session opens.
    pub fn stored(session: &StoredSession) -> Self {
        Self::of(session.id, SessionHeader::of(session), STATUS_STORED)
    }

    /// A session no host answers for, as while it opens: what its agent publishes, or else
    /// what the file says. It claims nothing, so one another maki has open reads too.
    pub async fn unhosted(id: MakiId, dir: StateDir) -> Result<Self, String> {
        if let Some(header) = live_header(id) {
            return Ok(Self::live(id, Arc::unwrap_or_clone(header)));
        }
        let read = spawn_blocking(move || {
            let stored = StoredSession::read_only(id, &dir);
            stored.map(|session| Self::stored(&session))
        });
        let read = read.await.map_err(|e| e.to_string())?;
        read.map_err(|e| e.to_string())
    }

    /// Ahead of a file that may not be written yet.
    fn live(id: MakiId, header: SessionHeader) -> Self {
        let status = if header.working {
            STATUS_WORKING
        } else {
            STATUS_IDLE
        };
        Self::of(id, header, status)
    }

    /// Without a window, a cost and a queue.
    fn of(id: MakiId, header: SessionHeader, status: &'static str) -> Self {
        Self {
            id: id.to_string(),
            cwd: header.cwd,
            title: Some(header.title),
            model: header.model,
            mode: match header.mode {
                Some(StoredMode::Plan) => MODE_PLAN,
                _ => MODE_BUILD,
            },
            thinking: header.thinking.map(|thinking| thinking.to_string()),
            fast: Some(header.fast),
            status,
            focused: false,
            updated_at: header.updated_at,
            queue: None,
            usage: header.usage,
            context_size: header.context_size,
            context_window: None,
            cost: None,
        }
    }
}

#[derive(Serialize)]
pub struct SessionQueueSnapshot {
    /// Pending user text only. A queued `/compact` is housekeeping, not human
    /// input a supervisor should yield to.
    pub count: usize,
}
