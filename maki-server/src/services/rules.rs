//! The permission rules clients list and remove: the ones a session has of its
//! own, and those the permissions files keep for every session of the process.
//! What reads or writes a file here blocks, so a driver has it done elsewhere.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use maki_agent::permissions::PermissionManager;
use maki_config::{
    ConfigRuleView, DefaultEffect, Effect, PermissionRule as AgentRule, PermissionTarget,
    RuleOrigin, UNTRUSTED_PROJECT_WRITE, remove_permission_rule,
};
use maki_protocol::{ApiError, PermissionRule, PermissionRules, RejectCode, RuleEffect, RuleLayer};
use tokio::sync::watch;
use tracing::warn;

pub(crate) const RULE_GONE: &str = "no such rule";
const DEFAULT_STAYS: &str = "a default is no rule, so change it in permissions.toml";
/// How a default is listed, `default` or `bash default`. No section of a file has such
/// a name, so none passes for a rule.
const DEFAULT: &str = "default";
const FILES: [RuleOrigin; 2] = [RuleOrigin::Global, RuleOrigin::Project];

/// The sessions of a process, for which a rule that left its file has to be gone
/// at once.
#[derive(Default)]
pub(crate) struct SavedRules {
    sessions: Mutex<Vec<Weak<PermissionManager>>>,
    /// Whether a rule left its file since the process started.
    removed: AtomicBool,
    changed: watch::Sender<()>,
}

