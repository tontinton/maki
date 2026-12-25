//! The permission rules clients list and remove: the ones a session has of its
//! own, and those the permissions files keep for every session of the process.
//! What reads or writes a file here blocks, so a driver has it done elsewhere.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maki_agent::permissions::PermissionManager;
use maki_config::project::GatedFile;
use maki_config::{
    ConfigRuleView, Effect, PermissionRule as AgentRule, PermissionTarget, RuleOrigin,
    UNTRUSTED_PROJECT_WRITE, remove_permission_rule,
};
use maki_protocol::{ApiError, PermissionRule, PermissionRules, RejectCode, RuleEffect, RuleLayer};
use tokio::sync::watch;
use tracing::warn;

pub(crate) const RULE_GONE: &str = "no such rule";

/// The sessions of a process, for which a rule that left its file has to be gone
/// at once.
#[derive(Default)]
pub(crate) struct SavedRules {
    sessions: Mutex<Vec<Weak<PermissionManager>>>,
    /// Whether a rule left its file since the process started.
    removed: AtomicBool,
    changed: watch::Sender<()>,
}

/// What the files said when they were last read.
#[derive(Clone)]
pub(crate) struct Listed {
    rules: Vec<PermissionRule>,
    error: Option<String>,
}

impl SavedRules {
    /// From here on `session` hears of removals. `true` when one came before,
    /// which `session` may have read its rules ahead of, so it has to read them
    /// again.
    pub(crate) fn enter(&self, session: &Arc<PermissionManager>) -> bool {
        let mut sessions = lock(&self.sessions);
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(session));
        drop(sessions);
        self.removed.load(Ordering::SeqCst)
    }

    /// Hears of each [`Self::tell`].
    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// Has every session that lists its rules look at them again.
    pub(crate) fn tell(&self) {
        self.changed.send_replace(());
    }

    /// Takes the rule that equals `asked` in every field out of its file, for
    /// every session that goes by it. The copy goes too that an "always" answer
    /// left in one. It looks like a rule the session has on its own, so such a one
    /// goes with it. No lock is held over a read, and a session reads only the file
    /// that changed, so a project on a dead disk holds up nobody else.
    pub(crate) fn remove(
        &self,
        session: &PermissionManager,
        asked: &PermissionRule,
    ) -> Result<(), ApiError> {
        reload(session).map_err(|e| invalid(&e))?;
        let ConfigRuleView { rule, origin } = session
            .saved_rules()
            .into_iter()
            .find(|view| saved_rule(view) == *asked)
            .ok_or_else(gone)?;
        let project = session.project_config();
        if origin == RuleOrigin::Project && !project.still_covers(GatedFile::Permissions) {
            return Err(invalid(UNTRUSTED_PROJECT_WRITE));
        }
        let target = match origin {
            RuleOrigin::Global => PermissionTarget::Global,
            RuleOrigin::Project => PermissionTarget::Project(project.clone()),
        };
        let removed =
            remove_permission_rule(&rule.tool, rule.scope.as_deref(), rule.effect, &target);
        if !removed.map_err(|message| ApiError::Internal { message })? {
            return Err(gone());
        }
        self.removed.store(true, Ordering::SeqCst);
        let sessions = lock(&self.sessions).clone();
        let goes_by_it = |other: &Arc<PermissionManager>| {
            origin == RuleOrigin::Global || shares_project_file(session, other)
        };
        for other in sessions.iter().filter_map(Weak::upgrade).filter(goes_by_it) {
            if let Err(error) = other.reload_saved_rules(origin) {
                warn!(%error, "a permissions file still counts as it was");
            }
            other.remove_session_rule(&rule);
        }
        self.tell();
        Ok(())
    }
}

impl Listed {
    /// `session` goes by what is read here from then on, so no rule holds that a
    /// client does not find in the list. Sorted by tool, since the files are read
    /// into maps, whose order would make each read look like a change.
    pub(crate) fn read(session: &PermissionManager) -> Self {
        match reload(session) {
            Ok(()) => {
                let views = session.saved_rules();
                let mut rules: Vec<_> = views.iter().map(saved_rule).collect();
                rules.sort_by(|a, b| a.tool.cmp(&b.tool));
                rules.dedup();
                Self { rules, error: None }
            }
            Err(error) => Self {
                rules: Vec::new(),
                error: Some(error),
            },
        }
    }

