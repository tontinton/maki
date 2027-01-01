//! A host behind its socket, and how clients reach and start it. What needs whole processes
//! is in the goldens (`tests/golden/remote_tui.rs`).

use std::env;
use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::future::Future;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use maki_agent::{CancelToken, CancelTrigger};
use maki_protocol::{
    ApiError, AskAnswer, AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey,
    Ending, ExcludedTools, OpenSession, PermissionAnswer, Policy, PromptInput, QuestionMode,
    SessionApi, SessionEvent, SessionId, StartConfig, Subscriber, SubscriptionId,
};
use maki_server::testing::sessions::{block, log_in};
use maki_server::testing::{ScriptedProvider, Turn, Watch, guarded_call, local_host};
use maki_server::{HostSettings, LocalHost};
use maki_storage::StateDir;
use rustix::process::Signal;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex, split};
use tokio::net::UnixListener;
use tokio::process::Command as Process;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, pause, resume, sleep, sleep_until, timeout};
use tokio_util::task::AbortOnDropHandle;

use super::agent::{AGENT_VAR, RETAKE_POLL, use_lent_agent};
use super::host::{IDLE_LIMIT, Listening};
use super::socket::{Place, connect};
use super::start::{HOST_BEGINS, INTERACTIVE_LIMIT, Launcher, StartError, canonical, greeted};
use super::{HostDialer, Status, Wants, carry, live_sessions, status, stop, stop_if_idle};
use crate::connection::{Connection, Handler, lock};
use crate::front::INITIALIZE;
use crate::remote_host::{Dialed, Dialer, RemoteHost, Unreached};
use crate::testing::PIPE_CAPACITY;

const CLIENT: &str = "daemon-tests";
const REPLY: &str = "fixed";
const LOCK_EXTENSION: &str = "lock";
const GUARDED: &str = "toolu_guarded";
/// Real time, for a test on a clock that runs.
const HANG_GUARD: Duration = Duration::from_secs(30);

const TAKEN: &str = "nobody else serves the folder";
const NOT_REACHED: &str = "the client reaches the host";
const HUNG: &str = "the host did not end in time";
const ENDED_EARLY: &str = "the host ended while somebody needed it";
const TWO_HOSTS: &str = "two hosts serve one folder";
const LOST: &str = "a session was not on disk when the next host took the folder";
const NOT_REFUSED: &str = "a client of another wire was served";
const LOST_OR_REPEATED: &str = "an event was lost or repeated across the dropped link";
const NO_ASK: &str = "the run asks";

/// One folder, the state it is served from, and what its host answers.
struct Rig {
    state: TempDir,
    folder: TempDir,
}

/// A host that serves until the trigger is dropped.
struct Served {
    host: Arc<LocalHost>,
    ended: JoinHandle<()>,
    stop: CancelTrigger,
}

impl Rig {
    fn new() -> Self {
        Self {
            state: TempDir::new().unwrap(),
            folder: TempDir::new().unwrap(),
        }
    }

    fn storage(&self) -> StateDir {
        StateDir::from_path(self.state.path().to_path_buf())
    }

    fn folder(&self) -> PathBuf {
        canonical(self.folder.path()).unwrap()
    }

    fn place(&self) -> Place {
        Place::of(&self.storage(), &self.folder()).unwrap()
    }

    /// Has the lock file say what one of a build without a wire says.
    fn change_wire(&self) {
        let record = format!("{}\n{}", process::id(), self.folder().display());
        fs::write(self.place().socket().with_extension(LOCK_EXTENSION), record).unwrap();
    }

    async fn listening(&self) -> Option<Listening> {
        Listening::at(&self.place(), &self.folder()).await.unwrap()
    }

    fn host(&self, script: Vec<Turn>) -> Arc<LocalHost> {
        let settings = HostSettings {
            folder: Some(self.folder()),
            ..HostSettings::default()
        };
        let provider = ScriptedProvider::new(script);
        Arc::new(local_host(provider, self.storage(), settings))
    }

    async fn serve(&self, script: Vec<Turn>) -> Served {
        let listening = self.listening().await.expect(TAKEN);
        let host = self.host(script);
        let (stop, stopped) = CancelToken::new();
        let ended = tokio::spawn(listening.serve(Arc::clone(&host), IDLE_LIMIT, stopped));
        Served { host, ended, stop }
    }

    async fn attach(&self) -> (RemoteHost, Arc<Bridged>) {
        let bridged = Arc::new(Bridged {
            place: self.place(),
            links: Mutex::default(),
        });
        let dialer: Arc<dyn Dialer> = bridged.clone();
        let remote = RemoteHost::connect_to_stay(dialer).await;
        (remote.expect(NOT_REACHED), bridged)
    }

