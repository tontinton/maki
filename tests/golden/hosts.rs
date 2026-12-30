//! The background hosts, one per folder, with whole processes: editors on `maki acp
//! --attach` that start them, and the commands that see and stop them.

use std::fs::{self, DirBuilder, File, Permissions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;

use serde_json::{Value, json};
use test_case::test_case;

use crate::acp::{answers, prompt, request};
use crate::harness::{HANG_GUARD, Peer, Sandbox, unread};
use crate::remote::{Remote, poll};
use crate::scripted_provider::{ScriptedProvider, Turn, gate};

const ATTACH_ARGS: [&str; 2] = ["acp", "--attach"];
const STATUS_ARGS: [&str; 2] = ["serve", "status"];
const STOP_ARGS: [&str; 2] = ["serve", "stop"];
const LIST_ARGS: [&str; 3] = ["session", "list", "--global"];
const TRUST_ARGS: [&str; 3] = ["trust", "add", "--yes"];
const DISTRUST_ARGS: [&str; 2] = ["trust", "remove"];
const INITIALIZE_ID: u64 = 0;
const NEW_ID: u64 = 1;
const OTHER_ID: u64 = 2;
const PROMPT_ID: u64 = 3;
const PROMPT: &str = "Say hi";
const ANSWER: &str = "Hi.";
const OTHER_FOLDER: &str = "other";
const PROJECT_DIR: &str = ".maki";
const PROJECT_INIT: &str = "init.lua";
const LIVE_MARK: &str = "[live]";
const AT_WORK: &str = "is at work";
const NO_FOLDER: &str = "cannot make a folder";
const COMMAND_FAILED: &str = "the command failed";
const HOST_ARGS: [&str; 2] = ["host", "--socket"];
const PRIVATE_DIR: &str = "hosts";
const PRIVATE_DIR_MODE: u32 = 0o700;
const SOCKET_FILE: &str = "a.sock";
const SOCKET_MODE: u32 = 0o600;
const LOCK_FILE: &str = "a.lock";
const BROKEN_INIT: &str = "error('does not load')";
const BROKEN: &str = "does not load";
const NOT_LISTED: &str = "the list never shows the session that runs in the host";
const NOT_ONE_HOST: &str = "the folder does not have exactly one host";
const OUTLIVED_TRUST: &str = "a host ran on once its trust was taken back";
const CUT_OFF: &str = "a trust that was given ended a host at work";

struct Machine {
    sandbox: Sandbox,
    provider: ScriptedProvider,
    remote: Remote,
}

impl Machine {
    fn new(turns: Vec<Turn>) -> Self {
        let sandbox = Sandbox::new();
        let provider = ScriptedProvider::start(turns);
        let remote = Remote::new(&sandbox, &provider);
        Self {
            sandbox,
            provider,
            remote,
        }
    }

    /// The project comes with an `init.lua`, which loads only once it is trusted.
    fn ships(&self, init: &str) {
        let project = self.sandbox.cwd().join(PROJECT_DIR);
        fs::create_dir(&project).expect(NO_FOLDER);
        fs::write(project.join(PROJECT_INIT), init).expect(NO_FOLDER);
    }

    /// Started, and not waited for.
    fn editor(&self) -> Peer {
        let mut command = self.remote.command(&self.sandbox, &self.provider);
        command.args(ATTACH_ARGS);
        let mut editor = Peer::spawn(command);
        let params = json!({"protocolVersion": 1, "clientCapabilities": {}});
        editor.send(request(INITIALIZE_ID, "initialize", params));
        editor
    }

    /// What `maki ARGS` says, stdout ahead of stderr.
    fn says(&self, args: &[&str], folder: Option<&Path>) -> String {
        let mut command = self.remote.command(&self.sandbox, &self.provider);
        let output = command
            .args(args)
            .args(folder)
            .output()
            .expect(COMMAND_FAILED);
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(output.status.success(), "{COMMAND_FAILED}: {said}");
        said
    }
}

fn new_session(id: u64, folder: &Path) -> Value {
    request(id, "session/new", json!({"cwd": folder, "mcpServers": []}))
}

fn opened(editor: &mut Peer, id: u64) -> Value {
    let opened = editor.expect("the session/new response", answers(id));
    let session = opened["result"]["sessionId"].clone();
    assert!(session.is_string(), "{opened}");
    session
}

/// Its `init.lua` would end it with an error.
#[test_case(true, Some(0) ; "beside_another_host")]
#[test_case(false, Some(1) ; "alone")]
fn a_host_has_the_folder_before_it_loads_the_project(is_served: bool, code: Option<i32>) {
    let machine = Machine::new(Vec::new());
    machine.ships(BROKEN_INIT);
    machine.says(&TRUST_ARGS, None);
    let dir = machine.sandbox.home().join(PRIVATE_DIR);
    DirBuilder::new()
        .mode(PRIVATE_DIR_MODE)
        .create(&dir)
        .expect(NO_FOLDER);
    let socket = dir.join(SOCKET_FILE);
    let _other = is_served.then(|| {
        let lock = File::create(dir.join(LOCK_FILE)).expect(NO_FOLDER);
        lock.lock().expect(NO_FOLDER);
        let listener = UnixListener::bind(&socket).expect(NO_FOLDER);
        fs::set_permissions(&socket, Permissions::from_mode(SOCKET_MODE)).expect(NO_FOLDER);
        (lock, listener)
    });

    let mut host = machine.remote.command(&machine.sandbox, &machine.provider);
    host.args(HOST_ARGS)
        .arg(&socket)
        .arg("--")
        .arg(machine.sandbox.cwd());
    let host = host.output().expect(COMMAND_FAILED);

    let said = String::from_utf8_lossy(&host.stderr);
    assert_eq!(host.status.code(), code, "{said}");
    assert_eq!(said.contains(BROKEN), !is_served, "{said}");
}

/// Both find none, so both start one. A third process sees what became of it.
#[test]
fn two_clients_at_once_get_one_host() {
    let machine = Machine::new(vec![Turn::Text(ANSWER)]);
    let mut editors = [machine.editor(), machine.editor()];
    for editor in &mut editors {
        editor.send(new_session(NEW_ID, machine.sandbox.cwd()));
    }
    let [session, _] = editors.each_mut().map(|editor| opened(editor, NEW_ID));

    let status = machine.says(&STATUS_ARGS, None);
    assert_eq!(status.lines().count(), 1, "{NOT_ONE_HOST}: {status}");
    assert!(
        status.contains("2 session(s), idle"),
        "{NOT_ONE_HOST}: {status}"
    );

    let [mut editor, other] = editors;
    editor.send(prompt(PROMPT_ID, &session, PROMPT));
    editor.expect("the answer", answers(PROMPT_ID));
    editor.finish();
    other.finish();
    // The answer does not wait for the disk (decision 36), which the list is read from.
    let is_listed = || machine.says(&LIST_ARGS, None).contains(LIVE_MARK);
    assert!(poll(HANG_GUARD, is_listed), "{NOT_LISTED}");
}

/// One connection of an editor opens threads in any project. Each runs under the config of
/// its own.
#[test]
fn an_editor_gets_a_host_for_each_folder() {
    let machine = Machine::new(Vec::new());
    let folder = machine.sandbox.cwd();
    let other = machine.sandbox.home().join(OTHER_FOLDER);
    fs::create_dir(&other).expect(NO_FOLDER);
    let mut editor = machine.editor();
    editor.send(new_session(NEW_ID, folder));
    opened(&mut editor, NEW_ID);
    editor.send(new_session(OTHER_ID, &other));
    opened(&mut editor, OTHER_ID);

    let status = machine.says(&STATUS_ARGS, None);
    assert_eq!(status.matches("1 session(s)").count(), 2, "{status}");
    let hosts = machine.remote.hosts();

    editor.finish();
    machine.says(&STOP_ARGS, Some(&other));
    let left = machine.says(&STATUS_ARGS, None);
    assert_eq!(left.lines().count(), 1, "{left}");
    assert!(left.contains(&folder.display().to_string()), "{left}");
    machine.says(&STOP_ARGS, None);
    machine.remote.outlives(&hosts);
}

/// A run goes on under a trust that was given meanwhile, and ends with one that was taken
/// back before the command returns.
#[test]
fn only_a_trust_that_is_taken_back_ends_a_run() {
    let [(first, opens_first), (second, opens_second)] = [gate(), gate()];
    let gated = |gate| Turn::Gated {
        gate,
        then: Box::new(Turn::Text(ANSWER)),
    };
    let machine = Machine::new(vec![gated(first), gated(second)]);
    machine.ships("");
    let mut editor = machine.editor();
    editor.send(new_session(NEW_ID, machine.sandbox.cwd()));
    let session = opened(&mut editor, NEW_ID);
    let hosts = machine.remote.hosts();
    assert_eq!(hosts.len(), 1, "{NOT_ONE_HOST}");

    editor.send(prompt(PROMPT_ID, &session, PROMPT));
    opens_first.await_request();
    let said = machine.says(&TRUST_ARGS, None);
    assert!(said.contains(AT_WORK), "{said}");
    assert_eq!(machine.remote.hosts(), hosts, "{CUT_OFF}");
    opens_first.open();
    let answer = editor.expect("the answer", answers(PROMPT_ID));
    assert!(answer["error"].is_null(), "{CUT_OFF}: {answer}");

    editor.send(prompt(OTHER_ID, &session, PROMPT));
    opens_second.await_request();
    machine.says(&DISTRUST_ARGS, None);
    let left = machine.remote.hosts();
    assert!(!left.contains(&hosts[0]), "{OUTLIVED_TRUST}");
    let answer = editor.expect("the answer", answers(OTHER_ID));
    assert!(answer["error"].is_object(), "{answer}");
}

/// `trust remove` says that it took the trust back before it ends the hosts.
#[test_case(false ; "stdout")]
#[test_case(true ; "stdout_and_stderr")]
fn a_trust_is_taken_back_with_nobody_to_tell(with_stderr: bool) {
    let machine = Machine::new(Vec::new());
    machine.ships("");
    machine.says(&TRUST_ARGS, None);
    let mut editor = machine.editor();
    editor.send(new_session(NEW_ID, machine.sandbox.cwd()));
    opened(&mut editor, NEW_ID);
    let hosts = machine.remote.hosts();
    assert_eq!(hosts.len(), 1, "{NOT_ONE_HOST}");

    let mut distrust = machine.remote.command(&machine.sandbox, &machine.provider);
    distrust.args(DISTRUST_ARGS);
    let run = unread(distrust, with_stderr);

    assert!(run.status.success(), "{COMMAND_FAILED}: {run:?}");
    let left = machine.remote.hosts();
    assert!(!left.contains(&hosts[0]), "{OUTLIVED_TRUST}");
}
