//! Syntax-aware code extraction adapters (default `auto` mode).
//!
//! Pure-Rust adapters (MSRV 1.85 compatible, permissive MIT/Apache-2.0):
//! - Rust: `ra_ap_syntax` (0.0.273)
//! - JS/JSX/TS/TSX/MJS: `oxc_parser` (0.75.0, arena freed per file)
//! - Python / `.pyi`: `rustpython-parser` (0.4.0, location enabled)
//!
//! Controlled by `MEMORYCASTLE_CODE_PARSER=auto|scanner|ast-strict` (unset = `auto`).
//! Unsupported languages always use the legacy line scanner in every mode.
//! In `auto` mode, malformed files either recover valid AST regions or fall back
//! once for the entire file to the scanner—never merging duplicate results.

use crate::code::{self, Def, MAX_CALLS_PER_DEF, MAX_VARIANTS_PER_ENUM, METHOD_STOPLIST, MIN_CALL_LEN, NAME_STOPLIST};
use crate::error::Result;
use std::collections::{HashMap, HashSet};

pub const ADAPTER_VERSIONS: &str = "ra_ap_syntax=0.0.273,oxc_parser=0.75.1,rustpython-parser=0.4.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParserMode {
    Auto,
    Scanner,
    AstStrict,
}

impl ParserMode {
    pub fn from_env() -> Self {
        match std::env::var("MEMORYCASTLE_CODE_PARSER")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "scanner" => Self::Scanner,
            "ast-strict" | "strict" => Self::AstStrict,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Scanner => "scanner",
            Self::AstStrict => "ast-strict",
        }
    }
}

/// Deterministic fingerprint covering `CODE_VERSION`, parser mode, and enabled
/// adapter versions. A change invalidates cached code facts even when file
/// content hash, size, and mtime are unchanged.
pub fn extraction_fingerprint(mode: ParserMode) -> String {
    format!("v={}|mode={}|adapters={}", code::CODE_VERSION, mode.as_str(), ADAPTER_VERSIONS)
}

/// True for extensions backed by a pure-Rust AST adapter.
pub fn supports_ast(ext: &str) -> bool {
    matches!(ext, "rs" | "js" | "jsx" | "mjs" | "ts" | "tsx" | "py" | "pyi")
}

/// Unified per-file extraction result emitted by every adapter and the scanner.
#[derive(Debug, Default)]
pub struct FileFacts {
    pub parser: &'static str,
    pub recovered: bool,
    pub fallback_reason: Option<String>,
    pub defs: Vec<Def>,
    pub imports: Vec<String>,
    pub calls: Vec<(String, String, u32, String)>,
}

/// Maps UTF-8 byte offsets to 1-based inclusive line numbers, handling `\n` and `\r\n`.
struct LineIndex {
    line_starts: Vec<usize>,
    total_lines: u32,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut line_starts = vec![0usize];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        let total_lines = if text.is_empty() {
            1
        } else if text.ends_with('\n') {
            (line_starts.len() - 1).max(1) as u32
        } else {
            line_starts.len() as u32
        };
        Self { line_starts, total_lines }
    }

    fn line_of(&self, byte_offset: usize) -> u32 {
        match self.line_starts.binary_search(&byte_offset) {
            Ok(idx) => (idx + 1).min(self.total_lines as usize) as u32,
            Err(idx) => idx.max(1).min(self.total_lines as usize) as u32,
        }
    }

    fn line_text<'a>(&self, text: &'a str, one_based_line: u32) -> &'a str {
        let idx = one_based_line.saturating_sub(1) as usize;
        let start = *self.line_starts.get(idx).unwrap_or(&0);
        let end = self.line_starts.get(idx + 1).copied().unwrap_or(text.len());
        text[start..end.min(text.len())].trim_end_matches(&['\r', '\n'][..]).trim()
    }
}

fn anchor_of(li: &LineIndex, text: &str, line: u32) -> String {
    li.line_text(text, line).chars().take(160).collect()
}

fn ext_of(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or("")
}

fn valid_call_name(name: &str, is_method: bool) -> bool {
    if name.len() < MIN_CALL_LEN || NAME_STOPLIST.contains(&name) {
        return false;
    }
    if is_method && METHOD_STOPLIST.contains(&name) {
        return false;
    }
    true
}

fn push_unique_import(path: &str, out: &mut Vec<String>, cand: String) {
    if cand != path && !out.contains(&cand) {
        out.push(cand);
    }
}

