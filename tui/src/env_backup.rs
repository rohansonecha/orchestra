// env_backup.rs — Keeps ~/.orchestra/env.bak, the last good copy of
// ~/.orchestra/env, and says when the file loses a variable it had.
//
// Only `orchestra watch` runs this, so env.bak has one writer. A file that
// lost a variable never replaces the copy: restore it with RESTORE, or
// accept the removal with ACCEPT. Values are never logged.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::paths;
use crate::repo;

const RESTORE: &str = "cp -p ~/.orchestra/env.bak ~/.orchestra/env";
const ACCEPT: &str = "cp -p ~/.orchestra/env ~/.orchestra/env.bak";

/// What the last checks found.
#[derive(Default)]
pub struct EnvBackup {
    /// Variables missing at the last check.
    missing: BTreeSet<String>,
    /// The last line `check` returned, so that it is logged once.
    told: Option<String>,
}

impl EnvBackup {
    /// One check of the real files.
    pub fn tick(&mut self) {
        if let Some(line) = self.check(&paths::env_file(), &paths::env_backup_file()) {
            crate::watch::log(&line);
        }
    }

    /// Copy `env` to `backup` unless it lost a variable. Returns the line to
    /// log, if there is a new one. A loss counts at the second check in a
    /// row: an editor may empty the file for a moment while it saves.
    fn check(&mut self, env: &Path, backup: &Path) -> Option<String> {
        let line = match self.compare(env, backup) {
            Ok(line) => line?,
            Err(e) => format!("env backup: {e}"),
        };
        if self.told.as_ref() == Some(&line) {
            return None;
        }
        self.told = Some(line.clone());
        Some(line)
    }

    fn compare(&mut self, env: &Path, backup: &Path) -> std::io::Result<Option<String>> {
        let (now, saved) = (read(env)?, read(backup)?);
        let have = names(&now);
        let missing: BTreeSet<String> = names(&saved).difference(&have).cloned().collect();
        if missing.is_empty() {
            self.missing.clear();
            if now != saved && !have.is_empty() {
                write_private(backup, &now)?;
            }
            // Only now, so that a repeated write error is logged once.
            self.told = None;
            return Ok(None);
        }
        if self.missing != missing {
            self.missing = missing;
            return Ok(None);
        }
        let list: Vec<&str> = missing.iter().map(String::as_str).collect();
        Ok(Some(format!(
            "~/.orchestra/env lost {}. Restore: {RESTORE} (removed on purpose? {ACCEPT})",
            list.join(", ")
        )))
    }
}

/// The file's bytes; none when it does not exist.
fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        r => r,
    }
}

/// The UPPER_CASE variables that have a value. Others are left out: a line
/// of a multi-line secret can look like `abc==`, and names are logged.
fn names(content: &[u8]) -> BTreeSet<String> {
    repo::env_file_entries(&String::from_utf8_lossy(content))
        .into_iter()
        // The padding of a base64 line: "Q0E==".
        .filter(|(_, value)| value != "=")
        .map(|(name, _)| name)
        .filter(|n| !n.starts_with(|c: char| c.is_ascii_digit()))
        .filter(|n| !n.contains(|c: char| c.is_ascii_lowercase()))
        .collect()
}

