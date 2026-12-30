//! `/tasks` of a tab on another host. On this machine the `task` plugin draws it, whose order
//! and words these are. The jobs of plugins are not in here, as no host tells of them.

use std::ptr;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::tasks::TaskStatus;
use super::{Action, App};
use crate::chat::Chat;
use crate::components::keybindings::{Bind, key};
use crate::components::list_picker::{ListPicker, PickerAction, PickerItem};
use crate::components::question_form::one_line;
use crate::components::scrollbar::ScrollOwner;
use crate::repaint::Dirty;

const TITLE: &str = " Tasks ";
const RUNNING: &str = "Running";
const FINISHED: &str = "Finished";
/// For what a listed task started.
const NESTED_INDENT: &str = "  ";
const STOP: Bind = Bind {
    code: KeyCode::Char('s'),
    modifiers: KeyModifiers::CONTROL,
    label: "Ctrl+S",
};
const FOOTER: &[(&str, &str)] = &[("Enter", "open"), (STOP.label, "stop")];
const STOP_ALL_PREFIX: &str = "Ctrl+S again to stop all of ";

#[derive(PartialEq)]
pub(crate) struct TaskRow {
    id: Arc<str>,
    label: String,
    /// `None` for the main chat.
    status: Option<TaskStatus>,
    section: Option<&'static str>,
}

impl TaskRow {
    fn of(chat: &Chat, section: Option<&'static str>, indent: &str) -> Self {
        Self {
            id: chat.task_id_or_main(),
            label: format!("{indent}{}", one_line(&chat.name)),
            status: chat.task_id().map(|_| chat.task_status()),
            section,
        }
    }
}

impl PickerItem for TaskRow {
    fn label(&self) -> &str {
        &self.label
    }

    fn detail(&self) -> Option<&str> {
        self.status.map(<&'static str>::from)
    }

    fn section(&self) -> Option<&str> {
        self.section
    }

    fn is_spinning(&self) -> bool {
        self.status == Some(TaskStatus::Working)
    }
}

pub(super) fn picker() -> ListPicker<TaskRow> {
    ListPicker::new(ScrollOwner::TaskPicker).with_footer(FOOTER)
}

impl App {
    pub(super) fn open_tasks(&mut self) {
        let rows = self.task_rows();
        let here = self.active_task_id();
        self.task_picker.set_alert_text(None);
        self.task_picker.open(rows, TITLE);
        self.task_picker.select_item_by(|row| row.id == here);
    }

    pub(super) fn task_list_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if STOP.matches(key) {
            return self.stop_selected_task();
        }
        self.task_picker.set_alert_text(None);
        if key::TASKS.matches(key) {
            self.task_picker.close();
        } else if let PickerAction::Select(row) = self.task_picker.handle_key(key)
            && let Err(why) = self.focus_task(&row.id)
        {
            self.flash(why);
        }
        vec![]
    }

    /// Keeps an open list on what the tasks do meanwhile, and the cursor on its task.
    pub(super) fn tick_task_list(&mut self) -> Dirty {
        if !self.task_picker.is_open() {
            return Dirty::NO;
        }
        let rows = self.task_rows();
        let mut shown = rows.iter().enumerate();
        if shown.all(|(at, row)| self.task_picker.item(at) == Some(row))
            && self.task_picker.item(rows.len()).is_none()
        {
            return Dirty::NO;
        }
        let selected = self.task_picker.selected_item();
        let selected = selected.map(|row| Arc::clone(&row.id));
        self.task_picker.replace_items(rows);
        let picker = &mut self.task_picker;
        let is_listed = selected.is_some_and(|id| picker.select_item_by(|row| row.id == id));
        if !is_listed {
            // What it asks was about the row that is gone.
            picker.set_alert_text(None);
        }
        Dirty::YES
    }

    /// The main chat, then what runs, then what ended, each with the newest first. What a
    /// listed task started is below it, in the order it did, whether it ended or not.
    fn task_rows(&self) -> Vec<TaskRow> {
        let chats = self.chats.iter().filter(|chat| !self.is_wrapper(chat));
        let chats: Vec<&Chat> = chats.collect();
        let parents = chats.iter().map(|chat| {
            let call = chat.parent.as_ref()?.call();
            let mut listed = chats.iter().copied();
            listed.find(|parent| parent.task_id() == Some(call))
        });
        let parents: Vec<Option<&Chat>> = parents.collect();
        let listed = || chats.iter().copied().zip(parents.iter().copied());

        let tops = listed().rev().filter(|(_, parent)| parent.is_none());
        let mut tops: Vec<&Chat> = tops.map(|(chat, _)| chat).collect();
        tops.sort_by_key(|chat| (chat.task_id().is_some(), chat.is_finished()));
        let mut rows = Vec::with_capacity(chats.len());
        for top in tops {
            let section = match top.is_finished() {
                true => FINISHED,
                false => RUNNING,
            };
            let section = top.task_id().map(|_| section);
            rows.push(TaskRow::of(top, section, ""));
            let started = listed()
                .filter(|(_, parent)| parent.is_some_and(|parent| ptr::eq(parent, top)))
                .map(|(chat, _)| TaskRow::of(chat, section, NESTED_INDENT));
            rows.extend(started);
        }
        rows
    }

    /// Asks first if that stops more than the row.
    fn stop_selected_task(&mut self) -> Vec<Action> {
        let Some(row) = self.task_picker.selected_item() else {
            return vec![];
        };
        let id = Arc::clone(&row.id);
        let question = self.stopped_with(&id);
        let question = question.map(|call| format!("{STOP_ALL_PREFIX}{}", one_line(call)));
        if question.is_some() && self.task_picker.alert_text() != question.as_deref() {
            self.task_picker.set_alert_text(question);
            return vec![];
        }
        self.task_picker.set_alert_text(None);
        match self.stop_task(&id) {
            Ok(action) => vec![action],
            Err(why) => {
                self.flash(why);
                vec![]
            }
        }
    }

    /// The running call `id` is a piece of, by name. No piece has a run of its own to stop.
    fn stopped_with(&self, id: &str) -> Option<&str> {
        let piece = &self.chats[self.chat_of_task(id).ok()?];
        let call = self.tab_of_call(piece.called_in.as_ref(), piece.part_of()?)?;
        let call = &self.chats[call];
        (!call.is_finished()).then_some(call.name.as_str())
    }
}
