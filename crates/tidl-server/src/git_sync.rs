use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("git operation failed: {0}")]
    Git(#[from] git2::Error),
    #[error("no credentials available for git source")]
    NoCredentials,
    #[error("PAT file not found or unreadable: {0}")]
    PatFileRead(String),
    #[error("decryption failed")]
    Decrypt(String),
    #[error("push failed: {0}")]
    PushFailed(String),
    #[error("could not detect default branch: {0}")]
    DetectFailed(String),
    #[error("local clone has uncommitted changes; refusing to overwrite them")]
    DirtyWorktree,
    #[error("filesystem error: {0}")]
    Io(String),
}

/// Info needed for git operations on a single source.
pub struct GitSourceConfig {
    /// HTTPS remote URL — passed separately to clone/pull/push fns; stored for introspection
    #[allow(dead_code)]
    pub url: String,
    /// Branch to track (e.g. "main") — passed separately to clone/pull/push fns; stored for introspection
    #[allow(dead_code)]
    pub branch: String,
    /// Path to a plaintext PAT file (flake-configured sources)
    pub pat_file: Option<String>,
    /// base64(nonce || ciphertext) for ad-hoc sources
    pub pat_encrypted: Option<String>,
    /// 32-byte AES-256-GCM key for decrypting pat_encrypted (from AppState)
    pub enc_key: Option<Vec<u8>>,
}

impl GitSourceConfig {
    pub fn resolve_pat(&self) -> Result<String, GitError> {
        if let Some(ref path) = self.pat_file {
            let pat = std::fs::read_to_string(path)
                .map_err(|e| GitError::PatFileRead(format!("{path}: {e}")))?;
            return Ok(pat.trim().to_string());
        }
        if let Some(ref encrypted) = self.pat_encrypted {
            if let Some(ref key) = self.enc_key {
                return crate::crypto::decrypt_pat(encrypted, key)
                    .map_err(|e| GitError::Decrypt(e.to_string()));
            }
        }
        Err(GitError::NoCredentials)
    }
}

/// Clone `url` into `local_path` and check out `branch`. `local_path` must not already exist.
pub fn clone_repo(url: &str, local_path: &Path, branch: &str, pat: &str) -> Result<(), GitError> {
    let pat_owned = pat.to_owned();
    let mut callbacks = git2::RemoteCallbacks::new();
    callbacks.credentials(move |_url, _username_from_url, _allowed_types| {
        git2::Cred::userpass_plaintext("oauth2", &pat_owned)
    });

    let mut fo = git2::FetchOptions::new();
    fo.remote_callbacks(callbacks);
    let mut builder = git2::build::RepoBuilder::new();
    builder.fetch_options(fo);
    let repo = builder.clone(url, local_path)?;
    checkout_configured_branch(&repo, branch)?;
    Ok(())
}

/// Ensure local HEAD tracks the source's configured branch, not whatever the
/// remote happened to check out by default.
///
/// `RepoBuilder::clone` always checks out the remote's default branch (its
/// HEAD symref). That frequently isn't the branch a source is configured
/// for — e.g. a Forgejo repo's default branch is "master" while the source
/// is set to sync "main", a real branch that just isn't the remote's HEAD.
/// Left alone, every later `commit_and_push` would push
/// `refs/heads/{branch}` against a local repo that has no such ref,
/// failing with "src refspec ... does not match any existing object" even
/// though the remote repo is not empty.
fn checkout_configured_branch(repo: &git2::Repository, branch: &str) -> Result<(), GitError> {
    let local_ref = format!("refs/heads/{branch}");

    let already_correct = repo
        .head()
        .ok()
        .and_then(|h| h.name().map(String::from))
        .as_deref()
        == Some(local_ref.as_str());
    if already_correct {
        return Ok(());
    }

    let remote_ref = format!("refs/remotes/origin/{branch}");
    if let Ok(r) = repo.find_reference(&remote_ref) {
        // The configured branch exists on the remote under a different name
        // than HEAD's default — create a local branch tracking it and
        // switch over.
        let commit = r.peel_to_commit()?;
        repo.branch(branch, &commit, false)?;
        repo.set_head(&local_ref)?;
        repo.checkout_head(Some(git2::build::CheckoutBuilder::default().force()))?;
        return Ok(());
    }

    if repo.is_empty()? {
        // Genuinely fresh remote with no branches at all yet — point HEAD at
        // the configured branch as unborn so the first local commit creates
        // it there.
        repo.set_head(&local_ref)?;
        return Ok(());
    }

    Err(GitError::PushFailed(format!(
        "remote has no branch '{branch}' and is not empty — check the source's branch setting"
    )))
}

