#![cfg(unix)]

use std::sync::Arc;

use maki_providers::test_support::{Canned, isolated_home, serve};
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

#[test]
fn a_prompt_is_answered_and_quitting_restores_the_terminal() {
    let home = isolated_home();
    let (base_url, requests) = serve(SCRIPT);
    let tui = Engine::new(
        "maki".into(),
        Arc::new(Logger::disabled()),
        home.path().join("maki.cast"),
    );
    let execute = |operation| {
        tui.execute(operation)
            .unwrap_or_else(|error| panic!("{error}\n{}", state(&tui).text));
    };
    let wait_for = |text: &str| {
        execute(Operation::WaitLocator {
            query: LocatorQuery::text(text),
            not: false,
            timeout_ms: None,
        });
    };

    execute(Operation::Run(RunOptions {
        backend: Backend::default(),
        program: "sh".into(),
        args: vec![
            "-c".into(),
            FROM_A_SHELL.into(),
            env!("CARGO_BIN_EXE_maki").into(),
            "-m".into(),
            format!("anthropic/{MODEL}"),
        ],
        profile: Default::default(),
        cols: 100,
        rows: 30,
        cwd: Some(home.path().to_string_lossy().into_owned()),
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
    wait_for(MODEL);
    let up = state(&tui);
    for mode in ["alternate_screen", "bracketed_paste", "focus_events"] {
        assert!(up.modes[mode], "{mode}");
    }

    execute(Operation::Submit {
        data: Some(PROMPT.into()),
    });
    wait_for(REPLY);
    execute(Operation::WaitLocator {
        query: LocatorQuery::text(QUEUE_HINT),
        not: true,
        timeout_ms: None,
    });
    execute(Operation::Key {
        keys: vec![QUIT_KEY.into()],
        action: KeyAction::Press,
    });
    execute(Operation::WaitExit { timeout_ms: None });

    let left = state(&tui);
    for mode in TerminalMode::ALL {
        assert_eq!(left.modes[mode.name()], mode.default_enabled(), "{mode:?}");
    }
    assert_eq!(left.mouse_mode, "none");
    assert_eq!(tui.frame().unwrap().keyboard_mode, KeyboardMode::empty());
    assert!(left.text.contains(TTY_RESTORED), "{}", left.text);
    assert_eq!(left.exited, Some(0), "{}", left.text);
    let requests = requests.lock().unwrap();
    let sent = requests
        .iter()
        .find(|request| request.path == MESSAGES_PATH)
        .expect("the prompt was sent");
    assert!(String::from_utf8_lossy(&sent.body).contains(PROMPT));
}
