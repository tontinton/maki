use std::env;
use std::path::Path;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};

use maki_agent::HostPrompt;
use maki_agent::mcp::{config as mcp_config, oauth as mcp_oauth};
use maki_agent::tools::ToolRegistry;
use maki_config::codex::CodexImport;
use maki_config::project::{self, TrustMode};
use maki_config::providers::{
    ProviderDef, ProvidersConfig, all_builtins, builtin_provider, resolve_api_key_env,
    resolve_base_url, resolve_default_model, resolve_display_name, resolve_login_url, slugify,
};
use maki_providers::codex_import;
use maki_providers::provider::{ProviderStatus, fetch_all_models};
use maki_providers::spec::Owner;
use maki_providers::{ProviderData, catalog_providers};
use maki_providers::{copilot_auth, openai_auth, plugin, xai_auth};
use maki_storage::StateDir;
use maki_storage::auth::ProviderCredentials;
use maki_storage::auth::{
    delete_plugin_auth, delete_provider_credentials, load_plugin_auth, load_provider_credentials,
    load_tokens, lock_credentials_async, save_provider_credentials,
};
use maki_storage::model::persist_model;
use maki_storage::stdin;

use crate::cli::{PromptArgs, PromptVariant};
use crate::provider_scripts;

const PROTOCOL_CHOICES: &str = "openai, openai-responses, anthropic or google";
const PROVIDERS_TOML_DOCS: &str = "https://maki.sh/docs/providers/";
const CONFIGURED: &str = "\x1b[32m✓\x1b[0m";
const FROM_ENV: &str = "\x1b[33m~\x1b[0m";
const UNCONFIGURED: &str = " ";
const CUSTOM_PROVIDER_LABEL: &str = "Custom provider...";
const PLAN_PREVIEW_PATH: &str = "plan.md";

pub async fn auth_login(provider: Option<&str>, storage: &StateDir) -> Result<()> {
    match provider {
        Some("openai") => openai_auth::login(storage).await?,
        Some("xai") => xai_auth::login(storage).await?,
        Some("copilot") => copilot_auth::login(storage)?,
        Some(slug) => {
            let slug = slugify(slug);
            if builtin_provider(&slug).is_none()
                && !plugin::is_registered(&slug)
                && ProvidersConfig::load().get(&slug).is_none()
                && let Some(provider_data) = maki_providers::catalog_provider(&slug).await
            {
                login_catalog_provider(provider_data, storage).await?;
            } else {
                login_provider(&slug, storage).await?;
            }
        }
        None => login_interactive(storage).await?,
    }
    Ok(())
}

