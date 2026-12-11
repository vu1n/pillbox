//! The sandbox-entry scrub: delete, in place, every path that
//! `pillbox_credentials` names a secret from a tree about to enter a sandbox or
//! a grading tree (the libkrun workspace clone, grading copies, the protected-path
//! base). The rules are that crate's one table; this module only walks a tree.
//!
//! - **A denylist, not `.gitignore`.** `.gitignore` answers what not to back up,
//!   not what an agent needs; conflating them either leaks secrets or breaks the
//!   agent.
//! - **`.git` and derived directories stay**: agents run `log`/`blame`/`diff`,
//!   and `node_modules`/`target` may be needed.
//! - Symlinks are never followed; a link named like a secret is dropped like the
//!   file it names.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use pillbox_credentials::{is_secret_dir, is_secret_file};

/// What a walk of a tree found: the paths kept, and the secret paths (a secret
/// directory is listed once and not entered). Both relative to the root, sorted.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub(crate) kept: Vec<PathBuf>,
    pub(crate) secrets: Vec<PathBuf>,
}

/// Delete every secret path from `dir`, in place. A path that cannot be removed
/// fails the scrub: a tree that still holds a secret must not enter a sandbox.
pub(crate) fn scrub_secrets(dir: &Path) -> Result<()> {
    for rel in plan(dir)?.secrets {
        let path = dir.join(&rel);
        let is_dir = path
            .symlink_metadata()
            .with_context(|| format!("stat {}", path.display()))?
            .is_dir();
        if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .with_context(|| {
            format!(
                "remove secret {} before it enters a sandbox",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// Walk `root` without following symlinks, applying the secret rules.
pub(crate) fn plan(root: &Path) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .with_context(|| format!("read {} for the secret scrub", dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("read an entry of {}", dir.display()))?;
            let path = entry.path();
            // A lossy name still carries the prefix and suffix the rules match on.
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let file_type = entry
                .file_type()
                .with_context(|| format!("file type of {}", path.display()))?;
            if file_type.is_dir() {
                if is_secret_dir(&name) {
                    plan.secrets.push(rel);
                } else {
                    stack.push(path);
                    plan.kept.push(rel);
                }
            } else if is_secret_file(&name) {
                plan.secrets.push(rel);
            } else {
                plan.kept.push(rel);
            }
        }
    }
    plan.kept.sort();
    plan.secrets.sort();
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_secrets_deletes_denylisted_paths_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("main.rs"), b"fn main() {}").unwrap();
        std::fs::write(root.join(".env"), b"SECRET=1").unwrap();
        std::fs::write(root.join(".env.example"), b"SECRET=").unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join(".ssh/id_ed25519"), b"key").unwrap();

        scrub_secrets(root).unwrap();

        assert!(root.join("main.rs").exists());
        assert!(root.join(".env.example").exists());
        assert!(!root.join(".env").exists());
        assert!(!root.join(".ssh").exists());
    }

    #[test]
    fn plan_keeps_git_and_node_modules_and_drops_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Source + the things we must KEEP.
        std::fs::write(root.join("main.rs"), b"fn main() {}").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), b"[core]").unwrap();
        std::fs::create_dir_all(root.join("node_modules/left-pad")).unwrap();
        std::fs::write(root.join("node_modules/left-pad/index.js"), b"//").unwrap();
        // Secrets we must DROP.
        std::fs::write(root.join(".env"), b"SECRET=1").unwrap();
        std::fs::write(root.join(".env.example"), b"SECRET=").unwrap();
        std::fs::write(root.join("tls.key"), b"-----BEGIN").unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join(".ssh/id_ed25519"), b"key").unwrap();

        let plan = plan(root).unwrap();
        let inc: Vec<String> = plan
            .kept
            .iter()
            .map(|p| p.to_string_lossy().into())
            .collect();
        let exc: Vec<String> = plan
            .secrets
            .iter()
            .map(|p| p.to_string_lossy().into())
            .collect();

        assert!(inc.contains(&"main.rs".to_string()));
        assert!(inc.contains(&".git/config".to_string()), "keep .git");
        assert!(
            inc.contains(&"node_modules/left-pad/index.js".to_string()),
            "keep derived dirs"
        );
        assert!(inc.contains(&".env.example".to_string()), "keep templates");

        assert!(exc.contains(&".env".to_string()));
        assert!(exc.contains(&"tls.key".to_string()));
        assert!(exc.contains(&".ssh".to_string()), "prune secret dir");
        // The pruned .ssh subtree must not leak as an included file.
        assert!(!inc.iter().any(|f| f.starts_with(".ssh")));
    }

    #[test]
    fn a_symlink_named_like_a_secret_is_dropped_and_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("real"), b"x").unwrap();
        std::os::unix::fs::symlink("real", root.join("id_rsa")).unwrap();
        std::os::unix::fs::symlink("real", root.join("ok-link")).unwrap();

        scrub_secrets(root).unwrap();

        assert!(root.join("real").exists());
        assert!(root.join("ok-link").symlink_metadata().is_ok());
        assert!(root.join("id_rsa").symlink_metadata().is_err());
    }
}
