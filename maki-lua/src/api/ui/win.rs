use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use maki_agent::UiWaker;
use maki_agent::float::{Anchor, Border, FloatConfigPatch, Split, TitlePos};
use maki_agent::pick::{PickDid, PickList, RowId};
use maki_lua_macro::{lua_class, lua_fn};
use mlua::{AnyUserData, Lua, Result as LuaResult, Table};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::timeout;

use super::pick_list::Change;
use super::{parse_footer, try_parse_dimension};
use crate::api::util::command::{WinCommand, WinEvent};
use crate::api::util::convert::TableExt;
use crate::docs::{FnDoc, ParamDoc};

/// A window's command channel that also wakes the UI. The UI drains these on a
/// tick, so without the wake a popup redrawn on every keystroke would lag the
/// typing by up to a whole poll.
#[derive(Clone)]
pub(crate) struct WinSender {
    tx: UnboundedSender<WinCommand>,
    waker: Option<UiWaker>,
}

impl WinSender {
    pub fn new(tx: UnboundedSender<WinCommand>, waker: Option<UiWaker>) -> Self {
        Self { tx, waker }
    }

    /// False once the UI side has gone.
    pub fn send(&self, cmd: WinCommand) -> bool {
        let sent = self.tx.send(cmd).is_ok();
        if let Some(waker) = &self.waker {
            waker.wake();
        }
        sent
    }

    pub fn is_disconnected(&self) -> bool {
        self.tx.is_closed()
    }
}

/// All mutable state is atomic so every Lua method takes a shared
/// borrow and `recv` never needs to re-borrow mutably after waking.
/// mlua's userdata lock is exclusive even for shared borrows, so `recv`
/// additionally must not hold any borrow across its await; see below.
pub(crate) struct WinHandle {
    event_rx: Arc<AsyncMutex<UnboundedReceiver<WinEvent>>>,
    cmd_tx: WinSender,
    closed: AtomicBool,
    visible: AtomicBool,
    init_width: u16,
    init_height: u16,
    /// What a list has by now, to send only what changes. Empty for a window.
    list: Mutex<PickList>,
}

impl WinHandle {
    pub fn new(
        event_rx: UnboundedReceiver<WinEvent>,
        cmd_tx: WinSender,
        init_width: u16,
        init_height: u16,
        visible: bool,
    ) -> Self {
        Self {
            event_rx: Arc::new(AsyncMutex::new(event_rx)),
            cmd_tx,
            closed: AtomicBool::new(false),
            visible: AtomicBool::new(visible),
            init_width,
            init_height,
            list: Mutex::default(),
        }
    }

    /// The handle to a list, which has no size here and is always visible.
    pub fn of_list(
        event_rx: UnboundedReceiver<WinEvent>,
        cmd_tx: WinSender,
        list: PickList,
    ) -> Self {
        let mut handle = Self::new(event_rx, cmd_tx, 0, 0, true);
        handle.list = Mutex::new(list);
        handle
    }

    fn close(&self) {
        if self.closed.swap(true, Relaxed) {
            return;
        }
        self.cmd_tx.send(WinCommand::Close);
    }

    fn send(&self, cmd: WinCommand) {
        if !self.cmd_tx.send(cmd) {
            self.closed.store(true, Relaxed);
        }
    }
}

impl Drop for WinHandle {
    fn drop(&mut self) {
        self.close();
    }
}

fn tagged(lua: &Lua, ty: &str) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    tbl.set("type", ty)?;
    Ok(tbl)
}

fn row_table(lua: &Lua, row: RowId) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    tbl.set("key", row.key)?;
    tbl.set("nth", row.nth)?;
    Ok(tbl)
}