async fn login_provider(slug: &str, storage: &StateDir) -> Result<()> {
    let builtin = builtin_provider(slug);
    let is_custom = ProvidersConfig::load().get(slug).is_some();
    if builtin.is_none() && !plugin::is_registered(slug) && !is_custom {
        match provider_scripts::unknown_provider_hint(slug) {
            Some(hint) => bail!(hint),
            None => bail!("unknown provider '{slug}'"),
        }
    }

    // A `login` hook is the plugin's own flow and wins over asking for a key.
    // A plugin with neither has no way in, which `plugin::login` reports.
    let hooked = plugin::auth_providers().iter().any(|(s, _)| s == slug);
    if hooked || (builtin.is_none() && plugin::is_registered(slug)) {
        plugin::login(slug).await?;
        return Ok(());
    }

    let mut config = ProvidersConfig::load();
    let def = config.get(slug).cloned();

    // Past the check above, an `Unknown` owner is a `providers.toml` entry with
    // no `protocol`. Login would say "Configured" and it would never work,
    // unless the slug is a models.dev provider, which brings its own protocol.
    if matches!(Owner::of(slug), Owner::Unknown)
        && known_outside_catalog(slug, &catalog_slugs().await)
    {
        bail!(
            "providers.toml entry [{slug}] has no `protocol` and is not a models.dev provider, so maki cannot talk to it\n\
             add `protocol` ({PROTOCOL_CHOICES}) and `base_url`, or run `maki auth login` and pick \"Custom provider...\"\n\n\
             See {PROVIDERS_TOML_DOCS}"
        );
    }

    let plan = select_plan(slug, builtin, def.as_ref()).await?;

    let needs_url = builtin.is_some_and(|b| b.needs_url);
    let host_url = if needs_url {
        Some(
            prompt_host_url(
                slug,
                &resolve_display_name(slug, def.as_ref()),
                def.as_ref(),
            )
            .await?,
        )
    } else {
        None
    };

    let api_key_optional = needs_url;
    let login_url = resolve_login_url(slug, plan.as_deref());
    let api_key = prompt_api_key(
        login_url.as_deref(),
        &resolve_display_name(slug, def.as_ref()),
        api_key_optional,
    )
    .await?;

    let mut provider_def = def.unwrap_or_default();
    if let Some(plan_name) = &plan {
        provider_def.plan = Some(plan_name.clone());
    }
    if let Some(url) = &host_url {
        provider_def.base_url = Some(url.clone());
    }

    let has_key = !api_key.is_empty();
    if has_key {
        let creds = ProviderCredentials {
            api_key,
            host: None,
        };
        save_provider_credentials(storage, slug, &creds).context("save credentials")?;
    }

    if plan.is_some() || needs_url || host_url.is_some() || builtin.is_none() {
        config.upsert(slug.to_string(), provider_def);
        config.save().context("save providers.toml")?;
    }

    let default_model = if needs_url {
        None
    } else {
        resolve_default_model(slug, config.get(slug))
    };
    if let Some(model) = &default_model {
        persist_model(storage, model);
    }

    println!();
    let display = resolve_display_name(slug, config.get(slug));
    println!("  \x1b[32m✓\x1b[0m Configured: {}", display);
    if let Some(url) = resolve_base_url(slug, config.get(slug)) {
        println!("  Endpoint: {}", url);
    }
    if let Some(model) = &default_model {
        println!("  Default model: {}", model);
    }
    if has_key {
        println!("  Credentials: ~/.local/state/maki/auth/{}.json", slug);
    } else {
        let env_var = resolve_api_key_env(slug, config.get(slug));
        println!(
            "  Set API key via: {} or run: maki auth login {}",
            env_var, slug
        );
    }

    Ok(())
}

async fn catalog_slugs() -> Vec<String> {
    catalog_providers()
        .await
        .into_iter()
        .map(|provider| provider.slug.clone())
        .collect()
}

/// An empty list means models.dev could not load, say offline with a cold
/// cache. The slug may still be one of its providers then, so only a loaded
/// catalog can rule it out.
fn known_outside_catalog(slug: &str, catalog_slugs: &[String]) -> bool {
    !catalog_slugs.is_empty() && !catalog_slugs.iter().any(|known| known == slug)
}

/// One line of the `maki auth login` picker.
struct LoginRow {
    status: &'static str,
    label: String,
    target: LoginTarget,
}

/// What picking a [`LoginRow`] starts.
enum LoginTarget {
    Provider(String),
    /// A models.dev provider, which logs in through its catalog entry.
    Catalog(&'static ProviderData),
    Custom,
    CodexImport(CodexImport),
}

impl LoginRow {
    fn new(status: &'static str, slug: &str, display_name: &str, target: LoginTarget) -> Self {
        Self {
            status,
            label: format!("{slug:<14} {display_name}"),
            target,
        }
    }

