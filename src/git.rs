//! Minimal Git plumbing interface.
//! Keeps 100% compatibility with standard Git/GitHub repos without touching `.git/index`
//! during parallel agent operations (each workspace uses its own isolated `GIT_INDEX_FILE`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delta {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    pub fn changed_paths(&self) -> Vec<String> {
        let mut v = Vec::with_capacity(self.added.len() + self.modified.len());
        v.extend(self.added.iter().cloned());
        v.extend(self.modified.iter().cloned());
        v
    }
}

#[derive(Debug, Clone)]
pub enum MergeTreeResult {
    Clean(String),
    Conflict {
        tree_oid: String,
        files: Vec<String>,
        messages: String,
    },
}

pub fn git_raw(repo: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Result<Output, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.args(args);
    cmd.output().map_err(|e| format!("failed to spawn git {}: {e}", args.join(" ")))
}

pub fn git_ok(repo: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Result<String, String> {
    let out = git_raw(repo, args, envs)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!("git {} failed: {msg}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn repo_root(path: &Path) -> Result<PathBuf, String> {
    let out = git_ok(path, &["rev-parse", "--show-toplevel"], &[])?;
    Ok(PathBuf::from(out))
}

pub fn git_dir(repo: &Path) -> Result<PathBuf, String> {
    let out = git_ok(repo, &["rev-parse", "--absolute-git-dir"], &[])?;
    Ok(PathBuf::from(out))
}

pub fn current_branch(repo: &Path) -> String {
    git_ok(repo, &["symbolic-ref", "--short", "-q", "HEAD"], &[])
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "main".to_string())
}

pub fn rev_parse(repo: &Path, rev: &str) -> Result<String, String> {
    git_ok(repo, &["rev-parse", "--verify", rev], &[])
}

pub fn tree_of(repo: &Path, commit_or_tree: &str) -> Result<String, String> {
    git_ok(repo, &["rev-parse", &format!("{commit_or_tree}^{{tree}}")], &[])
}

pub fn is_worktree_clean(repo: &Path) -> Result<bool, String> {
    let out = git_ok(repo, &["status", "--porcelain", "--untracked-files=no"], &[])?;
    Ok(out.is_empty())
}

/// List all tracked file paths in a commit/tree.
pub fn list_tree_paths(repo: &Path, tree_ish: &str) -> Result<Vec<String>, String> {
    let out = git_raw(repo, &["ls-tree", "-r", "--name-only", "-z", tree_ish], &[])?;
    if !out.status.success() {
        return Err(format!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

/// Checkout a complete Git tree into `dst_dir` using an isolated temporary `GIT_INDEX_FILE`.
pub fn checkout_tree_to(
    repo: &Path,
    gdir: &Path,
    tree_ish: &str,
    dst_dir: &Path,
    index_file: &Path,
) -> Result<(), String> {
    fs::create_dir_all(dst_dir).map_err(|e| format!("create {}: {e}", dst_dir.display()))?;
    if let Some(p) = index_file.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(index_file);

    let envs = [("GIT_DIR", gdir), ("GIT_INDEX_FILE", index_file)];
    git_ok(repo, &["read-tree", tree_ish], &envs)?;

    let mut prefix = dst_dir.to_string_lossy().into_owned();
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    let prefix_arg = format!("--prefix={prefix}");
    git_ok(repo, &["checkout-index", "-a", "-f", &prefix_arg], &envs)?;
    let _ = fs::remove_file(index_file);
    Ok(())
}

/// Materialize ONLY `paths` from `tree_ish` into `dst_dir` (removing any pre-existing CoW clone first).
pub fn checkout_paths_to(
    repo: &Path,
    gdir: &Path,
    tree_ish: &str,
    dst_dir: &Path,
    paths: &[String],
    index_file: &Path,
) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    for rel in paths {
        let target = dst_dir.join(rel);
        if let Ok(m) = fs::symlink_metadata(&target) {
            if m.is_dir() {
                let _ = fs::remove_dir_all(&target);
            } else {
                let _ = fs::remove_file(&target);
            }
        }
    }
    if let Some(p) = index_file.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(index_file);

    let envs = [("GIT_DIR", gdir), ("GIT_INDEX_FILE", index_file)];
    git_ok(repo, &["read-tree", tree_ish], &envs)?;

    let mut prefix = dst_dir.to_string_lossy().into_owned();
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    let prefix_arg = format!("--prefix={prefix}");

    // Chunk paths so we never exceed OS ARG_MAX on huge deltas.
    for chunk in paths.chunks(256) {
        let mut args = vec!["checkout-index", "-f", &prefix_arg, "--"];
        args.extend(chunk.iter().map(String::as_str));
        git_ok(repo, &args, &envs)?;
    }
    let _ = fs::remove_file(index_file);
    Ok(())
}

/// Write a POSIX workspace directory into a Git tree object using a private `GIT_INDEX_FILE`.
pub fn write_worktree_tree(
    work_tree: &Path,
    gdir: &Path,
    index_file: &Path,
) -> Result<String, String> {
    if let Some(p) = index_file.parent() {
        let _ = fs::create_dir_all(p);
    }
    let envs = [
        ("GIT_DIR", gdir),
        ("GIT_WORK_TREE", work_tree),
        ("GIT_INDEX_FILE", index_file),
    ];
    let _ = fs::remove_file(index_file);
    git_ok(work_tree, &["add", "-A"], &envs)?;
    let tree_oid = git_ok(work_tree, &["write-tree"], &envs)?;
    let _ = fs::remove_file(index_file);
    Ok(tree_oid)
}

/// Snapshot a POSIX workspace directory into a real Git tree + commit using a private `GIT_INDEX_FILE`.
/// Returns `(tree_oid, commit_oid)`. If the tree matches `parent_oid`, returns `(parent_tree, parent_oid)`.
pub fn snapshot_worktree(
    repo: &Path,
    gdir: &Path,
    work_tree: &Path,
    index_file: &Path,
    parent_oid: &str,
    message: &str,
    actor: &str,
) -> Result<(String, String), String> {
    let tree_oid = write_worktree_tree(work_tree, gdir, index_file)?;
    let parent_tree = tree_of(repo, parent_oid)?;
    if tree_oid == parent_tree {
        return Ok((tree_oid, parent_oid.to_string()));
    }
    let commit_oid = commit_tree(repo, gdir, &tree_oid, parent_oid, message, actor)?;
    Ok((tree_oid, commit_oid))
}

/// Write an AgentFS-style `Delta` workspace (`files/` + `whiteouts.json`) directly into a Git tree object
/// in O(delta) without materializing untouched files on disk.
pub fn write_delta_tree(
    repo: &Path,
    gdir: &Path,
    base_oid: &str,
    delta_files_dir: &Path,
    whiteouts: &BTreeSet<String>,
    index_file: &Path,
) -> Result<String, String> {
    if let Some(p) = index_file.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(index_file);
    let envs = [("GIT_DIR", gdir), ("GIT_INDEX_FILE", index_file)];
    git_ok(repo, &["read-tree", base_oid], &envs)?;

    if !whiteouts.is_empty() {
        let w: Vec<&str> = whiteouts.iter().map(String::as_str).collect();
        for chunk in w.chunks(256) {
            let mut args = vec!["update-index", "--force-remove", "--"];
            args.extend_from_slice(chunk);
            git_ok(repo, &args, &envs)?;
        }
    }

    if delta_files_dir.exists() {
        let entries = crate::cow::list_rel_entries(delta_files_dir)
            .map_err(|e| format!("walk delta files: {e}"))?;
        for rel in entries {
            let abs = delta_files_dir.join(&rel);
            let meta = fs::symlink_metadata(&abs)
                .map_err(|e| format!("stat {}: {e}", abs.display()))?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let (mode, blob_oid) = if meta.file_type().is_symlink() {
                let target = fs::read_link(&abs).map_err(|e| format!("readlink: {e}"))?;
                let oid = hash_bytes_object(repo, gdir, target.to_string_lossy().as_bytes())?;
                ("120000", oid)
            } else {
                let abs_str = abs.to_string_lossy();
                let oid = git_ok(repo, &["hash-object", "-w", "--", &abs_str], &[("GIT_DIR", gdir)])?;
                let mode = if meta.permissions().mode() & 0o111 != 0 {
                    "100755"
                } else {
                    "100644"
                };
                (mode, oid)
            };
            let cacheinfo = format!("{mode},{blob_oid},{rel_str}");
            git_ok(repo, &["update-index", "--add", "--cacheinfo", &cacheinfo], &envs)?;
        }
    }

    let tree_oid = git_ok(repo, &["write-tree"], &envs)?;
    let _ = fs::remove_file(index_file);
    Ok(tree_oid)
}

/// Snapshot an AgentFS-style `Delta` workspace (`files/` + `whiteouts.json`) directly into a Git tree + commit
/// in O(delta) without materializing untouched files on disk.
#[allow(clippy::too_many_arguments)]
pub fn snapshot_delta(
    repo: &Path,
    gdir: &Path,
    base_oid: &str,
    delta_files_dir: &Path,
    whiteouts: &BTreeSet<String>,
    index_file: &Path,
    parent_oid: &str,
    message: &str,
    actor: &str,
) -> Result<(String, String), String> {
    let tree_oid = write_delta_tree(repo, gdir, base_oid, delta_files_dir, whiteouts, index_file)?;
    let parent_tree = tree_of(repo, parent_oid)?;
    if tree_oid == parent_tree {
        return Ok((tree_oid, parent_oid.to_string()));
    }
    let commit_oid = commit_tree(repo, gdir, &tree_oid, parent_oid, message, actor)?;
    Ok((tree_oid, commit_oid))
}

pub fn hash_bytes_object(repo: &Path, gdir: &Path, bytes: &[u8]) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .current_dir(repo)
        .env("GIT_DIR", gdir)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn hash-object: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bytes).map_err(|e| format!("write hash-object: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("wait hash-object: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git hash-object failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Create a real Git commit from `tree_oid` and `parent_oid`.
pub fn commit_tree(
    repo: &Path,
    gdir: &Path,
    tree_oid: &str,
    parent_oid: &str,
    message: &str,
    actor: &str,
) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo)
        .env("GIT_DIR", gdir)
        .args(["commit-tree", tree_oid, "-p", parent_oid, "-m", message]);
    // Respect user's git identity if configured, otherwise synthesize clean agent identity.
    if !actor.is_empty() && actor != "user" {
        cmd.env("GIT_AUTHOR_NAME", actor)
            .env("GIT_AUTHOR_EMAIL", format!("{actor}@graft.local"))
            .env("GIT_COMMITTER_NAME", actor)
            .env("GIT_COMMITTER_EMAIL", format!("{actor}@graft.local"));
    }
    let out = cmd.output().map_err(|e| format!("spawn commit-tree: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// In-memory 3-way auto-rebase / merge without touching any working tree or index.
pub fn merge_tree(
    repo: &Path,
    gdir: &Path,
    base_oid: &str,
    main_oid: &str,
    ws_oid: &str,
) -> Result<MergeTreeResult, String> {
    let base_arg = format!("--merge-base={base_oid}");
    let out = git_raw(
        repo,
        &["merge-tree", "--write-tree", "--name-only", &base_arg, main_oid, ws_oid],
        &[("GIT_DIR", gdir)],
    )?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match out.status.code() {
        Some(0) => {
            let tree = stdout.lines().next().unwrap_or("").trim().to_string();
            if tree.is_empty() {
                return Err("git merge-tree returned empty tree oid".to_string());
            }
            Ok(MergeTreeResult::Clean(tree))
        }
        Some(1) => {
            let mut lines = stdout.lines();
            let tree_oid = lines.next().unwrap_or("").trim().to_string();
            let mut files = Vec::new();
            let mut rest = Vec::new();
            let mut in_messages = false;
            for line in lines {
                if !in_messages {
                    if line.is_empty() {
                        in_messages = true;
                    } else {
                        files.push(line.to_string());
                    }
                } else {
                    rest.push(line);
                }
            }
            Ok(MergeTreeResult::Conflict {
                tree_oid,
                files,
                messages: rest.join("\n"),
            })
        }
        _ => Err(format!(
            "git merge-tree error: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Compute exact path-level delta between two commits or trees.
pub fn diff_delta(repo: &Path, gdir: &Path, from: &str, to: &str) -> Result<Delta, String> {
    let out = git_raw(
        repo,
        &["diff-tree", "-r", "--no-renames", "--name-status", "-z", from, to],
        &[("GIT_DIR", gdir)],
    )?;
    if !out.status.success() {
        return Err(format!(
            "git diff-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let mut delta = Delta::default();
    let mut parts = out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
    while let (Some(status), Some(path)) = (parts.next(), parts.next()) {
        let path_str = String::from_utf8_lossy(path).into_owned();
        match status.first().copied() {
            Some(b'A') => delta.added.push(path_str),
            Some(b'D') => delta.deleted.push(path_str),
            _ => delta.modified.push(path_str),
        }
    }
    Ok(delta)
}

/// Unified patch diff between two commits or trees.
pub fn diff_patch(repo: &Path, gdir: &Path, from: &str, to: &str) -> Result<String, String> {
    let out = git_raw(repo, &["diff-tree", "-r", "-p", from, to], &[("GIT_DIR", gdir)])?;
    if !out.status.success() {
        return Err(format!(
            "git diff-tree -p failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn update_ref_cas(
    repo: &Path,
    gdir: &Path,
    full_ref: &str,
    new_oid: &str,
    old_oid: &str,
) -> Result<(), String> {
    git_ok(repo, &["update-ref", full_ref, new_oid, old_oid], &[("GIT_DIR", gdir)])?;
    Ok(())
}

pub fn update_ref_force(repo: &Path, gdir: &Path, full_ref: &str, new_oid: &str) -> Result<(), String> {
    git_ok(repo, &["update-ref", full_ref, new_oid], &[("GIT_DIR", gdir)])?;
    Ok(())
}

pub fn delete_ref(repo: &Path, gdir: &Path, full_ref: &str) -> Result<(), String> {
    let _ = git_raw(repo, &["update-ref", "-d", full_ref], &[("GIT_DIR", gdir)]);
    Ok(())
}

/// Sync the live repo root working tree + `.git/index` from `old_oid` to `new_oid`
/// when `HEAD` is on `target_branch` and the change doesn't collide with local edits.
pub fn sync_root_worktree(
    repo: &Path,
    target_branch: &str,
    old_oid: &str,
    new_oid: &str,
) -> Result<bool, String> {
    let head_ref = git_ok(repo, &["symbolic-ref", "-q", "HEAD"], &[]).unwrap_or_default();
    if head_ref != format!("refs/heads/{target_branch}") {
        return Ok(false);
    }
    let out = git_raw(repo, &["read-tree", "-m", "-u", old_oid, new_oid], &[])?;
    Ok(out.status.success())
}

/// Ensure `.graft/` is excluded locally via `.git/info/exclude` without touching `.gitignore`.
pub fn ensure_git_exclude(gdir: &Path) -> Result<(), String> {
    let exclude = gdir.join("info").join("exclude");
    if let Some(p) = exclude.parent() {
        let _ = fs::create_dir_all(p);
    }
    let existing = fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == ".graft/" || l.trim() == ".graft") {
        return Ok(());
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(".graft/\n");
    fs::write(&exclude, next).map_err(|e| format!("write .git/info/exclude: {e}"))
}

#[derive(Debug, Clone)]
pub struct CommitMeta {
    pub oid: String,
    pub author_name: String,
    pub author_email: String,
    pub ts_secs: u64,
    pub parents: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct BlameLineInfo {
    pub commit_oid: String,
    pub orig_line: usize,
    pub final_line: usize,
    pub author_name: String,
    pub author_mail: String,
    pub author_time: u64,
    pub summary: String,
    pub code: String,
}

pub fn git_config_get(repo: &Path, key: &str) -> Option<String> {
    git_ok(repo, &["config", "--get", key], &[])
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn cat_file_blob(repo: &Path, gdir: &Path, oid: &str) -> Result<Vec<u8>, String> {
    let out = git_raw(repo, &["cat-file", "blob", oid], &[("GIT_DIR", gdir)])?;
    if !out.status.success() {
        return Err(format!(
            "git cat-file blob {oid} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

pub fn commit_meta(repo: &Path, gdir: &Path, rev: &str) -> Result<CommitMeta, String> {
    let out = git_raw(
        repo,
        &["log", "-1", "--format=%H%x00%an%x00%ae%x00%ct%x00%P%x00%B", rev],
        &[("GIT_DIR", gdir)],
    )?;
    if !out.status.success() {
        return Err(format!(
            "git log {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut parts = raw.splitn(6, '\0');
    let oid = parts.next().unwrap_or("").trim().to_string();
    let author_name = parts.next().unwrap_or("").to_string();
    let author_email = parts.next().unwrap_or("").to_string();
    let ts_secs = parts.next().unwrap_or("0").trim().parse::<u64>().unwrap_or(0);
    let parents: Vec<String> = parts
        .next()
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let message = parts.next().unwrap_or("").trim_end_matches('\n').to_string();
    if oid.is_empty() {
        return Err(format!("commit `{rev}` not found"));
    }
    Ok(CommitMeta {
        oid,
        author_name,
        author_email,
        ts_secs,
        parents,
        message,
    })
}

pub fn commit_touched_files(repo: &Path, gdir: &Path, rev: &str) -> Result<Vec<String>, String> {
    let out = git_raw(
        repo,
        &["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "-z", rev],
        &[("GIT_DIR", gdir)],
    )?;
    if !out.status.success() {
        return Err(format!(
            "git diff-tree {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

pub fn list_commits_range(
    repo: &Path,
    gdir: &Path,
    range: &str,
    limit: Option<usize>,
) -> Result<Vec<String>, String> {
    let mut args = vec!["rev-list".to_string()];
    if let Some(n) = limit {
        args.push("-n".to_string());
        args.push(n.to_string());
    }
    args.push(range.to_string());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git_ok(repo, &arg_refs, &[("GIT_DIR", gdir)])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

pub fn is_ancestor(repo: &Path, gdir: &Path, ancestor: &str, descendant: &str) -> bool {
    git_raw(
        repo,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        &[("GIT_DIR", gdir)],
    )
    .map(|o| o.status.success())
    .unwrap_or(false)
}

pub fn blame_line(repo: &Path, gdir: &Path, file: &str, line: usize) -> Result<BlameLineInfo, String> {
    let range = format!("{line},{line}");
    let out = git_raw(
        repo,
        &["blame", "-L", &range, "--porcelain", "--", file],
        &[("GIT_DIR", gdir), ("GIT_WORK_TREE", repo)],
    )?;
    if !out.status.success() {
        return Err(format!(
            "git blame {file}:{line} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let header = lines.next().ok_or("empty git blame output")?;
    let mut hparts = header.split_whitespace();
    let commit_oid = hparts.next().ok_or("missing commit oid in blame")?.to_string();
    let orig_line = hparts.next().and_then(|s| s.parse().ok()).unwrap_or(line);
    let final_line = hparts.next().and_then(|s| s.parse().ok()).unwrap_or(line);

    let mut author_name = String::new();
    let mut author_mail = String::new();
    let mut author_time = 0u64;
    let mut summary = String::new();
    let mut code = String::new();

    for l in lines {
        if let Some(rest) = l.strip_prefix('\t') {
            code = rest.to_string();
        } else if let Some(v) = l.strip_prefix("author ") {
            author_name = v.to_string();
        } else if let Some(v) = l.strip_prefix("author-mail ") {
            author_mail = v.trim_matches(['<', '>']).to_string();
        } else if let Some(v) = l.strip_prefix("author-time ") {
            author_time = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = l.strip_prefix("summary ") {
            summary = v.to_string();
        }
    }

    Ok(BlameLineInfo {
        commit_oid,
        orig_line,
        final_line,
        author_name,
        author_mail,
        author_time,
        summary,
        code,
    })
}

/// Read an object blob stored at `entry_path` inside a dedicated tree ref (e.g. `refs/graft/traces`).
pub fn read_ref_tree_blob(
    repo: &Path,
    gdir: &Path,
    ref_name: &str,
    entry_path: &str,
) -> Option<Vec<u8>> {
    let spec = format!("{ref_name}:{entry_path}");
    let out = git_raw(repo, &["cat-file", "blob", &spec], &[("GIT_DIR", gdir)]).ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

/// Atomically insert or update `entry_path` -> `blob_oid` inside a Git ref's tree commit
/// (`refs/graft/traces`, `refs/graft/trace-links`) using an isolated temporary index.
#[allow(clippy::too_many_arguments)]
pub fn upsert_ref_tree_blob(
    repo: &Path,
    gdir: &Path,
    ref_name: &str,
    entry_path: &str,
    blob_oid: &str,
    commit_msg: &str,
    index_file: &Path,
) -> Result<String, String> {
    if let Some(p) = index_file.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::remove_file(index_file);
    let envs = [("GIT_DIR", gdir), ("GIT_INDEX_FILE", index_file)];

    let parent_oid = git_ok(repo, &["rev-parse", "--verify", ref_name], &[("GIT_DIR", gdir)]).ok();
    if let Some(ref p) = parent_oid {
        git_ok(repo, &["read-tree", p], &envs)?;
    }

    let cacheinfo = format!("100644,{blob_oid},{entry_path}");
    git_ok(
        repo,
        &["update-index", "--add", "--cacheinfo", &cacheinfo],
        &envs,
    )?;
    let tree_oid = git_ok(repo, &["write-tree"], &envs)?;
    let _ = fs::remove_file(index_file);

    let mut args = vec!["commit-tree", &tree_oid];
    if let Some(ref p) = parent_oid {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(commit_msg);

    let new_commit = Command::new("git")
        .current_dir(repo)
        .env("GIT_DIR", gdir)
        .env("GIT_AUTHOR_NAME", "graft-trace")
        .env("GIT_AUTHOR_EMAIL", "trace@graft.local")
        .env("GIT_COMMITTER_NAME", "graft-trace")
        .env("GIT_COMMITTER_EMAIL", "trace@graft.local")
        .args(&args)
        .output()
        .map_err(|e| format!("spawn commit-tree: {e}"))?;
    if !new_commit.status.success() {
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&new_commit.stderr).trim()
        ));
    }
    let new_oid = String::from_utf8_lossy(&new_commit.stdout).trim().to_string();
    match parent_oid {
        Some(old) => update_ref_cas(repo, gdir, ref_name, &new_oid, &old)?,
        None => update_ref_force(repo, gdir, ref_name, &new_oid)?,
    }
    Ok(new_oid)
}
