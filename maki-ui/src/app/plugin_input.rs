//! How the plugins of this process read, write and send the input box, and hear of it.

use std::mem;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent};
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{InputDecorate, InputEdit, InputMarks, InputSnapshot, InputSubmit, PluginReach};
use ratatui::layout::Rect;

use super::App;
use super::next::STILL_OPENING_MSG;
use super::send::{PaletteKey, Sending, UNKNOWN_WRITER};
use super::typeahead::{InputAt, Sight};
use crate::components::Action;
use crate::repaint::Dirty;
use crate::text_buffer::RuleSet;

pub(crate) const INPUT_NOT_LIVE_ERR: &str =
    "the chat input is not on screen, so it cannot be edited";
pub(crate) const STALE_VERSION_ERR: &str = "input changed since version";
pub(super) const SUBMIT_NOT_LIVE_ERR: &str =
    "Enter would not reach the chat input right now, so it cannot be sent";
pub(super) const NOTHING_TO_SEND_ERR: &str = "the chat input is empty, so there is nothing to send";
pub(super) const NO_COMMAND_MATCHED_ERR: &str =
    "the command palette is open but matches no command, so nothing was sent";

/// Who has moved the chat input since the last tick, and the buffer version
/// that writer left behind.
///
/// `InputChanged` names a plugin only when that plugin was the frame's sole
/// writer. Handlers ignore their own writes, so a frame that also carried a
/// keystroke or another plugin's edit has to reach them unlabelled, or they
/// drop a change they can never see again.
///
/// The version is what holds that rule up without every path to the value
/// having to remember this type exists. Submit, history recall, `$EDITOR` and
/// the rest write the whole value without passing through
/// [`App::input_changed`], and each of them bumps the buffer's version, which
/// strands the name on a value that is gone instead of pinning it on their
/// write.
///
/// A caret the user moved sets no writer at all: only an edit passes through
/// [`App::input_changed`], so a cursor-only frame is reported unlabelled,
/// which is what the rule already says about a change nobody claimed.
#[derive(Default)]
pub(super) enum InputWriter {
    #[default]
    Untouched,
    Plugin(Arc<str>, u64),
    /// The user, or two writers in one frame: nobody may ignore this one.
    Anyone,
}

impl InputWriter {
    fn merge(self, next: Self) -> Self {
        match (self, next) {
            (Self::Untouched, next) => next,
            (Self::Plugin(name, _), Self::Plugin(next_name, version)) if name == next_name => {
                Self::Plugin(name, version)
            }
            _ => Self::Anyone,
        }
    }

    fn into_source(self, current_version: u64) -> Option<Arc<str>> {
        match self {
            Self::Plugin(name, version) if version == current_version => Some(name),
            _ => None,
        }
    }
}

impl App {
    /// What `maki.ui.input` hands to Lua: text and offsets only. The terminal
    /// cell the caret sits in has no answer for half the modes the UI can be
    /// in, and the line and column the cursor is on are a slice of the two
    /// fields below, which Lua can take for itself.
    pub(crate) fn input_snapshot(&self) -> serde_json::Value {
        serde_json::json!(self.snapshot_input())
    }

    pub(super) fn snapshot_input(&self) -> InputSnapshot {
        let buffer = &self.input_box.buffer;
        InputSnapshot {
            session_id: self.state.id.to_string(),
            text: buffer.value().to_owned(),
            cursor: buffer.cursor_byte(),
            anchor: buffer.anchor(),
            version: buffer.version(),
        }
    }

