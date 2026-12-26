use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Lines, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use maki_providers::test_support::{Canned, isolated_home, serve};
use maki_storage::StateDir;
use maki_storage::auth::{ProviderCredentials, save_provider_credentials};
use maki_storage::model::persist_model;
use maki_storage::paths;
use serde_json::{Value, json};

const API_KEY_ENV_SUFFIX: &str = "_API_KEY";
const LOGINS: [(&str, &str); 2] = [
    ("anthropic", "anthropic/claude-haiku-5-5"),
    ("openai", "openai/gpt-5.5"),
];
const LOGGED_OUT_MODEL: &str = "xai/grok-4";
const AUTH_REQUIRED: i64 = -32000;
const LOGIN_MENU: &str = "Available providers";
/// A fresh one keeps maki from downloading the models.dev catalog.
const CATALOG_CACHE: &str = "models-dev-catalog.json";
const NO_MODELS: Canned = Canned::json(400, "{}");

fn maki(home: &Path) -> Command {
    let mut maki = Command::new(env!("CARGO_BIN_EXE_maki"));
    maki.args(["--no-plugins", "acp"]).current_dir(home);
    // A key of whoever runs this test would count as a login.
    for (var, _) in env::vars_os() {
        if var.to_string_lossy().ends_with(API_KEY_ENV_SUFFIX) {
            maki.env_remove(var);
        }
    }
    maki
}

struct Editor {
    maki: Child,
    to_maki: ChildStdin,
    from_maki: Lines<BufReader<ChildStdout>>,
}

impl Editor {
    fn open(mut maki: Command) -> Self {
        let mut maki = maki
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            to_maki: maki.stdin.take().unwrap(),
            from_maki: BufReader::new(maki.stdout.take().unwrap()).lines(),
            maki,
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": method, "method": method, "params": params });
        writeln!(self.to_maki, "{request}").unwrap();
        self.from_maki
            .by_ref()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .find(|answer| answer["id"] == method)
            .expect("maki answers")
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
    let home = isolated_home();
    let cache = paths::cache_dir().unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join(CATALOG_CACHE), "{}").unwrap();
    let storage = StateDir::resolve().unwrap();
    persist_model(&storage, LOGGED_OUT_MODEL);
    let (base_url, _requests) = serve(&[NO_MODELS]);
    let mut command = maki(home.path());
    command
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("OPENAI_BASE_URL", &base_url);
    let mut editor = Editor::open(command);

    let hello = editor.ask(
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": { "auth": { "terminal": true } } }),
    );
    let refused = editor.new_session(home.path());
    assert_eq!(refused["error"]["code"], AUTH_REQUIRED, "{refused}");

    let login_args = hello["result"]["authMethods"][0]["args"]
        .as_array()
        .unwrap();
    let login = maki(home.path())
        .args(login_args.iter().map(|arg| arg.as_str().unwrap()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let menu = String::from_utf8_lossy(&login.stdout);
    assert!(menu.contains(LOGIN_MENU), "{login:?}");

    for (provider, model) in LOGINS {
        let key = ProviderCredentials {
            api_key: "test".into(),
            host: None,
        };
        save_provider_credentials(&storage, provider, &key).unwrap();
        persist_model(&storage, model);

        let opened = editor.new_session(home.path());
        let picker = &opened["result"]["configOptions"][0];
        assert_eq!(picker["currentValue"], model, "{opened}");
        let choices = picker["options"].as_array().unwrap().iter();
        let of_provider = choices
            .filter(|choice| choice["value"].as_str().unwrap().starts_with(provider))
            .count();
        assert!(of_provider > 1, "{opened}");
    }
}