/// Connect to `url` and return the name of the remote's default branch
/// (its `HEAD` symref), without cloning anything.
///
/// Used to pre-fill a git source's branch field with the value that will
/// actually be checked out, instead of guessing "main" — Forgejo instances
/// commonly still default new repos to "master".
pub fn detect_default_branch(url: &str, pat: &str) -> Result<String, GitError> {
    let pat_owned = pat.to_owned();
    let mut callbacks = git2::RemoteCallbacks::new();
    callbacks.credentials(move |_url, _username_from_url, _allowed_types| {
        git2::Cred::userpass_plaintext("oauth2", &pat_owned)
    });

    let mut remote = git2::Remote::create_detached(url)?;
    let connection = remote
        .connect_auth(git2::Direction::Fetch, Some(callbacks), None)
        .map_err(|e| GitError::DetectFailed(e.message().to_string()))?;
    let head = connection
        .default_branch()
        .map_err(|e| GitError::DetectFailed(e.message().to_string()))?;
    let head_str = head.as_str().ok_or_else(|| {
        GitError::DetectFailed("default branch name is not valid UTF-8".to_string())
    })?;

    Ok(head_str
        .strip_prefix("refs/heads/")
        .unwrap_or(head_str)
        .to_string())
}

/// Fast-forward pull: fetch origin + advance HEAD to it.
///
/// When the local clone has commits the remote never accepted — the residue
/// of a rejected push — replay them on top of the remote tip instead of
/// giving up. Otherwise the clone stays stuck forever: every pull refuses to
/// fast-forward, and every later push is rejected in turn.
pub fn pull_repo(local_path: &Path, branch: &str, pat: &str) -> Result<(), GitError> {
    let repo = git2::Repository::open(local_path)?;

    let Some(remote_tip) = fetch_remote_tip(&repo, branch, pat)? else {
        return Ok(());
    };
    let fetch_commit = repo.find_annotated_commit(remote_tip)?;

    let (analysis, _) = repo.merge_analysis(&[&fetch_commit])?;
    if analysis.is_up_to_date() {
        return Ok(());
    }
    if analysis.is_unborn() {
        // Cloned while the remote was still empty; its first commit has
        // since arrived. There is no local history to reconcile.
        return fast_forward_to(&repo, branch, remote_tip);
    }
    if worktree_is_dirty(&repo)? {
        return Err(GitError::DirtyWorktree);
    }
    if analysis.is_fast_forward() {
        return fast_forward_to(&repo, branch, remote_tip);
    }

    // Diverged: local commits exist that the remote doesn't have. Rebase them
    // onto the remote so the clone heals itself.
    rebase_onto(&repo, remote_tip)
}

/// Credentials callback shared by every network operation.
fn auth_callbacks(pat: &str) -> git2::RemoteCallbacks<'static> {
    let pat_owned = pat.to_owned();
    let mut callbacks = git2::RemoteCallbacks::new();
    callbacks.credentials(move |_url, _username_from_url, _allowed_types| {
        git2::Cred::userpass_plaintext("oauth2", &pat_owned)
    });
    callbacks
}

