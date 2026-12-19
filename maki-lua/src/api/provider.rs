use std::collections::HashMap;
use std::fmt::Display;
use std::io::{self, IsTerminal, Write};
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use maki_agent::cancel::CancelToken;
use maki_lua_macro::{lua_fn, lua_table};
use maki_providers::plugin::{self, AccountHook, Hook, ProviderDecl, ProviderHooks, Registration};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{AgentError, LoginPage, LoginSite, LoginUi};
use maki_storage::StateDir;
use maki_storage::auth::{
    delete_plugin_auth, load_plugin_auth_async, lock_credentials_async, save_plugin_auth,
};
use maki_storage::stdin;
use mlua::{
    Function, Lua, LuaSerdeExt, LuaString, MetaMethod, MultiValue, RegistryKey,
    Result as LuaResult, Table, UserData, UserDataMethods, Value as LuaValue,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::api::Owner;
use crate::api::net::{self, NetError, ResponseData};
use crate::api::util::command::{UiAction, ui_json_roundtrip};
use crate::api::util::convert::{TableExt, json_to_lua, lua_to_json, lua_to_json_within};
use crate::api::util::pair::{Pair, try_pair};
use crate::plugin_permissions::{NetEgress, OwnedSlugs, Permission, PluginPermissions};
use crate::runtime::{DeferredCallback, Request, host_senders};

/// How long the host waits for a hook that runs between turns. Generous,
/// because an auth hook may be talking to an identity provider, but bounded:
/// a plugin that never answers must not park the model behind it forever.
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);
/// The budget for hooks that sit between the user and their first token.
/// Anything slower here is felt as latency on every single request.
const REQUEST_HOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// The backstop for hooks that fetch from the provider's own origin
/// (`list_models`, `fetch_usage`). Their requests already stop on a dead
/// server through connect and stall bounds, so this only has to catch a
/// runaway plugin, not a slow link: a catalogue that is still arriving, or a
/// fallback after a stalled call, must get to finish.
const SIDE_CALL_HOOK_TIMEOUT: Duration = Duration::from_secs(300);

const AUTH: &str = "auth";
const LIST_MODELS: &str = "list_models";
const BUILD_BODY: &str = "build_body";
const MAP_ERROR: &str = "map_error";
const FETCH_USAGE: &str = "fetch_usage";
const LOGIN: &str = "login";
const LOGOUT: &str = "logout";
const PRINT: &str = "print";
const PROMPT: &str = "prompt";
const OPEN_URL: &str = "open_url";
const LABEL: &str = "label";
const NO_PASTE: &str = "the login was given up before anything was pasted";

const SLUG: &str = "slug";
const BASE_URL: &str = "base_url";
const HEADERS: &str = "headers";
const GET_JSON: &str = "get_json";
const HTTP_OK: u16 = 200;
const HTTP_SCHEME: &str = "http://";
const HTTPS_SCHEME: &str = "https://";
const PATH_PREFIX: char = '/';
const NO_ORIGIN: &str = "the provider has no origin to resolve a path against";

const BODY_FIELD: &str = "body";
const MODEL_FIELD: &str = "model";
const STATUS_FIELD: &str = "status";
const MESSAGE_FIELD: &str = "message";

const REGISTER: &str = "maki.provider.register";
const HTTP_ERROR: &str = "maki.provider.http_error";
const NO_NET_HOSTS: &str = "declare the hosts this provider talks to as `net_hosts` under \
     `[permissions]` in plugin.toml before registering";
const API_KEY_ENV_NEEDS_ENV: &str = "`api_key_env` reads the environment, which needs `env = true` \
     under `[permissions]` in plugin.toml";
const SECRET_MASK: char = '*';

/// One plugin-supplied provider callback, named the way the registry names it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum HookSlot {
    Auth,
    ListModels,
    BuildBody,
    MapError,
    FetchUsage,
    Login,
    Logout,
}

/// Everything that differs between hooks, one row each, so adding a hook is a
/// row and a call site rather than a branch anywhere in the bridge.
struct SlotSpec {
    /// The key the plugin writes the function under.
    name: &'static str,
    /// Payload fields handed over as positional arguments after `ctx`, in
    /// order. Whatever the payload holds beyond them arrives as a trailing
    /// table, so the Lua signature an author writes does not have to track the
    /// wire shape.
    positional: &'static [&'static str],
    /// Whether `ctx` can also talk to the terminal.
    terminal: bool,
    /// The payload field the answer is a *refinement* of, when the hook edits
    /// something maki handed it rather than producing something new.
    ///
    /// A JSON null crosses into Lua as a nil, and a nil key is an absent key,
    /// so a layer that never touched a null-valued field would otherwise
    /// delete it on the way back. Naming the original here is what lets
    /// [`lua_to_json_within`] put it back. Deleting a key holding a real value
    /// still works, which is the only thing a hook could have meant by it.
    refines: Option<&'static str>,
}

impl HookSlot {
    /// Every slot, so the Lua entry names live in exactly one table: the one
    /// [`Self::spec`] holds.
    const ALL: [Self; 7] = [
        Self::Auth,
        Self::ListModels,
        Self::BuildBody,
        Self::MapError,
        Self::FetchUsage,
        Self::Login,
        Self::Logout,
    ];

    const fn spec(self) -> SlotSpec {
        match self {
            Self::Auth => SlotSpec {
                name: AUTH,
                positional: &[],
                terminal: false,
                refines: None,
            },
            Self::ListModels => SlotSpec {
                name: LIST_MODELS,
                positional: &[],
                terminal: false,
                refines: None,
            },
            Self::BuildBody => SlotSpec {
                name: BUILD_BODY,
                positional: &[BODY_FIELD, MODEL_FIELD],
                terminal: false,
                refines: Some(BODY_FIELD),
            },
            Self::MapError => SlotSpec {
                name: MAP_ERROR,
                positional: &[STATUS_FIELD, MESSAGE_FIELD],
                terminal: false,
                refines: None,
            },
            Self::FetchUsage => SlotSpec {
                name: FETCH_USAGE,
                positional: &[],
                terminal: false,
                refines: None,
            },
            Self::Login => SlotSpec {
                name: LOGIN,
                positional: &[],
                terminal: true,
                refines: None,
            },
            Self::Logout => SlotSpec {
                name: LOGOUT,
                positional: &[],
                terminal: true,
                refines: None,
            },
        }
    }
}

/// The Lua functions one registration handed over, plus the way back to the
/// thread that may call them.
///
/// Held by `Arc` from every hook the registration produced, so a call that
/// started before an unload finishes against the functions it started with:
/// the plugin's environment goes away, these registry entries do not.
pub struct LuaHookKeys {
    plugin: Arc<str>,
    slug: String,
    keys: HashMap<HookSlot, RegistryKey>,
    /// The registering plugin's reach, which `ctx.get_json` goes out under.
    egress: NetEgress,
    requests: UnboundedSender<Request>,
    release: UnboundedSender<DeferredCallback>,
}

impl Drop for LuaHookKeys {
    /// A registry key may only be released on the Lua thread, and this drop
    /// runs wherever the last hook handle happened to die. The defer queue is
    /// the existing way back there; a callback handed over already cancelled is
    /// the dispatcher's path for releasing a key without running it.
    fn drop(&mut self) {
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        for (_, func) in std::mem::take(&mut self.keys) {
            let _ = self.release.send(DeferredCallback {
                func,
                delay: Duration::ZERO,
                plugin: Arc::clone(&self.plugin),
                cancel: cancelled.clone(),
                ceiling: None,
            });
        }
    }
}

/// One hook, as the registry sees it: input in, output out, both checked by the
/// compiler against the slot's declared pair.
pub struct LuaHook<In, Out> {
    keys: Arc<LuaHookKeys>,
    slot: HookSlot,
    /// How long to wait for an answer, or `None` for the hooks that wait on a
    /// person rather than on a server.
    timeout: Option<Duration>,
    _types: PhantomData<fn(In) -> Out>,
}

impl<In, Out> Hook<In, Out> for LuaHook<In, Out>
where
    In: Serialize + Send + 'static,
    Out: DeserializeOwned + Send + 'static,
{
    fn call(&self, input: In) -> BoxFuture<'_, Result<Out, AgentError>> {
        Box::pin(async move {
            let payload = serde_json::to_value(input)?;
            self.ask(payload, None).await
        })
    }
}

/// A `login` or `logout`, which takes the way to the user rather than data.
struct LuaAccountHook(LuaHook<(), ()>);

impl Hook<Arc<dyn LoginUi>, ()> for LuaAccountHook {
    fn call(&self, ui: Arc<dyn LoginUi>) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(self.0.ask(Value::Null, Some(ui)))
    }
}

