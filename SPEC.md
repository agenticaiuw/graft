# Graft Architecture Specification

Graft is an agent-native Copy-on-Write (CoW) version control and atomic staging system built in Rust for parallel AI coding agents and multiplayer live-codebase editing. It colocates cleanly inside any existing Git repository (`.graft/` alongside `.git/`), replacing heavy `git worktree` checkouts and human PR ceremony with zero-copy workspaces, automatic Jujutsu-style operation snapshots, and an atomic coherent staging gate onto `main`.

## 1. Design Principles

- **Zero disk duplication**: Parallel agent workspaces share underlying physical blocks or untouched base trees rather than duplicating repositories per agent.
- **Always-coherent `main`**: No agent mutates `main` directly. Every delta passes deterministic verification checks against the exact `main` commit it lands on.
- **Automatic history & instant rollback**: Every state mutation records an immutable operation + view snapshot (Jujutsu `op log` model); rollback is non-destructive and O(delta).
- **100% Git-compatible underneath**: All snapshots, landed commits, and `SessionTrace` provenance objects are standard Git objects (`refs/graft/ws/<id>`, `refs/heads/<target>`, `refs/graft/traces`, `refs/graft/trace-links`). GitHub, CI, `git log`, `git fsck`, and `git push` keep working unchanged.
- **Minimal surface**: Small dependency footprint (`std`, `libc`, `serde`, `serde_json`), clean Rust library crate (`graft::Graft`) and `--json` CLI so orchestrators like Hive plug directly in.

## 2. Storage Layout

```text
<repo>/
├── .git/                    # Standard Git repo (untouched working index; .graft/ added to .git/info/exclude)
└── .graft/
    ├── lock                 # Advisory flock(2) file serializing metadata & atomic CAS lands
    ├── config.json          # Target branch (default: current/main), default gate checks, default backend
    ├── state.json           # Current workspace registry (atomic temp+rename writes)
    ├── oplog.jsonl          # Append-only operation log with full View snapshots
    ├── bases/<commit_oid>/  # Immutable cached base trees (CoW-cloned from clean root when matching HEAD)
    ├── ws/<id>/             # Agent workspace (APFS clonefile tree, OverlayFS merged mount, reflink tree, or Delta overlay)
    ├── ws/<id>.index        # Isolated per-workspace GIT_INDEX_FILE (zero contention on .git/index)
    └── stage/<tx_id>/       # Ephemeral CoW staging sandbox for deterministic gate verification
```

## 3. CoW Workspace Layer

Graft selects the optimal zero-duplication backend per platform (`Backend::Auto`), or accepts an explicit override:

| Backend | Platform | Mechanism | Disk Overhead for N Parallel Workspaces |
| :--- | :--- | :--- | :--- |
| `ApfsClone` | macOS (APFS) | `clonefile(2)` (`CLONE_NOFOLLOW`) per file from `.graft/bases/<base>` | **0 private data bytes** for untouched files (verified via `F_LOG2PHYS` device offsets & `ATTR_CMNEXT_PRIVATESIZE`) |
| `OverlayFs` | Linux | `mount -t overlay` (`lowerdir=base,upperdir=upper,workdir=work`) | **0 bytes** for untouched files; copy-up only on write, whiteouts on delete |
| `Reflink` | Linux (Btrfs/XFS) | `ioctl(FICLONE)` (`0x40049409`) per file from base | **0 extra extents** for untouched files; CoW split on write |
| `Delta` | Any OS (AgentFS model) | Virtual CoW delta layer (`files/` + `whiteouts.json`) over immutable base | **0 bytes** on disk for untouched files; writes/deletes stored exclusively in delta |

- **Base tree caching**: `.graft/bases/<commit_oid>` is materialized once per commit. When `commit_oid == HEAD` and the repo root working tree is clean, tracked files are cloned into the base cache via `clonefile`/`FICLONE` so even the base cache shares physical blocks with `main`.
- **No `.git/` inside agent workspaces**: Workspaces never duplicate `.git/` objects or contend on `.git/index.lock`. Graft drives Git plumbing externally via `GIT_DIR`, `GIT_WORK_TREE`, and a private `GIT_INDEX_FILE` per workspace.

## 4. Operation Log & Instant Rollback (Jujutsu Pattern)

Every mutating action (`init`, `spawn`, `snapshot`, `rebase`, `submit`/`land`, `reject`, `rollback`, `drop`) appends an immutable `Op` entry to `.graft/oplog.jsonl`:

```text
Op {
  id: "op-000007",
  parent: Some("op-000006"),
  ts_ms, actor, kind, summary,
  main_before, main_after,
  workspace, ws_before, ws_after,
  view: View { main_oid, workspaces: Map<ws_id, WsView> }
}
```

