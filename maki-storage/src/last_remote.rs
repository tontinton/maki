use std::fs;

use tracing::warn;

use crate::{StateDir, atomic_write};

const LAST_REMOTE_FILE: &str = "last-remote";

/// `target` is where the last session of `maki --remote` opened, as the user would type it.
pub fn persist_last_remote(dir: &StateDir, target: &str) {
    if let Err(e) = atomic_write(&dir.path().join(LAST_REMOTE_FILE), target.as_bytes()) {
        warn!(error = %e, "failed to persist the last remote target");
    }
}

pub fn read_last_remote(dir: &StateDir) -> Option<String> {
    let target = fs::read_to_string(dir.path().join(LAST_REMOTE_FILE)).ok()?;
    let target = target.trim();
    (!target.is_empty()).then(|| target.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const FIRST: &str = "box:/srv/app";
    const SECOND: &str = "local:/srv/my app";

    #[test]
    fn the_last_target_replaces_the_one_before() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        assert_eq!(read_last_remote(&dir), None);

        for target in [FIRST, SECOND] {
            persist_last_remote(&dir, target);
            assert_eq!(read_last_remote(&dir).as_deref(), Some(target));
        }
    }
}