impl<In, Out> LuaHook<In, Out>
where
    Out: DeserializeOwned + Send + 'static,
{
    /// One call over the bridge. `ui` reaches the user, for the hooks that
    /// talk to one.
    async fn ask(&self, payload: Value, ui: Option<Arc<dyn LoginUi>>) -> Result<Out, AgentError> {
        let (reply, answer) = oneshot::channel();
        // Fires when this future goes, answered or not: a caller that timed
        // out or was cancelled takes the hook down with it.
        let (_abandon, cancel) = CancelToken::new();
        self.keys
            .requests
            .send(Request::CallProviderHook {
                hook: Arc::clone(&self.keys),
                slot: self.slot,
                payload,
                cancel,
                deadline: self.timeout.map(|limit| Instant::now() + limit),
                ui,
                answer: Box::new(move |lua, returned| {
                    let _ = reply.send(
                        returned
                            .map_err(HookFailure::Broken)
                            .and_then(|returned| decode::<Out>(lua, returned)),
                    );
                }),
            })
            .map_err(|_| AgentError::Channel)?;
        let answered = async { answer.await.map_err(|_| AgentError::Channel) };
        let value = match self.timeout {
            Some(limit) => timeout(limit, answered)
                .await
                .unwrap_or_else(|_| Err(self.timed_out(limit)))?,
            None => answered.await?,
        };
        value.map_err(|failure| match failure {
            HookFailure::Reported(error) => error,
            HookFailure::Broken(message) => AgentError::Config {
                message: format!(
                    "provider '{}': {:?} hook failed: {message}",
                    self.keys.slug, self.slot
                ),
            },
        })
    }
}

/// What a hook call hands back, on the Lua thread: decodes the hook's return
/// value into the type the caller asked for and sends it off.
pub(crate) type HookAnswer = Box<dyn FnOnce(&Lua, Result<HookReturn, String>) + Send>;

/// What a hook answered, still on the Lua side of the bridge.
pub(crate) enum HookReturn {
    /// A return value, still a Lua value, plus the JSON it refines when the
    /// slot hands a document to the hook and expects it back.
    Value {
        value: LuaValue,
        template: Option<Value>,
    },
    /// The hook returned a [`ProviderError`] second.
    Failed(AgentError),
}

#[derive(Debug)]
enum HookFailure {
    /// The hook raised, or returned something we cannot decode. It becomes a
    /// config error, so it is loud and never looks like success.
    Broken(String),
    /// The hook failed on purpose. Its error goes through untouched, so
    /// retries and `retry_after` work the same as for a native provider.
    Reported(AgentError),
}

/// Opaque to Lua: a hook only gets it from `http_error` and hands it back.
struct ProviderError(AgentError);

impl UserData for ProviderError {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.to_string()));
    }
}

/// Decoded straight into `Out` while it is still a Lua value, because only the
/// target type knows whether an empty table is an empty list or an empty
/// object. A detour through JSON has to guess, and a guess of `{}` fails every
/// hook that returns a list that happens to be empty.
///
/// A returned document is the exception: it is refined against the one that
/// went in, which is what keeps the fields the hook never touched.
fn decode<Out: DeserializeOwned>(lua: &Lua, returned: HookReturn) -> Result<Out, HookFailure> {
    let (value, template) = match returned {
        HookReturn::Value { value, template } => (value, template),
        HookReturn::Failed(error) => return Err(HookFailure::Reported(error)),
    };
    match &template {
        Some(template) => lua_to_json_within(lua, &value, template)
            .map_err(|e| e.to_string())
            .and_then(|json| serde_json::from_value(json).map_err(|e| e.to_string())),
        None => lua.from_value(value).map_err(|e| e.to_string()),
    }
    .map_err(HookFailure::Broken)
}

impl<In, Out> LuaHook<In, Out> {
    fn timed_out(&self, limit: Duration) -> AgentError {
        AgentError::Config {
            message: format!(
                "provider '{}': {:?} hook did not answer within {}s",
                self.keys.slug,
                self.slot,
                limit.as_secs()
            ),
        }
    }
}

/// The one place a hook handle is made. `In` and `Out` come from the field it
/// is assigned to, so the registry's idea of a hook's shape and the bridge's
/// are the same idea.
fn hook<In, Out>(
    keys: &Arc<LuaHookKeys>,
    slot: HookSlot,
    timeout: Option<Duration>,
) -> Option<Arc<dyn Hook<In, Out>>>
where
    In: Serialize + Send + 'static,
    Out: DeserializeOwned + Send + 'static,
{
    keys.keys.contains_key(&slot).then(|| {
        Arc::new(LuaHook {
            keys: Arc::clone(keys),
            slot,
            timeout,
            _types: PhantomData,
        }) as Arc<dyn Hook<In, Out>>
    })
}

/// A `login` or `logout` hook, which waits on a person, so it has no
/// deadline.
fn account_hook(keys: &Arc<LuaHookKeys>, slot: HookSlot) -> Option<AccountHook> {
    keys.keys.contains_key(&slot).then(|| {
        let hook = LuaHook {
            keys: Arc::clone(keys),
            slot,
            timeout: None,
            _types: PhantomData,
        };
        Arc::new(LuaAccountHook(hook)) as AccountHook
    })
}

/// Runs one hook call on the Lua thread, under the scope its caller set up:
/// JSON in, Lua arguments, the Lua return value back out for [`decode`].
///
/// Any hook can fail with `return nil, err` where `err` is a [`ProviderError`].
/// Only our own userdata counts there. A plain string beside a nil means what
/// it always meant: the nil is the answer.
pub(crate) async fn run_hook(
    lua: &Lua,
    keys: &LuaHookKeys,
    slot: HookSlot,
    payload: Value,
    ui: Option<Arc<dyn LoginUi>>,
) -> Result<HookReturn, String> {
    let Some(key) = keys.keys.get(&slot) else {
        return Err(format!("no lua function is registered for {slot:?}"));
    };
    let func: Function = lua.registry_value(key).map_err(|e| e.to_string())?;
    let spec = slot.spec();
    let template = spec.refines.and_then(|field| payload.get(field).cloned());
    let args = call_args(lua, keys, spec, payload, ui).map_err(|e| e.to_string())?;
    let (value, second) = func
        .call_async::<(LuaValue, LuaValue)>(args)
        .await
        .map_err(|e| e.to_string())?;
    if let LuaValue::UserData(reported) = second
        && let Ok(ProviderError(error)) = reported.take::<ProviderError>()
    {
        return Ok(HookReturn::Failed(error));
    }
    Ok(HookReturn::Value { value, template })
}

/// Only a slot that talks to the user gets `ui`, whatever its caller passed.
fn call_args(
    lua: &Lua,
    keys: &LuaHookKeys,
    spec: SlotSpec,
    payload: Value,
    ui: Option<Arc<dyn LoginUi>>,
) -> LuaResult<MultiValue> {
    let ui = ui.filter(|_| spec.terminal);
    let mut args = vec![LuaValue::Table(hook_ctx(lua, keys, ui)?)];
    match payload {
        Value::Null => {}
        Value::Object(mut fields) if !spec.positional.is_empty() => {
            for name in spec.positional {
                let field = fields.remove(*name).unwrap_or(Value::Null);
                args.push(json_to_lua(lua, &field)?);
            }
            args.push(json_to_lua(lua, &Value::Object(fields))?);
        }
        other => args.push(json_to_lua(lua, &other)?),
    }
    Ok(MultiValue::from_vec(args))
}

