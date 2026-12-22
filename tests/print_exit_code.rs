use std::process::{Command, Stdio};

use maki_providers::test_support::{Canned, isolated_home, serve};

/// A 400, which no provider retries.
const REFUSED: Canned = Canned::json(
    400,
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"refused by the test"}}"#,
);
const FAILED_RUN: i32 = 1;

#[test]
fn a_failed_print_run_exits_non_zero() {
    let home = isolated_home();
    let (base_url, _requests) = serve(&[REFUSED]);

    let output = Command::new(env!("CARGO_BIN_EXE_maki"))
        .args(["-p", "--no-plugins", "--output-format", "json"])
        .args(["-m", "anthropic/claude-haiku-5-5", "hi"])
        .current_dir(home.path())
        .env("ANTHROPIC_API_KEY", "test")
        .env("ANTHROPIC_BASE_URL", base_url)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains(r#""is_error":true"#), "{output:?}");
    assert_eq!(output.status.code(), Some(FAILED_RUN), "{output:?}");
}