/// Fetch `branch` from origin and return its tip, or `None` when the remote
/// doesn't have that branch yet (a freshly created, still-empty repo).
fn fetch_remote_tip(
    repo: &git2::Repository,
    branch: &str,
    pat: &str,
) -> Result<Option<git2::Oid>, GitError> {
    let tracking_ref = format!("refs/remotes/origin/{branch}");
    let refspec = format!("+refs/heads/{branch}:{tracking_ref}");

    let mut remote = repo.find_remote("origin")?;
    let mut fo = git2::FetchOptions::new();
    fo.remote_callbacks(auth_callbacks(pat));
    match remote.fetch(&[refspec.as_str()], Some(&mut fo), None) {
        Ok(()) => {}
        // The remote has no such branch yet — the push below creates it.
        Err(e) if e.code() == git2::ErrorCode::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }

    match repo.find_reference(&tracking_ref) {
        Ok(r) => Ok(Some(r.peel_to_commit()?.id())),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Move `branch` (and HEAD) to `target`, leaving the working tree in step.
///
/// Uses a safe checkout so a dirty clone is reported, never silently
/// overwritten. Creating the ref when it doesn't exist yet also covers an
/// unborn local branch (an empty remote that has since received its first
/// commit).
fn fast_forward_to(
    repo: &git2::Repository,
    branch: &str,
    target: git2::Oid,
) -> Result<(), GitError> {
    let commit = repo.find_commit(target)?;
    let mut checkout = git2::build::CheckoutBuilder::new();
    checkout.safe();
    repo.checkout_tree(commit.as_object(), Some(&mut checkout))
        .map_err(|e| {
            if e.code() == git2::ErrorCode::Conflict {
                GitError::DirtyWorktree
            } else {
                GitError::Git(e)
            }
        })?;

    let refname = format!("refs/heads/{branch}");
    repo.reference(&refname, target, true, "Fast-forward")?;
    repo.set_head(&refname)?;
    Ok(())
}

/// Replay the local commits the remote doesn't have onto `upstream`.
///
/// Conflicts are resolved in favour of the replayed (local) commit: every
/// local commit in a tidl-managed clone was written by tidl itself, so its
/// content is the app's most recent version of that path. The remote's
/// version is never lost — it stays reachable in history as an ancestor of
/// the rebased commit.
fn rebase_onto(repo: &git2::Repository, upstream: git2::Oid) -> Result<(), GitError> {
    let sig = repo
        .signature()
        .or_else(|_| git2::Signature::now("tidl", "tidl@localhost"))?;
    let upstream_commit = repo.find_annotated_commit(upstream)?;
    let mut opts = git2::RebaseOptions::new();
    let mut rebase = repo.rebase(None, Some(&upstream_commit), None, Some(&mut opts))?;

    let result = apply_rebase(repo, &mut rebase, &sig);
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            // Leave the clone exactly as it was before the attempt; a
            // half-finished rebase would be even harder to recover from.
            let _ = rebase.abort();
            Err(e)
        }
    }
}

fn apply_rebase(
    repo: &git2::Repository,
    rebase: &mut git2::Rebase<'_>,
    sig: &git2::Signature<'_>,
) -> Result<(), GitError> {
    while rebase.next().transpose()?.is_some() {
        let conflicts = index_conflict_paths(repo)?;
        if !conflicts.is_empty() {
            tracing::warn!(
                paths = ?conflicts,
                "git rebase conflict; keeping tidl's committed version of these paths"
            );
            resolve_conflicts_in_favour_of_replayed_commit(repo, &conflicts)?;
        }
        rebase.commit(None, sig, None)?;
    }
    rebase.finish(None)?;
    Ok(())
}

fn index_conflict_paths(repo: &git2::Repository) -> Result<Vec<String>, GitError> {
    let index = repo.index()?;
    if !index.has_conflicts() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for conflict in index.conflicts()? {
        let conflict = conflict?;
        if let Some(entry) = conflict.their.or(conflict.our).or(conflict.ancestor) {
            paths.push(String::from_utf8_lossy(&entry.path).into_owned());
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Resolve every conflicted path to the version from the commit being
/// replayed (stage 3 during a rebase — the local commit; stage 2 is the
/// upstream side).
///
/// The resolved content is written to the working tree and staged with
/// `add_path`, which is also what clears the conflict entries for that path
/// (libgit2 moves them to the resolve-undo extension). Deleting the file
/// removes the conflict outright.
fn resolve_conflicts_in_favour_of_replayed_commit(
    repo: &git2::Repository,
    paths: &[String],
) -> Result<(), GitError> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| GitError::Io("repository has no working tree".into()))?
        .to_path_buf();
    let mut index = repo.index()?;

    for path in paths {
        let rel = Path::new(path);
        let dest = workdir.join(rel);
        match index.get_path(rel, 3) {
            Some(entry) => {
                let blob = repo.find_blob(entry.id)?;
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| GitError::Io(format!("{}: {e}", parent.display())))?;
                }
                std::fs::write(&dest, blob.content())
                    .map_err(|e| GitError::Io(format!("{}: {e}", dest.display())))?;
                index.add_path(rel)?;
            }
            None => {
                let _ = std::fs::remove_file(&dest);
                let _ = index.remove_path(rel);
                let _ = index.conflict_remove(rel);
            }
        }
    }
    index.write()?;
    Ok(())
}