fn event_table(lua: &Lua, event: WinEvent) -> LuaResult<Table> {
    match event {
        WinEvent::Key { key } => {
            let tbl = tagged(lua, "key")?;
            tbl.set("key", key.notation())?;
            Ok(tbl)
        }
        WinEvent::Resize { width, height } => {
            let tbl = tagged(lua, "resize")?;
            tbl.set("width", width)?;
            tbl.set("height", height)?;
            Ok(tbl)
        }
        WinEvent::Paste { text } => {
            let tbl = tagged(lua, "paste")?;
            tbl.set("text", text)?;
            Ok(tbl)
        }
        WinEvent::Pick(PickDid::Key {
            key,
            row,
            query,
            text,
        }) => {
            let tbl = tagged(lua, "pick")?;
            tbl.set("key", key)?;
            tbl.set("row", row.map(|row| row_table(lua, row)).transpose()?)?;
            tbl.set("query", query)?;
            tbl.set("text", text)?;
            Ok(tbl)
        }
        WinEvent::Pick(PickDid::Moved { row }) => {
            let tbl = tagged(lua, "moved")?;
            tbl.set("row", row_table(lua, row)?)?;
            Ok(tbl)
        }
        WinEvent::Close => tagged(lua, "close"),
        WinEvent::Typed { event, .. } => event_table(lua, *event),
    }
}

/// `None` once nobody sends any more.
async fn next_event(events: &AsyncMutex<UnboundedReceiver<WinEvent>>) -> Option<WinEvent> {
    let mut events = events.lock().await;
    loop {
        match events.recv().await? {
            WinEvent::Typed { event, taken } => {
                if taken.send(()).is_ok() {
                    return Some(*event);
                }
            }
            event => return Some(event),
        }
    }
}

#[allow(non_upper_case_globals)]
const recv__doc: FnDoc = FnDoc {
    name: "recv",
    args: "{timeout_ms?}",
    desc: "Waits for the next event from this window. Call this in a loop to \
        build an interactive UI. Returns nil once the window is closed or the \
        channel disconnects. Pass {timeout_ms} to also get `{type=\"timeout\"}` \
        events so your plugin can animate while idle.\n\n\
        Event tables by type:\n\
        - `{type=\"key\", key}` -- keypress. {key} is in canonical \
        `maki.keymap` notation: `\"q\"`, `\"<CR>\"`, `\"<Esc>\"`, `\"<C-n>\"`, \
        `\"<S-Tab>\"`.\n\
        - `{type=\"resize\", width, height}` -- terminal was resized.\n\
        - `{type=\"paste\", text}` -- bracketed paste.\n\
        - `{type=\"close\"}` -- window was closed externally.\n\
        - `{type=\"pick\", key, row?, query, text?}` -- a key of a \
        `maki.ui.pick()` list acts. {row} is the `{key, nth}` of the row under \
        the cursor, nil when the filter leaves none. {query} is what the user \
        typed to filter, and {text} what they typed for a `prompt`.\n\
        - `{type=\"moved\", row}` -- the cursor of a list with `says_moves` \
        rests on another row.\n\
        - `{type=\"timeout\"}` -- no event arrived within {timeout_ms}.",
    params: &[ParamDoc {
        name: "{timeout_ms?}",
        ty: "integer",
        desc: "Max milliseconds to wait before a timeout event is returned.",
    }],
    returns: "(table|nil) Event table, or nil if the window has closed.",
    guard: None,
    value: false,
    example: "while true do\n  local ev = win:recv()\n  if not ev or ev.key == \"q\" then break end\n  if ev.type == \"key\" and ev.key == \"<Down>\" then\n    -- move cursor down\n  end\nend\nwin:close()",
};

// recv() blocks until the next event; recv(timeout_ms) additionally
// resolves to `{ type = "timeout" }` so plugins can animate.
//
// Registered by hand, not as a `#[lua_fn]` async method: an async method's
// userdata borrow is held across the await, and mlua's lock rejects ALL
// other borrows meanwhile (shared ones included), so any win call from
// another coroutine would fail while a recv is parked, which is
// virtually always for an event-loop plugin. Only the shared receiver is
// kept across the suspension.
fn win_extra<M: mlua::UserDataMethods<WinHandle>>(methods: &mut M) {
    methods.add_async_function(
        "recv",
        |lua, (ud, timeout_ms): (AnyUserData, Option<u64>)| async move {
            let rx = {
                let this = ud.borrow::<WinHandle>()?;
                if this.closed.load(Relaxed) {
                    return Ok(mlua::Value::Nil);
                }
                Arc::clone(&this.event_rx)
            };
            let next = next_event(&rx);
            let event = match timeout_ms {
                Some(ms) => match timeout(Duration::from_millis(ms), next).await {
                    Ok(res) => res,
                    Err(_) => return Ok(mlua::Value::Table(tagged(&lua, "timeout")?)),
                },
                None => next.await,
            };
            match event {
                Some(event) => {
                    if matches!(event, WinEvent::Close) {
                        ud.borrow::<WinHandle>()?.closed.store(true, Relaxed);
                    }
                    Ok(mlua::Value::Table(event_table(&lua, event)?))
                }
                None => {
                    ud.borrow::<WinHandle>()?.closed.store(true, Relaxed);
                    Ok(mlua::Value::Nil)
                }
            }
        },
    );
}