/// The `ctx` every hook is handed first, read when the call starts: the origin
/// and headers a request to the slug would carry right now, and a GET that
/// sends exactly those.
fn hook_ctx(lua: &Lua, keys: &LuaHookKeys, ui: Option<Arc<dyn LoginUi>>) -> LuaResult<Table> {
    let ctx = lua.create_table()?;
    if let Some(ui) = ui {
        add_user_io(lua, &ctx, ui)?;
    }
    let base_url = plugin::effective_base_url(&keys.slug);
    let headers: Vec<(String, String)> = plugin::resolved_auth(&keys.slug)
        .map(|auth| {
            auth.headers()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    ctx.set(SLUG, keys.slug.as_str())?;
    ctx.set(BASE_URL, base_url.as_deref())?;
    ctx.set(HEADERS, lua.create_table_from(headers.clone())?)?;
    ctx.set(
        GET_JSON,
        get_json(lua, base_url, headers, keys.egress.clone())?,
    )?;
    Ok(ctx)
}

/// `ctx.get_json(target)`. Either way `target` resolves, it goes out under the
/// plugin's own reach, so an absolute url is no wider a door than
/// `maki.net.request`.
fn get_json(
    lua: &Lua,
    base_url: Option<String>,
    headers: Vec<(String, String)>,
    egress: NetEgress,
) -> LuaResult<Function> {
    lua.create_async_function(move |lua, target: String| {
        let url = target_url(base_url.as_deref(), &target);
        let (headers, egress) = (headers.clone(), egress.clone());
        async move {
            let fetched = match url? {
                Some(url) => fetch_json(&url, headers, egress).await,
                None => Err(AgentError::Config {
                    message: format!("{GET_JSON} {target}: {NO_ORIGIN}"),
                }),
            };
            match fetched {
                Ok(value) => Ok((json_to_lua(&lua, &value)?, None)),
                Err(error) => Ok((LuaValue::Nil, Some(ProviderError(error)))),
            }
        }
    })
}

/// An absolute http(s) url as is, a path appended to the origin, which is
/// `None` when there is none. Anything else would glue a bare name onto the
/// origin's last segment, so it is refused as the programmer error it is.
fn target_url(base_url: Option<&str>, target: &str) -> LuaResult<Option<String>> {
    if target.starts_with(HTTP_SCHEME) || target.starts_with(HTTPS_SCHEME) {
        return Ok(Some(target.to_owned()));
    }
    if target.starts_with(PATH_PREFIX) {
        return Ok(base_url.map(|base_url| format!("{base_url}{target}")));
    }
    Err(mlua::Error::runtime(format!(
        "{GET_JSON}: '{target}' is neither a path starting with `/` nor an http(s) url"
    )))
}

/// A 200 decoded, and every failure classified the way the codec's own
/// requests classify theirs, so a hook can hand it straight back.
async fn fetch_json(
    url: &str,
    headers: Vec<(String, String)>,
    egress: NetEgress,
) -> Result<Value, AgentError> {
    let ResponseData {
        body,
        status,
        headers,
        ..
    } = net::provider_get(url, headers, egress)
        .await
        .map_err(|error| match error {
            NetError::Transport(error) | NetError::Read(error) => AgentError::from(error),
            NetError::Refused(message) => AgentError::Config {
                message: format!("{GET_JSON} {url}: {message}"),
            },
        })?;
    if status != HTTP_OK {
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        return Err(AgentError::from_parts(
            status,
            header,
            String::from_utf8_lossy(&body).into_owned(),
        ));
    }
    Ok(serde_json::from_slice(&body)?)
}

/// What a login or logout adds to `ctx`, through `ui`. At a terminal that is
/// stdio, as the retired subprocess providers had by inheriting it. Anywhere
/// else stdout is the client's wire, so `print` only says, `open_url` shows
/// the client a page it can paste back on, and `prompt` reads that paste.
fn add_user_io(lua: &Lua, ctx: &Table, ui: Arc<dyn LoginUi>) -> LuaResult<()> {
    if ui.site() == LoginSite::Terminal {
        return add_stdio(lua, ctx);
    }
    let says = Arc::clone(&ui);
    ctx.set(
        PRINT,
        lua.create_function(move |_, text: String| {
            says.say(&text);
            Ok(())
        })?,
    )?;
    let shows = Arc::clone(&ui);
    ctx.set(
        OPEN_URL,
        lua.create_function(move |_, url: String| -> LuaResult<Pair<bool>> {
            shows.show(LoginPage {
                url,
                code: None,
                paste: true,
            });
            Ok((Some(true), None))
        })?,
    )?;
    ctx.set(
        PROMPT,
        lua.create_async_function(move |_, opts: Table| {
            let ui = Arc::clone(&ui);
            async move {
                let label: String = opts.get(LABEL).unwrap_or_default();
                ui.say(&label);
                let pasted: Pair<String> = match ui.paste().await {
                    Some(line) => (Some(line.trim_end().to_owned()), None),
                    None => (None, Some(NO_PASTE.to_owned())),
                };
                Ok(pasted)
            }
        })?,
    )
}

/// What `ctx` reads and writes at `maki auth login`'s terminal.
fn add_stdio(lua: &Lua, ctx: &Table) -> LuaResult<()> {
    ctx.set(
        PRINT,
        lua.create_function(|_, text: String| {
            println!("{text}");
            Ok(())
        })?,
    )?;
    ctx.set(
        PROMPT,
        lua.create_async_function(|_, opts: Table| async move {
            let label: String = opts.get(LABEL).unwrap_or_default();
            let secret = opts.opt::<bool>("secret")?.unwrap_or(false);
            Ok(read_answer(&label, secret).await)
        })?,
    )?;
    ctx.set(
        OPEN_URL,
        lua.create_function(|_, url: String| -> LuaResult<Pair<bool>> {
            try_pair!(maki_providers::open_url(&url));
            Ok((Some(true), None))
        })?,
    )
}

/// Reads one line of an answer from the terminal. The read yields, so a slow
/// typist does not trip the 5s watchdog.
///
/// A typed secret is read with the terminal in raw mode so the characters
/// never reach the scrollback, and echoed as mask characters so there is still
/// feedback that a key landed. Raw mode is given back whatever the read did. A
/// piped secret is read as a line, from the same buffer as every other answer.
async fn read_answer(label: &str, secret: bool) -> Pair<String> {
    print!("{label}");
    if io::stdout().flush().is_err() {
        return (None, Some("cannot write to the terminal".to_owned()));
    }
    if !secret || !io::stdin().is_terminal() {
        return match stdin::read_line().await {
            Ok(line) => (Some(line.unwrap_or_default().trim_end().to_owned()), None),
            Err(e) => (None, Some(e.to_string())),
        };
    }
    let answer = match RawMode::enable() {
        Ok(_raw) => read_masked().await,
        Err(e) => return (None, Some(e.to_string())),
    };
    println!();
    answer
}

/// Raw mode until dropped, so a prompt dropped mid-answer still gives the
/// terminal back.
struct RawMode;

impl RawMode {
    fn enable() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Key events rather than raw bytes, so an accented letter, a paste and a
/// backspace each count as whole characters.
async fn read_masked() -> Pair<String> {
    let mut keys = EventStream::new();
    let mut answer = String::new();
    while let Some(event) = keys.next().await {
        let key = match event {
            Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => key,
            Ok(_) => continue,
            Err(e) => return (None, Some(e.to_string())),
        };
        match key.code {
            KeyCode::Enter => break,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return (None, Some("cancelled".to_owned()));
            }
            KeyCode::Backspace => {
                if answer.pop().is_some() {
                    print!("\u{8} \u{8}");
                }
            }
            KeyCode::Char(c) => {
                answer.push(c);
                print!("{SECRET_MASK}");
            }
            _ => continue,
        }
        let _ = io::stdout().flush();
    }
    (Some(answer), None)
}

fn owned(slugs: &OwnedSlugs, slug: &str) -> LuaResult<()> {
    if slugs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|owned| owned == slug)
    {
        return Ok(());
    }
    Err(mlua::Error::runtime(format!(
        "maki.provider.auth: '{slug}' is not a provider this plugin registered"
    )))
}

/// Whether this package was granted {slug}: the manifest lists it under
/// `providers` and the install approval covers it. Kept from maki 0.6.3,
/// where multi-provider packages called it to skip the ones the user did not
/// select; it now answers from the same list.
///
/// @param slug string Provider name.
/// @return boolean
#[lua_fn]
fn is_selected(_lua: &Lua, #[ctx] owner: crate::api::Owner, slug: String) -> LuaResult<bool> {
    Ok(owner.granted_providers.contains(&slug))
}

/// The provider's own usage limits, the data behind `/usage`. A limit carries
/// a provider label, a used percentage, its reset time in epoch milliseconds
/// and a free-form detail. `plan` and `by_model_today` come back when the
/// provider reports them.
///
/// With a UI attached the answer comes from a live session using that slug,
/// the instance `/usage` reads, so a key rotated after a 429 is the one
/// reported. Headless drivers build a fresh provider from the slug instead,
/// which starts at the first key.
///
/// A provider with no usage endpoint answers nil and an error, as does a
/// failed fetch. The call fetches live data, so a plugin that polls should
/// space its calls out.
///
/// @param slug string Provider name, such as `"zai"`.
/// @return (table|nil, string|nil) Usage, or nil and an error string.
/// @example
/// local usage, err = maki.provider.usage("zai")
/// if usage then
///   for _, limit in ipairs(usage.limits or {}) do
///     maki.log.info(limit.label .. " " .. tostring(limit.percentage) .. "%")
///   end
/// end
#[lua_fn]
async fn usage(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    slug: String,
) -> LuaResult<Pair<LuaValue>> {
    if let Some(tx) = tx.as_ref() {
        return ui_json_roundtrip(&lua, Some(tx), |reply_tx| UiAction::ProviderUsage {
            slug: slug.clone(),
            reply_tx,
        })
        .await;
    }
    let lookup = slug.clone();
    let provider = try_pair!(
        maki_storage::blocking(move || {
            maki_providers::provider::provider_for_slug(
                &lookup,
                maki_providers::Timeouts::default(),
            )
        })
        .await
        .map_err(|e| e.user_message())
    );
    let value = try_pair!(fetch_provider_usage(provider.as_ref(), &slug).await);
    Ok((Some(json_to_lua(&lua, &value)?), None))
}

/// The one usage fetch, with the same error mapping and JSON shape whether it
/// answers a headless call, a UI roundtrip or a test host.
pub fn fetch_provider_usage<'a>(
    provider: &'a dyn Provider,
    slug: &'a str,
) -> BoxFuture<'a, Result<Value, String>> {
    Box::pin(async move {
        let usage = provider
            .fetch_usage()
            .await
            .map_err(|e| e.user_message())?
            .ok_or_else(|| format!("{slug} does not report usage"))?;
        usage_value(&usage)
    })
}

fn usage_value(usage: &maki_providers::ProviderUsage) -> Result<Value, String> {
    serde_json::to_value(usage).map_err(|e| e.to_string())
}

