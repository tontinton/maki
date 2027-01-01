//! The files behind Ctrl+S and for the popup of [`super::mention`], and what only the host of a session can ask its
//! providers: their models, and what is left of the quota.

use std::mem;
use std::time::{Duration, Instant};

use maki_agent::FileIndex;
use maki_protocol::{FileSearch, FoundFiles, Mention, SessionId};
use maki_storage::id::MakiId;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::App;
use super::host_windows::clean;
use super::mention::Popup;
use crate::components::{Action, Overlay, Reply};
use crate::repaint::Dirty;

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
    /// What the host found last, for the open file picker or the popup. Both narrow it at once
    /// as the user types, and the answer of the host takes its place.
    pub files: FileIndex,
    found: Asked<FoundFiles>,
    /// What `found` or the last answer is for.
    searched: Option<FileSearch>,
    /// The host has more by then, so the same question is worth asking again.
    again_at: Option<Instant>,
    pub popup: Option<Popup>,
    /// No frame had the row yet that went in last, so the next key is blind to it, see
    /// [`super::typeahead::Sight`].
    pub is_pick_unseen: bool,
    /// See [`Mention::client`] and [`Mention::nth`].
    client: String,
    pub nth: u32,
}

impl Default for HostLists {
    fn default() -> Self {
        Self {
            files: FileIndex::detached(""),
            found: Asked::default(),
            searched: None,
            again_at: None,
            popup: None,
            is_pick_unseen: false,
            client: MakiId::generate().to_string(),
            nth: 0,
        }
    }
}

impl HostLists {
    /// The next question is about something else.
    pub(super) fn forget(&mut self) {
        self.files = FileIndex::detached("");
        self.found = Asked::default();
        self.searched = None;
        self.again_at = None;
    }

    fn take_in(&mut self, found: &mut FoundFiles) {
        let is_complete = found.complete && found.offers.as_ref().is_none_or(|it| it.complete);
        self.again_at = (!is_complete).then(|| Instant::now() + ASKS_AGAIN_AFTER);
        // A row is what a pick puts in, so it has to show all of that.
        let paths = mem::take(&mut found.paths);
        let paths = paths.iter().map(|path| clean(path)).collect();
        self.files.publish(paths, found.complete);
    }

    /// A tick has something to do for the popup soon.
    pub(super) fn is_pending(&self) -> bool {
        let popup = self.popup.as_ref();
        popup.is_some_and(|it| it.narrows_at.is_some() || self.again_at.is_some())
    }
}

impl App {
    /// `false` while the host is out of reach.
    pub(super) fn open_files(&mut self) -> bool {
        if let Some(why) = self.out_of_reach() {
            self.flash(why.into());
            return false;
        }
        self.close_popup();
        self.lists.forget();
        self.file_picker.open(&self.lists.files);
        true
    }

    /// Why the host can look nothing up now. A question it never gets would hold up a quit.
    pub(super) fn cannot_ask(&self) -> Option<&'static str> {
        let over = self.is_over().then(|| self.why_over());
        over.or_else(|| self.out_of_reach())
    }

    /// The host asks its providers itself, since the plan is on its login. The tab shows
    /// each answer as it comes and waits for none.
    pub(super) fn refresh_usage(&mut self) {
        match self.cannot_ask() {
            Some(why) => self.flash(why.into()),
            None => self.queue.tab.read_quota(),
        }
    }

    /// The same for the models. Without the host the picker has those it told last.
    pub(crate) fn look_for_models(&self) {
        if self.cannot_ask().is_none() {
            self.queue.tab.read_models();
        }
    }

    /// What the open file picker or the popup shows.
    fn wanted(&self) -> Option<FileSearch> {
        let (query, mention) = match (self.file_picker.query(), &self.lists.popup) {
            (Some(query), _) => (query, None),
            (None, Some(popup)) if !popup.is_off => {
                let mention = Mention {
                    session: SessionId(self.state.id.to_string()),
                    client: self.lists.client.clone(),
                    nth: popup.nth,
                    trigger: popup.word.trigger,
                    start: popup.word.start,
                };
                (popup.word.query.as_str(), Some(mention))
            }
            _ => return None,
        };
        Some(FileSearch {
            cwd: self.state.cwd.clone(),
            query: query.to_owned(),
            mention,
        })
    }

    /// Takes in what the host found and asks for what is needed next, ahead of the tick of the
    /// file picker. That one draws what `files` has, so nothing here owes it a frame but a
    /// refusal.
    pub(super) fn tick_files(&mut self) -> Dirty {
        let drawn = self.tick_popup();
        let Some(search) = self.wanted() else {
            self.lists.found = Asked::default();
            return drawn;
        };
        let is_popup = search.mention.is_some();
        let lists = &mut self.lists;
        // An answer to what was typed before would put its best match on top.
        let is_new = lists.searched.as_ref() != Some(&search);
        let answer = match is_new {
            true => None,
            false => lists.found.answer(),
        };
        let mut dirty = drawn;
        let refusal = match answer {
            None => None,
            // A word that completes nothing may be just that.
            Some(Err(_)) if is_popup => {
                self.close_popup();
                return Dirty::YES;
            }
            Some(Ok(mut found)) if is_popup => {
                lists.take_in(&mut found);
                self.popup_answered(found);
                dirty = Dirty::YES;
                None
            }
            Some(Ok(found))
                if found.complete && found.paths.is_empty() && search.query.is_empty() =>
            {
                Some(NOTHING_TO_PICK_MSG.to_owned())
            }
            Some(Ok(mut found)) => {
                lists.take_in(&mut found);
                self.file_picker.answered();
                None
            }
            Some(Err(why)) => Some(why),
        };
        if let Some(why) = refusal {
            self.file_picker.close();
            self.flash(why);
            return Dirty::YES;
        }
        let lists = &mut self.lists;
        let is_due = lists.again_at.is_some_and(|at| at <= Instant::now());
        if !is_new && !is_due {
            return dirty;
        }
        if is_new {
            self.file_picker.asked();
        }
        lists.again_at = None;
        lists.searched = Some(search.clone());
        let reply = lists.found.ask();
        self.actions.push(Action::ListFiles { search, reply });
        dirty
    }
}