    /// Refuses an edit the input has moved on from: another tab now focused,
    /// a version the edit cannot be mapped forward from (any older one when
    /// it is strict), or a range the value has outgrown. See
    /// [`InputBox::apply_edits`]. Answers the version and the cursor the edit
    /// left, which the caller cannot work out for itself when its own version
    /// was stale.
    ///
    /// The version cannot stand in for the session check. The counter is per
    /// buffer and every buffer starts at 0, so two tabs typed in about as much
    /// collide.
    ///
    /// An input the user cannot see is refused too, or the text would be sent
    /// later without ever having been seen. {area} is the terminal the answer
    /// is worked out against, see [`App::input_live`] for what hides the box.
    ///
    /// The Lua side already checked `input`. The plugin joins the writers of
    /// the text it changes, see [`written_refusal`].
    pub(crate) fn apply_input_edit(
        &mut self,
        edit: InputEdit,
        area: Rect,
    ) -> Result<serde_json::Value, String> {
        self.check_input_session(&edit.session_id)?;
        if !self.input_live(area) {
            return Err(INPUT_NOT_LIVE_ERR.to_string());
        }
        if edit.strict {
            self.check_input_version(edit.version)?;
        }
        let plugin = edit
            .caller
            .owner()
            .map_or_else(|| Arc::from(UNKNOWN_WRITER), Arc::clone);
        let marks = edit.marks.map(|marks| (&*plugin, marks));
        let cursor = self.write_for(&edit.caller, |app| {
            app.input_box
                .apply_edits(edit.version, edit.edits, edit.cursor, edit.anchor, marks)
        })?;
        let version = self.input_box.buffer.version();
        self.input_changed(InputWriter::Plugin(plugin, version));
        Ok(serde_json::json!({ "version": version, "cursor": cursor }))
    }

    /// Places a plugin's marks with the same session guard as an edit. An
    /// input the user cannot see is fine here, since marks never reach the
    /// model. Answers the version the marks were mapped to.
    pub(crate) fn decorate_input(
        &mut self,
        req: InputDecorate,
    ) -> Result<serde_json::Value, String> {
        self.check_input_session(&req.session_id)?;
        let InputMarks { ns, marks } = req.marks;
        self.input_box
            .set_marks(req.version, &req.plugin, &ns, marks)?;
        Ok(serde_json::json!({ "version": self.input_box.buffer.version() }))
    }

    /// The drafts parked in other chats hold marks too, and would bring them
    /// back on the next switch.
    pub(crate) fn clear_plugin_marks(&mut self, plugin: &str) {
        self.input_box.clear_plugin_marks(plugin);
        for chat in &mut self.chats {
            chat.draft.clear_plugin_marks(plugin);
        }
    }

    /// Runs the same code as a typed Enter, so a plugin can never send
    /// something Enter would have handled another way. The `\` continuation
    /// is the one part left out, because the plugin asked to send.
    ///
    /// An edit gets moved past the typing since its version, but a send does
    /// not. That would send text the plugin never planned against and the user
    /// may not have read yet. An empty input still goes out while a login
    /// retry is pending, because Enter sends the retry then.
    ///
    /// The plugin gets no further than its own grants would take it: a
    /// command is held to what `maki.api.run_command` lets it run, and a send
    /// to [`Sending::refusal`]. The plugins that wrote the text are held to
    /// what an Enter holds them to, see [`written_refusal`]. A refused send
    /// leaves the input as it was.
    pub(crate) fn submit_input(
        &mut self,
        req: InputSubmit,
        area: Rect,
    ) -> Result<Vec<Action>, String> {
        self.check_input_session(&req.session_id)?;
        if !self.input_live(area) || !self.input_focused() {
            return Err(SUBMIT_NOT_LIVE_ERR.to_string());
        }
        self.check_input_version(req.version)?;
        // What stands in the box is for a session that is yet to come.
        if self.is_awaiting_next() {
            return Err(STILL_OPENING_MSG.to_owned());
        }
        let sight = Sight::default();
        let caller = Some(&req.caller);
        match self.dispatch_command_palette(KeyEvent::from(KeyCode::Enter), sight, caller) {
            PaletteKey::Handled => return Ok(self.take_actions()),
            PaletteKey::Swallowed => return Err(NO_COMMAND_MATCHED_ERR.to_string()),
            PaletteKey::Refused(refusal) => return Err(refusal),
            PaletteKey::Passthrough => {}
        }
        let sending = self.input_sending();
        if matches!(sending, Sending::Nothing) {
            return Err(NOTHING_TO_SEND_ERR.to_string());
        }
        self.send_input(sending, sight, caller)?;
        Ok(self.take_actions())
    }

