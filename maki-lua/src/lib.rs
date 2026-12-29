#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod agent_autocmd;
mod api;
mod background;
pub mod chunks;
mod compact;
pub mod docs;
pub mod docs_render;
mod error;
pub(crate) mod grammar;
mod hook;
mod jobs;
pub mod key;
mod key_lint;
pub mod language;
mod loader;
mod pack;
pub(crate) mod plugin_permissions;
mod runtime;
pub mod session_snapshot;

pub use api::action::ActionInfo;
pub use api::agent::{MCP_HINT, UNDECLARED_REACH, UNPAID_REACH_ERR};
pub use api::keymap::{
    CursorShape, CursorStyle, InputMode, InputSnapshot, KeybindTicket, KeymapEntry, KeymapReader,
    KeymapSnapshot,
};
pub use api::net::set_allowed_private_hosts;
pub use api::options::{OptionSpec, OptionType, PluginOptionSpecs};
pub use api::pack::{Declared, PackOp};
pub use api::provider::fetch_provider_usage;
pub use api::session::SessionSnapshotFn;
pub use api::tool::{INERT_WITH_MUTABLE_PATH_ERR, INERT_WITH_SCOPES_ERR, PERMISSION_SHAPE_ERR};
pub use api::ui::calls::CallReply;
pub use api::ui::float::{OpenedFloat, WinEventTx};
pub use api::ui::layout::{Documents, search_text};
pub use api::ui::marks::{
    Decoration, InputRule, InputRulesReader, Mark, PatternRule, Reveal, VirtTextPos,
};
pub use api::ui::syntax::{SyntaxDoc, SyntaxEdit, SyntaxIndex, SyntaxInput, SyntaxRule};
pub use api::ui::wire::{Routed, UiTarget, changed_lines, snapshot_line, styled_line};
pub use api::util::command::{
    Anchor, Axis, Border, BuiltinAction, ChatItem, ChatItemStatus, Dimension, Edge, FloatConfig,
    FloatConfigPatch, HintEntry, HintReader, HintSnapshot, InputDecorate, InputEdit, InputMarks,
    InputRequest, InputSubmit, LuaCommandInfo, LuaCommandReader, LuaCommandSnapshot, ModelRequest,
    NO_UI_ERR, PlanActionOutcome, PlanFormRow, PlanMenu, PlanRequest, PlanRowAction, SegmentEntry,
    SessionRequest, Split, TaskRequest, TextEdit, TitlePos, UiAction, UiReply, WinCommand,
    WinEvent, WinView,
};
pub use docs::{DocKind, FnDoc, ModuleDoc, ParamDoc, api_docs};
pub use error::PluginError;
pub use grammar::GRAMMAR_THREAD_NAME;
pub use jobs::set_shell_preference;
pub use key::{Key, PASTE, RESERVED_KEYS, is_reserved};
pub use key_lint::KEY_WARNING;
pub use loader::{
    EventHandle, InitFiles, PERMISSION_NAME_WARNING, PluginHost, SKIPPED_PLUGIN_WARNING,
};
pub use maki_agent::SessionEndReason;
pub use maki_protocol::BufId;
pub use pack::{
    DeleteTarget, DiscoveredPackage, Discovery, InstallReport, Interaction, MANAGED_GROUP, Origin,
    PackCommand, PackContext, PackPlan, PackPreparation, PackReport, PlannedOp, UpdateOptions,
    UpdateTarget, apply_pack_plan, approvals_path, discover, discover_installed, install_declared,
    installed_names, lockfile_path, prepare_pack_command, sanitize_message, site_dir,
};
pub use plugin_permissions::{
    Missing, Permission, PluginPermissions, PluginReach, Requested, SENDS_PROMPT,
};
pub use runtime::{
    KILL_GRACE, MAX_INFLIGHT_TOOLS, MoveOutcome, PLAN_FORM_SLOT_DEADLINE,
    PLAN_ROW_HANDLER_DEADLINE, RestoreItem, RestoreReason, SLICE_WARN, WARM_TOOL_CAP,
};
pub use session_snapshot::{SessionQueueSnapshot, SessionSnapshot};

