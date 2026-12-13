//! Graft: agent-native Copy-on-Write VCS and atomic staging gate for parallel AI coding agents.
//!
//! Designed as a minimal, zero-bloat Rust library and CLI so orchestrators like Hive
//! can spawn isolated zero-disk-duplication workspaces, automatically snapshot operations
//! (Jujutsu-style oplog + instant rollback), and atomically land verified deltas onto `main`.

pub mod cow;
pub mod git;
pub mod trace;

pub use cow::{Backend, CloneReport, CowStats};
pub use git::Delta;
pub use trace::{
    BackfillMatch, BackfillReport, BlameWhy, Contributor, HarnessKind, RedactionStats,
    SessionTrace, StoredTrace, TraceResolveOpts, TraceStep, TraceVerifyEntry, TraceVerifyReport,
    VerificationCheck, VerificationOutcome, VerificationRecord,
};

use cow::{atomic_write, FileLock};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static TX_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub branch: String,
    pub default_backend: Backend,
    pub default_checks: Vec<String>,
    #[serde(default = "default_true")]
    pub require_trace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_cutoff_oid: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    Active,
    Landed,
    Dropped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub path: PathBuf,
    pub backend: Backend,
    pub base_oid: String,
    pub head_oid: String,
    pub status: WorkspaceStatus,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_trace_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    workspaces: BTreeMap<String, Workspace>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsView {
    pub base_oid: String,
    pub head_oid: String,
    pub backend: Backend,
    pub status: WorkspaceStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    pub main_oid: String,
    pub workspaces: BTreeMap<String, WsView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Init,
    Spawn,
    Snapshot,
    Rebase,
    Land,
    Commit,
    Reject,
    Rollback,
    Drop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Op {
    pub id: String,
    pub parent: Option<String>,
    pub ts_ms: u64,
    pub actor: String,
    pub kind: OpKind,
    pub summary: String,
    pub main_before: String,
    pub main_after: String,
    pub workspace: Option<String>,
    pub ws_before: Option<String>,
    pub ws_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    pub view: View,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatusReport {
    pub workspace: Workspace,
    pub main_oid: String,
    pub behind_main: bool,
    pub delta: Delta,
    pub snapshot_oid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckOutput {
    pub command: String,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct SnapshotOpts {
    pub message: Option<String>,
    pub human: bool,
    pub trace_id: Option<String>,
    pub transcript: Option<PathBuf>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub require_trace: bool,
}

#[derive(Debug, Clone)]
pub struct SubmitOpts {
    pub message: String,
    pub actor: Option<String>,
    pub checks: Vec<String>,
    pub keep_workspace: bool,
    pub max_attempts: usize,
    pub human: bool,
    pub trace_id: Option<String>,
    pub transcript: Option<PathBuf>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
}

impl SubmitOpts {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            actor: None,
            checks: Vec::new(),
            keep_workspace: false,
            max_attempts: 8,
            human: false,
            trace_id: None,
            transcript: None,
            harness: None,
            model: None,
            prompt: None,
        }
    }

    pub fn actor(mut self, actor: impl Into<String>) -> Self {
        self.actor = Some(actor.into());
        self
    }

    pub fn check(mut self, cmd: impl Into<String>) -> Self {
        self.checks.push(cmd.into());
        self
    }

    pub fn checks(mut self, cmds: Vec<String>) -> Self {
        self.checks = cmds;
        self
    }

    pub fn keep_workspace(mut self, keep: bool) -> Self {
        self.keep_workspace = keep;
        self
    }

    pub fn human(mut self, human: bool) -> Self {
        self.human = human;
        self
    }

    pub fn trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }

    pub fn transcript(mut self, path: impl AsRef<Path>) -> Self {
        self.transcript = Some(path.as_ref().to_path_buf());
        self
    }

    pub fn harness(mut self, harness: impl Into<String>) -> Self {
        self.harness = Some(harness.into());
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = Some(prompt.into());
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommitOpts {
    pub message: String,
    pub stage_all: bool,
    pub human: bool,
    pub trace_id: Option<String>,
    pub transcript: Option<PathBuf>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitResult {
    pub commit: String,
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    pub touched_files: Vec<String>,
    pub op_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushResult {
    pub remote: String,
    pub pushed_refs: Vec<String>,
    pub verification: TraceVerifyReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SubmitResult {
    Landed {
        commit: String,
        rebased: bool,
        attempts: usize,
        delta: Delta,
        checks: Vec<CheckOutput>,
        op_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace_id: Option<String>,
    },
    NoChanges {
        main: String,
    },
    Conflict {
        files: Vec<String>,
        base: String,
        main: String,
        messages: String,
        op_id: String,
    },
    CheckFailed {
        failed: CheckOutput,
        rebased: bool,
        main: String,
        op_id: String,
    },
    TraceRequired {
        reason: String,
        op_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RebaseResult {
    UpToDate {
        base: String,
    },
    Rebased {
        old_base: String,
        new_base: String,
        new_head: String,
        op_id: String,
    },
    Conflict {
        files: Vec<String>,
        base: String,
        main: String,
        messages: String,
    },
}

/// Handle to a Graft-enabled Git repository.
#[derive(Debug, Clone)]
pub struct Graft {
    pub repo: PathBuf,
    pub git_dir: PathBuf,
    pub graft_dir: PathBuf,
    pub config: Config,
}

impl Graft {
    /// Initialize Graft inside an existing Git repository. Idempotent if already initialized.
    pub fn init(
        path: impl AsRef<Path>,
        branch: Option<String>,
        backend: Backend,
        default_checks: Vec<String>,
    ) -> Result<Self, String> {
        let repo = git::repo_root(path.as_ref())?;
        let git_dir = git::git_dir(&repo)?;
        let graft_dir = repo.join(".graft");

        for sub in ["bases", "ws", "stage", "tmp"] {
            fs::create_dir_all(graft_dir.join(sub))
                .map_err(|e| format!("create .graft/{sub}: {e}"))?;
        }
        git::ensure_git_exclude(&git_dir)?;

        let _lock = FileLock::acquire(&graft_dir.join("lock"))
            .map_err(|e| format!("acquire lock: {e}"))?;

        let cfg_path = graft_dir.join("config.json");
        let resolved_branch = branch.unwrap_or_else(|| git::current_branch(&repo));
        let main_ref = format!("refs/heads/{resolved_branch}");
        let main_oid = git::rev_parse(&repo, &main_ref)
            .or_else(|_| git::rev_parse(&repo, "HEAD"))
            .map_err(|e| format!("repo needs at least one commit on {resolved_branch}: {e}"))?;

        let config = if cfg_path.exists() {
            let mut existing: Config = serde_json::from_str(
                &fs::read_to_string(&cfg_path).map_err(|e| format!("read config: {e}"))?,
            )
            .map_err(|e| format!("parse config: {e}"))?;
            if !default_checks.is_empty() {
                existing.default_checks = default_checks;
            }
            if backend != Backend::Auto {
                existing.default_backend = backend;
            }
            existing
        } else {
            Config {
                branch: resolved_branch,
                default_backend: backend,
                default_checks,
                require_trace: true,
                trace_cutoff_oid: Some(main_oid.clone()),
            }
        };
        let cfg_bytes =
            serde_json::to_vec_pretty(&config).map_err(|e| format!("serialize config: {e}"))?;
        atomic_write(&cfg_path, &cfg_bytes).map_err(|e| format!("write config: {e}"))?;

        let graft = Self {
            repo,
            git_dir,
            graft_dir,
            config,
        };

        let state_path = graft.state_path();
        if !state_path.exists() {
            graft.save_state(&State::default())?;
        }
        if !graft.oplog_path().exists() {
            let state = graft.load_state()?;
            graft.append_op(
                "user",
                OpKind::Init,
                format!("Initialized graft on {}", graft.config.branch),
                &main_oid,
                &main_oid,
                None,
                None,
                None,
                &state,
            )?;
        }

        // Warm base cache for current main (CoW-cloning clean root files on APFS/reflink).
        let _ = graft.ensure_base(&main_oid)?;
        Ok(graft)
    }

    /// Open an already initialized Graft repository from any directory inside it.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let repo = git::repo_root(path.as_ref())?;
        let git_dir = git::git_dir(&repo)?;
        let graft_dir = repo.join(".graft");
        let cfg_path = graft_dir.join("config.json");
        if !cfg_path.exists() {
            return Err(format!(
                "graft is not initialized in {} (run `graft init`)",
                repo.display()
            ));
        }
        let config: Config = serde_json::from_str(
            &fs::read_to_string(&cfg_path).map_err(|e| format!("read config: {e}"))?,
        )
        .map_err(|e| format!("parse config: {e}"))?;
        Ok(Self {
            repo,
            git_dir,
            graft_dir,
            config,
        })
    }

    /// Target Git ref (e.g. `refs/heads/main`).
    pub fn target_ref(&self) -> String {
        format!("refs/heads/{}", self.config.branch)
    }

    /// Current commit OID on target branch (`main`).
    pub fn main_oid(&self) -> Result<String, String> {
        git::rev_parse(&self.repo, &self.target_ref())
            .or_else(|_| git::rev_parse(&self.repo, "HEAD"))
    }

    /// Spawn a new isolated zero-duplication agent workspace off current `main`.
    pub fn spawn(&self, id: &str, backend: Option<Backend>) -> Result<Workspace, String> {
        validate_ws_id(id)?;
        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let mut state = self.load_state()?;
        if let Some(existing) = state.workspaces.get(id) {
            if existing.status != WorkspaceStatus::Dropped {
                return Err(format!("workspace `{id}` already exists"));
            }
        }

        let main_oid = self.main_oid()?;
        let base_dir = self.ensure_base(&main_oid)?;
        let requested = backend.unwrap_or(self.config.default_backend);
        let resolved = requested.resolve(&self.graft_dir.join("tmp"));

        let ws_dir = self.ws_dir(id);
        if ws_dir.exists() {
            self.cleanup_workspace(id, &ws_dir, resolved);
        }
        self.materialize_workspace(&ws_dir, &base_dir, resolved)?;

        git::update_ref_force(&self.repo, &self.git_dir, &ws_ref(id), &main_oid)?;
        let now = now_ms();
        let ws = Workspace {
            id: id.to_string(),
            path: ws_dir,
            backend: resolved,
            base_oid: main_oid.clone(),
            head_oid: main_oid.clone(),
            status: WorkspaceStatus::Active,
            created_ms: now,
            updated_ms: now,
            last_trace_id: None,
        };
        state.workspaces.insert(id.to_string(), ws.clone());
        self.save_state(&state)?;
        self.append_op(
            id,
            OpKind::Spawn,
            format!("Spawned workspace `{id}` ({}) at {}", resolved.as_str(), short_oid(&main_oid)),
            &main_oid,
            &main_oid,
            Some(id),
            None,
            Some(&main_oid),
            &state,
        )?;
        Ok(ws)
    }

    /// List all tracked workspaces.
    pub fn list(&self) -> Result<Vec<Workspace>, String> {
        let state = self.load_state()?;
        Ok(state.workspaces.into_values().collect())
    }

    /// Fetch workspace metadata by id.
    pub fn get_workspace(&self, id: &str) -> Result<Workspace, String> {
        let state = self.load_state()?;
        state
            .workspaces
            .get(id)
            .cloned()
            .ok_or_else(|| format!("workspace `{id}` not found"))
    }

    // -----------------------------------------------------------------------
    // AgentFS-compatible File I/O (works on Delta AND POSIX CoW workspaces)
    // -----------------------------------------------------------------------

    /// Read a file from a workspace (checks delta/whiteouts -> base for `Backend::Delta`).
    pub fn read_file(&self, ws_id: &str, rel_path: &str) -> Result<Option<Vec<u8>>, String> {
        let rel = clean_rel_path(rel_path)?;
        let ws = self.get_workspace(ws_id)?;
        match ws.backend {
            Backend::Delta => {
                let whiteouts = cow::load_whiteouts(&ws.path);
                if whiteouts.contains(&rel) {
                    return Ok(None);
                }
                let delta_file = ws.path.join("files").join(&rel);
                if delta_file.exists() {
                    return fs::read(&delta_file)
                        .map(Some)
                        .map_err(|e| format!("read delta {rel}: {e}"));
                }
                let base_dir = self.ensure_base(&ws.base_oid)?;
                let base_file = base_dir.join(&rel);
                if base_file.exists() {
                    fs::read(&base_file)
                        .map(Some)
                        .map_err(|e| format!("read base {rel}: {e}"))
                } else {
                    Ok(None)
                }
            }
            _ => {
                let p = ws.path.join(&rel);
                if p.exists() {
                    fs::read(&p).map(Some).map_err(|e| format!("read {rel}: {e}"))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Write a file inside a workspace (writes exclusively to delta layer in `Backend::Delta`).
    pub fn write_file(&self, ws_id: &str, rel_path: &str, bytes: &[u8]) -> Result<(), String> {
        let rel = clean_rel_path(rel_path)?;
        let ws = self.get_workspace(ws_id)?;
        match ws.backend {
            Backend::Delta => {
                let mut whiteouts = cow::load_whiteouts(&ws.path);
                if whiteouts.remove(&rel) {
                    cow::save_whiteouts(&ws.path, &whiteouts)
                        .map_err(|e| format!("save whiteouts: {e}"))?;
                }
                let dst = ws.path.join("files").join(&rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
                }
                fs::write(&dst, bytes).map_err(|e| format!("write delta {rel}: {e}"))
            }
            _ => {
                let dst = ws.path.join(&rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
                }
                fs::write(&dst, bytes).map_err(|e| format!("write {rel}: {e}"))
            }
        }
    }

    /// Delete a file inside a workspace (records whiteout in `Backend::Delta`).
    pub fn delete_file(&self, ws_id: &str, rel_path: &str) -> Result<(), String> {
        let rel = clean_rel_path(rel_path)?;
        let ws = self.get_workspace(ws_id)?;
        match ws.backend {
            Backend::Delta => {
                let delta_file = ws.path.join("files").join(&rel);
                if delta_file.exists() {
                    let _ = fs::remove_file(&delta_file);
                }
                let mut whiteouts = cow::load_whiteouts(&ws.path);
                whiteouts.insert(rel);
                cow::save_whiteouts(&ws.path, &whiteouts)
                    .map_err(|e| format!("save whiteouts: {e}"))
            }
            _ => {
                let dst = ws.path.join(&rel);
                if dst.exists() {
                    fs::remove_file(&dst).map_err(|e| format!("delete {rel}: {e}"))?;
                }
                Ok(())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Automatic Snapshotting, Status, Diff, Rebase
    // -----------------------------------------------------------------------

    /// Snapshot workspace working files into a real Git commit (`refs/graft/ws/<id>`).
    /// Automatically ingests an active harness transcript into a content-addressed `SessionTrace`
    /// when discoverable. Returns `(updated_workspace, changed)`.
    pub fn snapshot(&self, ws_id: &str, message: Option<&str>) -> Result<(Workspace, bool), String> {
        self.snapshot_with_opts(
            ws_id,
            SnapshotOpts {
                message: message.map(str::to_string),
                ..Default::default()
            },
        )
    }

    /// Snapshot workspace with explicit trace / `--human` / transcript options.
    pub fn snapshot_with_opts(
        &self,
        ws_id: &str,
        opts: SnapshotOpts,
    ) -> Result<(Workspace, bool), String> {
        let ws = self.get_workspace(ws_id)?;
        let index_file = self.ws_index(ws_id);
        let base_msg = opts
            .message
            .clone()
            .unwrap_or_else(|| "graft: auto-snapshot".to_string());

        let tree_oid = match ws.backend {
            Backend::Delta => {
                let whiteouts = cow::load_whiteouts(&ws.path);
                git::write_delta_tree(
                    &self.repo,
                    &self.git_dir,
                    &ws.base_oid,
                    &ws.path.join("files"),
                    &whiteouts,
                    &index_file,
                )?
            }
            _ => git::write_worktree_tree(&ws.path, &self.git_dir, &index_file)?,
        };

        let parent_tree = git::tree_of(&self.repo, &ws.head_oid)?;
        if tree_oid == parent_tree {
            return Ok((ws, false));
        }

        let resolve_opts = TraceResolveOpts {
            human: opts.human,
            trace_id: opts.trace_id.clone(),
            transcript: opts.transcript.clone(),
            harness: opts.harness.clone(),
            model: opts.model.clone(),
            prompt: opts.prompt.clone(),
            workspace_id: Some(ws_id.to_string()),
            base_commit: Some(ws.base_oid.clone()),
            target_branch: Some(self.config.branch.clone()),
            summary: Some(base_msg.clone()),
        };
        let mut provenance = trace::resolve_provenance(&self.repo, Some(&ws.path), &resolve_opts)?;
        if opts.require_trace && !opts.human && provenance.is_none() {
            return Err(
                "snapshot requires a valid SessionTrace (run inside a supported harness, pass --transcript <path> / --trace <id>, or pass --human)"
                    .to_string(),
            );
        }

        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let mut state = self.load_state()?;

        let delta = git::diff_delta(&self.repo, &self.git_dir, &ws.base_oid, &tree_oid)?;
        let (final_msg, stored_trace_id) = match provenance.take() {
            Some(trace::ResolvedProvenance::Human) => (
                trace::format_commit_message_with_provenance(&base_msg, true, None),
                None,
            ),
            Some(trace::ResolvedProvenance::ExistingTraceId(tid)) => {
                let stored = trace::load_and_verify_trace(&self.repo, &self.git_dir, &tid)?;
                (
                    trace::format_commit_message_with_provenance(&base_msg, false, Some(&stored)),
                    Some(stored.trace_id),
                )
            }
            Some(trace::ResolvedProvenance::DraftTrace(mut tr)) => {
                let mut touched = delta.changed_paths();
                touched.extend(delta.deleted.clone());
                if !touched.is_empty() {
                    tr.touched_files = touched;
                }
                let stored = trace::store_trace(&self.repo, &self.git_dir, &self.graft_dir, &mut tr)?;
                let msg =
                    trace::format_commit_message_with_provenance(&base_msg, false, Some(&stored));
                (msg, Some(stored.trace_id))
            }
            None => (base_msg.clone(), None),
        };

        let actor = if opts.human { "user" } else { ws_id };
        let new_oid = git::commit_tree(
            &self.repo,
            &self.git_dir,
            &tree_oid,
            &ws.head_oid,
            &final_msg,
            actor,
        )?;

        let entry = state
            .workspaces
            .get_mut(ws_id)
            .ok_or_else(|| format!("workspace `{ws_id}` not found"))?;
        let old_head = entry.head_oid.clone();
        entry.head_oid = new_oid.clone();
        if stored_trace_id.is_some() {
            entry.last_trace_id = stored_trace_id.clone();
        }
        entry.updated_ms = now_ms();
        let updated = entry.clone();

        git::update_ref_force(&self.repo, &self.git_dir, &ws_ref(ws_id), &new_oid)?;
        self.save_state(&state)?;

        let main_oid = self.main_oid()?;
        self.append_op_traced(
            actor,
            OpKind::Snapshot,
            format!("Snapshot `{ws_id}` -> {}", short_oid(&new_oid)),
            &main_oid,
            &main_oid,
            Some(ws_id),
            Some(&old_head),
            Some(&new_oid),
            stored_trace_id.as_deref(),
            &state,
        )?;

        Ok((updated, true))
    }

    /// Auto-snapshot workspace and return delta relative to its base commit.
    pub fn status(&self, ws_id: &str) -> Result<WorkspaceStatusReport, String> {
        let (ws, _) = self.snapshot(ws_id, None)?;
        let main_oid = self.main_oid()?;
        let delta = git::diff_delta(&self.repo, &self.git_dir, &ws.base_oid, &ws.head_oid)?;
        Ok(WorkspaceStatusReport {
            behind_main: ws.base_oid != main_oid,
            snapshot_oid: ws.head_oid.clone(),
            workspace: ws,
            main_oid,
            delta,
        })
    }

    /// Auto-snapshot workspace and return unified Git diff against its base commit.
    pub fn diff(&self, ws_id: &str) -> Result<String, String> {
        let (ws, _) = self.snapshot(ws_id, None)?;
        git::diff_patch(&self.repo, &self.git_dir, &ws.base_oid, &ws.head_oid)
    }

    /// Auto-rebase a workspace cleanly onto the latest `main`.
    pub fn rebase(&self, ws_id: &str) -> Result<RebaseResult, String> {
        let (ws, _) = self.snapshot(ws_id, None)?;
        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let mut state = self.load_state()?;
        let main_oid = self.main_oid()?;

        let cur = state
            .workspaces
            .get(ws_id)
            .cloned()
            .ok_or_else(|| format!("workspace `{ws_id}` not found"))?;
        if cur.base_oid == main_oid {
            return Ok(RebaseResult::UpToDate { base: main_oid });
        }

        let merged_tree = match git::merge_tree(
            &self.repo,
            &self.git_dir,
            &cur.base_oid,
            &main_oid,
            &ws.head_oid,
        )? {
            git::MergeTreeResult::Clean(t) => t,
            git::MergeTreeResult::Conflict {
                files, messages, ..
            } => {
                return Ok(RebaseResult::Conflict {
                    files,
                    base: cur.base_oid,
                    main: main_oid,
                    messages,
                });
            }
        };

        let main_tree = git::tree_of(&self.repo, &main_oid)?;
        let new_head = if merged_tree == main_tree {
            main_oid.clone()
        } else {
            git::commit_tree(
                &self.repo,
                &self.git_dir,
                &merged_tree,
                &main_oid,
                &format!("graft: rebase {ws_id} onto {}", short_oid(&main_oid)),
                ws_id,
            )?
        };

        self.sync_workspace_files(&cur, &cur.head_oid, &main_oid, &new_head)?;
        git::update_ref_force(&self.repo, &self.git_dir, &ws_ref(ws_id), &new_head)?;

        let old_base = cur.base_oid.clone();
        let old_head = cur.head_oid.clone();
        if let Some(entry) = state.workspaces.get_mut(ws_id) {
            entry.base_oid = main_oid.clone();
            entry.head_oid = new_head.clone();
            entry.updated_ms = now_ms();
        }
        self.save_state(&state)?;

        let op = self.append_op(
            ws_id,
            OpKind::Rebase,
            format!(
                "Rebased `{ws_id}` {} -> {}",
                short_oid(&old_base),
                short_oid(&main_oid)
            ),
            &main_oid,
            &main_oid,
            Some(ws_id),
            Some(&old_head),
            Some(&new_head),
            &state,
        )?;

        Ok(RebaseResult::Rebased {
            old_base,
            new_base: main_oid,
            new_head,
            op_id: op.id,
        })
    }

    // -----------------------------------------------------------------------
    // Atomic Coherent Staging Gate
    // -----------------------------------------------------------------------

    /// Submit a workspace delta through the atomic coherent staging gate:
    /// auto-snapshots, enforces `SessionTrace` provenance (or `--human`),
    /// auto-rebases onto latest `main`, verifies deterministic checks
    /// in an isolated CoW staging sandbox, and atomically lands via CAS onto `main`.
    pub fn submit(&self, ws_id: &str, opts: SubmitOpts) -> Result<SubmitResult, String> {
        let (ws, _) = self.snapshot_with_opts(
            ws_id,
            SnapshotOpts {
                message: Some(opts.message.clone()),
                human: opts.human,
                trace_id: opts.trace_id.clone(),
                transcript: opts.transcript.clone(),
                harness: opts.harness.clone(),
                model: opts.model.clone(),
                prompt: opts.prompt.clone(),
                require_trace: false,
            },
        )?;
        let raw_delta = git::diff_delta(&self.repo, &self.git_dir, &ws.base_oid, &ws.head_oid)?;
        if raw_delta.is_empty() {
            return Ok(SubmitResult::NoChanges {
                main: self.main_oid()?,
            });
        }

        let actor = if opts.human {
            opts.actor.clone().unwrap_or_else(|| "user".to_string())
        } else {
            opts.actor.clone().unwrap_or_else(|| ws_id.to_string())
        };

        // Mechanical enforcement: agent commits require a valid `SessionTrace` (unless `--human`).
        let mut provenance = trace::resolve_provenance(
            &self.repo,
            Some(&ws.path),
            &TraceResolveOpts {
                human: opts.human,
                trace_id: opts.trace_id.clone(),
                transcript: opts.transcript.clone(),
                harness: opts.harness.clone(),
                model: opts.model.clone(),
                prompt: opts.prompt.clone(),
                workspace_id: Some(ws_id.to_string()),
                base_commit: Some(ws.base_oid.clone()),
                target_branch: Some(self.config.branch.clone()),
                summary: Some(opts.message.clone()),
            },
        )?;
        if provenance.is_none() {
            if let Some(ref tid) = ws.last_trace_id {
                if trace::load_and_verify_trace(&self.repo, &self.git_dir, tid).is_ok() {
                    provenance = Some(trace::ResolvedProvenance::ExistingTraceId(tid.clone()));
                }
            }
        }
        if self.config.require_trace && !opts.human && provenance.is_none() {
            let reason = format!(
                "commit gate rejected `{ws_id}`: missing SessionTrace (`trace_id`). Run inside Antigravity/Claude Code/Codex, pass --transcript <path> or --trace <id>, or pass --human for pure hand-written commits."
            );
            let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
            let main_oid = self.main_oid()?;
            let state = self.load_state()?;
            let op = self.append_op(
                &actor,
                OpKind::Reject,
                format!("Trace required for `{ws_id}`"),
                &main_oid,
                &main_oid,
                Some(ws_id),
                Some(&ws.head_oid),
                Some(&ws.head_oid),
                &state,
            )?;
            return Ok(SubmitResult::TraceRequired {
                reason,
                op_id: op.id,
            });
        }

        let checks = if opts.checks.is_empty() {
            self.config.default_checks.clone()
        } else {
            opts.checks.clone()
        };
        let max_attempts = opts.max_attempts.max(1);

        for attempt in 0..max_attempts {
            // Attempt 0 verifies optimistically without blocking other agents.
            // Retries after a concurrent CAS miss serialize on the gate lock for starvation-free landing.
            let mut gate_lock = if attempt > 0 {
                Some(FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?)
            } else {
                None
            };

            let main_oid = self.main_oid()?;
            let (candidate_tree, rebased) = if main_oid == ws.base_oid {
                (git::tree_of(&self.repo, &ws.head_oid)?, false)
            } else {
                match git::merge_tree(
                    &self.repo,
                    &self.git_dir,
                    &ws.base_oid,
                    &main_oid,
                    &ws.head_oid,
                )? {
                    git::MergeTreeResult::Clean(t) => (t, true),
                    git::MergeTreeResult::Conflict {
                        files, messages, ..
                    } => {
                        if gate_lock.is_none() {
                            gate_lock = Some(
                                FileLock::acquire(&self.lock_path())
                                    .map_err(|e| format!("lock: {e}"))?,
                            );
                        }
                        let state = self.load_state()?;
                        let op = self.append_op(
                            &actor,
                            OpKind::Reject,
                            format!("Conflict submitting `{ws_id}`: {}", files.join(", ")),
                            &main_oid,
                            &main_oid,
                            Some(ws_id),
                            Some(&ws.head_oid),
                            Some(&ws.head_oid),
                            &state,
                        )?;
                        drop(gate_lock);
                        return Ok(SubmitResult::Conflict {
                            files,
                            base: ws.base_oid,
                            main: main_oid,
                            messages,
                            op_id: op.id,
                        });
                    }
                }
            };

            let main_tree = git::tree_of(&self.repo, &main_oid)?;
            if candidate_tree == main_tree {
                return Ok(SubmitResult::NoChanges { main: main_oid });
            }

            let stage_delta =
                git::diff_delta(&self.repo, &self.git_dir, &main_oid, &candidate_tree)?;

            // Materialize isolated CoW staging sandbox (O(delta) disk & latency).
            let tx_id = format!(
                "{}-{}-{}",
                ws_id,
                std::process::id(),
                TX_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let stage_dir = self.graft_dir.join("stage").join(&tx_id);
            let base_dir = self.ensure_base(&main_oid)?;
            let stage_backend = self.posix_cow_backend();

            let setup_res = (|| -> Result<(), String> {
                cow::clone_tree(&base_dir, &stage_dir, stage_backend)
                    .map_err(|e| format!("clone staging sandbox: {e}"))?;
                self.apply_tree_delta(&stage_dir, &candidate_tree, &stage_delta, &tx_id)
            })();
            if let Err(e) = setup_res {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(e);
            }

            // Run deterministic checks against the exact candidate tree in the staging sandbox.
            let mut check_outputs = Vec::with_capacity(checks.len());
            let mut failed_check: Option<CheckOutput> = None;
            for cmd_str in &checks {
                let res = run_gate_check(&stage_dir, cmd_str, ws_id, &main_oid)?;
                if res.code != 0 {
                    failed_check = Some(res);
                    break;
                }
                check_outputs.push(res);
            }

            let _ = fs::remove_dir_all(&stage_dir);

            if let Some(failed) = failed_check {
                if gate_lock.is_none() {
                    gate_lock = Some(
                        FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?,
                    );
                }
                let state = self.load_state()?;
                let op = self.append_op(
                    &actor,
                    OpKind::Reject,
                    format!(
                        "Gate check failed for `{ws_id}` (exit {}): {}",
                        failed.code, failed.command
                    ),
                    &main_oid,
                    &main_oid,
                    Some(ws_id),
                    Some(&ws.head_oid),
                    Some(&ws.head_oid),
                    &state,
                )?;
                drop(gate_lock);
                return Ok(SubmitResult::CheckFailed {
                    failed,
                    rebased,
                    main: main_oid,
                    op_id: op.id,
                });
            }

            // Atomic CAS commit onto `main`.
            if gate_lock.is_none() {
                gate_lock =
                    Some(FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?);
            }
            let main_now = self.main_oid()?;
            if main_now != main_oid {
                // Another agent landed while our checks ran; retry against latest main.
                drop(gate_lock);
                continue;
            }

            let (final_msg, landed_trace_id) = match provenance.clone() {
                Some(trace::ResolvedProvenance::Human) => (
                    trace::format_commit_message_with_provenance(&opts.message, true, None),
                    None,
                ),
                Some(trace::ResolvedProvenance::ExistingTraceId(tid)) => {
                    let stored = trace::load_and_verify_trace(&self.repo, &self.git_dir, &tid)?;
                    (
                        trace::format_commit_message_with_provenance(
                            &opts.message,
                            false,
                            Some(&stored),
                        ),
                        Some(stored.trace_id),
                    )
                }
                Some(trace::ResolvedProvenance::DraftTrace(mut tr)) => {
                    tr.base_commit = Some(main_now.clone());
                    tr.target_branch = Some(self.config.branch.clone());
                    let mut touched = stage_delta.changed_paths();
                    touched.extend(stage_delta.deleted.clone());
                    tr.touched_files = touched;
                    tr.verification = VerificationRecord {
                        outcome: VerificationOutcome::Passed,
                        checks: check_outputs
                            .iter()
                            .map(|c| VerificationCheck {
                                command: c.command.clone(),
                                code: c.code,
                                duration_ms: c.duration_ms,
                                output_excerpt: c.stdout.lines().take(5).collect::<Vec<_>>().join("\n"),
                            })
                            .collect(),
                    };
                    let stored =
                        trace::store_trace(&self.repo, &self.git_dir, &self.graft_dir, &mut tr)?;
                    let msg = trace::format_commit_message_with_provenance(
                        &opts.message,
                        false,
                        Some(&stored),
                    );
                    (msg, Some(stored.trace_id))
                }
                None => (opts.message.clone(), None),
            };

            let new_main = git::commit_tree(
                &self.repo,
                &self.git_dir,
                &candidate_tree,
                &main_now,
                &final_msg,
                &actor,
            )?;
            git::update_ref_cas(&self.repo, &self.git_dir, &self.target_ref(), &new_main, &main_now)?;

            // Sync live root working tree when on target branch & non-conflicting.
            let _ = git::sync_root_worktree(&self.repo, &self.config.branch, &main_now, &new_main);

            // Warm immutable base cache for `new_main` via CoW clone of `main_now` + delta.
            let _ = self.warm_base_from_parent(&main_now, &new_main, &candidate_tree, &stage_delta);

            let mut state = self.load_state()?;
            let prev_ws_head = ws.head_oid.clone();
            if let Some(entry) = state.workspaces.get_mut(ws_id) {
                if opts.keep_workspace {
                    let cur_clone = entry.clone();
                    self.sync_workspace_files(&cur_clone, &prev_ws_head, &new_main, &new_main)?;
                    entry.base_oid = new_main.clone();
                    entry.head_oid = new_main.clone();
                    entry.status = WorkspaceStatus::Active;
                } else {
                    entry.head_oid = new_main.clone();
                    entry.status = WorkspaceStatus::Landed;
                }
                if landed_trace_id.is_some() {
                    entry.last_trace_id = landed_trace_id.clone();
                }
                entry.updated_ms = now_ms();
            }
            git::update_ref_force(&self.repo, &self.git_dir, &ws_ref(ws_id), &new_main)?;
            self.save_state(&state)?;

            let op = self.append_op_traced(
                &actor,
                OpKind::Land,
                format!("Landed `{ws_id}` -> {}: {}", short_oid(&new_main), opts.message),
                &main_now,
                &new_main,
                Some(ws_id),
                Some(&prev_ws_head),
                Some(&new_main),
                landed_trace_id.as_deref(),
                &state,
            )?;
            drop(gate_lock);

            return Ok(SubmitResult::Landed {
                commit: new_main,
                rebased,
                attempts: attempt + 1,
                delta: stage_delta,
                checks: check_outputs,
                op_id: op.id,
                trace_id: landed_trace_id,
            });
        }

        Err(format!(
            "submit `{ws_id}` exceeded max CAS retries ({max_attempts})"
        ))
    }

    // -----------------------------------------------------------------------
    // Jujutsu-style Operation Log & Instant Rollback
    // -----------------------------------------------------------------------

    /// Read operation log (newest last; pass `limit` to take the last N ops).
    pub fn oplog(&self, limit: Option<usize>) -> Result<Vec<Op>, String> {
        let p = self.oplog_path();
        if !p.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read oplog: {e}"))?;
        let mut ops = Vec::new();
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let op: Op = serde_json::from_str(line).map_err(|e| format!("parse oplog: {e}"))?;
            ops.push(op);
        }
        if let Some(n) = limit {
            if ops.len() > n {
                ops = ops.split_off(ops.len() - n);
            }
        }
        Ok(ops)
    }

    /// Undo the latest repository operation (restores its parent's `View`, non-destructively).
    pub fn undo(&self) -> Result<Op, String> {
        let ops = self.oplog(None)?;
        let last = ops.last().ok_or("operation log is empty")?;
        let parent_id = last
            .parent
            .as_deref()
            .ok_or("already at initial operation; nothing to undo")?;
        self.restore(parent_id)
    }

    /// Roll back a single workspace to its previous snapshot commit (or base commit).
    pub fn undo_workspace(&self, ws_id: &str) -> Result<Op, String> {
        // Jujutsu-style: snapshot any unsaved edits first so nothing is lost and diff is exact.
        let _ = self.snapshot(ws_id, Some("graft: pre-rollback snapshot"))?;

        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let mut state = self.load_state()?;
        let cur = state
            .workspaces
            .get(ws_id)
            .cloned()
            .ok_or_else(|| format!("workspace `{ws_id}` not found"))?;
        let ops = self.oplog(None)?;

        // Find the most recent distinct workspace head recorded prior to `cur.head_oid`.
        let prev_oid = ops
            .iter()
            .rev()
            .filter_map(|op| op.view.workspaces.get(ws_id).map(|v| v.head_oid.as_str()))
            .find(|&oid| oid != cur.head_oid)
            .map(str::to_string)
            .unwrap_or_else(|| cur.base_oid.clone());

        if prev_oid == cur.head_oid {
            return Err(format!("workspace `{ws_id}` has no prior state to undo"));
        }

        self.sync_workspace_files(&cur, &cur.head_oid, &cur.base_oid, &prev_oid)?;
        git::update_ref_force(&self.repo, &self.git_dir, &ws_ref(ws_id), &prev_oid)?;

        let old_head = cur.head_oid.clone();
        if let Some(entry) = state.workspaces.get_mut(ws_id) {
            entry.head_oid = prev_oid.clone();
            entry.status = WorkspaceStatus::Active;
            entry.updated_ms = now_ms();
        }
        self.save_state(&state)?;

        let main_oid = self.main_oid()?;
        self.append_op(
            ws_id,
            OpKind::Rollback,
            format!(
                "Rolled back workspace `{ws_id}` {} -> {}",
                short_oid(&old_head),
                short_oid(&prev_oid)
            ),
            &main_oid,
            &main_oid,
            Some(ws_id),
            Some(&old_head),
            Some(&prev_oid),
            &state,
        )
    }

    /// Restore the entire repository (`main` + workspaces) to the exact `View` of `op_id`.
    pub fn restore(&self, op_id: &str) -> Result<Op, String> {
        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let ops = self.oplog(None)?;
        let target = ops
            .iter()
            .find(|o| o.id == op_id)
            .ok_or_else(|| format!("operation `{op_id}` not found"))?;

        let old_main = self.main_oid()?;
        let new_main = target.view.main_oid.clone();

        if new_main != old_main {
            git::update_ref_force(&self.repo, &self.git_dir, &self.target_ref(), &new_main)?;
            let _ = git::sync_root_worktree(&self.repo, &self.config.branch, &old_main, &new_main);
        }

        let mut state = self.load_state()?;

        // Clean up workspaces created after `op_id` that are absent in target view.
        let to_remove: Vec<String> = state
            .workspaces
            .keys()
            .filter(|k| !target.view.workspaces.contains_key(*k))
            .cloned()
            .collect();
        for id in to_remove {
            if let Some(ws) = state.workspaces.remove(&id) {
                self.cleanup_workspace(&id, &ws.path, ws.backend);
            }
        }

        // Restore workspaces present in the target view (resurrecting dropped ones if needed).
        for (id, wv) in &target.view.workspaces {
            let existing = state.workspaces.get(id).cloned();
            let ws_dir = self.ws_dir(id);
            let mut ws = existing.unwrap_or_else(|| Workspace {
                id: id.clone(),
                path: ws_dir.clone(),
                backend: wv.backend,
                base_oid: wv.base_oid.clone(),
                head_oid: wv.head_oid.clone(),
                status: wv.status,
                created_ms: now_ms(),
                updated_ms: now_ms(),
                last_trace_id: None,
            });

            if wv.status != WorkspaceStatus::Dropped {
                ws.backend = wv.backend;
                if !ws_dir.exists() {
                    let base_dir = self.ensure_base(&wv.base_oid)?;
                    self.materialize_workspace(&ws_dir, &base_dir, wv.backend)?;
                    self.sync_workspace_files(&ws, &wv.base_oid, &wv.base_oid, &wv.head_oid)?;
                } else {
                    // Snapshot live tree state so unsaved local files are cleanly reverted too.
                    let current_tree = match ws.backend {
                        Backend::Delta => ws.head_oid.clone(),
                        _ => git::snapshot_worktree(
                            &self.repo,
                            &self.git_dir,
                            &ws.path,
                            &self.ws_index(id),
                            &ws.head_oid,
                            "graft: pre-restore capture",
                            id,
                        )
                        .map(|(t, _)| t)
                        .unwrap_or_else(|_| ws.head_oid.clone()),
                    };
                    self.sync_workspace_files(&ws, &current_tree, &wv.base_oid, &wv.head_oid)?;
                }
                git::update_ref_force(&self.repo, &self.git_dir, &ws_ref(id), &wv.head_oid)?;
            }

            ws.base_oid = wv.base_oid.clone();
            ws.head_oid = wv.head_oid.clone();
            ws.status = wv.status;
            ws.updated_ms = now_ms();
            state.workspaces.insert(id.clone(), ws);
        }

        self.save_state(&state)?;

        self.append_op(
            "user",
            OpKind::Rollback,
            format!("Restored repository to {op_id} (main {})", short_oid(&new_main)),
            &old_main,
            &new_main,
            None,
            None,
            None,
            &state,
        )
    }

    /// Cleanly drop a workspace and remove its files/mount/ref (history preserved in oplog).
    pub fn drop_workspace(&self, ws_id: &str) -> Result<Op, String> {
        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let mut state = self.load_state()?;
        let ws = state
            .workspaces
            .remove(ws_id)
            .ok_or_else(|| format!("workspace `{ws_id}` not found"))?;

        self.cleanup_workspace(ws_id, &ws.path, ws.backend);
        self.save_state(&state)?;

        let main_oid = self.main_oid()?;
        self.append_op(
            ws_id,
            OpKind::Drop,
            format!("Dropped workspace `{ws_id}`"),
            &main_oid,
            &main_oid,
            Some(ws_id),
            Some(&ws.head_oid),
            None,
            &state,
        )
    }

    /// Inspect real CoW disk sharing statistics for a workspace.
    pub fn cow_stats(&self, ws_id: &str) -> Result<CowStats, String> {
        let ws = self.get_workspace(ws_id)?;
        let base_dir = self.ensure_base(&ws.base_oid)?;
        cow::compute_cow_stats(&ws.id, ws.backend, &base_dir, &ws.path)
            .map_err(|e| format!("compute cow stats: {e}"))
    }

    // -----------------------------------------------------------------------
    // SessionTrace Gate, Root Commit, Push Gate, Blame & Historical Backfill
    // -----------------------------------------------------------------------

    /// Toggle `require_trace` enforcement on this repository.
    pub fn set_require_trace(&mut self, require: bool) -> Result<(), String> {
        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        self.config.require_trace = require;
        let cfg_bytes =
            serde_json::to_vec_pretty(&self.config).map_err(|e| format!("serialize config: {e}"))?;
        atomic_write(&self.graft_dir.join("config.json"), &cfg_bytes)
            .map_err(|e| format!("write config: {e}"))
    }

    /// Commit staged (or `--all`) changes from the live root repo working tree through the
    /// mechanical `SessionTrace` gate (`--human` allowed for pure hand-written commits).
    pub fn commit(&self, opts: CommitOpts) -> Result<CommitResult, String> {
        if opts.message.trim().is_empty() {
            return Err("commit requires -m <message>".to_string());
        }
        if opts.stage_all {
            git::git_ok(&self.repo, &["add", "-A"], &[])?;
        }
        let staged = git::git_ok(&self.repo, &["diff", "--cached", "--name-only"], &[])?;
        let touched_files: Vec<String> = staged
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if touched_files.is_empty() {
            return Err("nothing staged to commit (stage files or pass --all)".to_string());
        }

        let main_before = self.main_oid()?;
        let provenance = trace::resolve_provenance(
            &self.repo,
            None,
            &TraceResolveOpts {
                human: opts.human,
                trace_id: opts.trace_id.clone(),
                transcript: opts.transcript.clone(),
                harness: opts.harness.clone(),
                model: opts.model.clone(),
                prompt: opts.prompt.clone(),
                workspace_id: None,
                base_commit: Some(main_before.clone()),
                target_branch: Some(self.config.branch.clone()),
                summary: Some(opts.message.clone()),
            },
        )?;
        if self.config.require_trace && !opts.human && provenance.is_none() {
            return Err(
                "commit gate rejected: missing SessionTrace (`trace_id`). Run inside a supported harness, pass --transcript <path> / --trace <id>, or pass --human."
                    .to_string(),
            );
        }

        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        let (final_msg, origin, trace_id) = match provenance {
            Some(trace::ResolvedProvenance::Human) => (
                trace::format_commit_message_with_provenance(&opts.message, true, None),
                "human".to_string(),
                None,
            ),
            Some(trace::ResolvedProvenance::ExistingTraceId(tid)) => {
                let stored = trace::load_and_verify_trace(&self.repo, &self.git_dir, &tid)?;
                (
                    trace::format_commit_message_with_provenance(&opts.message, false, Some(&stored)),
                    "agent_traced".to_string(),
                    Some(stored.trace_id),
                )
            }
            Some(trace::ResolvedProvenance::DraftTrace(mut tr)) => {
                tr.touched_files = touched_files.clone();
                let stored = trace::store_trace(&self.repo, &self.git_dir, &self.graft_dir, &mut tr)?;
                (
                    trace::format_commit_message_with_provenance(&opts.message, false, Some(&stored)),
                    "agent_traced".to_string(),
                    Some(stored.trace_id),
                )
            }
            None => (opts.message.clone(), "untraced".to_string(), None),
        };

        git::git_ok(&self.repo, &["commit", "-m", &final_msg], &[])?;
        let new_head = git::rev_parse(&self.repo, "HEAD")?;
        let state = self.load_state()?;
        let op = self.append_op_traced(
            if opts.human { "user" } else { "agent" },
            OpKind::Commit,
            format!("Committed {}: {}", short_oid(&new_head), opts.message),
            &main_before,
            &new_head,
            None,
            None,
            None,
            trace_id.as_deref(),
            &state,
        )?;

        Ok(CommitResult {
            commit: new_head,
            origin,
            trace_id,
            touched_files,
            op_id: op.id,
        })
    }

    /// Verify that all commits in `range` (defaulting to upstream..HEAD or cutoff..HEAD)
    /// satisfy the `SessionTrace` provenance and secret-scrubbing gate.
    pub fn verify_traces(&self, range: Option<&str>) -> Result<TraceVerifyReport, String> {
        let resolved_range = if let Some(r) = range {
            r.to_string()
        } else if let Ok(up) = git::git_ok(
            &self.repo,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"],
            &[],
        ) {
            format!("{up}..HEAD")
        } else {
            let remote_ref = format!("refs/remotes/origin/{}", self.config.branch);
            if git::rev_parse(&self.repo, &remote_ref).is_ok() {
                format!("{remote_ref}..HEAD")
            } else {
                "HEAD".to_string()
            }
        };
        trace::verify_commit_range(
            &self.repo,
            &self.git_dir,
            &resolved_range,
            self.config.trace_cutoff_oid.as_deref(),
        )
    }

    /// Mechanical push gate: verifies every outgoing commit has a valid scrubbed `SessionTrace`
    /// (or explicit `--human` origin / pre-cutoff status), then pushes branch + `refs/graft/traces`.
    pub fn push(&self, remote: Option<&str>, refspec: Option<&str>) -> Result<PushResult, String> {
        let remote = remote.unwrap_or("origin");
        let target_ref = refspec
            .map(str::to_string)
            .unwrap_or_else(|| self.target_ref());

        let remote_branch_ref = format!("refs/remotes/{remote}/{}", self.config.branch);
        let check_range = if git::rev_parse(&self.repo, &remote_branch_ref).is_ok() {
            format!("{remote_branch_ref}..HEAD")
        } else {
            "HEAD".to_string()
        };

        let verification = trace::verify_commit_range(
            &self.repo,
            &self.git_dir,
            &check_range,
            self.config.trace_cutoff_oid.as_deref(),
        )?;
        if !verification.ok {
            let bad: Vec<String> = verification
                .entries
                .iter()
                .filter(|e| e.status == "invalid")
                .map(|e| format!("{} ({})", short_oid(&e.commit), e.reason.as_deref().unwrap_or("invalid")))
                .collect();
            return Err(format!(
                "push gate rejected {} commit(s) lacking valid SessionTrace or `--human`: {}",
                verification.violations,
                bad.join(", ")
            ));
        }

        let mut push_refs = vec![target_ref];
        if git::rev_parse(&self.repo, trace::TRACES_REF).is_ok() {
            push_refs.push(trace::TRACES_REF.to_string());
        }
        if git::rev_parse(&self.repo, trace::TRACE_LINKS_REF).is_ok() {
            push_refs.push(trace::TRACE_LINKS_REF.to_string());
        }

        let mut args = vec!["push", remote];
        for r in &push_refs {
            args.push(r.as_str());
        }
        git::git_ok(&self.repo, &args, &[])?;

        Ok(PushResult {
            remote: remote.to_string(),
            pushed_refs: push_refs,
            verification,
        })
    }

    /// Query contributor, prompt, cited `[R<id>]` rules, verification outcome, and trace link for `<file>:<line>`.
    pub fn blame_why(&self, target: &str) -> Result<BlameWhy, String> {
        trace::blame_why(&self.repo, &self.git_dir, target)
    }

    /// Inspect and verify a stored `SessionTrace` by `trace_id`.
    pub fn trace_show(&self, trace_id: &str) -> Result<StoredTrace, String> {
        trace::load_and_verify_trace(&self.repo, &self.git_dir, trace_id)
    }

    /// Optional backfill matching historical Git commits by timestamp + touched paths against local transcripts.
    pub fn trace_backfill(&self, limit: Option<usize>, dry_run: bool) -> Result<BackfillReport, String> {
        let _lock = FileLock::acquire(&self.lock_path()).map_err(|e| format!("lock: {e}"))?;
        trace::backfill_traces(&self.repo, &self.git_dir, &self.graft_dir, limit, dry_run)
    }

    /// Install `.git/hooks/commit-msg` and `.git/hooks/pre-push` mechanical trace gates.
    pub fn install_hooks(&self) -> Result<Vec<PathBuf>, String> {
        use std::os::unix::fs::PermissionsExt;
        let hooks_dir = self.git_dir.join("hooks");
        fs::create_dir_all(&hooks_dir).map_err(|e| format!("mkdir hooks: {e}"))?;

        let commit_msg_path = hooks_dir.join("commit-msg");
        let commit_msg_body = "#!/bin/sh\n\
# graft-trace-hook\n\
MSG_FILE=\"$1\"\n\
if grep -qE '^(Graft-Trace: [0-9a-f]{40,64}|Graft-Origin: human)$' \"$MSG_FILE\"; then\n\
  exit 0\n\
fi\n\
echo \"graft: commit rejected — missing 'Graft-Trace: <hash>' or 'Graft-Origin: human' trailer (use 'graft commit' or 'graft submit')\" >&2\n\
exit 1\n";

        let pre_push_path = hooks_dir.join("pre-push");
        let pre_push_body = "#!/bin/sh\n\
# graft-trace-hook\n\
set -e\n\
if command -v graft >/dev/null 2>&1; then\n\
  graft --repo \"$(git rev-parse --show-toplevel)\" trace verify >/dev/null\n\
fi\n";

        let mut installed = Vec::new();
        for (path, body) in [(commit_msg_path, commit_msg_body), (pre_push_path, pre_push_body)] {
            if path.exists() {
                let existing = fs::read_to_string(&path).unwrap_or_default();
                if !existing.contains("graft-trace-hook") {
                    return Err(format!(
                        "hook `{}` already exists and is not managed by graft",
                        path.display()
                    ));
                }
            }
            fs::write(&path, body).map_err(|e| format!("write {}: {e}", path.display()))?;
            let mut perms = fs::metadata(&path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms)
                .map_err(|e| format!("chmod {}: {e}", path.display()))?;
            installed.push(path);
        }
        Ok(installed)
    }

    // -----------------------------------------------------------------------
    // Internal Helpers
    // -----------------------------------------------------------------------

    fn materialize_workspace(&self, ws_dir: &Path, base_dir: &Path, backend: Backend) -> Result<(), String> {
        match backend {
            Backend::Delta => {
                fs::create_dir_all(ws_dir.join("files"))
                    .map_err(|e| format!("create delta ws: {e}"))?;
                cow::save_whiteouts(ws_dir, &BTreeSet::new())
                    .map_err(|e| format!("init whiteouts: {e}"))?;
            }
            Backend::OverlayFs => {
                let upper = ws_dir.with_extension("upper");
                let work = ws_dir.with_extension("work");
                let _ = fs::remove_dir_all(&upper);
                let _ = fs::remove_dir_all(&work);
                cow::mount_overlay(base_dir, &upper, &work, ws_dir)
                    .map_err(|e| format!("mount overlayfs: {e}"))?;
            }
            other => {
                cow::clone_tree(base_dir, ws_dir, other)
                    .map_err(|e| format!("clone workspace tree ({}): {e}", other.as_str()))?;
            }
        }
        Ok(())
    }

    fn cleanup_workspace(&self, id: &str, ws_dir: &Path, backend: Backend) {
        if backend == Backend::OverlayFs {
            let _ = cow::unmount_overlay(ws_dir);
            let _ = fs::remove_dir_all(ws_dir.with_extension("upper"));
            let _ = fs::remove_dir_all(ws_dir.with_extension("work"));
        }
        if ws_dir.exists() {
            let _ = fs::remove_dir_all(ws_dir);
        }
        let _ = fs::remove_file(self.ws_index(id));
        let _ = git::delete_ref(&self.repo, &self.git_dir, &ws_ref(id));
    }

    fn lock_path(&self) -> PathBuf {
        self.graft_dir.join("lock")
    }

    fn state_path(&self) -> PathBuf {
        self.graft_dir.join("state.json")
    }

    fn oplog_path(&self) -> PathBuf {
        self.graft_dir.join("oplog.jsonl")
    }

    fn ws_dir(&self, id: &str) -> PathBuf {
        self.graft_dir.join("ws").join(id)
    }

    fn ws_index(&self, id: &str) -> PathBuf {
        self.graft_dir.join("ws").join(format!("{id}.index"))
    }

    fn base_dir(&self, commit_oid: &str) -> PathBuf {
        self.graft_dir.join("bases").join(commit_oid)
    }

    fn posix_cow_backend(&self) -> Backend {
        let resolved = Backend::Auto.resolve(&self.graft_dir.join("tmp"));
        match resolved {
            Backend::OverlayFs => Backend::Reflink.resolve(&self.graft_dir.join("tmp")),
            other => other,
        }
    }

    fn load_state(&self) -> Result<State, String> {
        let p = self.state_path();
        if !p.exists() {
            return Ok(State::default());
        }
        serde_json::from_str(&fs::read_to_string(&p).map_err(|e| format!("read state: {e}"))?)
            .map_err(|e| format!("parse state: {e}"))
    }

    fn save_state(&self, state: &State) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(state).map_err(|e| format!("serialize state: {e}"))?;
        atomic_write(&self.state_path(), &data).map_err(|e| format!("write state: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    fn append_op(
        &self,
        actor: &str,
        kind: OpKind,
        summary: String,
        main_before: &str,
        main_after: &str,
        workspace: Option<&str>,
        ws_before: Option<&str>,
        ws_after: Option<&str>,
        state: &State,
    ) -> Result<Op, String> {
        self.append_op_traced(
            actor,
            kind,
            summary,
            main_before,
            main_after,
            workspace,
            ws_before,
            ws_after,
            None,
            state,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_op_traced(
        &self,
        actor: &str,
        kind: OpKind,
        summary: String,
        main_before: &str,
        main_after: &str,
        workspace: Option<&str>,
        ws_before: Option<&str>,
        ws_after: Option<&str>,
        trace_id: Option<&str>,
        state: &State,
    ) -> Result<Op, String> {
        let existing = self.oplog(None)?;
        let seq = existing.len() + 1;
        let parent = existing.last().map(|o| o.id.clone());
        let workspaces = state
            .workspaces
            .iter()
            .map(|(k, w)| {
                (
                    k.clone(),
                    WsView {
                        base_oid: w.base_oid.clone(),
                        head_oid: w.head_oid.clone(),
                        backend: w.backend,
                        status: w.status,
                    },
                )
            })
            .collect();

        let op = Op {
            id: format!("op-{seq:06}"),
            parent,
            ts_ms: now_ms(),
            actor: actor.to_string(),
            kind,
            summary,
            main_before: main_before.to_string(),
            main_after: main_after.to_string(),
            workspace: workspace.map(str::to_string),
            ws_before: ws_before.map(str::to_string),
            ws_after: ws_after.map(str::to_string),
            trace_id: trace_id.map(str::to_string),
            view: View {
                main_oid: main_after.to_string(),
                workspaces,
            },
        };

        let mut line = serde_json::to_string(&op).map_err(|e| format!("serialize op: {e}"))?;
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.oplog_path())
            .map_err(|e| format!("open oplog: {e}"))?;
        f.write_all(line.as_bytes())
            .map_err(|e| format!("append oplog: {e}"))?;
        Ok(op)
    }

    /// Materialize immutable base tree cache `.graft/bases/<commit_oid>` once.
    /// When `commit_oid == HEAD` and the root worktree is clean, CoW-clones tracked files
    /// directly from the root worktree so even the base cache shares physical blocks with `main`.
    pub fn ensure_base(&self, commit_oid: &str) -> Result<PathBuf, String> {
        let target = self.base_dir(commit_oid);
        if target.exists() {
            return Ok(target);
        }
        let tmp = self.graft_dir.join("bases").join(format!(
            ".tmp-{}-{}-{}",
            short_oid(commit_oid),
            std::process::id(),
            TX_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&tmp).map_err(|e| format!("mkdir base tmp: {e}"))?;

        let head_oid = git::rev_parse(&self.repo, "HEAD").ok();
        let can_clone_from_root = head_oid.as_deref() == Some(commit_oid)
            && git::is_worktree_clean(&self.repo).unwrap_or(false);

        let build_res = if can_clone_from_root {
            let backend = self.posix_cow_backend();
            let paths = git::list_tree_paths(&self.repo, commit_oid)?;
            let mut ok = true;
            for rel in &paths {
                let src = self.repo.join(rel);
                if fs::symlink_metadata(&src).is_err() {
                    ok = false;
                    break;
                }
                if cow::clone_file(&src, &tmp.join(rel), backend).is_err() {
                    ok = false;
                    break;
                }
            }
            if ok {
                Ok(())
            } else {
                let _ = fs::remove_dir_all(&tmp);
                let idx = self.graft_dir.join("tmp").join(format!("base-{}.idx", TX_SEQ.fetch_add(1, Ordering::Relaxed)));
                git::checkout_tree_to(&self.repo, &self.git_dir, commit_oid, &tmp, &idx)
            }
        } else {
            let idx = self.graft_dir.join("tmp").join(format!("base-{}.idx", TX_SEQ.fetch_add(1, Ordering::Relaxed)));
            git::checkout_tree_to(&self.repo, &self.git_dir, commit_oid, &tmp, &idx)
        };

        if let Err(e) = build_res {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }

        if fs::rename(&tmp, &target).is_err() {
            let _ = fs::remove_dir_all(&tmp);
            if !target.exists() {
                return Err(format!("failed to finalize base cache for {commit_oid}"));
            }
        }
        Ok(target)
    }

    fn warm_base_from_parent(
        &self,
        parent_oid: &str,
        new_oid: &str,
        new_tree: &str,
        delta: &Delta,
    ) -> Result<(), String> {
        let target = self.base_dir(new_oid);
        if target.exists() {
            return Ok(());
        }
        let parent_base = self.base_dir(parent_oid);
        if !parent_base.exists() {
            return Ok(());
        }
        let tx = format!("warm-{}-{}", short_oid(new_oid), TX_SEQ.fetch_add(1, Ordering::Relaxed));
        let tmp = self.graft_dir.join("bases").join(format!(".tmp-{tx}"));
        let backend = self.posix_cow_backend();
        if cow::clone_tree(&parent_base, &tmp, backend).is_ok()
            && self.apply_tree_delta(&tmp, new_tree, delta, &tx).is_ok()
        {
            if fs::rename(&tmp, &target).is_err() {
                let _ = fs::remove_dir_all(&tmp);
            }
        } else {
            let _ = fs::remove_dir_all(&tmp);
        }
        Ok(())
    }

    fn apply_tree_delta(
        &self,
        dir: &Path,
        tree_ish: &str,
        delta: &Delta,
        tx_id: &str,
    ) -> Result<(), String> {
        for rel in &delta.deleted {
            let p = dir.join(rel);
            if fs::symlink_metadata(&p).is_ok() {
                let _ = fs::remove_file(&p);
            }
        }
        let changed = delta.changed_paths();
        if !changed.is_empty() {
            let idx = self.graft_dir.join("tmp").join(format!("{tx_id}.idx"));
            git::checkout_paths_to(&self.repo, &self.git_dir, tree_ish, dir, &changed, &idx)?;
        }
        Ok(())
    }

    fn sync_workspace_files(
        &self,
        ws: &Workspace,
        old_head: &str,
        new_base: &str,
        new_head: &str,
    ) -> Result<(), String> {
        let tx = format!("sync-{}-{}", ws.id, TX_SEQ.fetch_add(1, Ordering::Relaxed));
        match ws.backend {
            Backend::Delta => {
                let files_dir = ws.path.join("files");
                let _ = fs::remove_dir_all(&files_dir);
                fs::create_dir_all(&files_dir).map_err(|e| format!("mkdir delta files: {e}"))?;
                let delta = git::diff_delta(&self.repo, &self.git_dir, new_base, new_head)?;
                let changed = delta.changed_paths();
                if !changed.is_empty() {
                    let idx = self.graft_dir.join("tmp").join(format!("{tx}.idx"));
                    git::checkout_paths_to(
                        &self.repo,
                        &self.git_dir,
                        new_head,
                        &files_dir,
                        &changed,
                        &idx,
                    )?;
                }
                let whiteouts: BTreeSet<String> = delta.deleted.into_iter().collect();
                cow::save_whiteouts(&ws.path, &whiteouts)
                    .map_err(|e| format!("save whiteouts: {e}"))?;
            }
            Backend::OverlayFs => {
                let _ = cow::unmount_overlay(&ws.path);
                let upper = ws.path.with_extension("upper");
                let work = ws.path.with_extension("work");
                let _ = fs::remove_dir_all(&upper);
                let _ = fs::remove_dir_all(&work);
                let base_dir = self.ensure_base(new_base)?;
                cow::mount_overlay(&base_dir, &upper, &work, &ws.path)
                    .map_err(|e| format!("remount overlay: {e}"))?;
                let delta = git::diff_delta(&self.repo, &self.git_dir, new_base, new_head)?;
                self.apply_tree_delta(&ws.path, new_head, &delta, &tx)?;
            }
            _ => {
                let delta = git::diff_delta(&self.repo, &self.git_dir, old_head, new_head)?;
                self.apply_tree_delta(&ws.path, new_head, &delta, &tx)?;
            }
        }
        Ok(())
    }
}

fn run_gate_check(
    stage_dir: &Path,
    cmd_str: &str,
    ws_id: &str,
    base_oid: &str,
) -> Result<CheckOutput, String> {
    let start = Instant::now();
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd_str)
        .current_dir(stage_dir)
        .env("GRAFT_STAGE", "1")
        .env("GRAFT_WORKSPACE", ws_id)
        .env("GRAFT_BASE_OID", base_oid)
        .output()
        .map_err(|e| format!("spawn check `{cmd_str}`: {e}"))?;
    Ok(CheckOutput {
        command: cmd_str.to_string(),
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn ws_ref(id: &str) -> String {
    format!("refs/graft/ws/{id}")
}

fn short_oid(oid: &str) -> &str {
    &oid[..oid.len().min(8)]
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn validate_ws_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || id.starts_with('.')
        || id.contains("..")
    {
        return Err(format!("invalid workspace id `{id}`"));
    }
    Ok(())
}

fn clean_rel_path(rel: &str) -> Result<String, String> {
    let trimmed = rel.trim_start_matches("./");
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.split('/').any(|s| s == "..") {
        return Err(format!("invalid relative path `{rel}`"));
    }
    Ok(trimmed.to_string())
}