    /// Runs {write} for {writer}, who joins the writers of the text when it
    /// changed.
    pub(super) fn write_for<T>(
        &mut self,
        writer: &PluginReach,
        write: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let before = self.input_box.buffer.version();
        let written = write(self);
        self.input_box.buffer.written_by(writer, before);
        written
    }

    fn check_input_version(&self, version: u64) -> Result<(), String> {
        let current = self.input_box.buffer.version();
        if version != current {
            return Err(format!(
                "{STALE_VERSION_ERR} {version} (it is now {current})"
            ));
        }
        Ok(())
    }

    fn check_input_session(&self, session_id: &str) -> Result<(), String> {
        let focused = self.state.id.to_string();
        if session_id != focused {
            return Err(format!(
                "input of session {session_id} is not focused (session {focused} is)"
            ));
        }
        Ok(())
    }

    pub(super) fn input_at(&self) -> InputAt {
        let buffer = &self.input_box.buffer;
        InputAt {
            version: buffer.version(),
            cursor: buffer.cursor_byte(),
            anchor: buffer.anchor(),
        }
    }

    /// The only path that can name a writer, see [`InputWriter`].
    pub(super) fn input_changed(&mut self, writer: InputWriter) {
        self.typed_on();
        self.input_writer = mem::take(&mut self.input_writer).merge(writer);
    }

    /// One event per frame at most, and only when the version, the caret or
    /// the selection changed, so holding a key down wakes a handler once and
    /// a frame that changed none of them leaves it asleep.
    ///
    /// A caret or a selection that moved on its own fires too, with
    /// `cursor_only` set. An input plugin anchored to what the caret is
    /// sitting in has no other way to learn it left: a popup on an `@`
    /// mention would stay up holding `<CR>` for a mention the user has
    /// arrowed out of.
    pub(super) fn tick_input_changed(&mut self) -> Dirty {
        let now = self.input_at();
        self.input_fired_this_frame = now != self.announced_input;
        if !self.input_fired_this_frame {
            self.input_writer = InputWriter::Untouched;
            return Dirty::NO;
        }
        let source = mem::take(&mut self.input_writer).into_source(now.version);
        let cursor_only = now.version == self.announced_input.version;
        self.fire_input_changed(source, cursor_only);
        Dirty::NO
    }

    /// Focus moving to another tab changes what `maki.ui.input` answers
    /// without anyone editing anything, so the tab taking focus republishes
    /// what it holds.
    ///
    /// It stays quiet only when this frame's own tick already said it: the
    /// switch is drained below the tick that opened the frame, so a tab whose
    /// draft that tick restored has already fired the value. Comparing
    /// against what was last announced cannot stand in for the latch. Every
    /// tab keeps its own record, so two tabs holding the same text - an empty
    /// one is the common case - would announce nothing, and handlers would go
    /// on acting on the text of the tab they came from while `maki.ui.input`
    /// already answers with this one's.
    ///
    /// It is never `cursor_only`: the whole input changed hands, so a handler
    /// that only watches the text has to see it.
    pub(crate) fn announce_input(&mut self) {
        self.input_writer = InputWriter::Untouched;
        if mem::take(&mut self.input_fired_this_frame) {
            return;
        }
        self.fire_input_changed(None, false);
    }

    fn fire_input_changed(&mut self, source: Option<Arc<str>>, cursor_only: bool) {
        let now = self.input_at();
        self.fire_session_event(HostEvent::InputChanged {
            text: self.input_box.buffer.value(),
            cursor: now.cursor,
            anchor: now.anchor,
            version: now.version,
            source: source.as_deref(),
            cursor_only,
        });
        self.announced_input = now;
        self.follow_word(cursor_only);
    }

    /// Rules hold for every session, so a background tab takes them up too
    /// and comes back to the front already matching them.
    pub(super) fn poll_input_rules(&mut self) -> Dirty {
        let plugin_rules = self.input_rules_reader.load_full();
        let dirty = self.input_rules.poll(Arc::clone(&plugin_rules));
        if dirty == Dirty::YES {
            self.input_box
                .buffer
                .set_rules(RuleSet::with_plugins(&plugin_rules));
        }
        dirty
    }
}