    async fn open(&self, host: &dyn SessionApi) -> Result<SessionId, ApiError> {
        let open = OpenSession::New {
            id: None,
            cwd: self.folder(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        Ok(host.open(open).await?.id)
    }
}

/// `ssh host maki attach --stdio` with a pipe for ssh, which a test can cut.
struct Bridged {
    place: Place,
    links: Mutex<Vec<AbortOnDropHandle<()>>>,
}

#[async_trait]
impl Dialer for Bridged {
    async fn dial(&self, _is_redial: bool) -> Result<Dialed, Unreached> {
        let stream = connect(self.place.socket())
            .await
            .map_err(io::Error::other)?;
        let stream = greeted(stream)
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::ConnectionReset))?;
        let (client, far) = duplex(PIPE_CAPACITY);
        let (input, output) = split(far);
        let link = tokio::spawn(carry((input, output), stream.into_split()));
        lock(&self.links).push(AbortOnDropHandle::new(link));
        let (reader, writer) = split(client);
        Ok((Box::new(reader), Box::new(writer)))
    }
}

fn subscriber() -> Subscriber {
    Subscriber {
        asks: AskKinds {
            permission: true,
            ..AskKinds::default()
        },
        client: ClientInfo {
            name: CLIENT.into(),
            version: CLIENT.into(),
            kind: ClientKind::Tui,
        },
    }
}

async fn send(host: &dyn SessionApi, to: &SubscriptionId, key: &str, command: Command) {
    let sent = host.send(to, CommandKey(key.into()), command);
    sent.await.unwrap();
}

fn prompt() -> Command {
    Command::Prompt {
        input: PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        },
    }
}

/// The run waits on its ask while the ssh link drops. The client takes its stream back from
/// where it was, answers, and reads every event once.
#[tokio::test]
async fn a_dropped_link_leaves_the_run_going() {
    let rig = Rig::new();
    let _served = rig
        .serve(vec![guarded_call(GUARDED), Turn::Text(REPLY)])
        .await;
    let (client, bridged) = rig.attach().await;
    let session = rig.open(&client).await.unwrap();
    let mut watch = Watch::attach(&client, &session, subscriber()).await;
    send(&client, &watch.id, "k-1", prompt()).await;
    let asked = |event: &SessionEvent| match event {
        SessionEvent::Ask { id, .. } => Some(id.clone()),
        _ => None,
    };
    let ask = watch.find(|told| asked(&told.event)).await;

    lock(&bridged.links).clear();
    watch.rejoin(&client, &session, subscriber()).await;
    let answer = AskAnswer::Permission {
        answer: PermissionAnswer::AllowOnce,
    };
    let allow = Command::Answer { ask, answer };
    send(&client, &watch.id, "k-2", allow).await;
    timeout(HANG_GUARD, watch.run_ended()).await.expect(NO_ASK);

    let seqs: Vec<u64> = watch.seen.iter().map(|event| event.seq.0).collect();
    assert!(
        seqs.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "{LOST_OR_REPEATED}: {seqs:?}"
    );
}

/// Over ssh it may have named the folder from the home there.
#[tokio::test]
async fn a_client_learns_the_folder_of_its_host() {
    let rig = Rig::new();
    let _served = rig.serve(Vec::new()).await;
    let (client, _bridged) = rig.attach().await;
    assert_eq!(client.folder().await, Ok(rig.folder()));
}

/// The clock runs ahead as soon as nothing else can happen.
#[test_case(vec![Turn::Text(REPLY)], true ; "a_run_that_is_over")]
#[test_case(vec![Turn::Stall(REPLY)], false ; "a_run_that_goes_on")]
#[tokio::test(start_paused = true)]
async fn a_host_ends_half_an_hour_after_its_last_use(script: Vec<Turn>, is_done: bool) {
    let rig = Rig::new();
    let mut served = rig.serve(script).await;
    let (client, _bridged) = rig.attach().await;
    let session = rig.open(&client).await.unwrap();
    let mut watch = Watch::attach(&client, &session, subscriber()).await;
    send(&client, &watch.id, "k-1", prompt()).await;
    match is_done {
        true => drop(watch.run_ended().await),
        false => {
            let started = |event: &_| matches!(event, SessionEvent::RunStarted { .. });
            watch.find(|told| started(&told.event).then_some(())).await;
        }
    }

    // A client that only looks counts as well.
    let attached = timeout(IDLE_LIMIT * 2, &mut served.ended).await;
    assert!(attached.is_err(), "{ENDED_EARLY}");
    drop((watch, client));

    let early = timeout(IDLE_LIMIT / 2, &mut served.ended).await;
    assert!(early.is_err(), "{ENDED_EARLY}");
    let ended = timeout(IDLE_LIMIT, &mut served.ended).await;
    assert_eq!(ended.is_ok(), is_done);
}

