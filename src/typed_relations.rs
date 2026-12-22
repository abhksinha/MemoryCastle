//! P2 typed engineering relationships extracted from journal evidence and
//! verified SQLite links (never fabricated from raw AST syntax alone).
//!
//! Supported relation types:
//! - `supersedes`: `notes.superseded_by IS NOT NULL` (real DB fact).
//! - `implemented_by`: `links.kind IN (0, 2)` validated against `code_files`/`code_defs`.
//! - `rejects`: explicit `## Rejected` entries / `rejected`/`avoided` clauses.
//! - `fixes`: explicit `fixes`/`fixed`/`resolves` clauses in `## Decision`/`## Context`.
//! - `configures`: explicit parameter/value/unit bindings (e.g. `DEFAULT_BETA = 0.10`, `80 ms`).
//!
//! Purely read-only / opt-in; never mutates the search hot path.

use crate::Result;
use rusqlite::Connection;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Fixes,
    Rejects,
    Supersedes,
    Configures,
    ImplementedBy,
    TestedBy,
    References,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TypedEdge {
    pub project_id: i64,
    pub src_note_id: i64,
    pub kind: RelationKind,
    pub target: String,
    pub evidence: String,
}

/// Extracts evidence-backed typed edges for one active note's markdown body.
pub fn extract_note_relations(project_id: i64, note_id: i64, content: &str) -> Vec<TypedEdge> {
    let mut out = Vec::new();
    let mut section = "";

    for raw in content.lines() {
        let line = raw.trim();
        if let Some(h) = line.strip_prefix("## ") {
            section = h.trim();
            continue;
        }
        if line.is_empty() || line.starts_with("```") {
            continue;
        }
        let sec_l = section.to_ascii_lowercase();
        let low = line.to_ascii_lowercase();

        // `rejects`: lines inside `## Rejected` or explicit rejection verbs.
        // Never emit active `configures` facts for rejected lines.
        let is_rejected = sec_l.starts_with("rejected")
            || low.contains("rejected ")
            || low.contains("avoided ")
            || low.contains("deprecated ");
        if is_rejected {
            if let Some(target) = first_backtick_or_clause(line) {
                out.push(TypedEdge {
                    project_id,
                    src_note_id: note_id,
                    kind: RelationKind::Rejects,
                    target,
                    evidence: clip(line, 160),
                });
            }
            continue;
        }

        // `fixes`: explicit fix/resolve verbs in Decision or Context sections.
        if (sec_l.starts_with("decision") || sec_l.starts_with("context") || sec_l.is_empty())
            && (low.contains(" fixes ")
                || low.contains(" fixed ")
                || low.contains(" resolves ")
                || low.contains(" resolved ")
                || low.starts_with("fix:")
                || low.starts_with("fixes "))
        {
            if let Some(target) = first_backtick_or_clause(line) {
                out.push(TypedEdge {
                    project_id,
                    src_note_id: note_id,
                    kind: RelationKind::Fixes,
                    target,
                    evidence: clip(line, 160),
                });
            }
        }

        // `configures`: explicit `IDENT = VALUE` or `backtick_ident` paired with numeric unit.
        if let Some(cfg) = parse_config_binding(line) {
            out.push(TypedEdge {
                project_id,
                src_note_id: note_id,
                kind: RelationKind::Configures,
                target: cfg,
                evidence: clip(line, 160),
            });
        }
    }

    out
}

