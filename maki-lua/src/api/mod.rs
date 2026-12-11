pub(crate) mod action;
pub(crate) mod agent;
pub(crate) mod r#async;
pub(crate) mod autocmd;
pub(crate) mod base64;
pub(crate) mod card;
pub(crate) mod env;
pub(crate) mod r#fn;
pub(crate) mod fs;
pub(crate) mod image;
pub(crate) mod interpreter;
pub(crate) mod json;
pub(crate) mod keymap;
pub(crate) mod log;
pub(crate) mod model;
pub(crate) mod net;
pub(crate) mod options;
pub(crate) mod pack;
pub(crate) mod plan;
pub(crate) mod provider;
pub(crate) mod session;
pub(crate) mod slot;
pub(crate) mod split;
pub(crate) mod task;
pub(crate) mod text;
pub(crate) mod tool;
pub(crate) mod top;
pub(crate) mod treesitter;
pub(crate) mod ui;
pub(crate) mod util;
pub(crate) mod uv;
pub(crate) mod version;
pub(crate) mod yaml;

use std::sync::Arc;

use mlua::{Lua, Result as LuaResult, Table, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::api::options::PluginOpts;
use crate::api::pack::PackDir;
use crate::api::tool::{PendingRules, PendingTools};
use crate::api::util::command::UiAction;
use crate::plugin_permissions::{Permission, PluginReach, warn_invalid_net_hosts};
use maki_providers::plugin::DeclAuthority;

/// Who a `maki` global belongs to: the name everything it registers is filed
/// under, whether that code shipped inside the binary, the slugs the trust
/// layer granted this load to register, and the files it was loaded from,
/// if any. One value, so a call site cannot hand over the name and forget the
/// authority behind it.
#[derive(Clone)]
pub(crate) struct Owner {
    pub name: Arc<str>,
    pub authority: DeclAuthority,
    pub granted_providers: Arc<[String]>,
    pub dir: Option<PackDir>,
}

pub(crate) fn create_maki_global(
    lua: &Lua,
    pending: PendingTools,
    pending_rules: PendingRules,
    owner: Owner,
    ui_action_tx: Option<UnboundedSender<UiAction>>,
    reach: &PluginReach,
    opts: PluginOpts,
) -> LuaResult<Table> {
    let plugin = Arc::clone(&owner.name);
    let pack_dir = owner.dir.clone();
    let maki = lua.create_table()?;
    let reach = &reach.owned_by(Arc::clone(&plugin));
    let permissions = reach.permissions();

    let api = tool::create_api_table(
        lua,
        pending,
        pending_rules,
        reach.clone(),
        Arc::clone(&plugin),
        opts,
        ui_action_tx.clone(),
    )?;
    autocmd::add_autocmd_methods(
        &api,
        lua,
        Arc::clone(&plugin),
        permissions.is_allowed(Permission::SessionRead),
    )?;
    action::add_action_methods(&api, lua, Arc::clone(&plugin), reach.clone())?;
    slot::add_slot_methods(&api, lua, Arc::clone(&plugin), permissions.clone())?;
    maki.set("api", api)?;
    maki.set("env", env::create_env_table(lua, permissions)?)?;
    maki.set(
        "fs",
        fs::create_fs_table(lua, permissions, Arc::clone(&plugin))?,
    )?;
    maki.set("log", log::create_log_table(lua, Arc::clone(&plugin))?)?;
    maki.set(
        "treesitter",
        treesitter::create_treesitter_table(lua, permissions, pack_dir.clone())?,
    )?;
    maki.set("uv", uv::create_uv_table(lua, permissions)?)?;
    maki.set("base64", base64::create_base64_table(lua)?)?;
    maki.set("image", image::create_image_table(lua)?)?;
    maki.set("json", json::create_json_table(lua)?)?;
    maki.set("yaml", yaml::create_yaml_table(lua)?)?;
    maki.set("version", version::create_version_table(lua)?)?;
    warn_invalid_net_hosts(&plugin, reach.egress().declared());
    // One egress value shared by the two namespaces that can open a socket, so
    // a provider registered through `maki.provider` is reachable from
    // `maki.net` without the manifest naming an origin only maki resolves.
    let egress = reach.egress().clone();
    let net = net::create_net_table(lua, permissions, egress.clone(), Arc::clone(&plugin))?;
    #[cfg(unix)]
    net::unix::add_unix_methods(&net, lua, permissions, Arc::clone(&plugin))?;
    maki.set("net", net)?;
    maki.set(
        "plan",
        plan::create_plan_table(lua, ui_action_tx.clone(), permissions)?,
    )?;
    maki.set(
        "provider",
        provider::create_provider_namespace(lua, permissions, owner, egress, ui_action_tx.clone())?,
    )?;
    maki.set("text", text::create_text_table(lua)?)?;
    maki.set(
        "session",
        session::create_session_table(
            lua,
            ui_action_tx.clone(),
            permissions,
            permissions.clone(),
            Arc::clone(&plugin),
        )?,
    )?;
    maki.set(
        "model",
        model::create_model_table(lua, ui_action_tx.clone(), permissions)?,
    )?;
    maki.set(
        "task",
        task::create_task_table(lua, ui_action_tx.clone(), permissions)?,
    )?;
    maki.set(
        "ui",
        ui::create_ui_table(
            lua,
            ui_action_tx.clone(),
            Arc::clone(&plugin),
            reach.clone(),
        )?,
    )?;
    maki.set(
        "fn",
        r#fn::create_fn_table(
            lua,
            Arc::clone(&plugin),
            permissions,
            permissions.clone(),
            ui_action_tx.clone(),
        )?,
    )?;
    split::split__register(&maki, lua)?;
    top::add_top_methods(&maki, lua, Arc::clone(&plugin))?;
    maki.set("NIL", Value::NULL)?;
    maki.set(
        "async",
        r#async::create_async_table(lua, Arc::clone(&plugin))?,
    )?;
    maki.set(
        "interpreter",
        interpreter::create_interpreter_table(
            lua,
            permissions,
            permissions.is_allowed(Permission::FsRead),
        )?,
    )?;
    maki.set(
        "agent",
        agent::create_agent_table(lua, Arc::clone(&plugin), permissions.clone())?,
    )?;
    maki.set(
        "keymap",
        keymap::create_keymap_table(lua, Arc::clone(&plugin), permissions.clone())?,
    )?;
    pack::add_packadd(lua, &maki)?;
    maki.set("pack", pack::create_pack_read_table(lua, pack_dir)?)?;

    // `notify` sits on the metatable's `__index` rather than on the table
    // itself, because Lua only fires `__newindex` for keys missing from the
    // raw table. That is what gives `maki.notify = fn` somewhere to be caught
    // and routed into the one shared slot, instead of quietly shadowing notify
    // for the assigning plugin alone.
    let index = lua.create_table()?;
    top::notify__register(&index, lua, ui_action_tx, Arc::clone(&plugin))?;
    let notify_router = lua.create_function(
        move |lua, (t, k, v): (Table, String, Value)| match k.as_str() {
            "notify" => top::install_notify_handler(lua, Arc::clone(&plugin), v),
            _ => t.raw_set(k, v),
        },
    )?;
    let meta = lua.create_table()?;
    meta.set("__index", index)?;
    meta.set("__newindex", notify_router)?;
    maki.set_metatable(Some(meta))?;

    Ok(maki)
}