/// The next host listens only once every session is on disk, and until then no client finds
/// a socket.
#[tokio::test]
async fn the_next_host_waits_for_one_that_is_stopping() {
    let rig = Rig::new();
    let served = rig.serve(vec![Turn::Text(REPLY), Turn::Stall(REPLY)]).await;
    let session = rig.open(&*served.host).await.unwrap();
    let mut watch = Watch::attach(&*served.host, &session, subscriber()).await;
    send(&*served.host, &watch.id, "k-1", prompt()).await;
    watch.run_ended().await;
    send(&*served.host, &watch.id, "k-2", prompt()).await;
    assert!(rig.listening().await.is_none(), "{TWO_HOSTS}");

    served.stop.cancel();
    let next = timeout(HANG_GUARD, async {
        // The one that stops still answers for a moment.
        loop {
            if let Some(next) = rig.listening().await {
                break next;
            }
        }
    });
    let next = next.await.expect(HUNG);

    let host = rig.host(Vec::new());
    let resume = OpenSession::Resume {
        id: session.clone(),
        cwd: None,
        policy: Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        },
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    host.open(resume).await.expect(LOST);
    let again = Watch::attach(&*host, &session, subscriber()).await;
    let texts = again.view.root.transcript.iter();
    let texts = texts.filter_map(|told| told.message.first_text_content());
    assert!(texts.count() >= 3, "{LOST}");
    drop(next);
}

/// `maki trust add`, and a dev server or a run that must go on.
#[test_case(Turn::Text(REPLY), true ; "one_without_work_ends")]
#[test_case(Turn::Stall(REPLY), false ; "one_at_work_stays")]
#[tokio::test]
async fn a_host_is_renewed_unless_it_works(turn: Turn, ends: bool) {
    let rig = Rig::new();
    let served = rig.serve(vec![turn]).await;
    let session = rig.open(&*served.host).await.unwrap();
    let mut watch = Watch::attach(&*served.host, &session, subscriber()).await;
    send(&*served.host, &watch.id, "k-1", prompt()).await;
    if ends {
        watch.run_ended().await;
    }
    let place = rig.place();
    let said = status(&place).await.unwrap();
    assert_eq!((said.sessions, said.is_busy), (1, !ends));
    assert_eq!(live_sessions(&place).await.unwrap()[0].id, session);

    assert_eq!(stop_if_idle(&place).await.unwrap(), ending(ends));

    assert_eq!(place.holder().await.is_none(), ends);
    assert_eq!(connect(place.socket()).await.is_err(), ends);
}

fn ending(ends: bool) -> Ending {
    match ends {
        true => Ending::Ends,
        false => Ending::Works,
    }
}

/// Its disk is full, say. The next host would know nothing of the session.
#[tokio::test]
async fn a_host_stays_for_a_session_its_disk_refused() {
    let rig = Rig::new();
    let _served = rig.serve(vec![Turn::Text(REPLY)]).await;
    let (client, _bridged) = rig.attach().await;
    let session = rig.open(&client).await.unwrap();
    let mut watch = Watch::attach(&client, &session, subscriber()).await;
    assert!(block(&log_in(rig.state.path(), session.0.parse().unwrap())));
    send(&client, &watch.id, "k-1", prompt()).await;
    let failed = |event: &SessionEvent| matches!(event, SessionEvent::Notice { .. });
    watch.find(|told| failed(&told.event).then_some(())).await;

    let Ok(Ending::Unsaved(titles)) = client.end_if_idle().await else {
        panic!("{ENDED_EARLY}");
    };

    assert_eq!(titles.len(), 1);
    assert_eq!(status(&rig.place()).await.unwrap().unsaved, titles);
}

/// As a `/reload` in a TUI there asks it. That one then dials the next host.
#[test_case(Turn::Text(REPLY), true ; "one_without_work_ends")]
#[test_case(Turn::Stall(REPLY), false ; "one_at_work_stays")]
#[tokio::test]
async fn a_client_has_its_host_end_unless_it_works(turn: Turn, ends: bool) {
    let rig = Rig::new();
    let served = rig.serve(vec![turn]).await;
    let (client, _bridged) = rig.attach().await;
    let session = rig.open(&client).await.unwrap();
    let mut watch = Watch::attach(&client, &session, subscriber()).await;
    send(&client, &watch.id, "k-1", prompt()).await;
    if ends {
        watch.run_ended().await;
    }

    assert_eq!(client.end_if_idle().await, Ok(ending(ends)));

    match ends {
        true => timeout(HANG_GUARD, served.ended)
            .await
            .expect(HUNG)
            .unwrap(),
        false => assert!(status(&rig.place()).await.unwrap().is_busy, "{ENDED_EARLY}"),
    }
}