/// The options `open_win` and `set_config` read the same way. `row` and `col`
/// are left to the callers: `set_config` throws on a mistyped one, `open_win`
/// ignores it.
pub(crate) fn parse_config_patch(opts: &Table) -> FloatConfigPatch {
    FloatConfigPatch {
        title: opts.get("title").ok(),
        footer: parse_footer(opts).ok().filter(|footer| !footer.is_empty()),
        border: opts.get::<String>("border").ok().map(|s| Border::parse(&s)),
        title_pos: opts
            .get::<String>("title_pos")
            .ok()
            .map(|s| TitlePos::parse(&s)),
        anchor: opts.get::<String>("anchor").ok().map(|s| Anchor::parse(&s)),
        zindex: opts.get("zindex").ok(),
        cursor_line: opts.opt_bool("cursor_line"),
        reserved_top: opts.get("reserved_top").ok(),
        split: opts.get::<String>("split").ok().map(|s| Split::parse(&s)),
        order: opts.get("order").ok(),
        needs_input: opts.opt_bool("needs_input"),
        width: try_parse_dimension(opts, "width"),
        height: try_parse_dimension(opts, "height"),
        ..FloatConfigPatch::default()
    }
}

/// Updates the window layout on the fly. Only the fields you include in
/// {opts} are changed, everything else stays the same.
///
/// @param opts table Partial float config. Accepted fields:
///   - title (string): border title text.
///   - title_pos (string): title alignment, "left", "center", or "right".
///   - footer (table): key-hint pairs `{{key, label}, ...}` shown in the bottom border.
///   - border (string): "rounded", "single", "double", or "none".
///   - anchor (string): corner origin, "NW", "NE", "SW", "SE", or "input_caret".
///   - width (integer|string): new width; integer or "N%".
///   - height (integer|string): new height; integer or "N%".
///   - zindex (integer): stacking order.
///   - cursor_line (boolean): highlight the focused row.
///   - reserved_top (integer): how many of the first lines of the buffer stay in place while the rest scrolls.
///   - split (string): edge docking, "above", "below", "left", "right", "panel", or "".
///   - order (integer): paint order among split windows.
///   - needs_input (boolean): whether the window means the session needs user input.
/// @return
/// @example
/// win:set_config({ title = "Updated!", width = "80%" })
#[lua_fn]
fn set_config(_lua: &Lua, this: &WinHandle, opts: Table) -> LuaResult<()> {
    if this.closed.load(Relaxed) {
        return Ok(());
    }
    // A missing key leaves the window where it is. Lua has no way to say
    // "clear this back to the centre", since a table cannot hold a nil.
    let patch = FloatConfigPatch {
        row: opts.opt::<i16>("row")?.map(Some),
        col: opts.opt::<i16>("col")?.map(Some),
        ..parse_config_patch(&opts)
    };
    this.send(WinCommand::SetConfig(patch));
    Ok(())
}

/// Moves the highlighted cursor line to {row} (1-indexed). Only has a
/// visible effect when the window was opened with `cursor_line = true`.
///
/// {row} is a line of the buffer, like `ev.row` of a click and `buf:len()`. If
/// it takes several rows on screen, all of them are highlighted.
///
/// @param row integer Target line of the buffer, 1-indexed.
/// @return
/// @example
/// win:set_cursor(3) -- highlight the third line
#[lua_fn]
fn set_cursor(_lua: &Lua, this: &WinHandle, row: usize) -> LuaResult<()> {
    if this.closed.load(Relaxed) {
        return Ok(());
    }
    this.send(WinCommand::SetCursor(row.saturating_sub(1)));
    Ok(())
}

