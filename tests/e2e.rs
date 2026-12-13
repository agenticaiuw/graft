use graft::{cow, Backend, Graft, OpKind, SubmitOpts, SubmitResult};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(name: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "graft-e2e-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir temp repo");
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.name", "Graft Test"]);
        run_git(&dir, &["config", "user.email", "test@graft.local"]);
        Self { dir }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, bytes).unwrap();
    }

    fn commit(&self, msg: &str) -> String {
        run_git(&self.dir, &["add", "-A"]);
        run_git(&self.dir, &["commit", "-m", msg]);
        run_git(&self.dir, &["rev-parse", "HEAD"])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

// ---------------------------------------------------------------------------
// 1. Zero Disk Duplication (APFS clonefile CoW proof across 8 parallel agents)
// ---------------------------------------------------------------------------

#[test]
fn zero_disk_bloat_apfs_cow_parallel_workspaces() {
    let repo = TempRepo::new("apfs-cow");
    // 4 MiB deterministic payload + small text file
    let big_bytes: Vec<u8> = (0..(4 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
    repo.write("assets/weights.bin", &big_bytes);
    repo.write("src/app.txt", b"version = 1\n");
    let m0 = repo.commit("initial 4MB repo");

    let g = Graft::init(&repo.dir, None, Backend::Auto, vec![]).expect("graft init");
    let base_dir = g.ensure_base(&m0).expect("ensure base");

    // Spawn 8 parallel workspaces concurrently
    let g_arc = Arc::new(g);
    let mut handles = Vec::new();
    for i in 0..8 {
        let g_c = Arc::clone(&g_arc);
        handles.push(thread::spawn(move || {
            g_c.spawn(&format!("agent-{i}"), None).expect("spawn")
        }));
    }
    let workspaces: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    #[cfg(target_os = "macos")]
    {
        // Even the cached base directory shares APFS extents with the clean repo working tree!
        assert!(
            cow::shares_physical_blocks(
                &repo.dir.join("assets/weights.bin"),
                &base_dir.join("assets/weights.bin")
            ),
            "base cache should APFS-clone from clean root worktree"
        );

        // All 8 parallel workspaces share exact physical APFS blocks with 0 private bytes!
        for ws in &workspaces {
            assert_eq!(ws.backend, Backend::ApfsClone);
            assert!(
                cow::shares_physical_blocks(
                    &base_dir.join("assets/weights.bin"),
                    &ws.path.join("assets/weights.bin")
                ),
                "workspace {} weights.bin must share physical APFS blocks with base",
                ws.id
            );
            let stats = g_arc.cow_stats(&ws.id).expect("cow stats");
            assert!(stats.logical_bytes >= 4 * 1024 * 1024);
            assert_eq!(
                stats.private_bytes, 0,
                "untouched APFS workspace {} must allocate 0 private bytes, got {:?}",
                ws.id, stats
            );
            assert_eq!(stats.files_shared, stats.files_total);
        }

        // Mutating 1 small file in agent-0 triggers CoW ONLY on that file;
        // assets/weights.bin remains shared and sibling workspaces/main stay isolated.
        g_arc
            .write_file("agent-0", "src/app.txt", b"version = 2 (agent-0)\n")
            .expect("write");

        let stats_after = g_arc.cow_stats("agent-0").expect("cow stats after write");
        assert!(
            cow::shares_physical_blocks(
                &base_dir.join("assets/weights.bin"),
                &workspaces[0].path.join("assets/weights.bin")
            ),
            "untouched 4MB file must STILL share APFS physical blocks"
        );
        assert!(
            !cow::shares_physical_blocks(
                &base_dir.join("src/app.txt"),
                &workspaces[0].path.join("src/app.txt")
            ),
            "modified file must break CoW link cleanly"
        );
        assert!(
            stats_after.private_bytes < 64 * 1024,
            "only modified small file should allocate private blocks, got {} bytes",
            stats_after.private_bytes
        );
        assert!(stats_after.shared_bytes >= 4 * 1024 * 1024);
    }

    // Isolation check across all platforms
    assert_eq!(
        fs::read_to_string(repo.dir.join("src/app.txt")).unwrap(),
        "version = 1\n"
    );
    assert_eq!(
        fs::read_to_string(workspaces[1].path.join("src/app.txt")).unwrap(),
        "version = 1\n"
    );
    assert!(run_git(&repo.dir, &["status", "--porcelain"]).is_empty());
}

// ---------------------------------------------------------------------------
// 2. AgentFS-style CoW Delta Overlay (Zero Materialization of Untouched Files)
// ---------------------------------------------------------------------------

#[test]
fn agentfs_delta_overlay_zero_materialization() {
    let repo = TempRepo::new("delta-overlay");
    let big_bytes = vec![42u8; 2 * 1024 * 1024];
    repo.write("assets/big.bin", &big_bytes);
    repo.write("src/keep.txt", b"hello\n");
    repo.write("src/obsolete.txt", b"delete me\n");
    repo.commit("initial");

    let g = Graft::init(&repo.dir, None, Backend::Auto, vec![]).expect("init");
    let ws = g
        .spawn("delta-agent", Some(Backend::Delta))
        .expect("spawn delta");
    assert_eq!(ws.backend, Backend::Delta);

    // Initially literally 0 bytes in delta workspace while reading 2MB file transparently from base
    let stats0 = g.cow_stats("delta-agent").expect("stats0");
    assert_eq!(stats0.private_bytes, 0);
    assert!(stats0.shared_bytes >= 2 * 1024 * 1024);
    assert_eq!(
        g.read_file("delta-agent", "assets/big.bin").unwrap().unwrap().len(),
        2 * 1024 * 1024
    );

    // Apply edits + whiteout deletion in pure delta layer
    g.write_file("delta-agent", "src/keep.txt", b"hello from delta\n")
        .unwrap();
    g.write_file("delta-agent", "src/added.txt", b"brand new\n")
        .unwrap();
    g.delete_file("delta-agent", "src/obsolete.txt").unwrap();

    // Base repo untouched; delta sees whiteout & edits; untouched 2MB file NOT duplicated
    assert!(repo.dir.join("src/obsolete.txt").exists());
    assert!(g.read_file("delta-agent", "src/obsolete.txt").unwrap().is_none());
    assert!(!ws.path.join("files/assets/big.bin").exists());

    let stats1 = g.cow_stats("delta-agent").expect("stats1");
    assert!(stats1.private_bytes < 1024);
    assert!(stats1.shared_bytes >= 2 * 1024 * 1024);

    // Submit with deterministic gate check verifying merged state
    let res = g
        .submit(
            "delta-agent",
            SubmitOpts::new("delta overlay update")
                .prompt("Apply delta overlay update")
                .check(
                    "test -f src/added.txt && test ! -e src/obsolete.txt && grep -q 'hello from delta' src/keep.txt && test -f assets/big.bin",
                ),
        )
        .expect("submit delta");

    match res {
        SubmitResult::Landed { delta, .. } => {
            assert_eq!(delta.added, vec!["src/added.txt"]);
            assert_eq!(delta.modified, vec!["src/keep.txt"]);
            assert_eq!(delta.deleted, vec!["src/obsolete.txt"]);
        }
        other => panic!("expected Landed, got {other:?}"),
    }

    assert!(!repo.dir.join("src/obsolete.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.dir.join("src/added.txt")).unwrap(),
        "brand new\n"
    );
    assert_eq!(
        fs::read_to_string(repo.dir.join("src/keep.txt")).unwrap(),
        "hello from delta\n"
    );
}

// ---------------------------------------------------------------------------
// 3. Concurrent Agents: Parallel Edits + Auto-Rebase + Atomic Coherent Staging
// ---------------------------------------------------------------------------

#[test]
fn concurrent_agents_atomic_staging_and_auto_rebase() {
    let repo = TempRepo::new("concurrent-stage");
    // Shared file with spaced slots so 6 parallel agents edit non-overlapping sections of the SAME file
    // AND each creates its own file — verifying 3-way auto-rebase + atomic CAS serialization!
    let mut initial_registry = String::new();
    for i in 0..6 {
        initial_registry.push_str(&format!(
            "# --- section {i} ---\nslot_{i}=pending\n\n\n\n"
        ));
    }
    repo.write("registry.txt", initial_registry.as_bytes());
    repo.write(
        "verify.sh",
        b"#!/bin/sh\nset -e\n# Every done slot in registry.txt MUST have its matching worker file\nfor f in workers/w_*.txt; do\n  [ -e \"$f\" ] || continue\n  n=$(basename \"$f\" .txt | sed 's/w_//')\n  grep -q \"^slot_${n}=done$\" registry.txt\ndone\n",
    );
    let m0 = repo.commit("initial coherent base");

    let g = Arc::new(
        Graft::init(
            &repo.dir,
            None,
            Backend::Auto,
            vec!["sh verify.sh".to_string()],
        )
        .expect("init"),
    );

    let n = 6usize;
    let barrier = Arc::new(Barrier::new(n));
    let mut handles = Vec::new();

    for i in 0..n {
        let g_c = Arc::clone(&g);
        let b_c = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let ws_id = format!("worker-{i}");
            let ws = g_c.spawn(&ws_id, None).expect("spawn");

            // Write worker-specific file and update this worker's own slot in shared registry.txt
            g_c.write_file(&ws_id, &format!("workers/w_{i}.txt"), format!("ok {i}\n").as_bytes())
                .unwrap();
            let reg = fs::read_to_string(ws.path.join("registry.txt")).unwrap();
            let updated = reg.replace(&format!("slot_{i}=pending"), &format!("slot_{i}=done"));
            g_c.write_file(&ws_id, "registry.txt", updated.as_bytes())
                .unwrap();

            // Wait until ALL 6 agents are ready, then storm the staging gate simultaneously!
            b_c.wait();

            g_c.submit(
                &ws_id,
                SubmitOpts::new(format!("land worker {i}"))
                    .actor(&ws_id)
                    .prompt(format!("Complete worker {i} slot in registry [R7]")),
            )
            .expect("submit")
        }));
    }

    let mut landed = 0;
    let mut rebased_count = 0;
    for h in handles {
        match h.join().unwrap() {
            SubmitResult::Landed { rebased, .. } => {
                landed += 1;
                if rebased {
                    rebased_count += 1;
                }
            }
            other => panic!("expected all concurrent agents to land cleanly, got {other:?}"),
        }
    }

    assert_eq!(landed, n);
    assert!(
        rebased_count >= n - 1,
        "at least {} of {} agents should have auto-rebased onto advancing main, got {}",
        n - 1,
        n,
        rebased_count
    );

    // Verify linear Git history: M0 + 6 atomic commits = 7 commits
    let commits_raw = run_git(&repo.dir, &["rev-list", "--reverse", "main"]);
    let commits: Vec<&str> = commits_raw.lines().collect();
    assert_eq!(commits.len(), n + 1);
    assert_eq!(commits[0], m0);

    // Verify EVERY intermediate commit on `main` is individually coherent & passes `verify.sh`!
    for (idx, commit) in commits.iter().enumerate() {
        let base_dir = g.ensure_base(commit).expect("base for commit");
        let st = Command::new("sh")
            .arg("verify.sh")
            .current_dir(&base_dir)
            .status()
            .expect("run verify.sh");
        assert!(st.success(), "commit #{idx} ({commit}) must be coherent");
    }

    // Verify live root working tree has ALL 6 workers' edits & clean `git status`
    let final_reg = fs::read_to_string(repo.dir.join("registry.txt")).unwrap();
    for i in 0..n {
        assert!(final_reg.contains(&format!("slot_{i}=done")));
        assert!(repo.dir.join(format!("workers/w_{i}.txt")).exists());
    }
    assert!(run_git(&repo.dir, &["status", "--porcelain"]).is_empty());
}

// ---------------------------------------------------------------------------
// 4. Staging Gate Rejects Textual Conflicts AND Semantic Conflicts
// ---------------------------------------------------------------------------

#[test]
fn staging_gate_rejects_textual_and_semantic_conflicts() {
    let repo = TempRepo::new("conflicts");
    repo.write(
        "calc.rs",
        b"pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n",
    );
    repo.write(
        "main.rs",
        b"mod calc;\nfn main() { assert_eq!(calc::compute(41), 42); }\n",
    );
    repo.commit("initial rust program");

    let check_cmd = "rustc main.rs -o ./app_test_bin && ./app_test_bin && rm -f ./app_test_bin";
    let g = Graft::init(&repo.dir, None, Backend::Auto, vec![check_cmd.to_string()]).expect("init");

    // --- Part A: Textual conflict on identical line ---
    g.spawn("tx-a", None).unwrap();
    g.spawn("tx-b", None).unwrap();

    g.write_file(
        "tx-a",
        "calc.rs",
        b"pub fn compute(x: i32) -> i32 {\n    x + 10\n}\n",
    )
    .unwrap();
    g.write_file(
        "tx-a",
        "main.rs",
        b"mod calc;\nfn main() { assert_eq!(calc::compute(32), 42); }\n",
    )
    .unwrap();

    g.write_file(
        "tx-b",
        "calc.rs",
        b"pub fn compute(x: i32) -> i32 {\n    x + 100\n}\n",
    )
    .unwrap();

    let res_a = g
        .submit("tx-a", SubmitOpts::new("tx-a lands").human(true))
        .unwrap();
    let m1 = match res_a {
        SubmitResult::Landed { commit, .. } => commit,
        other => panic!("expected tx-a to land, got {other:?}"),
    };

    let res_b = g
        .submit("tx-b", SubmitOpts::new("tx-b conflicts").human(true))
        .unwrap();
    match res_b {
        SubmitResult::Conflict { files, main, .. } => {
            assert!(files.iter().any(|f| f == "calc.rs"), "expected calc.rs conflict, got {files:?}");
            assert_eq!(main, m1);
        }
        other => panic!("expected textual Conflict, got {other:?}"),
    }
    assert_eq!(g.main_oid().unwrap(), m1);

    // --- Part B: Semantic conflict (CLEAN textual merge, FAILS deterministic compiler check!) ---
    g.spawn("refactor", None).unwrap();
    g.spawn("caller", None).unwrap();

    // `refactor` renames `compute` -> `compute_v2` in calc.rs & main.rs and lands as M2
    g.write_file(
        "refactor",
        "calc.rs",
        b"pub fn compute_v2(x: i32) -> i32 {\n    x + 10\n}\n",
    )
    .unwrap();
    g.write_file(
        "refactor",
        "main.rs",
        b"mod calc;\nfn main() { assert_eq!(calc::compute_v2(32), 42); }\n",
    )
    .unwrap();

    let m2 = match g
        .submit(
            "refactor",
            SubmitOpts::new("rename compute -> compute_v2").human(true),
        )
        .unwrap()
    {
        SubmitResult::Landed { commit, .. } => commit,
        other => panic!("expected refactor to land, got {other:?}"),
    };

    // `caller` adds a brand-new module `extra.rs` calling old `calc::compute`.
    // Zero textual overlap with `refactor` -> 3-way merge succeeds cleanly, compiler check catches it!
    g.write_file(
        "caller",
        "extra.rs",
        b"mod calc;\nfn main() { assert_eq!(calc::compute(32), 42); }\n",
    )
    .unwrap();

    let res_caller = g
        .submit(
            "caller",
            SubmitOpts::new("add extra caller")
                .human(true)
                .check(
                    "rustc main.rs -o ./b1 && ./b1 && rustc extra.rs -o ./b2 && ./b2 && rm -f ./b1 ./b2",
                ),
        )
        .unwrap();

    match res_caller {
        SubmitResult::CheckFailed {
            rebased,
            failed,
            main,
            ..
        } => {
            assert!(rebased, "caller must have been auto-rebased onto M2 before running checks");
            assert_ne!(failed.code, 0);
            assert!(
                failed.stderr.contains("compute"),
                "expected rustc error mentioning missing `compute`, got: {}",
                failed.stderr
            );
            assert_eq!(main, m2);
        }
        other => panic!("expected CheckFailed on semantic conflict, got {other:?}"),
    }

    // `main` stayed strictly at M2 and compiles cleanly!
    assert_eq!(g.main_oid().unwrap(), m2);
    assert!(!repo.dir.join("extra.rs").exists());
    let ok = Command::new("sh")
        .arg("-c")
        .arg(check_cmd)
        .current_dir(&repo.dir)
        .status()
        .unwrap();
    assert!(ok.success(), "main must remain 100% runnable after rejected submissions");
}

// ---------------------------------------------------------------------------
// 5. Jujutsu-style Automatic Operation Log, Instant Rollback & Git Integrity
// ---------------------------------------------------------------------------

#[test]
fn oplog_instant_rollback_and_git_fsck() {
    let repo = TempRepo::new("oplog-rollback");
    repo.write("hello.txt", b"v0\n");
    let m0 = repo.commit("initial");

    let g = Graft::init(&repo.dir, None, Backend::Auto, vec![]).expect("init");
    g.spawn("dev", None).unwrap();

    // Edit v1 -> snapshot
    g.write_file("dev", "hello.txt", b"v1\n").unwrap();
    let (ws1, changed1) = g.snapshot("dev", Some("snap v1")).unwrap();
    assert!(changed1);

    // Edit v2 -> snapshot
    g.write_file("dev", "hello.txt", b"v2\n").unwrap();
    let (ws2, changed2) = g.snapshot("dev", Some("snap v2")).unwrap();
    assert!(changed2);
    assert_ne!(ws1.head_oid, ws2.head_oid);

    // Unsaved dirty edit v3 + untracked stray file -> undo_workspace rolls cleanly back to v2!
    g.write_file("dev", "hello.txt", b"v3-broken\n").unwrap();
    g.write_file("dev", "stray.tmp", b"oops\n").unwrap();
    let rb_ws = g.undo_workspace("dev").expect("undo workspace");
    assert_eq!(rb_ws.kind, OpKind::Rollback);
    assert_eq!(g.read_file("dev", "hello.txt").unwrap().unwrap(), b"v2\n");
    assert!(g.read_file("dev", "stray.tmp").unwrap().is_none());

    // Land v2 onto main -> M1
    let (m1, land_op_id) = match g
        .submit("dev", SubmitOpts::new("land v2").human(true))
        .unwrap()
    {
        SubmitResult::Landed { commit, op_id, .. } => (commit, op_id),
        other => panic!("expected Landed, got {other:?}"),
    };
    assert_eq!(fs::read_to_string(repo.dir.join("hello.txt")).unwrap(), "v2\n");
    assert_eq!(g.main_oid().unwrap(), m1);

    // Instant repo-wide `undo` rolls `main` + live working tree back to M0!
    let undo_op = g.undo().expect("undo land");
    assert_eq!(undo_op.kind, OpKind::Rollback);
    assert_eq!(g.main_oid().unwrap(), m0);
    assert_eq!(fs::read_to_string(repo.dir.join("hello.txt")).unwrap(), "v0\n");

    // Non-destructive history: `restore(land_op_id)` jumps forward back to M1!
    let restore_op = g.restore(&land_op_id).expect("restore land op");
    assert_eq!(restore_op.kind, OpKind::Rollback);
    assert_eq!(g.main_oid().unwrap(), m1);
    assert_eq!(fs::read_to_string(repo.dir.join("hello.txt")).unwrap(), "v2\n");

    // Drop workspace, then verify `restore` even resurrects a dropped workspace from Git history!
    let pre_drop_op = g.oplog(None).unwrap().last().unwrap().id.clone();
    let drop_op = g.drop_workspace("dev").expect("drop");
    assert_eq!(drop_op.kind, OpKind::Drop);
    assert!(g.list().unwrap().is_empty());

    g.restore(&pre_drop_op).expect("resurrect dropped workspace");
    assert_eq!(g.read_file("dev", "hello.txt").unwrap().unwrap(), b"v2\n");
    g.drop_workspace("dev").expect("final drop");
    assert!(g.list().unwrap().is_empty());

    let ops = g.oplog(None).unwrap();
    assert!(ops.len() >= 10);
    assert_eq!(ops.first().unwrap().kind, OpKind::Init);
    assert_eq!(ops.last().unwrap().kind, OpKind::Drop);

    run_git(&repo.dir, &["fsck", "--strict"]);
    assert!(run_git(&repo.dir, &["status", "--porcelain"]).is_empty());
}

// ---------------------------------------------------------------------------
// 6. CLI `--json` End-to-End Integration (Hive Plug-In Surface)
// ---------------------------------------------------------------------------

#[test]
fn cli_json_end_to_end_hive_workflow() {
    let repo = TempRepo::new("cli-json");
    repo.write("README.md", b"# demo\n");
    repo.commit("init");

    let bin = env!("CARGO_BIN_EXE_graft");
    let run_cli = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(bin)
            .arg("--repo")
            .arg(&repo.dir)
            .arg("--json")
            .args(args)
            .output()
            .expect("spawn graft cli");
        assert!(
            out.status.success(),
            "graft {:?} failed: stderr={}\nstdout={}",
            args,
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice(&out.stdout).expect("valid json stdout")
    };

    let init_v = run_cli(&["init", "--check", "test -f README.md"]);
    assert_eq!(init_v["branch"], "main");

    let ws_v = run_cli(&["spawn", "hive-agent-1"]);
    assert_eq!(ws_v["id"], "hive-agent-1");
    let ws_path = PathBuf::from(ws_v["path"].as_str().unwrap());
    fs::write(ws_path.join("feature.txt"), b"built by hive\n").unwrap();

    let status_v = run_cli(&["status", "hive-agent-1"]);
    assert_eq!(status_v["delta"]["added"][0], "feature.txt");

    let diff_v = run_cli(&["diff", "hive-agent-1"]);
    assert!(diff_v["diff"].as_str().unwrap().contains("built by hive"));

    let stats_v = run_cli(&["cow-stats", "hive-agent-1"]);
    assert_eq!(stats_v["workspace"], "hive-agent-1");

    let submit_v = run_cli(&["submit", "hive-agent-1", "-m", "add feature", "--prompt", "Build feature [R1]"]);
    assert_eq!(submit_v["outcome"], "landed");
    assert!(submit_v["trace_id"].as_str().is_some());
    assert_eq!(
        fs::read_to_string(repo.dir.join("feature.txt")).unwrap(),
        "built by hive\n"
    );

    let ops_v = run_cli(&["op", "log", "-n", "5"]);
    assert!(ops_v.as_array().unwrap().len() >= 3);

    let undo_v = run_cli(&["undo"]);
    assert_eq!(undo_v["kind"], "rollback");
    assert!(!repo.dir.join("feature.txt").exists());

    let drop_v = run_cli(&["drop", "hive-agent-1"]);
    assert_eq!(drop_v["kind"], "drop");
}

// ---------------------------------------------------------------------------
// 7. SessionTrace Mechanical Gate: Reject Untraced, Allow `--human` & Push Gate
// ---------------------------------------------------------------------------

fn clear_harness_env(cmd: &mut Command) {
    for k in [
        "GRAFT_TRANSCRIPT",
        "GRAFT_TRACE_ID",
        "ANTIGRAVITY_TRANSCRIPT",
        "ANTIGRAVITY_CONVERSATION_ID",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_BRAIN_DIR",
        "CLAUDE_TRANSCRIPT",
        "CLAUDE_SESSION_ID",
        "CLAUDE_PROJECTS_DIR",
        "CODEX_TRANSCRIPT",
        "CODEX_THREAD_ID",
        "CODEX_SESSIONS_DIR",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("GRAFT_ANTIGRAVITY_DIR", "");
    cmd.env("GRAFT_CLAUDE_DIR", "");
    cmd.env("GRAFT_CODEX_DIR", "");
}

#[test]
fn session_trace_gate_rejects_untraced_allows_human_and_gates_push() {
    let repo = TempRepo::new("trace-gate");
    repo.write("README.md", b"# trace gate\n");
    let m0 = repo.commit("initial pre-graft commit");

    // Set up bare remote for push gate verification.
    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let remote_dir = std::env::temp_dir().join(format!(
        "graft-e2e-remote-gate-{}-{id}.git",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&remote_dir);
    run_git(
        &repo.dir,
        &["init", "--bare", remote_dir.to_str().unwrap()],
    );
    run_git(
        &repo.dir,
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
    );
    run_git(&repo.dir, &["push", "-u", "origin", "main"]);

    let bin = env!("CARGO_BIN_EXE_graft");
    let run_isolated = |args: &[&str], extra_envs: &[(&str, &str)]| -> std::process::Output {
        let mut c = Command::new(bin);
        c.arg("--repo").arg(&repo.dir).arg("--json").args(args);
        clear_harness_env(&mut c);
        for (k, v) in extra_envs {
            c.env(k, v);
        }
        c.output().expect("run graft cli")
    };

    let init_out = run_isolated(&["init"], &[]);
    assert!(init_out.status.success());

    let sp_out = run_isolated(&["spawn", "untraced-agent"], &[]);
    assert!(sp_out.status.success());
    let ws: serde_json::Value = serde_json::from_slice(&sp_out.stdout).unwrap();
    let ws_path = PathBuf::from(ws["path"].as_str().unwrap());
    fs::write(ws_path.join("hack.txt"), b"no trace\n").unwrap();

    // Agent submit without transcript/trace or --human MUST fail with exit code 4 & trace_required!
    let rej = run_isolated(&["submit", "untraced-agent", "-m", "untraced change"], &[]);
    assert_eq!(rej.status.code(), Some(4));
    let rej_json: serde_json::Value = serde_json::from_slice(&rej.stdout).unwrap();
    assert_eq!(rej_json["outcome"], "trace_required");
    assert_eq!(run_git(&repo.dir, &["rev-parse", "main"]), m0);

    // `graft commit` without transcript or --human MUST also fail!
    repo.write("manual.txt", b"hand edit\n");
    run_git(&repo.dir, &["add", "manual.txt"]);
    let bad_commit = run_isolated(&["commit", "-m", "untraced direct commit"], &[]);
    assert!(!bad_commit.status.success());

    // Explicit `--human` succeeds for hand-written commits and stamps `Graft-Origin: human`.
    let ok_human = run_isolated(&["commit", "-m", "hand-written change", "--human"], &[]);
    assert!(
        ok_human.status.success(),
        "human commit failed: {}",
        String::from_utf8_lossy(&ok_human.stderr)
    );
    let hc_json: serde_json::Value = serde_json::from_slice(&ok_human.stdout).unwrap();
    assert_eq!(hc_json["origin"], "human");

    // Raw untraced `git commit` bypasses CLI, so `graft push` MUST reject it!
    repo.write("bypass.txt", b"raw git commit\n");
    let raw_oid = repo.commit("raw untraced commit");
    let bad_push = run_isolated(&["push"], &[]);
    assert!(
        !bad_push.status.success(),
        "push gate must reject untraced commit {raw_oid}"
    );

    // Reset past the raw untraced commit, then push the valid `--human` commit cleanly!
    run_git(&repo.dir, &["reset", "--hard", "HEAD~1"]);
    let ok_push = run_isolated(&["push"], &[]);
    assert!(
        ok_push.status.success(),
        "push failed: {}",
        String::from_utf8_lossy(&ok_push.stderr)
    );
    let push_json: serde_json::Value = serde_json::from_slice(&ok_push.stdout).unwrap();
    assert_eq!(push_json["verification"]["ok"], true);

    let _ = fs::remove_dir_all(&remote_dir);
}

// ---------------------------------------------------------------------------
// 8. Automatic Adapters (Antigravity, Claude Code, Codex), Scrubbing & Blame
// ---------------------------------------------------------------------------

#[test]
fn session_trace_adapters_scrubbing_and_blame_why() {
    let repo = TempRepo::new("trace-adapters");
    run_git(&repo.dir, &["config", "user.name", "Evan Liu"]);
    run_git(
        &repo.dir,
        &["config", "user.email", "173673706+evan1liu@users.noreply.github.com"],
    );
    repo.write("src/lib.rs", b"pub fn base() -> i32 { 1 }\n");
    repo.commit("base");

    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let harness_root = std::env::temp_dir().join(format!(
        "graft-e2e-harnesses-{}-{id}",
        std::process::id()
    ));
    let agy_dir = harness_root.join("agy");
    let claude_dir = harness_root.join("claude");
    let codex_dir = harness_root.join("codex");
    fs::create_dir_all(&agy_dir).unwrap();
    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(&codex_dir).unwrap();

    let repo_canon = fs::canonicalize(&repo.dir).unwrap();
    let repo_str = repo_canon.to_string_lossy().into_owned();

    let bin = env!("CARGO_BIN_EXE_graft");
    let run_with_roots = |args: &[&str], active_harness: &str| -> serde_json::Value {
        let mut c = Command::new(bin);
        c.arg("--repo").arg(&repo.dir).arg("--json").args(args);
        clear_harness_env(&mut c);
        match active_harness {
            "antigravity" => {
                c.env("GRAFT_ANTIGRAVITY_DIR", &agy_dir);
            }
            "claude" => {
                c.env("GRAFT_CLAUDE_DIR", &claude_dir);
            }
            "codex" => {
                c.env("GRAFT_CODEX_DIR", &codex_dir);
            }
            _ => {}
        }
        let out = c.output().expect("spawn graft");
        assert!(
            out.status.success(),
            "graft {:?} failed: stderr={}\nstdout={}",
            args,
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice(&out.stdout).expect("valid json")
    };

    run_with_roots(&["init", "--check", "test -f src/lib.rs"], "none");

    // 1. Antigravity automatic discovery + intense secret/PII/home scrubbing
    let agy_conv = agy_dir.join("conv-abc").join(".system_generated").join("logs");
    fs::create_dir_all(&agy_conv).unwrap();
    let agy_lines = [
        serde_json::json!({
            "step_index": 0,
            "source": "USER",
            "type": "USER_INPUT",
            "created_at": "2026-12-13T01:00:00Z",
            "content": format!(
                "Implement auth check [R12] [R42] in {repo_str}/src/auth.rs. Secrets: sk-proj-secret1234567890abcdef ghp_abcdef1234567890abcdef Authorization: Bearer my_secret_bearer_token_99 API_KEY=dotenv_secret_val alice@personal.com +1-415-555-0192 4532-0151-1283-0366 /Users/secretdev/.ssh/id_rsa -----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"
            )
        }),
        serde_json::json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-13T01:00:05Z",
            "model": "gemini-4-hydrogen-tiered-xhigh",
            "thinking": "Checked [R12] and added auth guard.",
            "tool_calls": [{"name": "write_file", "args": {"Path": format!("{repo_str}/src/auth.rs")}}]
        }),
    ];
    fs::write(
        agy_conv.join("transcript.jsonl"),
        agy_lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    run_with_roots(&["spawn", "w-agy"], "antigravity");
    let w_agy_path = repo.dir.join(".graft/ws/w-agy");
    fs::write(
        w_agy_path.join("src/auth.rs"),
        b"pub fn auth_ok(tok: &str) -> bool {\n    !tok.is_empty()\n}\n",
    )
    .unwrap();
    let sub_agy = run_with_roots(&["submit", "w-agy", "-m", "add auth guard"], "antigravity");
    assert_eq!(sub_agy["outcome"], "landed");
    let agy_tid = sub_agy["trace_id"].as_str().unwrap().to_string();

    // Verify stored SessionTrace blob has contributor attribution & ZERO leaked secrets/PII/home paths!
    let show_agy = run_with_roots(&["trace", "show", &agy_tid], "antigravity");
    let show_str = show_agy.to_string();
    assert_eq!(show_agy["trace"]["contributor"]["author_name"], "Evan Liu");
    assert_eq!(show_agy["trace"]["contributor"]["author_handle"], "evan1liu");
    assert_eq!(show_agy["trace"]["contributor"]["harness"], "antigravity");
    assert_eq!(show_agy["trace"]["contributor"]["model"], "gemini-4-hydrogen-tiered-xhigh");
    assert_eq!(show_agy["trace"]["verification"]["outcome"], "passed");
    assert!(!show_str.contains("sk-proj-"));
    assert!(!show_str.contains("ghp_abcdef"));
    assert!(!show_str.contains("my_secret_bearer_token_99"));
    assert!(!show_str.contains("dotenv_secret_val"));
    assert!(!show_str.contains("alice@personal.com"));
    assert!(!show_str.contains("555-0192"));
    assert!(!show_str.contains("4532-0151-1283-0366"));
    assert!(!show_str.contains("OPENSSH PRIVATE KEY"));
    assert!(!show_str.contains("/Users/"));

    // Verify `graft blame --why src/auth.rs:2` returns author, prompt, cited rules, verification, trace link!
    let blame_agy = run_with_roots(&["blame", "--why", "src/auth.rs:2"], "antigravity");
    assert_eq!(blame_agy["author_name"], "Evan Liu");
    assert_eq!(blame_agy["author_handle"], "evan1liu");
    assert_eq!(blame_agy["harness"], "antigravity");
    assert_eq!(blame_agy["model"], "gemini-4-hydrogen-tiered-xhigh");
    assert_eq!(blame_agy["origin"], "agent_traced");
    assert_eq!(blame_agy["cited_rules"], serde_json::json!(["R12", "R42"]));
    assert_eq!(blame_agy["verification"]["outcome"], "passed");
    assert_eq!(blame_agy["trace_id"], agy_tid);
    assert!(blame_agy["prompt"].as_str().unwrap().contains("Implement auth check"));

    // 2. Claude Code automatic discovery
    let claude_proj = claude_dir.join("proj-1");
    fs::create_dir_all(&claude_proj).unwrap();
    let claude_lines = [
        serde_json::json!({
            "type": "user",
            "sessionId": "claude-sess-1",
            "cwd": repo_str,
            "timestamp": "2026-12-13T01:10:00Z",
            "message": {"role": "user", "content": "Add rate limiter [R77]"}
        }),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "claude-sess-1",
            "cwd": repo_str,
            "timestamp": "2026-12-13T01:10:08Z",
            "message": {
                "role": "assistant",
                "model": "claude-opus-4-6",
                "content": [
                    {"type": "text", "text": "Writing src/ratelimit.rs per [R77]."},
                    {"type": "tool_use", "name": "Write", "input": {"file_path": format!("{repo_str}/src/ratelimit.rs")}}
                ]
            }
        }),
    ];
    fs::write(
        claude_proj.join("claude-sess-1.jsonl"),
        claude_lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    run_with_roots(&["spawn", "w-claude"], "claude");
    fs::write(
        repo.dir.join(".graft/ws/w-claude/src/ratelimit.rs"),
        b"pub fn allow() -> bool { true }\n",
    )
    .unwrap();
    let sub_claude = run_with_roots(&["submit", "w-claude", "-m", "add rate limiter"], "claude");
    assert_eq!(sub_claude["outcome"], "landed");
    let blame_claude = run_with_roots(&["blame", "--why", "src/ratelimit.rs:1"], "claude");
    assert_eq!(blame_claude["harness"], "claude-code");
    assert_eq!(blame_claude["model"], "claude-opus-4-6");
    assert_eq!(blame_claude["cited_rules"], serde_json::json!(["R77"]));

    // 3. Codex automatic discovery
    let codex_day = codex_dir.join("2026").join("12").join("13");
    fs::create_dir_all(&codex_day).unwrap();
    let codex_lines = [
        serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-12-13T01:20:00Z",
            "payload": {"id": "codex-thread-1", "cwd": repo_str}
        }),
        serde_json::json!({
            "type": "turn_context",
            "timestamp": "2026-12-13T01:20:01Z",
            "payload": {"model": "gpt-5.3-codex", "cwd": repo_str}
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-12-13T01:20:02Z",
            "payload": {"role": "user", "content": [{"type": "input_text", "text": "Add health endpoint [R99]"}]}
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-12-13T01:20:05Z",
            "payload": {"type": "function_call", "name": "write_file", "arguments": serde_json::json!({"path": "src/health.rs"}).to_string()}
        }),
    ];
    fs::write(
        codex_day.join("rollout-codex-1.jsonl"),
        codex_lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    run_with_roots(&["spawn", "w-codex"], "codex");
    fs::write(
        repo.dir.join(".graft/ws/w-codex/src/health.rs"),
        b"pub fn healthy() -> bool { true }\n",
    )
    .unwrap();
    let sub_codex = run_with_roots(&["submit", "w-codex", "-m", "add health check"], "codex");
    assert_eq!(sub_codex["outcome"], "landed");
    let blame_codex = run_with_roots(&["blame", "--why", "src/health.rs:1"], "codex");
    assert_eq!(blame_codex["harness"], "codex");
    assert_eq!(blame_codex["model"], "gpt-5.3-codex");
    assert_eq!(blame_codex["cited_rules"], serde_json::json!(["R99"]));

    // Git fsck must pass cleanly with all SessionTrace blobs reachable via `refs/graft/traces`!
    run_git(&repo.dir, &["fsck", "--strict"]);
    let _ = fs::remove_dir_all(&harness_root);
}

// ---------------------------------------------------------------------------
// 9. Historical Backfill & Non-Blocking Pre-Trace History
// ---------------------------------------------------------------------------

#[test]
fn session_trace_backfill_matches_history_without_blocking_legacy() {
    let repo = TempRepo::new("trace-backfill");
    repo.write("legacy.txt", b"old code before transcripts\n");
    repo.commit("legacy untraced commit");

    // Pre-graft commit whose touched file + timestamp match a local Codex session.
    repo.write("src/legacy_feat.rs", b"pub fn feat() -> bool { true }\n");
    let feat_oid = repo.commit("historical feature commit");
    let commit_secs: u64 = run_git(&repo.dir, &["log", "-1", "--format=%ct", &feat_oid])
        .parse()
        .unwrap();
    let ts_iso = graft::trace::format_iso8601_ms(commit_secs * 1000);

    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let codex_dir = std::env::temp_dir().join(format!(
        "graft-e2e-backfill-codex-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&codex_dir).unwrap();
    let repo_str = fs::canonicalize(&repo.dir).unwrap().to_string_lossy().into_owned();
    let codex_lines = [
        serde_json::json!({
            "type": "session_meta",
            "timestamp": ts_iso,
            "payload": {"id": "hist-codex-1", "cwd": repo_str}
        }),
        serde_json::json!({
            "type": "turn_context",
            "timestamp": ts_iso,
            "payload": {"model": "gpt-5.3-codex", "cwd": repo_str}
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": ts_iso,
            "payload": {"role": "user", "content": [{"type": "input_text", "text": "Build historical feature [R8]"}]}
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": ts_iso,
            "payload": {"type": "function_call", "name": "write_file", "arguments": "{\"path\":\"src/legacy_feat.rs\"}"}
        }),
    ];
    fs::write(
        codex_dir.join("rollout-hist.jsonl"),
        codex_lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_graft");
    let run_cli = |args: &[&str]| -> serde_json::Value {
        let mut c = Command::new(bin);
        c.arg("--repo").arg(&repo.dir).arg("--json").args(args);
        clear_harness_env(&mut c);
        c.env("GRAFT_CODEX_DIR", &codex_dir);
        let out = c.output().expect("spawn graft");
        assert!(
            out.status.success(),
            "graft {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("valid json")
    };

    run_cli(&["init"]);
    let bf = run_cli(&["trace", "backfill"]);
    assert_eq!(bf["matched"], 1);
    assert_eq!(bf["unmatched"], 1);
    assert_eq!(bf["matches"][0]["commit"], feat_oid);

    // SHA history was NOT rewritten, yet `blame --why` works for the backfilled commit!
    assert_eq!(run_git(&repo.dir, &["rev-parse", "HEAD"]), feat_oid);
    let blame_hist = run_cli(&["blame", "--why", "src/legacy_feat.rs:1"]);
    assert_eq!(blame_hist["origin"], "backfilled");
    assert_eq!(blame_hist["harness"], "codex");
    assert_eq!(blame_hist["cited_rules"], serde_json::json!(["R8"]));

    // Pre-cutoff unmatched commit does NOT block `trace verify`!
    let verify = run_cli(&["trace", "verify"]);
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["violations"], 0);

    run_git(&repo.dir, &["fsck", "--strict"]);
    let _ = fs::remove_dir_all(&codex_dir);
}