    fn provider(status: &'static str, slug: &str, display_name: &str) -> Self {
        Self::new(
            status,
            slug,
            display_name,
            LoginTarget::Provider(slug.to_owned()),
        )
    }
}

async fn login_interactive(storage: &StateDir) -> Result<()> {
    let config = ProvidersConfig::load();
    let catalog = catalog_providers().await;
    let codex = codex_import::offer(&config);
    let mut rows: Vec<LoginRow> = Vec::new();

    let saved = |slug: &str| load_provider_credentials(storage, slug).is_some();
    let mark = |configured: bool| if configured { CONFIGURED } else { UNCONFIGURED };

    // A plugin with both a `login` hook and an `api_key_env` has a row here,
    // and either credential signs it in.
    for b in all_builtins() {
        let status = if saved(b.slug) || load_plugin_auth(storage, b.slug).is_some() {
            CONFIGURED
        } else if env::var(b.default_api_key_env).is_ok() {
            FROM_ENV
        } else {
            UNCONFIGURED
        };
        rows.push(LoginRow::provider(status, b.slug, b.display_name));
    }
    for (slug, display) in hooked_login_providers() {
        let status = mark(load_plugin_auth(storage, &slug).is_some());
        rows.push(LoginRow::provider(status, &slug, &display));
    }
    let custom = config.providers.iter().filter(|(slug, _)| {
        builtin_provider(slug).is_none() && !plugin::is_registered(slug) && *slug != "opencode"
    });
    for (slug, def) in custom {
        let display = def.display_name.as_deref().unwrap_or(slug);
        rows.push(LoginRow::provider(mark(saved(slug)), slug, display));
    }
    for provider in catalog {
        rows.push(LoginRow::new(
            mark(saved(&provider.slug)),
            &provider.slug,
            &provider.display_name,
            LoginTarget::Catalog(provider),
        ));
    }
    rows.push(LoginRow {
        status: UNCONFIGURED,
        label: CUSTOM_PROVIDER_LABEL.to_owned(),
        target: LoginTarget::Custom,
    });
    if let Some((path, import)) = codex {
        rows.push(LoginRow {
            status: UNCONFIGURED,
            label: codex_import::label(&path, &import),
            target: LoginTarget::CodexImport(import),
        });
    }

    println!();
    println!("  Available providers:");
    println!();
    for (i, row) in rows.iter().enumerate() {
        println!("  {} {}. {}", row.status, i + 1, row.label);
    }
    println!();

    let choice: usize = stdin::prompt(&format!("  Select [1-{}]: ", rows.len()))
        .await?
        .parse()
        .context("enter a number")?;

    let Some(row) = choice.checked_sub(1).and_then(|i| rows.into_iter().nth(i)) else {
        bail!("invalid selection");
    };
    match row.target {
        LoginTarget::Provider(slug) => login_provider(&slug, storage).await,
        LoginTarget::Catalog(provider) => login_catalog_provider(provider, storage).await,
        LoginTarget::Custom => login_custom(storage).await,
        LoginTarget::CodexImport(import) => import_codex(&import, config, storage),
    }
}

/// Plugin providers that log in through their own `login` hook and declare
/// no key, so no login row lists them.
fn hooked_login_providers() -> Vec<(String, String)> {
    plugin::auth_providers()
        .into_iter()
        .filter(|(slug, _)| builtin_provider(slug).is_none())
        .collect()
}

async fn login_catalog_provider(provider: &ProviderData, storage: &StateDir) -> Result<()> {
    println!();
    if let Some(ref var) = provider.env_keys.first() {
        println!("  Provider: {} (env: {var})", provider.slug);
    } else {
        println!("  Provider: {}", provider.slug);
    }
    let key = stdin::prompt("  API key: ").await?;
    if key.is_empty() {
        println!("  Skipped (no key entered)");
        return Ok(());
    }
    let creds = ProviderCredentials {
        api_key: key,
        host: None,
    };
    save_provider_credentials(storage, &provider.slug, &creds).context("save credentials")?;
    println!("  \x1b[32m✓\x1b[0m Saved credentials for {}", provider.slug);
    println!(
        "  Credentials: ~/.local/state/maki/auth/{}.json",
        provider.slug
    );
    println!(
        "  You can also set via: {}",
        provider
            .env_keys
            .first()
            .cloned()
            .unwrap_or_else(|| "API key environment variable".to_string())
    );
    Ok(())
}

async fn login_custom(storage: &StateDir) -> Result<()> {
    let slug = slugify(&stdin::prompt("  Provider name: ").await?);
    if slug.is_empty() {
        bail!("provider name cannot be empty");
    }

    println!("  Protocol:");
    println!("    1. openai   (OpenAI-compatible chat completions)");
    println!("    2. anthropic (Anthropic messages API)");
    println!("    3. google   (Google Gemini API)");
    let protocol = match stdin::prompt("  Select [1-3]: ").await?.as_str() {
        "1" | "openai" => "openai",
        "2" | "anthropic" => "anthropic",
        "3" | "google" => "google",
        _ => bail!("invalid protocol selection"),
    };

    let base_url = stdin::prompt("  Base URL: ").await?;
    if base_url.is_empty() {
        bail!("base URL cannot be empty");
    }

    let display_name = format!("Custom ({slug})");
    let api_key_env = format!("{}_API_KEY", slug.to_uppercase().replace('-', "_"));

    let api_key = stdin::prompt("  API key (or Enter to skip): ").await?;

    let mut config = ProvidersConfig::load();
    let provider_def = ProviderDef {
        display_name: Some(display_name),
        protocol: Some(
            protocol
                .parse()
                .map_err(|e: String| color_eyre::eyre::eyre!("{e}"))?,
        ),
        base_url: Some(base_url),
        api_key_env: Some(api_key_env),
        discover_models: true,
        ..Default::default()
    };

    let has_key = !api_key.is_empty();
    if has_key {
        let creds = ProviderCredentials {
            api_key,
            host: None,
        };
        save_provider_credentials(storage, &slug, &creds).context("save credentials")?;
    }

    config.upsert(slug.clone(), provider_def.clone());
    config.save().context("save providers.toml")?;

    println!();
    print_custom_provider(&slug, &provider_def, has_key);

    Ok(())
}

/// What a new `providers.toml` entry still needs before its first request.
fn print_custom_provider(slug: &str, def: &ProviderDef, has_saved_key: bool) {
    println!("  {CONFIGURED} Configured: {slug}");
    if let Some(url) = &def.base_url {
        println!("  Endpoint: {url}");
    }
    if has_saved_key {
        println!("  Credentials: ~/.local/state/maki/auth/{slug}.json");
    } else if def.api_key.is_none() {
        println!(
            "  Set API key via: {} or run: maki auth login {slug}",
            resolve_api_key_env(slug, Some(def))
        );
    }
    println!("  Use with: maki -m {slug}/<model>");
}

fn import_codex(import: &CodexImport, config: ProvidersConfig, storage: &StateDir) -> Result<()> {
    let model = codex_import::import(import, config, storage).context("save providers.toml")?;

    println!();
    for (slug, def) in &import.providers {
        print_custom_provider(slug, def, false);
    }
    if let Some(model) = model {
        println!("  Default model: {model}");
    }
    for (slug, key) in &import.unsupported {
        println!("  Skipped {slug}: `{key}` has no providers.toml equivalent");
    }
    Ok(())
}

async fn select_plan(
    slug: &str,
    builtin: Option<&'static maki_config::providers::BuiltInProvider>,
    def: Option<&ProviderDef>,
) -> Result<Option<String>> {
    let plans = builtin.and_then(|b| b.plans);
    if plans.is_none_or(|p| p.len() <= 1) {
        if let Some(d) = def {
            return Ok(d.plan.clone());
        }
        return Ok(None);
    }
    let plans = plans.unwrap();

    if let Some(d) = def
        && d.plan.is_some()
    {
        return Ok(d.plan.clone());
    }

    println!();
    println!("  {} plan:", resolve_display_name(slug, def));
    for (i, (_key, plan)) in plans.iter().enumerate() {
        println!("    {}. {} ({})", i + 1, plan.display_name, plan.base_url);
    }
    println!();
    let choice: usize = stdin::prompt(&format!("  Select [1-{}]: ", plans.len()))
        .await?
        .parse()
        .context("enter a number")?;
    if choice == 0 || choice > plans.len() {
        bail!("invalid plan selection");
    }
    Ok(Some(plans[choice - 1].0.to_string()))
}

async fn prompt_host_url(
    slug: &str,
    display_name: &str,
    def: Option<&ProviderDef>,
) -> Result<String> {
    let default = resolve_base_url(slug, def).unwrap_or_default();
    let url = stdin::prompt(&format!("  {display_name} host URL [{default}]: ")).await?;

    Ok(if url.is_empty() { default } else { url })
}

async fn prompt_api_key(url: Option<&str>, display_name: &str, optional: bool) -> Result<String> {
    if let Some(url) = url {
        if let Err(e) = maki_providers::open_url(url) {
            tracing::warn!(error = %e, "failed to open browser");
        }
        println!("  Opened {} in your browser.", url);
    }
    let question = if optional {
        format!("  {display_name} API key (or Enter to skip): ")
    } else {
        format!("  {display_name} API key: ")
    };
    Ok(stdin::prompt(&question).await?)
}

pub async fn auth_logout(provider: &str, storage: &StateDir) -> Result<()> {
    let slug = slugify(provider);
    match provider {
        "openai" => openai_auth::logout(storage)?,
        "xai" => xai_auth::logout(storage)?,
        "copilot" => copilot_auth::logout(storage)?,
        _ => {
            // Logging out forgets every credential maki keeps for the slug,
            // whichever way it was saved, so it never depends on the plugin
            // cooperating. The hook goes first, while a token it may want to
            // revoke upstream still exists, and a hook that fails is reported
            // only once the local credentials are gone.
            let hook = plugin::logout(&slug).await;
            let removed_key =
                delete_provider_credentials(storage, &slug).context("delete credentials")?;
            let removed_login = {
                let _lock = lock_credentials_async(storage, &slug).await;
                delete_plugin_auth(storage, &slug).context("delete plugin login")?
            };
            if removed_key {
                println!("Removed credentials for '{slug}'.");
            }
            if removed_login {
                println!("Removed the plugin login for '{slug}'.");
            }
            let mut config = ProvidersConfig::load();
            if config.remove(&slug) {
                config.save().context("save providers.toml")?;
            }
            let hooked = hook.with_context(|| {
                format!("removed the local credentials for '{slug}', but its logout hook failed")
            })?;
            if !(hooked || removed_key || removed_login) {
                println!("No credentials stored for '{slug}'.");
            }
        }
    }
    Ok(())
}

pub async fn auth_status(storage: &StateDir) -> Result<()> {
    let config = ProvidersConfig::load();
    let builtins = all_builtins();

    println!();
    for b in &builtins {
        let def = config.get(b.slug);
        let display = resolve_display_name(b.slug, def);

        if load_tokens(storage, b.slug).is_some() {
            println!("  \x1b[32m✓\x1b[0m {:<14} {} (oauth)", b.slug, display);
        } else if load_plugin_auth(storage, b.slug).is_some() {
            println!("  {CONFIGURED} {:<14} {} (plugin login)", b.slug, display);
        } else if let Some(creds) = load_provider_credentials(storage, b.slug) {
            let plan_info = def
                .and_then(|d| d.plan.as_deref())
                .map(|p| format!(" ({})", p))
                .unwrap_or_default();
            let masked = if creds.api_key.len() > 8 {
                format!(
                    "{}...{}",
                    &creds.api_key[..4],
                    &creds.api_key[creds.api_key.len() - 4..]
                )
            } else {
                "****".to_string()
            };
            println!(
                "  \x1b[32m✓\x1b[0m {:<14} {} (key: {}){}",
                b.slug, display, masked, plan_info
            );
        } else if env::var(b.default_api_key_env).is_ok() {
            println!(
                "  \x1b[33m~\x1b[0m {:<14} {} (via {})",
                b.slug, display, b.default_api_key_env
            );
        } else if def.is_some_and(|d| d.base_url.is_some()) {
            println!("  \x1b[34m●\x1b[0m {:<14} {} (configured)", b.slug, display);
        } else {
            println!(
                "  \x1b[31m✗\x1b[0m {:<14} {} (run: maki auth login {})",
                b.slug, display, b.slug
            );
        }
    }

    for (slug, display) in hooked_login_providers() {
        if load_plugin_auth(storage, &slug).is_some() {
            println!("  {CONFIGURED} {slug:<14} {display} (plugin login)");
        } else {
            println!("  \x1b[31m✗\x1b[0m {slug:<14} {display} (run: maki auth login {slug})");
        }
    }

    for (slug, def) in &config.providers {
        // 'opencode' could show up here, when the user configured free models on that provider.
        if builtin_provider(slug).is_some()
            || plugin::is_registered(slug)
            || (slug == "opencode" && def.enable_free_models.is_some())
        {
            continue;
        }
        let display = def.display_name.as_deref().unwrap_or(slug);
        if let Some(creds) = load_provider_credentials(storage, slug) {
            println!(
                "  \x1b[32m✓\x1b[0m {:<14} {} (key: {})",
                slug,
                display,
                creds.masked_api_key()
            );
        } else {
            let default_env = format!("{}_API_KEY", slug.to_uppercase().replace('-', "_"));
            let env_var = def.api_key_env.as_deref().unwrap_or(&default_env);
            if env::var(env_var).is_ok() {
                println!(
                    "  \x1b[33m~\x1b[0m {:<14} {} (via {})",
                    slug, display, env_var
                );
            } else {
                println!(
                    "  \x1b[31m✗\x1b[0m {:<14} {} (run: maki auth login {})",
                    slug, display, slug
                );
            }
        }
    }
    // Catalog providers from models.dev
    let catalog_entries = catalog_providers().await;
    if !catalog_entries.is_empty() {
        println!("  \x1b[1mCatalog Providers (models.dev):\x1b[0m");
        for entry in &catalog_entries {
            if let Some(creds) = load_provider_credentials(storage, &entry.slug) {
                println!(
                    "  \x1b[32m✓\x1b[0m {:<14} {} (key: {})",
                    entry.slug,
                    entry.display_name,
                    creds.masked_api_key()
                );
            } else if let Some(env) = entry.env_key_set() {
                println!(
                    "  \x1b[33m~\x1b[0m {:<14} {} (via {})",
                    entry.slug, entry.display_name, env
                );
            } else {
                println!(
                    "  \x1b[31m✗\x1b[0m {:<14} {} (run: maki auth login {})",
                    entry.slug, entry.display_name, entry.slug
                );
            }
        }
        println!();
    }

    Ok(())
}

pub async fn models(
    no_plugins: bool,
    no_jit: bool,
    refresh: bool,
    trust_mode: TrustMode,
) -> Result<()> {
    // Model listing calls plugin hooks, so the host outlives the fetch.
    let (_host, config) = super::cli_stack(no_plugins, no_jit, trust_mode).await?;

    let mut refresh_failure = None;
    if refresh {
        match maki_providers::refresh_catalog().await {
            Ok(true) => eprintln!("models.dev catalog has been refreshed"),
            Ok(false) => eprintln!(
                "models.dev cache has been refreshed; plugins had already loaded the catalog, so the next run lists the new one"
            ),
            Err(e) => refresh_failure = Some(e),
        }
    }

    fetch_all_models(
        &config.provider.model_policy,
        |batch| {
            for model in batch.models {
                println!("{model}");
            }
            if let ProviderStatus::Failed(warning) = batch.status {
                eprintln!("warning: {warning}");
            }
        },
        None,
    )
    .await;

    if let Some(e) = refresh_failure {
        bail!("catalog refresh failed, keeping existing cache: {e}");
    }
    Ok(())
}

pub async fn index(
    path: &str,
    no_plugins: bool,
    no_jit: bool,
    trust_mode: TrustMode,
) -> Result<()> {
    // Load-bearing binding: `index` is a Lua builtin, and dropping the host
    // stops the Lua thread the tool runs on.
    let (_host, _config) = super::cli_stack(no_plugins, no_jit, trust_mode).await?;

    let abs_path = Path::new(path)
        .canonicalize()
        .unwrap_or_else(|_| Path::new(path).to_path_buf());
    let input = serde_json::json!({"path": abs_path.to_str().unwrap_or(path)});
    let reg = ToolRegistry::global_arc();
    let entry = reg
        .get("index")
        .ok_or_else(|| color_eyre::eyre::eyre!("index tool not registered"))?;
    let inv = entry
        .tool
        .parse(&input)
        .map_err(|e| color_eyre::eyre::eyre!("parse index input: {e}"))?;
    let ctx = maki_agent::tools::cli_tool_ctx();
    let result = inv.execute(&ctx).await;
    match result.output {
        Ok(output) => print!("{}", output.as_text()),
        Err(e) => bail!("index failed: {e}"),
    }
    Ok(())
}

pub async fn mcp_auth(server: &str, storage: &StateDir, trust_mode: TrustMode) -> Result<()> {
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    let trust = project::resolve(storage, &cwd, trust_mode);
    super::report_warnings(trust.notices());
    let (config, _) = mcp_config::load_config(&cwd, trust.project_config);
    let raw = config
        .mcp
        .get(server)
        .ok_or_else(|| color_eyre::eyre::eyre!("unknown MCP server: {server}"))?;
    let origin = config.origins.get(server).cloned().unwrap_or_default();
    let (url, oauth, ca_file) =
        match mcp_config::parse_server(server.to_owned(), raw.clone(), &origin)?.transport {
            mcp_config::Transport::Http {
                url,
                oauth,
                ca_file,
                ..
            } => (url, oauth, ca_file),
            _ => color_eyre::eyre::bail!("server '{server}' is not an HTTP transport"),
        };
    mcp_oauth::authenticate(
        server,
        &url,
        None,
        storage,
        mcp_oauth::Interaction::Cli,
        oauth,
        ca_file.as_deref(),
    )
    .await?;
    eprintln!("Successfully authenticated with MCP server '{server}'");
    Ok(())
}

pub fn mcp_logout(server: &str, storage: &StateDir) -> Result<()> {
    let deleted = maki_storage::auth::delete_mcp_auth(storage, server)?;
    if deleted {
        eprintln!("Removed OAuth credentials for MCP server '{server}'");
    } else {
        eprintln!("No stored credentials for MCP server '{server}'");
    }
    Ok(())
}

pub async fn prompt(
    PromptArgs {
        variant,
        plan,
        tools,
        names,
    }: PromptArgs,
    host_prompt: HostPrompt,
    no_plugins: bool,
    no_jit: bool,
    trust_mode: TrustMode,
) -> Result<()> {
    use maki_agent::agent::{load_instruction_text, plan_mode_update};
    use maki_agent::prompt::PromptId;
    use maki_agent::template;
    use maki_agent::tools::{
        DescriptionContext, RequestTools, ToolAudience, ToolFilter, ToolRegistry,
    };
    use maki_providers::Model;

    if plan && !matches!(variant, PromptVariant::System) {
        bail!("--plan can only be used with the 'system' prompt variant");
    }

    let (host, config) = super::cli_stack(no_plugins, no_jit, trust_mode).await?;

    let vars = template::env_vars();
    let reg = ToolRegistry::global_arc();

    if tools {
        let ctx = DescriptionContext {
            filter: &ToolFilter::All,
            audience: ToolAudience::MAIN,
            workflow: false,
            mcp: false,
        };
        let defs = reg.described_definitions(&vars, &ctx, true, true).await;
        if names {
            for name in defs
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["name"].as_str())
            {
                println!("{name}");
            }
        } else {
            println!("{}", serde_json::to_string_pretty(&defs)?);
        }
        return Ok(());
    }

    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    let instructions = load_instruction_text(&cwd.to_string_lossy(), &config.agent.instructions);
    let slots = host.event_handle().collect_prompt_slots(None).await;