/// It ignores SIGTERM, and its child is in its group.
#[tokio::test(start_paused = true)]
async fn a_host_that_hangs_is_killed_with_its_group() {
    let rig = Rig::new();
    let _listening = rig.listening().await.expect(TAKEN);
    let mut hangs = Process::new("/bin/sh");
    hangs
        .args(["-c", "trap '' TERM; sleep 1000 & echo up; wait"])
        .stdout(Stdio::piped())
        .process_group(0);
    let mut hangs = hangs.spawn().unwrap();
    let is_deaf = hangs.stdout.as_mut().unwrap().read_u8().await;
    is_deaf.unwrap();
    let place = rig.place();
    let record = format!("{}\n{}", hangs.id().unwrap(), rig.folder().display());
    fs::write(place.socket().with_extension(LOCK_EXTENSION), record).unwrap();

    // The test holds the lock on, so the stop itself fails.
    assert!(stop(&place).await.is_err());

    let ended = hangs.wait().await.unwrap();
    assert_eq!(ended.signal(), Some(Signal::KILL.as_raw()));
}

struct Quiet;

impl Handler for Quiet {}

#[tokio::test]
async fn a_client_of_another_wire_is_refused() {
    let rig = Rig::new();
    let _served = rig.serve(Vec::new()).await;
    let stream = connect(rig.place().socket()).await.unwrap();
    let (reader, writer) = greeted(stream).await.unwrap().into_split();
    let conn = Connection::new(CLIENT, reader, writer, |_| Quiet);
    let answer = conn.request(INITIALIZE, json!({})).await;
    assert!(answer.is_err(), "{NOT_REFUSED}");
    conn.close();
}

const KEY_VAR: &str = "ANTHROPIC_API_KEY";
const PROFILE_VAR: &str = "AWS_PROFILE";
const HOME_VAR: &str = "HOME";
const PATH_VAR: &str = "PATH";
const SHELL_VAR: &str = "SHELL";
const LANG_VAR: &str = "LANG";
const LOGIN_KEY: &str = "login-key";
const CLIENT_SECRET: &str = "client-secret";
const CLIENT_HOME: &str = "/client-home";
const LOGIN_HOME: &str = "/login-home";
const CLIENT_LANG: &str = "de_DE.UTF-8";
const SHELL_FILE: &str = "shell";
/// A name that every shell would take apart.
const HOST_FILE: &str = "it's maki; exit #";
const ENV_FILE: &str = "env";
const ARGS_FILE: &str = "args";
const STARTS_FILE: &str = "starts";
const SCRIPT_MODE: u32 = 0o755;
const ALIVE_FILE: &str = "alive";
/// What the agents of two clients say to whoever asks.
const AGENTS: [u8; 2] = [1, 2];
const OWN_AGENT: &str = "/run/user/7/own-agent";
/// What a shell does with the script of its `-c`, the last argument, after its profile.
const RUNS: &str = "for script do :; done\neval \"$script\"";
/// As a profile that starts an agent unless there is one.
const KEEPS_ITS_AGENT: &str = "export SSH_AUTH_SOCK=\"${SSH_AUTH_SOCK:-/run/user/7/own-agent}\"";
const LONG_NAP: &str = "sleep 1000";
const BROKEN: &str = "init.lua: unexpected symbol";
const NO_JOB_CONTROL: &str = "bash: no job control in this shell";
const NOT_STARTED: &str = "the host was not started";
const WRONG_ENV: &str = "the host runs on another env";
const WRONG_AGENT: &str = "the host does not ask the agent it should";
const NOT_LENT: &str = "the client does not lend its agent";
const TOO_LATE: &str = "a shell that was gone held up the start";
const OUTLIVED: &str = "a shell that was given up on left a process running";

