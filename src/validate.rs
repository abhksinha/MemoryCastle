//! Shared journal note validation executed before any DB/index mutation.
//!
//! Structural rules block saving invalid dated decision notes so an invalid
//! draft or edit can never overwrite a previously valid indexed decision.
//! Historical notes already in the store and living trackers (no date) remain
//! readable and unaffected. Style/length guidance stays advisory (warnings).

use crate::{chunk, draft, store};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ValidationIssue {
    pub rule: &'static str,
    pub path: String,
    pub line: u32,
    pub severity: Severity,
    pub message: String,
    pub hint: String,
}

impl ValidationIssue {
    pub fn format_cli(&self) -> String {
        format!(
            "{} {}:{} — {}. {}",
            self.rule, self.path, self.line, self.message, self.hint
        )
    }
}

/// True when `rel_path` / `content` identifies a non-dated operational guide
/// or living reference map rather than a dated decision note (`YYYY-MM-DD-*`).
pub fn is_guide_note(rel_path: &str, content: &str) -> bool {
    let stem = Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if has_date_prefix(&stem) {
        return false;
    }
    if stem.starts_with("how-to-")
        || stem.ends_with("-guide")
        || stem == "guide"
        || stem.ends_with("-map")
        || stem == "readme"
    {
        return true;
    }
    content
        .lines()
        .take(10)
        .any(|l| {
            let low = l.to_ascii_lowercase();
            low.contains("living guide") || low.contains("reference guide") || low.contains("operations guide")
        })
}

fn has_date_prefix(stem: &str) -> bool {
    let b = stem.as_bytes();
    b.len() >= 11
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'-'
}

/// True when `rel_path` or `content` identifies a dated decision note rather
/// than a living tracker (`app-bugs.md`, `progress.md`) or operational guide
/// (`how-to-manage-the-server.md`).
pub fn is_dated_note(rel_path: &str, content: &str) -> bool {
    let stem = Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if has_date_prefix(stem) {
        return true;
    }
    if is_guide_note(rel_path, content) {
        return false;
    }
    chunk::dated(content).is_some()
}

/// Extracts prose lines outside fenced code blocks (` ``` ` or `~~~`).
fn unfenced_prose(body: &str) -> String {
    let mut fence: Option<char> = None;
    let mut out = String::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some(ch) = chunk::fence_marker(trimmed) {
            match fence {
                None => fence = Some(ch),
                Some(open) if open == ch => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out
}

/// Strips angle-bracket template placeholders (`<One sentence ...>`, `<approach>`)
/// and Markdown list markers so placeholder-only bodies evaluate as empty.
fn strip_placeholders_and_bullets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut s = line.trim();
        for prefix in ["- [ ] ", "- [x] ", "- [X] ", "- ", "* "] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim();
                break;
            }
        }
        // Remove `<...>` placeholder spans (non-nested).
        let mut cleaned = String::with_capacity(s.len());
        let mut in_angle = false;
        let mut buf = String::new();
        for c in s.chars() {
            if c == '<' && !in_angle {
                in_angle = true;
                buf.clear();
                buf.push(c);
            } else if c == '>' && in_angle {
                in_angle = false;
                buf.clear();
            } else if in_angle {
                buf.push(c);
            } else {
                cleaned.push(c);
            }
        }
        if in_angle {
            cleaned.push_str(&buf);
        }
        let meaningful: String = cleaned
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        if !meaningful.is_empty() {
            out.push_str(cleaned.trim());
            out.push('\n');
        }
    }
    out
}