fn resolve_stem(path: &str, stem: &str, exts: &[&str], by_name: &HashMap<&str, Vec<&String>>) -> Option<String> {
    let dir = path.rfind('/').map(|i| &path[..i]).unwrap_or("");
    // First try relative to the importing file's directory.
    if let Some(rel_stem) = stem.strip_prefix("./").or_else(|| stem.strip_prefix("../")) {
        let mut parts: Vec<&str> = if dir.is_empty() { Vec::new() } else { dir.split('/').collect() };
        for seg in stem.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        let joined = parts.join("/");
        let base = joined.rsplit('/').next().unwrap_or(&joined);
        for e in exts {
            let exact = format!("{joined}.{e}");
            let fname = format!("{base}.{e}");
            if let Some(v) = by_name.get(fname.as_str()) {
                if let Some(hit) = v.iter().find(|p| ***p == exact) {
                    return Some((*hit).clone());
                }
            }
        }
        // Index files (`./dir` -> `./dir/index.ts`).
        for e in exts {
            let exact = format!("{joined}/index.{e}");
            let fname = format!("index.{e}");
            if let Some(v) = by_name.get(fname.as_str()) {
                if let Some(hit) = v.iter().find(|p| ***p == exact) {
                    return Some((*hit).clone());
                }
            }
        }
        let _ = rel_stem;
    }
    let clean = stem.rsplit('/').next().unwrap_or(stem);
    for e in exts {
        let fname = format!("{clean}.{e}");
        if let Some(v) = by_name.get(fname.as_str()) {
            if v.len() == 1 {
                return Some(v[0].clone());
            }
            let best = v.iter().max_by_key(|c| common_prefix(c, path))?;
            return Some((*best).clone());
        }
    }
    None
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// Calls `extract_file` using the configured parser mode.
pub fn extract_file(
    path: &str,
    text: &str,
    by_name: &HashMap<&str, Vec<&String>>,
    call_names: Option<&HashMap<String, usize>>,
    mode: ParserMode,
) -> Result<FileFacts> {
    let ext = ext_of(path);
    if mode == ParserMode::Scanner || !supports_ast(ext) {
        return Ok(extract_with_scanner(path, text, by_name, call_names, None));
    }
    let ast_res = match ext {
        "rs" => extract_rust(path, text, by_name, call_names),
        "js" | "jsx" | "mjs" | "ts" | "tsx" => extract_js_ts(path, text, by_name, call_names),
        "py" | "pyi" => extract_python(path, text, by_name, call_names),
        _ => unreachable!(),
    };
    match ast_res {
        Ok(facts) => Ok(facts),
        Err(reason) => {
            if mode == ParserMode::AstStrict {
                Err(crate::err!("ast-strict failure for {path} ({ext}): {reason}"))
            } else {
                Ok(extract_with_scanner(path, text, by_name, call_names, Some(reason)))
            }
        }
    }
}

fn extract_with_scanner(
    path: &str,
    text: &str,
    by_name: &HashMap<&str, Vec<&String>>,
    call_names: Option<&HashMap<String, usize>>,
    fallback_reason: Option<String>,
) -> FileFacts {
    let defs = code::definitions(path, text);
    let imports = code::imports(path, text, by_name);
    let calls = match call_names {
        Some(names) => code::calls_in(path, text, names),
        None => Vec::new(),
    };
    FileFacts {
        parser: "scanner",
        recovered: false,
        fallback_reason,
        defs,
        imports,
        calls,
    }
}

/// Helper to push a deduplicated call edge obeying `MAX_CALLS_PER_DEF`.
struct CallCollector<'a> {
    out: Vec<(String, String, u32, String)>,
    per: HashMap<String, usize>,
    seen: HashSet<(String, String, String)>,
    names: Option<&'a HashMap<String, usize>>,
}

impl<'a> CallCollector<'a> {
    fn new(names: Option<&'a HashMap<String, usize>>) -> Self {
        Self { out: Vec::new(), per: HashMap::new(), seen: HashSet::new(), names }
    }

    fn record(&mut self, caller: &str, callee: &str, line: u32, qual: &str, is_method: bool) {
        if caller.is_empty() || caller == callee || !valid_call_name(callee, is_method) {
            return;
        }
        if let Some(names) = self.names {
            if !names.contains_key(callee) {
                return;
            }
        }
        let n = self.per.get(caller).copied().unwrap_or(0);
        if n >= MAX_CALLS_PER_DEF {
            return;
        }
        let key = (caller.to_string(), callee.to_string(), qual.to_string());
        if self.seen.insert(key) {
            *self.per.entry(caller.to_string()).or_insert(0) += 1;
            self.out.push((caller.to_string(), callee.to_string(), line, qual.to_string()));
        }
    }
}