fn script(at: &Path, body: &str) {
    fs::write(at, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(at, Permissions::from_mode(SCRIPT_MODE)).unwrap();
}

/// What only an interactive login shell does.
fn interactive(does: &str) -> String {
    format!("case \"$*\" in '-l -i -c '*)\n{does}\n;; esac")
}

/// A fake maki, and a client whose shell has `profile`.
struct Launch {
    rig: Rig,
    dir: PathBuf,
    /// The one of the client.
    agent: Option<PathBuf>,
}

impl Launch {
    fn new(host: &str) -> Self {
        let rig = Rig::new();
        let dir = rig.state.path().canonicalize().unwrap();
        script(
            &dir.join(HOST_FILE),
            &format!("cd '{}'\n{host}", dir.display()),
        );
        Self {
            rig,
            dir,
            agent: None,
        }
    }

    /// Says that it started, then what it was started with.
    fn telling() -> Self {
        Self::new(&format!(
            "printf '\\0maki host\\0'\nenv >{ENV_FILE}\nprintf '%s\\n' \"$@\" >{ARGS_FILE}"
        ))
    }

    fn launcher(&self, profile: Option<&str>) -> Launcher {
        let mut vars: Vec<(OsString, OsString)> = vec![
            (PROFILE_VAR.into(), CLIENT_SECRET.into()),
            (HOME_VAR.into(), CLIENT_HOME.into()),
            (LANG_VAR.into(), CLIENT_LANG.into()),
            (PATH_VAR.into(), env::var_os(PATH_VAR).unwrap()),
        ];
        let agent = self.agent.iter();
        vars.extend(agent.map(|agent| (AGENT_VAR.into(), agent.into())));
        if let Some(profile) = profile {
            let shell = self.dir.join(SHELL_FILE);
            script(&shell, profile);
            vars.push((SHELL_VAR.into(), shell.into()));
        }
        Launcher::new(self.dir.join(HOST_FILE), vars)
    }

    async fn start(&self, profile: Option<&str>) {
        let (place, folder) = (self.rig.place(), self.rig.folder());
        let host = self.launcher(profile).start(&place, &folder).await;
        let status = host.expect(NOT_STARTED).wait().await.unwrap();
        assert!(status.success(), "{NOT_STARTED}: {status}");
    }

    fn var(&self, name: &str) -> Option<String> {
        let env = fs::read_to_string(self.dir.join(ENV_FILE)).expect(NOT_STARTED);
        let mut vars = env.lines().filter_map(|line| line.split_once('='));
        vars.find(|(var, _)| *var == name)
            .map(|(_, value)| value.to_owned())
    }

    fn starts(&self) -> usize {
        let starts = fs::read_to_string(self.dir.join(STARTS_FILE)).unwrap_or_default();
        starts.lines().count()
    }
}

/// A key exported in a shell profile reaches the host. The shell runs on the base env alone,
/// so a client's own vars stay out, like a project's direnv exports.
#[test_case(KEY_VAR, Some(LOGIN_KEY) ; "the_key_of_the_profile")]
#[test_case(PROFILE_VAR, None ; "nothing_of_the_client")]
#[test_case(HOME_VAR, Some(LOGIN_HOME) ; "the_word_of_the_login")]
#[test_case(LANG_VAR, Some(CLIENT_LANG) ; "the_base_env_below_it")]
#[tokio::test]
async fn a_host_starts_by_the_login_shell(name: &str, expected: Option<&str>) {
    let launch = Launch::telling();
    let profile = format!(
        "export {KEY_VAR}={LOGIN_KEY} {HOME_VAR}={LOGIN_HOME}\n\
         printf 'Welcome\\nmaki host\\0\\0'\ncd /\n{RUNS}"
    );

    launch.start(Some(&profile)).await;

    assert_eq!(launch.var(name).as_deref(), expected, "{WRONG_ENV}");
    let args = fs::read_to_string(launch.dir.join(ARGS_FILE)).unwrap();
    let (place, folder) = (launch.rig.place(), launch.rig.folder());
    let (socket, folder) = (place.socket().display(), folder.display());
    assert_eq!(args, format!("host\n--socket\n{socket}\n--\n{folder}\n"));
}

/// As nvm, pyenv and cargo do in a `.bashrc` or `.zshrc`.
#[tokio::test]
async fn a_host_has_what_only_an_interactive_shell_exports() {
    let launch = Launch::telling();
    let rc_file = interactive(&format!("export {KEY_VAR}={LOGIN_KEY}"));

    launch.start(Some(&format!("{rc_file}\n{RUNS}"))).await;

    let found = launch.var(KEY_VAR);
    assert_eq!(found.as_deref(), Some(LOGIN_KEY), "{WRONG_ENV}");
}

/// It costs the host what it sets up itself, not the keys of the profile.
#[test_case("exit 1" ; "ends")]
#[test_case("exec /bin/sh" ; "execs_another_shell")]
#[test_case(&format!("{LONG_NAP} & exit 1") ; "leaves_a_job_that_holds_its_output")]
#[tokio::test]
async fn an_rc_file_that_never_gets_to_the_host_leaves_it_the_login_env(does: &str) {
    let launch = Launch::telling();
    let starts = launch.dir.join(STARTS_FILE);
    let rc_file = interactive(&format!("echo 1 >>'{}'\n{does}", starts.display()));
    let begun = Instant::now();

    let profile = format!("export {KEY_VAR}={LOGIN_KEY}\n{rc_file}\n{RUNS}");
    launch.start(Some(&profile)).await;

    assert!(begun.elapsed() < INTERACTIVE_LIMIT, "{TOO_LATE}");
    let found = launch.var(KEY_VAR);
    assert_eq!(found.as_deref(), Some(LOGIN_KEY), "{WRONG_ENV}");
    assert_eq!(launch.starts(), 1);
}

/// Its jobs lead groups of their own after a `set -m`, and only a system with `/proc` finds
/// those. They hold a fifo open, whose reader reads the end once nothing holds it any more.
/// The clock runs ahead once they are up, and only to the limit of that shell.
#[tokio::test]
async fn an_rc_file_that_hangs_is_ended_with_its_jobs() {
    let launch = Launch::telling();
    let alive = launch.dir.join(ALIVE_FILE);
    let made = Process::new("mkfifo").arg(&alive).status().await;
    assert!(made.unwrap().success());
    let groups = match cfg!(target_os = "linux") {
        true => "set -m",
        false => ":",
    };
    let holds = format!("(exec 9>{}; {LONG_NAP})", alive.display());
    let rc_file = interactive(&format!("exec bash -c '{groups}; {holds} & {LONG_NAP}'"));
    let (opened, up) = oneshot::channel();
    let (gone, all_gone) = oneshot::channel();
    thread::spawn(move || {
        let mut alive = File::open(alive).unwrap();
        let _ = opened.send(());
        gone.send(alive.read_to_end(&mut Vec::new()).is_ok())
    });

    let begun = Instant::now();
    let profile = format!("export {KEY_VAR}={LOGIN_KEY}\n{rc_file}\n{RUNS}");
    let runs_ahead = async {
        up.await.unwrap();
        pause();
        sleep_until(begun + INTERACTIVE_LIMIT).await;
        resume();
    };
    tokio::join!(launch.start(Some(&profile)), runs_ahead);

    let found = launch.var(KEY_VAR);
    assert_eq!(found.as_deref(), Some(LOGIN_KEY), "{WRONG_ENV}");
    let all_gone = timeout(HANG_GUARD, all_gone).await;
    assert!(matches!(all_gone, Ok(Ok(true))), "{OUTLIVED}");
}

/// The socket of the client's own agent is gone after its logout. A profile that starts one
/// where there is none does so, as after `ssh`.
#[test_case(true, "", true ; "of_the_client")]
#[test_case(true, "exit 1", true ; "without_a_shell")]
#[test_case(false, "", false ; "none")]
#[test_case(true, KEEPS_ITS_AGENT, true ; "of_the_client_before_that_of_the_profile")]
#[test_case(false, KEEPS_ITS_AGENT, false ; "of_the_profile")]
#[tokio::test]
async fn a_host_starts_with_the_lasting_name_of_an_agent(has: bool, does: &str, is_lent: bool) {
    let mut launch = Launch::telling();
    launch.agent = has.then(|| OWN_AGENT.into());
    let own = (!is_lent && !does.is_empty()).then(|| OWN_AGENT.to_owned());
    let lent = is_lent.then(|| launch.rig.place().agent().display().to_string());

    launch.start(Some(&format!("{does}\n{RUNS}"))).await;

    assert_eq!(launch.var(AGENT_VAR), lent.or(own), "{WRONG_AGENT}");
}

/// The first client to start the host may have none, and a later one does.
#[test_case(None, true ; "none_so_far")]
#[test_case(Some(OWN_AGENT), false ; "of_the_profile")]
fn a_host_finds_the_agent_of_a_later_client(own: Option<&str>, is_lent: bool) {
    let place = Rig::new().place();
    // SAFETY: Nextest runs each test in its own process, and nothing else reads the env.
    match own {
        Some(own) => unsafe { env::set_var(AGENT_VAR, own) },
        None => unsafe { env::remove_var(AGENT_VAR) },
    }

    use_lent_agent(&place);

    let is_named = env::var_os(AGENT_VAR).is_some_and(|agent| place.agent() == agent);
    assert_eq!(is_named, is_lent, "{WRONG_AGENT}");
}

/// An agent that says `name` to whoever asks, and stays until he goes, like a real one. On
/// macOS nobody can tell whose a socket was once it hung up.
fn agent(at: PathBuf, name: u8) -> AbortOnDropHandle<()> {
    let listener = UnixListener::bind(at).unwrap();
    AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let (mut asks, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let _ = asks.write_u8(name).await;
                let _ = asks.read_u8().await;
            });
        }
    }))
}

