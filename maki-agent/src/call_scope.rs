//! One model tool call's cancel subtree and the answer to "was it moved to the
//! background?". Nested calls share the scope, so everything a call started is
//! one subtree with one `home` to read.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use maki_storage::id::MakiId;
use thiserror::Error;
use tokio::sync::SetOnce;

use crate::Cutter;
use crate::cancel::{CancelHandle, CancelToken, CancelTrigger};
use crate::session_control::{EndReason, SessionControl};

/// Where a moved call lives once its turn no longer owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskHome {
    pub chat: MakiId,
    pub id: String,
    pub plugin: Arc<str>,
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("call already moved to the background")]
pub struct AlreadyMoved;

/// A subagent session a call opened through its ctx. A move gives each one
/// its own background entry, so every adopted tab can be stopped by its id.
#[derive(Clone)]
pub struct SessionStub {
    pub ui_id: String,
    pub plugin: Arc<str>,
    pub name: String,
    pub control: Arc<SessionControl>,
}

pub struct CallScope {
    id: String,
    run: CancelToken,
    /// What the call leaves running past its reply, like a highlight, lives
    /// here, so the call returning never fires it. The run ending does. After
    /// a move there is no run to follow, so it follows the call token: a stop
    /// still takes it along, but a final reply lets it go
    /// ([`MovedTrigger::finish`]).
    owner: CancelToken,
    cancel: CancelToken,
    trigger: Mutex<Option<CancelTrigger>>,
    /// Reaches the call past a move, which takes the trigger.
    handle: CancelHandle,
    home: SetOnce<TaskHome>,
    /// The ones still open, from before a move and after it.
    sessions: Mutex<Vec<SessionStub>>,
    /// Who chose to stop it, for a session that opens after that.
    stopped: Arc<OnceLock<Cutter>>,
}

