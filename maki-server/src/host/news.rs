//! What plugins hear of a session apart from its turns: how it does, its title, folder,
//! model, plan and tasks. It is what changed since they heard of it last, so nothing that
//! changes one of them has to say so.

use std::mem;
use std::path::PathBuf;

use maki_lua::agent_autocmd::HostEvent;
use maki_protocol::{PlanFile, Task, TaskOwner, TaskStatus};

use super::driver::Driver;

/// As `maki.session.live` says it.
#[derive(Default, PartialEq)]
pub(super) struct Status {
    pub(super) name: &'static str,
    /// What the session waits for.
    pub(super) attention: Option<String>,
}

#[derive(Default)]
pub(super) struct News {
    status: Status,
    title: String,
    cwd: Option<PathBuf>,
    spec: String,
    plan: Option<PlanFile>,
    tasks: Vec<Task>,
}

impl News {
    pub(super) fn tell(&mut self, driver: &Driver, fire: impl Fn(HostEvent<'_>)) {
        let (view, focused) = (driver.view(), driver.is_looked_at());
        let config = view.config.as_ref();
        let spec = config.map_or("", |config| &config.model);
        if spec != self.spec
            && let Ok(model) = driver.model_state()
        {
            let previous_spec = mem::replace(&mut self.spec, spec.to_owned());
            fire(HostEvent::ModelChanged {
                model,
                previous_spec,
            });
        }
        let (status, title) = (driver.status(), driver.shown_title());
        if status != self.status {
            self.status = status;
            fire(HostEvent::SessionStatusChanged {
                title: &title,
                status: self.status.name,
                attention: self.status.attention.clone(),
                focused,
            });
        }
        if title != self.title {
            self.title = title;
            fire(HostEvent::SessionTitleChanged {
                title: &self.title,
                focused,
            });
        }
        if view.cwd != self.cwd {
            self.cwd.clone_from(&view.cwd);
            if let Some(cwd) = &self.cwd {
                let cwd = &cwd.to_string_lossy();
                fire(HostEvent::SessionCwdChanged { cwd });
            }
        }
        if view.plan_file != self.plan {
            self.plan.clone_from(&view.plan_file);
            if let Some(plan) = self.plan.as_ref().filter(|plan| plan.shown) {
                let path = &plan.path.to_string_lossy();
                fire(HostEvent::PlanReady { path });
            }
        }
        self.tell_tasks(view.tasks(), |tool| driver.owner_of(tool), fire);
    }

    /// A task first seen after it ended is an old one. One that is gone while it was live
    /// was stopped, as nothing else takes one.
    fn tell_tasks(
        &mut self,
        tasks: Vec<Task>,
        owner_of: impl Fn(&str) -> String,
        fire: impl Fn(HostEvent<'_>),
    ) {
        let tell = |task: &Task, status: TaskStatus| {
            let plugin = task
                .owner
                .as_ref()
                .map(|owner| owner_name(owner, &owner_of));
            fire(HostEvent::TaskStatusChanged {
                id: &task.id(),
                name: &task.name,
                status: status.into(),
                plugin: plugin.as_deref(),
            });
        };
        for task in &tasks {
            let seen = self.tasks.iter().find(|seen| seen.id() == task.id());
            if seen.map_or(task.status.is_live(), |seen| seen.status != task.status) {
                tell(task, task.status);
            }
        }
        for seen in self.tasks.iter().filter(|seen| seen.status.is_live()) {
            if !tasks.iter().any(|task| task.id() == seen.id()) {
                tell(seen, TaskStatus::Cancelled);
            }
        }
        self.tasks = tasks;
    }
}

/// What plugins read as the plugin of a task.
pub(super) fn owner_name(owner: &TaskOwner, owner_of: impl Fn(&str) -> String) -> String {
    match owner {
        TaskOwner::Plugin(plugin) => plugin.clone(),
        TaskOwner::Tool(tool) => owner_of(tool),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use maki_protocol::ToolCallId;
    use test_case::test_case;

    use super::*;

    const CALL: &str = "toolu_task";
    const TOOL: &str = "bash";
    const OWNER: &str = "bash_plugin";

    fn task(status: TaskStatus) -> Task {
        Task {
            call: ToolCallId(CALL.into()),
            part: None,
            thread: None,
            name: CALL.into(),
            status,
            owner: Some(TaskOwner::Tool(TOOL.into())),
            tool: Some(TOOL.into()),
            parent: None,
            started_at: None,
            ended_at: None,
            cost: None,
        }
    }

    /// Each status is what the session has at one look, `None` for no task.
    #[test_case(&[Some(TaskStatus::Working), Some(TaskStatus::Done)], &["working", "done"] ; "one_that_ends")]
    #[test_case(&[Some(TaskStatus::Working); 2], &["working"] ; "one_that_goes_on")]
    #[test_case(&[Some(TaskStatus::Done)], &[] ; "one_of_an_earlier_process")]
    #[test_case(&[Some(TaskStatus::Idle), None], &["idle", "cancelled"] ; "one_a_rewind_took")]
    #[test_case(&[Some(TaskStatus::Working), Some(TaskStatus::Error), None], &["working", "error"] ; "one_that_was_deleted")]
    fn plugins_hear_how_a_task_does(looks: &[Option<TaskStatus>], expected: &[&str]) {
        let heard = RefCell::new(Vec::new());
        let mut news = News::default();
        for look in looks {
            let tasks = look.map(task).into_iter().collect();
            let fire = |event: HostEvent<'_>| {
                let HostEvent::TaskStatusChanged { status, plugin, .. } = event else {
                    return;
                };
                assert_eq!(plugin, Some(OWNER));
                heard.borrow_mut().push(status.to_owned());
            };
            news.tell_tasks(tasks, |_| OWNER.to_owned(), fire);
        }
        assert_eq!(*heard.borrow(), expected);
    }
}