/// Who answers where a host looks for an agent. Only a socket of the user alone counts.
async fn asked(place: &Place) -> Option<u8> {
    let mut agent = connect(&place.agent()).await.ok()?;
    agent.read_u8().await.ok()
}

fn client_with(agent: &Path) -> Launcher {
    Launcher::new(PathBuf::new(), [(AGENT_VAR.into(), agent.into())])
}

/// The clock runs ahead to the next look of the first client. One without an agent, or one
/// that runs inside of a host, takes the name from nobody.
#[tokio::test(start_paused = true)]
async fn a_host_finds_the_agent_of_the_client_that_came_last() {
    let rig = Rig::new();
    let place = rig.place();
    let at = AGENTS.map(|name| rig.state.path().join(name.to_string()));
    let _agents = [0, 1].map(|nth| agent(at[nth].clone(), AGENTS[nth]));
    let [first, last] = at.map(|agent| client_with(&agent).lend_agent(&place).expect(NOT_LENT));
    assert_eq!(asked(&place).await, Some(AGENTS[1]), "{WRONG_AGENT}");

    let without = Launcher::new(PathBuf::new(), []);
    assert!(without.lend_agent(&place).is_none());
    assert!(client_with(&place.agent()).lend_agent(&place).is_none());
    assert_eq!(asked(&place).await, Some(AGENTS[1]), "{WRONG_AGENT}");

    drop(last);
    let taken_back = async {
        while asked(&place).await != Some(AGENTS[0]) {
            sleep(RETAKE_POLL).await;
        }
    };
    timeout(HANG_GUARD, taken_back).await.expect(WRONG_AGENT);

    drop(first);
    while asked(&place).await.is_some() {}
}