    let output = match variant {
        PromptVariant::System => {
            let model_spec = config
                .provider
                .default_model
                .as_deref()
                .unwrap_or("anthropic/claude-sonnet-4-20250514");
            let model = Model::from_spec_or_warm_catalog(model_spec)
                .await
                .context("invalid default model")?;
            let prompt = host_prompt
                .context(
                    &vars,
                    &instructions,
                    &slots,
                    &model,
                    RequestTools::default(),
                )
                .system;
            // Plan mode reaches the model as a context update after the
            // prompt, so this shows that message too.
            if plan {
                format!(
                    "{prompt}\n\n{}",
                    plan_mode_update(Path::new(PLAN_PREVIEW_PATH), &slots)
                )
            } else {
                prompt
            }
        }
        PromptVariant::Research => slots.render(PromptId::Research, &vars, &instructions),
        PromptVariant::General => slots.render(PromptId::General, &vars, &instructions),
    };

    print!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const CATALOG_SLUG: &str = "fireworks-ai";
    const OTHER_CATALOG_SLUG: &str = "togetherai";

    #[test_case(&[], false ; "unloaded_catalog_rules_nothing_out")]
    #[test_case(&[CATALOG_SLUG], false ; "slug_in_loaded_catalog")]
    #[test_case(&[OTHER_CATALOG_SLUG], true ; "slug_missing_from_loaded_catalog")]
    fn known_outside_catalog_needs_a_loaded_catalog(catalog: &[&str], expected: bool) {
        let catalog_slugs: Vec<String> = catalog.iter().map(ToString::to_string).collect();
        assert_eq!(
            known_outside_catalog(CATALOG_SLUG, &catalog_slugs),
            expected
        );
    }
}