/// Make the local branch contain the remote tip before pushing.
///
/// A push rejected by the remote leaves a local commit behind that no later
/// push can ever land: the remote has moved on, so the push is still not a
/// fast-forward. Fetch first, and rebase the stranded commits onto the remote
/// tip instead of failing the same way forever.
fn integrate_before_push(repo: &git2::Repository, branch: &str, pat: &str) -> Result<(), GitError> {
    let Some(remote_tip) = fetch_remote_tip(repo, branch, pat)? else {
        return Ok(());
    };
    let head = repo.head()?.peel_to_commit()?.id();

    if head == remote_tip || repo.graph_descendant_of(head, remote_tip)? {
        // The remote tip is already reachable from HEAD — the push is a
        // fast-forward.
        return Ok(());
    }
    if repo.graph_descendant_of(remote_tip, head)? {
        // Everything local is already on the remote (e.g. a push accepted
        // after the connection dropped); just catch up.
        return fast_forward_to(repo, branch, remote_tip);
    }
    rebase_onto(repo, remote_tip)
}

/// Repo-relative paths with staged, unstaged, or untracked changes.
///
/// Used by the explicit "Commit & push server copy" action. Ignored files are
/// excluded, as are common editor scratch files so an open VSCodium session
/// cannot accidentally commit its swap files.
pub fn dirty_paths(local_path: &Path) -> Result<Vec<String>, GitError> {
    let repo = git2::Repository::open(local_path)?;
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    let statuses = repo.statuses(Some(&mut opts))?;
    let mut out = Vec::new();
    for entry in statuses.iter() {
        if entry.status().is_empty() {
            continue;
        }
        let Some(path) = entry.path() else {
            continue;
        };
        if is_editor_scratch_path(path) {
            continue;
        }
        out.push(path.to_string());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn is_editor_scratch_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == ".DS_Store"
        || name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swo")
        || name.ends_with(".tmp")
}

/// Whether the clone has staged or unstaged changes to tracked files.
/// Untracked and ignored files are deliberately ignored: they don't block a
/// fast-forward checkout and shouldn't turn every scheduled sync into an error.
fn worktree_is_dirty(repo: &git2::Repository) -> Result<bool, GitError> {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(false)
        .include_ignored(false)
        .include_unmodified(false);
    let statuses = repo.statuses(Some(&mut opts))?;
    Ok(statuses.iter().any(|entry| !entry.status().is_empty()))
}

/// Stage `rel_path`, commit, and push to origin/<branch>.
#[allow(dead_code)] // single-path convenience wrapper; the pusher closure uses the multi-path form
pub fn commit_and_push(
    local_path: &Path,
    rel_path: &str,
    branch: &str,
    pat: &str,
) -> Result<(), GitError> {
    commit_and_push_paths(local_path, &[rel_path.to_string()], branch, pat)
}

/// Stage every path in `rel_paths`, commit, and push to origin/<branch>.
///
/// A path that exists on disk is added/updated; one that no longer does is
/// staged for deletion — used when consolidating a note into a markdown file
/// with image sidecars (several writes, one commit) or deleting a file after
/// pulling it into a note.
pub fn commit_and_push_paths(
    local_path: &Path,
    rel_paths: &[String],
    branch: &str,
    pat: &str,
) -> Result<(), GitError> {
    let repo = git2::Repository::open(local_path)?;

    // Cloning an empty remote repo always leaves local HEAD as an unborn
    // branch on refs/heads/master — git has no ref to negotiate the default
    // branch name against, so it ignores init.defaultBranch and falls back to
    // its hardcoded default. Realign HEAD to the configured branch before the
    // first commit, otherwise the commit lands on `master` and the push below
    // (which always targets refs/heads/{branch}) fails with "src refspec
    // ... does not match any existing object".
    if repo.is_empty()? {
        repo.set_head(&format!("refs/heads/{branch}"))?;
    }

    // Stage each path — add/update when present, remove when deleted.
    let mut index = repo.index()?;
    for rel_path in rel_paths {
        let p = Path::new(rel_path);
        if local_path.join(p).exists() {
            index.add_path(p)?;
        } else {
            // Ignore a path that was never tracked (nothing to remove).
            let _ = index.remove_path(p);
        }
    }
    index.write()?;
    let tree_oid = index.write_tree()?;
    let tree = repo.find_tree(tree_oid)?;

    // Build commit.
    let sig = repo
        .signature()
        .or_else(|_| git2::Signature::now("tidl", "tidl@localhost"))?;
    let parent_commit = if repo.is_empty()? {
        None
    } else {
        repo.head().ok().and_then(|h| h.peel_to_commit().ok())
    };
    let parents: Vec<&git2::Commit> = parent_commit.iter().collect();
    let message = match rel_paths {
        [single] => {
            if local_path.join(single).exists() {
                format!("tidl: edit {single}")
            } else {
                format!("tidl: delete {single}")
            }
        }
        many => format!("tidl: edit {} files", many.len()),
    };
    repo.commit(Some("HEAD"), &sig, &sig, &message, &tree, &parents)?;

    // Push. Fetch and integrate first so a clone whose earlier push was
    // rejected can recover instead of failing identically forever; retry when
    // the remote moves in the window between the fetch and the push.
    const PUSH_ATTEMPTS: usize = 3;
    let mut last_error = String::from("push failed");
    for attempt in 0..PUSH_ATTEMPTS {
        integrate_before_push(&repo, branch, pat)?;
        match push_branch(&repo, branch, pat) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = is_non_fast_forward(&e) && attempt + 1 < PUSH_ATTEMPTS;
                last_error = e.message().to_string();
                if !retryable {
                    break;
                }
            }
        }
    }

    Err(GitError::PushFailed(last_error))
}

