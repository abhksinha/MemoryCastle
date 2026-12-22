//! Stage 5 high-precision answer/evidence verifier (`MEMORYCASTLE_EVIDENCE=off|shadow|soft|apply`,
//! default `off`) from `recommendations/graph-guided-ranking.md`.
//!
//! Enforces strict **local-sentence property–value–unit association**:
//! - Rejects dotted version strings (`1.0.48`), years (`2020..=2030`), and identifiers.
//! - Distinguishes conceptual questions (`called ceiling`, `floor and ceiling`)
//!   and symptom-only questions (`why does jitter cause dropped audio`) from
//!   explicit value requests.
//! - Normalizes plural duration/size/count units (`days`, `hours`, `seconds`, `%`)
//!   and arbitrary `<N>x` multipliers (`38x`, `10.5x`, `doubles`, `triples`).
//! - Enforces **transition direction** (`pos(old) < pos(new)`) with tolerance
//!   for rounded values (`61%` matches `61.5%`, `100%` matches `100.0%`).
//! - Distinguishes `Contradicted` (wrong direction / incompatible) from
//!   `Unresolved` (insufficient local evidence).

/// Operating mode parsed from `MEMORYCASTLE_EVIDENCE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceMode {
    Off,
    Shadow,
    /// Hard-drops `Contradicted`, applies bounded penalty to `Unresolved`.
    Soft,
    /// Hard-drops both `Contradicted` and `Unresolved` (strict precision mode).
    Apply,
}

impl EvidenceMode {
    pub fn from_env() -> Self {
        match std::env::var("MEMORYCASTLE_EVIDENCE").ok().as_deref() {
            Some("apply") | Some("on") | Some("1") => EvidenceMode::Apply,
            Some("soft") => EvidenceMode::Soft,
            Some("shadow") => EvidenceMode::Shadow,
            _ => EvidenceMode::Off,
        }
    }
}

/// Property category extracted from an explicit value-request question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Multiplier,
    Duration,
    Size,
    Count,
    Transition,
}

/// Verification verdict for a single candidate hit against a value request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Unclassified,
    Supported,
    Contradicted,
    Unresolved,
}

const DURATION_UNITS: &[&str] = &[
    "ms", "msec", "millisecond", "milliseconds",
    "s", "sec", "secs", "second", "seconds",
    "m", "min", "mins", "minute", "minutes",
    "h", "hr", "hrs", "hour", "hours",
    "day", "days", "week", "weeks",
];
const SIZE_UNITS: &[&str] = &[
    "byte", "bytes", "b", "kb", "kib", "mb", "mib", "gb", "gib", "tb", "tib",
    "dpi", "pt", "px", "em", "rem", "line", "lines", "word", "words", "%",
];
const COUNT_UNITS: &[&str] = &[
    "attempt", "attempts", "retry", "retries", "snapshot", "snapshots",
    "entry", "entries", "failure", "failures", "ping", "pings",
    "day", "days", "line", "lines", "word", "words", "item", "items",
    "chunk", "chunks", "thread", "threads", "note", "notes", "file", "files",
];

const QUERY_STOPWORDS: &[&str] = &[
    "what", "which", "when", "where", "why", "how", "did", "does", "do", "is", "are",
    "was", "were", "the", "a", "an", "for", "of", "in", "on", "to", "from", "with",
    "by", "at", "we", "our", "you", "it", "this", "that", "and", "or", "pick", "choose",
    "chose", "set", "use", "used", "many", "much", "long", "exact", "default", "value",
    "size", "count", "change", "changed", "cause", "causes", "between", "versus", "vs",
];