/// Register a provider this plugin implements. Its models are addressed as
/// `<slug>/<model>` and appear in the model picker and in `/model`.
///
/// Call it at the top level of the plugin file, since registration only works
/// while the plugin loads. The plugin needs a non-empty `net_hosts` list in its
/// `plugin.toml`. The [Providers guide](/docs/providers/#plugin-providers)
/// walks through a full example.
///
/// A slug models.dev serves has to be one the package was granted: the
/// manifest lists it under `providers`, and the install approval covers it.
/// List every slug the package registers, so a name the catalog adds later
/// is already approved. A slug maki ships is reserved. See
/// [granted slugs](/docs/providers/#granted-slugs).
///
/// Set exactly one of `codec` or `base`. An unknown key, or an option the
/// chosen codec cannot honour, fails registration.
///
/// Every hook is optional and gets a `ctx` table as its first argument:
///   `ctx.slug` (string) The slug the hook serves.
///   `ctx.base_url` (string?) The origin requests go to right now: an origin
///           `auth` returned, then `<SLUG>_BASE_URL` or `providers.toml`,
///           then the declared `base_url`, nil when none is set. Build URLs
///           from it so side calls follow a user who points the slug at a
///           gateway.
///   `ctx.headers` (table) The headers every request to the slug carries,
///           under lowercase names.
///   `ctx.get_json(target)` (function) A GET with `ctx.headers`. A `target`
///           starting with `/` is appended to `ctx.base_url`, an absolute URL
///           is used as is. Never retried. Returns the decoded body, or nil
///           plus an error the hook can return as its own.
///
/// A hook fails by returning `nil, err`, with `err` from `ctx.get_json` or
/// `maki.provider.http_error`. Maki then retries and honours `retry-after` and
/// `x-should-retry` as it does for a built-in provider.
///
/// {spec} fields:
///   `slug` (string) Required. Letters, digits, `_` and `-`, starting with a
///           letter or digit. See the [slug rules](/docs/providers/#slug-rules).
///   `display_name` (string) Required. Shown in the UI.
///   `codec` (string) Wire format: `"openai"`, `"openai-responses"`,
///           `"anthropic"` or `"google"`.
///   `base` (string) A native provider to borrow whole, e.g. `"ollama"`.
///           Prefer `codec` for a new provider.
///   `base_url` (string) Default origin. Must be `https`, or `http` on
///           loopback, and its host must match `net_hosts`. Only with
///           `codec`. A `base` moves only to an origin the `auth` hook
///           returns, so plans with a `base_url` need a `codec` too.
///   `api_key_env` (string) Env var holding the API key, re-read each time
///           the provider is built. Sent as `x-api-key` for anthropic,
///           `x-goog-api-key` for google, and a bearer token otherwise.
///           Also lists the provider in `maki auth login`, which saves the
///           key. Needs the `env` permission.
///   `default_model` (string) Model id without the slug, selected after
///           `maki auth login`.
///   `login_url` (string) Page `maki auth login` opens to get a key.
///   `plans` (table) List of `{ key, display_name, base_url, default_model,
///           login_url }` for `maki auth login` to offer. `key` and
///           `display_name` are required. A plan's `base_url` defaults to
///           the provider's and must match `net_hosts`. The choice is saved
///           as `plan` in `providers.toml`.
///   `family` (string) `"generic"`, `"claude"`, `"gpt"`, `"gemini"`,
///           `"glm"` or `"synthetic"`. Applies to models without a row.
///           Defaults to the provider behind `codec` or `base`.
///   `accepts_arbitrary_models` (boolean) Assign tiers to `list_models`
///           results. When false, tiers come only from `models`. This and
///           the next two default to the `base` provider's, or with a
///           `codec` to `true`, `16384` and `128000`.
///   `max_output_tokens` (integer|false) Output cap for rows that leave it
///           out and models without a row. `false` sends no cap.
///   `context_window` (integer) Context window for rows that leave it out
///           and models without a row.
///   `pricing_schedule` (table) Peak-hour pricing, as
///           `{ windows = { { 1, 4 }, ... }, multiplier = 2,
///           weekdays_only = true }`. Windows are `{ start, end }` UTC
///           hours with `end` exclusive. Row `pricing` is the off-peak rate.
///   `aperture` (table) `{ path_prefix = "/v1" }` routes Aperture models
///           of this slug through this provider.
///   `docs` (table) `{ features, discovery_note }` for the generated
///           [Providers](/docs/providers/) page. `discovery_note` replaces
///           the model table when `models` is empty.
///   `system_prefix` (string) Text prepended to the system prompt. The
///           `google` codec refuses it.
///   `openai` (table) Options for the `"openai"` and `"openai-responses"`
///           codecs, all optional. The responses codec takes only
///           thinking options (without `field`) and `thinking_overrides`,
///           and refuses the rest:
///     `max_tokens_field` (string) Body field carrying the output cap.
///             Defaults to `max_tokens`.
///     `include_stream_usage` (boolean) Ask for usage on the stream.
///             Defaults to `true`.
///     `usage_cost` (boolean) Price turns from `usage.cost` on the stream
///             (in USD). Defaults to `false`.
///     `thinking` (table) How the API spells reasoning effort. Without it,
///             each model's `thinking_fields` decides.
///       `dialect` (string) Required. One of `"standard"`, `"codex"`,
///               `"codex-5-1"`, `"coding-plan"`, `"gpt-5-6"`, `"gpt-6"`,
///               `"prefer-high"`, `"high-only"`, `"glm"`, `"deepseek"`,
///               `"anthropic-adaptive"`, `"gemini"`, `"tensorx"`, `"grok"`
///               or `"ollama"`.
///       `effort` (table) Replaces `dialect`'s levels and off switch for
///               every model, with the same fields as a model row's
///               `effort`. A row's own `effort` wins over it.
///       `field` (string) Body path for the effort. Dots nest, e.g.
///               `"reasoning.effort"`. Defaults to `reasoning_effort`.
///       `requires_support` (boolean) Send effort only to models that
///               support thinking. Defaults to `false`.
///     `headers` (table) Sent with every request. They replace headers
///             maki sets, and a header the credentials set wins. `host`,
///             `content-length`, `transfer-encoding` and `connection` are
///             refused.
///     `extra_body` (table) Merged into every request body.
///     `thinking_overrides` (table) Model id prefix to `"no"`, `"yes"` or
///             `"required"`, overriding the model table. Longest prefix wins.
///   `session_id` (table) Sends the session id with every request, as
///           `{ headers = { "x-affinity" } }`,
///           `{ body_field = "prompt_cache_key" }`, or both. A
///           listed header replaces one the credentials set. The `google`
///           codec refuses it.
///   `replay_reasoning` (boolean) Sends past assistant reasoning back as
///           `reasoning` input items, so a follow-up keeps what the model
///           worked out earlier. Only `codec = "openai-responses"` accepts
///           it, and only a provider that takes plaintext reasoning back
///           should set it. Defaults to `false`.
///   `models` (table) Static model rows, read once at registration. They
///            describe models and add to the runtime list. See
///            [model rows](/docs/providers/#model-rows).
///   `auth` (function) `function(ctx, purpose)` returning
///            `{ base_url = ..., headers = { ... } }`. `purpose` is
///            `"resolve"` before the first request, `"refresh"` after a 401
///            on the newest credentials, or `"reload"` in place of
///            `"refresh"` when another maki process rotated the stored
///            credentials. A login reconnects the provider, which runs
///            `"resolve"` again.
///            Spend a refresh token only on `"refresh"`. Failing with a 400
///            or 401 asks the user to log in again.
///            Omitting `base_url` keeps the current one. A returned header
///            replaces one maki or `openai.headers` sets.
///   `list_models` (function) `function(ctx)` returning model rows for a
///            catalogue only known at runtime. Without it, the provider
///            lists what its codec or base lists. Rows carry `id`,
///            `context_window`, `max_output_tokens`, `pricing`,
///            `supports_thinking`, `supports_vision` and `tier`, plus two
///            optional fields. `extra` is any JSON value, handed back to
///            `build_body` as `opts.model_info`. `effort` replaces the
///            `openai.thinking` levels and off switch for this model:
///            `supported` lists the effort names the provider accepts, and
///            `send_off` is `true` to send `"none"` for off or `false` to send
///            nothing.
///   `build_body` (function) `function(ctx, body, model, opts)` returning
///            the body to send. `opts.thinking` is the rendered effort level,
///            nil when thinking is off. `openai` codecs only.
///   `map_error` (function) `function(ctx, status, message)` returning
///            `{ status = ..., message = ... }`, or nil to keep the error.
///            Retryability follows the returned status.
///   `fetch_usage` (function) `function(ctx)` returning
///            `{ plan = ..., limits = { { label = ..., percentage = ...,
///            reset_at = ..., detail = ... } }, by_model_today = { { model = ...,
///            input_tokens = ..., output_tokens = ..., total_tokens = ...,
///            spend_microdollars = ... } } }` or nil. Only `label` is
///            required in a limit, and `by_model_today` is optional.
///   `login` (function) `function(ctx)`. Defining it lists the provider in
///            `maki auth login`, and among the logins a host offers its
///            clients. This `ctx` also has `ctx.print(text)`,
///            `ctx.prompt({ label = ..., secret = ... })` and
///            `ctx.open_url(url)`. For a client of a host, like one of
///            `maki serve`, `open_url` shows the client the page with a box
///            to paste into, `prompt` reads what is pasted there, and
///            `print` only logs, so open the page before you prompt.
///   `logout` (function) `function(ctx)`, run by `maki auth logout` before
///            Maki deletes the stored credentials itself. Only needed for
///            work Maki cannot do, such as revoking a token upstream.
///
/// @param spec table Provider specification (see above).
/// @return
/// @example
/// maki.provider.register({
///   slug = "acme",
///   display_name = "Acme",
///   codec = "openai",
///   base_url = "https://api.acme.com/v1",
///   models = {
///     { prefixes = { "acme-large" }, tier = "strong", context_window = 200000 },
///   },
///   auth = function(ctx)
///     local creds = maki.provider.auth.get(ctx.slug) or {}
///     return { headers = { Authorization = "Bearer " .. (creds.token or "") } }
///   end,
/// })
#[lua_fn(guard = Net)]
fn register(
    lua: &Lua,
    #[ctx] owner: crate::api::Owner,
    #[ctx] egress: NetEgress,
    #[ctx] grants: PluginPermissions,
    spec: Table,
) -> LuaResult<()> {
    let crate::api::Owner {
        name: plugin,
        authority,
        granted_providers: granted,
    } = owner;
    let (hook_keys, mut decl) = declaration(lua, &spec)?;
    if decl.api_key_env.is_some() && !grants.now(lua).is_allowed(Permission::Env) {
        return Err(register_error(API_KEY_ENV_NEEDS_ENV));
    }
    decl.net_hosts = egress
        .declared()
        .as_deref()
        .filter(|hosts| !hosts.is_empty())
        .ok_or_else(|| register_error(NO_NET_HOSTS))?
        .to_vec();
    let slug = decl.slug.clone();
    let (requests, release) = host_senders(lua)?;
    let keys = Arc::new(LuaHookKeys {
        plugin: Arc::clone(&plugin),
        slug: slug.clone(),
        keys: hook_keys,
        egress: egress.clone(),
        requests,
        release,
    });

    plugin::register_plugin(
        plugin,
        Registration {
            decl,
            hooks: ProviderHooks {
                auth: hook(&keys, HookSlot::Auth, Some(HOOK_TIMEOUT)),
                list_models: hook(&keys, HookSlot::ListModels, Some(SIDE_CALL_HOOK_TIMEOUT)),
                build_body: hook(&keys, HookSlot::BuildBody, Some(REQUEST_HOOK_TIMEOUT)),
                map_error: hook(&keys, HookSlot::MapError, Some(REQUEST_HOOK_TIMEOUT)),
                fetch_usage: hook(&keys, HookSlot::FetchUsage, Some(SIDE_CALL_HOOK_TIMEOUT)),
                login: account_hook(&keys, HookSlot::Login),
                logout: account_hook(&keys, HookSlot::Logout),
            },
        },
        authority,
        &granted,
    )
    .map_err(|e| mlua::Error::runtime(e.to_string()))?;
    egress.owns(slug);
    Ok(())
}