fn push_branch(repo: &git2::Repository, branch: &str, pat: &str) -> Result<(), git2::Error> {
    let mut remote = repo.find_remote("origin")?;
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let mut po = git2::PushOptions::new();
    let mut callbacks = auth_callbacks(pat);
    callbacks.push_update_reference(|refname, status| {
        if let Some(msg) = status {
            return Err(git2::Error::from_str(&format!(
                "push rejected for {refname}: {msg}"
            )));
        }
        Ok(())
    });
    po.remote_callbacks(callbacks);
    remote.push(&[refspec.as_str()], Some(&mut po))
}

fn is_non_fast_forward(err: &git2::Error) -> bool {
    if err.code() == git2::ErrorCode::NotFastForward {
        return true;
    }
    let message = err.message().to_ascii_lowercase();
    message.contains("non-fastforwardable")
        || message.contains("non-fast-forward")
        || message.contains("not fast-forward")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(label: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "tidl_git_sync_test_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        TempDir(path)
    }

    /// Regression test for: cloning an empty repo (as when tidl points at a
    /// freshly created, unpushed Forgejo repo) always lands local HEAD on
    /// refs/heads/master, so a naive `push refs/heads/main:refs/heads/main`
    /// fails with "src refspec 'refs/heads/main' does not match any existing
    /// object". commit_and_push must realign HEAD to the configured branch
    /// before the first commit.
    #[test]
    fn commit_and_push_realigns_branch_on_empty_repo() {
        let remote_dir = temp_dir("remote");
        let clone_dir = temp_dir("clone");

        git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone empty repo");

        std::fs::write(clone_dir.0.join("notes.md"), b"# hello\n").expect("write file");

        commit_and_push(&clone_dir.0, "notes.md", "main", "unused")
            .expect("commit_and_push should succeed against the configured branch");

        let remote_repo = git2::Repository::open_bare(&remote_dir.0).expect("open remote");
        let main_ref = remote_repo
            .find_reference("refs/heads/main")
            .expect("refs/heads/main must exist on the remote after push");
        let commit = main_ref
            .peel_to_commit()
            .expect("main must point at a commit");
        assert_eq!(commit.message(), Some("tidl: edit notes.md"));

        assert!(
            remote_repo.find_reference("refs/heads/master").is_err(),
            "push must not have landed on refs/heads/master"
        );
    }

    fn seed_commit(
        repo: &git2::Repository,
        branch_ref: &str,
        filename: &str,
        content: &[u8],
        message: &str,
    ) {
        let sig = git2::Signature::now("seed", "seed@test").unwrap();
        let blob = repo.blob(content).unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        tb.insert(filename, blob, 0o100644).unwrap();
        let tree_id = tb.write().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some(branch_ref), &sig, &sig, message, &tree, &[])
            .unwrap();
    }

    /// Regression test for the non-empty-repo case: the remote already has
    /// content, but its default (HEAD) branch differs from the branch the
    /// source is configured for — the exact shape of a real Forgejo repo
    /// whose default branch is "master"/"trunk" while the source syncs
    /// "main". `clone_repo` must follow the configured branch, not whatever
    /// the remote checks out by default.
    #[test]
    fn clone_and_push_use_configured_branch_when_it_differs_from_remote_default() {
        let remote_dir = temp_dir("remote_nondefault");
        let clone_dir = temp_dir("clone_nondefault");

        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/trunk",
            "trunk.md",
            b"trunk content\n",
            "seed trunk",
        );
        remote_repo.set_head("refs/heads/trunk").unwrap();
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "main.md",
            b"main content\n",
            "seed main",
        );

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused")
            .expect("clone should follow the configured branch");

        assert!(
            clone_dir.0.join("main.md").exists(),
            "clone should check out the configured branch's content, not the remote default's"
        );
        assert!(!clone_dir.0.join("trunk.md").exists());

        std::fs::write(clone_dir.0.join("notes.md"), b"# hello\n").expect("write file");
        commit_and_push(&clone_dir.0, "notes.md", "main", "unused")
            .expect("push to the configured branch should succeed");

        let main_ref = remote_repo.find_reference("refs/heads/main").unwrap();
        assert_eq!(
            main_ref.peel_to_commit().unwrap().message(),
            Some("tidl: edit notes.md")
        );

        // trunk (the remote's actual default branch) must be untouched.
        let trunk_ref = remote_repo.find_reference("refs/heads/trunk").unwrap();
        assert_eq!(
            trunk_ref.peel_to_commit().unwrap().message(),
            Some("seed trunk")
        );
    }

    fn commit_local(repo_path: &Path, filename: &str, content: &[u8], message: &str) {
        let repo = git2::Repository::open(repo_path).unwrap();
        std::fs::write(repo_path.join(filename), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(filename)).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("local", "local@test").unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])
            .unwrap();
    }

    fn push_change(remote_url: &str, content: &[u8]) {
        let dir = temp_dir("push_change");
        clone_repo(remote_url, &dir.0, "main", "unused").unwrap();
        std::fs::write(dir.0.join("notes.md"), content).unwrap();
        commit_and_push(&dir.0, "notes.md", "main", "unused").unwrap();
    }

    /// Commit `filename` in its own temporary clone and push it straight to
    /// the remote — simulates another device/clone editing the repo.
    fn push_file(remote_url: &str, filename: &str, content: &[u8], message: &str) {
        let dir = temp_dir("push_file");
        clone_repo(remote_url, &dir.0, "main", "unused").unwrap();
        commit_local(&dir.0, filename, content, message);
        let repo = git2::Repository::open(&dir.0).unwrap();
        push_branch(&repo, "main", "unused").unwrap();
    }

    #[test]
    fn dirty_paths_reports_changes_but_skips_editor_scratch_files() {
        let remote_dir = temp_dir("remote_dirty_paths");
        let clone_dir = temp_dir("clone_dirty_paths");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        std::fs::write(clone_dir.0.join("notes.md"), b"changed\n").unwrap();
        std::fs::write(clone_dir.0.join("new.md"), b"new\n").unwrap();
        std::fs::write(clone_dir.0.join(".notes.md.swp"), b"scratch").unwrap();
        std::fs::write(clone_dir.0.join(".DS_Store"), b"scratch").unwrap();

        let paths = dirty_paths(&clone_dir.0).unwrap();
        assert_eq!(paths, vec!["new.md".to_string(), "notes.md".to_string()]);
    }

    #[test]
    fn pull_repo_fast_forwards_a_clone_of_a_then_empty_remote() {
        let remote_dir = temp_dir("remote_late_first_commit");
        let clone_dir = temp_dir("clone_late_first_commit");
        git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone empty repo");

        // The local branch is still unborn when the remote gains its first
        // commit, so there is nothing to fast-forward from — the branch ref
        // has to be created.
        push_change(remote_url, b"hello\n");

        pull_repo(&clone_dir.0, "main", "unused").expect("nothing local to reconcile");
        assert_eq!(
            std::fs::read_to_string(clone_dir.0.join("notes.md")).unwrap(),
            "hello\n"
        );
    }

    #[test]
    fn pull_repo_refuses_to_overwrite_a_dirty_worktree() {
        let remote_dir = temp_dir("remote_dirty");
        let clone_dir = temp_dir("clone_dirty");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        push_change(remote_url, b"two\n");

        std::fs::write(clone_dir.0.join("notes.md"), b"local edit\n").unwrap();
        let err = pull_repo(&clone_dir.0, "main", "unused").unwrap_err();
        assert!(matches!(err, GitError::DirtyWorktree), "got {err:?}");
    }

    #[test]
    fn pull_repo_rebases_stranded_local_commits_onto_the_remote() {
        let remote_dir = temp_dir("remote_rebase");
        let clone_dir = temp_dir("clone_rebase");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        // A commit that never reached the remote — the residue of a rejected
        // push. The remote then moves on independently.
        commit_local(&clone_dir.0, "local.md", b"local\n", "local change");
        push_file(remote_url, "notes.md", b"two\n", "remote change");

        pull_repo(&clone_dir.0, "main", "unused")
            .expect("a diverged clone should heal by rebasing its stranded commits");

        assert_eq!(
            std::fs::read_to_string(clone_dir.0.join("notes.md")).unwrap(),
            "two\n",
            "the remote's change must be present after the rebase"
        );
        assert_eq!(
            std::fs::read_to_string(clone_dir.0.join("local.md")).unwrap(),
            "local\n",
            "the stranded local change must survive the rebase"
        );

        let repo = git2::Repository::open(&clone_dir.0).unwrap();
        assert_eq!(repo.state(), git2::RepositoryState::Clean);
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.message(), Some("local change"));
        assert_eq!(head.parent(0).unwrap().message(), Some("remote change"));
    }

    #[test]
    fn pull_repo_resolves_a_conflict_in_favour_of_the_stranded_local_commit() {
        let remote_dir = temp_dir("remote_rebase_conflict");
        let clone_dir = temp_dir("clone_rebase_conflict");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        commit_local(&clone_dir.0, "notes.md", b"local\n", "local change");
        push_file(remote_url, "notes.md", b"remote\n", "remote change");

        pull_repo(&clone_dir.0, "main", "unused")
            .expect("the clone must not stay stuck on a conflict");

        assert_eq!(
            std::fs::read_to_string(clone_dir.0.join("notes.md")).unwrap(),
            "local\n",
            "tidl's own commit wins the conflict"
        );
        let repo = git2::Repository::open(&clone_dir.0).unwrap();
        assert_eq!(repo.state(), git2::RepositoryState::Clean);
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.message(), Some("local change"));
        assert_eq!(
            head.parent(0).unwrap().message(),
            Some("remote change"),
            "the remote's version stays reachable in history"
        );
    }

    /// The bug this guards: tidl's clone commits an edit, the push is
    /// rejected because another device pushed first, and from then on every
    /// push fails with "cannot push non-fastforwardable reference" — the
    /// clone can never unfuck itself. commit_and_push must fetch, move the
    /// commit onto the remote tip, and land it.
    #[test]
    fn commit_and_push_recovers_when_the_remote_moved_first() {
        let remote_dir = temp_dir("remote_push_recover");
        let clone_dir = temp_dir("clone_push_recover");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        push_file(remote_url, "notes.md", b"remote\n", "remote change");

        // The in-app edit happens against the stale clone and would
        // previously conflict with the remote's change.
        std::fs::write(clone_dir.0.join("notes.md"), b"local\n").unwrap();
        commit_and_push(&clone_dir.0, "notes.md", "main", "unused")
            .expect("push must heal by rebasing onto the remote tip");

        let tip = remote_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        assert_eq!(tip.message(), Some("tidl: edit notes.md"));
        assert_eq!(
            tip.tree()
                .unwrap()
                .get_name("notes.md")
                .unwrap()
                .to_object(&remote_repo)
                .unwrap()
                .peel_to_blob()
                .unwrap()
                .content(),
            b"local\n"
        );
        assert_eq!(tip.parent(0).unwrap().message(), Some("remote change"));
    }

    #[test]
    fn commit_and_push_heals_a_clone_with_a_stranded_commit() {
        let remote_dir = temp_dir("remote_stranded");
        let clone_dir = temp_dir("clone_stranded");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        push_file(remote_url, "notes.md", b"remote\n", "remote change");
        // Stranded commit: committed locally, never pushed.
        commit_local(&clone_dir.0, "stranded.md", b"stranded\n", "tidl: stranded");

        std::fs::write(clone_dir.0.join("fresh.md"), b"fresh\n").unwrap();
        commit_and_push(&clone_dir.0, "fresh.md", "main", "unused")
            .expect("a later push must rebase the stranded commit instead of failing forever");

        let tip = remote_repo
            .find_reference("refs/heads/main")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        assert_eq!(tip.message(), Some("tidl: edit fresh.md"));
        let stranded = tip.parent(0).unwrap();
        assert_eq!(stranded.message(), Some("tidl: stranded"));
        assert_eq!(stranded.parent(0).unwrap().message(), Some("remote change"));

        for name in ["notes.md", "stranded.md", "fresh.md"] {
            let tree = tip.tree().unwrap();
            let entry = tree
                .get_name(name)
                .unwrap_or_else(|| panic!("{name} must be on the remote"));
            let object = entry.to_object(&remote_repo).unwrap();
            let blob = object.peel_to_blob().unwrap();
            assert_eq!(
                blob.content(),
                match name {
                    "notes.md" => &b"remote\n"[..],
                    "stranded.md" => &b"stranded\n"[..],
                    _ => &b"fresh\n"[..],
                }
            );
        }
    }

    #[test]
    fn pull_repo_allows_fast_forward_with_only_untracked_files() {
        let remote_dir = temp_dir("remote_untracked");
        let clone_dir = temp_dir("clone_untracked");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/main",
            "notes.md",
            b"one\n",
            "seed",
        );
        remote_repo.set_head("refs/heads/main").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        clone_repo(remote_url, &clone_dir.0, "main", "unused").expect("clone");
        std::fs::write(clone_dir.0.join("scratch.txt"), b"untracked\n").unwrap();
        push_change(remote_url, b"two\n");

        pull_repo(&clone_dir.0, "main", "unused").expect("untracked files should not block");
        assert_eq!(
            std::fs::read_to_string(clone_dir.0.join("notes.md")).unwrap(),
            "two\n"
        );
    }

    /// `detect_default_branch` must report the remote's real HEAD branch name
    /// (e.g. "master" on most self-hosted Forgejo instances) rather than
    /// tidl's UI-side "main" placeholder.
    #[test]
    fn detect_default_branch_reports_remote_head() {
        let remote_dir = temp_dir("remote_detect");
        let remote_repo = git2::Repository::init_bare(&remote_dir.0).expect("init bare remote");
        seed_commit(
            &remote_repo,
            "refs/heads/master",
            "readme.md",
            b"hi\n",
            "seed master",
        );
        remote_repo.set_head("refs/heads/master").unwrap();

        let remote_url = remote_dir.0.to_str().unwrap();
        let branch = detect_default_branch(remote_url, "unused").expect("detect should succeed");
        assert_eq!(branch, "master");
    }
}
