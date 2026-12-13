# Graft

Agent-native Copy-on-Write (CoW) version control and atomic staging gate in Rust — built by [@AgenticAIUW](https://github.com/agenticaiuw) to replace heavy `git worktree` checkouts and human PR ceremony for parallel AI coding agents and multiplayer live-codebase editing.

See [SPEC.md](SPEC.md) for the full architecture specification.

## Why Graft

- **Zero disk duplication**: Parallel agent workspaces share physical extents via **APFS `clonefile(2)`** on macOS, **OverlayFS** or **`ioctl(FICLONE)` reflink** on Linux, or an **AgentFS-style pure CoW delta overlay** (`--backend delta`) on any OS.
- **Automatic operation log & instant rollback**: Jujutsu (`jj`)-style append-only `.graft/oplog.jsonl` with full `View` snapshots, automatic workspace snapshots into real Git commits (`refs/graft/ws/<id>`), and non-destructive `undo` / `restore`.
- **Atomic coherent staging gate**: Agents submit deltas against `main` through a CAS rebase + verify gate. Graft auto-rebases in-memory (`git merge-tree --write-tree`), runs deterministic checks in an isolated CoW staging sandbox, catches **both textual and semantic conflicts**, and lands atomically onto `refs/heads/main`.
- **100% Git & GitHub compatible**: Colocates `.graft/` alongside `.git/` (auto-excluded via `.git/info/exclude`). Standard `git log`, `git fsck`, and `git push` work unchanged.
- **Content-addressed `SessionTrace` provenance**: Every agent commit/snapshot links an immutable, secret-scrubbed `SessionTrace` (`trace_id`) auto-ingested from Antigravity, Claude Code, or Codex logs — preserving contributor identity while enforcing `Graft-Trace` / `--human` at commit and push gates ([docs/session-traces.md](docs/session-traces.md)).
- **Minimal, zero-bloat surface**: 5 focused Rust modules, 3 crates (`libc`, `serde`, `serde_json`), clean Rust library API and `--json` CLI so orchestrators like Hive plug directly in.

## Quickstart

```bash
# Build & verify
cargo test
cargo build --release

# Initialize inside any existing Git repo with default gate checks
graft init --check "cargo test"

# Spawn isolated zero-copy workspaces for parallel agents
graft spawn agent-1
graft spawn agent-2
graft spawn agent-3 --backend delta   # AgentFS-style zero-materialization overlay

# Inspect kernel-level CoW sharing (APFS F_LOG2PHYS + ATTR_CMNEXT_PRIVATESIZE)
graft cow-stats agent-1

# Auto-snapshot, diff, or rebase
graft status agent-1
graft diff agent-1
graft rebase agent-2

# Submit through the atomic coherent staging gate (auto-ingests trace + auto-rebases + verifies + CAS lands)
graft submit agent-1 -m "implement auth middleware"
graft submit agent-2 -m "add rate limiter" --check "cargo test"
graft commit --all -m "hand-written fix" --human   # pure hand-written commit
graft push                                         # verifies traces & pushes refs/graft/traces

# Query why code exists & optional historical backfill
graft blame --why src/auth.rs:42
graft trace backfill --dry-run

# Jujutsu-style operation log & instant rollback
graft op log
graft undo --ws agent-1   # roll back single workspace
graft undo                # roll back repo & live working tree
graft restore op-000004   # jump to any historical op view
```

Every subcommand supports `--json` and `--repo <path>` for structured orchestrator integration.

## Rust Library API (Hive Integration)

```rust
use graft::{Backend, Graft, SubmitOpts, SubmitResult};

let g = Graft::init("/path/to/repo", None, Backend::Auto, vec!["cargo test".into()])?;
let ws = g.spawn("hive-worker-1", None)?;

// Agent edits files directly in `ws.path` (or via `g.write_file` / `g.delete_file`)
std::fs::write(ws.path.join("src/feature.rs"), "pub fn ok() -> bool { true }\n")?;

match g.submit("hive-worker-1", SubmitOpts::new("add feature").actor("hive-worker-1"))? {
    SubmitResult::Landed { commit, rebased, .. } => println!("landed {commit} (rebased={rebased})"),
    SubmitResult::Conflict { files, .. } => eprintln!("textual conflict: {files:?}"),
    SubmitResult::CheckFailed { failed, .. } => eprintln!("gate check failed: {}", failed.stderr),
    SubmitResult::NoChanges { .. } => {}
}
```

## Repo Layout

```text
SPEC.md                 Architecture specification
docs/session-traces.md  SessionTrace provenance, scrubbing, adapters & backfill spec
Cargo.toml              Minimal crate manifest (libc, serde, serde_json)
src/cow.rs              APFS clonefile + F_LOG2PHYS/PRIVATESIZE, Linux OverlayFS/FICLONE, Delta helpers, flock
src/git.rs              Isolated-index Git plumbing (snapshot, merge-tree, diff-tree, blame, atomic CAS update-ref)
src/trace.rs            Content-addressed SessionTrace, secret/PII scrubber, Antigravity/Claude/Codex adapters, blame, backfill
src/lib.rs              Core Graft engine, Jujutsu-style oplog/rollback, atomic staging & trace gate, public Rust API
src/main.rs             Minimal CLI with --json output
tests/e2e.rs            End-to-end tests: APFS CoW, Delta overlay, 6-way concurrent staging, conflicts, rollback, SessionTrace
```
