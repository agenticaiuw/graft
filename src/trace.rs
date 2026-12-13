//! Immutable, content-addressed `SessionTrace` object model, secret/PII scrubber,
//! automatic harness transcript ingestion adapters (Antigravity, Claude Code, Codex),
//! `blame --why` provenance queries, and historical `trace backfill`.

use crate::git;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TRACE_SCHEMA_VERSION: u32 = 1;
pub const TRACES_REF: &str = "refs/graft/traces";
pub const TRACE_LINKS_REF: &str = "refs/graft/trace-links";

pub const TRAILER_TRACE: &str = "Graft-Trace";
pub const TRAILER_ORIGIN: &str = "Graft-Origin";
pub const TRAILER_AUTHOR: &str = "Graft-Author";
pub const TRAILER_HARNESS: &str = "Graft-Harness";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarnessKind {
    Antigravity,
    ClaudeCode,
    Codex,
    Manual,
}

impl HarnessKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Manual => "manual",
        }
    }
}

/// Preserved contributor identity so `blame --why` always knows WHO drove the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contributor {
    pub author_name: String,
    pub author_handle: String,
    pub harness: String,
    pub model: String,
    pub timestamp: String,
    pub ts_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallSummary {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceStep {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationOutcome {
    Passed,
    Failed,
    Unverified,
}

impl VerificationOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationCheck {
    pub command: String,
    pub code: i32,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationRecord {
    pub outcome: VerificationOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<VerificationCheck>,
}

impl Default for VerificationRecord {
    fn default() -> Self {
        Self {
            outcome: VerificationOutcome::Unverified,
            checks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionStats {
    pub secrets: usize,
    pub pii: usize,
    pub home_paths: usize,
}

/// Content-addressed immutable `SessionTrace` stored in Git's ODB and anchored at `refs/graft/traces`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTrace {
    pub version: u32,
    pub contributor: Contributor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    pub summary: String,
    pub prompts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cited_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<TraceStep>,
    pub verification: VerificationRecord,
    #[serde(default)]
    pub backfilled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backfill_confidence: Option<String>,
    pub redactions: RedactionStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTrace {
    pub trace_id: String,
    pub trace_ref: String,
    pub trace: SessionTrace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlameWhy {
    pub file: String,
    pub line: usize,
    pub code: String,
    pub commit: String,
    pub commit_summary: String,
    pub origin: String,
    pub author_name: String,
    pub author_handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cited_rules: Vec<String>,
    pub verification: VerificationRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackfillMatch {
    pub commit: String,
    pub commit_summary: String,
    pub trace_id: String,
    pub harness: String,
    pub confidence: String,
    pub matched_files: Vec<String>,
    pub time_delta_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackfillReport {
    pub scanned_commits: usize,
    pub skipped_already_traced: usize,
    pub matched: usize,
    pub unmatched: usize,
    pub dry_run: bool,
    pub pre_trace_note: String,
    pub matches: Vec<BackfillMatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceVerifyEntry {
    pub commit: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceVerifyReport {
    pub ok: bool,
    pub range: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutoff_oid: Option<String>,
    pub checked: usize,
    pub violations: usize,
    pub entries: Vec<TraceVerifyEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct TraceResolveOpts {
    pub human: bool,
    pub trace_id: Option<String>,
    pub transcript: Option<PathBuf>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub workspace_id: Option<String>,
    pub base_commit: Option<String>,
    pub target_branch: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ResolvedProvenance {
    Human,
    ExistingTraceId(String),
    DraftTrace(Box<SessionTrace>),
}

// ---------------------------------------------------------------------------
// Contributor Resolution (ALWAYS preserved in SessionTrace)
// ---------------------------------------------------------------------------

pub fn resolve_contributor(
    repo: &Path,
    harness: &str,
    model: &str,
    ts_ms: u64,
    workspace_id: Option<String>,
    session_id: Option<String>,
) -> Contributor {
    let git_name = git::git_config_get(repo, "user.name");
    let git_email = git::git_config_get(repo, "user.email");
    let git_handle = git::git_config_get(repo, "graft.handle")
        .or_else(|| git::git_config_get(repo, "github.user"));

    let env_user = env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.is_empty());

    let author_handle = git_handle
        .or_else(|| git_email.as_deref().and_then(extract_handle_from_email))
        .or_else(|| {
            git_name
                .as_deref()
                .map(normalize_handle)
                .filter(|h| !h.is_empty())
        })
        .or(env_user.clone())
        .unwrap_or_else(|| "unknown".to_string());

    let author_name = git_name
        .or(env_user)
        .unwrap_or_else(|| author_handle.clone());

    Contributor {
        author_name,
        author_handle,
        harness: if harness.is_empty() {
            "graft".to_string()
        } else {
            harness.to_string()
        },
        model: if model.is_empty() {
            "unknown".to_string()
        } else {
            model.to_string()
        },
        timestamp: format_iso8601_ms(ts_ms),
        ts_ms,
        workspace_id,
        session_id,
    }
}

pub fn extract_handle_from_email(email: &str) -> Option<String> {
    let trimmed = email.trim().trim_matches(['<', '>']);
    let (local, domain) = trimmed.split_once('@')?;
    if domain.eq_ignore_ascii_case("users.noreply.github.com") {
        // Format: `173673706+evan1liu@users.noreply.github.com` or `evan1liu@users.noreply.github.com`
        let handle = local.split_once('+').map(|(_, h)| h).unwrap_or(local);
        if !handle.is_empty() {
            return Some(handle.to_string());
        }
    }
    let clean = normalize_handle(local);
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn normalize_handle(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect()
}

// ---------------------------------------------------------------------------
// Secret, PII & Home-Prefix Scrubbing
// ---------------------------------------------------------------------------

impl SessionTrace {
    /// Scrub secrets, PII, and local `/Users/<name>/` home prefixes across all trace content
    /// while preserving `contributor` attribution (`author_name`, `author_handle`, `harness`, `model`, `timestamp`).
    pub fn scrub(&mut self, repo_root: Option<&Path>) {
        let mut stats = RedactionStats::default();
        self.summary = scrub_text(&self.summary, repo_root, &mut stats);
        self.prompts = self
            .prompts
            .iter()
            .map(|p| scrub_text(p, repo_root, &mut stats))
            .filter(|p| !p.trim().is_empty())
            .collect();
        self.touched_files = normalize_touched_paths(&self.touched_files, repo_root, &mut stats);

        for step in &mut self.steps {
            step.text = scrub_text(&step.text, repo_root, &mut stats);
            for tc in &mut step.tool_calls {
                tc.target_paths = normalize_touched_paths(&tc.target_paths, repo_root, &mut stats);
                if let Some(ref s) = tc.summary {
                    tc.summary = Some(scrub_text(s, repo_root, &mut stats));
                }
            }
        }
        for chk in &mut self.verification.checks {
            chk.command = scrub_text(&chk.command, repo_root, &mut stats);
            chk.output_excerpt = scrub_text(&chk.output_excerpt, repo_root, &mut stats);
        }
        if let Some(ref sid) = self.contributor.session_id {
            let clean = scrub_text(sid, repo_root, &mut stats);
            self.contributor.session_id = Some(clean);
        }
        if let Some(ref wid) = self.contributor.workspace_id {
            let clean = scrub_text(wid, repo_root, &mut stats);
            self.contributor.workspace_id = Some(clean);
        }

        // Recompute rule citations from scrubbed text to ensure consistent deduped ordering.
        let mut rules = BTreeSet::new();
        for r in &self.cited_rules {
            for found in extract_cited_rules(r) {
                rules.insert(found);
            }
        }
        for found in extract_cited_rules(&self.summary) {
            rules.insert(found);
        }
        for p in &self.prompts {
            for found in extract_cited_rules(p) {
                rules.insert(found);
            }
        }
        for s in &self.steps {
            for found in extract_cited_rules(&s.text) {
                rules.insert(found);
            }
        }
        self.cited_rules = sort_rule_ids(rules);
        self.redactions.secrets += stats.secrets;
        self.redactions.pii += stats.pii;
        self.redactions.home_paths += stats.home_paths;
    }

    pub fn canonical_json(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec_pretty(self).map_err(|e| format!("serialize SessionTrace: {e}"))
    }
}

/// Defense-in-depth gate check run right before storing or pushing a `SessionTrace`.
pub fn verify_trace_clean(trace: &SessionTrace) -> Result<(), String> {
    if trace.contributor.author_name.trim().is_empty()
        || trace.contributor.author_handle.trim().is_empty()
    {
        return Err("SessionTrace missing contributor author_name or author_handle".to_string());
    }
    let bytes = trace.canonical_json()?;
    let json_text = String::from_utf8_lossy(&bytes);

    let forbidden_literals = [
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN PGP PRIVATE KEY BLOCK-----",
    ];
    for pat in forbidden_literals {
        if json_text.contains(pat) {
            return Err(format!("unredacted PEM key marker `{pat}` in SessionTrace"));
        }
    }
    if contains_unredacted_home_prefix(&json_text) {
        return Err("unredacted local home directory prefix (`/Users/` or `/home/`) in SessionTrace".to_string());
    }
    for prefix in [
        "sk-ant-",
        "sk-proj-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "AIza",
    ] {
        if let Some(pos) = json_text.find(prefix) {
            let tail = &json_text[pos + prefix.len()..];
            let run_len = tail
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if run_len >= 12 {
                return Err(format!(
                    "unredacted secret prefix `{prefix}` detected in SessionTrace"
                ));
            }
        }
    }
    Ok(())
}

fn contains_unredacted_home_prefix(text: &str) -> bool {
    for marker in ["/Users/", "/home/"] {
        let mut idx = 0;
        while let Some(pos) = text[idx..].find(marker) {
            let abs = idx + pos;
            let prev = if abs > 0 {
                text.as_bytes()[abs - 1]
            } else {
                b' '
            };
            if !prev.is_ascii_alphanumeric() {
                let after = &text[abs + marker.len()..];
                if after
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
                {
                    return true;
                }
            }
            idx = abs + marker.len();
        }
    }
    false
}

fn normalize_touched_paths(
    paths: &[String],
    repo_root: Option<&Path>,
    stats: &mut RedactionStats,
) -> Vec<String> {
    let mut set = BTreeSet::new();
    for p in paths {
        let scrubbed = scrub_home_prefixes(p, repo_root, stats)
            .trim()
            .trim_start_matches("./")
            .to_string();
        if !scrubbed.is_empty() && !scrubbed.starts_with('/') {
            set.insert(scrubbed);
        }
    }
    set.into_iter().collect()
}

pub fn scrub_text(input: &str, repo_root: Option<&Path>, stats: &mut RedactionStats) -> String {
    if input.is_empty() {
        return String::new();
    }
    let s1 = scrub_pem_blocks(input, stats);
    let s2 = scrub_home_prefixes(&s1, repo_root, stats);
    let s3 = scrub_auth_and_urls(&s2, stats);
    let s4 = scrub_known_tokens(&s3, stats);
    let s5 = scrub_env_and_assignments(&s4, stats);
    let s6 = scrub_emails(&s5, stats);
    let s7 = scrub_cards(&s6, stats);
    scrub_phones(&s7, stats)
}

fn scrub_pem_blocks(input: &str, stats: &mut RedactionStats) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(begin_pos) = rest.find("-----BEGIN ") {
        let after_begin = &rest[begin_pos..];
        let header_end = after_begin.find("-----").map(|i| i + 5);
        let first_line_end = after_begin.find('\n').unwrap_or(after_begin.len());
        let header = &after_begin[..first_line_end];
        if header.contains("PRIVATE KEY") || header.contains("RSA ") || header.contains("OPENSSH") {
            out.push_str(&rest[..begin_pos]);
            out.push_str("[REDACTED:PEM_KEY]");
            stats.secrets += 1;
            if let Some(end_rel) = after_begin[header_end.unwrap_or(0)..].find("-----END ") {
                let end_start = header_end.unwrap_or(0) + end_rel;
                let tail = &after_begin[end_start..];
                if let Some(close_rel) = tail[9..].find("-----") {
                    rest = &tail[9 + close_rel + 5..];
                    continue;
                }
            }
            return out;
        } else {
            let advance = begin_pos + 11;
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
        }
    }
    out.push_str(rest);
    out
}

fn scrub_home_prefixes(input: &str, repo_root: Option<&Path>, stats: &mut RedactionStats) -> String {
    let mut cur = input.to_string();

    // First strip exact repo root prefixes so `/Users/<name>/repo/src/a.rs` becomes `src/a.rs`.
    if let Some(root) = repo_root {
        let mut variants = Vec::new();
        let raw_str = root.to_string_lossy().into_owned();
        if !raw_str.is_empty() && raw_str != "/" {
            variants.push(raw_str.clone());
        }
        if let Ok(canon) = fs::canonicalize(root) {
            let canon_str = canon.to_string_lossy().into_owned();
            if !canon_str.is_empty() && canon_str != "/" && canon_str != raw_str {
                variants.push(canon_str);
            }
        }
        for root_str in variants {
            let with_slash = format!("{root_str}/");
            if cur.contains(&with_slash) {
                let count = cur.matches(&with_slash).count();
                if root_str.starts_with("/Users/") || root_str.starts_with("/home/") {
                    stats.home_paths += count;
                }
                cur = cur.replace(&with_slash, "");
            }
            if cur.contains(&root_str) {
                let count = cur.matches(&root_str).count();
                if root_str.starts_with("/Users/") || root_str.starts_with("/home/") {
                    stats.home_paths += count;
                }
                cur = cur.replace(&root_str, ".");
            }
        }
    }

    // Replace remaining `/Users/<name>` and `/home/<name>` and `C:\Users\<name>` with `~`.
    cur = replace_user_root_prefix(&cur, "/Users/", '~', stats);
    cur = replace_user_root_prefix(&cur, "/home/", '~', stats);
    cur = replace_user_root_prefix(&cur, "C:\\Users\\", '~', stats);

    // Also strip `$HOME` if it lives outside `/Users/` or `/home/` (e.g. Linux `/root` or custom CI home).
    if let Ok(home) = env::var("HOME") {
        let home_trim = home.trim_end_matches('/');
        if !home_trim.is_empty()
            && home_trim != "/"
            && !home_trim.starts_with("/Users/")
            && !home_trim.starts_with("/home/")
        {
            let with_slash = format!("{home_trim}/");
            if cur.contains(&with_slash) {
                stats.home_paths += cur.matches(&with_slash).count();
                cur = cur.replace(&with_slash, "~/");
            }
        }
    }
    cur
}

fn replace_user_root_prefix(
    input: &str,
    marker: &str,
    tilde: char,
    stats: &mut RedactionStats,
) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if input[i..].starts_with(marker) {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after_start = i + marker.len();
            let user_len = bytes[after_start..]
                .iter()
                .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
                .count();
            if prev_ok && user_len > 0 {
                out.push(tilde);
                stats.home_paths += 1;
                i = after_start + user_len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_auth_and_urls(input: &str, stats: &mut RedactionStats) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // `Bearer <token>` (case-insensitive)
        if lower[i..].starts_with("bearer ") && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let tok_start = i + 7;
            let rest = &input[tok_start..];
            if rest.starts_with("[REDACTED") {
                out.push_str(&input[i..tok_start]);
                i = tok_start;
                continue;
            }
            let tok_len = rest
                .bytes()
                .take_while(|b| is_token_char(*b) || *b == b'+' || *b == b'/' || *b == b'=')
                .count();
            if tok_len >= 8 {
                out.push_str(&input[i..tok_start]);
                out.push_str("[REDACTED:TOKEN]");
                stats.secrets += 1;
                i = tok_start + tok_len;
                continue;
            }
        }

        // `Authorization: Basic <tok>` / `Authorization: Token <tok>`
        if lower[i..].starts_with("authorization:")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let after_colon = i + "authorization:".len();
            let ws_len = input[after_colon..]
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            let val_start = after_colon + ws_len;
            if !input[val_start..].starts_with("[REDACTED") {
                let val_end_rel = input[val_start..]
                    .find(['\n', '\r', '"', '\''])
                    .unwrap_or(input.len() - val_start);
                if val_end_rel >= 6 {
                    out.push_str(&input[i..val_start]);
                    out.push_str("[REDACTED:AUTH]");
                    stats.secrets += 1;
                    i = val_start + val_end_rel;
                    continue;
                }
            }
        }

        // Embedded URL credentials: `://user:pass@host`
        if input[i..].starts_with("://") {
            let cred_start = i + 3;
            let tail = &input[cred_start..];
            let auth_bound = tail
                .find(|c: char| c.is_whitespace() || c == '/' || c == '?' || c == '#' || c == '"' || c == '\'')
                .unwrap_or(tail.len());
            let authority = &tail[..auth_bound];
            if let Some(at_pos) = authority.find('@') {
                let userinfo = &authority[..at_pos];
                if userinfo.contains(':') && !userinfo.starts_with("[REDACTED") {
                    out.push_str("://[REDACTED:CREDENTIALS]@");
                    stats.secrets += 1;
                    i = cred_start + at_pos + 1;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_known_tokens(input: &str, stats: &mut RedactionStats) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("github_pat_", 20),
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk_live_", 14),
        ("rk_live_", 14),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("xoxb-", 14),
        ("xoxp-", 14),
        ("xoxa-", 14),
        ("xoxr-", 14),
        ("xoxs-", 14),
        ("glpat-", 16),
        ("ya29.", 16),
        ("npm_", 16),
        ("pypi-", 16),
        ("AIza", 20),
        ("AKIA", 16),
        ("ASIA", 16),
        ("sk-", 20),
    ];

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let prev_boundary = i == 0 || !is_token_char(bytes[i - 1]);
        let mut matched_len = None;

        if prev_boundary {
            for &(prefix, min_tail) in PREFIXES {
                if input[i..].starts_with(prefix) {
                    let tail = &input[i + prefix.len()..];
                    let tail_len = tail
                        .bytes()
                        .take_while(|&b| is_token_char(b))
                        .count();
                    if tail_len >= min_tail {
                        matched_len = Some(prefix.len() + tail_len);
                        break;
                    }
                }
            }

            // JWT (`eyJ... . eyJ... . ...`)
            if matched_len.is_none() && input[i..].starts_with("eyJ") {
                let jwt_len = input[i..]
                    .bytes()
                    .take_while(|&b| is_token_char(b) || b == b'.')
                    .count();
                let candidate = &input[i..i + jwt_len];
                let parts: Vec<&str> = candidate.split('.').collect();
                if parts.len() == 3
                    && parts[0].len() >= 8
                    && parts[1].len() >= 8
                    && parts[2].len() >= 8
                {
                    matched_len = Some(jwt_len);
                }
            }
        }

        if let Some(len) = matched_len {
            out.push_str("[REDACTED:API_KEY]");
            stats.secrets += 1;
            i += len;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_env_and_assignments(input: &str, stats: &mut RedactionStats) -> String {
    let mut out_lines = Vec::new();
    for line in input.split_inclusive('\n') {
        let (body, nl) = if let Some(stripped) = line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (line, "")
        };
        out_lines.push(format!("{}{}", scrub_assignment_line(body, stats), nl));
    }
    out_lines.concat()
}

fn scrub_assignment_line(line: &str, stats: &mut RedactionStats) -> String {
    // Scan left-to-right for `KEY=VALUE`, `KEY: VALUE`, or JSON `"KEY": "VALUE"` pairs on the line.
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let ch = bytes[i];
        // Look for an identifier start (optionally quoted) or `--flag=`
        let is_key_start = (ch.is_ascii_alphabetic() || ch == b'_')
            && (i == 0
                || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if is_key_start {
            let mut k_end = i;
            while k_end < bytes.len()
                && (bytes[k_end].is_ascii_alphanumeric() || bytes[k_end] == b'_' || bytes[k_end] == b'-')
            {
                k_end += 1;
            }
            let key_token = &line[i..k_end];
            if is_sensitive_key_name(key_token) {
                let mut after_k = k_end;
                let mut quoted_key = false;
                if after_k < bytes.len() && matches!(bytes[after_k], b'"' | b'\'' | b'`') {
                    quoted_key = true;
                    after_k += 1;
                }
                while after_k < bytes.len() && (bytes[after_k] == b' ' || bytes[after_k] == b'\t') {
                    after_k += 1;
                }
                if after_k < bytes.len() && (bytes[after_k] == b'=' || bytes[after_k] == b':') {
                    let sep = bytes[after_k] as char;
                    let mut v_start = after_k + 1;
                    while v_start < bytes.len() && (bytes[v_start] == b' ' || bytes[v_start] == b'\t') {
                        v_start += 1;
                    }
                    if v_start < bytes.len() {
                        let (val_end, quote_char) = if matches!(bytes[v_start], b'"' | b'\'' | b'`') {
                            let q = bytes[v_start];
                            let mut j = v_start + 1;
                            while j < bytes.len() && bytes[j] != q {
                                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                                    j += 2;
                                } else {
                                    j += 1;
                                }
                            }
                            if j < bytes.len() {
                                (j + 1, Some(q as char))
                            } else {
                                (j, None)
                            }
                        } else {
                            let mut j = v_start;
                            while j < bytes.len()
                                && !bytes[j].is_ascii_whitespace()
                                && !matches!(bytes[j], b',' | b';' | b')' | b'}' | b']')
                            {
                                j += 1;
                            }
                            (j, None)
                        };
                        let raw_val = &line[v_start..val_end];
                        if is_secret_literal_value(raw_val) {
                            let tag = if !quoted_key
                                && sep == '='
                                && key_token.chars().all(|c| !c.is_ascii_lowercase())
                            {
                                "[REDACTED:ENV_SECRET]"
                            } else {
                                "[REDACTED:SECRET]"
                            };
                            out.push_str(&line[i..v_start]);
                            if let Some(q) = quote_char {
                                out.push(q);
                                out.push_str(tag);
                                out.push(q);
                            } else {
                                out.push_str(tag);
                            }
                            stats.secrets += 1;
                            i = val_end;
                            continue;
                        }
                    }
                }
            }
        }
        let ch_utf8 = line[i..].chars().next().unwrap();
        out.push(ch_utf8);
        i += ch_utf8.len_utf8();
    }
    out
}

fn is_sensitive_key_name(key: &str) -> bool {
    if key.is_empty() || key.len() > 64 || key.contains(' ') {
        return false;
    }
    let upper = key.to_ascii_uppercase().replace('-', "_");
    // Ignore non-secret counters/flags/types.
    for safe_suffix in ["_COUNT", "_LEN", "_LENGTH", "_SIZE", "_PATH", "_FILE", "_FN", "_TYPE", "_MODE", "_HEADER", "_ENABLED"] {
        if upper.ends_with(safe_suffix) {
            return false;
        }
    }
    const SENSITIVE_PARTS: &[&str] = &[
        "API_KEY",
        "SECRET_KEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "CLIENT_SECRET",
        "SIGNING_KEY",
        "WEBHOOK_SECRET",
        "SESSION_SECRET",
        "COOKIE_SECRET",
        "ACCESS_TOKEN",
        "REFRESH_TOKEN",
        "AUTH_TOKEN",
        "BEARER_TOKEN",
        "DATABASE_URL",
        "POSTGRES_URL",
        "REDIS_URL",
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "TOKEN",
        "CREDENTIAL",
        "PWD",
    ];
    SENSITIVE_PARTS.iter().any(|p| upper.contains(p))
}

fn is_secret_literal_value(rhs: &str) -> bool {
    let core = rhs
        .trim()
        .trim_end_matches([',', ';'])
        .trim_matches(['"', '\'', '`'])
        .trim();
    if core.len() < 4 {
        return false;
    }
    if core.starts_with("[REDACTED")
        || core.starts_with('$')
        || core.starts_with('<')
        || core.starts_with("env::")
        || core.starts_with("std::")
    {
        return false;
    }
    let lower = core.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "true" | "false" | "null" | "none" | "undefined" | "string" | "bool" | "number" | "changeme" | "placeholder"
    )
}

fn scrub_emails(input: &str, stats: &mut RedactionStats) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            // Walk backward to find local-part start.
            let mut local_start = i;
            while local_start > 0 && is_email_local(bytes[local_start - 1]) {
                local_start -= 1;
            }
            // Walk forward to find domain.tld end.
            let mut dom_end = i + 1;
            while dom_end < bytes.len() && is_email_domain(bytes[dom_end]) {
                dom_end += 1;
            }
            let local_len = i - local_start;
            let domain = &input[i + 1..dom_end];
            if local_len >= 1 && is_valid_email_domain(domain) {
                let rollback = out.len() - local_len;
                out.truncate(rollback);
                out.push_str("[REDACTED:EMAIL]");
                stats.pii += 1;
                i = dom_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'-'
}

fn is_valid_email_domain(domain: &str) -> bool {
    let Some((_, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
        && tld.len() >= 2
        && tld.len() <= 12
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

fn scrub_cards(input: &str, stats: &mut RedactionStats) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'-')) {
            let mut j = i;
            let mut digits = Vec::new();
            let mut ok_sep = true;
            while j < bytes.len() {
                let b = bytes[j];
                if b.is_ascii_digit() {
                    digits.push(b - b'0');
                    j += 1;
                } else if (b == b'-' || b == b' ')
                    && j + 1 < bytes.len()
                    && bytes[j + 1].is_ascii_digit()
                {
                    j += 1;
                } else {
                    break;
                }
            }
            let next_ok = j == bytes.len() || (!bytes[j].is_ascii_alphanumeric() && bytes[j] != b'-');
            let span = &input[i..j];
            if span.contains(' ') && span.contains('-') {
                ok_sep = false;
            }
            if next_ok && ok_sep && (13..=19).contains(&digits.len()) && luhn_valid(&digits) {
                out.push_str("[REDACTED:CARD]");
                stats.pii += 1;
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn luhn_valid(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut val = d as u32;
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn scrub_phones(input: &str, stats: &mut RedactionStats) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let starts_phone = (bytes[i] == b'+' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
            || (bytes[i] == b'(' && i + 4 < bytes.len() && bytes[i + 1..i + 4].iter().all(|b| b.is_ascii_digit()))
            || (bytes[i].is_ascii_digit()
                && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'-' && bytes[i - 1] != b'/' && bytes[i - 1] != b'.')));

        if starts_phone {
            if let Some(len) = match_phone_span(&input[i..]) {
                let after = i + len;
                let end_ok = after == bytes.len()
                    || (!bytes[after].is_ascii_alphanumeric() && bytes[after] != b'-' && bytes[after] != b'/');
                if end_ok {
                    out.push_str("[REDACTED:PHONE]");
                    stats.pii += 1;
                    i = after;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_phone_span(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut j = 0;
    let has_plus = b.first() == Some(&b'+');
    if has_plus {
        j += 1;
    }
    let mut digits = 0usize;
    let mut has_sep = false;
    let mut has_paren = false;
    let mut groups: Vec<usize> = Vec::new();
    let mut cur_group = 0usize;

    while j < b.len() {
        let ch = b[j];
        if ch.is_ascii_digit() {
            digits += 1;
            cur_group += 1;
            j += 1;
        } else if ch == b'(' && cur_group == 0 && digits <= 3 {
            has_paren = true;
            has_sep = true;
            j += 1;
        } else if ch == b')' && has_paren && cur_group == 3 {
            groups.push(cur_group);
            cur_group = 0;
            j += 1;
        } else if (ch == b'-' || ch == b' ' || ch == b'.')
            && cur_group > 0
            && j + 1 < b.len()
            && (b[j + 1].is_ascii_digit() || b[j + 1] == b'(')
        {
            // Don't consume trailing space before non-digit words; only digit/paren follows.
            if ch == b' ' && groups.len() >= 2 && digits >= 10 {
                break;
            }
            if cur_group > 0 {
                groups.push(cur_group);
                cur_group = 0;
            }
            has_sep = true;
            j += 1;
        } else {
            break;
        }
    }
    if cur_group > 0 {
        groups.push(cur_group);
    }

    if !(9..=15).contains(&digits) || !has_sep {
        return None;
    }
    // Reject `YYYY-MM-DD` / semantic versions (`1.2.3`) or pure 4-4-4-4 blocks.
    if !has_plus && !has_paren {
        if groups == [3, 3, 4] || groups == [1, 3, 3, 4] {
            return Some(j);
        }
        return None;
    }
    if digits >= 10 {
        Some(j)
    } else {
        None
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

pub fn extract_cited_rules(text: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'R' && bytes[i + 2].is_ascii_digit() {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b']' {
                out.insert(text[i + 1..j].to_string());
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    sort_rule_ids(out)
}

fn sort_rule_ids(rules: BTreeSet<String>) -> Vec<String> {
    let mut v: Vec<String> = rules.into_iter().collect();
    v.sort_by_key(|r| {
        r.strip_prefix('R')
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    });
    v
}

// ---------------------------------------------------------------------------
// Harness Transcript Ingestion Adapters (Antigravity, Claude Code, Codex)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AdapterRoots {
    pub antigravity_dirs: Vec<PathBuf>,
    pub claude_dirs: Vec<PathBuf>,
    pub codex_dirs: Vec<PathBuf>,
}

impl AdapterRoots {
    pub fn from_env() -> Self {
        let home = env::var("HOME").ok().map(PathBuf::from);
        let antigravity_dirs = env_path_list("GRAFT_ANTIGRAVITY_DIR")
            .or_else(|| env_path_list("ANTIGRAVITY_BRAIN_DIR"))
            .unwrap_or_else(|| {
                if let Ok(app_dir) = env::var("ANTIGRAVITY_APP_DATA_DIR") {
                    if !app_dir.trim().is_empty() {
                        return vec![PathBuf::from(app_dir).join("brain")];
                    }
                }
                home.iter()
                    .map(|h| h.join(".gemini").join("antigravity").join("brain"))
                    .collect()
            });
        let claude_dirs = env_path_list("GRAFT_CLAUDE_DIR")
            .or_else(|| env_path_list("CLAUDE_PROJECTS_DIR"))
            .unwrap_or_else(|| {
                home.iter()
                    .map(|h| h.join(".claude").join("projects"))
                    .collect()
            });
        let codex_dirs = env_path_list("GRAFT_CODEX_DIR")
            .or_else(|| env_path_list("CODEX_SESSIONS_DIR"))
            .unwrap_or_else(|| {
                home.iter()
                    .map(|h| h.join(".codex").join("sessions"))
                    .collect()
            });
        Self {
            antigravity_dirs,
            claude_dirs,
            codex_dirs,
        }
    }
}

fn env_path_list(key: &str) -> Option<Vec<PathBuf>> {
    match env::var(key) {
        Ok(s) => Some(
            s.split(':')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect(),
        ),
        Err(_) => None,
    }
}

#[derive(Debug, Clone)]
pub struct ParsedTranscript {
    pub path: PathBuf,
    pub harness: HarnessKind,
    pub model: String,
    pub session_id: Option<String>,
    pub cwds: Vec<String>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub prompts: Vec<String>,
    pub steps: Vec<TraceStep>,
    pub touched_files: Vec<String>,
    pub cited_rules: Vec<String>,
}

/// Discover and ingest an active harness transcript automatically for commit/snapshot time.
pub fn resolve_provenance(
    repo: &Path,
    ws_path: Option<&Path>,
    opts: &TraceResolveOpts,
) -> Result<Option<ResolvedProvenance>, String> {
    if opts.human {
        return Ok(Some(ResolvedProvenance::Human));
    }

    if let Some(ref tid) = opts.trace_id {
        let gdir = git::git_dir(repo)?;
        let stored = load_and_verify_trace(repo, &gdir, tid)?;
        let _ = stored;
        return Ok(Some(ResolvedProvenance::ExistingTraceId(tid.clone())));
    }
    if let Ok(env_tid) = env::var("GRAFT_TRACE_ID") {
        let tid = env_tid.trim();
        if !tid.is_empty() {
            let gdir = git::git_dir(repo)?;
            let _ = load_and_verify_trace(repo, &gdir, tid)?;
            return Ok(Some(ResolvedProvenance::ExistingTraceId(tid.to_string())));
        }
    }

    // Explicit transcript path via CLI flag or env var.
    let explicit_transcript = opts.transcript.clone().or_else(|| {
        ["GRAFT_TRANSCRIPT", "ANTIGRAVITY_TRANSCRIPT", "CLAUDE_TRANSCRIPT", "CODEX_TRANSCRIPT"]
            .iter()
            .find_map(|k| env::var(k).ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from))
    });

    if let Some(path) = explicit_transcript {
        let parsed = ingest_transcript_file(&path, Some(repo))?;
        return Ok(Some(ResolvedProvenance::DraftTrace(Box::new(
            build_trace_from_parsed(repo, &parsed, opts),
        ))));
    }

    // Automatic discovery across Antigravity, Claude Code, and Codex local session logs.
    let roots = AdapterRoots::from_env();
    if let Some(parsed) = discover_matching_transcript(repo, ws_path, &roots) {
        return Ok(Some(ResolvedProvenance::DraftTrace(Box::new(
            build_trace_from_parsed(repo, &parsed, opts),
        ))));
    }

    // Direct inline prompt/harness override (for orchestrators like Hive passing prompt programmatically).
    if opts.prompt.is_some() {
        let ts = now_ms();
        let harness = opts.harness.as_deref().unwrap_or("graft-orchestrator");
        let model = opts.model.as_deref().unwrap_or("unknown");
        let contributor = resolve_contributor(repo, harness, model, ts, opts.workspace_id.clone(), None);
        let prompt_str = opts.prompt.clone().unwrap_or_default();
        let summary = opts
            .summary
            .clone()
            .unwrap_or_else(|| prompt_str.lines().next().unwrap_or("agent commit").to_string());
        let mut trace = SessionTrace {
            version: TRACE_SCHEMA_VERSION,
            contributor,
            base_commit: opts.base_commit.clone(),
            target_branch: opts.target_branch.clone(),
            summary,
            prompts: vec![prompt_str],
            cited_rules: Vec::new(),
            touched_files: Vec::new(),
            steps: Vec::new(),
            verification: VerificationRecord::default(),
            backfilled: false,
            backfill_confidence: None,
            redactions: RedactionStats::default(),
        };
        trace.scrub(Some(repo));
        return Ok(Some(ResolvedProvenance::DraftTrace(Box::new(trace))));
    }

    Ok(None)
}

fn build_trace_from_parsed(
    repo: &Path,
    parsed: &ParsedTranscript,
    opts: &TraceResolveOpts,
) -> SessionTrace {
    let ts_ms = if parsed.end_ms > 0 {
        parsed.end_ms
    } else {
        now_ms()
    };
    let harness = opts
        .harness
        .as_deref()
        .unwrap_or_else(|| parsed.harness.as_str());
    let model = opts
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or(&parsed.model);

    let contributor = resolve_contributor(
        repo,
        harness,
        model,
        ts_ms,
        opts.workspace_id.clone(),
        parsed.session_id.clone(),
    );

    let mut prompts = parsed.prompts.clone();
    if let Some(ref extra_p) = opts.prompt {
        if !extra_p.trim().is_empty() && !prompts.iter().any(|p| p == extra_p) {
            prompts.insert(0, extra_p.clone());
        }
    }
    if prompts.is_empty() {
        if let Some(ref s) = opts.summary {
            prompts.push(s.clone());
        }
    }

    let summary = opts.summary.clone().unwrap_or_else(|| {
        prompts
            .first()
            .and_then(|p| p.lines().next())
            .unwrap_or("agent session")
            .chars()
            .take(160)
            .collect()
    });

    let mut trace = SessionTrace {
        version: TRACE_SCHEMA_VERSION,
        contributor,
        base_commit: opts.base_commit.clone(),
        target_branch: opts.target_branch.clone(),
        summary,
        prompts,
        cited_rules: parsed.cited_rules.clone(),
        touched_files: parsed.touched_files.clone(),
        steps: parsed.steps.clone(),
        verification: VerificationRecord::default(),
        backfilled: false,
        backfill_confidence: None,
        redactions: RedactionStats::default(),
    };
    trace.scrub(Some(repo));
    trace
}

pub fn discover_matching_transcript(
    repo: &Path,
    ws_path: Option<&Path>,
    roots: &AdapterRoots,
) -> Option<ParsedTranscript> {
    // 1. Check explicit active conversation/session IDs first.
    if let Ok(conv_id) = env::var("ANTIGRAVITY_CONVERSATION_ID") {
        let conv_id = conv_id.trim();
        if !conv_id.is_empty() {
            for root in &roots.antigravity_dirs {
                let candidate = root
                    .join(conv_id)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                if candidate.is_file() {
                    if let Ok(parsed) = ingest_transcript_file(&candidate, Some(repo)) {
                        return Some(parsed);
                    }
                }
            }
        }
    }

    // 2. Collect candidate transcript files across all 3 harnesses sorted newest first.
    let files = collect_recent_transcript_files(repo, roots, 40);
    let mut target_roots = Vec::new();
    target_roots.push(repo.to_string_lossy().into_owned());
    if let Ok(c) = fs::canonicalize(repo) {
        target_roots.push(c.to_string_lossy().into_owned());
    }
    if let Some(ws) = ws_path {
        target_roots.push(ws.to_string_lossy().into_owned());
        if let Ok(c) = fs::canonicalize(ws) {
            target_roots.push(c.to_string_lossy().into_owned());
        }
    }

    let claude_sid = env::var("CLAUDE_SESSION_ID").ok();
    let codex_tid = env::var("CODEX_THREAD_ID").ok();

    for (path, _mtime) in files {
        let Ok(parsed) = ingest_transcript_file(&path, Some(repo)) else {
            continue;
        };
        if let Some(ref sid) = claude_sid {
            if parsed.session_id.as_deref() == Some(sid.as_str()) {
                return Some(parsed);
            }
        }
        if let Some(ref tid) = codex_tid {
            if parsed.session_id.as_deref() == Some(tid.as_str()) {
                return Some(parsed);
            }
        }
        // Match explicit `cwd` from Claude/Codex or path mention in Antigravity transcript.
        let cwd_match = parsed.cwds.iter().any(|cwd| {
            target_roots
                .iter()
                .any(|tr| cwd == tr || cwd.starts_with(&format!("{tr}/")))
        });
        if cwd_match {
            return Some(parsed);
        }
        if parsed.harness == HarnessKind::Antigravity && transcript_mentions_any(&path, &target_roots) {
            return Some(parsed);
        }
    }
    None
}

fn transcript_mentions_any(path: &Path, needles: &[String]) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    needles.iter().any(|n| !n.is_empty() && raw.contains(n))
}

pub fn collect_all_transcripts(repo: &Path, roots: &AdapterRoots, limit_per_harness: usize) -> Vec<ParsedTranscript> {
    collect_recent_transcript_files(repo, roots, limit_per_harness)
        .into_iter()
        .filter_map(|(p, _)| ingest_transcript_file(&p, Some(repo)).ok())
        .collect()
}

fn collect_recent_transcript_files(
    repo: &Path,
    roots: &AdapterRoots,
    limit_per_harness: usize,
) -> Vec<(PathBuf, u64)> {
    let mut all = Vec::new();

    // Antigravity: `<root>/<conv_id>/.system_generated/logs/transcript.jsonl` or `*.jsonl` directly inside root.
    let mut agy = Vec::new();
    for dir in &roots.antigravity_dirs {
        if !dir.exists() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    let t = p.join(".system_generated").join("logs").join("transcript.jsonl");
                    if t.is_file() {
                        agy.push((t.clone(), file_mtime_ms(&t)));
                    }
                } else if p.extension().is_some_and(|x| x == "jsonl") {
                    agy.push((p.clone(), file_mtime_ms(&p)));
                }
            }
        }
    }
    agy.sort_by(|a, b| b.1.cmp(&a.1));
    agy.truncate(limit_per_harness);
    all.extend(agy);

    // Claude Code: `<root>/<encoded-project>/*.jsonl` or `<root>/*.jsonl`.
    let mut claude = Vec::new();
    let encoded_repo = encode_claude_project_dir(repo);
    for dir in &roots.claude_dirs {
        if !dir.exists() {
            continue;
        }
        let exact_proj = dir.join(&encoded_repo);
        if exact_proj.is_dir() {
            gather_jsonl_recursive(&exact_proj, 2, &mut claude);
        }
        gather_jsonl_recursive(dir, 2, &mut claude);
    }
    claude.sort_by(|a, b| b.1.cmp(&a.1));
    claude.dedup_by(|a, b| a.0 == b.0);
    claude.truncate(limit_per_harness);
    all.extend(claude);

    // Codex: `<root>/YYYY/MM/DD/rollout-*.jsonl` or `<root>/*.jsonl`.
    let mut codex = Vec::new();
    for dir in &roots.codex_dirs {
        if dir.exists() {
            gather_jsonl_recursive(dir, 4, &mut codex);
        }
    }
    codex.sort_by(|a, b| b.1.cmp(&a.1));
    codex.truncate(limit_per_harness);
    all.extend(codex);

    all.sort_by(|a, b| b.1.cmp(&a.1));
    all
}

fn encode_claude_project_dir(repo: &Path) -> String {
    repo.to_string_lossy()
        .chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c })
        .collect()
}

fn gather_jsonl_recursive(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, u64)>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            gather_jsonl_recursive(&p, depth - 1, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push((p.clone(), file_mtime_ms(&p)));
        }
    }
}

fn file_mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Auto-detect harness JSONL schema (`Antigravity`, `ClaudeCode`, `Codex`) and parse into normalized turns.
pub fn ingest_transcript_file(path: &Path, repo_root: Option<&Path>) -> Result<ParsedTranscript, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("read transcript {}: {e}", path.display()))?;
    let mut lines = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
            lines.push(val);
        }
    }
    if lines.is_empty() {
        return Err(format!("transcript `{}` has no JSONL entries", path.display()));
    }

    let kind = detect_transcript_kind(&lines);
    let mut parsed = match kind {
        HarnessKind::Antigravity => parse_antigravity_jsonl(path, &lines),
        HarnessKind::ClaudeCode => parse_claude_jsonl(path, &lines),
        HarnessKind::Codex => parse_codex_jsonl(path, &lines),
        HarnessKind::Manual => parse_antigravity_jsonl(path, &lines),
    };

    // Normalize touched paths relative to repo_root when provided.
    let mut dummy_stats = RedactionStats::default();
    if repo_root.is_some() {
        parsed.touched_files = normalize_touched_paths(&parsed.touched_files, repo_root, &mut dummy_stats);
    }
    Ok(parsed)
}

fn detect_transcript_kind(entries: &[serde_json::Value]) -> HarnessKind {
    for v in entries.iter().take(12) {
        if v.get("step_index").is_some() || v.get("source").and_then(|s| s.as_str()).is_some_and(|s| matches!(s, "SYSTEM_SDK" | "SYSTEM" | "MODEL" | "USER")) {
            return HarnessKind::Antigravity;
        }
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if matches!(ty, "session_meta" | "response_item" | "turn_context" | "event_msg") {
            return HarnessKind::Codex;
        }
        if v.get("sessionId").is_some() || matches!(ty, "user" | "assistant" | "queue-operation") {
            return HarnessKind::ClaudeCode;
        }
    }
    HarnessKind::Antigravity
}

fn parse_antigravity_jsonl(path: &Path, entries: &[serde_json::Value]) -> ParsedTranscript {
    let mut model = String::new();
    let mut prompts = Vec::new();
    let mut fallback_system_prompts = Vec::new();
    let mut steps = Vec::new();
    let mut touched = BTreeSet::new();
    let mut rules = BTreeSet::new();
    let mut start_ms = u64::MAX;
    let mut end_ms = 0u64;

    // Derive conversation id if located at `.../brain/<conv_id>/.system_generated/logs/transcript.jsonl`.
    let session_id = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned());

    for v in entries {
        let source = v.get("source").and_then(|s| s.as_str()).unwrap_or("");
        let ty = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
        let ts_str = v.get("created_at").and_then(|s| s.as_str()).map(str::to_string);
        if let Some(ref ts) = ts_str {
            if let Some(ms) = parse_iso8601_to_ms(ts) {
                start_ms = start_ms.min(ms);
                end_ms = end_ms.max(ms);
            }
        }
        if let Some(m) = v.get("model").and_then(|s| s.as_str()) {
            if !m.is_empty() {
                model = m.to_string();
            }
        }

        let content = v.get("content").and_then(|s| s.as_str()).unwrap_or("");
        for r in extract_cited_rules(content) {
            rules.insert(r);
        }

        if source == "USER" || ty == "USER_INPUT" {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                prompts.push(truncate_chars(trimmed, 1500));
                steps.push(TraceStep {
                    role: "user".to_string(),
                    timestamp: ts_str.clone(),
                    text: truncate_chars(trimmed, 1500),
                    tool_calls: Vec::new(),
                });
            }
        } else if source == "SYSTEM" && ty == "SYSTEM_MESSAGE" && content.contains("content=") {
            // Subagent prompt message format
            if let Some(idx) = content.find("content=") {
                let body = content[idx + 8..].trim();
                if !body.is_empty() {
                    fallback_system_prompts.push(truncate_chars(body, 1500));
                }
            }
        } else if source == "MODEL" {
            let mut tool_calls = Vec::new();
            if let Some(arr) = v.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in arr {
                    let name = tc
                        .get("name")
                        .or_else(|| tc.get("tool_name"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let mut paths = Vec::new();
                    extract_paths_from_value(tc, &mut paths);
                    for p in &paths {
                        touched.insert(p.clone());
                    }
                    tool_calls.push(ToolCallSummary {
                        name,
                        target_paths: paths,
                        summary: None,
                    });
                }
            }
            let text_raw = if !content.is_empty() {
                content
            } else {
                v.get("thinking").and_then(|s| s.as_str()).unwrap_or("")
            };
            for r in extract_cited_rules(text_raw) {
                rules.insert(r);
            }
            if !text_raw.trim().is_empty() || !tool_calls.is_empty() {
                steps.push(TraceStep {
                    role: "assistant".to_string(),
                    timestamp: ts_str,
                    text: truncate_chars(text_raw.trim(), 800),
                    tool_calls,
                });
            }
        }
    }

    if prompts.is_empty() {
        prompts = fallback_system_prompts;
    }

    ParsedTranscript {
        path: path.to_path_buf(),
        harness: HarnessKind::Antigravity,
        model: if model.is_empty() { "unknown".to_string() } else { model },
        session_id,
        cwds: Vec::new(),
        start_ms: if start_ms == u64::MAX { 0 } else { start_ms },
        end_ms,
        prompts,
        steps: cap_steps(steps),
        touched_files: touched.into_iter().collect(),
        cited_rules: sort_rule_ids(rules),
    }
}

fn parse_claude_jsonl(path: &Path, entries: &[serde_json::Value]) -> ParsedTranscript {
    let mut model = String::new();
    let mut session_id = None;
    let mut cwds = BTreeSet::new();
    let mut prompts = Vec::new();
    let mut steps = Vec::new();
    let mut touched = BTreeSet::new();
    let mut rules = BTreeSet::new();
    let mut start_ms = u64::MAX;
    let mut end_ms = 0u64;

    for v in entries {
        if session_id.is_none() {
            session_id = v.get("sessionId").and_then(|s| s.as_str()).map(str::to_string);
        }
        if let Some(cwd) = v.get("cwd").and_then(|s| s.as_str()) {
            if !cwd.is_empty() {
                cwds.insert(cwd.to_string());
            }
        }
        let ts_str = v.get("timestamp").and_then(|s| s.as_str()).map(str::to_string);
        if let Some(ref ts) = ts_str {
            if let Some(ms) = parse_iso8601_to_ms(ts) {
                start_ms = start_ms.min(ms);
                end_ms = end_ms.max(ms);
            }
        }
        let ty = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
        if let Some(m) = v
            .get("message")
            .and_then(|m| m.get("model"))
            .or_else(|| v.get("requestedModel"))
            .and_then(|s| s.as_str())
        {
            if !m.is_empty() {
                model = m.to_string();
            }
        }

        if ty == "user" {
            let mut text_parts = Vec::new();
            if let Some(content) = v.get("message").and_then(|m| m.get("content")) {
                collect_claude_text(content, &mut text_parts);
            }
            let combined = text_parts.join("\n").trim().to_string();
            if !combined.is_empty() {
                for r in extract_cited_rules(&combined) {
                    rules.insert(r);
                }
                prompts.push(truncate_chars(&combined, 1500));
                steps.push(TraceStep {
                    role: "user".to_string(),
                    timestamp: ts_str,
                    text: truncate_chars(&combined, 1500),
                    tool_calls: Vec::new(),
                });
            }
        } else if ty == "assistant" {
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();
            if let Some(arr) = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in arr {
                    let btype = block.get("type").and_then(|s| s.as_str()).unwrap_or("");
                    if btype == "text" {
                        if let Some(t) = block.get("text").and_then(|s| s.as_str()) {
                            text_parts.push(t.to_string());
                        }
                    } else if btype == "tool_use" {
                        let name = block
                            .get("name")
                            .and_then(|s| s.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let mut paths = Vec::new();
                        if let Some(inp) = block.get("input") {
                            extract_paths_from_value(inp, &mut paths);
                        }
                        for p in &paths {
                            touched.insert(p.clone());
                        }
                        tool_calls.push(ToolCallSummary {
                            name,
                            target_paths: paths,
                            summary: None,
                        });
                    }
                }
            } else if let Some(s) = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
            {
                text_parts.push(s.to_string());
            }
            let combined = text_parts.join("\n").trim().to_string();
            for r in extract_cited_rules(&combined) {
                rules.insert(r);
            }
            if !combined.is_empty() || !tool_calls.is_empty() {
                steps.push(TraceStep {
                    role: "assistant".to_string(),
                    timestamp: ts_str,
                    text: truncate_chars(&combined, 800),
                    tool_calls,
                });
            }
        }
    }

    ParsedTranscript {
        path: path.to_path_buf(),
        harness: HarnessKind::ClaudeCode,
        model: if model.is_empty() { "unknown".to_string() } else { model },
        session_id,
        cwds: cwds.into_iter().collect(),
        start_ms: if start_ms == u64::MAX { 0 } else { start_ms },
        end_ms,
        prompts,
        steps: cap_steps(steps),
        touched_files: touched.into_iter().collect(),
        cited_rules: sort_rule_ids(rules),
    }
}

fn collect_claude_text(val: &serde_json::Value, out: &mut Vec<String>) {
    if let Some(s) = val.as_str() {
        out.push(s.to_string());
    } else if let Some(arr) = val.as_array() {
        for item in arr {
            if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                    out.push(t.to_string());
                }
            }
        }
    }
}

fn parse_codex_jsonl(path: &Path, entries: &[serde_json::Value]) -> ParsedTranscript {
    let mut model = String::new();
    let mut session_id = None;
    let mut cwds = BTreeSet::new();
    let mut prompts = Vec::new();
    let mut steps = Vec::new();
    let mut touched = BTreeSet::new();
    let mut rules = BTreeSet::new();
    let mut start_ms = u64::MAX;
    let mut end_ms = 0u64;

    for v in entries {
        let ts_str = v.get("timestamp").and_then(|s| s.as_str()).map(str::to_string);
        if let Some(ref ts) = ts_str {
            if let Some(ms) = parse_iso8601_to_ms(ts) {
                start_ms = start_ms.min(ms);
                end_ms = end_ms.max(ms);
            }
        }
        let ty = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
        let payload = v.get("payload");

        match ty {
            "session_meta" => {
                if let Some(p) = payload {
                    if session_id.is_none() {
                        session_id = p
                            .get("id")
                            .or_else(|| p.get("session_id"))
                            .and_then(|s| s.as_str())
                            .map(str::to_string);
                    }
                    if let Some(cwd) = p.get("cwd").and_then(|s| s.as_str()) {
                        if !cwd.is_empty() {
                            cwds.insert(cwd.to_string());
                        }
                    }
                }
            }
            "turn_context" | "token_usage_record" => {
                if let Some(p) = payload {
                    if let Some(m) = p.get("model").and_then(|s| s.as_str()) {
                        if !m.is_empty() {
                            model = m.to_string();
                        }
                    }
                    if let Some(cwd) = p.get("cwd").and_then(|s| s.as_str()) {
                        if !cwd.is_empty() {
                            cwds.insert(cwd.to_string());
                        }
                    }
                }
            }
            "response_item" => {
                if let Some(p) = payload {
                    let item_type = p.get("type").and_then(|s| s.as_str()).unwrap_or("");
                    let role = p.get("role").and_then(|s| s.as_str()).unwrap_or("");
                    if item_type == "function_call" || item_type == "custom_tool_call" {
                        let name = p
                            .get("name")
                            .and_then(|s| s.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let mut paths = Vec::new();
                        if let Some(args) = p.get("arguments").or_else(|| p.get("input")) {
                            if let Some(s) = args.as_str() {
                                if let Ok(parsed_args) = serde_json::from_str::<serde_json::Value>(s) {
                                    extract_paths_from_value(&parsed_args, &mut paths);
                                }
                            } else {
                                extract_paths_from_value(args, &mut paths);
                            }
                        }
                        for fp in &paths {
                            touched.insert(fp.clone());
                        }
                        steps.push(TraceStep {
                            role: "tool".to_string(),
                            timestamp: ts_str,
                            text: String::new(),
                            tool_calls: vec![ToolCallSummary {
                                name,
                                target_paths: paths,
                                summary: None,
                            }],
                        });
                    } else if role == "user" || role == "assistant" {
                        let mut text_parts = Vec::new();
                        if let Some(c) = p.get("content") {
                            collect_codex_text(c, &mut text_parts);
                        }
                        let combined = text_parts.join("\n").trim().to_string();
                        if !combined.is_empty() {
                            for r in extract_cited_rules(&combined) {
                                rules.insert(r);
                            }
                            if role == "user" {
                                prompts.push(truncate_chars(&combined, 1500));
                            }
                            steps.push(TraceStep {
                                role: role.to_string(),
                                timestamp: ts_str,
                                text: truncate_chars(&combined, 800),
                                tool_calls: Vec::new(),
                            });
                        }
                    }
                }
            }
            "event_msg" => {
                if let Some(p) = payload {
                    let ev_ty = p.get("type").and_then(|s| s.as_str()).unwrap_or("");
                    if ev_ty == "user_message" {
                        if let Some(msg) = p.get("message").and_then(|s| s.as_str()) {
                            let trimmed = msg.trim();
                            if !trimmed.is_empty() {
                                for r in extract_cited_rules(trimmed) {
                                    rules.insert(r);
                                }
                                prompts.push(truncate_chars(trimmed, 1500));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    ParsedTranscript {
        path: path.to_path_buf(),
        harness: HarnessKind::Codex,
        model: if model.is_empty() { "unknown".to_string() } else { model },
        session_id,
        cwds: cwds.into_iter().collect(),
        start_ms: if start_ms == u64::MAX { 0 } else { start_ms },
        end_ms,
        prompts,
        steps: cap_steps(steps),
        touched_files: touched.into_iter().collect(),
        cited_rules: sort_rule_ids(rules),
    }
}

fn collect_codex_text(val: &serde_json::Value, out: &mut Vec<String>) {
    if let Some(s) = val.as_str() {
        out.push(s.to_string());
    } else if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                out.push(t.to_string());
            }
        }
    }
}

fn extract_paths_from_value(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "path"
                        | "file_path"
                        | "target_file"
                        | "targetfile"
                        | "target_path"
                        | "targetpath"
                        | "absolute_path"
                        | "filename"
                        | "file"
                ) {
                    if let Some(s) = v.as_str() {
                        if !s.trim().is_empty() {
                            out.push(s.trim().to_string());
                        }
                    }
                } else {
                    extract_paths_from_value(v, out);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                extract_paths_from_value(item, out);
            }
        }
        _ => {}
    }
}

fn cap_steps(mut steps: Vec<TraceStep>) -> Vec<TraceStep> {
    const MAX_STEPS: usize = 64;
    if steps.len() > MAX_STEPS {
        let drop_n = steps.len() - MAX_STEPS;
        steps.drain(0..drop_n);
    }
    steps
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}...")
}

// ---------------------------------------------------------------------------
// Content-Addressed Storage, Trailers, Blame, Verify & Backfill
// ---------------------------------------------------------------------------

pub fn trace_tree_entry_path(trace_id: &str) -> String {
    let prefix = &trace_id[..trace_id.len().min(2)];
    format!("{prefix}/{trace_id}.json")
}

/// Scrub, verify clean, hash into Git ODB (`git hash-object -w`), and anchor in `refs/graft/traces`.
/// Caller must hold `.graft/lock`.
pub fn store_trace(
    repo: &Path,
    gdir: &Path,
    graft_dir: &Path,
    trace: &mut SessionTrace,
) -> Result<StoredTrace, String> {
    trace.scrub(Some(repo));
    verify_trace_clean(trace)?;
    let bytes = trace.canonical_json()?;
    let trace_id = git::hash_bytes_object(repo, gdir, &bytes)?;
    let entry_path = trace_tree_entry_path(&trace_id);
    let idx = graft_dir.join("tmp").join(format!("trace-{}.idx", std::process::id()));
    let _ = git::upsert_ref_tree_blob(
        repo,
        gdir,
        TRACES_REF,
        &entry_path,
        &trace_id,
        &format!("graft-trace: store {trace_id}"),
        &idx,
    )?;
    Ok(StoredTrace {
        trace_ref: format!("{TRACES_REF}:{entry_path}"),
        trace_id,
        trace: trace.clone(),
    })
}

/// Load a `SessionTrace` from Git ODB and verify its content hash + cleanliness.
pub fn load_and_verify_trace(
    repo: &Path,
    gdir: &Path,
    trace_id: &str,
) -> Result<StoredTrace, String> {
    validate_hash_hex(trace_id)?;
    let bytes = git::cat_file_blob(repo, gdir, trace_id).or_else(|_| {
        let ep = trace_tree_entry_path(trace_id);
        git::read_ref_tree_blob(repo, gdir, TRACES_REF, &ep)
            .ok_or_else(|| format!("trace `{trace_id}` not found in Git ODB or {TRACES_REF}"))
    })?;
    let trace: SessionTrace = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse SessionTrace `{trace_id}`: {e}"))?;
    verify_trace_clean(&trace)?;
    Ok(StoredTrace {
        trace_ref: format!("{TRACES_REF}:{}", trace_tree_entry_path(trace_id)),
        trace_id: trace_id.to_string(),
        trace,
    })
}

fn validate_hash_hex(h: &str) -> Result<(), String> {
    if !(h.len() == 40 || h.len() == 64) || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid trace hash `{h}`"));
    }
    Ok(())
}

pub fn format_commit_message_with_provenance(
    message: &str,
    human: bool,
    stored: Option<&StoredTrace>,
) -> String {
    let base = message.trim_end();
    if human {
        if extract_trailer(base, TRAILER_ORIGIN).is_some() {
            return base.to_string();
        }
        return format!("{base}\n\n{TRAILER_ORIGIN}: human");
    }
    if let Some(st) = stored {
        let mut out = base.to_string();
        if extract_trailer(base, TRAILER_TRACE).is_none() {
            out.push_str(&format!(
                "\n\n{TRAILER_TRACE}: {}\n{TRAILER_AUTHOR}: {} (@{})\n{TRAILER_HARNESS}: {} ({})",
                st.trace_id,
                st.trace.contributor.author_name,
                st.trace.contributor.author_handle,
                st.trace.contributor.harness,
                st.trace.contributor.model
            ));
        }
        return out;
    }
    base.to_string()
}

pub fn extract_trailer(commit_message: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    for line in commit_message.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(val) = trimmed.strip_prefix(&prefix) {
            let v = val.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

pub fn lookup_backfilled_trace_id(repo: &Path, gdir: &Path, commit_oid: &str) -> Option<String> {
    let bytes = git::read_ref_tree_blob(repo, gdir, TRACE_LINKS_REF, commit_oid)?;
    let s = String::from_utf8_lossy(&bytes).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn link_commit_backfill_trace(
    repo: &Path,
    gdir: &Path,
    graft_dir: &Path,
    commit_oid: &str,
    trace_id: &str,
) -> Result<(), String> {
    let blob_oid = git::hash_bytes_object(repo, gdir, format!("{trace_id}\n").as_bytes())?;
    let idx = graft_dir.join("tmp").join(format!("tlink-{}.idx", std::process::id()));
    git::upsert_ref_tree_blob(
        repo,
        gdir,
        TRACE_LINKS_REF,
        commit_oid,
        &blob_oid,
        &format!("graft-trace: backfill link {commit_oid} -> {trace_id}"),
        &idx,
    )?;
    Ok(())
}

/// Query provenance for `<file>:<line>` via `git blame` + `Graft-Trace` or `refs/graft/trace-links`.
pub fn blame_why(
    repo: &Path,
    gdir: &Path,
    target: &str,
) -> Result<BlameWhy, String> {
    let (file, line) = parse_file_line(target)?;
    let info = git::blame_line(repo, gdir, &file, line)?;
    let meta = git::commit_meta(repo, gdir, &info.commit_oid)?;

    if let Some(tid) = extract_trailer(&meta.message, TRAILER_TRACE) {
        let stored = load_and_verify_trace(repo, gdir, &tid)?;
        let t = stored.trace;
        return Ok(BlameWhy {
            file,
            line,
            code: info.code,
            commit: meta.oid,
            commit_summary: meta.message.lines().next().unwrap_or("").to_string(),
            origin: if t.backfilled {
                "backfilled".to_string()
            } else {
                "agent_traced".to_string()
            },
            author_name: t.contributor.author_name,
            author_handle: t.contributor.author_handle,
            harness: Some(t.contributor.harness),
            model: Some(t.contributor.model),
            timestamp: t.contributor.timestamp,
            prompt: t.prompts.first().cloned(),
            cited_rules: t.cited_rules,
            verification: t.verification,
            trace_id: Some(stored.trace_id),
            trace_ref: Some(stored.trace_ref),
        });
    }

    if let Some(tid) = lookup_backfilled_trace_id(repo, gdir, &meta.oid) {
        let stored = load_and_verify_trace(repo, gdir, &tid)?;
        let t = stored.trace;
        return Ok(BlameWhy {
            file,
            line,
            code: info.code,
            commit: meta.oid,
            commit_summary: meta.message.lines().next().unwrap_or("").to_string(),
            origin: "backfilled".to_string(),
            author_name: t.contributor.author_name,
            author_handle: t.contributor.author_handle,
            harness: Some(t.contributor.harness),
            model: Some(t.contributor.model),
            timestamp: t.contributor.timestamp,
            prompt: t.prompts.first().cloned(),
            cited_rules: t.cited_rules,
            verification: t.verification,
            trace_id: Some(stored.trace_id),
            trace_ref: Some(stored.trace_ref),
        });
    }

    let is_human = extract_trailer(&meta.message, TRAILER_ORIGIN).as_deref() == Some("human");
    let handle = extract_handle_from_email(&meta.author_email)
        .unwrap_or_else(|| normalize_handle(&meta.author_name));
    Ok(BlameWhy {
        file,
        line,
        code: info.code,
        commit: meta.oid,
        commit_summary: meta.message.lines().next().unwrap_or("").to_string(),
        origin: if is_human {
            "human".to_string()
        } else {
            "untraced_legacy".to_string()
        },
        author_name: meta.author_name,
        author_handle: handle,
        harness: None,
        model: None,
        timestamp: format_iso8601_ms(meta.ts_secs * 1000),
        prompt: None,
        cited_rules: extract_cited_rules(&meta.message),
        verification: VerificationRecord::default(),
        trace_id: None,
        trace_ref: None,
    })
}

pub fn parse_file_line(spec: &str) -> Result<(String, usize), String> {
    let (file, line_part) = spec
        .rsplit_once(':')
        .ok_or_else(|| format!("expected `<file>:<line>`, got `{spec}`"))?;
    let line_str = line_part.split('-').next().unwrap_or(line_part);
    let line = line_str
        .parse::<usize>()
        .map_err(|_| format!("invalid line number `{line_part}` in `{spec}`"))?;
    if file.is_empty() || line == 0 {
        return Err(format!("invalid `<file>:<line>` spec `{spec}`"));
    }
    Ok((file.trim_start_matches("./").to_string(), line))
}

/// Mechanical push/commit verification gate over a commit range.
/// Rejects any commit after `cutoff_oid` missing a valid `Graft-Trace` (or `Graft-Origin: human`).
pub fn verify_commit_range(
    repo: &Path,
    gdir: &Path,
    range: &str,
    cutoff_oid: Option<&str>,
) -> Result<TraceVerifyReport, String> {
    let commits = git::list_commits_range(repo, gdir, range, None)?;
    let mut entries = Vec::with_capacity(commits.len());
    let mut violations = 0usize;

    for oid in commits {
        let meta = git::commit_meta(repo, gdir, &oid)?;
        if let Some(tid) = extract_trailer(&meta.message, TRAILER_TRACE) {
            match load_and_verify_trace(repo, gdir, &tid) {
                Ok(_) => entries.push(TraceVerifyEntry {
                    commit: oid,
                    status: "valid".to_string(),
                    trace_id: Some(tid),
                    reason: None,
                }),
                Err(e) => {
                    violations += 1;
                    entries.push(TraceVerifyEntry {
                        commit: oid,
                        status: "invalid".to_string(),
                        trace_id: Some(tid),
                        reason: Some(e),
                    });
                }
            }
            continue;
        }

        if extract_trailer(&meta.message, TRAILER_ORIGIN).as_deref() == Some("human") {
            entries.push(TraceVerifyEntry {
                commit: oid,
                status: "human".to_string(),
                trace_id: None,
                reason: None,
            });
            continue;
        }

        if let Some(tid) = lookup_backfilled_trace_id(repo, gdir, &oid) {
            match load_and_verify_trace(repo, gdir, &tid) {
                Ok(_) => entries.push(TraceVerifyEntry {
                    commit: oid,
                    status: "backfilled".to_string(),
                    trace_id: Some(tid),
                    reason: None,
                }),
                Err(e) => {
                    violations += 1;
                    entries.push(TraceVerifyEntry {
                        commit: oid,
                        status: "invalid".to_string(),
                        trace_id: Some(tid),
                        reason: Some(e),
                    });
                }
            }
            continue;
        }

        if let Some(cutoff) = cutoff_oid {
            if git::is_ancestor(repo, gdir, &oid, cutoff) {
                entries.push(TraceVerifyEntry {
                    commit: oid,
                    status: "pre_cutoff".to_string(),
                    trace_id: None,
                    reason: None,
                });
                continue;
            }
        }

        violations += 1;
        entries.push(TraceVerifyEntry {
            commit: oid,
            status: "invalid".to_string(),
            trace_id: None,
            reason: Some(
                "missing `Graft-Trace: <hash>` or `Graft-Origin: human` trailer".to_string(),
            ),
        });
    }

    Ok(TraceVerifyReport {
        ok: violations == 0,
        range: range.to_string(),
        cutoff_oid: cutoff_oid.map(str::to_string),
        checked: entries.len(),
        violations,
        entries,
    })
}

/// Optional historical backfill matching existing Git commits by timestamp + touched file paths
/// against local Antigravity, Claude Code, and Codex transcripts into `refs/graft/trace-links`.
pub fn backfill_traces(
    repo: &Path,
    gdir: &Path,
    graft_dir: &Path,
    limit: Option<usize>,
    dry_run: bool,
) -> Result<BackfillReport, String> {
    let roots = AdapterRoots::from_env();
    let transcripts = collect_all_transcripts(repo, &roots, 200);
    let commits = git::list_commits_range(repo, gdir, "HEAD", limit)?;

    let mut skipped_already_traced = 0usize;
    let mut unmatched = 0usize;
    let mut matches = Vec::new();

    for oid in &commits {
        let meta = git::commit_meta(repo, gdir, oid)?;
        if extract_trailer(&meta.message, TRAILER_TRACE).is_some()
            || extract_trailer(&meta.message, TRAILER_ORIGIN).as_deref() == Some("human")
            || lookup_backfilled_trace_id(repo, gdir, oid).is_some()
        {
            skipped_already_traced += 1;
            continue;
        }

        let commit_files = git::commit_touched_files(repo, gdir, oid)?;
        if commit_files.is_empty() || transcripts.is_empty() {
            unmatched += 1;
            continue;
        }
        let commit_ms = meta.ts_secs * 1000;
        let commit_set: BTreeSet<&str> = commit_files.iter().map(String::as_str).collect();

        // Score candidate transcripts by file overlap + timestamp proximity.
        let mut best: Option<(i64, usize, Vec<String>, i64, &ParsedTranscript)> = None;
        for tr in &transcripts {
            let t_start = if tr.start_ms > 0 { tr.start_ms } else { tr.end_ms };
            let t_end = if tr.end_ms > 0 { tr.end_ms } else { tr.start_ms };
            if t_start == 0 && t_end == 0 {
                continue;
            }
            // Allow commit within [start - 5m, end + 60m].
            let min_ms = t_start.saturating_sub(5 * 60 * 1000);
            let max_ms = t_end.saturating_add(60 * 60 * 1000);
            if commit_ms < min_ms || commit_ms > max_ms {
                continue;
            }

            let mut matched_files = Vec::new();
            for f in &tr.touched_files {
                if commit_set.contains(f.as_str()) {
                    matched_files.push(f.clone());
                }
            }
            if matched_files.is_empty() {
                continue;
            }
            let delta_secs = ((commit_ms as i64) - (t_end as i64)) / 1000;
            let time_penalty = delta_secs.abs() / 60;
            let score = (matched_files.len() as i64) * 1000 - time_penalty;
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, matched_files.len(), matched_files, delta_secs, tr));
            }
        }

        let Some((_, overlap_count, matched_files, delta_secs, tr)) = best else {
            unmatched += 1;
            continue;
        };

        let confidence = if overlap_count == commit_files.len() && delta_secs.abs() <= 900 {
            "high".to_string()
        } else {
            "medium".to_string()
        };

        let mut trace = SessionTrace {
            version: TRACE_SCHEMA_VERSION,
            contributor: Contributor {
                author_name: if meta.author_name.is_empty() {
                    "unknown".to_string()
                } else {
                    meta.author_name.clone()
                },
                author_handle: extract_handle_from_email(&meta.author_email)
                    .unwrap_or_else(|| normalize_handle(&meta.author_name)),
                harness: tr.harness.as_str().to_string(),
                model: tr.model.clone(),
                timestamp: format_iso8601_ms(commit_ms),
                ts_ms: commit_ms,
                workspace_id: None,
                session_id: tr.session_id.clone(),
            },
            base_commit: meta.parents.first().cloned(),
            target_branch: None,
            summary: meta.message.lines().next().unwrap_or("historical commit").to_string(),
            prompts: tr.prompts.clone(),
            cited_rules: tr.cited_rules.clone(),
            touched_files: commit_files,
            steps: tr.steps.clone(),
            verification: VerificationRecord::default(),
            backfilled: true,
            backfill_confidence: Some(confidence.clone()),
            redactions: RedactionStats::default(),
        };

        let trace_id = if dry_run {
            trace.scrub(Some(repo));
            verify_trace_clean(&trace)?;
            let bytes = trace.canonical_json()?;
            git::hash_bytes_object(repo, gdir, &bytes)?
        } else {
            let stored = store_trace(repo, gdir, graft_dir, &mut trace)?;
            link_commit_backfill_trace(repo, gdir, graft_dir, oid, &stored.trace_id)?;
            stored.trace_id
        };

        matches.push(BackfillMatch {
            commit: oid.clone(),
            commit_summary: meta.message.lines().next().unwrap_or("").to_string(),
            trace_id,
            harness: tr.harness.as_str().to_string(),
            confidence,
            matched_files,
            time_delta_secs: delta_secs,
        });
    }

    Ok(BackfillReport {
        scanned_commits: commits.len(),
        skipped_already_traced,
        matched: matches.len(),
        unmatched,
        dry_run,
        pre_trace_note: "Pre-trace Git history is non-blocking: `refs/graft/trace-links` attaches backfilled SessionTraces without rewriting commit SHAs, and `trace_cutoff_oid` isolates legacy history from the post-adoption commit/push gate.".to_string(),
        matches,
    })
}

// ---------------------------------------------------------------------------
// Time Utilities (pure std, zero external crates)
// ---------------------------------------------------------------------------

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn format_iso8601_ms(ts_ms: u64) -> String {
    let secs = (ts_ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

pub fn parse_iso8601_to_ms(s: &str) -> Option<u64> {
    // Expect `YYYY-MM-DDTHH:MM:SS(.frac)?(Z|+HH:MM|-HH:MM)`
    let s = s.trim();
    if s.len() < 20 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    let days = days_from_civil(year, month, day)?;
    let mut total_secs = days * 86_400 + hour * 3600 + min * 60 + sec;

    let mut rest = &s[19..];
    let mut millis = 0i64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits: String = after_dot.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let padded = format!("{digits:0<3}");
            millis = padded[..3].parse().unwrap_or(0);
            rest = &after_dot[digits.len()..];
        }
    }
    if let Some(off) = rest.strip_prefix('+').or_else(|| rest.strip_prefix('-')) {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        if let Some((oh, om)) = off.split_once(':') {
            let h: i64 = oh.parse().unwrap_or(0);
            let m: i64 = om.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
            total_secs -= sign * (h * 3600 + m * 60);
        }
    }
    if total_secs < 0 {
        return None;
    }
    Some((total_secs as u64) * 1000 + (millis as u64))
}

fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubber_redacts_secrets_pii_home_prefixes_while_preserving_identity() {
        let repo = PathBuf::from("/Users/alice/work/graft");
        let raw = "\
Prompt for [R12] and [R42]:
Path inside repo: /Users/alice/work/graft/src/lib.rs
Other local path: /Users/alice/.ssh/id_ed25519 and /home/bob/secrets.txt
API_KEY=super_secret_env_value_123
Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c
OpenAI: sk-proj-abcdefghijklmnopqrstuvwxyz123456
GitHub: ghp_1234567890abcdefghijklmnopqrstuv
DB: postgres://admin:p4ssw0rd@db.internal:5432/prod
Email alice.personal@gmail.com phone +1-415-555-0192 card 4532-0151-1283-0366
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmU=
-----END OPENSSH PRIVATE KEY-----
";
        let mut trace = SessionTrace {
            version: TRACE_SCHEMA_VERSION,
            contributor: Contributor {
                author_name: "Alice Example".to_string(),
                author_handle: "alice-dev".to_string(),
                harness: "claude-code".to_string(),
                model: "claude-opus-4-6".to_string(),
                timestamp: "2026-12-13T01:46:23Z".to_string(),
                ts_ms: 1797126383000,
                workspace_id: Some("w1".to_string()),
                session_id: Some("sess-1".to_string()),
            },
            base_commit: None,
            target_branch: Some("main".to_string()),
            summary: "Fix auth [R12]".to_string(),
            prompts: vec![raw.to_string()],
            cited_rules: Vec::new(),
            touched_files: vec!["/Users/alice/work/graft/src/lib.rs".to_string()],
            steps: Vec::new(),
            verification: VerificationRecord::default(),
            backfilled: false,
            backfill_confidence: None,
            redactions: RedactionStats::default(),
        };

        trace.scrub(Some(&repo));
        verify_trace_clean(&trace).expect("must pass clean gate");

        let p = &trace.prompts[0];
        assert!(p.contains("src/lib.rs"), "repo-relative path preserved: {p}");
        assert!(p.contains("~/.ssh/id_ed25519"), "home prefix normalized: {p}");
        assert!(p.contains("~/secrets.txt"), "linux home normalized: {p}");
        assert!(!p.contains("/Users/"));
        assert!(!p.contains("/home/"));
        assert!(!p.contains("super_secret_env_value_123"));
        assert!(!p.contains("sk-proj-"));
        assert!(!p.contains("ghp_123456"));
        assert!(!p.contains("p4ssw0rd"));
        assert!(!p.contains("alice.personal@gmail.com"));
        assert!(!p.contains("555-0192"));
        assert!(!p.contains("4532-0151-1283-0366"));
        assert!(!p.contains("BEGIN OPENSSH PRIVATE KEY"));
        assert!(!p.contains("eyJhbGciOi"));

        // Contributor identity and rules MUST remain intact!
        assert_eq!(trace.contributor.author_name, "Alice Example");
        assert_eq!(trace.contributor.author_handle, "alice-dev");
        assert_eq!(trace.contributor.harness, "claude-code");
        assert_eq!(trace.contributor.model, "claude-opus-4-6");
        assert_eq!(trace.cited_rules, vec!["R12", "R42"]);
        assert_eq!(trace.touched_files, vec!["src/lib.rs"]);
        assert!(trace.redactions.secrets >= 5);
        assert!(trace.redactions.pii >= 3);
        assert!(trace.redactions.home_paths >= 3);
    }

    #[test]
    fn extracts_github_noreply_handle() {
        assert_eq!(
            extract_handle_from_email("173673706+evan1liu@users.noreply.github.com"),
            Some("evan1liu".to_string())
        );
        assert_eq!(
            extract_handle_from_email("alice@company.com"),
            Some("alice".to_string())
        );
    }

    #[test]
    fn iso8601_roundtrip() {
        let ms = parse_iso8601_to_ms("2026-12-13T01:46:23Z").unwrap();
        assert_eq!(format_iso8601_ms(ms), "2026-12-13T01:46:23Z");
    }
}