/// Replace `path` in one step with a file only the user can read.
fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let part = path.with_extension("bak.part");
    // A leftover part keeps its own mode, so it is not reused.
    match std::fs::remove_file(&part) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)?;
    f.write_all(content)?;
    f.sync_all()?;
    std::fs::rename(&part, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const GOOD: &str = "GH_TOKEN=fake-gh-1\nexport SAIL_API_KEY=fake-sail-1\n";
    const LOST: &str = "PATH=/x\nSAIL_API_KEY=dummy\n";

    /// A temp dir with an env file and a backup path, and their checker.
    struct World {
        _dir: tempfile::TempDir,
        env: PathBuf,
        backup: PathBuf,
        state: EnvBackup,
    }

    impl World {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            World {
                env: dir.path().join("env"),
                backup: dir.path().join("env.bak"),
                _dir: dir,
                state: EnvBackup::default(),
            }
        }

        /// A world whose `GOOD` env file has been copied.
        fn backed_up() -> Self {
            let mut w = Self::new();
            w.write(GOOD);
            assert_eq!(w.check(), None);
            assert_eq!(w.saved(), GOOD);
            w
        }

        fn write(&self, content: &str) {
            std::fs::write(&self.env, content).unwrap();
        }

        fn saved(&self) -> String {
            std::fs::read_to_string(&self.backup).unwrap()
        }

        fn check(&mut self) -> Option<String> {
            self.state.check(&self.env, &self.backup)
        }
    }

    #[test]
    fn a_good_file_is_copied() {
        use std::os::unix::fs::PermissionsExt;
        let mut w = World::backed_up();
        let mode = std::fs::metadata(&w.backup).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let changed = "GH_TOKEN=fake-gh-2\nSAIL_API_KEY=fake-sail-1\nLINEAR_TOKEN=fake-linear-1\n";
        w.write(changed);
        assert_eq!(w.check(), None);
        assert_eq!(w.saved(), changed);
    }

    #[test]
    fn a_lost_variable_keeps_the_copy_and_is_told_once() {
        let mut w = World::backed_up();
        w.write(LOST);
        assert_eq!(w.check(), None);
        assert_eq!(w.saved(), GOOD);
        let line = w.check().expect("told at the second check");
        assert!(line.contains("lost GH_TOKEN."), "{line}");
        assert!(line.contains(RESTORE), "{line}");
        for value in ["fake-gh-1", "fake-sail-1", "dummy"] {
            assert!(!line.contains(value), "{line}");
        }
        assert_eq!(w.saved(), GOOD);
        assert_eq!(w.check(), None);
        assert_eq!(w.saved(), GOOD);
    }

    #[test]
    fn restore_and_accept_end_the_warning() {
        let mut w = World::backed_up();
        w.write(LOST);
        assert_eq!(w.check(), None);
        assert!(w.check().is_some());

        std::fs::copy(&w.backup, &w.env).unwrap();
        assert_eq!(w.check(), None);
        w.write(LOST);
        assert_eq!(w.check(), None);
        assert!(w.check().is_some(), "the same loss is told again");

        std::fs::copy(&w.env, &w.backup).unwrap();
        assert_eq!(w.check(), None);
        assert_eq!(w.check(), None);
        assert_eq!(w.saved(), LOST);
    }

    #[test]
    fn an_emptied_or_deleted_file_is_a_loss() {
        let mut w = World::backed_up();
        w.write("");
        assert_eq!(w.check(), None);
        w.write(GOOD);
        assert_eq!(w.check(), None);
        assert_eq!(w.check(), None);

        std::fs::remove_file(&w.env).unwrap();
        assert_eq!(w.check(), None);
        let line = w.check().expect("told at the second check");
        assert!(line.contains("lost GH_TOKEN, SAIL_API_KEY."), "{line}");
        assert_eq!(w.saved(), GOOD);
    }

    #[test]
    fn nothing_to_save_makes_no_copy() {
        let mut w = World::new();
        assert_eq!(w.check(), None);
        assert!(!w.backup.exists());
        w.write("# export A=1\n");
        assert_eq!(w.check(), None);
        assert!(!w.backup.exists());
    }

    #[test]
    fn parts_of_a_secret_are_not_names() {
        let got = names(b"A_KEY=1\nMIIabc==\nQ0E==\nexport B2=x\nhttp_proxy=y\nEMPTY=\n9A=1\n");
        assert_eq!(got, BTreeSet::from(["A_KEY".into(), "B2".into()]));
    }

    #[test]
    fn a_write_error_is_told_once() {
        let mut w = World::new();
        w.write(GOOD);
        w.backup = w.env.with_file_name("missing").join("env.bak");
        let line = w.check().expect("told at the first check");
        assert!(line.starts_with("env backup: "), "{line}");
        assert_eq!(w.check(), None);
    }
}