/// From its first dial on, for as long as it is there.
#[tokio::test]
async fn a_client_lends_its_agent_while_it_is_attached() {
    let launch = Launch::telling();
    let _served = launch.rig.serve(Vec::new()).await;
    let (place, folder) = (launch.rig.place(), launch.rig.folder());
    let at = launch.dir.join(AGENTS[0].to_string());
    let _agent = agent(at.clone(), AGENTS[0]);
    let dialer = HostDialer::new(client_with(&at), place.clone(), folder);

    let _link = reached(dialer.dial(false)).await.expect(NOT_REACHED);
    assert_eq!(asked(&place).await, Some(AGENTS[0]), "{NOT_LENT}");

    drop(dialer);
    while asked(&place).await.is_some() {}
}

/// The paused clock runs the wait out as soon as the shell keeps the test waiting.
#[test_case("exit 1" ; "a_shell_that_fails")]
#[test_case("exec /bin/sh" ; "a_profile_that_execs_another_shell")]
#[test_case("exec sleep 1000" ; "a_profile_that_execs_something_else")]
#[test_case(LONG_NAP ; "a_profile_that_hangs")]
#[tokio::test(start_paused = true)]
async fn when_the_login_shell_fails_a_host_starts_on_the_base_env(does: &str) {
    let launch = Launch::telling();
    let profile = format!("export {KEY_VAR}={LOGIN_KEY}\n{does}");

    launch.start(Some(&profile)).await;

    assert_eq!(launch.var(KEY_VAR), None, "{WRONG_ENV}");
    assert_eq!(launch.var(PROFILE_VAR), None, "{WRONG_ENV}");
    assert_eq!(launch.var(LANG_VAR).as_deref(), Some(CLIENT_LANG));
}

/// As in a container, whose keys come from `docker run -e`.
#[test_case(None ; "unset")]
#[test_case(Some("") ; "empty")]
#[tokio::test]
async fn without_a_shell_a_host_gets_the_whole_env_of_its_client(shell: Option<&str>) {
    let launch = Launch::telling();
    let mut vars: Vec<(OsString, OsString)> = vec![
        (KEY_VAR.into(), CLIENT_SECRET.into()),
        (PATH_VAR.into(), env::var_os(PATH_VAR).unwrap()),
    ];
    vars.extend(shell.map(|shell| (SHELL_VAR.into(), shell.into())));
    let launcher = Launcher::new(launch.dir.join(HOST_FILE), vars);
    let (place, folder) = (launch.rig.place(), launch.rig.folder());

    let host = launcher.start(&place, &folder).await;

    let status = host.expect(NOT_STARTED).wait().await.unwrap();
    assert!(status.success(), "{NOT_STARTED}: {status}");
    let key = launch.var(KEY_VAR);
    assert_eq!(key.as_deref(), Some(CLIENT_SECRET), "{WRONG_ENV}");
}

async fn reached<T>(reach: impl Future<Output = T>) -> T {
    timeout(HANG_GUARD, reach).await.expect(HUNG)
}

/// The first one lost to another host, which is gone by now too. The next has a config that
/// does not load, which the client reads.
#[tokio::test]
async fn a_host_that_does_not_come_up_says_why() {
    let launch = Launch::new(&format!(
        "[ -e {STARTS_FILE} ] || {{ echo 1 >{STARTS_FILE}; exit 0; }}\n\
         echo 2 >>{STARTS_FILE}\necho '{BROKEN}' >&2\nexit 1"
    ));
    let (place, folder) = (launch.rig.place(), launch.rig.folder());

    let failed = reached(launch.launcher(None).reach(&place, &folder, true)).await;

    let Err(StartError::Exited { log, .. }) = failed else {
        panic!("{failed:?}");
    };
    assert_eq!((log.as_str(), launch.starts()), (BROKEN, 2));
}