impl SavedRules {
    /// From here on `session` hears of removals. `true` when one came before,
    /// which `session` may have read its rules ahead of, so it has to read them
    /// again. Never for one that shares them with a session in here, which heard, or
    /// whatever somebody wrote to a file would count with the next tab.
    pub(crate) fn enter(&self, session: &Arc<PermissionManager>) -> bool {
        let mut sessions = lock(&self.sessions);
        sessions.retain(|session| session.strong_count() > 0);
        let mut known = sessions.iter().filter_map(Weak::upgrade);
        let is_known = known.any(|known| known.shares_saved_rules(session));
        sessions.push(Arc::downgrade(session));
        drop(sessions);
        !is_known && self.removed.load(Ordering::SeqCst)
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
    /// every session that goes by it. The copy goes too that an "always" answer has in
    /// one until it is saved, or for good in a session an older build stored. It looks
    /// like a rule the session has on its own, so such a one goes with it.
    ///
    /// Nothing else changes for any of them, whatever the file says by now. So no
    /// session reads its file again, and a project on a dead disk holds up nobody
    /// else.
    pub(crate) fn remove(
        &self,
        session: &PermissionManager,
        asked: &PermissionRule,
    ) -> Result<(), ApiError> {
        if defaults(session).any(|default| default == *asked) {
            return Err(invalid(DEFAULT_STAYS));
        }
        let view = session
            .saved_rules()
            .into_iter()
            .find(|view| saved_rule(view) == *asked)
            .ok_or_else(gone)?;
        let ConfigRuleView { rule, origin } = &view;
        // Also with a file that the user's yes does not cover any more. The rule counts, and
        // all this does to the file is to take it out.
        let project = session.project_config();
        if *origin == RuleOrigin::Project && !project.is_trusted() {
            return Err(invalid(UNTRUSTED_PROJECT_WRITE));
        }
        // Ahead of the lock, which a project on a dead disk would hold for good.
        let readable = session.check_saved_rules(*origin);
        readable.map_err(|e| invalid(&e))?;
        let target = match origin {
            RuleOrigin::Global => PermissionTarget::Global,
            RuleOrigin::Project => PermissionTarget::Project(project.clone()),
        };
        // One that somebody took out of the file before still counts here until now.
        let forget = || self.forget(session, &view);
        let scope = rule.scope.as_deref();
        remove_permission_rule(&rule.tool, scope, rule.effect, &target, forget)
            .map_err(|e| invalid(&e))?;
        self.tell();
        Ok(())
    }

    fn forget(&self, session: &PermissionManager, view: &ConfigRuleView) {
        self.removed.store(true, Ordering::SeqCst);
        let sessions = lock(&self.sessions).clone();
        let goes_by_it = |other: &Arc<PermissionManager>| {
            view.origin == RuleOrigin::Global || shares_project_file(session, other)
        };
        for other in sessions.iter().filter_map(Weak::upgrade).filter(goes_by_it) {
            other.drop_saved_rule(view);
            other.remove_session_rule(&view.rule);
        }
    }
}

/// The rules `session` goes by now, its own first, and the defaults of the files.
/// `error` is what [`unreadable`] found. The saved ones are sorted by tool, since they
/// are kept in maps, whose order would make each list look like a change.
pub(crate) fn told(session: &PermissionManager, error: Option<String>) -> PermissionRules {
    let own = session.session_rules_snapshot();
    let own = own.iter().map(|rule| listed(rule, RuleLayer::Session));
    let views = session.saved_rules();
    let saved = views.iter().map(saved_rule);
    let mut saved: Vec<_> = saved.chain(defaults(session)).collect();
    saved.sort_by(|a, b| a.tool.cmp(&b.tool));
    saved.dedup();
    PermissionRules {
        rules: own.chain(saved).collect(),
        project_read_only: !session.project_is_trusted(),
        error,
    }
}

/// Why a file cannot be read, and its rules count as they did, or what in it does not
/// count. The picker has one line for it, so that is the first and how many there are.
pub(crate) fn unreadable(session: &PermissionManager) -> Option<String> {
    let files = FILES.into_iter();
    let faults = files.flat_map(|file| session.saved_rules_faults(file));
    let faults: Vec<_> = faults.collect();
    Some(match faults.as_slice() {
        [] => return None,
        [only] => only.clone(),
        [first, ..] => format!("(1 of {}) {first}", faults.len()),
    })
}

/// For a session that read its files as a rule was on its way out of them.
pub(crate) fn read_again(session: &PermissionManager) {
    for file in FILES {
        if let Err(error) = session.reload_saved_rules(file) {
            warn!(%error, "a permissions file still counts as it was");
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

fn shares_project_file(session: &PermissionManager, other: &PermissionManager) -> bool {
    let (project, others) = (session.project_config(), other.project_config());
    others.is_trusted() && project.config_root() == others.config_root()
}

fn saved_rule(view: &ConfigRuleView) -> PermissionRule {
    listed(&view.rule, layer(view.origin))
}

/// The default of a server is a rule of it already. One that asks is left out, since
/// [`RuleEffect`] has no word for it.
fn defaults(session: &PermissionManager) -> impl Iterator<Item = PermissionRule> + use<> {
    let defaults = session.saved_defaults().into_iter();
    defaults.filter_map(|(tool, (default, origin))| {
        let tool = match tool {
            None => DEFAULT.into(),
            Some(tool) if tool.is_mcp() => return None,
            Some(tool) => format!("{tool} {DEFAULT}"),
        };
        let effect = match default {
            DefaultEffect::Allow => RuleEffect::Allow,
            DefaultEffect::Deny => RuleEffect::Deny,
            DefaultEffect::Prompt => return None,
        };
        Some(PermissionRule {
            layer: layer(origin),
            tool,
            scope: None,
            effect,
        })
    })
}

fn layer(origin: RuleOrigin) -> RuleLayer {
    match origin {
        RuleOrigin::Global => RuleLayer::Global,
        RuleOrigin::Project => RuleLayer::Project,
    }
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
    use maki_config::project::{TrustMode, resolve, resolve_noninteractive};
    use maki_config::{PROJECT_DIR, ProjectConfig, ToolKey, load_permissions};
    use maki_providers::test_support::isolated_home;
    use maki_storage::trusted_folders::{CanonicalFolder, TrustedFolders};
    use maki_storage::{StateDir, paths};
    use tempfile::TempDir;

    use super::*;

    const FILE: &str = "permissions.toml";
    const TOOL: &str = "bash";
    const SCOPE: &str = "git *";
    const COMMAND: &str = "git log";
    /// What somebody else writes to a file while the session is open.
    const BY_HAND: &str = "curl *";
    const NOT_TOML: &str = "[bash\n";
    const SERVER: &str = "github.*";
    const SERVER_TOOL: &str = "github.search";
    const DENIES_SERVER: &str = "[mcp.github]\ndefault = \"deny\"\n";
    const DENIES_TOOL: &str = "[mcp.github]\ndeny = [\"search\"]\n";
    const STILL_THERE: &str = "the rule holds on";
    const WENT_ALONG: &str = "a rule nobody asked to remove went along";
    const CAME_IN: &str = "a rule nobody allowed in maki counts";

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
        allow_scope(SCOPE)
    }

    fn allow_scope(scope: &str) -> AgentRule {
        AgentRule {
            tool: ToolKey::native(TOOL),
            scope: Some(scope.into()),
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

    /// Neither the list nor a removal reads what somebody wrote to a file since the
    /// session opened, nor does a tab that opens after one.
    #[test]
    fn nothing_written_by_hand_comes_in() {
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(&saved());
        write_project(&cwd, &format!("[{TOOL}]\ndeny = [\"rm *\"]\n"));
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));
        let before = told(&session, None);
        let widened = format!("[{TOOL}]\nallow = [\"{SCOPE}\", \"{BY_HAND}\"]\n");
        write_global(&widened);
        write_project(&cwd, &widened);

        assert_eq!(unreadable(&session), None);
        assert_eq!(told(&session, None), before, "{CAME_IN}");
        let global = listed(&allow(), RuleLayer::Global);
        rules.remove(&session, &global).unwrap();
        let next_tab = Arc::new(session.fork());
        assert!(!rules.enter(&next_tab), "{CAME_IN}");

        let mut left = before.rules;
        left.retain(|rule| *rule != global);
        for session in [&session, &next_tab] {
            assert_eq!(told(session, None).rules, left, "{CAME_IN}");
            let by_hand = listed(&allow_scope(BY_HAND), RuleLayer::Global);
            assert_eq!(rules.remove(session, &by_hand), Err(gone()));
        }
        let file = fs::read_to_string(paths::config_dir().unwrap().join(FILE)).unwrap();
        assert!(file.contains(BY_HAND) && !file.contains(SCOPE), "{file}");
    }

    /// Another process took it out, and here it counts until the user removes it.
    #[test]
    fn a_rule_that_left_its_file_before_can_still_be_removed() {
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(&saved());
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));
        write_global("");
        let global = listed(&allow(), RuleLayer::Global);
        assert!(told(&session, None).rules.contains(&global));

        rules.remove(&session, &global).unwrap();

        assert!(!is_allowed(&session), "{STILL_THERE}");
    }

    /// The copy an answer leaves in the session covers every scope by a `*`, and the
    /// rule in the file has none.
    #[test]
    fn the_copy_of_an_answer_about_a_server_goes_too() {
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(DENIES_TOOL);
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));
        let other = opened(&rules, trusted(cwd.path()));
        let deny = AgentRule {
            tool: ToolKey::parse(SERVER_TOOL).unwrap(),
            scope: None,
            effect: Effect::Deny,
        };
        for session in [&session, &other] {
            session.add_session_rule(AgentRule {
                scope: Some("*".into()),
                ..deny.clone()
            });
        }