/// Changes a list that `maki.ui.pick()` opened. What you leave out stays as it
/// is, and only what differs from the open list is sent, so pass all rows even
/// if few of them changed. The user keeps the typed text and the cursor.
///
/// @param opts table `title`, `footer`, `notice`, `rows` and `cursor`, as in
///   `maki.ui.pick()`. `cursor` counts only while the user has neither moved nor
///   typed.
/// @return
/// @example
/// win:set_pick({ rows = { { key = "a", label = "alpha" } }, notice = "" })
#[lua_fn]
fn set_pick(_lua: &Lua, this: &WinHandle, opts: Table) -> LuaResult<()> {
    if this.closed.load(Relaxed) {
        return Ok(());
    }
    let change = Change::parse(&opts)?;
    let mut list = this.list.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(patch) = change.apply(&mut list) {
        this.send(WinCommand::Pick(patch));
    }
    Ok(())
}

/// Closes the window and frees its resources. Safe to call more than
/// once. The window also closes automatically when the handle is
/// garbage collected.
///
/// @return
/// @example
/// win:close()
#[lua_fn]
fn close(_lua: &Lua, this: &WinHandle) -> LuaResult<()> {
    this.close();
    Ok(())
}

/// Returns true if the window is still alive (not closed). Useful for
/// checking before sending commands.
///
/// @return (boolean) true if open.
/// @example
/// if win:is_open() then
///   win:set_config({ title = "still here" })
/// end
#[lua_fn]
fn is_open(_lua: &Lua, this: &WinHandle) -> LuaResult<bool> {
    if !this.closed.load(Relaxed) && this.cmd_tx.is_disconnected() {
        this.closed.store(true, Relaxed);
    }
    Ok(!this.closed.load(Relaxed))
}

/// Makes the window visible again after it was hidden with `hide()`.
///
/// @return
/// @example
/// win:show()
#[lua_fn]
fn show(_lua: &Lua, this: &WinHandle) -> LuaResult<()> {
    if this.closed.load(Relaxed) {
        return Ok(());
    }
    this.visible.store(true, Relaxed);
    this.send(WinCommand::SetVisible(true));
    Ok(())
}

/// Hides the window without closing it. The window keeps its state
/// and buffer contents. Call `show()` to bring it back.
///
/// A hidden window of any kind takes no space, draws nothing and claims no
/// keys. It still accepts commands and reports events.
///
/// @return
/// @example
/// win:hide()
/// -- do some work...
/// win:show()
#[lua_fn]
fn hide(_lua: &Lua, this: &WinHandle) -> LuaResult<()> {
    if this.closed.load(Relaxed) {
        return Ok(());
    }
    this.visible.store(false, Relaxed);
    this.send(WinCommand::SetVisible(false));
    Ok(())
}

/// Returns true if the window is both open and visible (not hidden).
///
/// @return (boolean) true if visible.
#[lua_fn]
fn is_visible(_lua: &Lua, this: &WinHandle) -> LuaResult<bool> {
    if !this.closed.load(Relaxed) && this.cmd_tx.is_disconnected() {
        this.closed.store(true, Relaxed);
    }
    Ok(this.visible.load(Relaxed) && !this.closed.load(Relaxed))
}

fn win_fields<F: mlua::UserDataFields<WinHandle>>(fields: &mut F) {
    fields.add_field_method_get("width", |_, this| Ok(this.init_width));
    fields.add_field_method_get("height", |_, this| Ok(this.init_height));
    fields.add_field_method_get("visible", |_, this| Ok(this.visible.load(Relaxed)));
}

lua_class! {
    /// Handle to a floating or split window, or to a list. You get one from
    /// `maki.ui.open_win()` or `maki.ui.pick()`. Use `recv()` in a loop to handle keyboard
    /// input, and call `close()` when done.
    ///
    /// Fields: `width`, `height` (initial content dimensions in columns/rows),
    /// `visible` (current visibility).
    ///
    /// ```lua
    /// local win = maki.ui.open_win(buf, { title = "Demo" })
    /// while true do
    ///   local ev = win:recv()
    ///   if not ev or ev.key == "q" then break end
    /// end
    /// win:close()
    /// ```
    "maki.ui.Win" => WinHandle, DOCS [manual recv, set_config, set_cursor, set_pick, close, is_open, show, hide, is_visible] fields win_fields, extra win_extra
}

#[cfg(test)]
mod tests {
    use maki_agent::float::FloatConfig;
    use maki_agent::pick::PickPatch;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::task::{LocalSet, spawn_local, yield_now};

