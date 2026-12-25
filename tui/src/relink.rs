//! Which `orchestra` links on PATH `orchestra upgrade` points at the new
//! build. Only links of the install being upgraded: an upgrade in another
//! HOME (a test's) must leave the machine's own command alone.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where install.sh may have put the link. As there, ORCHESTRA_BIN_DIR
/// (`bin_dir`) replaces the default folders. A test never gets a system one.
pub fn links(bin_dir: Option<PathBuf>, home: &Path, test_mode: bool) -> Vec<PathBuf> {
    let dirs = match bin_dir {
        Some(dir) => vec![dir],
        None if test_mode => vec![home.join(".local/bin")],
        None => vec![
            "/usr/local/bin".into(),
            "/opt/homebrew/bin".into(),
            home.join(".local/bin"),
        ],
    };
    dirs.into_iter().map(|d| d.join("orchestra")).collect()
}

/// Whether `target` is inside `dir`, by name or through symlinks.
fn inside(target: &Path, dir: &Path) -> bool {
    target.starts_with(dir)
        || matches!((target.canonicalize(), dir.canonicalize()), (Ok(t), Ok(d)) if t.starts_with(&d))
}

/// `ln -sf <binary> <link>`, with sudo if it fails without. Whether one of
/// them succeeded.
fn ln(binary: &Path, link: &Path) -> bool {
    let run = |cmd: &mut Command| {
        cmd.arg("-sf")
            .args([binary, link])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    run(&mut Command::new("ln")) || run(Command::new("sudo").args(["-n", "ln"]))
}

/// Point each of `links` at `binary` if it is a symlink into one of `own`
/// (the checkout and HOME). Returns what to tell the user.
pub fn relink(links: &[PathBuf], binary: &Path, own: &[&Path]) -> Vec<String> {
    let binary_name = binary.display();
    if !binary.is_file() {
        return vec![format!(
            "No {binary_name} after the build: links left as they were."
        )];
    }
    let mut said = Vec::new();
    for link in links {
        let Ok(old) = std::fs::read_link(link) else {
            continue; // no link there, or a file that is not ours
        };
        if old == binary {
            continue;
        }
        // A relative target starts at the link's folder.
        let target = link.parent().unwrap_or(Path::new("/")).join(&old);
        let link_name = link.display();
        if !own.iter().any(|dir| inside(&target, dir)) {
            said.push(format!(
                "Left {link_name} alone: it points to {}, not into this install. \
                 To use the new build: ln -sf {binary_name} {link_name}",
                old.display()
            ));
        } else if ln(binary, link) {
            said.push(format!("Linked {link_name} to {binary_name}."));
        } else {
            said.push(format!(
                "Could not link {link_name}. Run: sudo ln -sf {binary_name} {link_name}"
            ));
        }
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// A file at `path`, with the folders above it.
    fn file(path: PathBuf) -> PathBuf {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "x").unwrap();
        path
    }

    /// A link `<dir>/orchestra` to `target`.
    fn link(dir: PathBuf, target: &Path) -> PathBuf {
        fs::create_dir_all(&dir).unwrap();
        let link = dir.join("orchestra");
        symlink(target, &link).unwrap();
        link
    }

    #[test]
    fn an_upgrade_in_another_home_leaves_the_real_link_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let real = file(
            tmp.path()
                .join("real/orchestra/tui/target/release/orchestra"),
        );
        let link = link(tmp.path().join("usr-local-bin"), &real);
        let home = tmp.path().join("test-home");
        let checkout = home.join("orchestra");
        let binary = file(checkout.join("tui/target/release/orchestra"));
        let links = [link.clone()];
        for real_exists in [true, false] {
            if !real_exists {
                fs::remove_file(&real).unwrap();
            }
            let said = relink(&links, &binary, &[&checkout, &home]);
            assert_eq!(fs::read_link(&link).unwrap(), real);
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(said[0].starts_with("Left "), "{said:?}");
        }
    }

    #[test]
    fn a_link_into_this_install_is_repointed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        // Not under HOME, so that each of `own` is needed.
        let checkout = tmp.path().join("checkout");
        let binary = file(checkout.join("tui/target/release/orchestra"));
        file(checkout.join("old/orchestra"));
        let alias = tmp.path().join("alias");
        symlink(&checkout, &alias).unwrap();
        let links = [
            link(
                tmp.path().join("a"),
                &checkout.join("tui/target/release/orchestra-tui"),
            ),
            link(tmp.path().join("b"), &home.join(".orchestra/bin/orchestra")),
            link(tmp.path().join("c"), &alias.join("old/orchestra")),
        ];
        let said = relink(&links, &binary, &[&checkout, &home]);
        for link in &links {
            assert_eq!(fs::read_link(link).unwrap(), binary, "{said:?}");
        }
    }

    #[test]
    fn nothing_changes_without_a_new_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("orchestra");
        let old = checkout.join("tui/target/release/orchestra-tui");
        let link = link(tmp.path().join("bin"), &old);
        let binary = checkout.join("tui/target/release/orchestra");
        let said = relink(std::slice::from_ref(&link), &binary, &[&checkout]);
        assert_eq!(fs::read_link(&link).unwrap(), old);
        assert!(said[0].contains("links left as they were"), "{said:?}");
    }

    #[test]
    fn only_symlinks_are_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = file(tmp.path().join("orchestra/tui/target/release/orchestra"));
        let regular = file(tmp.path().join("bin/orchestra"));
        let missing = tmp.path().join("bin2/orchestra");
        fs::create_dir(tmp.path().join("bin2")).unwrap();
        let said = relink(&[regular.clone(), missing.clone()], &binary, &[tmp.path()]);
        assert!(said.is_empty(), "{said:?}");
        assert!(!regular.is_symlink());
        assert_eq!(fs::read_to_string(&regular).unwrap(), "x");
        assert!(missing.symlink_metadata().is_err());
    }

    #[test]
    fn a_test_gets_no_system_folder() {
        let home = Path::new("/h");
        let own = PathBuf::from("/h/.local/bin/orchestra");
        assert_eq!(links(None, home, true), std::slice::from_ref(&own));
        assert_eq!(
            links(None, home, false),
            [
                PathBuf::from("/usr/local/bin/orchestra"),
                PathBuf::from("/opt/homebrew/bin/orchestra"),
                own
            ]
        );
        for test_mode in [false, true] {
            assert_eq!(
                links(Some("/d".into()), home, test_mode),
                [PathBuf::from("/d/orchestra")]
            );
        }
    }
}