/// Builds the typed engineering graph for `project_id` (or all projects when `None`),
/// combining DB-verified `supersedes` and `implemented_by` edges with journal-extracted
/// `fixes`, `rejects`, and `configures` edges.
pub fn build_for_project(conn: &Connection, project_id: Option<i64>) -> Result<Vec<TypedEdge>> {
    let mut edges = Vec::new();

    // 1. Journal notes: `supersedes` (DB fact, direction: NEW -> OLD) + text-evidenced
    //    `fixes`/`rejects`/`configures` from active non-superseded notes.
    let (sql, bind): (&str, Vec<rusqlite::types::Value>) = match project_id {
        Some(pid) => (
            "SELECT id, project_id, path, content, superseded_by FROM notes WHERE deleted_at IS NULL AND project_id = ?1",
            vec![rusqlite::types::Value::Integer(pid)],
        ),
        None => (
            "SELECT id, project_id, path, content, superseded_by FROM notes WHERE deleted_at IS NULL",
            Vec::new(),
        ),
    };
    {
        let mut path_to_id: BTreeMap<(i64, String), i64> = BTreeMap::new();
        let mut pending_superseded: Vec<(i64, String, String)> = Vec::new(); // (pid, old_path, new_path)
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind.clone()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (nid, pid, path, content, superseded_by) = row?;
            path_to_id.insert((pid, path.clone()), nid);
            if let Some(new_path) = superseded_by {
                pending_superseded.push((pid, path, new_path));
            } else {
                // Only extract active facts/relations from non-superseded notes.
                edges.extend(extract_note_relations(pid, nid, &content));
            }
        }
        // Emit NEW_NOTE --supersedes--> OLD_NOTE_PATH.
        for (pid, old_path, new_path) in pending_superseded {
            if let Some(&new_nid) = path_to_id.get(&(pid, new_path)) {
                edges.push(TypedEdge {
                    project_id: pid,
                    src_note_id: new_nid,
                    kind: RelationKind::Supersedes,
                    target: old_path,
                    evidence: "notes.superseded_by".to_string(),
                });
            }
        }
    }

    // 2. Code links from active non-superseded notes only:
    //    - `tested_by` when target path is under `tests/` or `_test.`
    //    - `implemented_by` only when verified against `code_defs` / `code_files`
    //    - `references` otherwise (unverified mention)
    let (lsql, lbind): (&str, Vec<rusqlite::types::Value>) = match project_id {
        Some(pid) => (
            "SELECT l.note_id, l.project_id, l.target, l.kind,
                    CASE
                      WHEN l.kind = 2 THEN EXISTS(SELECT 1 FROM code_defs d WHERE d.project_id = l.project_id AND d.name = l.target)
                      WHEN l.kind = 0 THEN EXISTS(SELECT 1 FROM code_files f WHERE f.project_id = l.project_id AND f.path = l.target)
                      ELSE 0
                    END AS verified
             FROM links l
             JOIN notes n ON n.id = l.note_id
               AND n.project_id = l.project_id
               AND n.deleted_at IS NULL
               AND n.superseded_by IS NULL
             WHERE l.kind IN (0, 2) AND l.project_id = ?1",
            vec![rusqlite::types::Value::Integer(pid)],
        ),
        None => (
            "SELECT l.note_id, l.project_id, l.target, l.kind,
                    CASE
                      WHEN l.kind = 2 THEN EXISTS(SELECT 1 FROM code_defs d WHERE d.project_id = l.project_id AND d.name = l.target)
                      WHEN l.kind = 0 THEN EXISTS(SELECT 1 FROM code_files f WHERE f.project_id = l.project_id AND f.path = l.target)
                      ELSE 0
                    END AS verified
             FROM links l
             JOIN notes n ON n.id = l.note_id
               AND n.project_id = l.project_id
               AND n.deleted_at IS NULL
               AND n.superseded_by IS NULL
             WHERE l.kind IN (0, 2)",
            Vec::new(),
        ),
    };
    {
        let mut stmt = conn.prepare(lsql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(lbind), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })?;
        for row in rows {
            let (nid, pid, target, kind, verified) = row?;
            let is_test = target.starts_with("tests/") || target.contains("/tests/") || target.contains("_test.");
            let (rel_kind, ev) = if is_test && verified {
                (RelationKind::TestedBy, "verified test link")
            } else if verified {
                let ev = if kind == 2 { "verified code_defs" } else { "verified code_files" };
                (RelationKind::ImplementedBy, ev)
            } else {
                let ev = if kind == 2 { "unverified symbol ref" } else { "unverified file ref" };
                (RelationKind::References, ev)
            };
            edges.push(TypedEdge {
                project_id: pid,
                src_note_id: nid,
                kind: rel_kind,
                target,
                evidence: ev.to_string(),
            });
        }
    }

    Ok(edges)
}

/// Counts edges by `RelationKind` for compact reporting.
pub fn summarize(edges: &[TypedEdge]) -> BTreeMap<RelationKind, usize> {
    let mut m = BTreeMap::new();
    for e in edges {
        *m.entry(e.kind).or_insert(0) += 1;
    }
    m
}

fn clip(s: &str, max_chars: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max_chars {
        t.to_string()
    } else {
        t.chars().take(max_chars).collect()
    }
}

fn first_backtick_or_clause(line: &str) -> Option<String> {
    if let Some(i) = line.find('`') {
        let rest = &line[i + 1..];
        if let Some(j) = rest.find('`') {
            let tok = rest[..j].trim();
            if tok.len() >= 2 {
                return Some(tok.to_string());
            }
        }
    }
    let cleaned = line.trim_start_matches(&['-', '*', ' '][..]).trim();
    let head: String = cleaned.split(&[':', '—', ';'][..]).next()?.trim().chars().take(80).collect();
    (head.len() >= 4).then_some(head)
}

fn parse_config_binding(line: &str) -> Option<String> {
    // Match `PARAM = value` inside backticks or bare uppercase identifier assignment.
    let mut rest = line;
    while let Some(i) = rest.find('`') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('`') else { break };
        let span = after[..j].trim();
        if let Some((lhs, rhs)) = span.split_once('=') {
            let l = lhs.trim();
            let r = rhs.trim();
            if !l.is_empty()
                && !r.is_empty()
                && !r.starts_with('=')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
                && r.chars().any(|c| c.is_ascii_digit())
            {
                return Some(format!("{l}={r}"));
            }
        }
        rest = &after[j + 1..];
    }
    None
}
