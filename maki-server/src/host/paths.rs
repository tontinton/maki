//! The paths a client names, as this host spells them. The disk of one may never
//! answer, so each is looked up before its command reaches the driver, which
//! would keep the whole session waiting.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_protocol::{ApiError, Command, ConfigChange, Mode, RejectCode};
use maki_storage::StateDir;
use maki_storage::paths::{canonical_key, canonicalize_strict};
use maki_storage::plans::plans_dir;
use tokio::sync::{OnceCell, Semaphore};
use tokio::task;

use super::rejected;
use crate::asks::in_time;

const NO_SUCH_FOLDER: &str = "not an absolute path to a folder of this host";
const UNREADABLE_NAME: &str = "the folder's name is not valid UTF-8, and no client could read it";
pub(super) const NOT_A_PLAN_FILE: &str = "the host keeps no plans there";
pub(super) const DISK_IS_SILENT: &str = "the disk of that path does not answer";
/// A thread that asks a mount that is gone never comes back, and the saves of
/// every session need one of the same pool.
const MAX_LOOKUPS: usize = 16;

static LOOKUPS: Semaphore = Semaphore::const_new(MAX_LOOKUPS);

/// What the path of a command is on this host, or why the host refuses it.
pub(super) type Found = Result<PathBuf, ApiError>;

/// The plan files a client of one session may name.
pub(super) struct Plans {
    storage: StateDir,
    /// Those that are not where the host keeps plans: the one the session was
    /// stored with, and each its own frontend named.
    known: Mutex<Vec<Arc<KnownPlan>>>,
}

struct KnownPlan {
    path: PathBuf,
    /// Where a write to it lands, looked up once. Its spelling if the disk does
    /// not say.
    lands_at: OnceCell<PathBuf>,
}

impl KnownPlan {
    async fn lands_at(&self) -> &Path {
        let look_up = || async {
            let path = self.path.clone();
            let found = on_disk(move || canonical_key(&path)).await;
            found.unwrap_or_else(|_| self.path.clone())
        };
        self.lands_at.get_or_init(look_up).await
    }
}

impl Plans {
    pub(super) fn new(storage: StateDir, known: Option<PathBuf>) -> Arc<Self> {
        let plans = Self {
            storage,
            known: Mutex::default(),
        };
        if let Some(known) = known {
            plans.trust(&known);
        }
        Arc::new(plans)
    }

    fn known(&self) -> MutexGuard<'_, Vec<Arc<KnownPlan>>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn trust(&self, plan: &Path) {
        let mut known = self.known();
        if known.iter().all(|known| known.path != plan) {
            known.push(Arc::new(KnownPlan {
                path: plan.to_path_buf(),
                lands_at: OnceCell::new(),
            }));
        }
    }

    /// The plan file `named` by a client, as this host spells it. In plan mode
    /// the agent writes that file unasked, so a client may name only a known one,
    /// or one inside the folder plans are kept in. Compared as a write would
    /// land, with links and `..` followed. No link of the client's is in what
    /// this returns, so nobody can point the path elsewhere later.
    pub(super) async fn check(&self, named: &Path) -> Found {
        let known = self.known().clone();
        if let Some(known) = known.iter().find(|known| known.path == named) {
            return Ok(known.path.clone());
        }
        let (named, folder) = (named.to_path_buf(), plans_dir(&self.storage));
        let (lands_at, inside) = on_disk(move || {
            let lands_at = canonical_key(&named);
            let inside = lands_at.strip_prefix(canonical_key(&folder)).ok();
            let inside = inside.filter(|file| !file.as_os_str().is_empty());
            let inside = inside.map(|file| folder.join(file));
            (lands_at, inside)
        })
        .await?;
        for known in &known {
            if known.lands_at().await == lands_at {
                return Ok(known.path.clone());
            }
        }
        inside
            .filter(|plan| plan.to_str().is_some())
            .ok_or_else(|| rejected(RejectCode::InvalidValue, NOT_A_PLAN_FILE))
    }

    /// The path `command` names, `None` if it names none.
    pub(super) async fn look_up(&self, command: &Command) -> Option<Found> {
        match named_by(command)? {
            Named::Plan(plan) => Some(self.check(plan).await),
            Named::Folder(folder) => {
                let folder = folder.to_path_buf();
                Some(on_disk(move || find_folder(&folder)).await.flatten())
            }
        }
    }

    /// [`Self::look_up`] for the frontend that attached the session. It is this
    /// process, so it may plan in any file. It waits for no other thread, or its
    /// commands would lose their order, so a folder is looked up right here. The
    /// frontend changes to that folder on its own thread anyway.
    pub(super) fn look_up_own(&self, command: &Command) -> Option<Found> {
        Some(match named_by(command)? {
            Named::Plan(plan) => {
                self.trust(plan);
                Ok(plan.to_path_buf())
            }
            Named::Folder(folder) => find_folder(folder),
        })
    }
}

