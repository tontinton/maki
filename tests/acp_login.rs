use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Lines, Write};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

use maki_providers::test_support::{Canned, isolated_home, serve};
use maki_storage::StateDir;
use maki_storage::auth::{ProviderCredentials, save_provider_credentials};
use maki_storage::model::persist_model;
use maki_storage::paths;
use serde_json::{Value, json};
use tempfile::TempDir;

const AUTH_REQUIRED: i64 = -32000;
const NO_MODELS: Canned = Canned::json(400, "{}");
const LISTING: Canned = Canned::json(200, r#"{"data":[{"id":"listed"}]}"#);

/// A home where nobody logged in.
fn logged_out() -> (TempDir, StateDir) {
    let home = isolated_home();
    let cache = paths::cache_dir().unwrap();
    fs::create_dir_all(&cache).unwrap();
    // A fresh one keeps maki from downloading the models.dev catalog.
    fs::write(cache.join("models-dev-catalog.json"), "{}").unwrap();
    (home, StateDir::resolve().unwrap())
}

/// What `maki auth login` leaves behind.
fn log_in(storage: &StateDir, provider: &str, model: &str) {
    let key = ProviderCredentials {
        api_key: "test".into(),
        host: None,
    };
    save_provider_credentials(storage, provider, &key).unwrap();
    persist_model(storage, model);
}

fn maki(home: &Path) -> Command {
    let mut maki = Command::new(env!("CARGO_BIN_EXE_maki"));
    maki.args(["--no-plugins", "acp"]).current_dir(home);
    // A key or host of whoever runs this test would count as a login, so maki
    // sees only its isolated home and these. Nix may need the library path, and
    // Windows opens no socket without `SystemRoot`.
    let needed = ["PATH", "LD_LIBRARY_PATH", "SystemRoot"];
    let kept = env::vars_os().filter(|(var, value)| {
        Path::new(value).starts_with(home) || needed.iter().any(|n| var.eq_ignore_ascii_case(n))
    });
    maki.env_clear().envs(kept);
    maki
}

struct Editor {
    maki: Child,
    from_maki: Lines<BufReader<ChildStdout>>,
}

impl Editor {
    fn open(maki: &mut Command) -> Self {
        let mut maki = maki
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let from_maki = BufReader::new(maki.stdout.take().unwrap()).lines();
        Self { maki, from_maki }
    }

    fn wait_for(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        self.from_maki
            .by_ref()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .find(wanted)
            .expect("maki sends it")
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": method, "method": method, "params": params });
        writeln!(self.maki.stdin.as_mut().unwrap(), "{request}").unwrap();
        self.wait_for(|answer| answer["id"] == method)
    }

    fn new_session(&mut self, cwd: &Path) -> Value {
        self.ask("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.maki.kill();
        let _ = self.maki.wait();
    }
}

/// Zed keeps the process it started before the login, so that one has to notice.
#[test]
fn an_editor_can_log_in_and_go_on_with_the_same_process() {
    let (home, storage) = logged_out();
    persist_model(&storage, "xai/grok-4");
    let (base_url, _requests) = serve(&[NO_MODELS]);
    let mut editor = Editor::open(
        maki(home.path())
            .env("ANTHROPIC_BASE_URL", &base_url)
            .env("OPENAI_BASE_URL", &base_url),
    );

    let hello = editor.ask(
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": { "auth": { "terminal": true } } }),
    );
    let refused = editor.new_session(home.path());
    assert_eq!(refused["error"]["code"], AUTH_REQUIRED, "{refused}");

    let login_args = hello["result"]["authMethods"][0]["args"].as_array();
    let login = maki(home.path())
        .args(login_args.unwrap().iter().filter_map(Value::as_str))
        .output()
        .unwrap();
    let menu = String::from_utf8_lossy(&login.stdout);
    assert!(menu.contains("Available providers"), "{login:?}");

    for (provider, model) in [
        ("anthropic", "anthropic/claude-haiku-5-5"),
        ("openai", "openai/gpt-5.5"),
    ] {
        log_in(&storage, provider, model);

        let picker = &editor.new_session(home.path())["result"]["configOptions"][0];
        assert_eq!(picker["currentValue"], model);
        let of_provider = format!(r#""value":"{provider}/"#);
        let choices = picker.to_string();
        assert!(choices.matches(&of_provider).count() > 1, "{choices}");
    }

    // Only the server of a custom provider knows its models.
    let (base_url, _requests) = serve(&[LISTING]);
    let config = paths::config_dir().unwrap();
    fs::create_dir_all(&config).unwrap();
    let custom =
        format!("[custom]\nprotocol = 'openai'\nbase_url = '{base_url}'\ndiscover_models = true");
    fs::write(config.join("providers.toml"), custom).unwrap();
    log_in(&storage, "custom", "custom/picked");
    editor.new_session(home.path());
    editor.wait_for(|message| message.to_string().contains(r#""value":"custom/listed""#));
}

/// Naming a model is not logging in, so the first prompt would end the session.
#[test]
fn a_model_from_the_command_line_needs_its_login_too() {
    let (home, _) = logged_out();
    let mut editor = Editor::open(maki(home.path()).args(["-m", "anthropic/claude-haiku-5-5"]));

    let refused = &editor.new_session(home.path())["error"];

    assert_eq!(refused["code"], AUTH_REQUIRED, "{refused}");
    let reason = refused["message"].as_str().unwrap();
    assert!(reason.contains("anthropic"), "{reason}");
}
