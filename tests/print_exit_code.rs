use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use maki_providers::test_support::{Canned, isolated_home, serve};
use maki_storage::paths;

/// A 400, which no provider retries.
const REFUSED: Canned = Canned::json(
    400,
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"refused by the test"}}"#,
);
const FAILED_RUN: i32 = 1;

fn refused_run(home: &Path) -> Output {
    let (base_url, _requests) = serve(&[REFUSED]);
    Command::new(env!("CARGO_BIN_EXE_maki"))
        .args(["-p", "--no-plugins", "--output-format", "json"])
        .args(["-m", "anthropic/claude-haiku-5-5", "hi"])
        .current_dir(home)
        .env("ANTHROPIC_API_KEY", "test")
        .env("ANTHROPIC_BASE_URL", base_url)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn a_failed_print_run_exits_non_zero() {
    let home = isolated_home();

    let output = refused_run(home.path());
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains(r#""is_error":true"#), "{output:?}");
    assert_eq!(output.status.code(), Some(FAILED_RUN), "{output:?}");
}

/// None of its denies count, and stderr is all that says so.
#[test]
fn a_print_run_names_a_permissions_file_it_cannot_read() {
    let home = isolated_home();
    let file = paths::config_dir().unwrap().join("permissions.toml");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "[bash\ndeny = [\"rm *\"]\n").unwrap();

    let output = refused_run(home.path());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(file.to_str().unwrap()), "{output:?}");
}
