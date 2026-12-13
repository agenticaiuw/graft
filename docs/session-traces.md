# Graft `SessionTrace` Specification (`graft.session_trace/v1`)

Graft treats agent session provenance as a first-class, content-addressed repository object alongside Git `Tree` and `Commit`/`Snapshot` objects — without sacrificing Git/GitHub compatibility or leaking secrets and local machine paths.

## 1. Object Model & Git Linkage

Every agent-produced commit or workspace snapshot links to an immutable, content-addressed `SessionTrace` object stored in Git's object database:

1. **Content-Addressed Storage (`trace_id: Hash`)**:
   - After deterministic secret/PII scrubbing, `SessionTrace` is serialized canonically (UTF-8 JSON) and written into `.git/objects/` via `git hash-object -w --stdin`, yielding its immutable content hash `trace_id` (40-char SHA-1 or 64-char SHA-256 matching the Git repository).
   - Every `SessionTrace` blob is anchored into a fan-out Git tree commit at `refs/graft/traces` under `<trace_id[..2]>/<trace_id>.json`. Because every trace is reachable from `refs/graft/traces`, `git fsck --strict` passes, `git gc` never prunes traces, and `graft push` / `git push` transfers traces natively in standard Git packfiles.

2. **Commit & Snapshot Linkage**:
   - **Agent commits (`submit`, `commit`, `snapshot`)**: carry standardized Git trailers in the commit message:
     ```text
     Graft-Trace: <trace_id>
     Graft-Author: <author_name> (@<author_handle>)
     Graft-Harness: <harness> (<model>)
     ```
   - **Human commits (`--human`)**: pure hand-written commits pass `--human` and carry:
     ```text
     Graft-Origin: human
     ```
   - **Operation Log (`.graft/oplog.jsonl`)**: `Op.trace_id` and `Workspace.last_trace_id` store the active `trace_id` alongside each Jujutsu-style `View` snapshot.

### `SessionTrace` JSON Schema (`version: 1`)

```json
{
  "version": 1,
  "contributor": {
    "author_name": "Alice Example",
    "author_handle": "alice-dev",
    "harness": "claude-code",
    "model": "claude-opus-4-6",
    "timestamp": "2026-12-13T01:46:23Z",
    "ts_ms": 1797126383000,
    "workspace_id": "worker-1",
    "session_id": "sess-..."
  },
  "base_commit": "4d2fb1ef...",
  "target_branch": "main",
  "summary": "Add SessionTrace gate and blame --why",
  "prompts": ["Implement content-addressed SessionTrace [R12]..."],
  "cited_rules": ["R12"],
  "touched_files": ["src/trace.rs", "src/lib.rs"],
  "steps": [
    {
      "role": "assistant",
      "timestamp": "2026-12-13T01:46:30Z",
      "text": "Added scrubber and blame query...",
      "tool_calls": [
        { "name": "write_file", "target_paths": ["src/trace.rs"] }
      ]
    }
  ],
  "verification": {
    "outcome": "passed",
    "checks": [
      {
        "command": "cargo test",
        "code": 0,
        "duration_ms": 1820,
        "output_excerpt": "test result: ok. 11 passed"
      }
    ]
  },
  "backfilled": false,
  "redactions": {
    "secrets": 1,
    "pii": 0,
    "home_paths": 2
  }
}
```

## 2. Contributor Attribution + Secret/PII Scrubbing

Graft enforces an explicit separation between **contributor provenance** (always kept) and **sensitive secrets/machine leakage** (always scrubbed before storage or push):

### Preserved Contributor Attribution
- `contributor.author_name`: resolved from `git config user.name` (or `$USER`).
- `contributor.author_handle`: resolved from `git config graft.handle` / `github.user` / GitHub noreply email (`<id>+<handle>@users.noreply.github.com` → `<handle>`) / local-part fallback — never leaking raw personal email domains.
- `contributor.harness`, `contributor.model`, `contributor.timestamp` (`ts_ms`): preserved verbatim so `graft blame --why <file>:<line>` immediately answers **WHO** drove the agent, **WHICH** harness/model produced the code, and **WHY** it exists.