    /// With the rules `session` has of its own by now, which come first.
    pub(crate) fn told(&self, session: &PermissionManager) -> PermissionRules {
        let own = session.session_rules_snapshot();
        let own = own.iter().map(|rule| listed(rule, RuleLayer::Session));
        PermissionRules {
            rules: own.chain(self.rules.iter().cloned()).collect(),
            project_read_only: !session.project_is_trusted(),
            error: self.error.clone(),
        }
    }
}

/// Removes the session's own rule that equals `asked` in every field.
pub(crate) fn remove_own(
    session: &PermissionManager,
    asked: &PermissionRule,
) -> Result<(), ApiError> {
    let own = session.session_rules_snapshot();
    own.iter()
        .find(|rule| listed(rule, RuleLayer::Session) == *asked)
        .filter(|rule| session.remove_exact_session_rule(rule))
        .map(|_| ())
        .ok_or_else(gone)
}

/// Both files, also when the first cannot be read.
fn reload(session: &PermissionManager) -> Result<(), String> {
    let read =
        [RuleOrigin::Global, RuleOrigin::Project].map(|file| session.reload_saved_rules(file));
    read.into_iter().collect()
}

fn shares_project_file(session: &PermissionManager, other: &PermissionManager) -> bool {
    let (project, others) = (session.project_config(), other.project_config());
    others.is_trusted() && project.config_root() == others.config_root()
}

fn saved_rule(view: &ConfigRuleView) -> PermissionRule {
    let layer = match view.origin {
        RuleOrigin::Global => RuleLayer::Global,
        RuleOrigin::Project => RuleLayer::Project,
    };
    listed(&view.rule, layer)
}

fn listed(rule: &AgentRule, layer: RuleLayer) -> PermissionRule {
    PermissionRule {
        layer,
        tool: rule.tool.to_string(),
        scope: rule.scope.clone(),
        effect: match rule.effect {
            Effect::Allow => RuleEffect::Allow,
            Effect::Deny => RuleEffect::Deny,
        },
    }
}

fn gone() -> ApiError {
    invalid(RULE_GONE)
}