/// Detects whether a query **explicitly requests a numeric/unit value** while
/// excluding conceptual (`called ceiling`, `floor and ceiling`) and symptom-only
/// (`why does jitter cause dropped audio`) questions.
pub fn classify_value_request(query: &str) -> Option<ValueKind> {
    let q = query.to_ascii_lowercase();
    // Exclude conceptual/definitional phrasing.
    if q.contains("called ") || q.contains("floor and ceiling") || q.contains("what is the difference") {
        return None;
    }
    if q.contains("multiplier") || q.contains("backoff factor") || q.contains("how many times")
        || q.contains("speed versus") || q.contains("speed vs") || q.contains("faster than")
    {
        return Some(ValueKind::Multiplier);
    }
    if q.contains("from ") && q.contains(" to ") && extract_quantities(&q, None).len() >= 2 {
        return Some(ValueKind::Transition);
    }
    if q.contains("how many ") || q.contains("how much ") || q.contains("what count") {
        return Some(ValueKind::Count);
    }
    let asks_value = q.contains("what ") || q.contains("which ") || q.contains("did we ")
        || q.contains("how long") || q.contains("exact ");
    if asks_value && (q.contains("timeout") || q.contains("duration") || q.contains("how long")
        || q.contains("ttl") || q.contains("grace timer") || q.contains("grace wait")
        || q.contains("backoff") || q.contains("jitter buffer") || q.contains("keep ")
        || q.contains("retention") || q.contains("retain"))
    {
        return Some(ValueKind::Duration);
    }
    if asks_value && (q.contains("dpi") || q.contains("font size") || q.contains("body size")
        || q.contains("max size") || q.contains("ceiling") || q.contains("limit"))
    {
        return Some(ValueKind::Size);
    }
    None
}

fn asks_about_rejected(query: &str) -> bool {
    let q = query.to_ascii_lowercase();
    q.contains("rejected") || q.contains("dropped") || q.contains("did we try")
        || q.contains("did we consider") || q.contains("ruled out")
}

/// True for arbitrary `<number>x` multipliers (`2x`, `38x`, `10.5x`) or written words.
fn has_multiplier_evidence(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    if t.contains("doubles") || t.contains("doubled") || t.contains("doubling")
        || t.contains("triples") || t.contains("tripled")
        || t.contains("halves") || t.contains("halved")
        || t.contains("multiplier") || t.contains("exponential") || t.contains("factor of")
    {
        return true;
    }
    // Match any arbitrary `<digits>[.<digits>]x` token (`38x`, `2.5x`, `10x`).
    for raw in t.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        if let Some(prefix) = raw.strip_suffix('x') {
            if !prefix.is_empty()
                && prefix.matches('.').count() <= 1
                && prefix.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && prefix.bytes().any(|b| b.is_ascii_digit())
            {
                return true;
            }
        }
    }
    false
}

fn has_explicit_no_limit(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("no fixed limit") || t.contains("no limit")
        || t.contains("unlimited") || t.contains("unbounded")
}

/// Extracts distinctive requested property terms from `query` for local
/// sentence binding (e.g. `["upload", "timeout"]`, `["retries"]`).
fn property_terms(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in query.split(|c: char| !c.is_ascii_alphanumeric()) {
        let low = raw.to_ascii_lowercase();
        if low.len() < 3 || low.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if QUERY_STOPWORDS.contains(&low.as_str()) {
            continue;
        }
        // Keep simple stem prefix (e.g. `retries` -> `retri` matches `retry`/`retries`).
        let root = if low.ends_with("ies") && low.len() > 4 {
            low[..low.len() - 3].to_string()
        } else if low.ends_with('s') && low.len() > 4 && !low.ends_with("ss") {
            low[..low.len() - 1].to_string()
        } else {
            low
        };
        if !out.contains(&root) {
            out.push(root);
        }
    }
    out
}

/// Splits text into local sentence windows.
fn split_sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let is_end = b == b'\n' || b == b';'
            || (b == b'.' && (i + 1 >= bytes.len() || bytes[i + 1].is_ascii_whitespace()));
        if is_end {
            let s = text[start..=i].trim();
            if !s.is_empty() {
                out.push(s);
            }
            start = i + 1;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Returns `(val, unit, byte_pos)` triples, skipping dotted versions (`1.0.48`),
/// years (`2020..=2030`), and identifier digits (`sha256`, `B-17`).
fn extract_quantities(text: &str, required_units: Option<&[&str]>) -> Vec<(f64, String, usize)> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    for raw in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '\'' | '→')) {
        let pos = text[offset..].find(raw).map(|rel| offset + rel).unwrap_or(offset);
        offset = pos + raw.len();
        let tok = raw.trim_end_matches(|c: char| matches!(c, '.' | '?' | '!'));
        if tok.is_empty() || tok.matches('.').count() >= 2 {
            continue;
        }
        let bytes = tok.as_bytes();
        if !bytes[0].is_ascii_digit() {
            continue;
        }
        let num_end = tok
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(tok.len());
        let num_s = &tok[..num_end];
        let Ok(val) = num_s.parse::<f64>() else { continue };
        if num_s.len() == 4 && (2020.0..=2030.0).contains(&val) {
            continue;
        }
        let attached = tok[num_end..].trim_matches('-').to_ascii_lowercase();
        let unit = if !attached.is_empty() {
            attached
        } else {
            let rest = text[pos + raw.len()..].trim_start();
            let nxt = rest
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '%')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !nxt.is_empty() && nxt.bytes().all(|b| b.is_ascii_alphabetic() || b == b'%') {
                nxt
            } else {
                String::new()
            }
        };
        if let Some(allowed) = required_units {
            if !allowed.iter().any(|u| *u == unit.as_str()) {
                continue;
            }
        }
        out.push((val, unit, pos));
    }
    out
}

