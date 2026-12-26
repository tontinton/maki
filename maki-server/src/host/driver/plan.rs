//! The text of the plan file, which no client can read for itself. The host reads
//! the file once a run in plan mode left nothing to run, and tells the text if it
//! changed.

use std::fs::{self, File};
use std::future::pending;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use maki_protocol::{Mode, SessionEvent};
use tokio::sync::Mutex;
use tokio::task::{self, JoinHandle};

use super::Driver;
use crate::asks::in_time;
use crate::host::paths::on_disk;

const MAX_PLAN_BYTES: u64 = 256 * 1024;

pub(super) struct PlanText {
    /// `false` for a session its frontend attached. That one reads the file
    /// itself and says when the user was shown the plan.
    is_told: bool,
    /// Only the newest read counts.
    reading: Option<Reading>,
    /// Held by the thread that reads. One that hangs never gives it back, and all
    /// sessions share a few threads, so no later read may take another.
    disk: Arc<Mutex<()>>,
}

struct Reading {
    path: PathBuf,
    text: JoinHandle<Option<String>>,
}

impl PlanText {
    pub(super) fn new(is_told: bool) -> Self {
        Self {
            is_told,
            reading: None,
            disk: Arc::default(),
        }
    }

    /// The newest text and the file it is from.
    pub(super) async fn read(&mut self) -> (PathBuf, Option<String>) {
        let Some(reading) = &mut self.reading else {
            return pending().await;
        };
        let text = (&mut reading.text).await.ok().flatten();
        let path = reading.path.clone();
        self.reading = None;
        (path, text)
    }
}

impl Driver {
    /// As the root run ended. If another one follows, that one's end reads it.
    pub(super) fn read_plan(&mut self) {
        let Mode::Plan { path: Some(path) } = self.mode() else {
            return;
        };
        if !self.plan.is_told || self.dispatched.is_some() {
            return;
        }
        let file = path.clone();
        let disk = Arc::clone(&self.plan.disk);
        let text = async move {
            let reader = disk.lock_owned().await;
            let text = on_disk(move || {
                let _reader = reader;
                text_of(&file)
            });
            text.await.ok().flatten()
        };
        let text = task::spawn(async { in_time(text).await.flatten() });
        self.plan.reading = Some(Reading { path, text });
    }

    /// The user was not shown a text that changed. One read while a new run
    /// started may be half written. One of a file the session has no more, as
    /// after a client implemented the plan, is nobody's.
    pub(super) fn on_plan_text(&mut self, path: PathBuf, text: Option<String>) {
        if self.root_running() || self.dispatched.is_some() || self.takes_changes().is_err() {
            return;
        }
        let plan = self.log.view.plan_file.as_ref();
        if plan.is_none_or(|plan| plan.path != path || plan.content == text) {
            return;
        }
        let told = SessionEvent::PlanFile {
            path: Some(path),
            shown: false,
            content: text,
        };
        self.log.publish(None, None, told);
    }

    /// What clients were told of the text of `path`.
    pub(super) fn told_plan(&self, path: &Path) -> Option<String> {
        let plan = self.log.view.plan_file.as_ref();
        plan.filter(|plan| plan.path == path)?.content.clone()
    }
}