fn invalid(message: &str) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message: message.into(),
    }
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    #[cfg(unix)]
    use std::{process::Command, sync::mpsc, thread, time::Duration};

    use maki_agent::permissions::PermissionCheck;
    use maki_config::project::{TrustMode, resolve_noninteractive};
    use maki_config::{PROJECT_DIR, ProjectConfig, ToolKey, load_permissions};
    use maki_providers::test_support::isolated_home;
    use maki_storage::paths;
    use tempfile::TempDir;

    use super::*;

    const FILE: &str = "permissions.toml";
    const TOOL: &str = "bash";
    const SCOPE: &str = "git *";
    const COMMAND: &str = "git log";
    const NOT_TOML: &str = "[bash\n";
    const SERVER: &str = "github.*";
    const SERVER_TOOL: &str = "github.search";
    const DENIES_SERVER: &str = "[mcp.github]\ndefault = \"deny\"\n";
    const STILL_THERE: &str = "the rule holds on";
    const WENT_ALONG: &str = "a rule nobody asked to remove went along";

    fn saved() -> String {
        format!("[{TOOL}]\nallow = [\"{SCOPE}\"]\n")
    }

    fn write_global(content: &str) {
        fs::write(paths::config_dir().unwrap().join(FILE), content).unwrap();
    }

    fn write_project(cwd: &TempDir, content: &str) {
        let dir = cwd.path().join(PROJECT_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE), content).unwrap();
    }

    fn trusted(cwd: &Path) -> ProjectConfig {
        resolve_noninteractive(cwd, TrustMode::Session).project_config
    }

    /// A session as it opens, in the list of its process.
    fn opened(saved: &SavedRules, project: ProjectConfig) -> Arc<PermissionManager> {
        let cwd = project.config_root().to_path_buf();
        let config = load_permissions(&project);
        let session = PermissionManager::new(config, cwd, project, Arc::default());
        let session = Arc::new(session);
        saved.enter(&session);
        session
    }

    fn allow() -> AgentRule {
        AgentRule {
            tool: ToolKey::native(TOOL),
            scope: Some(SCOPE.into()),
            effect: Effect::Allow,
        }
    }

    fn is_allowed(session: &PermissionManager) -> bool {
        let check = session.check(&ToolKey::native(TOOL), COMMAND, None);
        matches!(check, PermissionCheck::Allowed)
    }

    /// An answer for one project says nothing about another.
    #[test]
    fn a_rule_of_a_project_leaves_the_answers_of_another() {
        let _home = isolated_home();
        let (here, elsewhere) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        write_project(&here, &saved());
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(here.path()));
        let sibling = opened(&rules, trusted(here.path()));
        let untrusted = opened(&rules, ProjectConfig::discover(here.path()));
        let other = opened(&rules, trusted(elsewhere.path()));
        for session in [&sibling, &untrusted, &other] {
            session.add_session_rule(allow());
        }

        rules
            .remove(&session, &listed(&allow(), RuleLayer::Project))
            .unwrap();

        assert!(
            !is_allowed(&session) && !is_allowed(&sibling),
            "{STILL_THERE}"
        );
        assert!(is_allowed(&untrusted) && is_allowed(&other), "{WENT_ALONG}");
    }

    /// The other file has the same rule, so it still holds.
    #[test]
    fn a_rule_in_both_files_goes_from_the_one_asked_for() {
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(&saved());
        write_project(&cwd, &saved());
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));

        for (layer, holds) in [(RuleLayer::Global, true), (RuleLayer::Project, false)] {
            rules.remove(&session, &listed(&allow(), layer)).unwrap();
            assert_eq!(is_allowed(&session), holds);
        }
    }

    /// A file saves it as the default of the server, which is no rule in there. The
    /// other session is a fork, as those a frontend attaches are.
    #[test]
    fn a_deny_of_a_whole_server_goes_too() {
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(DENIES_SERVER);
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));
        let fork = session.fork();
        let tool = ToolKey::parse(SERVER_TOOL).unwrap();
        let denies = || matches!(fork.check(&tool, "", None), PermissionCheck::Denied(_));
        assert!(denies());
        let deny = AgentRule {
            tool: ToolKey::parse(SERVER).unwrap(),
            scope: None,
            effect: Effect::Deny,
        };

        rules
            .remove(&session, &listed(&deny, RuleLayer::Global))
            .unwrap();

        assert!(!denies(), "{STILL_THERE}");
    }

    /// The disk of a project went away, and with it whoever reads its file. The
    /// rule still leaves every session, that of the project too.
    #[cfg(unix)]
    #[test]
    fn a_project_on_a_dead_disk_holds_up_nobody_else() {
        const MKFIFO: &str = "mkfifo";
        const HELD_UP: &str = "the disk of another project held up the removal";
        const GUARD: Duration = Duration::from_secs(10);
        let _home = isolated_home();
        let (dead, elsewhere) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        write_global(&saved());
        write_project(&dead, "");
        let rules = Arc::new(SavedRules::default());
        let stuck = opened(&rules, trusted(dead.path()));
        let session = opened(&rules, trusted(elsewhere.path()));
        let file = dead.path().join(PROJECT_DIR).join(FILE);
        fs::remove_file(&file).unwrap();
        // Its reader waits until the writer closes.
        assert!(Command::new(MKFIFO).arg(&file).status().unwrap().success());
        let asked = listed(&allow(), RuleLayer::Project);
        let (theirs, held) = (Arc::clone(&rules), Arc::clone(&stuck));
        let hanging = thread::spawn(move || theirs.remove(&held, &asked));
        let disk = fs::OpenOptions::new().write(true).open(&file).unwrap();

        let (done, removed) = mpsc::channel();
        let (ours, asking) = (Arc::clone(&rules), Arc::clone(&session));
        thread::spawn(move || {
            let _ = done.send(ours.remove(&asking, &listed(&allow(), RuleLayer::Global)));
        });

        let removed = removed.recv_timeout(GUARD).expect(HELD_UP);
        assert_eq!(removed, Ok(()));
        assert!(
            !is_allowed(&session) && !is_allowed(&stuck),
            "{STILL_THERE}"
        );
        assert!(!hanging.is_finished());
        // The session changed meanwhile, so it looks at the file once more.
        fs::remove_file(&file).unwrap();
        drop(disk);
        assert!(hanging.join().unwrap().is_err());
    }

    /// Its project broke the file since, which must not take its denies away.
    #[test]
    fn a_removal_keeps_the_denies_of_a_file_that_broke() {
        let _home = isolated_home();
        let (here, elsewhere) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        write_global(&saved());
        write_project(&elsewhere, &format!("[{TOOL}]\ndeny = [\"rm *\"]\n"));
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(here.path()));
        let other = opened(&rules, trusted(elsewhere.path()));
        write_project(&elsewhere, NOT_TOML);

        rules
            .remove(&session, &listed(&allow(), RuleLayer::Global))
            .unwrap();

        assert!(!is_allowed(&other), "{STILL_THERE}");
        let check = other.check(&ToolKey::native(TOOL), "rm -r .", None);
        assert!(matches!(check, PermissionCheck::Denied(_)), "{WENT_ALONG}");
    }
}
