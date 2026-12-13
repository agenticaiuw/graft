//! Minimal Graft CLI with `--json` output on every command for Hive & agent harnesses.

use graft::{Backend, Graft, RebaseResult, SubmitOpts, SubmitResult};
use serde_json::json;
use std::env;
use std::path::PathBuf;
use std::process;

const USAGE: &str = "\
graft — agent-native CoW VCS & atomic staging gate

USAGE:
  graft [--repo <path>] [--json] <command> [args...]

COMMANDS:
  init [--branch <name>] [--backend <auto|apfs|overlayfs|reflink|delta|copy>] [--check <cmd>]...
  spawn <id> [--backend <auto|apfs|overlayfs|reflink|delta|copy>]
  ls
  status <id>
  diff <id>
  snapshot <id> [-m <msg>]
  rebase <id>
  submit <id> -m <msg> [--actor <name>] [--check <cmd>]... [--keep]
  op [log] [-n <limit>]
  undo [--ws <id>]
  restore <op_id>
  cow-stats <id>
  drop <id>
";

fn main() {
    if let Err(e) = run() {
        eprintln!("graft: {e}");
        process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    if raw_args.is_empty() || raw_args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return Ok(());
    }

    let mut repo_path = env::current_dir().map_err(|e| format!("cwd: {e}"))?;
    let mut json_mode = false;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "--repo" => {
                let val = raw_args
                    .get(i + 1)
                    .ok_or("missing value for --repo")?;
                repo_path = PathBuf::from(val);
                i += 2;
            }
            _ => {
                rest.push(raw_args[i].clone());
                i += 1;
            }
        }
    }

    let cmd = rest.first().map(String::as_str).ok_or("missing command")?;
    let args = &rest[1..];

    match cmd {
        "init" => {
            let mut branch = None;
            let mut backend = Backend::Auto;
            let mut checks = Vec::new();
            let mut j = 0;
            while j < args.len() {
                match args[j].as_str() {
                    "--branch" | "-b" => {
                        branch = Some(next_val(args, &mut j, "--branch")?);
                    }
                    "--backend" => {
                        backend = Backend::parse(&next_val(args, &mut j, "--backend")?)?;
                    }
                    "--check" | "-c" => {
                        checks.push(next_val(args, &mut j, "--check")?);
                    }
                    other => return Err(format!("unknown init flag: {other}")),
                }
            }
            let g = Graft::init(&repo_path, branch, backend, checks)?;
            let main = g.main_oid()?;
            if json_mode {
                emit_json(&json!({
                    "repo": g.repo,
                    "branch": g.config.branch,
                    "main": main,
                    "default_backend": g.config.default_backend,
                    "default_checks": g.config.default_checks,
                }));
            } else {
                println!(
                    "Initialized graft in {} (branch={}, main={})",
                    g.repo.display(),
                    g.config.branch,
                    short(&main)
                );
            }
        }

        "spawn" => {
            let id = args.first().ok_or("usage: graft spawn <id> [--backend <kind>]")?;
            let mut backend = None;
            let mut j = 1;
            while j < args.len() {
                match args[j].as_str() {
                    "--backend" => {
                        backend = Some(Backend::parse(&next_val(args, &mut j, "--backend")?)?);
                    }
                    other => return Err(format!("unknown spawn flag: {other}")),
                }
            }
            let g = Graft::open(&repo_path)?;
            let ws = g.spawn(id, backend)?;
            if json_mode {
                emit_json(&ws);
            } else {
                println!(
                    "{}\t{}\t{}\t{}",
                    ws.id,
                    ws.backend.as_str(),
                    short(&ws.base_oid),
                    ws.path.display()
                );
            }
        }

        "ls" | "list" => {
            let g = Graft::open(&repo_path)?;
            let list = g.list()?;
            if json_mode {
                emit_json(&list);
            } else if list.is_empty() {
                println!("(no workspaces)");
            } else {
                for ws in list {
                    println!(
                        "{}\t{:?}\t{}\tbase={}\thead={}\t{}",
                        ws.id,
                        ws.status,
                        ws.backend.as_str(),
                        short(&ws.base_oid),
                        short(&ws.head_oid),
                        ws.path.display()
                    );
                }
            }
        }

        "status" => {
            let id = args.first().ok_or("usage: graft status <id>")?;
            let g = Graft::open(&repo_path)?;
            let st = g.status(id)?;
            if json_mode {
                emit_json(&st);
            } else {
                println!(
                    "workspace={} backend={} base={} head={} main={} behind={}",
                    st.workspace.id,
                    st.workspace.backend.as_str(),
                    short(&st.workspace.base_oid),
                    short(&st.snapshot_oid),
                    short(&st.main_oid),
                    st.behind_main
                );
                for p in &st.delta.added {
                    println!("  A {p}");
                }
                for p in &st.delta.modified {
                    println!("  M {p}");
                }
                for p in &st.delta.deleted {
                    println!("  D {p}");
                }
            }
        }

        "diff" => {
            let id = args.first().ok_or("usage: graft diff <id>")?;
            let g = Graft::open(&repo_path)?;
            let patch = g.diff(id)?;
            if json_mode {
                emit_json(&json!({ "workspace": id, "diff": patch }));
            } else {
                print!("{patch}");
            }
        }

        "snapshot" => {
            let id = args.first().ok_or("usage: graft snapshot <id> [-m <msg>]")?;
            let mut msg = None;
            let mut j = 1;
            while j < args.len() {
                match args[j].as_str() {
                    "-m" | "--message" => msg = Some(next_val(args, &mut j, "-m")?),
                    other => return Err(format!("unknown snapshot flag: {other}")),
                }
            }
            let g = Graft::open(&repo_path)?;
            let (ws, changed) = g.snapshot(id, msg.as_deref())?;
            if json_mode {
                emit_json(&json!({ "workspace": ws, "changed": changed }));
            } else {
                println!(
                    "snapshot {} -> {} (changed={changed})",
                    ws.id,
                    short(&ws.head_oid)
                );
            }
        }

        "rebase" => {
            let id = args.first().ok_or("usage: graft rebase <id>")?;
            let g = Graft::open(&repo_path)?;
            let res = g.rebase(id)?;
            if json_mode {
                emit_json(&res);
            } else {
                match &res {
                    RebaseResult::UpToDate { base } => println!("up-to-date at {}", short(base)),
                    RebaseResult::Rebased {
                        old_base,
                        new_base,
                        new_head,
                        op_id,
                    } => println!(
                        "rebased {} -> {} (head={}, op={op_id})",
                        short(old_base),
                        short(new_base),
                        short(new_head)
                    ),
                    RebaseResult::Conflict { files, .. } => {
                        eprintln!("conflict in: {}", files.join(", "));
                        process::exit(2);
                    }
                }
            }
            if matches!(res, RebaseResult::Conflict { .. }) {
                process::exit(2);
            }
        }

        "submit" => {
            let id = args
                .first()
                .ok_or("usage: graft submit <id> -m <msg> [--check <cmd>]... [--keep]")?;
            let mut msg = None;
            let mut actor = None;
            let mut checks = Vec::new();
            let mut keep = false;
            let mut j = 1;
            while j < args.len() {
                match args[j].as_str() {
                    "-m" | "--message" => msg = Some(next_val(args, &mut j, "-m")?),
                    "--actor" => actor = Some(next_val(args, &mut j, "--actor")?),
                    "--check" | "-c" => checks.push(next_val(args, &mut j, "--check")?),
                    "--keep" => {
                        keep = true;
                        j += 1;
                    }
                    other => return Err(format!("unknown submit flag: {other}")),
                }
            }
            let message = msg.ok_or("submit requires -m <message>")?;
            let mut opts = SubmitOpts::new(message).checks(checks).keep_workspace(keep);
            if let Some(a) = actor {
                opts = opts.actor(a);
            }
            let g = Graft::open(&repo_path)?;
            let res = g.submit(id, opts)?;
            let exit_code = match &res {
                SubmitResult::Landed { .. } | SubmitResult::NoChanges { .. } => 0,
                SubmitResult::Conflict { .. } => 2,
                SubmitResult::CheckFailed { .. } => 3,
            };
            if json_mode {
                emit_json(&res);
            } else {
                match &res {
                    SubmitResult::Landed {
                        commit,
                        rebased,
                        attempts,
                        op_id,
                        ..
                    } => println!(
                        "landed {} (rebased={rebased}, attempts={attempts}, op={op_id})",
                        short(commit)
                    ),
                    SubmitResult::NoChanges { main } => {
                        println!("no changes (main={})", short(main))
                    }
                    SubmitResult::Conflict { files, op_id, .. } => {
                        eprintln!("conflict (op={op_id}): {}", files.join(", "))
                    }
                    SubmitResult::CheckFailed { failed, op_id, .. } => {
                        eprintln!(
                            "check failed (exit {}, op={op_id}): {}\n{}",
                            failed.code, failed.command, failed.stderr
                        )
                    }
                }
            }
            if exit_code != 0 {
                process::exit(exit_code);
            }
        }

        "op" => {
            let mut limit = None;
            let mut j = 0;
            if args.first().map(String::as_str) == Some("log") {
                j = 1;
            }
            while j < args.len() {
                match args[j].as_str() {
                    "-n" | "--limit" => {
                        let v = next_val(args, &mut j, "-n")?;
                        limit = Some(v.parse::<usize>().map_err(|_| format!("invalid limit: {v}"))?);
                    }
                    other => return Err(format!("unknown op flag: {other}")),
                }
            }
            let g = Graft::open(&repo_path)?;
            let ops = g.oplog(limit)?;
            if json_mode {
                emit_json(&ops);
            } else {
                for op in ops.iter().rev() {
                    println!(
                        "{}\t{:?}\tactor={}\tmain={}\t{}",
                        op.id,
                        op.kind,
                        op.actor,
                        short(&op.main_after),
                        op.summary
                    );
                }
            }
        }

        "undo" => {
            let mut ws_id = None;
            let mut j = 0;
            while j < args.len() {
                match args[j].as_str() {
                    "--ws" => ws_id = Some(next_val(args, &mut j, "--ws")?),
                    other => return Err(format!("unknown undo flag: {other}")),
                }
            }
            let g = Graft::open(&repo_path)?;
            let op = match ws_id {
                Some(id) => g.undo_workspace(&id)?,
                None => g.undo()?,
            };
            if json_mode {
                emit_json(&op);
            } else {
                println!("{}\t{}", op.id, op.summary);
            }
        }

        "restore" => {
            let op_id = args.first().ok_or("usage: graft restore <op_id>")?;
            let g = Graft::open(&repo_path)?;
            let op = g.restore(op_id)?;
            if json_mode {
                emit_json(&op);
            } else {
                println!("{}\t{}", op.id, op.summary);
            }
        }

        "cow-stats" => {
            let id = args.first().ok_or("usage: graft cow-stats <id>")?;
            let g = Graft::open(&repo_path)?;
            let stats = g.cow_stats(id)?;
            if json_mode {
                emit_json(&stats);
            } else {
                println!(
                    "ws={} backend={} files={}/{} shared logical={}B private={}B shared={}B",
                    stats.workspace,
                    stats.backend.as_str(),
                    stats.files_shared,
                    stats.files_total,
                    stats.logical_bytes,
                    stats.private_bytes,
                    stats.shared_bytes
                );
            }
        }

        "drop" => {
            let id = args.first().ok_or("usage: graft drop <id>")?;
            let g = Graft::open(&repo_path)?;
            let op = g.drop_workspace(id)?;
            if json_mode {
                emit_json(&op);
            } else {
                println!("{}\t{}", op.id, op.summary);
            }
        }

        other => return Err(format!("unknown command `{other}` (run `graft --help`)")),
    }

    Ok(())
}

fn next_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    let val = args
        .get(*idx + 1)
        .ok_or_else(|| format!("missing value for {flag}"))?
        .clone();
    *idx += 2;
    Ok(val)
}

fn emit_json<T: serde::Serialize>(val: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".to_string())
    );
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(8)]
}
