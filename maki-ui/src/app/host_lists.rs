//! The files behind Ctrl+S and an `@`, and what only the host of a session knows of its
//! providers: their names, and what is left of the quota.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::FileIndex;
use maki_protocol::{FileSearch, FoundFiles, ModelInfo};
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::{App, InputWriter};
use crate::components::input::InputAction;
use crate::components::question_form::one_line;
use crate::components::{Action, Reply};
use crate::repaint::Dirty;

const MENTION: char = '@';
/// It ends a mention, as in the popup of a local tab.
const MENTION_END: char = ' ';
const NO_ANSWER: &str = "the host gave no answer";
/// Not "empty": a directory full of ignored files walks up just as short.
pub(crate) const NOTHING_TO_PICK_MSG: &str = "Nothing to pick in the current directory";
/// Files stream in while the host reads its folder, and each question ranks all of them.
const ASKS_AGAIN_AFTER: Duration = Duration::from_millis(100);

/// A question to the host. Dropping it takes the question back.
struct Asked<T>(Option<oneshot::Receiver<Result<T, String>>>);

impl<T> Default for Asked<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Asked<T> {
    /// In place of the last one, whose answer nobody waits for any more.
    fn ask(&mut self) -> Reply<T> {
        let (reply, answer) = oneshot::channel();
        self.0 = Some(answer);
        reply
    }

    /// The answer, once.
    fn answer(&mut self) -> Option<Result<T, String>> {
        let answer = match self.0.as_mut()?.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Closed) => Err(NO_ANSWER.into()),
        };
        self.0 = None;
        Some(answer)
    }
}

pub(super) struct HostLists {
    /// What the host found last, for the open file picker. That narrows it at once as the
    /// user types, and the answer of the host takes its place.
    files: FileIndex,
    found: Asked<FoundFiles>,
    /// What `found` or the last answer is for.
    searched: Option<String>,
    /// The host still read its folder, so the same query finds more then.
    again_at: Option<Instant>,
    /// An `@` opened the file picker, and is still in the box.
    is_mention: bool,
}

impl Default for HostLists {
    fn default() -> Self {
        Self {
            files: FileIndex::detached(""),
            found: Asked::default(),
            searched: None,
            again_at: None,
            is_mention: false,
        }
    }
}

/// What the host calls its providers, by slug, without those it has no name for.
pub(super) fn provider_names(models: &[ModelInfo]) -> HashMap<String, String> {
    let named = models.iter().filter_map(|model| {
        let (slug, _) = model.spec.split_once('/')?;
        let name = model.provider_name.as_deref()?;
        Some((slug.to_owned(), one_line(name)))
    });
    named.collect()
}

impl App {
    /// `false` while the host is out of reach.
    pub(super) fn open_files(&mut self) -> bool {
        if let Some(why) = self.out_of_reach() {
            self.flash(why.into());
            return false;
        }
        self.lists = HostLists::default();
        self.file_picker.open(&self.lists.files);
        true
    }

    /// Whether `key` is an `@` that starts a word, which goes into the box and opens the
    /// file picker over it. Where plugins reach the box, one of them completes it there.
    pub(super) fn starts_mention(&mut self, key: KeyEvent) -> bool {
        if self.elsewhere.is_none() {
            return false;
        }
        let is_typed = key.code == KeyCode::Char(MENTION)
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if !is_typed || !self.input_focused() || self.out_of_reach().is_some() {
            return false;
        }
        let buffer = &self.input_box.buffer;
        let before = &buffer.value()[..buffer.cursor_byte()];
        if !before.is_empty() && !before.ends_with(char::is_whitespace) {
            return false;
        }
        self.type_in(&MENTION.to_string());
        self.open_files();
        self.lists.is_mention = true;
        true
    }

    fn type_in(&mut self, text: &str) {
        if let InputAction::Changed = self.input_box.handle_paste(text) {
            self.input_changed(InputWriter::Anyone);
        }
    }

    pub(super) fn ends_mention(&mut self, key: KeyEvent) -> bool {
        let ends = key.code == KeyCode::Char(MENTION_END) && self.lists.is_mention;
        if ends {
            self.leave_files();
            self.type_in(&MENTION_END.to_string());
        }
        ends
    }

    /// Closes the file picker without a pick. What was typed in it goes behind the `@`, as
    /// it may have been no file at all.
    pub(super) fn leave_files(&mut self) {
        let typed = self.file_picker.query().map(str::to_owned);
        self.file_picker.close();
        if let Some(typed) = typed.filter(|_| self.lists.is_mention) {
            self.type_in(&typed);
        }
    }

    /// What a pick of `path` puts in the box. For a mention it takes the place of the `@`.
    pub(super) fn picked(&mut self, path: String) -> String {
        if !self.lists.is_mention {
            return path;
        }
        let buffer = &mut self.input_box.buffer;
        if buffer.value()[..buffer.cursor_byte()].ends_with(MENTION) {
            buffer.remove_char();
        }
        format!("{path}{MENTION_END}")
    }

    /// The host asks its providers itself, since the plan is on its login. The tab shows
    /// each answer as it comes and waits for none.
    pub(super) fn refresh_usage(&mut self) {
        let over = self.is_over().then(|| self.why_over());
        match over.or_else(|| self.out_of_reach()) {
            Some(why) => self.flash(why.into()),
            None => self.queue.read_quota(),
        }
    }

    /// Takes in what the host found and asks for what the file picker needs next, ahead of
    /// its tick. It draws what `files` has, so nothing here owes a frame but a refusal.
    pub(super) fn tick_files(&mut self) -> Dirty {
        let lists = &mut self.lists;
        let Some(query) = self.file_picker.query().map(str::to_owned) else {
            lists.found = Asked::default();
            return Dirty::NO;
        };
        // An answer to what was typed before would put its best match on top.
        let is_new = lists.searched.as_ref() != Some(&query);
        let answer = match is_new {
            true => None,
            false => lists.found.answer(),
        };
        let refusal = match answer {
            None => None,
            Some(Ok(found)) if found.complete && found.paths.is_empty() && query.is_empty() => {
                Some(NOTHING_TO_PICK_MSG.to_owned())
            }
            Some(Ok(FoundFiles { paths, complete })) => {
                lists.again_at = (!complete).then(|| Instant::now() + ASKS_AGAIN_AFTER);
                lists.files.publish(paths, complete);
                self.file_picker.answered();
                None
            }
            Some(Err(why)) => Some(why),
        };
        if let Some(why) = refusal {
            self.leave_files();
            self.flash(why);
            return Dirty::YES;
        }
        let lists = &mut self.lists;
        let is_due = lists.again_at.is_some_and(|at| at <= Instant::now());
        if !is_new && !is_due {
            return Dirty::NO;
        }
        if is_new {
            self.file_picker.asked();
        }
        lists.again_at = None;
        lists.searched = Some(query.clone());
        let search = FileSearch {
            cwd: self.state.session.cwd.clone().into(),
            query,
        };
        let reply = lists.found.ask();
        self.pending_actions
            .push(Action::ListFiles { search, reply });
        Dirty::NO
    }
}