/// `None` for one that is gone, no text or too large.
fn text_of(path: &Path) -> Option<String> {
    // The open of a pipe would wait for its writer.
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let mut file = File::open(path).ok()?.take(MAX_PLAN_BYTES + 1);
    let read = file.read_to_end(&mut bytes).ok()?;
    let fits = u64::try_from(read).is_ok_and(|read| read <= MAX_PLAN_BYTES);
    String::from_utf8(bytes).ok().filter(|_| fits)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    use maki_protocol::{
        AskKinds, Attendance, BackgroundMode, CancelTarget, ClientInfo, ClientKind, Command,
        CommandKey, ConfigChange, Cursor, CursorSide, ExcludedTools, OpenSession, PlanFile, Policy,
        PromptInput, QuestionMode, Sequenced, SessionApi, SessionId, StartConfig, Subscriber,
        UiSupport,
    };
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::{advance, sleep};

    use super::*;
    use crate::asks::DISK_LIMIT;
    use crate::asks::tests::{hang_the_disk, with_one_disk_thread};
    use crate::host::paths::lookups_under_way;
    use crate::host::{HostSettings, LocalHost, mint};
    use crate::testing::{Turn, Watch, scripted_host};

    const CLIENT: &str = "plan-tests";
    const REPLY: &str = "done";
    const STALLED: &str = "still thinking";
    const PLAN: &str = "# Plan\n\n1. Fix it.\n";
    const CHANGED: &str = "# Plan\n\n1. Fix it.\n2. Test it.\n";
    const NOT_TEXT: &[u8] = &[0xff, 0xfe, b'\n'];
    const FITS: usize = MAX_PLAN_BYTES as usize;
    const TOLD_AGAIN: &str = "a text that is as it was told is told again";
    const HALF_WRITTEN: &str = "a text was told while a run could write it";
    const PILED_UP: &str = "each run took one more thread from the lookups of all sessions";
    const NOBODYS: &str = "a text of a file the session has no more was told";
    /// The paused clock stands still while a file is read, so past this every
    /// read is over and heard.
    const A_WHILE: Duration = Duration::from_millis(1);

    struct Rig {
        host: Arc<LocalHost>,
        session: SessionId,
        watch: Watch,
        plan: PathBuf,
        _cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        async fn new(mode: Mode, turns: Vec<Turn>) -> Self {
            let (host, state) = scripted_host(turns, HostSettings::default());
            let cwd = TempDir::new().unwrap();
            let open = OpenSession::New {
                id: None,
                cwd: cwd.path().to_path_buf(),
                policy: Policy {
                    background: BackgroundMode::Blocking,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig {
                    mode: Some(Mode::Plan { path: None }),
                    ..StartConfig::default()
                },
                mcp_servers: Vec::new(),
            };
            let session = host.open(open).await.unwrap().id;
            let watch = watch(&host, &session).await;
            let plan = watch.view.plan_file.clone().unwrap().path;
            fs::write(&plan, PLAN).unwrap();
            let rig = Self {
                host,
                session,
                watch,
                plan,
                _cwd: cwd,
                _state: state,
            };
            if mode == Mode::Build {
                rig.set_mode(mode).await;
            }
            rig
        }

        async fn planning(replies: usize) -> Self {
            let turns = (0..replies).map(|_| Turn::Text(REPLY)).collect();
            Self::new(Mode::Plan { path: None }, turns).await
        }

        async fn send(&self, command: Command) {
            let sent = self.host.send(&self.watch.id, CommandKey(mint()), command);
            sent.await.unwrap();
        }

        async fn set_mode(&self, mode: Mode) {
            let change = ConfigChange::Mode { mode };
            self.send(Command::Config { change }).await;
        }

        async fn show(&self) {
            let shown = Command::SetPlanFile {
                path: Some(self.plan.clone()),
                shown: true,
            };
            self.send(shown).await;
        }

        async fn prompt(&self) {
            let input = PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            };
            self.send(Command::Prompt { input }).await;
        }

        async fn run(&mut self) {
            self.prompt().await;
            self.watch.run_ended().await;
        }

        /// What was told of the plan since the last look, once nothing more comes.
        async fn told(&mut self) -> Vec<(bool, Option<String>)> {
            let from = self.watch.seen.len();
            sleep(A_WHILE).await;
            self.watch.ready();
            let events = self.watch.seen[from..].iter();
            events
                .filter_map(|told| match &told.event {
                    SessionEvent::PlanFile {
                        path,
                        shown,
                        content,
                    } => {
                        assert_eq!(path.as_ref(), Some(&self.plan));
                        Some((*shown, content.clone()))
                    }
                    _ => None,
                })
                .collect()
        }

        fn has(&self, shown: bool, content: Option<&str>) {
            let plan = PlanFile {
                path: self.plan.clone(),
                shown,
                content: content.map(str::to_owned),
            };
            assert_eq!(self.watch.view.plan_file, Some(plan));
        }
    }

    async fn watch(host: &LocalHost, session: &SessionId) -> Watch {
        let subscriber = Subscriber {
            attendance: Attendance::Interactive,
            asks: AskKinds::default(),
            ui: UiSupport::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(host, session, subscriber).await
    }

    fn unshown(text: &str) -> Vec<(bool, Option<String>)> {
        vec![(false, Some(text.to_owned()))]
    }

    /// The client says that it showed the plan, which keeps the text and holds
    /// until the text is another one. A client that comes later has all of it.
    #[tokio::test(start_paused = true)]
    async fn a_run_tells_the_plan_once_and_again_when_it_changed() {
        let mut rig = Rig::planning(3).await;
        rig.run().await;
        assert_eq!(rig.told().await, unshown(PLAN));
        rig.show().await;

        rig.run().await;
        assert_eq!(rig.told().await, [], "{TOLD_AGAIN}");
        rig.has(true, Some(PLAN));

        fs::write(&rig.plan, CHANGED).unwrap();
        rig.run().await;
        assert_eq!(rig.told().await, unshown(CHANGED));
        let late = watch(&rig.host, &rig.session).await;
        assert_eq!(late.view.plan_file, rig.watch.view.plan_file);
    }

    #[test_case(None ; "gone")]
    #[test_case(Some(NOT_TEXT.to_vec()) ; "not_utf_8")]
    #[test_case(Some(vec![b'a'; FITS + 1]) ; "too_large")]
    #[tokio::test(start_paused = true)]
    async fn a_plan_with_no_text_to_show_is_told_without_one(now: Option<Vec<u8>>) {
        let mut rig = Rig::planning(3).await;
        rig.run().await;
        assert_eq!(rig.told().await, unshown(PLAN));
        match now {
            Some(bytes) => fs::write(&rig.plan, bytes).unwrap(),
            None => fs::remove_file(&rig.plan).unwrap(),
        }
        rig.run().await;
        assert_eq!(rig.told().await, [(false, None)]);
        rig.run().await;
        assert_eq!(rig.told().await, [], "{TOLD_AGAIN}");
        rig.has(false, None);
    }

    #[tokio::test(start_paused = true)]
    async fn the_largest_plan_is_told_whole() {
        let mut rig = Rig::planning(1).await;
        let largest = "a".repeat(FITS);
        fs::write(&rig.plan, &largest).unwrap();
        rig.run().await;
        assert_eq!(rig.told().await, unshown(&largest));
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_in_build_mode_reads_nothing() {
        let mut rig = Rig::new(Mode::Build, vec![Turn::Text(REPLY)]).await;
        rig.run().await;
        assert_eq!(rig.told().await, []);
        rig.has(false, None);
    }

    /// The file stays as it is on the disk, whatever the user goes back to.
    #[tokio::test(start_paused = true)]
    async fn a_rewind_leaves_the_plan() {
        let mut rig = Rig::planning(3).await;
        rig.run().await;
        rig.run().await;
        rig.told().await;
        rig.show().await;
        let to = Cursor {
            message: rig.watch.view.root.transcript[0].id.clone(),
            side: CursorSide::Before,
        };
        rig.send(Command::Rewind { to }).await;
        assert_eq!(rig.told().await, [(true, Some(PLAN.to_owned()))]);
        assert!(rig.watch.view.root.transcript.is_empty());

        rig.run().await;
        assert_eq!(rig.told().await, [], "{TOLD_AGAIN}");
        rig.has(true, Some(PLAN));
    }

    fn streams(told: &Sequenced) -> Option<()> {
        matches!(told.event, SessionEvent::MessageChunk { .. }).then_some(())
    }

    /// A read under way as the disk hangs, of a run the user stopped.
    async fn hung_read(rig: &mut Rig) -> Sender<()> {
        rig.prompt().await;
        rig.watch.find(streams).await;
        let hung = hang_the_disk().await;
        let target = CancelTarget::All;
        rig.send(Command::Cancel { target }).await;
        rig.watch.run_ended().await;
        hung
    }

    /// The driver takes commands meanwhile. What the file has now nobody knows, so
    /// the last text goes.
    #[test]
    fn a_disk_that_never_answers_holds_up_nothing() {
        with_one_disk_thread(async {
            let turns = vec![Turn::Text(REPLY), Turn::Stall(STALLED)];
            let mut rig = Rig::new(Mode::Plan { path: None }, turns).await;
            rig.run().await;
            assert_eq!(rig.told().await, unshown(PLAN));
            rig.show().await;
            let _hung = hung_read(&mut rig).await;
            let title = REPLY.into();
            rig.send(Command::SetTitle { title }).await;
            rig.watch.ready();
            rig.has(true, Some(PLAN));

            advance(DISK_LIMIT).await;
            let told = |told: &Sequenced| match &told.event {
                SessionEvent::PlanFile { shown, content, .. } => Some((*shown, content.clone())),
                _ => None,
            };
            assert_eq!(rig.watch.find(told).await, (false, None));
        });
    }

    /// They share a few threads with every other path a client names, in all
    /// sessions, and would use them up run by run.
    #[test]
    fn reads_of_a_disk_that_never_answers_do_not_pile_up() {
        with_one_disk_thread(async {
            let turns = vec![Turn::Stall(STALLED), Turn::Stall(STALLED)];
            let mut rig = Rig::new(Mode::Plan { path: None }, turns).await;
            let _hung = hung_read(&mut rig).await;
            rig.prompt().await;
            rig.watch.find(streams).await;
            let target = CancelTarget::All;
            rig.send(Command::Cancel { target }).await;
            rig.watch.run_ended().await;
            advance(DISK_LIMIT).await;
            // The driver's next command comes after the reads had their turn.
            rig.set_mode(Mode::Build).await;
            assert_eq!(lookups_under_way(), 1, "{PILED_UP}");
        });
    }

    /// As when the user implements the plan at once.
    #[test]
    fn a_text_that_comes_after_the_plan_is_gone_is_nobodys() {
        with_one_disk_thread(async {
            let mut rig = Rig::new(Mode::Plan { path: None }, vec![Turn::Stall(STALLED)]).await;
            let hung = hung_read(&mut rig).await;
            rig.set_mode(Mode::Build).await;
            let implemented = Command::SetPlanFile {
                path: None,
                shown: false,
            };
            rig.send(implemented).await;
            drop(hung);
            sleep(A_WHILE).await;
            rig.watch.ready();
            assert_eq!(rig.watch.view.plan_file, None, "{NOBODYS}");
        });
    }

    /// That run may write the file at the same time. Its own end tells what is left.
    #[test]
    fn a_text_read_as_the_next_run_goes_on_is_not_told() {
        with_one_disk_thread(async {
            let turns = vec![Turn::Stall(STALLED), Turn::Stall(STALLED)];
            let mut rig = Rig::new(Mode::Plan { path: None }, turns).await;
            let hung = hung_read(&mut rig).await;
            rig.prompt().await;
            rig.watch.find(streams).await;
            drop(hung);
            assert_eq!(rig.told().await, [], "{HALF_WRITTEN}");
            let target = CancelTarget::All;
            rig.send(Command::Cancel { target }).await;
            assert_eq!(rig.told().await, unshown(PLAN));
        });
    }
}