/// Finds the 1-based line number of the first unfenced `# ` title, if any.
fn title_info(content: &str) -> Option<(u32, String)> {
    let mut fence: Option<char> = None;
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some(ch) = chunk::fence_marker(trimmed) {
            match fence {
                None => fence = Some(ch),
                Some(open) if open == ch => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_none() && trimmed.starts_with('#') && !trimmed.starts_with("##") {
            let text = trimmed.trim_start_matches('#').trim().to_string();
            return Some((idx as u32 + 1, text));
        }
    }
    None
}

/// Validates a candidate journal note before committing it to the store.
/// Returns blocking `Severity::Error` issues (if any) for dated notes.
/// Living trackers without a date are never structurally blocked here.
pub fn validate_save(
    conn: Option<&Connection>,
    project_id: i64,
    rel_path: &str,
    content: &str,
    known_source_scope: bool,
) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    let dated = is_dated_note(rel_path, content);

    // MCJ005 applies to any note declaring `Supersedes:` (cycle/self-ref).
    if let Some(raw_target) = chunk::supersedes(content) {
        let target = crate::graph::resolve_note_ref(rel_path, &raw_target);
        if target == rel_path {
            issues.push(ValidationIssue {
                rule: "MCJ005",
                path: rel_path.to_string(),
                line: 1,
                severity: Severity::Error,
                message: "note supersedes itself".into(),
                hint: "Point `Supersedes:` to the earlier note it replaces, or remove it. Draft retained.".into(),
            });
        } else if let Some(c) = conn {
            if creates_supersession_cycle(c, project_id, rel_path, &target) {
                issues.push(ValidationIssue {
                    rule: "MCJ005",
                    path: rel_path.to_string(),
                    line: 1,
                    severity: Severity::Error,
                    message: format!("supersession cycle detected involving `{target}`"),
                    hint: "Remove the cycle from `Supersedes:` so the chain stays acyclic. Draft retained.".into(),
                });
            }
        }
    }

    if !dated {
        return issues;
    }

    // MCJ004: Missing, empty, or placeholder title.
    match title_info(content) {
        None => issues.push(ValidationIssue {
            rule: "MCJ004",
            path: rel_path.to_string(),
            line: 1,
            severity: Severity::Error,
            message: "missing `# Title` heading".into(),
            hint: "Add a one-line `# <decision title>` at the top. Draft retained.".into(),
        }),
        Some((line, title)) if title.is_empty() || title == draft::PLACEHOLDER_TITLE => {
            issues.push(ValidationIssue {
                rule: "MCJ004",
                path: rel_path.to_string(),
                line,
                severity: Severity::Error,
                message: "title is empty or still the draft placeholder".into(),
                hint: "State the decision in one line (at most 12 words). Draft retained.".into(),
            });
        }
        Some(_) => {}
    }

    // MCJ001 / MCJ002 / MCJ003: Unique, non-empty, non-fenced-only, non-placeholder `## Decision`.
    let secs = chunk::sections(content);
    let decisions: Vec<&(String, u32, String)> = secs
        .iter()
        .filter(|(name, _, _)| store::canonical_section(name) == Some("Decision"))
        .collect();

    if decisions.is_empty() {
        issues.push(ValidationIssue {
            rule: "MCJ001",
            path: rel_path.to_string(),
            line: 1,
            severity: Severity::Error,
            message: "missing `## Decision` section".into(),
            hint: "Add `## Decision` with the choice and reason. Draft retained.".into(),
        });
    } else if decisions.len() > 1 {
        let dup_line = decisions[1].1;
        issues.push(ValidationIssue {
            rule: "MCJ002",
            path: rel_path.to_string(),
            line: dup_line,
            severity: Severity::Error,
            message: format!("duplicate `## Decision` heading ({} found)", decisions.len()),
            hint: "Keep a single `## Decision` section per note. Draft retained.".into(),
        });
    } else {
        let (_, dec_line, body) = decisions[0];
        let unfenced = unfenced_prose(body);
        if unfenced.trim().is_empty() {
            issues.push(ValidationIssue {
                rule: "MCJ001",
                path: rel_path.to_string(),
                line: *dec_line,
                severity: Severity::Error,
                message: if body.trim().is_empty() {
                    "`## Decision` section is empty".into()
                } else {
                    "`## Decision` contains only code fences".into()
                },
                hint: "Write the choice and reason as prose outside code fences. Draft retained.".into(),
            });
        } else if strip_placeholders_and_bullets(&unfenced).trim().is_empty() {
            issues.push(ValidationIssue {
                rule: "MCJ003",
                path: rel_path.to_string(),
                line: *dec_line,
                severity: Severity::Error,
                message: "`## Decision` contains only template placeholders".into(),
                hint: "Replace the `<...>` placeholder text with the actual choice and reason. Draft retained.".into(),
            });
        }
    }

    // MCJ006: Known source-associated decision missing any `Files:` reference.
    if known_source_scope && !chunk::has_files_line(content) {
        issues.push(ValidationIssue {
            rule: "MCJ006",
            path: rel_path.to_string(),
            line: 1,
            severity: Severity::Error,
            message: "source-associated decision has no `Files:` line".into(),
            hint: "Add `Files: ` with the relevant project-relative path(s) in backticks. Draft retained.".into(),
        });
    }

    issues
}