// =============================================================================
// Rust adapter (`ra_ap_syntax`)
// =============================================================================

fn extract_rust(
    path: &str,
    text: &str,
    by_name: &HashMap<&str, Vec<&String>>,
    call_names: Option<&HashMap<String, usize>>,
) -> std::result::Result<FileFacts, String> {
    use ra_ap_syntax::ast::{self, HasName};
    use ra_ap_syntax::{AstNode, Edition, SourceFile, SyntaxKind, TextRange};

    let parse = SourceFile::parse(text, Edition::Edition2021);
    let errors = parse.errors();
    let recovered = !errors.is_empty();
    let root = parse.tree();
    let li = LineIndex::new(text);

    let mut defs: Vec<Def> = Vec::new();
    let mut imports: Vec<String> = Vec::new();
    let mut calls = CallCollector::new(call_names);
    let dir = path.rfind('/').map(|i| &path[..i]).unwrap_or("");

    let span_of = |range: TextRange| -> (u32, u32) {
        let start = li.line_of(usize::from(range.start()));
        let end_off = usize::from(range.end()).saturating_sub(1).max(usize::from(range.start()));
        let end = li.line_of(end_off).max(start);
        (start, end)
    };

    let mut caller_stack: Vec<(TextRange, String)> = Vec::new();

    for event in root.syntax().preorder() {
        match event {
            ra_ap_syntax::WalkEvent::Enter(node) => {
                let range = node.text_range();
                match node.kind() {
                    SyntaxKind::FN => {
                        if let Some(f) = ast::Fn::cast(node.clone()) {
                            if let Some(name) = f.name() {
                                let (line, end) = span_of(range);
                                let n = name.text().to_string();
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: n.clone(),
                                    kind: "fn",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                                caller_stack.push((range, n));
                            }
                        }
                    }
                    SyntaxKind::STRUCT => {
                        if let Some(s) = ast::Struct::cast(node.clone()) {
                            if let Some(name) = s.name() {
                                let (line, end) = span_of(range);
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: name.text().to_string(),
                                    kind: "type",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                            }
                        }
                    }
                    SyntaxKind::ENUM => {
                        if let Some(e) = ast::Enum::cast(node.clone()) {
                            if let Some(name) = e.name() {
                                let (line, end) = span_of(range);
                                // Use kind `"type"` to match scanner & `code::owners()` so variants inherit enclosing enum owner.
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: name.text().to_string(),
                                    kind: "type",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                            }
                            if let Some(list) = e.variant_list() {
                                for (idx, v) in list.variants().enumerate() {
                                    if idx >= MAX_VARIANTS_PER_ENUM {
                                        break;
                                    }
                                    if let Some(vname) = v.name() {
                                        let (vline, vend) = span_of(v.syntax().text_range());
                                        defs.push(Def {
                                            path: path.to_string(),
                                            name: vname.text().to_string(),
                                            kind: "variant",
                                            line: vline,
                                            end: vend,
                                            anchor: anchor_of(&li, text, vline),
                                        });
                                    }
                                }
                            }
                        }
                    }
                    SyntaxKind::TRAIT => {
                        if let Some(t) = ast::Trait::cast(node.clone()) {
                            if let Some(name) = t.name() {
                                let (line, end) = span_of(range);
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: name.text().to_string(),
                                    kind: "trait",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                            }
                        }
                    }
                    SyntaxKind::TYPE_ALIAS => {
                        if let Some(t) = ast::TypeAlias::cast(node.clone()) {
                            if let Some(name) = t.name() {
                                let (line, end) = span_of(range);
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: name.text().to_string(),
                                    kind: "type",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                            }
                        }
                    }
                    SyntaxKind::CONST => {
                        if let Some(c) = ast::Const::cast(node.clone()) {
                            if let Some(name) = c.name() {
                                let (line, end) = span_of(range);
                                let n = name.text().to_string();
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: n.clone(),
                                    kind: "const",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                                if end > line {
                                    caller_stack.push((range, n));
                                }
                            }
                        }
                    }
                    SyntaxKind::STATIC => {
                        if let Some(s) = ast::Static::cast(node.clone()) {
                            if let Some(name) = s.name() {
                                let (line, end) = span_of(range);
                                let n = name.text().to_string();
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: n.clone(),
                                    kind: "const",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                                if end > line {
                                    caller_stack.push((range, n));
                                }
                            }
                        }
                    }
                    SyntaxKind::MODULE => {
                        if let Some(m) = ast::Module::cast(node.clone()) {
                            if let Some(name) = m.name() {
                                let mod_name = name.text().to_string();
                                if m.item_list().is_none() {
                                    for cand in [format!("{dir}/{mod_name}.rs"), format!("{dir}/{mod_name}/mod.rs")] {
                                        let cand = cand.trim_start_matches('/').to_string();
                                        let fname = cand.rsplit('/').next().unwrap_or(&cand);
                                        if by_name.get(fname).is_some_and(|v| v.iter().any(|p| **p == cand)) {
                                            push_unique_import(path, &mut imports, cand);
                                            break;
                                        }
                                    }
                                } else {
                                    let (line, end) = span_of(range);
                                    defs.push(Def {
                                        path: path.to_string(),
                                        name: mod_name,
                                        kind: "mod",
                                        line,
                                        end,
                                        anchor: anchor_of(&li, text, line),
                                    });
                                }
                            }
                        }
                    }
                    SyntaxKind::MACRO_RULES => {
                        if let Some(m) = ast::MacroRules::cast(node.clone()) {
                            if let Some(name) = m.name() {
                                let (line, end) = span_of(range);
                                defs.push(Def {
                                    path: path.to_string(),
                                    name: name.text().to_string(),
                                    kind: "macro",
                                    line,
                                    end,
                                    anchor: anchor_of(&li, text, line),
                                });
                            }
                        }
                    }
                    SyntaxKind::USE => {
                        if let Some(u) = ast::Use::cast(node.clone()) {
                            if let Some(tree) = u.use_tree() {
                                let raw = tree.syntax().text().to_string();
                                for prefix in ["crate::", "super::", "self::"] {
                                    if let Some(rest) = raw.strip_prefix(prefix) {
                                        let seg = rest
                                            .split("::")
                                            .next()
                                            .unwrap_or("")
                                            .trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                                        if !seg.is_empty() {
                                            if let Some(resolved) = resolve_stem(path, seg, &["rs"], by_name) {
                                                push_unique_import(path, &mut imports, resolved);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    SyntaxKind::CALL_EXPR => {
                        if let Some((_, caller)) = caller_stack.last() {
                            if let Some(ce) = ast::CallExpr::cast(node.clone()) {
                                if let Some(expr) = ce.expr() {
                                    let expr_txt = expr.syntax().text().to_string();
                                    let trimmed = expr_txt.trim();
                                    let line = li.line_of(usize::from(range.start()));
                                    if let Some((qual, callee)) = trimmed.rsplit_once("::") {
                                        let q = qual.trim();
                                        let c = callee.split('<').next().unwrap_or(callee).trim();
                                        calls.record(caller, c, line, q, false);
                                    } else {
                                        let c = trimmed.split('<').next().unwrap_or(trimmed).trim();
                                        calls.record(caller, c, line, "", false);
                                    }
                                }
                            }
                        }
                    }
                    SyntaxKind::METHOD_CALL_EXPR => {
                        if let Some((_, caller)) = caller_stack.last() {
                            if let Some(mc) = ast::MethodCallExpr::cast(node.clone()) {
                                if let Some(name) = mc.name_ref() {
                                    let line = li.line_of(usize::from(range.start()));
                                    let recv = mc
                                        .receiver()
                                        .map(|r| {
                                            let s = r.syntax().text().to_string();
                                            let s = s.trim();
                                            if s.len() <= 40 && !s.contains('\n') {
                                                s.to_string()
                                            } else {
                                                String::new()
                                            }
                                        })
                                        .unwrap_or_default();
                                    calls.record(caller, &name.text(), line, &recv, true);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            ra_ap_syntax::WalkEvent::Leave(node) => {
                if let Some((top_range, _)) = caller_stack.last() {
                    if *top_range == node.text_range() {
                        caller_stack.pop();
                    }
                }
            }
        }
    }

    if recovered && defs.is_empty() && text.contains("fn ") {
        return Err(format!("{} parse errors with zero definitions recovered", errors.len()));
    }

    Ok(FileFacts {
        parser: "ra_ap_syntax",
        recovered,
        fallback_reason: None,
        defs,
        imports,
        calls: calls.out,
    })
}

// =============================================================================
// JS / JSX / TS / TSX / MJS adapter (`oxc_parser`)
// =============================================================================

fn extract_js_ts(
    path: &str,
    text: &str,
    by_name: &HashMap<&str, Vec<&String>>,
    call_names: Option<&HashMap<String, usize>>,
) -> std::result::Result<FileFacts, String> {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{
        BindingPatternKind, CallExpression, Declaration, ExportDefaultDeclarationKind, Expression,
        NewExpression, Statement,
    };
    use oxc_ast_visit::{walk, Visit};
    use oxc_parser::Parser;
    use oxc_span::{GetSpan, SourceType};

    let source_type = SourceType::from_path(path).unwrap_or_else(|_| match ext_of(path) {
        "tsx" => SourceType::tsx(),
        "ts" => SourceType::ts(),
        "jsx" => SourceType::jsx(),
        _ => SourceType::mjs(),
    });

    // Arena is allocated per file and dropped before returning.
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, text, source_type).parse();
    let recovered = !ret.errors.is_empty();
    let li = LineIndex::new(text);

    struct JsVisitor<'a> {
        path: &'a str,
        text: &'a str,
        li: &'a LineIndex,
        by_name: &'a HashMap<&'a str, Vec<&'a String>>,
        defs: Vec<Def>,
        imports: Vec<String>,
        calls: CallCollector<'a>,
        caller_stack: Vec<String>,
    }

    impl<'a> JsVisitor<'a> {
        fn span_lines(&self, start: u32, end: u32) -> (u32, u32) {
            let l1 = self.li.line_of(start as usize);
            let eoff = end.saturating_sub(1).max(start) as usize;
            let l2 = self.li.line_of(eoff).max(l1);
            (l1, l2)
        }

        fn push_def(&mut self, name: &str, kind: &'static str, start: u32, end: u32) {
            if name.is_empty() {
                return;
            }
            let (line, end_line) = self.span_lines(start, end);
            self.defs.push(Def {
                path: self.path.to_string(),
                name: name.to_string(),
                kind,
                line,
                end: end_line,
                anchor: anchor_of(self.li, self.text, line),
            });
        }

        fn resolve_js_import(&mut self, spec: &str) {
            if let Some(resolved) = resolve_stem(self.path, spec, &["ts", "tsx", "js", "jsx", "mjs"], self.by_name) {
                push_unique_import(self.path, &mut self.imports, resolved);
            }
        }
    }

    impl<'a, 'b> Visit<'b> for JsVisitor<'a> {
        fn visit_import_declaration(&mut self, it: &oxc_ast::ast::ImportDeclaration<'b>) {
            self.resolve_js_import(it.source.value.as_str());
        }

        fn visit_export_all_declaration(&mut self, it: &oxc_ast::ast::ExportAllDeclaration<'b>) {
            self.resolve_js_import(it.source.value.as_str());
        }

        fn visit_export_named_declaration(&mut self, it: &oxc_ast::ast::ExportNamedDeclaration<'b>) {
            if let Some(src) = &it.source {
                self.resolve_js_import(src.value.as_str());
            }
            walk::walk_export_named_declaration(self, it);
        }

        fn visit_export_default_declaration(&mut self, it: &oxc_ast::ast::ExportDefaultDeclaration<'b>) {
            if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &it.declaration {
                if let Some(id) = &f.id {
                    self.push_def(id.name.as_str(), "fn", f.span.start, f.span.end);
                    self.caller_stack.push(id.name.to_string());
                    walk::walk_function(self, f, oxc_syntax::scope::ScopeFlags::empty());
                    self.caller_stack.pop();
                    return;
                }
            }
            walk::walk_export_default_declaration(self, it);
        }

        fn visit_function(&mut self, it: &oxc_ast::ast::Function<'b>, flags: oxc_syntax::scope::ScopeFlags) {
            if let Some(id) = &it.id {
                let name = id.name.as_str();
                self.push_def(name, "fn", it.span.start, it.span.end);
                self.caller_stack.push(name.to_string());
                walk::walk_function(self, it, flags);
                self.caller_stack.pop();
            } else {
                walk::walk_function(self, it, flags);
            }
        }

        fn visit_class(&mut self, it: &oxc_ast::ast::Class<'b>) {
            if let Some(id) = &it.id {
                self.push_def(id.name.as_str(), "type", it.span.start, it.span.end);
            }
            walk::walk_class(self, it);
        }

        fn visit_method_definition(&mut self, it: &oxc_ast::ast::MethodDefinition<'b>) {
            let name = it.key.static_name();
            if let Some(n) = name {
                self.push_def(n.as_ref(), "fn", it.span.start, it.span.end);
                self.caller_stack.push(n.into_owned());
                walk::walk_method_definition(self, it);
                self.caller_stack.pop();
            } else {
                walk::walk_method_definition(self, it);
            }
        }

        fn visit_ts_interface_declaration(&mut self, it: &oxc_ast::ast::TSInterfaceDeclaration<'b>) {
            self.push_def(it.id.name.as_str(), "type", it.span.start, it.span.end);
            walk::walk_ts_interface_declaration(self, it);
        }

        fn visit_ts_type_alias_declaration(&mut self, it: &oxc_ast::ast::TSTypeAliasDeclaration<'b>) {
            self.push_def(it.id.name.as_str(), "type", it.span.start, it.span.end);
            walk::walk_ts_type_alias_declaration(self, it);
        }

        fn visit_ts_enum_declaration(&mut self, it: &oxc_ast::ast::TSEnumDeclaration<'b>) {
            self.push_def(it.id.name.as_str(), "type", it.span.start, it.span.end);
            walk::walk_ts_enum_declaration(self, it);
        }

        fn visit_variable_declarator(&mut self, it: &oxc_ast::ast::VariableDeclarator<'b>) {
            let is_fn_init = matches!(
                it.init,
                Some(Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_))
            );
            if let BindingPatternKind::BindingIdentifier(id) = &it.id.kind {
                if is_fn_init {
                    self.push_def(id.name.as_str(), "fn", it.span.start, it.span.end);
                    self.caller_stack.push(id.name.to_string());
                    walk::walk_variable_declarator(self, it);
                    self.caller_stack.pop();
                    return;
                }
            }
            walk::walk_variable_declarator(self, it);
        }

        fn visit_call_expression(&mut self, it: &CallExpression<'b>) {
            let line = self.li.line_of(it.span.start as usize);
            match &it.callee {
                Expression::Identifier(id) => {
                    if id.name.as_str() == "require" {
                        if let Some(arg) = it.arguments.first().and_then(|a| a.as_expression()) {
                            if let Expression::StringLiteral(s) = arg {
                                self.resolve_js_import(s.value.as_str());
                            }
                        }
                    } else if let Some(caller) = self.caller_stack.last() {
                        self.calls.record(caller, id.name.as_str(), line, "", false);
                    }
                }
                Expression::StaticMemberExpression(mem) => {
                    if let Some(caller) = self.caller_stack.last() {
                        let sp = mem.object.span();
                        let recv = &self.text[sp.start as usize..sp.end as usize];
                        let qual = if recv.len() <= 40 && !recv.contains('\n') { recv } else { "" };
                        self.calls.record(caller, mem.property.name.as_str(), line, qual, true);
                    }
                }
                _ => {}
            }
            walk::walk_call_expression(self, it);
        }

        fn visit_new_expression(&mut self, it: &NewExpression<'b>) {
            if let Some(caller) = self.caller_stack.last() {
                if let Expression::Identifier(id) = &it.callee {
                    let line = self.li.line_of(it.span.start as usize);
                    self.calls.record(caller, id.name.as_str(), line, "new", false);
                }
            }
            walk::walk_new_expression(self, it);
        }

        fn visit_statement(&mut self, it: &Statement<'b>) {
            if let Statement::ExportNamedDeclaration(e) = it {
                if let Some(Declaration::VariableDeclaration(_)) = &e.declaration {
                    walk::walk_statement(self, it);
                    return;
                }
            }
            walk::walk_statement(self, it);
        }
    }

    let mut v = JsVisitor {
        path,
        text,
        li: &li,
        by_name,
        defs: Vec::new(),
        imports: Vec::new(),
        calls: CallCollector::new(call_names),
        caller_stack: Vec::new(),
    };
    v.visit_program(&ret.program);

    if recovered && ret.panicked {
        return Err(format!("oxc panicked with {} errors", ret.errors.len()));
    }

    Ok(FileFacts {
        parser: "oxc_parser",
        recovered,
        fallback_reason: None,
        defs: v.defs,
        imports: v.imports,
        calls: v.calls.out,
    })
}

// =============================================================================
// Python / `.pyi` adapter (`rustpython-parser`)
// =============================================================================

fn extract_python(
    path: &str,
    text: &str,
    by_name: &HashMap<&str, Vec<&String>>,
    call_names: Option<&HashMap<String, usize>>,
) -> std::result::Result<FileFacts, String> {
    use rustpython_parser::ast::{self, Ranged, Stmt};
    use rustpython_parser::{parse, Mode};

    let parsed = parse(text, Mode::Module, path).map_err(|e| format!("python parse error: {e}"))?;
    let li = LineIndex::new(text);

    struct PyExtractor<'a> {
        path: &'a str,
        text: &'a str,
        li: &'a LineIndex,
        by_name: &'a HashMap<&'a str, Vec<&'a String>>,
        defs: Vec<Def>,
        imports: Vec<String>,
        calls: CallCollector<'a>,
        caller_stack: Vec<String>,
    }

    impl<'a> PyExtractor<'a> {
        fn push_def(&mut self, name: &str, kind: &'static str, range: rustpython_parser::text_size::TextRange) {
            let start = usize::from(range.start());
            let end_off = usize::from(range.end()).saturating_sub(1).max(start);
            let line = self.li.line_of(start);
            let end = self.li.line_of(end_off).max(line);
            self.defs.push(Def {
                path: self.path.to_string(),
                name: name.to_string(),
                kind,
                line,
                end,
                anchor: anchor_of(self.li, self.text, line),
            });
        }

        fn visit_stmts(&mut self, stmts: &[Stmt]) {
            for s in stmts {
                self.visit_stmt(s);
            }
        }

        fn visit_stmt(&mut self, stmt: &Stmt) {
            match stmt {
                Stmt::FunctionDef(f) => {
                    self.push_def(f.name.as_str(), "fn", f.range());
                    self.caller_stack.push(f.name.to_string());
                    self.visit_stmts(&f.body);
                    self.caller_stack.pop();
                }
                Stmt::AsyncFunctionDef(f) => {
                    self.push_def(f.name.as_str(), "fn", f.range());
                    self.caller_stack.push(f.name.to_string());
                    self.visit_stmts(&f.body);
                    self.caller_stack.pop();
                }
                Stmt::ClassDef(c) => {
                    self.push_def(c.name.as_str(), "type", c.range());
                    self.visit_stmts(&c.body);
                }
                Stmt::Import(im) => {
                    for alias in &im.names {
                        let stem = alias.name.rsplit('.').next().unwrap_or(&alias.name);
                        if let Some(resolved) = resolve_stem(self.path, stem, &["py", "pyi"], self.by_name) {
                            push_unique_import(self.path, &mut self.imports, resolved);
                        }
                    }
                }
                Stmt::ImportFrom(im) => {
                    if let Some(module) = &im.module {
                        let stem = module.rsplit('.').next().unwrap_or(module);
                        if let Some(resolved) = resolve_stem(self.path, stem, &["py", "pyi"], self.by_name) {
                            push_unique_import(self.path, &mut self.imports, resolved);
                        }
                    }
                }
                Stmt::If(s) => {
                    self.visit_expr(&s.test);
                    self.visit_stmts(&s.body);
                    self.visit_stmts(&s.orelse);
                }
                Stmt::For(s) => {
                    self.visit_expr(&s.iter);
                    self.visit_stmts(&s.body);
                    self.visit_stmts(&s.orelse);
                }
                Stmt::AsyncFor(s) => {
                    self.visit_expr(&s.iter);
                    self.visit_stmts(&s.body);
                    self.visit_stmts(&s.orelse);
                }
                Stmt::While(s) => {
                    self.visit_expr(&s.test);
                    self.visit_stmts(&s.body);
                    self.visit_stmts(&s.orelse);
                }
                Stmt::With(s) => {
                    for item in &s.items {
                        self.visit_expr(&item.context_expr);
                    }
                    self.visit_stmts(&s.body);
                }
                Stmt::AsyncWith(s) => {
                    for item in &s.items {
                        self.visit_expr(&item.context_expr);
                    }
                    self.visit_stmts(&s.body);
                }
                Stmt::Try(s) => {
                    self.visit_stmts(&s.body);
                    for h in &s.handlers {
                        let ast::ExceptHandler::ExceptHandler(hh) = h;
                        self.visit_stmts(&hh.body);
                    }
                    self.visit_stmts(&s.orelse);
                    self.visit_stmts(&s.finalbody);
                }
                Stmt::Expr(s) => self.visit_expr(&s.value),
                Stmt::Return(s) => {
                    if let Some(v) = &s.value {
                        self.visit_expr(v);
                    }
                }
                Stmt::Assign(s) => self.visit_expr(&s.value),
                Stmt::AnnAssign(s) => {
                    if let Some(v) = &s.value {
                        self.visit_expr(v);
                    }
                }
                Stmt::AugAssign(s) => self.visit_expr(&s.value),
                Stmt::Assert(s) => self.visit_expr(&s.test),
                Stmt::Raise(s) => {
                    if let Some(v) = &s.exc {
                        self.visit_expr(v);
                    }
                }
                _ => {}
            }
        }

        fn visit_expr(&mut self, expr: &ast::Expr) {
            match expr {
                ast::Expr::Call(c) => {
                    let line = self.li.line_of(usize::from(c.range().start()));
                    if let Some(caller) = self.caller_stack.last() {
                        match c.func.as_ref() {
                            ast::Expr::Name(n) => {
                                self.calls.record(caller, n.id.as_str(), line, "", false);
                            }
                            ast::Expr::Attribute(a) => {
                                let sp = a.value.range();
                                let recv = &self.text[usize::from(sp.start())..usize::from(sp.end())];
                                let qual = if recv.len() <= 40 && !recv.contains('\n') { recv } else { "" };
                                self.calls.record(caller, a.attr.as_str(), line, qual, true);
                            }
                            _ => {}
                        }
                    }
                    self.visit_expr(&c.func);
                    for arg in &c.args {
                        self.visit_expr(arg);
                    }
                    for kw in &c.keywords {
                        self.visit_expr(&kw.value);
                    }
                }
                ast::Expr::Attribute(a) => self.visit_expr(&a.value),
                ast::Expr::Await(a) => self.visit_expr(&a.value),
                ast::Expr::BoolOp(b) => {
                    for v in &b.values {
                        self.visit_expr(v);
                    }
                }
                ast::Expr::BinOp(b) => {
                    self.visit_expr(&b.left);
                    self.visit_expr(&b.right);
                }
                ast::Expr::UnaryOp(u) => self.visit_expr(&u.operand),
                ast::Expr::IfExp(i) => {
                    self.visit_expr(&i.test);
                    self.visit_expr(&i.body);
                    self.visit_expr(&i.orelse);
                }
                ast::Expr::Compare(c) => {
                    self.visit_expr(&c.left);
                    for comp in &c.comparators {
                        self.visit_expr(comp);
                    }
                }
                ast::Expr::List(l) => {
                    for e in &l.elts {
                        self.visit_expr(e);
                    }
                }
                ast::Expr::Tuple(t) => {
                    for e in &t.elts {
                        self.visit_expr(e);
                    }
                }
                ast::Expr::Set(s) => {
                    for e in &s.elts {
                        self.visit_expr(e);
                    }
                }
                ast::Expr::Dict(d) => {
                    for k in d.keys.iter().flatten() {
                        self.visit_expr(k);
                    }
                    for v in &d.values {
                        self.visit_expr(v);
                    }
                }
                ast::Expr::ListComp(c) => self.visit_expr(&c.elt),
                ast::Expr::SetComp(c) => self.visit_expr(&c.elt),
                ast::Expr::GeneratorExp(c) => self.visit_expr(&c.elt),
                ast::Expr::DictComp(c) => {
                    self.visit_expr(&c.key);
                    self.visit_expr(&c.value);
                }
                ast::Expr::Subscript(s) => {
                    self.visit_expr(&s.value);
                    self.visit_expr(&s.slice);
                }
                ast::Expr::Lambda(l) => self.visit_expr(&l.body),
                _ => {}
            }
        }
    }

    let mut ex = PyExtractor {
        path,
        text,
        li: &li,
        by_name,
        defs: Vec::new(),
        imports: Vec::new(),
        calls: CallCollector::new(call_names),
        caller_stack: Vec::new(),
    };
    if let ast::Mod::Module(m) = parsed {
        ex.visit_stmts(&m.body);
    }

    Ok(FileFacts {
        parser: "rustpython-parser",
        recovered: false,
        fallback_reason: None,
        defs: ex.defs,
        imports: ex.imports,
        calls: ex.calls.out,
    })
}