        rules
            .remove(&session, &listed(&deny, RuleLayer::Global))
            .unwrap();

        for session in [&session, &other] {
            assert!(told(session, None).rules.is_empty(), "{STILL_THERE}");
        }
    }

    /// The user took his yes back in another terminal. The session goes by the rule all the
    /// same until it ends, so it has to be possible to take that away.
    #[test]
    fn a_rule_goes_from_a_file_the_yes_covers_no_more() {
        let _home = isolated_home();
        let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        write_project(&cwd, &saved());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let folder = CanonicalFolder::resolve(cwd.path()).unwrap();
        let trust = TrustedFolders::new(&storage);
        trust.add(&folder, &[FILE]).unwrap();
        let project = resolve(&storage, cwd.path(), TrustMode::Consult).project_config;
        let rules = SavedRules::default();
        let session = opened(&rules, project);
        assert!(is_allowed(&session));
        trust.remove(folder.path()).unwrap();

        rules
            .remove(&session, &listed(&allow(), RuleLayer::Project))
            .unwrap();

        assert!(!is_allowed(&session), "{STILL_THERE}");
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

    /// They count, so the list has them, and only an editor changes them. The one of a
    /// server is a rule of it.
    #[test]
    fn a_default_is_listed_and_stays() {
        const FALLBACKS: &str = r#"
default = "deny"
[bash]
allow = ["git *"]
default = "allow"
[webfetch]
default = "prompt"
[mcp.github]
default = "deny"
"#;
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(FALLBACKS);
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));
        let of_global = |tool: &str, effect| PermissionRule {
            layer: RuleLayer::Global,
            tool: tool.into(),
            scope: None,
            effect,
        };
        let bash = of_global("bash default", RuleEffect::Allow);
        let every = of_global("default", RuleEffect::Deny);
        let server = of_global(SERVER, RuleEffect::Deny);
        let git = listed(&allow(), RuleLayer::Global);

        let before = told(&session, None);
        assert_eq!(before.rules, [git, bash.clone(), every.clone(), server]);
        for default in [bash, every] {
            let refused = rules.remove(&session, &default);
            assert_eq!(refused, Err(invalid(DEFAULT_STAYS)));
        }

        assert_eq!(told(&session, None), before);
        let file = fs::read_to_string(paths::config_dir().unwrap().join(FILE)).unwrap();
        assert_eq!(file, FALLBACKS);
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
        write_project(&dead, &format!("[{TOOL}]\nallow = [\"{BY_HAND}\"]\n"));
        let rules = Arc::new(SavedRules::default());
        let stuck = opened(&rules, trusted(dead.path()));
        let session = opened(&rules, trusted(elsewhere.path()));
        let file = dead.path().join(PROJECT_DIR).join(FILE);
        fs::remove_file(&file).unwrap();
        // Its reader waits until the writer closes.
        assert!(Command::new(MKFIFO).arg(&file).status().unwrap().success());
        let asked = listed(&allow_scope(BY_HAND), RuleLayer::Project);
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
        fs::remove_file(&file).unwrap();
        drop(disk);
        assert_eq!(hanging.join().unwrap(), Ok(()));
    }

    /// Without the mistake the allows beside it would count, and nobody said yes to that.
    #[test]
    fn a_section_with_a_mistake_is_told_and_not_changed() {
        const MISTAKES: &str = "[bash]\nallow = [\"git *\"]\ndeny = \"rm *\"\ndenny = [\"mv *\"]\n";
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        write_global(&saved());
        let rules = SavedRules::default();
        let session = opened(&rules, trusted(cwd.path()));
        write_global(MISTAKES);

        let told = unreadable(&session).unwrap();
        assert!(told.contains(FILE) && told.contains("1 of 2"), "{told}");
        let refused = rules.remove(&session, &listed(&allow(), RuleLayer::Global));

        assert!(matches!(refused, Err(ApiError::Rejected { .. })));
        assert!(is_allowed(&session));
        let file = fs::read_to_string(paths::config_dir().unwrap().join(FILE)).unwrap();
        assert_eq!(file, MISTAKES);
        assert!(!is_allowed(&opened(&rules, trusted(cwd.path()))));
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