    use super::*;
    use crate::key::Key;

    const NOT_WOKEN: &str = "a command the UI only reads on a tick has to wake it";

    fn make_channels() -> (
        UnboundedSender<WinEvent>,
        UnboundedReceiver<WinCommand>,
        WinHandle,
    ) {
        let (event_tx, event_rx) = unbounded_channel::<WinEvent>();
        let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
        let handle = WinHandle::new(event_rx, WinSender::new(cmd_tx, None), 80, 24, true);
        (event_tx, cmd_rx, handle)
    }

    #[test]
    fn close_is_idempotent_including_drop() {
        let (_event_tx, mut cmd_rx, handle) = make_channels();
        handle.close();
        assert!(handle.closed.load(Relaxed));
        handle.close();
        drop(handle);
        assert!(matches!(cmd_rx.try_recv(), Ok(WinCommand::Close)));
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn drop_auto_closes() {
        let (_event_tx, mut cmd_rx, handle) = make_channels();
        drop(handle);
        assert!(matches!(cmd_rx.try_recv(), Ok(WinCommand::Close)));
    }

    #[test]
    fn close_does_not_panic_when_receiver_dropped() {
        let (event_tx, event_rx) = unbounded_channel::<WinEvent>();
        let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
        let handle = WinHandle::new(event_rx, WinSender::new(cmd_tx, None), 80, 24, true);
        drop(cmd_rx);
        handle.close();
        assert!(handle.closed.load(Relaxed));
        drop(event_tx);
    }

    #[test]
    fn every_command_wakes_the_ui_once_until_it_looks() {
        let (_event_tx, event_rx) = unbounded_channel::<WinEvent>();
        let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
        let waker = UiWaker::default();
        let handle = WinHandle::new(
            event_rx,
            WinSender::new(cmd_tx, Some(waker.clone())),
            80,
            24,
            true,
        );

        handle.send(WinCommand::SetVisible(false));
        handle.send(WinCommand::SetVisible(true));
        assert!(waker.take_wake(), "{NOT_WOKEN}");
        assert!(!waker.take_wake(), "two commands are one frame");
        assert_eq!(cmd_rx.len(), 2);

        handle.close();
        assert!(waker.take_wake(), "{NOT_WOKEN}");
    }

    #[test]
    fn send_detects_disconnect() {
        let (_event_tx, cmd_rx, handle) = make_channels();
        drop(cmd_rx);
        assert!(!handle.closed.load(Relaxed));
        handle.send(WinCommand::SetVisible(true));
        assert!(handle.closed.load(Relaxed));
    }

    #[tokio::test]
    async fn recv_timeout_returns_timeout_event() {
        let lua = mlua::Lua::new();
        let (_event_tx, _cmd_rx, handle) = make_channels();
        lua.globals().set("win", handle).unwrap();
        let ty: String = lua
            .load("return win:recv(5).type")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(ty, "timeout");
    }

    #[tokio::test]
    async fn recv_timeout_delivers_pending_event() {
        let lua = mlua::Lua::new();
        let (event_tx, _cmd_rx, handle) = make_channels();
        event_tx
            .send(WinEvent::Key {
                key: Key::parse("<CR>").unwrap(),
            })
            .unwrap();
        lua.globals().set("win", handle).unwrap();
        let got: String = lua
            .load("local ev = win:recv(1000) return ev.type .. ':' .. ev.key")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(got, "key:<CR>");
    }

    /// A client was told that the first key went elsewhere.
    #[tokio::test]
    async fn recv_reports_what_it_reads_and_leaves_out_what_nobody_waits_for() {
        let lua = mlua::Lua::new();
        let (event_tx, _cmd_rx, handle) = make_channels();
        let type_key = |lhs: &str| {
            let (taken, receipt) = unbounded_channel();
            let key = Key::parse(lhs).unwrap();
            let event = Box::new(WinEvent::Key { key });
            event_tx.send(WinEvent::Typed { event, taken }).unwrap();
            receipt
        };
        drop(type_key("a"));
        let mut receipt = type_key("b");
        lua.globals().set("win", handle).unwrap();
        assert!(receipt.is_empty());
        let read: String = lua
            .load("return win:recv().key")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(read, "b");
        assert_eq!(receipt.recv().await, Some(()));
    }

    #[tokio::test]
    async fn win_methods_work_while_recv_is_parked() {
        let lua = mlua::Lua::new();
        let (event_tx, mut cmd_rx, handle) = make_channels();
        lua.globals().set("win", handle).unwrap();
        LocalSet::new()
            .run_until(async {
                let recv_task = spawn_local(
                    lua.load("return win:recv(5000).type")
                        .eval_async::<String>(),
                );
                for _ in 0..10 {
                    yield_now().await;
                }
                lua.load("win:set_cursor(3)").exec_async().await.unwrap();
                event_tx
                    .send(WinEvent::Key {
                        key: Key::parse("x").unwrap(),
                    })
                    .unwrap();
                assert_eq!(recv_task.await.unwrap().unwrap(), "key");
            })
            .await;
        assert!(matches!(cmd_rx.try_recv(), Ok(WinCommand::SetCursor(2))));
    }

    const PICKED: &str = "return ev.key .. ev.row.key .. ev.row.nth .. ev.query .. ev.text";

    fn picked_row() -> RowId {
        RowId {
            key: "b".into(),
            nth: 1,
        }
    }

    fn pressed(row: Option<RowId>, text: Option<&str>) -> PickDid {
        PickDid::Key {
            key: "<C-r>".into(),
            row,
            query: "q".into(),
            text: text.map(Into::into),
        }
    }

    #[test_case(pressed(Some(picked_row()), Some("new")), PICKED, "<C-r>b1qnew" ; "a_key_with_all_it_is_about")]
    #[test_case(pressed(None, None), "return ev.type .. tostring(ev.row or ev.text)", "picknil" ; "a_key_without_a_row")]
    #[test_case(PickDid::Moved { row: picked_row() }, "return ev.type .. ev.row.key .. ev.row.nth", "movedb1" ; "a_move")]
    #[tokio::test]
    async fn recv_tells_what_the_user_did_in_a_list(did: PickDid, read: &str, expected: &str) {
        let lua = mlua::Lua::new();
        let (event_tx, _cmd_rx, handle) = make_channels();
        event_tx.send(WinEvent::Pick(did)).unwrap();
        lua.globals().set("win", handle).unwrap();
        let got: String = lua
            .load(format!("local ev = win:recv() {read}"))
            .eval_async()
            .await
            .unwrap();
        assert_eq!(got, expected);
    }

    #[test]
    fn set_pick_says_nothing_twice() {
        let lua = mlua::Lua::new();
        let (_event_tx, mut cmd_rx, handle) = make_channels();
        lua.globals().set("win", handle).unwrap();
        for _ in 0..2 {
            lua.load("win:set_pick({ title = \"t\", notice = \"\" })")
                .exec()
                .unwrap();
        }
        let expected = PickPatch {
            title: Some("t".into()),
            ..PickPatch::default()
        };
        assert!(matches!(cmd_rx.try_recv(), Ok(WinCommand::Pick(patch)) if patch == expected));
        assert!(cmd_rx.is_empty());
    }

    #[test]
    fn set_config_without_needs_input_keeps_flag() {
        let lua = mlua::Lua::new();
        let (_event_tx, mut cmd_rx, handle) = make_channels();
        lua.globals().set("win", handle).unwrap();
        lua.load("win:set_config({ title = \"t\" })")
            .exec()
            .unwrap();
        let Ok(WinCommand::SetConfig(patch)) = cmd_rx.try_recv() else {
            panic!("expected SetConfig command");
        };
        assert_eq!(
            patch.needs_input, None,
            "absent key must not touch the flag"
        );
        let mut cfg = FloatConfig {
            needs_input: true,
            ..FloatConfig::default()
        };
        cfg.apply_patch(patch);
        assert!(cfg.needs_input, "patch without the key must keep the flag");
    }

    #[test]
    fn set_config_with_needs_input_false_clears_flag() {
        let lua = mlua::Lua::new();
        let (_event_tx, mut cmd_rx, handle) = make_channels();
        lua.globals().set("win", handle).unwrap();
        lua.load("win:set_config({ needs_input = false })")
            .exec()
            .unwrap();
        let Ok(WinCommand::SetConfig(patch)) = cmd_rx.try_recv() else {
            panic!("expected SetConfig command");
        };
        assert_eq!(patch.needs_input, Some(false));
    }
}