- **Auto-snapshot**: `status`, `diff`, `snapshot`, `rebase`, and `submit` automatically snapshot workspace changes into a real Git tree & commit at `refs/graft/ws/<id>`. For `Backend::Delta`, snapshotting hashes only modified files and removes whiteouts in a temp Git index (O(delta), never materializing untouched files).
- **Instant rollback**:
  - `graft undo` restores the repo's `View` (target branch ref, clean root working tree, and workspace refs/files) to the parent of the latest op.
  - `graft undo --ws <id>` rolls back a single workspace to its prior snapshot commit.
  - `graft restore <op_id>` jumps to any historical `Op`'s `View`.
  - Every rollback appends a new `Rollback` op — history is never destroyed, so an undo can itself be undone.

## 5. Atomic Coherent Staging Gate

`graft submit <ws> -m "<msg>" [--check "<cmd>" ...]` guarantees `main` is always coherent and runnable under concurrent agent submissions:

```text
1. Snapshot workspace -> (ws_commit, Delta)
   └─ empty delta => NoChanges

2. Rebase + Verify + Atomic CAS Loop:
   a. Read M_cur = rev-parse refs/heads/<target>
   b. Candidate tree:
      - If M_cur == ws.base_oid: candidate_tree = ws_tree
      - Else: git merge-tree --write-tree --merge-base=<ws.base_oid> <M_cur> <ws_commit>
        ├─ exit 1 => Conflict { files } (main untouched, record Reject op)
        └─ exit 0 => clean auto-rebased candidate_tree
   c. Stage sandbox: CoW-clone bases/<M_cur> -> stage/<tx>, apply only changed files
      from candidate_tree (O(delta) disk & latency)
   d. Run all deterministic checks in stage/<tx> (stdout/stderr + exit code)
      └─ non-zero => CheckFailed (main untouched, record Reject op)
   e. Acquire flock(.graft/lock), re-read M_now:
      - If M_now == M_cur (CAS win):
        1. new_main = git commit-tree <candidate_tree> -p <M_now> -m <msg>
        2. git update-ref refs/heads/<target> <new_main> <M_now>
        3. Sync root working tree if clean (git read-tree -m -u <M_now> <new_main>)
        4. Update workspace state & append Op::Land to oplog.jsonl
        5. Return Landed { commit: new_main, rebased, attempts, delta }
      - If M_now != M_cur (concurrent agent landed while checks ran):
        Clean up stage/<tx> and retry under serialized gate lock so retry is
        guaranteed starvation-free and verified against the exact latest main.
```

Because checks re-run on the auto-rebased tree whenever `main` advances, the gate catches **both textual conflicts** (`merge-tree`) **and semantic conflicts** (disjoint file edits that merge cleanly as text yet break compilation or tests together).

## 6. Library & CLI Interface (Hive Integration)

- **Library (`graft`)**: `Graft::init`, `Graft::open`, `spawn`, `list`, `status`, `diff`, `snapshot`, `snapshot_with_opts`, `rebase`, `submit`, `commit`, `push`, `verify_traces`, `blame_why`, `trace_show`, `trace_backfill`, `install_hooks`, `oplog`, `undo`, `undo_workspace`, `restore`, `drop_workspace`, `cow_stats`, plus direct AgentFS delta I/O (`write_file`, `read_file`, `delete_file`).
- **CLI (`graft`)**: Mirrors the library 1:1 with `--json` output on every subcommand for zero-friction shell/MCP integration in Hive and other agent harnesses.

## 7. Content-Addressed `SessionTrace` Provenance

See [docs/session-traces.md](docs/session-traces.md) for the full `graft.session_trace/v1` specification.

- **Immutable object model**: Scrubbed `SessionTrace` JSON is stored as a Git blob (`trace_id = Hash`) anchored in `refs/graft/traces` (`<id[..2]>/<id>.json`) and linked via commit trailer `Graft-Trace: <trace_id>` (or `Graft-Origin: human` for `--human` commits) and `Op.trace_id`.
- **Attribution + scrubbing**: Always preserves `author_name`, `author_handle`, `harness`, `model`, and `timestamp` while deterministically redacting API keys/tokens, Bearer headers, PEM keys, `.env` secrets, passwords/cards, personal emails/phones, and `/Users/<name>/` home prefixes before storage or push.
- **Mechanical gate & auto-adapters**: `submit`, `commit`, and `push` require a valid `trace_id` on agent commits (unless `--human`) and auto-ingest Antigravity (`transcript.jsonl`), Claude Code (`~/.claude/projects/*.jsonl`), and Codex (`~/.codex/sessions/**/*.jsonl`) at snapshot/commit time.
- **Query & backfill**: `graft blame --why <file>:<line>` resolves author, prompt, cited `[R<id>]` rules, verification outcome, and trace link; `graft trace backfill` links pre-trace commits via `refs/graft/trace-links` without rewriting commit SHAs (`trace_cutoff_oid` isolates legacy history).
