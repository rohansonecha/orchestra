//! Which `orchestra` links on PATH `orchestra upgrade` points at the new
//! build. Only links of the install being upgraded: an upgrade in another
//! HOME (a test's) must leave the machine's own command alone.

use std::path::{Component, Path, PathBuf};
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

/// Whether `target` is inside `dir`, by name or through symlinks. A name
/// with `..` can lead out of `dir`, so that one must resolve.
fn inside(target: &Path, dir: &Path) -> bool {
    !target.components().any(|c| c == Component::ParentDir) && target.starts_with(dir)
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

/// Point each of `links` at the new build in `checkout` if it is a symlink
/// into the checkout or HOME. Returns what to tell the user.
pub fn relink(links: &[PathBuf], checkout: &Path, home: &Path) -> Vec<String> {
    // The real path: a link must outlive a HOME that only links to the checkout.
    let real = checkout.canonicalize().unwrap_or_else(|_| checkout.into());
    let binary = real.join("tui/target/release/orchestra");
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
        if ![checkout, home].iter().any(|dir| inside(&target, dir)) {
            said.push(format!(
                "Left {link_name} alone: it points to {}, not into this install. \
                 To use the new build: ln -sf {binary_name} {link_name}",
                old.display()
            ));
        } else if ln(&binary, link) {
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

    /// A temp dir and its real path (macOS has it behind a symlink).
    fn temp() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        (tmp, root)
    }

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
        let (_tmp, root) = temp();
        let real = file(root.join("real/orchestra/tui/target/release/orchestra"));
        let link = link(root.join("usr-local-bin"), &real);
        let home = root.join("test-home");
        let checkout = home.join("orchestra");
        file(checkout.join("tui/target/release/orchestra"));
        let links = [link.clone()];
        for real_exists in [true, false] {
            if !real_exists {
                fs::remove_file(&real).unwrap();
            }
            let said = relink(&links, &checkout, &home);
            assert_eq!(fs::read_link(&link).unwrap(), real);
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(said[0].starts_with("Left "), "{said:?}");
        }
    }

    #[test]
    fn a_link_into_this_install_is_repointed() {
        let (_tmp, root) = temp();
        let home = root.join("home");
        // Not under HOME, so that both are needed.
        let checkout = root.join("checkout");
        let binary = file(checkout.join("tui/target/release/orchestra"));
        file(checkout.join("old/orchestra"));
        let alias = root.join("alias");
        symlink(&checkout, &alias).unwrap();
        let links = [
            link(
                root.join("a"),
                &checkout.join("tui/target/release/orchestra-tui"),
            ),
            link(root.join("b"), &home.join(".orchestra/bin/orchestra")),
            link(root.join("c"), &alias.join("old/orchestra")),
        ];
        let said = relink(&links, &checkout, &home);
        for link in &links {
            assert_eq!(fs::read_link(link).unwrap(), binary, "{said:?}");
        }
    }

    #[test]
    fn the_real_checkout_behind_a_linked_one_gets_the_link() {
        let (_tmp, root) = temp();
        let real = root.join("real/orchestra");
        let binary = file(real.join("tui/target/release/orchestra"));
        // The last build before the rename, still there.
        let old = file(real.join("tui/target/release/orchestra-tui"));
        let home = root.join("test-home");
        fs::create_dir(&home).unwrap();
        let checkout = home.join("orchestra");
        symlink(&real, &checkout).unwrap();
        let links = [link(root.join("a"), &binary), link(root.join("b"), &old)];
        let said = relink(&links, &checkout, &home);
        fs::remove_dir_all(&home).unwrap();
        for link in &links {
            assert_eq!(link.canonicalize().unwrap(), binary, "{said:?}");
        }
    }

    #[test]
    fn a_target_that_leads_out_with_dots_is_left() {
        let (_tmp, root) = temp();
        let home = root.join("home");
        let checkout = home.join("orchestra");
        file(checkout.join("tui/target/release/orchestra"));
        file(root.join("other/orchestra"));
        let targets = [
            PathBuf::from("../../../other/orchestra"),
            home.join("../other/orchestra"),
        ];
        let links = [
            link(home.join(".local/bin"), &targets[0]),
            link(root.join("bin"), &targets[1]),
        ];
        let said = relink(&links, &checkout, &home);
        for (link, target) in links.iter().zip(&targets) {
            assert!(link.is_file(), "the target exists");
            assert_eq!(&fs::read_link(link).unwrap(), target, "{said:?}");
        }
    }

    #[test]
    fn nothing_changes_without_a_new_binary() {
        let (_tmp, root) = temp();
        let checkout = root.join("orchestra");
        let old = checkout.join("tui/target/release/orchestra-tui");
        let link = link(root.join("bin"), &old);
        let said = relink(std::slice::from_ref(&link), &checkout, &root);
        assert_eq!(fs::read_link(&link).unwrap(), old);
        assert!(said[0].contains("links left as they were"), "{said:?}");
    }

    #[test]
    fn only_symlinks_are_replaced() {
        let (_tmp, root) = temp();
        let checkout = root.join("orchestra");
        file(checkout.join("tui/target/release/orchestra"));
        let regular = file(root.join("bin/orchestra"));
        let missing = root.join("bin2/orchestra");
        fs::create_dir(root.join("bin2")).unwrap();
        let said = relink(&[regular.clone(), missing.clone()], &checkout, &root);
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