### Automatic Pre-Store & Pre-Push Scrubbing
Before any `SessionTrace` is hashed into Git or pushed to a remote, `SessionTrace::scrub` + `verify_trace_clean` deterministically redact:
1. **API keys & tokens**: `sk-`, `sk-ant-`, `sk-proj-`, `sk_live_`, `rk_live_`, `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`, `xoxb-`/`xoxp-`, `AIza`, `ya29.`, `AKIA`/`ASIA`, `glpat-`, `npm_`, `pypi-`, JWTs (`eyJ...`) → `[REDACTED:API_KEY]`.
2. **Auth headers & credentialed URLs**: `Authorization: Bearer ...` / `Basic ...` → `[REDACTED:TOKEN]` / `[REDACTED:AUTH]`; `scheme://user:pass@host` → `scheme://[REDACTED:CREDENTIALS]@host`.
3. **PEM private keys**: `-----BEGIN ... PRIVATE KEY-----` blocks → `[REDACTED:PEM_KEY]`.
4. **`.env` secrets & passwords**: `KEY=VALUE`, `export KEY=VALUE`, JSON `"password": "..."`, and sensitive env keys (`*API_KEY*`, `*SECRET*`, `*TOKEN*`, `*PASSWORD*`, `*CREDENTIAL*`, `DATABASE_URL`, `DSN`, etc.) → `[REDACTED:ENV_SECRET]` / `[REDACTED:SECRET]`.
5. **PII (Cards, Emails, Phones)**: Luhn-validated 13–19 digit payment cards → `[REDACTED:CARD]`; free-text emails → `[REDACTED:EMAIL]`; structured phone numbers → `[REDACTED:PHONE]`.
6. **Local machine home prefixes**: Paths inside the repo root are normalized to repo-relative (`src/lib.rs`); any remaining `/Users/<name>/`, `/home/<name>/`, `C:\Users\<name>\`, or `$HOME/` prefixes are rewritten to `~/`.

`verify_trace_clean` runs as a defense-in-depth gate before writing to Git ODB and again during `graft trace verify` / `graft push`, blocking storage or push if any unredacted secret marker or `/Users/<name>/` path remains.

## 3. Mechanical Enforcement (Zero Agent-Memory Reliance)

1. **Commit & Staging Gate (`graft submit`, `graft commit`, `graft snapshot --require-trace`)**:
   - `Config.require_trace` defaults to `true` on `graft init`.
   - Every agent commit without `--human` must resolve a valid `trace_id`; otherwise `submit` returns `SubmitResult::TraceRequired` (exit code `4`) and leaves `main` untouched.
   - Pure hand-written commits pass `--human`, stamping `Graft-Origin: human`.
   - In `graft submit`, gate check results (`CheckOutput`s) are folded into the `SessionTrace.verification` field right before `git commit-tree` lands onto `main`.

2. **Automatic Harness Transcript Ingestion Adapters**:
   At `snapshot`, `submit`, and `commit` time, Graft automatically discovers and ingests the active session transcript without manual copy-paste:
   - **Antigravity**: `ANTIGRAVITY_CONVERSATION_ID` or `~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl` (`source`, `type`, `model`, `thinking`, `tool_calls`, `created_at`).
   - **Claude Code**: `CLAUDE_SESSION_ID` or `~/.claude/projects/<encoded-repo>/*.jsonl` (`type: user|assistant`, `cwd`, `sessionId`, `message.model`, `tool_use` paths).
   - **Codex**: `CODEX_THREAD_ID` or `~/.codex/sessions/**/*.jsonl` (`session_meta`, `turn_context`, `response_item`, `event_msg`).
   - Direct overrides (`--transcript <path>`, `--trace <id>`, `GRAFT_TRANSCRIPT`, `GRAFT_TRACE_ID`) are also supported for custom orchestrators.

3. **Push Gate & Git Hooks (`graft push`, `graft trace verify`, `graft install-hooks`)**:
   - `graft push` runs `verify_commit_range` over outgoing commits before invoking `git push`, blocking any un-traced non-human post-cutoff commit and automatically pushing `refs/graft/traces` + `refs/graft/trace-links` alongside the target branch.
   - `graft install-hooks` installs `.git/hooks/commit-msg` and `.git/hooks/pre-push` so even direct `git commit` / `git push` invocations are mechanically gated.

## 4. Query & Historical Backfill

### `graft blame --why <file>:<line>`
Runs `git blame -L <line>,<line> --porcelain` to locate the introducing commit, resolves its `SessionTrace` via `Graft-Trace` (or `refs/graft/trace-links`), and outputs (human-readable or `--json`):
- **Author**: `author_name` + `@author_handle`, `harness`, `model`, `timestamp`
- **Prompt**: primary driving prompt (scrubbed)
- **Cited rules**: extracted `[R<id>]` rule references (`cited_rules`)
- **Verification**: `verification.outcome` (`passed` / `failed` / `unverified`) and check summaries
- **Trace link**: `trace_id` and `refs/graft/traces:<prefix>/<trace_id>.json`

### `graft trace backfill [--limit <n>] [--dry-run]`
Optional best-effort backfill matching historical Git commits by commit timestamp + `git diff-tree` touched file paths against local Antigravity, Claude Code, and Codex transcripts.

**Why existing pre-trace Git history is never a blocker:**
1. **Non-rewriting sidecar index (`refs/graft/trace-links`)**: Backfill records `<commit_oid> -> <trace_id>` in `refs/graft/trace-links` without mutating historical commit SHAs (`git rebase` would break signed commits, forks, and open PRs). `blame --why` resolves commit trailers first and falls back transparently to `refs/graft/trace-links`.
2. **Adoption cutoff (`trace_cutoff_oid`)**: `graft init` records the repository's `HEAD` at adoption time as `trace_cutoff_oid`. The commit/push gate strictly requires `Graft-Trace` or `Graft-Origin: human` on every commit *after* `trace_cutoff_oid`, while pre-cutoff legacy commits remain valid even when historical session logs no longer exist locally.
