//! jujutsu (jj) backend — wraps `jj workspace {add,list,forget,root}` and
//! related bookmark / git commands. The unique-to-jj concerns we cover:
//!
//! - `prune` analog: jj has no built-in equivalent of `git worktree prune`.
//!   We implement it by listing workspaces and `jj workspace forget`-ing
//!   the ones whose root directory has been deleted on disk.
//! - "Stale" detection: jj's stale state is a per-workspace WC concern;
//!   not surfaced in MVP `list` output.
//! - Branch-vs-bookmark: a renri "branch" maps to a jj bookmark with the
//!   same name, created (or moved-to) at workspace creation time.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{AddBranch, Backend, Kind, Worktree};

pub struct JjBackend {
    root: PathBuf,
}

impl JjBackend {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    fn jj(&self) -> Command {
        let mut cmd = Command::new("jj");
        cmd.current_dir(&self.root);
        cmd
    }

    fn jj_error(&self, cmd: &str, stderr: &str) -> anyhow::Error {
        format_jj_error(cmd, &self.root, stderr)
    }

    /// Look up the on-disk root of a workspace.
    ///
    /// `Err`        — couldn't spawn `jj`, or the calling workspace itself is
    ///                stale (behind the op-log). Bubble up.
    /// `Ok(None)`   — `jj` ran but couldn't locate the workspace root. The
    ///                workspace is genuinely stale (its directory has been
    ///                removed out from under jj).
    /// `Ok(Some(p))` — current root path.
    fn workspace_root(&self, name: &str) -> Result<Option<PathBuf>> {
        let output = self
            .jj()
            .args(["workspace", "root", "--name", name])
            .output()
            .context("failed to spawn `jj`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_stale_working_copy(&stderr) {
                return Err(self.jj_error("jj workspace root", &stderr));
            }
            return Ok(None);
        }
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if s.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(s)))
        }
    }

    /// Resolve a revset and return the result's short change_id, or `None`
    /// if the revset is empty / jj fails.
    fn resolve_rev(&self, revset: &str) -> Option<String> {
        let output = self
            .jj()
            .args([
                "log",
                "-r",
                revset,
                "--no-graph",
                "-T",
                "self.change_id().short()",
                "--limit",
                "1",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    /// True if the commit at `<rev>` has no diff vs its parent (jj's
    /// per-workspace WC placeholder is the typical case).
    fn is_empty(&self, rev: &str) -> bool {
        let output = self
            .jj()
            .args([
                "log",
                "-r",
                rev,
                "--no-graph",
                "-T",
                "if(self.empty(), \"1\", \"0\")",
                "--limit",
                "1",
            ])
            .output();
        match output {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim() == "1",
            _ => false,
        }
    }

    /// Pick the base for a `NewBranch` add. Heuristic, applied only when the
    /// user didn't pin one with `--from`:
    ///
    /// 1. If cwd's `@` has actual content (non-empty), respect it — the
    ///    user is forking off in-progress work and wants those changes.
    /// 2. Otherwise (`@` is jj's per-workspace empty WC placeholder), use
    ///    `trunk()` — jj's configured trunk revset, typically
    ///    `main@origin` / `master@origin`. Pushing the new branch then
    ///    doesn't drag the empty placeholder along as an intermediate
    ///    parent in the git history.
    /// 3. Final fallback: leave it as `@`, same as before this fix.
    fn default_new_branch_base(&self, user_input: &str) -> String {
        if user_input != "@" {
            return user_input.to_string();
        }
        if !self.is_empty("@") {
            return "@".to_string();
        }
        self.resolve_rev("trunk()")
            .unwrap_or_else(|| "@".to_string())
    }

    /// Look up the @-commit's short change id, git commit id, bookmark list,
    /// description first line, and dirty / conflict flags in a single
    /// `jj log` call.
    fn workspace_status(&self, name: &str) -> Option<JjStatus> {
        // Sentinel \x1f (ASCII unit separator) keeps fields apart even if
        // descriptions contain tabs or commas. Order: id, commit, bookmarks,
        // dirty ("1" = non-empty @ = WC has changes), conflict, desc.
        //
        // `commit_id` (unabbreviated) rides along in the same template
        // rather than in a second `jj log` call: it costs nothing here, and
        // the landed probe needs a git object id (a change id is not one)
        // for every row. Full, not `.short()` — an abbreviated id is a
        // *prefix*, and GitHub's commit endpoint documents a full
        // `commit_sha`; resolving prefixes is a courtesy we shouldn't lean
        // on, and one that fails outright on a prefix collision.
        let template = "self.change_id().short() ++ \"\\x1f\" \
                        ++ self.commit_id() ++ \"\\x1f\" \
                        ++ self.bookmarks().map(|b| b.name()).join(\",\") ++ \"\\x1f\" \
                        ++ if(self.empty(), \"0\", \"1\") ++ \"\\x1f\" \
                        ++ if(self.conflict(), \"1\", \"0\") ++ \"\\x1f\" \
                        ++ self.description().first_line()";
        let output = self
            .jj()
            .args([
                "log",
                "-r",
                &format!("{name}@"),
                "--no-graph",
                "-T",
                template,
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&output.stdout);
        let mut parts = s.splitn(6, '\x1f');
        let id = parts.next()?.trim().to_string();
        let commit = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let bookmarks = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let dirty = parts.next().map(str::trim) == Some("1");
        let conflict = parts.next().map(str::trim) == Some("1");
        let desc = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if id.is_empty() {
            None
        } else {
            Some(JjStatus {
                id,
                commit,
                bookmarks,
                dirty,
                conflict,
                desc,
            })
        }
    }
}

struct JjStatus {
    id: String,
    commit: Option<String>,
    bookmarks: Option<String>,
    dirty: bool,
    conflict: bool,
    desc: Option<String>,
}

impl Backend for JjBackend {
    fn name(&self) -> &str {
        "jj"
    }

    fn list(&self) -> Result<Vec<Worktree>> {
        let output = self
            .jj()
            .args(["workspace", "list"])
            .output()
            .context("failed to spawn `jj`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(self.jj_error("jj workspace list", &stderr));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut wts = Vec::new();

        for line in stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // Format: `<name>: <change_id> <commit> ...`
            let Some((name, _)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim().to_string();

            // `workspace_root` returns `Ok(None)` when jj ran cleanly but
            // couldn't locate the workspace's directory (stale). Spawn errors
            // / IO errors propagate via `?` so we don't conflate them with
            // genuine staleness.
            let (path, is_stale) = match self.workspace_root(&name)? {
                Some(p) => (p, false),
                None => (PathBuf::new(), true),
            };

            let (head, commit, branch, desc, dirty, conflict) = if is_stale {
                (None, None, None, None, false, false)
            } else {
                match self.workspace_status(&name) {
                    Some(st) => (
                        Some(st.id),
                        st.commit,
                        st.bookmarks,
                        st.desc,
                        st.dirty,
                        st.conflict,
                    ),
                    None => (None, None, None, None, false, false),
                }
            };

            wts.push(Worktree {
                name: name.clone(),
                path,
                branch,
                head,
                commit,
                desc,
                dirty,
                conflict,
                is_main: name == "default",
                is_bare: false,
                is_stale,
                is_locked: false,
                vcs: Kind::Jj,
            });
        }

        Ok(wts)
    }

    fn add(&self, path: &Path, branch: AddBranch) -> Result<()> {
        // jj's `workspace add` defaults the base revision to the **default**
        // workspace's @, ignoring the cwd workspace. That surprises users
        // who run `renri add` from a secondary workspace expecting to fork
        // off their work-in-progress. We pass `-r` explicitly:
        //
        //   NewBranch + base=None      → fork off cwd workspace's @
        //   NewBranch + base=Some(ref) → fork off <ref>
        //   ExistingBranch(name)       → fork off <name> (the bookmark's tip)
        //
        // The git backend reaches the same outcome via
        // `git worktree add -b <new> <path> [<base>]`.
        let (workspace_name, base_rev_input) = match branch {
            AddBranch::NewBranch { name, base } => (name, base.unwrap_or("@")),
            AddBranch::ExistingBranch(name) => (name, name),
        };

        // For NewBranch with no explicit `--from`, prefer `trunk()` over
        // an empty `@` so the new workspace doesn't inherit jj's
        // per-workspace empty WC placeholder as its parent. See
        // `default_new_branch_base` for the heuristic.
        //
        // ExistingBranch is taken verbatim — `--name <bookmark>` means
        // "attach to this exact bookmark", even if its commit is empty.
        let resolved;
        let base_rev: &str = match branch {
            AddBranch::NewBranch { .. } => {
                resolved = self.default_new_branch_base(base_rev_input);
                resolved.as_str()
            }
            AddBranch::ExistingBranch(_) => base_rev_input,
        };

        let status = self
            .jj()
            .args(["workspace", "add", "-r", base_rev])
            .arg(path)
            .args(["--name", workspace_name])
            .status()
            .context("failed to spawn `jj`")?;
        if !status.success() {
            bail!("jj workspace add failed");
        }

        // Position the new workspace's working copy and attach the bookmark.
        // The first `jj workspace add` ran in `self.root` and resolved a
        // relative `path` against that. The follow-up has its own
        // `current_dir`, which `std::process::Command` treats as relative
        // to the parent process's CWD — different base. Absolutize against
        // `self.root` so the two invocations always agree.
        let abs_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let mut cmd = Command::new("jj");
        cmd.current_dir(&abs_path);
        match branch {
            AddBranch::NewBranch { name, .. } => {
                let status = cmd
                    .args(["bookmark", "create", name])
                    .status()
                    .context("failed to spawn `jj`")?;
                if !status.success() {
                    bail!("jj bookmark create failed");
                }
            }
            AddBranch::ExistingBranch(name) => {
                // Already created at `name`'s tip via `-r`; explicit `edit`
                // ensures the workspace's @ tracks the bookmark even if jj
                // updates the semantics in the future.
                let status = cmd
                    .args(["edit", name])
                    .status()
                    .context("failed to spawn `jj`")?;
                if !status.success() {
                    bail!("jj edit {name} failed");
                }
            }
        }

        Ok(())
    }

    fn remove(&self, path: &Path, _force: bool) -> Result<()> {
        let wts = self.list()?;
        let target = wts
            .iter()
            .find(|w| {
                w.path
                    .canonicalize()
                    .ok()
                    .zip(path.canonicalize().ok())
                    .is_some_and(|(a, b)| a == b)
                    || w.path == path
            })
            .ok_or_else(|| anyhow::anyhow!("no jj workspace at {}", path.display()))?;

        if target.is_main {
            bail!("cannot forget the default jj workspace");
        }

        let output = self
            .jj()
            .args(["workspace", "forget", &target.name])
            .output()
            .context("failed to spawn `jj`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(self.jj_error(&format!("jj workspace forget {}", target.name), &stderr));
        }

        if path.exists() {
            std::fs::remove_dir_all(path)
                .with_context(|| format!("removing {} after forget", path.display()))?;
        }
        Ok(())
    }

    fn origin_url(&self) -> Option<String> {
        let output = self.jj().args(["git", "remote", "list"]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("origin ") {
                return Some(rest.trim().to_string());
            }
            if let Some(rest) = line.strip_prefix("origin: ") {
                return Some(rest.trim().to_string());
            }
        }
        None
    }

    fn current_branch(&self) -> Option<String> {
        let output = self
            .jj()
            .args([
                "log",
                "-r",
                "@",
                "--no-graph",
                "-T",
                "self.bookmarks().map(|b| b.name()).join(\",\")",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    fn list_refs(&self) -> Result<Vec<String>> {
        let output = self
            .jj()
            .args(["bookmark", "list", "-T", "self.name() ++ \"\\n\""])
            .output()
            .context("failed to spawn `jj`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(self.jj_error("jj bookmark list", &stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.to_string())
            .collect())
    }

    fn branch_exists(&self, name: &str) -> bool {
        let Ok(output) = self.jj().args(["bookmark", "list", name]).output() else {
            return false;
        };
        output.status.success() && !output.stdout.is_empty()
    }

    fn prune(&self) -> Result<String> {
        let wts = self.list()?;
        let mut forgotten = Vec::new();
        for wt in wts {
            if wt.is_main {
                continue;
            }
            // Forget when either:
            //   - jj already considers it stale (workspace_root failed → on-disk
            //     dir is gone or jj's metadata can't resolve it), or
            //   - the path resolves but the directory was rm-rf'd manually.
            let needs_forget = wt.is_stale || !wt.path.as_os_str().is_empty() && !wt.path.exists();
            if !needs_forget {
                continue;
            }
            let status = self
                .jj()
                .args(["workspace", "forget", &wt.name])
                .status()
                .context("failed to spawn `jj`")?;
            if status.success() {
                forgotten.push(wt.name);
            }
        }
        if forgotten.is_empty() {
            Ok(String::new())
        } else {
            Ok(format!(
                "forgot stale workspace(s): {}",
                forgotten.join(", ")
            ))
        }
    }

    fn fetch(&self) -> Result<String> {
        let output = self
            .jj()
            .args(["git", "fetch"])
            .output()
            .context("failed to spawn `jj`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(self.jj_error("jj git fetch", &stderr));
        }
        // jj git fetch is mostly silent; show whichever of stderr/stdout had
        // content so the user gets feedback when bookmarks moved.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stderr.trim().is_empty() {
            Ok(stderr.into_owned())
        } else {
            Ok(stdout.into_owned())
        }
    }

    fn fetch_remote(&self, remote: &str) -> Result<String> {
        let output = self
            .jj()
            .args(["git", "fetch", "--remote", remote])
            .output()
            .context("failed to spawn `jj`")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(self.jj_error(&format!("jj git fetch --remote {remote}"), &stderr));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stderr.trim().is_empty() {
            Ok(stderr.into_owned())
        } else {
            Ok(stdout.into_owned())
        }
    }

    fn referenced_remote(&self, rev: &str) -> Option<String> {
        let output = self.jj().args(["git", "remote", "list"]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        // `jj git remote list` rows are `<name> <url>` — the remote name is the
        // first whitespace-delimited token.
        let remotes: Vec<&str> = stdout
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        referenced_remote(rev, &remotes).map(str::to_owned)
    }
}

/// If `rev` references a remote bookmark for one of `remotes`, return that
/// remote. jj's form is `<bookmark>@<remote>` (e.g. `main@origin`). The remote
/// must sit at the end of the rev or right before a `..` range operator, so
/// `@` / `@-` (the working-copy rev) don't match, and a remote named `a`
/// doesn't match `main@abc`. Revsets embedding a remote bookmark
/// (`main@origin..@`) still resolve.
fn referenced_remote<'a>(rev: &str, remotes: &[&'a str]) -> Option<&'a str> {
    remotes.iter().copied().find(|r| {
        let suffix = format!("@{r}");
        rev.ends_with(&suffix) || rev.contains(&format!("{suffix}.."))
    })
}

/// Detect jj's op-log "stale working copy" error on stderr.
///
/// Distinct from a deleted target workspace (handled by `prune` via
/// `is_stale || !path.exists()`): this happens when the *calling*
/// workspace's snapshot is behind the operation log (e.g. after a
/// `git fetch` following a remote merge).
fn is_stale_working_copy(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("working copy is stale") || lower.contains("workspace update-stale")
}

/// Format a failing `jj` command's stderr into an `anyhow::Error`.
///
/// When `stderr` indicates a stale working copy, wrap it with a
/// renri-flavored recovery hint pointing at the exact workspace root
/// while keeping jj's original message (including the operation id).
fn format_jj_error(cmd: &str, root: &Path, stderr: &str) -> anyhow::Error {
    let trimmed = stderr.trim();
    if is_stale_working_copy(trimmed) {
        anyhow::anyhow!(
            "{cmd}: the jj working copy is behind the operation log. \
             Run `jj workspace update-stale` in {} and retry.\n\
             (jj: {trimmed})",
            crate::path_display::display_path(root),
        )
    } else {
        anyhow::anyhow!("{cmd}: {trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{format_jj_error, is_stale_working_copy, referenced_remote};

    #[test]
    fn referenced_remote_matches_remote_bookmark_forms() {
        let remotes = ["origin", "upstream"];
        assert_eq!(referenced_remote("main@origin", &remotes), Some("origin"));
        assert_eq!(
            referenced_remote("main@upstream", &remotes),
            Some("upstream")
        );
        // Revsets embedding a remote bookmark still resolve against it.
        assert_eq!(
            referenced_remote("main@origin..@", &remotes),
            Some("origin")
        );
    }

    #[test]
    fn referenced_remote_ignores_working_copy_and_local_revs() {
        let remotes = ["origin"];
        // The working-copy rev and its ancestors are not remote refs.
        assert_eq!(referenced_remote("@", &remotes), None);
        assert_eq!(referenced_remote("@-", &remotes), None);
        // A local bookmark name is not a remote ref.
        assert_eq!(referenced_remote("main", &remotes), None);
        assert_eq!(referenced_remote("trunk()", &remotes), None);
        // No configured remotes → nothing references a remote.
        assert_eq!(referenced_remote("main@origin", &[]), None);
    }

    #[test]
    fn referenced_remote_no_false_positive_for_short_remote_name() {
        // A remote named `a` must not match `main@abc` just because `@abc`
        // contains `@a`.
        let remotes = ["a"];
        assert_eq!(referenced_remote("main@abc", &remotes), None);
        // …but a genuine `<bookmark>@a` ref still resolves.
        assert_eq!(referenced_remote("main@a", &remotes), Some("a"));
    }

    #[test]
    fn is_stale_working_copy_detects_canonical_jj_error() {
        let canonical = "Error: The working copy is stale (not updated since operation aa93561903e7).\n\
                         Hint: Run `jj workspace update-stale` to update it.\n";
        assert!(is_stale_working_copy(canonical));
        assert!(is_stale_working_copy("The working copy is stale"));
        assert!(is_stale_working_copy(
            "Hint: Run `jj workspace update-stale` to update it."
        ));
        assert!(is_stale_working_copy("ERROR: WORKING COPY IS STALE"));
    }

    #[test]
    fn is_stale_working_copy_ignores_other_jj_errors() {
        assert!(!is_stale_working_copy(""));
        assert!(!is_stale_working_copy("Error: No such workspace: foo"));
        assert!(!is_stale_working_copy(
            "Error: Revision `foo` doesn't exist"
        ));
        assert!(!is_stale_working_copy("Error: Permission denied"));
    }

    #[test]
    fn format_jj_error_emits_actionable_hint_with_root_for_stale_wc() {
        let root = Path::new("/home/me/repo");
        let stderr = "Error: The working copy is stale (not updated since operation aa93561903e7).\n\
                      Hint: Run `jj workspace update-stale` to update it.\n";
        let err = format_jj_error("jj workspace list", root, stderr);
        let msg = err.to_string();

        assert!(msg.contains("jj workspace list"), "got: {msg}");
        assert!(msg.contains("jj workspace update-stale"), "got: {msg}");
        assert!(
            msg.contains(&crate::path_display::display_path(root)),
            "got: {msg}"
        );
        assert!(msg.contains("aa93561903e7"), "got: {msg}");
    }

    #[test]
    fn format_jj_error_passes_through_unrelated_errors_unchanged() {
        let root = Path::new("/home/me/repo");
        let err = format_jj_error(
            "jj workspace list",
            root,
            "  Error: No such workspace: foo\n",
        );
        let msg = err.to_string();

        assert_eq!(msg, "jj workspace list: Error: No such workspace: foo");
        assert!(!msg.contains("workspace update-stale"));
    }
}