fn register_error(message: impl Display) -> mlua::Error {
    mlua::Error::runtime(format!("{REGISTER}: {message}"))
}

fn must_be(key: &str, kind: &str) -> mlua::Error {
    register_error(format!("'{key}' must be a {kind}"))
}

/// Splits the spec in two: the hook functions, by the names
/// [`HookSlot::spec`] lists, and the rest, which serde decodes as the
/// declaration. So an unknown key, a codec or dialect nobody implements, or a
/// malformed option fails here, while we can still name the plugin that wrote
/// it.
fn declaration(
    lua: &Lua,
    spec: &Table,
) -> LuaResult<(HashMap<HookSlot, RegistryKey>, ProviderDecl)> {
    let mut keys = HashMap::new();
    let data = lua.create_table()?;
    for pair in spec.pairs::<LuaValue, LuaValue>() {
        let (key, value) = pair?;
        let Some(slot) = key
            .as_string()
            .and_then(|name| hook_slot(&name.to_str().ok()?))
        else {
            data.raw_set(key, value)?;
            continue;
        };
        let LuaValue::Function(func) = value else {
            return Err(must_be(slot.spec().name, "function"));
        };
        keys.insert(slot, lua.create_registry_value(func)?);
    }
    let decl = lua.from_value(LuaValue::Table(data)).map_err(|e| match e {
        mlua::Error::DeserializeError(message) => register_error(message),
        other => register_error(other),
    })?;
    Ok((keys, decl))
}

fn hook_slot(name: &str) -> Option<HookSlot> {
    HookSlot::ALL
        .into_iter()
        .find(|slot| slot.spec().name == name)
}

/// Turn a failed `maki.net.request` response into a provider error. A hook
/// returns it as `return nil, err`, and Maki handles it like a built-in
/// provider's failure: a 429 or 5xx is retried, `retry-after` sets the wait,
/// and `x-should-retry: false` stops the retry. A hook that raises instead fails as
/// a broken hook.
///
/// {res} fields:
///   `status` (integer) Required. The HTTP status.
///   `body` (string) Required. Becomes the error message.
///   `headers` (table) Only `retry-after` and `x-should-retry` are read,
///           case-insensitively.
///
/// @param res table A response from `maki.net.request`.
/// @return (userdata) A `ProviderError`. Opaque, but `tostring` renders it.
/// @example
/// fetch_usage = function(ctx)
///   local res = assert(maki.net.request(ctx.base_url .. "/usage", { headers = ctx.headers }))
///   if res.status ~= 200 then
///     return nil, maki.provider.http_error(res)
///   end
///   return { limits = {} }
/// end
#[lua_fn]
fn http_error(_lua: &Lua, res: Table) -> LuaResult<ProviderError> {
    let malformed = |e: mlua::Error| mlua::Error::runtime(format!("{HTTP_ERROR}: {e}"));
    let status: u16 = res.get(STATUS_FIELD).map_err(malformed)?;
    let body: LuaString = res.get(BODY_FIELD).map_err(malformed)?;
    let headers: HashMap<String, String> = res
        .opt::<HashMap<String, String>>(HEADERS)
        .map_err(malformed)?
        .unwrap_or_default()
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    Ok(ProviderError(AgentError::from_parts(
        status,
        |name| headers.get(name).map(String::as_str),
        body.to_string_lossy(),
    )))
}

/// Read the credentials this plugin stored for one of its providers. Returns
/// nil when nothing was stored yet, for example before the first login.
///
/// Reading the store yields, so this fails in a callback that cannot yield,
/// like a `table.sort` comparator or a metamethod.
///
/// @param slug string A provider slug this plugin registered.
/// @return (table?, string?) The stored credentials, or nil plus an error.
/// @example
/// local creds = maki.provider.auth.get("acme")
/// if creds then print(creds.access_token) end
#[lua_fn]
async fn get(lua: Lua, #[ctx] slugs: OwnedSlugs, slug: String) -> LuaResult<Pair<Table>> {
    owned(&slugs, &slug)?;
    let dir = try_pair!(StateDir::resolve());
    let Some(data) = load_plugin_auth_async(&dir, &slug).await else {
        return Ok((None, None));
    };
    match json_to_lua(&lua, &Value::Object(data))? {
        LuaValue::Table(table) => Ok((Some(table), None)),
        _ => Ok((None, None)),
    }
}

/// Every change to the credential store.
///
/// [`lock_credentials_async`] may wait on a file lock another maki process
/// holds. It waits on the timer, so the single-threaded host goes on serving
/// every other tool call, timer and provider hook meanwhile. The write itself
/// runs off the host's thread and takes the guard along, so a call dropped
/// mid-write still finishes it under the lock.
async fn write_credentials(
    slug: String,
    write: impl FnOnce(&StateDir, &str) -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let dir = StateDir::resolve().map_err(|e| e.to_string())?;
    let lock = lock_credentials_async(&dir, &slug).await;
    spawn_blocking(move || {
        let _lock = lock;
        write(&dir, &slug)
    })
    .await
    .map_err(|e| e.to_string())
    .flatten()
}

