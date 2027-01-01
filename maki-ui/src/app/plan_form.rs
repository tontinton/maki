use std::path::Path;
use std::time::Instant;

use maki_lua::{BuiltinAction, PlanActionOutcome, PlanMenu, PlanRowAction};
use maki_protocol::Mode as SessionMode;
use tokio::sync::oneshot::Receiver;
use tokio::sync::oneshot::error::TryRecvError;

use super::{
    App, FLASH_NO_PLAN, FLASH_PLAN_ACTION_FAILED, FLASH_PLAN_ACTION_LOST, FLASH_PLAN_FORM_SLOW,
    IMPLEMENT_MSG_PREFIX, IMPLEMENT_PARALLEL_HINT, PLAN_ACTION_ANSWER_WAIT,
    PLAN_FORM_ANSWER_WAIT, QueuedMessage,
};
use crate::components::plan_form::{PlanFormAction, builtin_menu, builtin_rows};
use crate::components::{Action, DisplayMessage};
use crate::repaint::Dirty;

/// A plan form row picked by the user, waiting on the plugin handler behind
/// it. `pick` is the form's pick counter at the moment of the press, and an
/// answer that comes back under a different one belongs to a form the user
/// has already left.
pub(crate) struct PlanAction {
    pub(super) pick: u64,
    /// The built-in outcome the row kept, which runs after the handler.
    pub(super) then: Option<PlanRowAction>,
    pub(super) deadline: Instant,
    pub(super) answer: Receiver<PlanActionOutcome>,
}

/// The plan the user wants carried out, until the host hands it to this tab. Another client may
/// have been first.
pub(super) struct Taking {
    clear_context: bool,
    parallel: bool,
    path: String,
    /// As this transcript showed it last, or as the host had it since.
    pub(super) text: Option<String>,
    pub(super) is_shown: bool,
}

/// The first prompt behind a plan, ahead of all else the session gets.
pub(crate) struct Implement {
    pub(super) prompt: String,
    /// The plan, with its path, for a transcript that does not show it yet.
    card: Option<(String, String)>,
}

/// Everything the plan form has in flight, under one owner so that no reset
/// path can retire half of it. A menu chain and a picked row's handler both
/// answer on the Lua thread long after the key press that started them, and
/// the session they were asked about may be gone by then.
#[derive(Default)]
pub(crate) struct PlanAnswers {
    /// In flight answer from the `ui.plan_form*` chains: whether the form
    /// opens for the draft that landed, and with which rows. Given up on
    /// after [`PLAN_FORM_ANSWER_WAIT`].
    pub(super) form: Option<(Instant, Receiver<Option<PlanMenu>>)>,
    /// In flight answer from a picked plugin row.
    pub(super) action: Option<PlanAction>,
    pub(super) taking: Option<Taking>,
    /// Bumped by every pick the plan form makes, and by every path that walks
    /// away from a draft. Without it an outcome from a pick nobody waits on
    /// any more fires a second implement prompt on top of the one already
    /// running, or one against a session the user never picked in.
    pick: u64,
}

impl PlanAnswers {
    /// Retires the answers in flight and the pick they belong to, returning
    /// the pick a new one starts at. The counter only ever moves forward, so
    /// anything stamped with an earlier pick can only miss from here on.
    ///
    /// Every reset path funnels through [`App::reset_ui_chrome_keeping`], which
    /// calls this: a new one gets the invariant for free.
    pub(super) fn abandon(&mut self) -> u64 {
        self.form = None;
        self.action = None;
        self.taking = None;
        self.pick += 1;
        self.pick
    }
}

impl App {
    /// A row handler that starts its own run has taken the session over, and
    /// the built-in outcome its row kept would start a second run on top. The
    /// menu a chain is still building stays. It is for the plan on disk, and
    /// the form waits for the run to end anyway.
    pub(super) fn yield_plan_to_run(&mut self) {
        // A menu still in the making is for a newer offer than that of the row.
        if self.plan_answers.action.take().is_some() && self.plan_answers.form.is_none() {
            self.dismiss_plan();
        }
    }

    /// The host offers the plan with `text`. It is drawn only if this transcript did not show
    /// it yet, and else the form for the plan the user already saw comes back.
    pub(super) fn show_plan(&mut self, text: String) {
        if let Some(taking) = &mut self.plan_answers.taking {
            taking.is_shown &= taking.text.as_ref() == Some(&text);
            taking.text = Some(text);
            return;
        }
        let Some(path) = self.plan_path().map(Path::to_path_buf) else {
            return;
        };
        let name = path.display().to_string();
        let plan = (path, text);
        if self.shown_plan.as_ref() != Some(&plan) {
            self.main_chat()
                .push(DisplayMessage::plan(plan.1.clone(), name.clone()));
            self.shown_plan = Some(plan);
            self.offer_plan_form(&name);
        } else if !self.plan_form.is_visible() && self.plan_answers.form.is_none() {
            self.open_prompt(|app| app.plan_form.toggle());
        }
    }

