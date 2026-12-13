//! Minimal Graft CLI with `--json` output on every command for Hive & agent harnesses.

use graft::{Backend, CommitOpts, Graft, RebaseResult, SnapshotOpts, SubmitOpts, SubmitResult};
use serde_json::json;
use std::env;
use std::path::PathBuf;
use std::process;

const USAGE: &str = "\
graft — agent-native CoW VCS, SessionTrace provenance & atomic staging gate

USAGE:
  graft [--repo <path>] [--json] <command> [args...]

COMMANDS:
  init [--branch <name>] [--backend <auto|apfs|overlayfs|reflink|delta|copy>] [--check <cmd>]... [--no-require-trace] [--hooks]
  spawn <id> [--backend <auto|apfs|overlayfs|reflink|delta|copy>]
  ls
  status <id>
  diff <id>
  snapshot <id> [-m <msg>] [--human] [--trace <id>] [--transcript <path>] [--require-trace]
  rebase <id>
  submit <id> -m <msg> [--actor <name>] [--check <cmd>]... [--keep] [--human] [--trace <id>] [--transcript <path>]
  commit -m <msg> [-a|--all] [--human] [--trace <id>] [--transcript <path>]
  push [<remote>] [<refspec>]
  blame --why <file>:<line>
  trace <show <id> | verify [<range>] | backfill [--limit <n>] [--dry-run]>
  install-hooks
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
            let mut no_require_trace = false;
            let mut hooks = false;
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
                    "--no-require-trace" => {
                        no_require_trace = true;
                        j += 1;
                    }
                    "--hooks" => {
                        hooks = true;
                        j += 1;
                    }
                    other => return Err(format!("unknown init flag: {other}")),
                }
            }
            let mut g = Graft::init(&repo_path, branch, backend, checks)?;
            if no_require_trace {
                g.set_require_trace(false)?;
            }
            if hooks {
                g.install_hooks()?;
            }
            let main = g.main_oid()?;
            if json_mode {
                emit_json(&json!({
                    "repo": g.repo,
                    "branch": g.config.branch,
                    "main": main,
                    "default_backend": g.config.default_backend,
                    "default_checks": g.config.default_checks,
                    "require_trace": g.config.require_trace,
                    "trace_cutoff_oid": g.config.trace_cutoff_oid,
                }));
            } else {
                println!(
                    "Initialized graft in {} (branch={}, main={}, require_trace={})",
                    g.repo.display(),
                    g.config.branch,
                    short(&main),
                    g.config.require_trace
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
            let id = args.first().ok_or("usage: graft snapshot <id> [-m <msg>] [--human] [--trace <id>] [--transcript <path>]")?;
            let mut sopts = SnapshotOpts::default();
            let mut j = 1;
            while j < args.len() {
                match args[j].as_str() {
                    "-m" | "--message" => sopts.message = Some(next_val(args, &mut j, "-m")?),
                    "--human" => {
                        sopts.human = true;
                        j += 1;
                    }
                    "--require-trace" => {
                        sopts.require_trace = true;
                        j += 1;
                    }
                    "--trace" => sopts.trace_id = Some(next_val(args, &mut j, "--trace")?),
                    "--transcript" => {
                        sopts.transcript = Some(PathBuf::from(next_val(args, &mut j, "--transcript")?));
                    }
                    "--harness" => sopts.harness = Some(next_val(args, &mut j, "--harness")?),
                    "--model" => sopts.model = Some(next_val(args, &mut j, "--model")?),
                    "--prompt" => sopts.prompt = Some(next_val(args, &mut j, "--prompt")?),
                    other => return Err(format!("unknown snapshot flag: {other}")),
                }
            }
            let g = Graft::open(&repo_path)?;
            let (ws, changed) = g.snapshot_with_opts(id, sopts)?;
            if json_mode {
                emit_json(&json!({ "workspace": ws, "changed": changed }));
            } else {
                println!(
                    "snapshot {} -> {} (changed={changed}, trace={})",
                    ws.id,
                    short(&ws.head_oid),
                    ws.last_trace_id.as_deref().map(short).unwrap_or("-")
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
                .ok_or("usage: graft submit <id> -m <msg> [--check <cmd>]... [--keep] [--human | --trace <id> | --transcript <path>]")?;
            let mut msg = None;
            let mut actor = None;
            let mut checks = Vec::new();
            let mut keep = false;
            let mut human = false;
            let mut trace_id = None;
            let mut transcript = None;
            let mut harness = None;
            let mut model = None;
            let mut prompt = None;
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
                    "--human" => {
                        human = true;
                        j += 1;
                    }
                    "--trace" => trace_id = Some(next_val(args, &mut j, "--trace")?),
                    "--transcript" => {
                        transcript = Some(PathBuf::from(next_val(args, &mut j, "--transcript")?));
                    }
                    "--harness" => harness = Some(next_val(args, &mut j, "--harness")?),
                    "--model" => model = Some(next_val(args, &mut j, "--model")?),
                    "--prompt" => prompt = Some(next_val(args, &mut j, "--prompt")?),
                    other => return Err(format!("unknown submit flag: {other}")),
                }
            }
            let message = msg.ok_or("submit requires -m <message>")?;
            let mut opts = SubmitOpts::new(message)
                .checks(checks)
                .keep_workspace(keep)
                .human(human);
            if let Some(a) = actor {
                opts = opts.actor(a);
            }
            if let Some(tid) = trace_id {
                opts = opts.trace_id(tid);
            }
            if let Some(tp) = transcript {
                opts = opts.transcript(tp);
            }
            if let Some(h) = harness {
                opts = opts.harness(h);
            }
            if let Some(m) = model {
                opts = opts.model(m);
            }
            if let Some(p) = prompt {
                opts = opts.prompt(p);
            }
            let g = Graft::open(&repo_path)?;
            let res = g.submit(id, opts)?;
            let exit_code = match &res {
                SubmitResult::Landed { .. } | SubmitResult::NoChanges { .. } => 0,
                SubmitResult::Conflict { .. } => 2,
                SubmitResult::CheckFailed { .. } => 3,
                SubmitResult::TraceRequired { .. } => 4,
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
                        trace_id,
                        ..
                    } => println!(
                        "landed {} (rebased={rebased}, attempts={attempts}, op={op_id}, trace={})",
                        short(commit),
                        trace_id.as_deref().map(short).unwrap_or("human")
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
                    SubmitResult::TraceRequired { reason, op_id } => {
                        eprintln!("trace required (op={op_id}): {reason}")
                    }
                }
            }
            if exit_code != 0 {
                process::exit(exit_code);
            }
        }

        "commit" => {
            let mut copts = CommitOpts::default();
            let mut j = 0;
            while j < args.len() {
                match args[j].as_str() {
                    "-m" | "--message" => copts.message = next_val(args, &mut j, "-m")?,
                    "-a" | "--all" => {
                        copts.stage_all = true;
                        j += 1;
                    }
                    "--human" => {
                        copts.human = true;
                        j += 1;
                    }
                    "--trace" => copts.trace_id = Some(next_val(args, &mut j, "--trace")?),
                    "--transcript" => {
                        copts.transcript = Some(PathBuf::from(next_val(args, &mut j, "--transcript")?));
                    }
                    "--harness" => copts.harness = Some(next_val(args, &mut j, "--harness")?),
                    "--model" => copts.model = Some(next_val(args, &mut j, "--model")?),
                    "--prompt" => copts.prompt = Some(next_val(args, &mut j, "--prompt")?),
                    other => return Err(format!("unknown commit flag: {other}")),
                }
            }
            if copts.message.is_empty() {
                return Err("usage: graft commit -m <msg> [-a|--all] [--human | --trace <id> | --transcript <path>]".to_string());
            }
            let g = Graft::open(&repo_path)?;
            let res = g.commit(copts)?;
            if json_mode {
                emit_json(&res);
            } else {
                println!(
                    "committed {} (origin={}, trace={})",
                    short(&res.commit),
                    res.origin,
                    res.trace_id.as_deref().map(short).unwrap_or("-")
                );
            }
        }

        "push" => {
            let remote = args.first().map(String::as_str);
            let refspec = args.get(1).map(String::as_str);
            let g = Graft::open(&repo_path)?;
            let res = g.push(remote, refspec)?;
            if json_mode {
                emit_json(&res);
            } else {
                println!(
                    "pushed {} -> {} (verified {} commits)",
                    res.pushed_refs.join(", "),
                    res.remote,
                    res.verification.checked
                );
            }
        }

        "blame" => {
            let mut target = None;
            let mut j = 0;
            while j < args.len() {
                match args[j].as_str() {
                    "--why" => j += 1,
                    other if other.starts_with('-') => {
                        return Err(format!("unknown blame flag: {other}"));
                    }
                    other => {
                        target = Some(other.to_string());
                        j += 1;
                    }
                }
            }
            let spec = target.ok_or("usage: graft blame --why <file>:<line>")?;
            let g = Graft::open(&repo_path)?;
            let res = g.blame_why(&spec)?;
            if json_mode {
                emit_json(&res);
            } else {
                println!("{}:{}  {}", res.file, res.line, res.code);
                println!(
                    "author:  {} (@{})",
                    res.author_name, res.author_handle
                );
                if let (Some(h), Some(m)) = (&res.harness, &res.model) {
                    println!("agent:   {} ({})", h, m);
                }
                println!("time:    {}", res.timestamp);
                println!("commit:  {} {}", short(&res.commit), res.commit_summary);
                println!("origin:  {}", res.origin);
                if let Some(ref p) = res.prompt {
                    println!("prompt:  {}", p.lines().next().unwrap_or(""));
                }
                if !res.cited_rules.is_empty() {
                    println!("rules:   {}", res.cited_rules.join(", "));
                }
                println!(
                    "verify:  {} ({} checks)",
                    res.verification.outcome.as_str(),
                    res.verification.checks.len()
                );
                if let Some(ref tid) = res.trace_id {
                    println!(
                        "trace:   {} ({})",
                        tid,
                        res.trace_ref.as_deref().unwrap_or(tid)
                    );
                }
            }
        }

        "trace" => {
            let sub = args.first().map(String::as_str).ok_or(
                "usage: graft trace <show <id> | verify [<range>] | backfill [--limit <n>] [--dry-run]>",
            )?;
            let rest_args = &args[1..];
            let g = Graft::open(&repo_path)?;
            match sub {
                "show" => {
                    let tid = rest_args
                        .first()
                        .ok_or("usage: graft trace show <trace_id>")?;
                    let stored = g.trace_show(tid)?;
                    if json_mode {
                        emit_json(&stored);
                    } else {
                        println!(
                            "trace={} ref={} author={} (@{}) harness={} model={}",
                            stored.trace_id,
                            stored.trace_ref,
                            stored.trace.contributor.author_name,
                            stored.trace.contributor.author_handle,
                            stored.trace.contributor.harness,
                            stored.trace.contributor.model
                        );
                        println!("summary: {}", stored.trace.summary);
                        if !stored.trace.cited_rules.is_empty() {
                            println!("rules:   {}", stored.trace.cited_rules.join(", "));
                        }
                        println!(
                            "verify:  {}",
                            stored.trace.verification.outcome.as_str()
                        );
                    }
                }
                "verify" => {
                    let range = rest_args.first().map(String::as_str);
                    let rep = g.verify_traces(range)?;
                    if json_mode {
                        emit_json(&rep);
                    } else {
                        println!(
                            "verified {} commits in {} (violations={})",
                            rep.checked, rep.range, rep.violations
                        );
                        for e in &rep.entries {
                            if e.status == "invalid" {
                                eprintln!(
                                    "  INVALID {} {}",
                                    short(&e.commit),
                                    e.reason.as_deref().unwrap_or("")
                                );
                            }
                        }
                    }
                    if !rep.ok {
                        process::exit(4);
                    }
                }
                "backfill" => {
                    let mut limit = None;
                    let mut dry_run = false;
                    let mut j = 0;
                    while j < rest_args.len() {
                        match rest_args[j].as_str() {
                            "-n" | "--limit" => {
                                let v = next_val(rest_args, &mut j, "--limit")?;
                                limit = Some(
                                    v.parse::<usize>()
                                        .map_err(|_| format!("invalid limit: {v}"))?,
                                );
                            }
                            "--dry-run" => {
                                dry_run = true;
                                j += 1;
                            }
                            other => return Err(format!("unknown backfill flag: {other}")),
                        }
                    }
                    let rep = g.trace_backfill(limit, dry_run)?;
                    if json_mode {
                        emit_json(&rep);
                    } else {
                        println!(
                            "backfill scanned={} skipped={} matched={} unmatched={} dry_run={}",
                            rep.scanned_commits,
                            rep.skipped_already_traced,
                            rep.matched,
                            rep.unmatched,
                            rep.dry_run
                        );
                        println!("{}", rep.pre_trace_note);
                        for m in &rep.matches {
                            println!(
                                "  {} -> {} ({}, {}, files={})",
                                short(&m.commit),
                                short(&m.trace_id),
                                m.harness,
                                m.confidence,
                                m.matched_files.join(",")
                            );
                        }
                    }
                }
                other => return Err(format!("unknown trace subcommand `{other}`")),
            }
        }

        "install-hooks" => {
            let g = Graft::open(&repo_path)?;
            let installed = g.install_hooks()?;
            if json_mode {
                emit_json(&json!({ "hooks": installed }));
            } else {
                for p in installed {
                    println!("installed {}", p.display());
                }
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