#[allow(clippy::disallowed_methods)]
pub mod test_support {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use tokio::sync::mpsc::unbounded_channel;

    pub use crate::api::autocmd::content_omitted_message;
    pub use crate::api::card::FINISHED_MARK;
    use crate::api::keymap::{BufScope, InputMode, KeymapStore, KeymapWriter, SetOpts};
    pub use crate::api::ui::buf::buf_id;
    use crate::api::ui::calls;
    use crate::api::ui::wire::UiTarget;
    use crate::api::util::command::{
        HintEntries, HintReader, HintWriter, LuaCommandInfo, LuaCommandReader, LuaCommandWriter,
        SegmentEntry,
    };
    pub use crate::api::util::dispatch::MAX_HOOK_DEPTH;
    use crate::key::Key;
    pub use crate::language::{
        BUILT_IN_ERR, BUILTIN_SHIPS_ERR, GRAMMAR_NEEDS_RUN_ERR, GRAMMAR_NOT_FOUND_ERR,
        LANG_NOT_FOUND_ERR, NAME_BOUND_ERR,
    };
    use crate::loader::bundled_plugin;
    pub use crate::plugin_permissions::PERMISSION_DENIED;
    pub use crate::runtime::layer_skipped_message;
    use crate::runtime::{LoadChunk, LoadContext, MoveRequest, Request};
    use crate::{
        CallReply, EventHandle, KeybindTicket, KeymapReader, PluginError, PluginHost,
        PluginPermissions, SessionEndReason,
    };
    use maki_agent::SharedBuf;
    use maki_providers::plugin::DeclAuthority;
    use maki_storage::id::MakiId;
    use serde::de::DeserializeOwned;
    use serde_json::{Map, Value};
    use tokio::runtime::Runtime;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    /// How [`load_source_as_bundled`] runs its source. The default is a
    /// trusted plugin with no options.
    pub struct BundledLoad<'a> {
        pub permissions: PluginPermissions,
        pub opts: Map<String, Value>,
        /// Bundled plugins whose modules the source may `require` besides
        /// its own and `lib`, for specs sharing another plugin's helpers.
        pub also_requires: &'a [&'a str],
    }

    impl Default for BundledLoad<'_> {
        fn default() -> Self {
            Self {
                permissions: PluginPermissions::trusted(),
                opts: Map::new(),
                also_requires: &[],
            }
        }
    }

    /// Runs `source` as bundled plugin `name`, so it can `require` that
    /// plugin's own modules. The one way a test runs a bundled plugin's code,
    /// its spec or its `init.lua` behind stubs. Only tests get to skip the
    /// manifest and still hold built-in authority, so this stays out of
    /// [`PluginHost`]'s own API.
    pub fn load_source_as_bundled(
        host: &PluginHost,
        name: &str,
        source: &str,
        load: BundledLoad,
    ) -> Result<(), PluginError> {
        let also_requires = load
            .also_requires
            .iter()
            .map(|plugin| {
                bundled_plugin(plugin).ok_or_else(|| PluginError::UnknownPlugin {
                    plugin: (*plugin).to_owned(),
                })
            })
            .collect::<Result<_, _>>()?;
        host.send_load(
            Arc::from(name),
            vec![LoadChunk::new(name, source)],
            LoadContext {
                authority: DeclAuthority::Bundled,
                opts: Arc::new(load.opts),
                also_requires,
                ..LoadContext::plain(None, load.permissions)
            },
        )
    }

    /// A call for a test that plays the UI: the future resolves with what
    /// the reply is sent.
    pub fn call_reply<T: DeserializeOwned + Send + 'static>()
    -> (CallReply<T>, impl Future<Output = Result<T, &'static str>>) {
        calls::open(UiTarget::Every, None)
    }

    /// The runtime [`crate::PluginHost::start`] puts a host on, for the sync
    /// side of a test to drive futures with.
    pub fn runtime() -> &'static Runtime {
        &crate::loader::HOST_RUNTIME
    }

    /// The host's answer on {reply}, for the sync side of a test. `None` once
    /// {limit} passed or the host dropped the reply.
    pub fn wait_reply<T>(reply: oneshot::Receiver<T>, limit: Duration) -> Option<T> {
        runtime()
            .block_on(async { timeout(limit, reply).await })
            .ok()?
            .ok()
    }

    /// The next item on {events}, for the sync side of a test. `None` once
    /// {limit} passed or every sender is gone.
    pub fn wait_next<T>(events: &mut UnboundedReceiver<T>, limit: Duration) -> Option<T> {
        runtime()
            .block_on(async { timeout(limit, events.recv()).await })
            .ok()
            .flatten()
    }

    pub struct LuaCommandWriterHandle(LuaCommandWriter);

    impl LuaCommandWriterHandle {
        pub fn publish(&self, commands: Vec<LuaCommandInfo>) {
            self.0.publish(commands);
        }
    }

    pub fn lua_command_writer_pair() -> (LuaCommandWriterHandle, LuaCommandReader) {
        let (writer, reader) = LuaCommandWriter::new();
        (LuaCommandWriterHandle(writer), reader)
    }

    /// Stands in for the Lua thread publishing a plugin's status hints.
    pub struct HintWriterHandle(HintWriter);

    impl HintWriterHandle {
        pub fn publish(&self, entries: HintEntries, segments: Vec<SegmentEntry>) {
            self.0.publish(entries, segments);
        }
    }

    pub fn hint_writer_pair() -> (HintWriterHandle, HintReader) {
        let (writer, reader) = HintWriter::new();
        (HintWriterHandle(writer), reader)
    }

    /// Observes which requests an [`EventHandle`] sends, without a
    /// running plugin host.
    pub struct RequestProbe(Mutex<UnboundedReceiver<Request>>);

    impl RequestProbe {
        /// Next request as `(kind, clicks)`: `"click"` carries no clicks,
        /// `"click_fallback"` and `"restore"` carry their restore item's.
        pub fn try_recv(&self) -> Option<(&'static str, Vec<usize>)> {
            Some(match self.0.lock().unwrap().try_recv().ok()? {
                Request::ClickTool { fallback: None, .. } => ("click", Vec::new()),
                Request::ClickTool {
                    fallback: Some(fb), ..
                } => ("click_fallback", fb.item.clicks),
                Request::RestoreToolAsync { item, .. } => ("restore", item.clicks),
                _ => ("other", Vec::new()),
            })
        }

        /// Next dispatched slash command as `(command, args, depth)`, skipping
        /// other requests.
        pub fn try_recv_command(&self) -> Option<(String, String, u8)> {
            while let Ok(req) = self.0.lock().unwrap().try_recv() {
                if let Request::RunCommand {
                    command,
                    args,
                    depth,
                    ..
                } = req
                {
                    return Some((command.to_string(), args, depth));
                }
            }
            None
        }

        /// Next key handed to a plugin binding, skipping other requests. The
        /// chat input fires an autocmd of its own on every keystroke, so a
        /// test that types cannot tell a dispatched binding from an announced
        /// edit without this.
        pub fn try_recv_keybind(&self) -> Option<Key> {
            self.try_recv_ticket().map(|ticket| ticket.key())
        }

        /// [`Self::try_recv_keybind`] with the whole ticket, for a test that
        /// plays the Lua thread and reports the handler done.
        pub fn try_recv_ticket(&self) -> Option<KeybindTicket> {
            while let Ok(req) = self.0.lock().unwrap().try_recv() {
                if let Request::RunKeybindCallback { ticket } = req {
                    return Some(ticket);
                }
            }
            None
        }

        /// Next queued restore item, skipping other requests.
        pub fn try_recv_restore_item(&self) -> Option<crate::RestoreItem> {
            while let Ok(req) = self.0.lock().unwrap().try_recv() {
                if let Request::RestoreToolAsync { item, .. } = req {
                    return Some(item);
                }
            }
            None
        }

        /// Next fired autocmd as `(event, data)`, skipping other requests.
        pub fn try_recv_autocmd(&self) -> Option<(String, Value)> {
            while let Ok(req) = self.0.lock().unwrap().try_recv() {
                if let Request::FireAutocmd { event, data, .. } = req {
                    return Some((event, data));
                }
            }
            None
        }

        /// Next `SessionEnd` request as the session being left behind and why.
        pub fn try_recv_end_session(&self) -> Option<(MakiId, SessionEndReason)> {
            while let Ok(req) = self.0.lock().unwrap().try_recv() {
                if let Request::EndSession(end) = req {
                    return Some((end.session, end.reason));
                }
            }
            None
        }
    }

    /// Fires {event} with {data} as given, for a payload no
    /// [`crate::agent_autocmd::HostEvent`] carries. Kept off [`EventHandle`]
    /// on purpose: host code would have to import it from `test_support`,
    /// which makes an unclassified event easy to catch in review.
    pub fn fire_autocmd(handle: &EventHandle, event: &str, data: Value) {
        let _ = handle.tx.send(Request::FireAutocmd {
            event: event.to_owned(),
            data,
            message: None,
            session: None,
        });
    }

    pub fn probed_event_handle() -> (EventHandle, RequestProbe) {
        let (tx, rx) = unbounded_channel();
        (
            EventHandle::probed_for_test(tx),
            RequestProbe(Mutex::new(rx)),
        )
    }

    /// Observes which calls an [`EventHandle`] asks to move.
    pub struct MoveProbe(UnboundedReceiver<MoveRequest>);

    impl MoveProbe {
        /// Next request as `(chat, call id)`.
        pub fn try_recv(&mut self) -> Option<(Option<MakiId>, String)> {
            let request = self.0.try_recv().ok()?;
            Some((request.chat, request.tool_use_id))
        }
    }

    pub fn move_probed_event_handle() -> (EventHandle, MoveProbe) {
        let (moves, rx) = unbounded_channel();
        let mut handle = EventHandle::disconnected_for_test();
        handle.moves = moves;
        (handle, MoveProbe(rx))
    }

    /// [`probed_event_handle`] for a host with a plugin layering the plan
    /// form, the one case the UI has to ask a chain before it draws.
    pub fn probed_event_handle_layering_plan_form() -> (EventHandle, RequestProbe) {
        let (handle, probe) = probed_event_handle();
        (handle.layering(&[crate::api::slot::PLAN_FORM_SLOT]), probe)
    }

    /// Switches {reader}'s mode the way `maki.ui.set_mode` would.
    pub fn set_mode(reader: &KeymapReader, mode: InputMode) {
        reader.mode.set(mode);
    }

    /// One binding for [`keymap_reader_from`], global when `buffer` is `None`.
    pub struct TestBinding<'a> {
        pub plugin: &'a str,
        pub modes: &'a [InputMode],
        pub key: Key,
        pub buffer: Option<&'a Arc<SharedBuf>>,
    }

    /// Publishes {binds}, set in order, so a later one shadows an earlier one
    /// in its scope the way a later `maki.keymap.set` would.
    pub fn keymap_reader_from(binds: &[TestBinding]) -> KeymapReader {
        let lua = mlua::Lua::new();
        let mut store = KeymapStore::new();
        for bind in binds {
            let callback = lua
                .create_registry_value(lua.create_function(|_, ()| Ok(())).unwrap())
                .unwrap();
            store.set(
                bind.key,
                bind.modes,
                callback,
                Arc::from(bind.plugin),
                PluginPermissions::trusted(),
                SetOpts {
                    buffer: bind.buffer.map(BufScope::new),
                    ..Default::default()
                },
            );
        }
        let (writer, reader) = KeymapWriter::new();
        writer.publish(store.snapshot_entries());
        reader
    }
}