    /// The user answered, here or at another client. What a picked row still owes goes on.
    pub(super) fn close_plan_form(&mut self) {
        if self.plan_answers.taking.is_none() {
            self.plan_answers.form = None;
            self.plan_form.hide();
        }
    }

    /// The plan is gone, so there is nothing to bring the form back for.
    pub(super) fn forget_plan_form(&mut self) {
        self.close_plan_form();
        if self.plan_answers.taking.is_none() {
            self.plan_form.reset();
        }
    }

    /// Both halves of the plan surface the Lua host answers asynchronously:
    /// the menu a draft opens with, and the built-in outcome a picked plugin
    /// row still owes. Drained for every session, since a plan that lands in
    /// a background tab has to reach its form too.
    pub(crate) fn tick_plan(&mut self) -> Dirty {
        self.tick_plan_form() | self.tick_plan_action()
    }

    /// Open the form with the menu the `ui.plan_form*` chains answered with.
    /// A chain that answers to keep it closed leaves it closed, and the
    /// plan-toggle key still reopens it. A chain that says nothing at all
    /// runs out of [`PLAN_FORM_ANSWER_WAIT`] and leaves the built-in form.
    pub(crate) fn tick_plan_form(&mut self) -> Dirty {
        let Some((deadline, rx)) = self.plan_answers.form.as_mut() else {
            return Dirty::NO;
        };
        let (answered, expired) = (rx.try_recv(), Instant::now() >= *deadline);
        let (menu, slow) = match answered {
            // A layer took the surface over, so the host draws nothing. The
            // menu goes with it, since its rows answer for the draft they
            // were built for.
            Ok(None) => {
                self.plan_answers.abandon();
                self.plan_form.forget_menu();
                return Dirty::from(self.plan_form.is_visible());
            }
            Ok(Some(menu)) => (menu, false),
            // The host went away mid-question, so nobody is drawing the plan.
            Err(TryRecvError::Closed) => (builtin_menu(), false),
            Err(TryRecvError::Empty) if expired => (builtin_menu(), true),
            Err(TryRecvError::Empty) => return Dirty::NO,
        };
        self.plan_answers.abandon();
        self.open_plan_form(menu);
        if slow {
            self.flash(FLASH_PLAN_FORM_SLOW.into());
        }
        Dirty::YES
    }

    /// The built-in outcome a picked plugin row kept, once its handler has
    /// answered.
    ///
    /// A handler that says `false` is gating the row on a check of its own
    /// and stays quiet. A handler that failed, or a pick that reached no
    /// handler, left the user watching the menu vanish for nothing, and says
    /// so.
    pub(super) fn tick_plan_action(&mut self) -> Dirty {
        let Some(pending) = self.plan_answers.action.as_mut() else {
            return Dirty::NO;
        };
        // "Lost" is the host never having taken the pick, which reads
        // differently to the user than a handler that ran and failed.
        let (answered, expired) = (
            pending.answer.try_recv(),
            Instant::now() >= pending.deadline,
        );
        let (outcome, lost) = match answered {
            Ok(outcome) => (outcome, false),
            Err(TryRecvError::Closed) => (PlanActionOutcome::Failed, true),
            Err(TryRecvError::Empty) if expired => (PlanActionOutcome::Failed, true),
            Err(TryRecvError::Empty) => return Dirty::NO,
        };
        let pending = self.plan_answers.action.take().expect("checked above");
        if pending.pick != self.plan_answers.pick {
            // Running the outcome of a pick the user has navigated away from
            // would be a second implement prompt behind the one they asked
            // for, or one against a session they never picked in.
            tracing::debug!(outcome = ?outcome, "dropping the answer of a stale plan form pick");
            return Dirty::NO;
        }
        let clear_context = match pending.then {
            Some(PlanRowAction::Implement) => Some(false),
            Some(PlanRowAction::ClearAndImplement) => Some(true),
            Some(PlanRowAction::Refine) | None => None,
        };
        if let (PlanActionOutcome::Proceed, Some(clear_context)) = (&outcome, clear_context) {
            let actions = self.implement_plan(clear_context);
            self.pending_actions.extend(actions);
            return Dirty::YES;
        }
        self.dismiss_plan();
        match outcome {
            PlanActionOutcome::Proceed | PlanActionOutcome::Vetoed => {}
            PlanActionOutcome::Failed => self.flash(
                if lost {
                    FLASH_PLAN_ACTION_LOST
                } else {
                    FLASH_PLAN_ACTION_FAILED
                }
                .into(),
            ),
        }
        Dirty::YES
    }