/// Returns true if setting `rel_path -> target` creates a cycle in `notes.supersedes`.
fn creates_supersession_cycle(conn: &Connection, project_id: i64, rel_path: &str, target: &str) -> bool {
    let mut visited = HashSet::new();
    visited.insert(rel_path.to_string());
    let mut cur = target.to_string();
    for _ in 0..64 {
        if !visited.insert(cur.clone()) {
            return true;
        }
        let next: Option<String> = conn
            .query_row(
                "SELECT supersedes FROM notes WHERE project_id = ?1 AND path = ?2 AND deleted_at IS NULL",
                params![project_id, cur],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten();
        match next {
            Some(n) if !n.is_empty() => cur = n,
            _ => return false,
        }
    }
    false
}

/// Formats blocking issues into a compact single-line error message.
pub fn format_blocking(issues: &[ValidationIssue]) -> String {
    issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .map(ValidationIssue::format_cli)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Deduplicates exact duplicate path entries on header `Files:` lines while
/// preserving order, surrounding prose, and code fences. Returns `Some(new)`
/// only when a duplicate was removed.
pub fn dedupe_files_header(content: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(content.len());
    let mut in_header = true;
    for line in content.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        let eol = &line[stripped.len()..];
        if in_header && stripped.starts_with("## ") {
            in_header = false;
        }
        if in_header {
            if let Some(rest) = stripped.strip_prefix("Files:") {
                let mut seen = HashSet::new();
                let mut kept = Vec::new();
                let mut line_changed = false;
                for item in rest.split(',') {
                    let trimmed = item.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let key = trimmed.trim_matches('`').to_string();
                    if seen.insert(key) {
                        kept.push(trimmed);
                    } else {
                        line_changed = true;
                    }
                }
                if line_changed {
                    changed = true;
                    out.push_str("Files: ");
                    out.push_str(&kept.join(", "));
                    out.push_str(eol);
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

/// Advisory check: returns true when a `## Measured` section contains a bullet
/// or line with numeric values but no unit, ratio, metric, or workload token.
pub fn measured_missing_units(measured_body: &str) -> bool {
    const UNIT_WORDS: &[&str] = &[
        "ms", "s", "sec", "secs", "second", "seconds", "us", "ns", "min", "mins", "hr", "hrs",
        "mb", "kb", "gb", "tb", "b", "byte", "bytes", "mib", "kib", "gib",
        "hz", "khz", "mhz", "ghz", "fps", "qps", "rps", "ops", "tps", "bps", "kbps", "mbps", "gbps",
        "req", "reqs", "row", "rows", "chunk", "chunks", "note", "notes", "file", "files",
        "line", "lines", "word", "words", "token", "tokens", "call", "calls", "hit", "hits",
        "item", "items", "pair", "pairs", "test", "tests", "pass", "passes", "fail", "fails",
        "msg", "msgs", "conn", "conns", "user", "users", "node", "nodes", "cpu", "rss", "ram",
        "mrr", "auc", "p50", "p90", "p95", "p99", "ndcg", "f1", "px", "pt", "dp", "sp",
        "dim", "dims", "bit", "bits", "slot", "slots", "page", "pages", "pkt", "pkts", "packet", "packets",
    ];
    let prose = unfenced_prose(measured_body);
    for raw_line in prose.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('|') || line.starts_with("http") {
            continue;
        }
        // Ignore pure dates or issue/section prefixes (`2026-12-20`, `1.`, `Step 2:`).
        let body = line.trim_start_matches(['-', '*', ' ']);
        let has_digit = body.chars().any(|c| c.is_ascii_digit());
        if !has_digit {
            continue;
        }
        if body.contains('%') || body.contains('/') || body.contains("r@") || body.contains('×') {
            continue;
        }
        let lower = body.to_ascii_lowercase();
        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        // Skip lines whose only digits are attached to a unit/multiplier (`12ms`, `4x`, `3.2x`, `512d`, `10k`, `2M`).
        let has_attached_unit = body.split_whitespace().any(|w| {
            let w = w.trim_matches(|c: char| ".,;:()[]`'\"".contains(c)).to_ascii_lowercase();
            let digits_end = w.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(w.len());
            if digits_end == 0 || digits_end == w.len() {
                return false;
            }
            let suffix = &w[digits_end..];
            matches!(suffix, "ms" | "s" | "us" | "ns" | "mb" | "kb" | "gb" | "tb" | "b" | "x" | "d" | "k" | "m" | "px" | "pt" | "dp" | "hz" | "mib" | "kib" | "gib" | "bps" | "kbps" | "mbps" | "gbps")
        });
        if has_attached_unit || tokens.iter().any(|t| UNIT_WORDS.contains(t)) {
            continue;
        }
        // Require at least one standalone numeric value (ignore commit SHAs, IDs like `B-17`, dates).
        let has_bare_number = body.split_whitespace().any(|w| {
            let w = w.trim_matches(|c: char| ".,;:()[]`'\"".contains(c));
            !w.is_empty() && w.chars().all(|c| c.is_ascii_digit() || c == '.') && w.chars().any(|c| c.is_ascii_digit())
        });
        if has_bare_number {
            return true;
        }
    }
    false
}

/// True when a note has a primary `## Decision` followed strictly by qualified
/// follow-up decision headings (`## Decision (...)`, `## Decision: ...`, etc.)
/// rather than accidental duplicate bare `## Decision` headings.
pub fn is_legacy_multi_decision(content: &str) -> bool {
    let secs = chunk::sections(content);
    let decs: Vec<&(String, u32, String)> = secs
        .iter()
        .filter(|(name, _, _)| store::canonical_section(name) == Some("Decision"))
        .collect();
    if decs.len() < 2 {
        return false;
    }
    decs[1..].iter().all(|(name, _, _)| {
        let rest = name.trim().strip_prefix("Decision").or_else(|| name.trim().strip_prefix("decision"));
        rest.is_some_and(|r| {
            let r = r.trim_start();
            !r.is_empty() && (r.starts_with('(') || r.starts_with(':') || r.starts_with('—') || r.starts_with('-'))
        })
    })
}

/// Proposes a reviewed, non-destructive repair for legacy multi-decision notes:
/// rewrites secondary qualified `## Decision (...)` / `## Decision: ...` headings
/// (outside code fences) to `## Update (...)` / `## Update: ...`, leaving prose,
/// code fences, the primary `## Decision`, and bare duplicates untouched.
pub fn suggest_multi_decision_repair(content: &str) -> Option<String> {
    if !is_legacy_multi_decision(content) {
        return None;
    }
    let mut fence: Option<char> = None;
    let mut seen_first = false;
    let mut changed = false;
    let mut out = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        let eol = &line[stripped.len()..];
        let trimmed = stripped.trim_start();
        if let Some(ch) = chunk::fence_marker(trimmed) {
            match fence {
                None => fence = Some(ch),
                Some(open) if open == ch => fence = None,
                Some(_) => {}
            }
            out.push_str(line);
            continue;
        }
        if fence.is_none() {
            if let Some(after_h2) = trimmed.strip_prefix("## ") {
                let h = after_h2.trim();
                if store::canonical_section(h) == Some("Decision") {
                    if !seen_first {
                        seen_first = true;
                    } else if let Some(rest) = h.strip_prefix("Decision").or_else(|| h.strip_prefix("decision")) {
                        let indent = &stripped[..stripped.len() - trimmed.len()];
                        out.push_str(indent);
                        out.push_str("## Update");
                        out.push_str(rest);
                        out.push_str(eol);
                        changed = true;
                        continue;
                    }
                }
            }
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditEntry {
    pub path: String,
    pub indexed: bool,
    pub category: &'static str,
    pub issues: Vec<ValidationIssue>,
    pub repair_hint: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditReport {
    pub indexed_live: usize,
    pub on_disk: usize,
    // Incremental save projection (against the current store).
    pub unchanged: usize,
    pub would_update_ok: usize,
    pub would_update_blocked: usize,
    pub would_add_ok: usize,
    pub would_add_blocked: usize,
    pub db_only: usize,
    pub blocked_files: usize,
    pub diagnostic_count: usize,
    // Clean empty-store rebuild projection (fresh import of on-disk files).
    pub rebuild_would_accept: usize,
    pub rebuild_blocked_files: usize,
    pub rebuild_diagnostic_count: usize,
    pub indexed_at_risk: usize,
    pub rebuild_blocked_paths: Vec<String>,
    // Grouped views (non-mutating; review required before changing history).
    pub guides: Vec<String>,
    pub legacy_multi_decision: Vec<AuditEntry>,
    pub unfilled_drafts: Vec<AuditEntry>,
    pub invalid_decisions: Vec<AuditEntry>,
    pub supersession_cycles: Vec<AuditEntry>,
    pub db_only_entries: Vec<AuditEntry>,
    // Flat list preserved for backwards compatibility.
    pub omitted: Vec<AuditEntry>,
}

/// Pure read-only comparison of `memorycastle/journal/*.md` on disk against
/// live indexed notes in the database. Never mutates disk or the store.
pub fn audit_journal(conn: &Connection, project_id: i64, root: &Path) -> crate::Result<AuditReport> {
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    let mut db_notes: HashMap<String, Vec<u8>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT path, content_hash FROM notes WHERE project_id = ?1 AND deleted_at IS NULL",
    )?;
    for row in stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))? {
        let (p, h) = row?;
        db_notes.insert(p, h);
    }
    let indexed_live = db_notes.len();

    let mut disk_files: Vec<std::path::PathBuf> = std::fs::read_dir(root.join("memorycastle/journal"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
                .collect()
        })
        .unwrap_or_default();
    disk_files.sort();

    let mut on_disk = 0usize;
    let mut unchanged = 0usize;
    let mut would_update_ok = 0usize;
    let mut would_update_blocked = 0usize;
    let mut would_add_ok = 0usize;
    let mut would_add_blocked = 0usize;
    let mut blocked_paths = HashSet::new();
    let mut diagnostic_count = 0usize;
    let mut rebuild_would_accept = 0usize;
    let mut rebuild_blocked_paths: Vec<String> = Vec::new();
    let mut rebuild_diagnostic_count = 0usize;
    let mut indexed_at_risk = 0usize;
    let mut guides = Vec::new();
    let mut legacy_multi_decision = Vec::new();
    let mut unfilled_drafts = Vec::new();
    let mut invalid_decisions = Vec::new();
    let mut supersession_cycles = Vec::new();
    let mut db_only_entries = Vec::new();
    let mut omitted = Vec::new();
    let mut seen_disk = HashSet::new();

    let push_grouped = |entry: AuditEntry,
                        legacy: &mut Vec<AuditEntry>,
                        drafts: &mut Vec<AuditEntry>,
                        invalid: &mut Vec<AuditEntry>,
                        cycles: &mut Vec<AuditEntry>,
                        dbonly: &mut Vec<AuditEntry>,
                        flat: &mut Vec<AuditEntry>| {
        match entry.category {
            "legacy_multi_decision" => legacy.push(entry.clone()),
            "unfilled_draft" => drafts.push(entry.clone()),
            "supersession_cycle" => cycles.push(entry.clone()),
            "db_only" => dbonly.push(entry.clone()),
            _ => invalid.push(entry.clone()),
        }
        flat.push(entry);
    };

    for path in disk_files {
        let Ok(rel) = store::relative_note_path(root, &path) else { continue };
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        on_disk += 1;
        seen_disk.insert(rel.clone());
        if is_guide_note(&rel, &content) {
            guides.push(rel.clone());
        }
        let hash = Sha256::digest(content.as_bytes()).to_vec();
        let existing = db_notes.get(&rel);
        let source_scoped = crate::draft::is_source_scoped(conn, project_id, &rel);
        let issues = validate_save(Some(conn), project_id, &rel, &content, source_scoped);
        // Clean empty-store import has no prior draft provenance (`source_scoped = false`).
        let rebuild_issues = if source_scoped {
            validate_save(Some(conn), project_id, &rel, &content, false)
        } else {
            issues.clone()
        };
        if rebuild_issues.is_empty() {
            rebuild_would_accept += 1;
        } else {
            rebuild_blocked_paths.push(rel.clone());
            rebuild_diagnostic_count += rebuild_issues.len();
            if existing.is_some() {
                indexed_at_risk += 1;
            }
        }

        match existing {
            Some(old_hash) if *old_hash == hash => {
                unchanged += 1;
                // Legacy notes stay untouched incrementally, but are at risk on a clean rebuild.
                if !rebuild_issues.is_empty() {
                    let (cat, hint) = classify_omission(&rel, &content, &rebuild_issues);
                    push_grouped(
                        AuditEntry {
                            path: rel,
                            indexed: true,
                            category: cat,
                            issues: rebuild_issues,
                            repair_hint: hint,
                        },
                        &mut legacy_multi_decision,
                        &mut unfilled_drafts,
                        &mut invalid_decisions,
                        &mut supersession_cycles,
                        &mut db_only_entries,
                        &mut omitted,
                    );
                }
            }
            Some(_) => {
                if issues.is_empty() {
                    would_update_ok += 1;
                } else {
                    would_update_blocked += 1;
                    blocked_paths.insert(rel.clone());
                    diagnostic_count += issues.len();
                    let (cat, hint) = classify_omission(&rel, &content, &issues);
                    push_grouped(
                        AuditEntry {
                            path: rel,
                            indexed: true,
                            category: cat,
                            issues,
                            repair_hint: hint,
                        },
                        &mut legacy_multi_decision,
                        &mut unfilled_drafts,
                        &mut invalid_decisions,
                        &mut supersession_cycles,
                        &mut db_only_entries,
                        &mut omitted,
                    );
                }
            }
            None => {
                if issues.is_empty() {
                    would_add_ok += 1;
                } else {
                    would_add_blocked += 1;
                    blocked_paths.insert(rel.clone());
                    diagnostic_count += issues.len();
                    let (cat, hint) = classify_omission(&rel, &content, &issues);
                    push_grouped(
                        AuditEntry {
                            path: rel,
                            indexed: false,
                            category: cat,
                            issues,
                            repair_hint: hint,
                        },
                        &mut legacy_multi_decision,
                        &mut unfilled_drafts,
                        &mut invalid_decisions,
                        &mut supersession_cycles,
                        &mut db_only_entries,
                        &mut omitted,
                    );
                }
            }
        }
    }

    let mut db_only_paths: Vec<String> = db_notes
        .keys()
        .filter(|p| !seen_disk.contains(*p))
        .cloned()
        .collect();
    db_only_paths.sort();
    let db_only = db_only_paths.len();
    indexed_at_risk += db_only;
    for p in db_only_paths {
        push_grouped(
            AuditEntry {
                path: p,
                indexed: true,
                category: "db_only",
                issues: Vec::new(),
                repair_hint: "Indexed in the store but missing on disk; restore the file before rebuilding or accept omission.".into(),
            },
            &mut legacy_multi_decision,
            &mut unfilled_drafts,
            &mut invalid_decisions,
            &mut supersession_cycles,
            &mut db_only_entries,
            &mut omitted,
        );
    }

    let rebuild_blocked_files = rebuild_blocked_paths.len();
    Ok(AuditReport {
        indexed_live,
        on_disk,
        unchanged,
        would_update_ok,
        would_update_blocked,
        would_add_ok,
        would_add_blocked,
        db_only,
        blocked_files: blocked_paths.len(),
        diagnostic_count,
        rebuild_would_accept,
        rebuild_blocked_files,
        rebuild_diagnostic_count,
        indexed_at_risk,
        rebuild_blocked_paths,
        guides,
        legacy_multi_decision,
        unfilled_drafts,
        invalid_decisions,
        supersession_cycles,
        db_only_entries,
        omitted,
    })
}

fn classify_omission(rel: &str, content: &str, issues: &[ValidationIssue]) -> (&'static str, String) {
    let has = |r: &str| issues.iter().any(|i| i.rule == r);
    if has("MCJ004") && has("MCJ003") {
        (
            "unfilled_draft",
            "Draft skeleton is still unfilled; fill the title and `## Decision`, or delete the unused draft.".into(),
        )
    } else if has("MCJ002") && is_legacy_multi_decision(content) {
        (
            "legacy_multi_decision",
            format!(
                "Legacy note has follow-up `## Decision (...)` headings. Run `memcastle audit --show-repair {rel}` to review renaming follow-ups to `## Update (...)`, or split them into separate dated notes."
            ),
        )
    } else if has("MCJ005") {
        (
            "supersession_cycle",
            "Break the self-reference or cycle in `Supersedes:` and re-run `audit`.".into(),
        )
    } else {
        (
            "invalid_decision",
            "Fix the reported structural rule(s) while preserving the decision and reason, then re-run `audit`.".into(),
        )
    }
}