impl CallScope {
    /// {run} is the run token the call token descends from until a move.
    pub fn new(id: String, run: &CancelToken) -> Self {
        let (trigger, cancel) = run.child();
        Self {
            id,
            run: run.clone(),
            owner: run.follower(),
            cancel,
            handle: trigger.handle(),
            trigger: Mutex::new(Some(trigger)),
            home: SetOnce::new(),
            sessions: Mutex::new(Vec::new()),
            stopped: Arc::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn cancel(&self) -> &CancelToken {
        &self.cancel
    }

    /// Stops the call from outside, moved or not, for `by`. Its sessions hear who
    /// it was before the token fires: that alone reads as a turn cut from above,
    /// and a `task` would offer to resume what somebody chose to stop.
    pub fn stop(&self, by: Cutter) {
        if !self.cancel.is_cancelled() {
            let _ = self.stopped.set(by);
        }
        let sessions = self.sessions().clone();
        for session in sessions {
            session.control.end(EndReason::Stopped(by));
        }
        self.handle.fire();
    }

    pub fn owner(&self) -> &CancelToken {
        &self.owner
    }

    pub fn home(&self) -> Option<&TaskHome> {
        self.home.get()
    }

    /// Resolves once the call moved.
    pub async fn moved(&self) {
        self.home.wait().await;
    }

    /// Takes the gate of a move, detaches the subtree from the run token and
    /// hands the call's [`MovedTrigger`] to the caller, who now decides when
    /// the work ends. Detached here rather than at the landing, so the run
    /// ending as the receipt reaches it finds nothing left to cancel.
    ///
    /// Taking the trigger is the one gate: a second move, or a move after the
    /// call ended and its guard fired, finds it gone. A run token that already
    /// fired has cancelled the call token by the time this returns.
    pub fn claim_move(&self) -> Result<(MoveClaim<'_>, MovedTrigger), AlreadyMoved> {
        let call = self.take_trigger().ok_or(AlreadyMoved)?;
        // In this order a run firing midway reaches the owner either way:
        // directly, or through the call token it now follows.
        self.cancel.adopt(&self.owner);
        self.owner.unlink(&self.run);
        self.cancel.unlink(&self.run);
        let owner = self.owner.clone();
        let stopped = Arc::clone(&self.stopped);
        let trigger = MovedTrigger {
            call,
            owner,
            stopped,
        };
        Ok((MoveClaim(self), trigger))
    }

    /// A move with nothing to do between the claim and the landing.
    pub fn move_to(&self, home: TaskHome) -> Result<MovedTrigger, AlreadyMoved> {
        let (claim, trigger) = self.claim_move()?;
        claim.land(home);
        Ok(trigger)
    }

    /// Records a session opened under this call. Once the call has moved this
    /// returns its home: the mover already got the others, so the caller
    /// registers this one itself. [`MoveClaim::land`] looks under the same lock,
    /// so each is registered once. One that comes after a stop hears of it here.
    pub fn add_session(&self, stub: SessionStub) -> Option<&TaskHome> {
        let control = Arc::clone(&stub.control);
        let home = {
            let mut sessions = self.sessions();
            sessions.push(stub);
            self.home()
        };
        if let Some(by) = self.stopped.get() {
            control.opened_stopped(*by);
        }
        home
    }

    /// A session that closed has nothing left to stop. By its control, since
    /// siblings can share a `ui_id`.
    pub fn remove_session(&self, control: &Arc<SessionControl>) {
        self.sessions()
            .retain(|stub| !Arc::ptr_eq(&stub.control, control));
    }

    fn sessions(&self) -> MutexGuard<'_, Vec<SessionStub>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends the call unless a move took it first, which is then the one that
    /// answers the dispatcher. `false` when the move won.
    pub fn end(&self) -> bool {
        self.take_trigger().map(CancelTrigger::cancel).is_some()
    }

    fn take_trigger(&self) -> Option<CancelTrigger> {
        self.trigger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

/// A move holding the gate that has not landed: the call reads as unmoved.
/// Its holder does every step that can fail first and lands last, so a move
/// that gives up never shows as moved. Giving up drops the trigger too, which
/// ends the call as cancelled.
#[must_use]
pub struct MoveClaim<'a>(&'a CallScope);

impl MoveClaim<'_> {
    /// Returns the sessions the call opened so far, for the mover to register.
    /// Whoever opens one from here on finds the home, see
    /// [`CallScope::add_session`].
    pub fn land(self, home: TaskHome) -> Vec<SessionStub> {
        let sessions = self.0.sessions();
        // Only the holder of the trigger sets the home, so this cannot fail.
        let _ = self.0.home.set(home);
        sessions.clone()
    }
}

/// The end of a moved call, held by whoever runs it now. Dropping it is a
/// stop: it ends the call and everything the call left running.
pub struct MovedTrigger {
    call: CancelTrigger,
    owner: CancelToken,
    stopped: Arc<OnceLock<Cutter>>,
}

impl MovedTrigger {
    /// For right before a drop that is somebody's stop, like [`CallScope::stop`].
    pub fn note_stop(&self, by: Cutter) {
        let _ = self.stopped.set(by);
    }

    /// The work ended with its final reply, not a stop. A batch whose last
    /// child settles queues that child's highlight right as it returns, so
    /// the highlight must outlive the call, just like for a call that never
    /// moved.
    pub fn finish(&self) {
        self.owner.unlink(&self.call.token());
    }

    /// Whether something stopped the work through its [`CancelHandle`], which
    /// leaves the trigger with its holder.
    pub fn is_cancelled(&self) -> bool {
        self.call.is_cancelled()
    }
}

/// Fires the call's trigger when the call ends, unless a move took it first.
pub struct CallGuard(Arc<CallScope>);

impl CallGuard {
    pub fn new(scope: Arc<CallScope>) -> Self {
        Self(scope)
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use futures::FutureExt;
    use test_case::test_case;

    use super::*;
    use crate::tools::BackgroundFor;

    const CALL_ID: &str = "toolu_1";
    const PLUGIN: &str = "bash";

    fn home(chat: MakiId) -> TaskHome {
        TaskHome {
            chat,
            id: CALL_ID.to_owned(),
            plugin: Arc::from(PLUGIN),
        }
    }

    fn scope_under(run: &CancelToken) -> (Arc<CallScope>, CallGuard) {
        let scope = Arc::new(CallScope::new(CALL_ID.to_owned(), run));
        let guard = CallGuard::new(Arc::clone(&scope));
        (scope, guard)
    }

    #[test_case(false ; "a_stop_takes_the_owner_along")]
    #[test_case(true ; "a_final_reply_leaves_the_owner_running")]
    fn a_moved_call_ends_with_its_trigger_alone(finished: bool) {
        let (run_trigger, run) = CancelToken::new();
        let (scope, guard) = scope_under(&run);
        let (_nested_trigger, nested) = scope.cancel().child();
        let trigger = scope.move_to(home(MakiId::generate())).unwrap();

        drop(guard);
        run_trigger.cancel();
        for token in [scope.cancel(), &nested, scope.owner()] {
            assert!(
                !token.is_cancelled(),
                "the call's end or the run's reached it"
            );
        }

        if finished {
            trigger.finish();
        }
        drop(trigger);
        assert!(scope.cancel().is_cancelled());
        assert!(nested.is_cancelled());
        assert_eq!(scope.owner().is_cancelled(), !finished);
    }

    #[test]
    fn a_claim_that_never_lands_leaves_the_call_unmoved_and_its_end_to_the_trigger() {
        let (run_trigger, run) = CancelToken::new();
        let (scope, guard) = scope_under(&run);
        let (claim, trigger) = scope.claim_move().unwrap();
        drop(claim);

        assert!(scope.home().is_none());
        assert!(matches!(scope.claim_move(), Err(AlreadyMoved)));
        drop(guard);
        run_trigger.cancel();
        assert!(!scope.cancel().is_cancelled());
        drop(trigger);
        assert!(scope.cancel().is_cancelled());
    }

    #[test]
    fn the_owner_outlives_the_call_until_the_run_ends() {
        let (run_trigger, run) = CancelToken::new();
        let (scope, guard) = scope_under(&run);

        drop(guard);
        assert!(!scope.owner().is_cancelled());
        run_trigger.cancel();
        assert!(scope.owner().is_cancelled());
    }

    enum Before {
        Moved,
        Ended,
    }

    #[test_case(Before::Moved ; "a_second_move")]
    #[test_case(Before::Ended ; "a_move_after_the_call_ended")]
    fn a_move_without_the_trigger_is_refused(before: Before) {
        let (_run_trigger, run) = CancelToken::new();
        let (scope, guard) = scope_under(&run);
        let _first = match before {
            Before::Moved => Some(scope.move_to(home(MakiId::generate())).unwrap()),
            Before::Ended => {
                drop(guard);
                None
            }
        };
        assert!(matches!(
            scope.move_to(home(MakiId::generate())),
            Err(AlreadyMoved)
        ));
    }

    fn open_under(scope: &CallScope) -> Arc<SessionControl> {
        let control = Arc::new(SessionControl::new(scope.cancel()));
        scope.add_session(SessionStub {
            ui_id: CALL_ID.to_owned(),
            plugin: Arc::from(PLUGIN),
            name: String::new(),
            control: Arc::clone(&control),
        });
        control
    }

    /// What came first counts, so a stop behind an Esc is still the Esc.
    #[test_case(false, EndReason::Stopped(Cutter::User) ; "by_a_stop")]
    #[test_case(true, EndReason::Cancelled ; "by_esc_and_then_a_stop")]
    fn a_session_opened_too_late_hears_what_ended_its_call(esc: bool, heard: EndReason) {
        let (run_trigger, run) = CancelToken::new();
        let (scope, _guard) = scope_under(&run);
        if esc {
            run_trigger.cancel();
        }
        scope.stop(Cutter::User);

        assert_eq!(open_under(&scope).ended(), Some(heard));
    }

    /// Siblings share the id of their call, and the scope of a moved call lives
    /// for as long as its work.
    #[test]
    fn a_closed_session_is_let_go_and_its_sibling_still_hears_a_stop() {
        let (_run_trigger, run) = CancelToken::new();
        let (scope, _guard) = scope_under(&run);
        let [closed, open] = [open_under(&scope), open_under(&scope)];

        scope.remove_session(&closed);
        assert_eq!(Arc::strong_count(&closed), 1);
        scope.stop(Cutter::User);

        assert_eq!(open.ended(), Some(EndReason::Stopped(Cutter::User)));
        assert_eq!(closed.ended(), Some(EndReason::Cancelled));
    }

    #[tokio::test]
    async fn a_move_wakes_its_waiters_and_names_the_chat() {
        let (_run_trigger, run) = CancelToken::new();
        let (scope, _guard) = scope_under(&run);
        let background_for = BackgroundFor::Call(Arc::clone(&scope));
        let mut moved = pin!(scope.moved());
        assert!(moved.as_mut().now_or_never().is_none());
        assert_eq!(background_for.chat(), None);

        let chat = MakiId::generate();
        let _trigger = scope.move_to(home(chat)).unwrap();
        assert!(moved.as_mut().now_or_never().is_some());
        assert_eq!(background_for.chat(), Some(chat));
    }
}