    /// Ask the `ui.plan_form*` chains what to draw for the plan at {path},
    /// starting from the host's own rows.
    ///
    /// Only asked when a plugin is layering one of them. With no layer the
    /// chain answers with the host's own rows by construction, and the
    /// roundtrip through a request loop that may be busy would cost a stock
    /// install its form.
    pub(super) fn offer_plan_form(&mut self, path: &str) {
        // A new draft retires the pick the last one was waiting on, handler
        // and built-in outcome both. The handler may well still be running,
        // but its answer is stamped with a pick nobody waits on any more, so
        // the outcome the row promised is gone and the user is told.
        let lost_pick = self.plan_answers.action.is_some();
        let request = self.plan_answers.abandon();
        if lost_pick {
            self.flash(FLASH_PLAN_ACTION_LOST.into());
        }
        if !self.lua_event_handle.plan_form_layered() {
            self.open_plan_form(builtin_menu());
            return;
        }
        // A form still up is for the last revision. It stays hidden until the
        // chain says what this one looks like.
        self.plan_form.reset();
        let answer = self.lua_event_handle.open_plan_form(
            path.to_owned(),
            self.state.id.to_string(),
            request,
            builtin_rows(),
        );
        self.plan_answers.form = Some((Instant::now() + PLAN_FORM_ANSWER_WAIT, answer));
    }

    fn open_plan_form(&mut self, menu: PlanMenu) {
        self.open_prompt(|app| app.plan_form.open_with(menu));
    }

    pub(super) fn handle_plan_form_action(&mut self, action: PlanFormAction) -> Vec<Action> {
        // The user answered, and the form only waits for the host.
        if self.plan_answers.taking.is_some() {
            return vec![];
        }
        match action {
            PlanFormAction::Consumed | PlanFormAction::Passthrough => vec![],
            PlanFormAction::Hide => {
                self.plan_answers.abandon();
                self.plan_form.hide();
                self.dismiss_plan();
                vec![]
            }
            PlanFormAction::OpenEditor => self.run_builtin(BuiltinAction::PlanEditor),
            PlanFormAction::Implement => {
                self.plan_answers.abandon();
                self.implement_plan(false)
            }
            PlanFormAction::ClearAndImplement => {
                self.plan_answers.abandon();
                self.implement_plan(true)
            }
            PlanFormAction::Plugin {
                row,
                generation,
                then,
            } => {
                // Snapshot the parallel flag before reset() clears it, since
                // the handler is told what it was.
                let parallel = self.plan_form.parallel();
                let path = self
                    .plan_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                // Plan state is per session, so the handler is told which one
                // fired instead of assuming the focused tab.
                let session = self.state.id.to_string();
                self.plan_form.reset();
                // The generation travels with the pick, so a chain that
                // resumed late and installed its handlers over this menu
                // cannot answer for the rows the user saw.
                let answer = self
                    .lua_event_handle
                    .run_plan_action(session, generation, row, path, parallel);
                let pick = self.plan_answers.abandon();
                self.plan_answers.action = Some(PlanAction {
                    pick,
                    then,
                    deadline: Instant::now() + PLAN_ACTION_ANSWER_WAIT,
                    answer,
                });
                vec![]
            }
        }
    }

    /// The host hands the plan to the first client that asks, so that only one has it carried
    /// out, and only if the file is still there. Until then nothing changes: clearing the
    /// session for a plan that is gone would throw away the conversation that wrote it.
    fn implement_plan(&mut self, clear_context: bool) -> Vec<Action> {
        let plan = self.view.plan_file.as_ref();
        let Some(plan) = plan.filter(|plan| plan.shown) else {
            self.flash(FLASH_NO_PLAN.into());
            return vec![];
        };
        let text = self.shown_plan.as_ref();
        let text = text.filter(|(path, _)| *path == plan.path);
        self.plan_answers.taking = Some(Taking {
            clear_context,
            parallel: self.plan_form.parallel(),
            path: plan.path.display().to_string(),
            text: text.map(|(_, text)| text.clone()),
            is_shown: true,
        });
        self.take_plan()
    }

    /// The host left plan mode and let go of the plan, for this tab to have it carried out. The
    /// plan is drawn once more only if the user edited it since it was shown. A cleared session
    /// has lost the old copy, so it always gets one.
    pub(crate) fn plan_taken(&mut self) -> Vec<Action> {
        let Some(taking) = self.plan_answers.taking.take() else {
            return vec![];
        };
        let Taking {
            clear_context,
            parallel,
            path,
            text,
            is_shown,
        } = taking;
        self.plan_form.reset();
        self.state.config.mode = SessionMode::Build;
        let mut prompt = format!("{IMPLEMENT_MSG_PREFIX} at `{path}`.");
        if parallel {
            prompt = format!("{prompt} {IMPLEMENT_PARALLEL_HINT}");
        }
        let text = text.filter(|_| clear_context || !is_shown);
        let implement = Implement {
            prompt,
            card: text.map(|text| (text, path)),
        };
        match clear_context {
            true => self.start_over_with(implement),
            false => self.carry_out(implement),
        }
    }

    /// The plan is gone, or another client was first.
    pub(crate) fn plan_refused(&mut self, why: String) {
        self.plan_answers.taking = None;
        if !self.is_plan_offered() {
            self.close_plan_form();
        }
        self.flash(why);
    }

    pub(super) fn carry_out(&mut self, Implement { prompt, card }: Implement) -> Vec<Action> {
        if let Some((text, path)) = card {
            self.main_chat().push(DisplayMessage::plan(text, path));
        }
        self.start_run(QueuedMessage {
            text: prompt,
            images: vec![],
        })
    }
}