/// An interactive shell without a terminal complains, and the log has that too.
#[tokio::test]
async fn the_shell_is_no_reason_why_a_host_failed() {
    let launch = Launch::new(&format!(
        "printf '\\0maki host\\0'\necho '{HOST_BEGINS}' >&2\necho '{BROKEN}' >&2\nexit 1"
    ));
    let launcher = launch.launcher(Some(&format!("echo '{NO_JOB_CONTROL}' >&2\n{RUNS}")));
    let (place, folder) = (launch.rig.place(), launch.rig.folder());

    let failed = reached(launcher.reach(&place, &folder, true)).await;

    let Err(StartError::Exited { log, .. }) = failed else {
        panic!("{failed:?}");
    };
    assert_eq!(log, BROKEN);
}

/// Else a client that stays would take it for one that is away, and start it over and over.
#[tokio::test]
async fn a_host_that_does_not_come_up_is_no_lost_link() {
    let launch = Launch::new("exit 1");
    let (place, folder) = (launch.rig.place(), launch.rig.folder());
    let dialer = HostDialer::new(launch.launcher(None), place, folder);
    let failed = reached(dialer.dial(true)).await.err().expect(NOT_STARTED);
    assert!(matches!(failed, Unreached::Failed(_)), "{failed:?}");
}

/// The host runs already, so nothing is started.
#[tokio::test]
async fn a_client_finds_the_host_that_runs() {
    let launch = Launch::new(&format!("echo 1 >>{STARTS_FILE}; exit 1"));
    let _served = launch.rig.serve(Vec::new()).await;
    let (place, folder) = (launch.rig.place(), launch.rig.folder());
    let mut found = reached(launch.launcher(None).reach(&place, &folder, true))
        .await
        .unwrap();
    assert_eq!(launch.starts(), 0);
    assert!(timeout(Duration::ZERO, found.read_u8()).await.is_err());
}

/// A new one is started in its place, which the fake maki fails at. One at work is handed to
/// the client, which says what to do, and so is any on a redial, or two clients of two makis
/// would end each other's host in turn.
#[test_case(Turn::Text(REPLY), true, true ; "one_without_work_is_replaced")]
#[test_case(Turn::Stall(REPLY), true, false ; "one_at_work_stays")]
#[test_case(Turn::Text(REPLY), false, false ; "none_is_replaced_on_a_redial")]
#[tokio::test]
async fn a_host_of_another_wire_is_met(turn: Turn, renews: bool, is_replaced: bool) {
    let launch = Launch::new(&format!("echo 1 >>{STARTS_FILE}; exit 1"));
    let is_over = matches!(turn, Turn::Text(_));
    let served = launch.rig.serve(vec![turn]).await;
    let session = launch.rig.open(&*served.host).await.unwrap();
    let mut watch = Watch::attach(&*served.host, &session, subscriber()).await;
    send(&*served.host, &watch.id, "k-1", prompt()).await;
    if is_over {
        watch.run_ended().await;
    }
    launch.rig.change_wire();
    let (place, folder) = (launch.rig.place(), launch.rig.folder());

    let met = reached(launch.launcher(None).reach(&place, &folder, renews)).await;

    assert_eq!(met.is_err(), is_replaced, "{met:?}");
    assert_eq!(launch.starts(), usize::from(is_replaced));
    assert_eq!(place.holder().await.is_none(), is_replaced);
}

/// Only the first dial may end a host of another wire.
#[tokio::test]
async fn a_client_that_dials_again_ends_no_host() {
    let launch = Launch::new(&format!("echo 1 >>{STARTS_FILE}; exit 1"));
    let (place, folder) = (launch.rig.place(), launch.rig.folder());
    let _served = launch.rig.serve(Vec::new()).await;
    let dialer = HostDialer::new(launch.launcher(None), place, folder);
    drop(reached(dialer.dial(false)).await.expect(NOT_REACHED));
    launch.rig.change_wire();

    assert!(reached(dialer.dial(true)).await.is_ok(), "{NOT_REACHED}");

    assert_eq!(launch.starts(), 0);
}

/// The makis of any two builds ask each other this, whatever wire they speak.
#[test]
fn what_a_host_says_of_itself_stays_as_it_is() {
    let wants = [Wants::Status, Wants::EndIfIdle].map(|wants| json!(wants));
    let expected = [json!({"wants": "status"}), json!({"wants": "end_if_idle"})];
    assert_eq!(wants, expected);
    let status = Status {
        pid: 7,
        version: CLIENT.into(),
        folder: CLIENT.into(),
        sessions: 2,
        is_busy: true,
        unsaved: Vec::new(),
    };
    let said = json!({
        "pid": 7, "version": CLIENT, "folder": CLIENT, "sessions": 2, "is_busy": true,
        "a_field_of_a_later_maki": 1,
    });
    assert_eq!(serde_json::from_value::<Status>(said).unwrap(), status);
}
