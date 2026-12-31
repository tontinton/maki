#![cfg(unix)]

use std::fs;
use std::sync::Arc;

use maki_providers::test_support::{Canned, Requests, isolated_home, serve};
use maki_storage::paths;
use tempfile::TempDir;
use tui_test::logger::Logger;
use tui_test::terminal::emu::{KeyboardMode, TerminalMode};
use tui_test::{
    Backend, Engine, KeyAction, LocatorQuery, Operation, OperationResult, RunOptions, State,
    Timeouts,
};

const TIMEOUT_MS: u64 = 30_000;
const PROMPT: &str = "hello from the pty";
const REPLY: &str = "canned reply on screen";
const QUIT_KEY: &str = "Ctrl+C";
/// Shown until the turn ends. Before that, the quit key only cancels the turn.
const QUEUE_HINT: &str = "Queue another prompt...";
/// `serve` hands out a base URL that ends in `/v1`, and the provider adds its own.
const MESSAGES_PATH: &str = "/v1/v1/messages";
const MODELS_PATH: &str = "/v1/v1/models";
const MODEL: &str = "claude-haiku-5-5";
const FILE: &str = "completed-by-its-popup.md";
const MENTION: &str = "look at @completed-by";
const COMPLETED: &str = "look at completed-by-its-popup.md";
const SESSIONS: &str = "Ctrl+R rename";
const OPENED_BY_INIT: &str = "opened as it loads";
const INIT: &str = r#"
maki.async.run(function()
  local buf = maki.ui.buf()
  buf:set_lines({ { { "opened as it loads", "item" } } })
  -- Held, or the GC closes it.
  held = maki.ui.open_win(buf, { focus = false, width = 30, height = 3 })
end)
maki.api.register_command({
  name = "/start",
  nargs = "*",
  handler = function(opts) maki.session.new({ prompt = opts.args, focus = true }) end,
})
"#;
const GRANTS: &str = "[permissions]\nagent = true\nsession_write = true\n";
const TTY_RESTORED: &str = "line settings restored";
/// Raw mode is only visible to the shell maki returns to.
const FROM_A_SHELL: &str = r#"before=$(stty -g)
"$0" "$@"
code=$?
[ "$before" = "$(stty -g)" ] && echo "line settings restored"
exit $code"#;

const ANSWER: Canned = Canned::sse(concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}"#,
    "\n\nevent: content_block_start\n",
    r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    "\n\nevent: content_block_delta\n",
    r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"canned reply on screen"}}"#,
    "\n\nevent: content_block_stop\n",
    r#"data: {"type":"content_block_stop","index":0}"#,
    "\n\nevent: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
    "\n\nevent: message_stop\n",
    r#"data: {"type":"message_stop"}"#,
    "\n\n",
));