/// Checks whether a sentence shares at least one requested property keyword.
fn sentence_matches_property(sent_low: &str, props: &[String]) -> bool {
    if props.is_empty() {
        return true;
    }
    props.iter().any(|p| sent_low.contains(p.as_str()))
}

/// Verifies whether candidate `(heading, text)` supports, contradicts, or leaves
/// unresolved the explicit property–value–unit request in `query`.
pub fn verify_candidate(query: &str, heading: &str, text: &str) -> Verdict {
    let Some(kind) = classify_value_request(query) else {
        return Verdict::Unclassified;
    };
    let h_low = heading.to_ascii_lowercase();
    if h_low.contains("rejected") && !asks_about_rejected(query) {
        return Verdict::Unresolved;
    }
    if has_explicit_no_limit(text) {
        return if matches!(kind, ValueKind::Size | ValueKind::Count) {
            Verdict::Supported
        } else {
            Verdict::Contradicted
        };
    }

    let props = property_terms(query);
    let sentences = split_sentences(text);

    match kind {
        ValueKind::Multiplier => {
            for s in &sentences {
                if has_multiplier_evidence(s) {
                    return Verdict::Supported;
                }
            }
            Verdict::Unresolved
        }
        ValueKind::Duration => {
            for s in &sentences {
                let s_low = s.to_ascii_lowercase();
                if sentence_matches_property(&s_low, &props)
                    && !extract_quantities(&s_low, Some(DURATION_UNITS)).is_empty()
                {
                    return Verdict::Supported;
                }
            }
            Verdict::Unresolved
        }
        ValueKind::Size => {
            for s in &sentences {
                let s_low = s.to_ascii_lowercase();
                if sentence_matches_property(&s_low, &props)
                    && !extract_quantities(&s_low, Some(SIZE_UNITS)).is_empty()
                {
                    return Verdict::Supported;
                }
            }
            Verdict::Unresolved
        }
        ValueKind::Count => {
            for s in &sentences {
                let s_low = s.to_ascii_lowercase();
                if !sentence_matches_property(&s_low, &props) {
                    continue;
                }
                let has_count = !extract_quantities(&s_low, Some(COUNT_UNITS)).is_empty();
                let bare_num = extract_quantities(&s_low, None)
                    .into_iter()
                    .any(|(_, u, _)| u.is_empty());
                if has_count || bare_num {
                    return Verdict::Supported;
                }
            }
            Verdict::Unresolved
        }
        ValueKind::Transition => {
            let q_vals = extract_quantities(&query.to_ascii_lowercase(), None);
            if q_vals.len() < 2 {
                return Verdict::Unresolved;
            }
            let (old_v, ref old_u, _) = q_vals[0];
            let (new_v, ref new_u, _) = q_vals[1];
            // Tolerance <= 1.0 handles rounded mentions (`61%` <-> `61.5%`, `100%` <-> `100.0%`).
            let matches_q = |(cv, cu, _): &(f64, String, usize), qv: f64, qu: &str| -> bool {
                let unit_ok = qu.is_empty() || cu.is_empty() || cu == qu;
                unit_ok && (cv - qv).abs() <= 1.0
            };
            let t_low = text.to_ascii_lowercase();
            let c_vals = extract_quantities(&t_low, None);
            let old_pos = c_vals.iter().find(|c| matches_q(c, old_v, old_u)).map(|c| c.2);
            let new_pos = c_vals.iter().find(|c| matches_q(c, new_v, new_u)).map(|c| c.2);
            match (old_pos, new_pos) {
                (Some(op), Some(np)) if op < np => Verdict::Supported,
                (Some(op), Some(np)) if op > np => Verdict::Contradicted,
                _ => Verdict::Unresolved,
            }
        }
    }
}