enum Named<'a> {
    Folder(&'a Path),
    Plan(&'a Path),
}

fn named_by(command: &Command) -> Option<Named<'_>> {
    match command {
        Command::SetCwd { cwd } => Some(Named::Folder(cwd)),
        Command::SetPlanFile { path, .. } => path.as_deref().map(Named::Plan),
        Command::Config {
            change: ConfigChange::Mode { mode },
        } => named_plan(mode).map(Named::Plan),
        _ => None,
    }
}

pub(super) fn named_plan(mode: &Mode) -> Option<&Path> {
    match mode {
        Mode::Plan { path } => path.as_deref(),
        _ => None,
    }
}

/// `named` as the disk has it. No event could name a folder that is no UTF-8.
fn find_folder(named: &Path) -> Found {
    let found = Some(named)
        .filter(|named| named.is_absolute())
        .and_then(|named| canonicalize_strict(named).ok())
        .filter(|folder| folder.is_dir());
    let refused = |why| rejected(RejectCode::InvalidValue, why);
    let folder = found.ok_or_else(|| refused(NO_SUCH_FOLDER))?;
    match folder.to_str() {
        Some(_) => Ok(folder),
        None => Err(refused(UNREADABLE_NAME)),
    }
}

/// Runs `ask` on a thread of its own, for as long as a disk may take.
pub(super) async fn on_disk<T: Send + 'static>(
    ask: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    let answer = in_time(async {
        let turn = LOOKUPS.acquire().await.ok()?;
        let asked = task::spawn_blocking(move || {
            let _turn = turn;
            ask()
        });
        asked.await.ok()
    });
    let answer = answer.await.flatten();
    answer.ok_or_else(|| rejected(RejectCode::InvalidValue, DISK_IS_SILENT))
}

/// How many threads are asking a disk, those that hang too.
#[cfg(test)]
pub(super) fn lookups_under_way() -> usize {
    MAX_LOOKUPS - LOOKUPS.available_permits()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use futures::future::{join, join_all};
    use tokio::runtime::Builder;
    use tokio::time;

    use super::*;
    use crate::asks::DISK_LIMIT;

    /// The writer of the session files runs on the same threads.
    #[test]
    fn lookups_that_never_end_leave_a_thread_for_the_saves() {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .max_blocking_threads(MAX_LOOKUPS + 1)
            .build();
        runtime.unwrap().block_on(async {
            let mut hung = Vec::new();
            let lookups: Vec<_> = (0..=MAX_LOOKUPS)
                .map(|_| {
                    let (release, held) = mpsc::channel::<()>();
                    hung.push(release);
                    on_disk(move || held.recv())
                })
                .collect();
            let (looked_up, ()) = join(join_all(lookups), time::advance(DISK_LIMIT)).await;
            assert!(looked_up.iter().all(Result::is_err));
            task::spawn_blocking(|| ()).await.unwrap();
        });
    }
}