const SCRIPT: &[Canned] = &[
    Canned::at(MESSAGES_PATH, ANSWER),
    Canned::at(
        MODELS_PATH,
        Canned::json(200, r#"{"data":[],"has_more":false}"#),
    ),
];

fn state(tui: &Engine) -> Box<State> {
    match tui.execute(Operation::State) {
        Ok(OperationResult::State(state)) => state,
        other => panic!("no terminal state: {other:?}"),
    }
}

/// Maki in a terminal, on a fake provider and a home of its own.
struct Tui {
    engine: Engine,
    requests: Requests,
    home: TempDir,
}

impl Tui {
    fn start(home: TempDir, args: &[&str]) -> Self {
        let (base_url, requests) = serve(SCRIPT);
        let engine = Engine::new(
            "maki".into(),
            Arc::new(Logger::disabled()),
            home.path().join("maki.cast"),
        );
        let maki = [env!("CARGO_BIN_EXE_maki"), "-m"].map(str::to_owned);
        let model = format!("anthropic/{MODEL}");
        let shell = ["-c", FROM_A_SHELL].map(str::to_owned);
        let args = args.iter().map(|&arg| arg.to_owned());
        let tui = Self {
            engine,
            requests,
            home,
        };
        tui.execute(Operation::Run(RunOptions {
            backend: Backend::default(),
            program: "sh".into(),
            args: shell
                .into_iter()
                .chain(maki)
                .chain([model])
                .chain(args)
                .collect(),
            profile: Default::default(),
            cols: 100,
            rows: 30,
            cwd: Some(tui.home.path().to_string_lossy().into_owned()),
            env: vec![
                ("ANTHROPIC_API_KEY".into(), "test".into()),
                ("ANTHROPIC_BASE_URL".into(), base_url),
                // A dead port, so startup neither downloads anything nor lists
                // models with real keys from the environment.
                ("HTTPS_PROXY".into(), "http://127.0.0.1:1".into()),
            ],
            wait_ready: None,
            restart: false,
            timeouts: Timeouts {
                text: Some(TIMEOUT_MS),
                exit: Some(TIMEOUT_MS),
                ..Timeouts::default()
            },
            recording: Default::default(),
            style: Default::default(),
        }));
        tui.wait_for(MODEL);
        tui
    }

    /// With what the user has in his `init.lua`.
    fn with_init(init: &str) -> Self {
        let home = isolated_home();
        let config = paths::config_dir().unwrap();
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("init.lua"), init).unwrap();
        fs::write(config.join("plugin.toml"), GRANTS).unwrap();
        Self::start(home, &[])
    }

    fn execute(&self, operation: Operation) {
        self.engine
            .execute(operation)
            .unwrap_or_else(|error| panic!("{error}\n{}", state(&self.engine).text));
    }

    fn wait(&self, text: &str, not: bool) {
        self.execute(Operation::WaitLocator {
            query: LocatorQuery::text(text),
            not,
            timeout_ms: None,
        });
    }

    fn wait_for(&self, text: &str) {
        self.wait(text, false);
    }

    fn submit(&self, text: &str) {
        self.execute(Operation::Submit {
            data: Some(text.into()),
        });
    }

    fn press(&self, key: &str) {
        self.execute(Operation::Key {
            keys: vec![key.into()],
            action: KeyAction::Press,
        });
    }

    fn sent(&self) -> Option<String> {
        let requests = self.requests.lock().unwrap();
        let sent = requests
            .iter()
            .find(|request| request.path == MESSAGES_PATH)?;
        Some(String::from_utf8_lossy(&sent.body).into_owned())
    }
}

#[test]
fn a_prompt_is_answered_and_quitting_restores_the_terminal() {
    let tui = Tui::start(isolated_home(), &[]);
    let up = state(&tui.engine);
    for mode in ["alternate_screen", "bracketed_paste", "focus_events"] {
        assert!(up.modes[mode], "{mode}");
    }

    tui.submit(PROMPT);
    tui.wait_for(REPLY);
    tui.wait(QUEUE_HINT, true);
    tui.press(QUIT_KEY);
    tui.execute(Operation::WaitExit { timeout_ms: None });

    let left = state(&tui.engine);
    for mode in TerminalMode::ALL {
        assert_eq!(left.modes[mode.name()], mode.default_enabled(), "{mode:?}");
    }
    assert_eq!(left.mouse_mode, "none");
    let frame = tui.engine.frame().unwrap();
    assert_eq!(frame.keyboard_mode, KeyboardMode::empty());
    assert!(left.text.contains(TTY_RESTORED), "{}", left.text);
    assert_eq!(left.exited, Some(0), "{}", left.text);
    assert!(tui.sent().expect("the prompt was sent").contains(PROMPT));
}

/// The popup has the Enter, which would send the unfinished prompt.
#[test]
fn enter_completes_a_path_and_sends_nothing() {
    let home = isolated_home();
    fs::write(home.path().join(FILE), PROMPT).unwrap();
    let tui = Tui::start(home, &[]);
    tui.execute(Operation::Write {
        data: MENTION.into(),
    });
    tui.wait_for(FILE);
    tui.press("Enter");
    tui.wait_for(COMPLETED);
    assert_eq!(tui.sent(), None);
}

/// It loads before there is a tab, and the session it starts by itself gets its prompt.
#[test]
fn an_init_lua_shows_a_window_and_starts_a_session() {
    let tui = Tui::with_init(INIT);
    tui.wait_for(OPENED_BY_INIT);
    tui.submit(&format!("/start {PROMPT}"));
    tui.wait_for(REPLY);
    assert!(tui.sent().expect("the prompt was sent").contains(PROMPT));
}

#[test]
fn a_bare_resume_opens_the_list_of_sessions() {
    let tui = Tui::start(isolated_home(), &["-r"]);
    tui.wait_for(SESSIONS);
}