/// Store credentials for one of this plugin's providers, replacing what was
/// there. Any table with string keys works, such as a token plus its expiry.
/// An `auth` hook can call it to save a refreshed token.
///
/// @param slug string A provider slug this plugin registered.
/// @param credentials table Any table with string keys.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// local ok, err = maki.provider.auth.set("acme", { access_token = token })
/// if not ok then maki.log.error(err) end
#[lua_fn]
async fn set(
    lua: Lua,
    #[ctx] slugs: OwnedSlugs,
    slug: String,
    credentials: Table,
) -> LuaResult<Pair<bool>> {
    owned(&slugs, &slug)?;
    let Value::Object(data) = lua_to_json(&lua, &LuaValue::Table(credentials))? else {
        return Err(mlua::Error::runtime(
            "maki.provider.auth.set: credentials must be a table with string keys",
        ));
    };
    try_pair!(
        write_credentials(slug, move |dir, slug| {
            save_plugin_auth(dir, slug, &data).map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(true), None))
}

/// Forget the credentials stored for one of this plugin's providers.
///
/// @param slug string A provider slug this plugin registered.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// maki.provider.auth.clear("acme")
#[lua_fn]
async fn clear(_lua: Lua, #[ctx] slugs: OwnedSlugs, slug: String) -> LuaResult<Pair<bool>> {
    owned(&slugs, &slug)?;
    try_pair!(
        write_credentials(slug, |dir, slug| {
            delete_plugin_auth(dir, slug)
                .map(drop)
                .map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(true), None))
}

lua_table! {
    /// Credential storage for the providers this plugin registered.
    ///
    /// Each slug gets one JSON file at
    /// `~/.local/state/maki/auth/plugins/<slug>.json`, with mode 0600, atomic
    /// writes and a lock against other Maki processes. The plugin decides what
    /// goes in it. A plugin can only reach slugs it registered itself.
    ///
    /// ```lua
    /// maki.provider.auth.set("acme", { access_token = tok, expires = when })
    /// local creds = maki.provider.auth.get("acme")
    /// maki.provider.auth.clear("acme")
    /// ```
    "maki.provider.auth" => pub(crate) fn create_auth_table(slugs: OwnedSlugs), AUTH_DOCS [
        get(slugs),
        set(slugs),
        clear(slugs),
    ]
}

lua_table! {
    /// Providers implemented in Lua.
    ///
    /// A registered provider works like a built-in one: its models show up in
    /// the picker, and its requests get the usual retries, pricing and usage
    /// accounting. The [Providers guide](/docs/providers/#plugin-providers)
    /// covers writing one.
    ///
    /// ```lua
    /// maki.provider.register({
    ///   slug = "acme",
    ///   display_name = "Acme",
    ///   codec = "openai",
    ///   base_url = "https://api.acme.com/v1",
    ///   api_key_env = "ACME_API_KEY",
    ///   models = { { prefixes = { "acme-large" }, tier = "strong" } },
    /// })
    /// ```
    "maki.provider" => pub(crate) fn create_provider_table(perms: &PluginPermissions, owner: crate::api::Owner, egress: NetEgress, grants: PluginPermissions, tx: Option<UnboundedSender<UiAction>>), DOCS [
        register(perms, owner, egress, grants),
        is_selected(owner),
        usage(tx),
        http_error,
    ]
}

/// `maki.provider`, with the credential store bound to the calling plugin.
///
/// `egress` is the same value `maki.net` holds, so a slug registered here is
/// a host reachable there without the two being kept in step by hand.
pub(crate) fn create_provider_namespace(
    lua: &Lua,
    permissions: &PluginPermissions,
    owner: Owner,
    egress: NetEgress,
    tx: Option<UnboundedSender<UiAction>>,
) -> LuaResult<Table> {
    let owned = egress.owned();
    let provider = create_provider_table(lua, permissions, owner, egress, permissions.clone(), tx)?;
    provider.set("auth", create_auth_table(lua, owned)?)?;
    Ok(provider)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use maki_providers::plugin::DeclAuthority;
    use maki_providers::test_support::isolated_home;
    use maki_providers::{ProviderUsage, TerminalUi};
    use serde_json::json;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use mlua::AnyUserData;

    use super::*;
    use crate::plugin_permissions::NET_HOSTS_KEY;

    const PLUGIN: &str = "test";
    const SLUG_NAME: &str = "acme";
    const OTHER_SLUG: &str = "rival";
    const NOT_OWNED: &str = "is not a provider this plugin registered";
    const REGISTER_FN: &str = "register";
    const UNKNOWN_CODEC: &str = "grpc";
    const UNKNOWN_DIALECT: &str = "esperanto";
    const STRAY_KEY: &str = "thinking_dialect";
    const RETIRED_AUTH_ENTRY: &str = "resolve_auth";
    const RELATIVE_TARGET: &str = "models";
    const PATH_TARGET: &str = "/models";
    const TRANSPORT_HEADER: &str = "Host";
    const BAD_HEADER: &str = "bad header";
    const FAILED_BODY: &str = r#"{"error":{"message":"slow down"}}"#;
    const BINARY_ERROR_BODY: &[u8] = b"bad\xff\0response";
    const BINARY_ERROR_TEXT: &str = "bad\u{fffd}\0response";
    const RETRY_AFTER: &str = "Retry-After";
    const RETRY_AFTER_SECS: &str = "7";
    const SHOULD_RETRY: &str = "X-Should-Retry";
    const SHOULD_RETRY_NO: &str = "false";
    const UNAUTHORIZED: u16 = 401;
    const RATE_LIMITED: u16 = 429;
    const HOOK_ERROR: &str = "balance unavailable";
    const TOKEN_FIELD: &str = "token";
    const STORED_TOKEN: &str = "stored";
    const HOOK_NEVER_CALLED: &str = "the hook call never reached the host";

    fn keys_from(
        lua: &Lua,
        entries: impl IntoIterator<Item = (HookSlot, Function)>,
    ) -> LuaHookKeys {
        LuaHookKeys {
            plugin: Arc::from(PLUGIN),
            slug: SLUG_NAME.to_owned(),
            keys: entries
                .into_iter()
                .map(|(slot, func)| (slot, lua.create_registry_value(func).unwrap()))
                .collect(),
            egress: NetEgress::default(),
            requests: unbounded_channel().0,
            release: unbounded_channel().0,
        }
    }

    /// Every call is handed a terminal, which only the slots that talk to
    /// the user may keep.
    fn args_for(lua: &Lua, slot: HookSlot, payload: Value) -> Vec<LuaValue> {
        let terminal: Arc<dyn LoginUi> = Arc::new(TerminalUi);
        call_args(
            lua,
            &keys_from(lua, []),
            slot.spec(),
            payload,
            Some(terminal),
        )
        .unwrap()
        .into_iter()
        .collect()
    }

    /// Every spec key names one slot and every slot is reachable by its key,
    /// so no hook can be written under a name nothing calls.
    #[test]
    fn every_slot_is_found_by_its_own_name() {
        for slot in HookSlot::ALL {
            assert_eq!(hook_slot(slot.spec().name), Some(slot));
        }
    }

    #[test]
    fn usage_table_carries_the_limits_and_plan() {
        let lua = Lua::new();
        let usage = maki_providers::ProviderUsage {
            plan: Some("lite".into()),
            by_model_today: vec![maki_providers::ModelUsageRow {
                model: "glm-5".into(),
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
                spend_microdollars: 250_000,
            }],
            limits: vec![maki_providers::UsageLimit {
                label: "5-hour".into(),
                percentage: Some(42),
                reset_at: Some(1_800_000_000_000),
                detail: None,
            }],
        };

        let value = json_to_lua(&lua, &usage_value(&usage).unwrap()).unwrap();
        let json = lua_to_json(&lua, &value).unwrap();
        assert_eq!(json["plan"], json!("lite"));
        assert_eq!(json["by_model_today"][0]["model"], json!("glm-5"));
        assert_eq!(
            json["by_model_today"][0]["spend_microdollars"],
            json!(250_000)
        );
        assert_eq!(json["limits"][0]["label"], json!("5-hour"));
        assert_eq!(json["limits"][0]["percentage"], json!(42));
        assert_eq!(json["limits"][0]["reset_at"], json!(1_800_000_000_000u64));
    }

    /// `build_body(ctx, body, model, opts)`: the fields the signature names
    /// arrive positionally after `ctx`, the rest ride along in the trailing
    /// table.
    #[test]
    fn body_input_is_split_into_the_documented_arguments() {
        let lua = Lua::new();
        let payload = json!({ "body": { "stream": true }, "model": "m-1", "thinking": "high" });
        let args = args_for(&lua, HookSlot::BuildBody, payload);

        assert_eq!(args.len(), 4);
        assert!(args[0].as_table().is_some());
        let body = args[1].as_table().unwrap();
        assert!(body.get::<bool>("stream").unwrap());
        assert_eq!(args[2].as_string().unwrap().to_string_lossy(), "m-1");
        let opts = args[3].as_table().unwrap();
        assert_eq!(opts.get::<String>("thinking").unwrap(), "high");
    }

    /// Every hook gets the same `ctx`, and only a login or a logout talks to
    /// the user: anywhere else stdout belongs to the ui or the wire.
    #[test_case(HookSlot::Login, true ; "login")]
    #[test_case(HookSlot::Logout, true ; "logout")]
    #[test_case(HookSlot::ListModels, false ; "list_models")]
    #[test_case(HookSlot::FetchUsage, false ; "fetch_usage")]
    fn every_hook_is_handed_a_ctx_first(slot: HookSlot, terminal: bool) {
        let lua = Lua::new();
        let args = args_for(&lua, slot, Value::Null);

        assert_eq!(args.len(), 1);
        let ctx = args[0].as_table().unwrap();
        assert_eq!(ctx.get::<String>(SLUG).unwrap(), SLUG_NAME);
        assert!(ctx.get::<Table>(HEADERS).is_ok());
        assert!(ctx.get::<Function>(GET_JSON).is_ok());
        for name in ["print", "prompt", "open_url"] {
            assert_eq!(ctx.get::<Function>(name).is_ok(), terminal, "ctx.{name}");
        }
    }

    const SAID: &str = "signing you in";
    const PAGE_URL: &str = "https://acme.example/device";
    const PROMPT_LABEL: &str = "Paste the code: ";
    const PASTED: &str = "ACME-1234";

    /// A client of a host, away from any terminal.
    #[derive(Default)]
    struct ClientSide {
        said: Mutex<Vec<String>>,
        shown: Mutex<Vec<LoginPage>>,
    }

    impl LoginUi for ClientSide {
        fn site(&self) -> LoginSite {
            LoginSite::Remote
        }

        fn show(&self, page: LoginPage) {
            self.shown.lock().unwrap().push(page);
        }

        fn say(&self, text: &str) {
            self.said.lock().unwrap().push(text.to_owned());
        }

        fn paste(&self) -> BoxFuture<'_, Option<String>> {
            Box::pin(async { Some(PASTED.to_owned()) })
        }
    }

    /// Away from a terminal a login reaches its user only through the ui,
    /// never stdout, which carries the client's wire: what it prints is
    /// said, a page it opens is shown with a paste box, and a prompt reads
    /// the next paste.
    #[tokio::test]
    async fn a_login_away_from_a_terminal_talks_through_its_ui() {
        let lua = Lua::new();
        let ui = Arc::new(ClientSide::default());
        let handed: Arc<dyn LoginUi> = ui.clone();
        let ctx = hook_ctx(&lua, &keys_from(&lua, []), Some(handed)).unwrap();
        let opts = lua.create_table().unwrap();
        opts.set(LABEL, PROMPT_LABEL).unwrap();

        ctx.get::<Function>(PRINT)
            .unwrap()
            .call::<()>(SAID)
            .unwrap();
        ctx.get::<Function>(OPEN_URL)
            .unwrap()
            .call::<LuaValue>(PAGE_URL)
            .unwrap();
        let (pasted, error): (Option<String>, Option<String>) = ctx
            .get::<Function>(PROMPT)
            .unwrap()
            .call_async(opts)
            .await
            .unwrap();

        assert_eq!(pasted.as_deref(), Some(PASTED));
        assert_eq!(error, None);
        assert_eq!(*ui.said.lock().unwrap(), [SAID, PROMPT_LABEL]);
        let shown = ui.shown.lock().unwrap();
        assert_eq!(shown[0].url, PAGE_URL);
        assert!(shown[0].paste);
    }

    #[test]
    fn the_auth_hook_gets_its_purpose_after_ctx() {
        let lua = Lua::new();
        let args = args_for(&lua, HookSlot::Auth, json!("refresh"));

        assert_eq!(args.len(), 2);
        assert_eq!(args[1].as_string().unwrap().to_string_lossy(), "refresh");
    }

    /// A bare name would silently glue onto the origin's last segment, so it
    /// is refused as the programmer error it is.
    #[tokio::test]
    async fn get_json_refuses_a_target_that_is_neither_a_path_nor_a_url() {
        let lua = Lua::new();
        let ctx = hook_ctx(&lua, &keys_from(&lua, []), None).unwrap();
        let get_json: Function = ctx.get(GET_JSON).unwrap();

        let error = get_json
            .call_async::<LuaValue>(RELATIVE_TARGET)
            .await
            .unwrap_err();

        assert!(error.to_string().contains(RELATIVE_TARGET), "{error}");
    }

    /// A slug with no origin is a state the plugin can report, so it comes
    /// back as an error to return rather than raised.
    #[tokio::test]
    async fn get_json_without_an_origin_answers_with_an_error() {
        let lua = Lua::new();
        let ctx = hook_ctx(&lua, &keys_from(&lua, []), None).unwrap();
        let get_json: Function = ctx.get(GET_JSON).unwrap();

        let (value, error): (LuaValue, AnyUserData) =
            get_json.call_async(PATH_TARGET).await.unwrap();

        assert!(value.is_nil());
        let ProviderError(error) = error.take().unwrap();
        assert!(
            matches!(&error, AgentError::Config { message } if message.contains(NO_ORIGIN)),
            "{error:?}"
        );
    }

    /// The hook every plugin writes without knowing it: `build_body` edits one
    /// key and hands the body back. A JSON null crosses into Lua as a nil and a
    /// nil key is an absent key, so without the template the fields the hook
    /// never looked at would come back deleted, silently, and only for the
    /// bodies that happen to carry a null.
    #[tokio::test]
    async fn a_body_a_hook_handed_back_keeps_the_fields_it_never_touched() {
        const EDITED_FIELD: &str = "thinking";
        const KEPT_NULL_FIELD: &str = "tool_choice";

        let lua = Lua::new();
        let func = lua
            .create_function(
                |_, (_ctx, body, _model, _opts): (Table, Table, LuaValue, LuaValue)| {
                    body.set(EDITED_FIELD, true)?;
                    Ok(body)
                },
            )
            .unwrap();
        let hooks = keys_from(&lua, [(HookSlot::BuildBody, func)]);
        let payload = json!({
            BODY_FIELD: { KEPT_NULL_FIELD: Value::Null, "stream": true },
            MODEL_FIELD: "m-1",
        });

        let returned = run_hook(&lua, &hooks, HookSlot::BuildBody, payload, None).await;
        let body: Value = decode(&lua, returned.unwrap()).unwrap();

        assert_eq!(
            body,
            json!({ KEPT_NULL_FIELD: Value::Null, "stream": true, EDITED_FIELD: true })
        );
    }

    /// An empty Lua table is an empty list and an empty object at once, and
    /// only the type the caller decodes into can say which. A `fetch_usage`
    /// that found no balances builds `limits` as exactly that.
    #[test]
    fn an_empty_table_decodes_as_the_list_the_caller_expects() {
        let lua = Lua::new();
        let value = lua.load("return { limits = {} }").eval().unwrap();

        let usage: ProviderUsage = decode(
            &lua,
            HookReturn::Value {
                value,
                template: None,
            },
        )
        .unwrap();

        assert!(usage.limits.is_empty());
    }

    fn lua_response(status: u16, header: Option<(&str, &str)>) -> String {
        let headers = header
            .map(|(name, value)| format!(r#", headers = {{ ["{name}"] = "{value}" }}"#))
            .unwrap_or_default();
        format!("{{ status = {status}, body = [[{FAILED_BODY}]]{headers} }}")
    }

    fn native_error(status: u16, header: Option<(&str, &str)>) -> AgentError {
        AgentError::from_parts(
            status,
            |wanted| {
                header
                    .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
                    .map(|(_, value)| value)
            },
            FAILED_BODY.to_owned(),
        )
    }

    /// `AgentError` has no `PartialEq`, but its debug output shows every field.
    fn assert_same_error(left: &AgentError, right: &AgentError) {
        assert_eq!(format!("{left:?}"), format!("{right:?}"));
    }

    /// Runs `source`, which evaluates to a function, as a `fetch_usage` hook
    /// through the whole bridge: [`LuaHook::call`] on the caller's side, the
    /// host's [`run_hook`] on the other.
    async fn call_usage_hook(source: &str) -> Result<Option<ProviderUsage>, AgentError> {
        let lua = provider_lua(true);
        let func: Function = lua.load(source).eval().unwrap();
        let (requests, mut served) = unbounded_channel();
        let mut keys = keys_from(&lua, [(HookSlot::FetchUsage, func)]);
        keys.requests = requests;
        let bridge: LuaHook<(), Option<ProviderUsage>> = LuaHook {
            keys: Arc::new(keys),
            slot: HookSlot::FetchUsage,
            timeout: None,
            _types: PhantomData,
        };
        let host = async {
            let Some(Request::CallProviderHook {
                hook,
                slot,
                payload,
                answer,
                ..
            }) = served.recv().await
            else {
                panic!("{HOOK_NEVER_CALLED}");
            };
            answer(&lua, run_hook(&lua, &hook, slot, payload, None).await);
        };
        tokio::join!(bridge.call(()), host).0
    }

    /// The headers are spelled the way servers send them, to show that
    /// `http_error` still finds them.
    #[test_case(UNAUTHORIZED, None ; "unauthorized")]
    #[test_case(RATE_LIMITED, Some((RETRY_AFTER, RETRY_AFTER_SECS)) ; "rate_limited_with_retry_after")]
    #[test_case(RATE_LIMITED, Some((SHOULD_RETRY, SHOULD_RETRY_NO)) ; "rate_limited_with_a_refused_retry")]
    #[tokio::test]
    async fn a_returned_http_error_is_the_native_error(status: u16, header: Option<(&str, &str)>) {
        let source = format!(
            "return function() return nil, provider.http_error({}) end",
            lua_response(status, header)
        );

        let error = call_usage_hook(&source).await.unwrap_err();

        assert_same_error(&error, &native_error(status, header));
    }

    #[test]
    fn binary_http_error_body_is_decoded_lossily() {
        let lua = Lua::new();
        let response = lua.create_table().unwrap();
        response.set(STATUS_FIELD, RATE_LIMITED).unwrap();
        response
            .set(BODY_FIELD, lua.create_string(BINARY_ERROR_BODY).unwrap())
            .unwrap();
        let ProviderError(error) = http_error(&lua, response).unwrap();
        let expected = AgentError::from_parts(RATE_LIMITED, |_| None, BINARY_ERROR_TEXT.into());
        assert_same_error(&error, &expected);
    }

    /// Only our own userdata is a reported failure. A string beside a nil means
    /// what it always did: the nil is the answer, and a nil usage shows nothing.
    #[tokio::test]
    async fn a_returned_string_error_is_not_a_reported_failure() {
        let source = format!(r#"return function() return nil, "{HOOK_ERROR}" end"#);
        assert!(call_usage_hook(&source).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_raised_error_is_still_a_broken_hook() {
        let source = format!(r#"return function() error("{HOOK_ERROR}") end"#);

        let error = call_usage_hook(&source).await.unwrap_err();

        assert!(
            matches!(&error, AgentError::Config { message } if message.contains(HOOK_ERROR)),
            "{error:?}"
        );
    }

    fn auth_table(lua: &Lua, owns: &[&str]) -> Table {
        let egress = NetEgress::default();
        for slug in owns {
            egress.owns((*slug).to_owned());
        }
        create_auth_table(lua, egress.owned()).unwrap()
    }

    /// The scoping this namespace exists to enforce: the plugin's own slugs are
    /// captured when its `maki` global is built, so naming someone else's is
    /// refused before anything reaches the credential store. The owned case is
    /// there so the refusal is about ownership and not about the call shape.
    #[test_case("get", OTHER_SLUG, true ; "get_refuses_a_foreign_slug")]
    #[test_case("set", OTHER_SLUG, true ; "set_refuses_a_foreign_slug")]
    #[test_case("clear", OTHER_SLUG, true ; "clear_refuses_a_foreign_slug")]
    #[test_case("get", SLUG_NAME, false ; "an_owned_slug_gets_through")]
    #[tokio::test]
    async fn auth_calls_are_scoped_to_the_slugs_the_plugin_registered(
        call: &str,
        slug: &str,
        refused: bool,
    ) {
        let _home = isolated_home();
        let lua = Lua::new();
        lua.globals()
            .set("auth", auth_table(&lua, &[SLUG_NAME]))
            .unwrap();

        let error = lua
            .load(format!(r#"auth.{call}("{slug}", {{}})"#))
            .exec_async()
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert_eq!(error.contains(NOT_OWNED), refused, "{error}");
    }

    #[test_case(None ; "nothing_stored_is_nil")]
    #[test_case(Some(STORED_TOKEN) ; "a_stored_table_comes_back")]
    #[tokio::test]
    async fn get_reads_what_the_slug_has_stored(token: Option<&str>) {
        let _home = isolated_home();
        let lua = Lua::new();
        let auth = auth_table(&lua, &[SLUG_NAME]);
        if let Some(token) = token {
            let credentials = lua.create_table_from([(TOKEN_FIELD, token)]).unwrap();
            let set: Function = auth.get("set").unwrap();
            set.call_async::<bool>((SLUG_NAME, credentials))
                .await
                .unwrap();
        }
        let get: Function = auth.get("get").unwrap();

        let (stored, error) = get
            .call_async::<(Option<Table>, Option<String>)>(SLUG_NAME)
            .await
            .unwrap();

        assert_eq!(error, None);
        let read = stored.map(|table| table.get::<String>(TOKEN_FIELD).unwrap());
        assert_eq!(read.as_deref(), token);
    }

    /// Decodes `{ slug = ..., <fields> }` the way `register` does, before any
    /// permission or registry check gets a say.
    fn decode_spec(fields: &str) -> LuaResult<(HashMap<HookSlot, RegistryKey>, ProviderDecl)> {
        let lua = Lua::new();
        let spec: Table = lua
            .load(format!(
                r#"return {{ slug = "{SLUG_NAME}", display_name = "{SLUG_NAME}", {fields} }}"#
            ))
            .eval()?;
        declaration(&lua, &spec)
    }

    #[test_case("openai" ; "openai")]
    #[test_case("openai-responses" ; "openai_responses")]
    #[test_case("anthropic" ; "anthropic")]
    #[test_case("google" ; "google")]
    fn every_documented_codec_parses(name: &str) {
        let (_, decl) = decode_spec(&format!(r#"codec = "{name}""#)).unwrap();
        assert!(decl.codec.is_some(), "{name}");
    }

    /// The registry owns the dialect names, and this doc comment is where a
    /// plugin author reads them. A name added there and not here is a dialect
    /// nobody can ask for, so the two lists are held together.
    #[test]
    fn every_dialect_name_is_documented_and_resolves() {
        let documented = DOCS
            .fns
            .iter()
            .find(|f| f.name == REGISTER_FN)
            .unwrap()
            .desc;

        for name in maki_providers::dialect::NAMES {
            assert!(documented.contains(&format!("`\"{name}\"`")), "{name}");
            let fields =
                format!(r#"codec = "openai", openai = {{ thinking = {{ dialect = "{name}" }} }}"#);
            let (_, decl) = decode_spec(&fields).unwrap();
            assert!(
                decl.openai.and_then(|wire| wire.thinking).is_some(),
                "{name}"
            );
        }
    }

    /// The hooks travel apart from the data, so a function never reaches the
    /// decoder and the declaration never holds one.
    #[test]
    fn hooks_are_taken_out_of_the_declaration() {
        let (keys, decl) =
            decode_spec(&format!("{BUILD_BODY} = function(body) return body end")).unwrap();
        assert!(keys.contains_key(&HookSlot::BuildBody));
        assert_eq!(decl.slug, SLUG_NAME);
    }

    /// Everything the registry would not know what to do with is caught here,
    /// where the plugin that wrote it can be named. The message needs both
    /// halves: which call refused, and what it refused. Asserting on those
    /// rather than on the whole sentence keeps this from breaking when the
    /// sentence is reworded.
    #[test_case(r#"codec = "grpc""#, UNKNOWN_CODEC ; "unknown_codec")]
    #[test_case(r#"codec = "openai", openai = { thinking = { dialect = "esperanto" } }"#, UNKNOWN_DIALECT ; "unknown_dialect")]
    #[test_case(r#"codec = "openai", thinking_dialect = "deepseek""#, STRAY_KEY ; "unknown_top_level_key")]
    #[test_case(r#"codec = "openai", openai = { thinking = { dialect = "glm" }, thinking_dialect = "glm" }"#, STRAY_KEY ; "unknown_openai_key")]
    #[test_case(r#"codec = "openai", openai = { headers = { Host = "evil.example" } }"#, TRANSPORT_HEADER ; "transport_header")]
    #[test_case(r#"codec = "openai", openai = { headers = { ["bad header"] = "x" } }"#, BAD_HEADER ; "bad_header_name")]
    #[test_case(r#"build_body = "not a function""#, BUILD_BODY ; "hook_that_is_not_a_function")]
    #[test_case("resolve_auth = function() end", RETIRED_AUTH_ENTRY ; "an_auth_entry_under_its_retired_name")]
    fn an_invalid_declaration_is_refused_where_the_plugin_can_be_named(
        fields: &str,
        culprit: &str,
    ) {
        let error = decode_spec(fields)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();

        assert!(error.contains(REGISTER), "{error}");
        assert!(error.contains(culprit), "{error}");
    }

    /// A Lua state with the real `maki.provider` table as the global
    /// `provider`. The slug under test is granted, which a refusal test
    /// overrides to cover.
    fn provider_lua(reads_env: bool) -> Lua {
        let lua = Lua::new();
        let mut grants = PluginPermissions::trusted();
        grants.set(Permission::Env, reads_env);
        let table = create_provider_table(
            &lua,
            &PluginPermissions::trusted(),
            crate::api::Owner {
                name: Arc::from(PLUGIN),
                authority: DeclAuthority::ThirdParty,
                granted_providers: Arc::from(vec![SLUG_NAME.to_owned()]),
            },
            NetEgress::default(),
            grants,
            None,
        )
        .unwrap();
        lua.globals().set("provider", table).unwrap();
        lua
    }

    /// Registers `extra` on top of a minimal spec, for a registration that has
    /// to be refused, and hands back why it was.
    fn register_refusal(reads_env: bool, extra: &str) -> String {
        provider_lua(reads_env)
            .load(format!(
                r#"provider.register({{ slug = "{SLUG_NAME}", display_name = "Acme", codec = "openai"{extra} }})"#
            ))
            .exec()
            .unwrap_err()
            .to_string()
    }

    /// A provider that names no host would have maki send its credentials
    /// wherever a hook later asks, so the manifest key is a hard requirement
    /// and the refusal points straight at it.
    #[test]
    fn registering_without_declared_hosts_is_refused() {
        let error = register_refusal(true, "");
        assert!(error.contains(NET_HOSTS_KEY), "{error}");
    }

    /// `api_key_env` names a variable for maki to read, so a plugin without
    /// `env` could otherwise read any secret in the environment by naming it
    /// and reading the bearer it became off any hook's `ctx.headers`.
    #[test]
    fn an_api_key_env_needs_the_env_permission() {
        let error = register_refusal(false, r#", api_key_env = "AWS_SECRET_ACCESS_KEY""#);
        assert!(error.contains(API_KEY_ENV_NEEDS_ENV), "{error}");
    }
}
