use clap::{Args, Parser, Subcommand};
use memorycastle::graph;
use memorycastle::app::{Context, AGENT_SNIPPET};
use memorycastle::project::{self, ScopeFlags};
use memorycastle::search::{GrepMemory, Mode, SearchOptions, StoreMemory};
use memorycastle::{db, embed, eval, mcp, serve, store, Result};
use std::path::PathBuf;
use std::time::Duration;

const LINKS_HELP: &str = "\
links: section | use case | command
before edit | function holding a line, its notes | memcastle links <file> --at <line>
find code | where defined, callers, callees, notes | memcastle links <symbol>
change signature | one span per call site, and constants | memcastle links <symbol> --context
every caller | also under 0.3; every call site with --context | memcastle links <symbol> --all
task | only the notes that matter for a change (sends them to Jev) | memcastle links <symbol> --for '<task>'
judged gate | edits judged against your last prompt (sends notes to Jev) | memcastle project judge on
one of many | the definition in that file or directory | memcastle links crates/server/src/auth.rs::refresh
json | notes, definitions, scored callers, call sites | memcastle --json links <symbol> --context
new file | its notes, or what it defines and who uses it | memcastle links <file>
history | how a decision changed | memcastle history <note.md>
read as: path:a-b = read those lines, not the file
read as: caller path:line 0.9 = chance this call reaches this definition: 1.0 same file, 0.2 lowest
read as: caller under 0.7 = check the call site; it may reach another definition
read as: +N by name only, under 0.3 = calls too unlikely to list, counted only; --all lists them
read as: read: path:a-b caller calls name 0.7 = one call site, the lines around it, its confidence
read as: too wide: read path:a-b = function over 150 lines, read the block shown
read as: blocks: a-b header = inner blocks of a function over 150 lines, read the one you edit
read as: lines 9-11 Decision = note sections naming it; read those lines, not the note
read as: decision <sentence> = the note's first Decision sentence (first two notes)
read as: judge 0.75 for this task = Jev's score, 0 to 1; only notes at 0.6 or more print
read as: judge ...: the task changes or retries what it decided = read that note before the edit
read as: rejected 0.90 = the edit may bring back what the note ruled out
read as: N notes ... left out: no match for the task = links <file> lists them all
read as: tripwire: this edit adds `0.40` = a value a note's Rejected section tried and dropped
read as: nodes.store( = a field's declared type (nodes: Nodes) points at Nodes::store
read as: as foo::bar = spelling the note used, or the neighbour it was ranked by
read as: superseded by X = decision reversed, act on X
read as: no notes link to X, nothing after = not indexed; check spelling or run graph --code
limits: edges are by name; a call through a trait or a macro is missed
combine: printed range | sed -n 'a,bp' path, or Read with offset and limit
combine: trait, macro or callback call | grep -rn \"name(\" or a language server
combine: no notes link to X, still after graph --code | grep -rn X, then read the code
combine: changing a signature | links <symbol> --context, then build; the compiler lists all
combine: config key, string, flag | grep -rn; the index holds definitions and calls only
";

const SEARCH_HELP: &str = "\
search: section | use case | command
decide | a choice or a fix in an area with history | memcastle search \"<question>\"
other words | a why or design question: one more wording, merged | memcastle search \"<question>\" --also \"<repo's words>\"
full sections | the matched bullets of Decision, Rejected, Measured | memcastle search \"<question>\" --sections
whole sections | every line of each section | memcastle search \"<question>\" --whole
past work | user says \"like we did X\", or resuming | memcastle search \"<X in its own words>\" --sections
sister repo | question about a repo in a declared group | memcastle search \"<question>\" --related
ranking | why a hit ranked there, stage timings | memcastle search \"<question>\" --explain
learned | questions searches learned, teach or drop one | memcastle learned; learned add <note.md> \"<q>\"
skip | routine edits, reading code, running tests | use links before an edit
read as: read note.md:13-14  rejected: <sentence> = a note's matched lines and one sentence of that section, best first
read as: rejected: = tried and dropped; decision: = the recorded choice
read as: (superseded by X) = decision reversed, act on X
read as: (may be stale: f changed since) = run links f first
read as: open path:a-b  name, called by c path:line = code to read and its callers, from the code graph
read as: --sections/--full: note.md:13-14 0.71 Rejected = lines, confidence 0 to 1 (1.00 exact identifier, under 0.36 dropped), section
read as: --sections/--full: lines 13-14 0.71 Rejected, 9-10 0.53 Decision = note parts best first
read as: --sections/--full: code changed since: <symbols> = that code changed after the note
read as: … lines 27-51 = bullets that did not match; sed -n '27,51p' note.md if needed
read as: learned 0.88 (--explain) = an earlier question this close was answered by this note
read as: read after a similar question = the code an earlier asker of this question read next
read as: --sections/--full: read first a. path:a-b name score why = code spans to read first
read as: no note on this; read the code = store has nothing; work from the code and say so
cite as: memorycastle/journal/<note>.md:<line>
combine: printed range | sed -n 'a,bp' path, or Read with offset and limit
combine: no note on this | grep -rn the names you know, then read the code
";

#[derive(Parser)]
#[command(name = "memorycastle", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("MC_GIT_REV"), ")"), about = "Per-project memory for coding agents: decisions, rejected attempts, measurements, preferences", after_help = "Full usage guide for agents, as Markdown:  memcastle guide")]
struct Cli {
    /// Act on a named project instead of the git checkout you are in.
    #[arg(long, global = true)]
    project: Option<String>,
    /// Print results as JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Suppress download progress.
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Print opt-in local stage timings and graph counts on stderr (no source text).
    #[arg(long, global = true)]
    profile: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Default)]
struct ScopeArgs {
    /// Include sibling projects in the same group (ranked at 0.6).
    #[arg(long)]
    related: bool,
    /// Also search projects whose name matches this glob.
    #[arg(long = "in", value_name = "GLOB")]
    project_glob: Option<String>,
    /// Search every project.
    #[arg(long)]
    all: bool,
}

impl ScopeArgs {
    fn flags(&self) -> ScopeFlags {
        ScopeFlags { related: self.related, project_glob: self.project_glob.clone(), all: self.all }
    }
}

#[derive(Subcommand)]
enum LearnedCmd {
    /// Teach a note a question: `learned add <note.md> "<question>"`.
    Add { note: String, question: String },
    /// Drop a learned question by its id (the number `learned` prints).
    Forget { id: i64 },
}

#[derive(Subcommand)]
enum Cmd {
    /// Add or update curated notes in the current project.
    Save {
        files: Vec<PathBuf>,
        /// Save every note under memorycastle/journal/ that changed since its last save.
        #[arg(long)]
        changed: bool,
        /// Save even if the file looks like it holds secrets.
        #[arg(long)]
        force: bool,
        /// Do not embed now; `reindex` will.
        #[arg(long)]
        keyword: bool,
    },
    /// Keyword first, meaning search when it pays.
    #[command(after_long_help = SEARCH_HELP)]
    Search {
        /// The question in plain words; name the symbol or file when you know it.
        query: String,
        #[arg(short, default_value_t = 5)]
        k: usize,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Always run the meaning channel.
        #[arg(long, conflicts_with = "keyword")]
        meaning: bool,
        /// Never load the model.
        #[arg(long)]
        keyword: bool,
        /// Show which channel found each result and why the model did or did not run.
        #[arg(long)]
        explain: bool,
        /// After each hit, print the note's Decision, Rejected and Measured sections: the bullets and paragraphs that matched, the rest as line ranges.
        #[arg(long)]
        sections: bool,
        /// With --sections: every line of each section (up to 30), not only the blocks that matched.
        #[arg(long)]
        whole: bool,
        /// The default: one line per item, verb first: `read note.md:a-b  <section>: <sentence>`, `open path:a-b  name`.
        #[arg(long, hide = true, conflicts_with = "sections")]
        brief: bool,
        /// The 3-line block per hit (title, files, a text snippet) instead of the brief line.
        #[arg(long, conflicts_with = "sections")]
        full: bool,
        /// Print `read:` spans with absolute paths (default: repo-relative, absolute when run outside the repo root).
        #[arg(long)]
        abs: bool,
        /// The same question in other words (the repo's own terms, the likely mechanism); hits are merged per note. Repeat for a second wording.
        #[arg(long)]
        also: Vec<String>,
        /// Print nothing unless the top hit's confidence reaches this (the edit gate's bar).
        #[arg(long, hide = true)]
        min_confidence: Option<f32>,
    },
    /// Questions the store learned from searches followed by an open of another note; `add` teaches one, `forget` drops one.
    Learned {
        #[command(subcommand)]
        cmd: Option<LearnedCmd>,
    },
    /// Record explicit project-local retrieval feedback (`helpful` | `incorrect`) or show distinct confirmed intent stats.
    Feedback {
        /// Note id to label.
        #[arg(long)]
        note_id: Option<i64>,
        /// Query string associated with the outcome.
        #[arg(long)]
        question: Option<String>,
        /// Explicit label: helpful or incorrect.
        #[arg(long)]
        outcome: Option<String>,
        /// Optional agent session id (defaults to active session or "cli").
        #[arg(long)]
        session: Option<String>,
        /// Optional recorded search id for strict provenance.
        #[arg(long)]
        search_id: Option<i64>,
        /// Show distinct confirmed intents count for this project.
        #[arg(long)]
        stats: bool,
    },
    /// The calibrated show-or-hide policy learned from what agents read after a search; --reset returns to the shipped prior.
    Policy {
        #[arg(long)]
        reset: bool,
    },
    /// Remove a note and everything derived from it.
    Forget {
        /// Note path or id. Omit with --project-all to clear a whole project.
        target: Option<String>,
        /// Hard-delete instead of keeping the note text for undo.
        #[arg(long)]
        purge: bool,
        /// Remove the whole current project's memory.
        #[arg(long)]
        project_all: bool,
        /// Check that nothing derived remains anywhere in the store.
        #[arg(long)]
        verify: bool,
    },
    /// Register, list, group or relink projects.
    Project {
        #[command(subcommand)]
        cmd: ProjectCmd,
    },
    /// Rebuild chunks and vectors from the notes.
    Reindex {
        /// Embed into a new space and swap it in when done.
        #[arg(long = "space", value_parser = ["new"])]
        space: Option<String>,
        /// Chunks and FTS only.
        #[arg(long)]
        keyword: bool,
        /// Force a code-only rebuild using the configured parser (`MEMORYCASTLE_CODE_PARSER`).
        #[arg(long)]
        code: bool,
    },
    /// Counts, active space, file size and notes changed on disk since saved.
    Status {
        /// One short line for a status bar: `<repo> | N notes | ~S (P%) this session, ~A (Q%) all sessions tokens saved`.
        /// The Claude Code status line prints this; for Codex, Gemini CLI or Cursor put it in tmux:
        /// `set -g status-right '#(cd #{pane_current_path} && memcastle status --line)'`.
        #[arg(long)]
        line: bool,
        /// The agent session to report as "this session" (the status line passes Claude's `session_id`);
        /// default: the session last declared in this repo.
        #[arg(long)]
        session: Option<String>,
    },
    /// Read-only comparison of disk journal files against indexed notes before rebuilding (explains omissions and previews legacy multi-decision repairs).
    Audit {
        /// Preview a reviewed non-destructive repair diff for a legacy multi-decision note.
        #[arg(long)]
        show_repair: Option<String>,
    },
    /// Check journal notes for shape problems (missing sections, no files, thin decision) without saving.
    Lint {
        /// Notes to check; default every note under memorycastle/journal/.
        files: Vec<String>,
    },
    /// Score every note of this project: spread (several topics), overlap (duplicate), served but never opened.
    Quality {
        /// Only notes with a verdict.
        #[arg(long)]
        flagged: bool,
    },
    /// Print the usage guide for agents (docs/GUIDE.md): when to search, how to read the answer, how to write a note.
    Guide,
    /// One line when this session edited code after its last saved note (called by the hooks at compaction, after `git commit`, and at stop); silent otherwise.
    Owed {
        /// Exit 2 the first time per session for this event (compact, stop) so the hook can block once; exit 0 after.
        #[arg(long)]
        once: Option<String>,
        /// Mid-session: print only when enough was edited (files or minutes) and not within the cooldown (for the prompt hook).
        #[arg(long)]
        remind: bool,
    },
    /// Recall for a prompt (called by the prompt hook): one line per note the
    /// store is confident about, each once per session; nothing otherwise.
    #[command(hide = true)]
    Recall {
        /// The prompt text; read from stdin when absent.
        text: Option<String>,
        /// Print, on stderr, the query searched and every note held back and why.
        #[arg(long)]
        explain: bool,
    },
    /// Hook entry point for Codex, Gemini CLI and Cursor (written by `install`): reads the agent's JSON, answers in its shape.
    #[command(hide = true)]
    Hook {
        /// codex, gemini (also antigravity) or cursor.
        agent: String,
        /// session-start, prompt, before-edit, before-grep, after-edit, after-bash, pre-compact or stop.
        event: String,
    },
    /// Draft a note from this session's edits when none was saved (called by the stop hook).
    #[command(hide = true)]
    Draft,
    /// Declare the agent session for this repo (called by the session-start hook; no output).
    #[command(hide = true)]
    Session {
        id: String,
        /// The agent running this session (claude, codex, gemini): fills `Author:` on notes it saves.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Before a whole-file read: print the spans a lookup served for this
    /// file that nothing has read yet, once, and exit 2 so the hook can
    /// redirect the agent to them (no output otherwise; keyword path).
    #[command(hide = true)]
    Guard {
        path: String,
        /// The range a ranged read covers (`a-b`): it passes when it holds
        /// a served span, since that is the read the span asked for.
        #[arg(long)]
        lines: Option<String>,
    },
    /// Before an edit (called by the edit and shell hooks): the first edit
    /// of a file this session exits 2 with what `links` knows about it, so
    /// the hook can stop the edit once; the first edit in a directory, or a
    /// new file, searches the area too. Prints context on stdout otherwise.
    #[command(hide = true)]
    Gate {
        /// The file about to be written (absolute or relative to the cwd).
        path: Option<String>,
        /// The line being edited, when the tool says.
        #[arg(long)]
        at: Option<u32>,
        /// Forget the files looked up this session (after compaction).
        #[arg(long)]
        reset: bool,
        /// Read the Claude Code PreToolUse JSON on stdin (file, line, new
        /// text) and answer in its shape: the plugin's edit hook is this flag
        /// alone, so what the gate does changes with the binary.
        #[arg(long)]
        hook: bool,
        /// The edit's new text on stdin (for `hook <agent>`): checked by the
        /// rejected-approach tripwire.
        #[arg(long)]
        new_stdin: bool,
        /// Replay the rejected-approach tripwire over every commit since the
        /// first note: one line per trip (`commit path name note:line`).
        #[arg(long)]
        replay: bool,
        /// Read a Claude Code PreToolUse Grep or Bash event on stdin: a
        /// search for one name the code index defines is answered once per
        /// session with `links <name>` (exit 2); anything else passes.
        #[arg(long)]
        grep_hook: bool,
    },
    /// Record a file edit reported by an agent hook (no output; keyword path).
    #[command(hide = true)]
    Edited {
        path: String,
        /// When the edit happened (Unix seconds), when not now: the file's mtime, from `changed`.
        #[arg(long)]
        mtime: Option<i64>,
    },
    /// After a shell command: the files the checkout changed since the last
    /// call this session, each looked up once (`links --once`) and recorded
    /// as an edit. The hook for edits made through the shell rather than the
    /// agent's edit tool.
    #[command(hide = true)]
    Changed {
        /// The shell command that ran: a formatter or build (`BULK_COMMANDS`)
        /// gets its edits recorded and no lookup printed.
        #[arg(long)]
        command: Option<String>,
    },
    /// Ingest what arrived on disk: save every journal note edited since
    /// its last save and refresh the code index, incrementally. One line
    /// when something changed, nothing otherwise. The session-start hook
    /// and the after-bash hook (after a pull, merge or checkout) call it,
    /// so a note written by hand or pulled from a teammate is searchable
    /// before the first prompt, with no step to remember.
    #[command(hide = true)]
    Sync,
    /// Embed every pending chunk, all projects (or pending code definitions with `--code`).
    Embed {
        /// Embed pending indexed code definitions into `code_vectors` for the current project.
        #[arg(long)]
        code: bool,
        /// Maximum number of code definitions to embed in this run (only with `--code`).
        #[arg(long)]
        limit: Option<usize>,
        /// Path to a pure-Rust `MCVEC1` static embedding table (defaults to `$MEMORYCASTLE_STATIC_MODEL` or `<data_dir>/models/static/static_vec.bin`).
        #[arg(long = "static")]
        static_model: Option<PathBuf>,
    },
    /// Record a file read reported by an agent hook (no output; keyword path).
    #[command(hide = true)]
    Read {
        /// Path the agent read, relative to the repo root or absolute.
        path: String,
        /// Bytes the tool returned.
        #[arg(long)]
        bytes: usize,
        /// Line range read, `a-b`, when the tool read a range.
        #[arg(long)]
        lines: Option<String>,
    },
    /// Import file reads from an agent's session log (Codex, Antigravity): `sed -n 'a,bp' f`, `cat f`,
    /// `head -n N f`; a read is guided when the log shows a memorycastle span for that file before it.
    #[command(hide = true)]
    ImportLog {
        /// A transcript file; or none with --all.
        file: Option<String>,
        /// The file is a Claude Code transcript (`~/.claude/projects/<dir>/<id>.jsonl`): Read and Bash
        /// tool calls with their result sizes and timestamps; imported once per transcript.
        #[arg(long)]
        claude: bool,
        /// The file is a Codex rollout (`~/.codex/sessions/.../rollout-*.jsonl`).
        #[arg(long)]
        codex: bool,
        /// Every Claude Code and Codex transcript on this machine recorded in this repo.
        #[arg(long)]
        all: bool,
    },
    /// Keep the model warm for a session; exits after idle.
    Serve {
        /// Idle time before exit, e.g. 5m, 90s.
        #[arg(long, default_value = "5m")]
        idle: String,
        /// Start in the background and return; nothing if a server already answers.
        #[arg(long)]
        detach: bool,
    },
    /// Serve search, save, status and project over MCP on stdio.
    Mcp,
    /// Run the gold set and record recall@k, latency and peak RSS.
    Eval {
        /// Gold set JSON; default <data dir>/gold.json.
        #[arg(long)]
        gold: Option<PathBuf>,
        /// Run the plain-grep baseline instead of the store.
        #[arg(long)]
        baseline: Option<String>,
        #[arg(long, conflicts_with = "keyword")]
        meaning: bool,
        #[arg(long)]
        keyword: bool,
        /// Fail on the design gates (recall@10 drop, keyword p50, keyword RSS).
        #[arg(long)]
        gate: bool,
        /// Fail when recall@3 is under this (the retrieval gate CI runs).
        #[arg(long)]
        gate_recall: Option<f64>,
        /// Fail when more than this many absent questions are answered.
        #[arg(long)]
        gate_absent: Option<usize>,
        /// Run the gold set through another build too (a binary path or a git
        /// ref, built in a temporary worktree), both on a snapshot of the
        /// store, and print the questions whose rank moved.
        #[arg(long)]
        compare: Option<String>,
        /// Code-discovery eval suite JSON (Hit@1, Recall@8, MRR, abstention).
        #[arg(long)]
        code: Option<PathBuf>,
        /// Include per-query rank, selected target, matched alternative, and reason in `--code` eval.
        #[arg(long)]
        details: bool,
    },
    /// Write the stored notes of the current project back into the repo (missing or changed files only).
    Export {
        /// Directory to write into; default the repo root (notes keep their relative paths).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Where a symbol is defined, who calls it and what it calls, plus every note about it; for a file, its notes, or what it defines and who uses it when no note names it. Works with no notes: the code index answers.
    #[command(after_long_help = LINKS_HELP)]
    Links {
        /// A file path (`src/store.rs`, or just `store.rs`), a symbol (`embed_missing`), or a note path.
        target: String,
        /// With a file: the function holding this line (narrowed to the block holding it when the function is longer than 150 lines) and the notes about that function, not every note about the file.
        #[arg(long)]
        at: Option<u32>,
        /// Also print the constants the definition uses and the exact lines that call it, as `read: path:a-b` spans.
        #[arg(long)]
        context: bool,
        /// Print nothing when this target was already looked up in this session (for hooks).
        #[arg(long)]
        once: bool,
        /// Every caller and callee, callers under 0.3 listed too, and with --context every call site.
        #[arg(long)]
        all: bool,
        /// The task at hand: a judge (TypeSafe AI's Jev, key in TYPESAFE_API_KEY) scores each note for it and only the notes that matter print, best first. Sends the task and the notes' text to api.typesafe.ai; without a key or on any error the usual list prints.
        #[arg(long = "for", value_name = "TASK")]
        for_task: Option<String>,
        /// The task at hand, judged locally: the notes are ordered by a search of it and those under the search's floor are left out (the edit gate passes the session's last prompt when the judge is off).
        #[arg(long, hide = true, value_name = "TASK")]
        task: Option<String>,
        /// Compact actionable card output: decision/invariant, current source span, tests and source id; omits empty fields.
        #[arg(long)]
        compact: bool,
        /// Traverse call edges up to this depth (default 1) to surface indirect constraints.
        #[arg(long, default_value_t = 1)]
        depth: usize,
    },
    /// Expand a note by its `SOURCE` id, frontmatter slug, or path.
    Show {
        /// A source id (`2026-12-18-early-delivery-acks`), frontmatter `id`, or note path.
        source: String,
    },
    /// Direction-aware execution path between two symbols over static call edges (with async/queue boundaries).
    Trace {
        /// Starting symbol name.
        from: String,
        /// Target symbol name.
        to: String,
        /// Maximum call-graph hops to search.
        #[arg(long, default_value_t = 6)]
        max_depth: usize,
        /// Traversal mode: `execution` (default, calls/handoffs only), `structure` (also imports and containment, explicitly tagged), or `data-flow` (directed path + static ownership/cost/encode events).
        #[arg(long, default_value = "execution", value_parser = ["execution", "structure", "data-flow"])]
        mode: String,
    },
    /// Natural-language architecture discovery across files and communities without requiring a known symbol or journals.
    Explore {
        /// Topic, subsystem, or symbol name to explore.
        query: String,
        /// Maximum matching definitions to return.
        #[arg(long, default_value_t = 8)]
        max: usize,
        /// Rank connected nearby symbols with local residual-push Personalized PageRank (`graph_math::ppr_push`).
        #[arg(long)]
        ppr: bool,
        /// Print diagnostic explanation (scope constraints, concepts, supporting edges, rejected alternatives, stop reason).
        #[arg(long)]
        explain: bool,
    },
    /// One-request task briefing: controlling decision/invariant, code to inspect, test to verify, relevant measurement, and next step.
    Brief {
        /// Task description in plain words.
        task: String,
        /// Print diagnostic explanation for candidate selection, abstention, and supporting edges.
        #[arg(long)]
        explain: bool,
    },
    /// Affected invariants, rejected approaches, definitions, and smallest test set for local git changes.
    Impact {
        /// Compare against working tree + staged git diff (default true).
        #[arg(long, default_value_t = true)]
        diff: bool,
        /// Optional git revision to diff against (e.g. HEAD~1 or main).
        #[arg(long)]
        base: Option<String>,
        /// Compact ~200-token output showing invariants, rejected approaches, tests, and counts.
        #[arg(long)]
        compact: bool,
    },
    /// Derive current decisions, rejected approaches, measurements, and open items for a subsystem.
    State {
        /// Subsystem scope prefix (e.g. `messaging.delivery` or `links`).
        subsystem: String,
    },
    /// Static ownership and cost flow scan for a value (borrows, clones, allocations, moves/sends, releases).
    Flow {
        /// Variable, field, or type name to trace.
        value: String,
        /// Filter to files whose path contains this substring.
        #[arg(long = "file")]
        in_file: Option<String>,
        /// Maximum matching events to print.
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Deterministic module-bounded architecture clusters ranked by call density, with stable IDs.
    Clusters {
        /// Also compute Constant Potts Model (CPM) structural communities over resolved call edges (`graph_math::detect_communities_cpm`).
        #[arg(long)]
        cpm: bool,
        /// Resolution parameter gamma for `--cpm`.
        #[arg(long, default_value_t = 0.5)]
        gamma: f64,
    },
    /// The unresolved items of every live note's Open section, newest first; with a file or symbol, only the notes about it.
    Open {
        /// A file or symbol; omitted, every note in the project.
        target: Option<String>,
        /// Every item, not only the newest 30.
        #[arg(long)]
        all: bool,
        /// The open items of the last note with any that this session saved (the compaction hook prints it).
        #[arg(long, hide = true)]
        resume: bool,
    },
    /// The supersede chain through a note, oldest first.
    History {
        /// Note path, e.g. memorycastle/journal/2026-10-18-topic.md
        note: String,
    },
    /// Write the project's interlinkage graph: nodes.tsv, edges.tsv, graph.html.
    Graph {
        /// Output directory; default <repo>/memorycastle/graph.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Also index the checkout (files, definitions, imports, mentions) and include it; incremental.
        #[arg(long)]
        code: bool,
        /// Put every definition and mention edge in graph.html (the TSVs always have them).
        #[arg(long)]
        full: bool,
        /// Omit high-volume textual `mentions` edges from graph export (reversible experiment switch).
        #[arg(long)]
        no_mentions: bool,
        /// Include typed `calls` edges from `code_calls` in graph export.
        #[arg(long)]
        calls: bool,
    },
    /// Wire every coding agent on this machine to memorycastle: MCP entries, the Claude Code plugin
    /// and status line, the memory section in CLAUDE.md / AGENTS.md / GEMINI.md, the code index,
    /// past transcripts into the ledger, and the embedding server. Idempotent.
    Install {
        /// Agents, comma separated: claude, codex, gemini, antigravity (agy), cursor, copilot, opencode. Default: every agent detected.
        agents: Option<String>,
        /// Every agent detected on this machine (the default when no list is given).
        #[arg(long)]
        all: bool,
        /// Only this repo's files; skip machine-level config.
        #[arg(long)]
        repo_only: bool,
        /// Print what would change.
        #[arg(long)]
        dry_run: bool,
    },
    /// Reverse `install`: memory sections, MCP entries, the Claude plugin and status line. `--purge` also deletes the store and models.
    Uninstall {
        /// Agents, comma separated. Default: every agent detected.
        agents: Option<String>,
        /// Only this repo's instruction files.
        #[arg(long)]
        repo_only: bool,
        /// Also delete the data dir (store, models, runtime). Notes in repos stay.
        #[arg(long)]
        purge: bool,
        /// Print what would change.
        #[arg(long)]
        dry_run: bool,
    },
    /// Import compiler-resolved call edges (JSON array or JSONL, e.g. converted from SCIP/LSP) into `code_calls` with explicit provenance.
    ImportEdges {
        /// Path to a JSON array or JSONL file of `{src, caller, callee, line, qual, source}`.
        file: PathBuf,
        /// Default provenance label (`scip`, `lsp`, `lsif`, or `compiler`).
        #[arg(long, default_value = "scip")]
        source: String,
    },
    /// Print the snippet for CLAUDE.md, AGENTS.md or GEMINI.md.
    Init {
        /// Write it into this file instead (the section upserted, a one-line lead under the file's first heading); `>>` only appends.
        #[arg(long, value_name = "FILE")]
        into: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ProjectCmd {
    /// Register the current checkout.
    Add,
    List,
    /// Put a project in a group; `--related` searches the group.
    Group { name: String, group: Option<String> },
    /// Re-attach memory after a remote URL or path change.
    Relink,
    /// The edit gate for this project, for every agent: `context` (the default) adds what is
    /// known to the first edit of a file, `block` stops that edit once with it, `off` says nothing.
    /// `MEMORYCASTLE_GATE` overrides it. With no mode, prints the current one.
    Gate {
        #[arg(value_parser = ["block", "context", "off"])]
        mode: Option<String>,
    },
    /// The judge in the edit gate for this project: `on` sends the session's last prompt, the edit
    /// and the file's notes to TypeSafe AI's Jev (key in TYPESAFE_API_KEY) and shows only the notes
    /// that matter for it, plus any whose Rejected section the edit may bring back; `off` (the
    /// default) keeps everything local. Measured on 36 edits: notes that matter 34% to 63% of those
    /// shown, rejected approaches caught 2 to 6 of 7, about 0.5 s per first edit of a file. The
    /// sound choice where the notes may leave the machine (an open-source repo); off for private
    /// code. `MEMORYCASTLE_JUDGE` overrides it. With no mode, prints it.
    Judge {
        #[arg(value_parser = ["on", "off"])]
        mode: Option<String>,
    },
}

/// The first `CONTEXT_ITEMS` entries, then "+N more".
fn short_list(v: &[String]) -> String {
    let k = memorycastle::limits::CONTEXT_ITEMS;
    let mut s = v.iter().take(k).cloned().collect::<Vec<_>>().join(", ");
    if v.len() > k {
        s.push_str(&format!(" +{} more", v.len() - k));
    }
    s
}

fn main() {
    // A closed pipe (`| head`) ends the program quietly instead of panicking in println.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("memorycastle: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Cmd::Init { into } = &cli.cmd {
        match into {
            None => print!("{AGENT_SNIPPET}"),
            Some(path) => {
                let step = memorycastle::install::install_snippet(path, &path.display().to_string(), &memorycastle::install::Options::default())?;
                println!("{}", step.what);
            }
        }
        return Ok(());
    }
    if let Cmd::Mcp = cli.cmd {
        return mcp::run(cli.quiet);
    }
    let cwd = std::env::current_dir()?;
    let mut ctx = Context::open(&cwd, cli.project.as_deref(), cli.quiet)?;
    match cli.cmd {
        Cmd::Save { files, changed, force, keyword } => {
            let mut files = files;
            if changed {
                let root = ctx.repo.as_ref().map(|r| r.root.clone()).ok_or("--changed needs a git checkout")?;
                for dir in ["memorycastle/journal", "journal"] {
                    let d = root.join(dir);
                    let Ok(rd) = std::fs::read_dir(&d) else { continue };
                    let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md")).collect();
                    v.sort();
                    files.extend(v);
                }
            }
            if files.is_empty() {
                return Err("nothing to save".into());
            }
            let rep = ctx.save_files_validated(&files, force, keyword, "user")?;
            let blocked_files: std::collections::HashSet<&str> = rep.blocked.iter().map(|i| i.path.as_str()).collect();
            let blocked_file_count = blocked_files.len();
            let diagnostic_count = rep.blocked.len();
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "added": rep.added,
                        "updated": rep.updated,
                        "unchanged": rep.unchanged,
                        "embedded_chunks": rep.embedded,
                        "blocked": blocked_file_count,
                        "blocked_files": blocked_file_count,
                        "diagnostic_count": diagnostic_count,
                        "errors": rep.blocked,
                    })
                );
            } else {
                println!(
                    "added {}, updated {}, unchanged {}, blocked {} files ({} diagnostics), embedded {} chunks",
                    rep.added, rep.updated, rep.unchanged, blocked_file_count, diagnostic_count, rep.embedded
                );
            }
            if blocked_file_count > 0 {
                std::process::exit(1);
            }
        }
        Cmd::Search { query, k, scope, meaning, keyword, explain, sections, whole, brief, full, abs, also, min_confidence } => {
            let mode = if meaning { Mode::Meaning } else if keyword { Mode::Keyword } else { Mode::Auto };
            // Brief is the default; sections, the full block and explain (which needs the trace field) opt out.
            let brief = brief || !(sections || whole || full || explain);
            let (hits, ex) = ctx.search_also(&query, &also, &scope.flags(), &SearchOptions { k, mode, working: Vec::new() })?;
            let span_query = std::iter::once(query.as_str()).chain(also.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
            let read_spans = match (ctx.project.clone(), ctx.repo.as_ref().map(|r| r.root.clone())) {
                (Some(p), Some(r)) => {
                    let cr = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()).unwrap_or_else(|| r.clone());
                    memorycastle::code::refresh(&mut ctx.conn, p.id, &cr)?;
                    memorycastle::spans::ranked(&ctx.conn, p.id, Some(&r), &span_query, &hits, &ex.learned_spans)?
                }
                _ => Vec::new(),
            };
            if cli.json {
                println!("{}", serde_json::json!({"hits": hits, "read": read_spans, "explain": if explain { Some(&ex) } else { None }}));
                if let (Some(p), false) = (&ctx.project, explain) {
                    let mut notes: Vec<i64> = hits.iter().map(|h| h.note_id).collect();
                    notes.dedup();
                    memorycastle::learned::record_search(&ctx.conn, p.id, &query, &also, &notes, &ex)?;
                }
                return Ok(());
            }
            if explain {
                println!(
                    "fts: {}  bm25 hits: {} ({:.1} ms)  model: {} ({}){}  embed {:.0} ms  vec hits: {} (scan {:.1} ms)  learned {} (vec {:.1} ms, words {:.1} ms)  dropped {} under {:.2}  distinctive: {}",
                    ex.fts_query.as_deref().unwrap_or("-"),
                    ex.bm25_hits,
                    ex.bm25_ms,
                    if ex.model_used { "yes" } else { "no" },
                    ex.model_reason,
                    if ex.query_cached { ", query cached" } else { "" },
                    ex.embed_ms,
                    ex.vec_hits,
                    ex.scan_ms,
                    ex.learned,
                    ex.learned_vec_ms,
                    ex.learned_word_ms,
                    ex.dropped,
                    ex.floor,
                    if ex.distinctive.is_empty() { "none".to_string() } else { ex.distinctive.join(" ") }
                );
            }
            // The edit gate shows a new file's search only when it is sure.
            if min_confidence.is_some_and(|m| hits.first().is_none_or(|h| h.trace.confidence < m)) {
                return Ok(());
            }
            if hits.is_empty() {
                println!("{}", memorycastle::render::empty_line(&ex));
                if let Some(p) = &ctx.project {
                    print!("{}", memorycastle::render::code_fallback(&ctx.conn, p.id, &query)?);
                }
            }
            let repo_root = ctx.repo.as_ref().map(|r| r.root.clone());
            let r = memorycastle::render::search(&ctx.conn, &hits, &read_spans, &memorycastle::render::Options { query: &query, sections: sections || whole, whole, brief, explain, abs, repo_root: repo_root.as_deref(), project_id: ctx.project.as_ref().map(|p| p.id) })?;
            print!("{}", r.text);
            // The ledger counts agent lookups only: `--explain` is a person
            // diagnosing ranking, and `eval` never records.
            if let (Some(p), false) = (&ctx.project, explain) {
                memorycastle::render::record(&ctx.conn, p.id, &r)?;
                memorycastle::learned::record_search(&ctx.conn, p.id, &query, &also, &r.notes, &ex)?;
            }
        }
        Cmd::Feedback { note_id, question, outcome, session, search_id, stats } => {
            let pid = ctx.require_project()?.id;
            if stats || (note_id.is_none() && question.is_none() && outcome.is_none()) {
                let intents = memorycastle::adaptive::distinct_confirmed_intents(&ctx.conn, pid)?;
                let active = memorycastle::adaptive::active_feedback(&ctx.conn, pid)?.len();
                if cli.json {
                    println!("{}", serde_json::json!({ "project_id": pid, "active_events": active, "distinct_intents": intents }));
                } else {
                    println!("feedback: {active} active events, {intents} distinct confirmed intents");
                }
                return Ok(());
            }
            let nid = note_id.ok_or_else(|| "--note-id is required".to_string())?;
            let q = question.ok_or_else(|| "--question is required".to_string())?;
            let out_s = outcome.ok_or_else(|| "--outcome (helpful|incorrect) is required".to_string())?;
            let out = memorycastle::adaptive::Outcome::parse(&out_s)?;
            let sess = session
                .or_else(|| memorycastle::store::current_session(&ctx.conn, pid).ok().flatten())
                .unwrap_or_else(|| "cli".to_string());
            let saved = memorycastle::adaptive::record_feedback(
                &ctx.conn,
                pid,
                &sess,
                &q,
                nid,
                out,
                search_id,
                memorycastle::sys::now(),
                false,
            )?;
            if saved {
                println!("recorded {out_s} feedback for note {nid}");
            } else {
                println!("feedback skipped (logging disabled)");
            }
        }
        Cmd::Policy { reset } => {
            let pid = ctx.require_project()?.id;
            if reset {
                memorycastle::policy::reset(&ctx.conn, pid)?;
                println!("policy reset to the shipped prior");
            }
            memorycastle::learned::derive(&ctx.conn, pid)?;
            let post = memorycastle::policy::load(&ctx.conn, pid)?;
            let prior = memorycastle::policy::Posterior::prior();
            println!(
                "policy: {} (bar p {:.2}), {}; learned from {} shown notes in this project",
                if memorycastle::policy::enabled() { "on" } else { "off (MEMORYCASTLE_RL=0)" },
                memorycastle::policy::tau(),
                if memorycastle::policy::learning() { "learning from reads and exploring" } else { "fixed weights (MEMORYCASTLE_RL_LEARN=1 learns)" },
                post.n
            );
            let names = ["confidence", "cosine", "model ran", "coverage", "reading", "graph", "bm25 rank", "vector rank", "decision chunk", "decision part", "parts", "superseded", "files named", "rank", "confidence vs best", "reading vs best", "log rank", "bias"];
            println!("   {:18} {:>8} {:>8} {:>8}", "weight", "prior", "now", "sd");
            for (i, n) in names.iter().enumerate() {
                println!("   {:18} {:>8.3} {:>8.3} {:>8.3}", n, prior.m[i], post.m[i], 1.0 / post.q[i].sqrt());
            }
        }
        Cmd::Learned { cmd } => {
            let pid = ctx.require_project()?.id;
            match cmd {
                None => {
                    memorycastle::learned::derive(&ctx.conn, pid)?;
                    let rows = memorycastle::learned::list(&ctx.conn, pid)?;
                    if rows.is_empty() {
                        println!("no learned questions yet: a search followed by an open of a note it did not rank first teaches one");
                    }
                    let mut last = String::new();
                    for l in rows {
                        if l.path != last {
                            println!("{}", l.path);
                            last = l.path.clone();
                        }
                        println!("   {}  {:10}  {}  {}", l.id, l.kind, memorycastle::render::fmt_date(l.at), l.query);
                    }
                }
                Some(LearnedCmd::Add { note, question }) => {
                    let id: i64 = ctx
                        .conn
                        .query_row("SELECT id FROM notes WHERE project_id = ?1 AND (path = ?2 OR path LIKE '%/' || ?2) AND deleted_at IS NULL", rusqlite::params![pid, note], |r| r.get(0))
                        .map_err(|_| format!("no note '{note}' in this project"))?;
                    let (_, ex) = ctx.search(&question, &ScopeFlags::default(), &SearchOptions { k: 1, mode: Mode::Meaning, working: Vec::new() })?;
                    let Some(space) = ex.space_id else { return Err("learning a question needs the model".into()) };
                    memorycastle::learned::add_vector(&ctx.conn, pid, id, &question, &ex.qvec, space)?;
                    println!("learned: {question}");
                }
                Some(LearnedCmd::Forget { id }) => {
                    if !memorycastle::learned::forget(&ctx.conn, pid, id)? {
                        return Err(format!("no learned question {id} in this project").into());
                    }
                    println!("forgot learned question {id}");
                }
            }
        }
        Cmd::Forget { target, purge, project_all, verify } => {
            let pid = ctx.require_project()?.id;
            if project_all {
                let name = ctx.require_project()?.name.clone();
                store::forget_project(&mut ctx.conn, pid)?;
                println!("forgot project {name}");
            } else if let Some(t) = target {
                if store::forget(&mut ctx.conn, pid, &t, purge)? {
                    println!("forgot {t}{}", if purge { " (purged)" } else { "" });
                } else {
                    return Err(format!("no note '{t}' in this project").into());
                }
            } else if !verify {
                return Err("give a note path or id, or --project-all".into());
            }
            if verify {
                let left = store::verify_clean(&ctx.conn)?;
                if left == 0 {
                    println!("verified: nothing derived remains");
                } else {
                    return Err(format!("{left} derived rows remain; run reindex").into());
                }
            }
        }
        Cmd::Project { cmd } => match cmd {
            ProjectCmd::Add => {
                let p = ctx.require_project()?;
                println!("{} ({:x}) paths: {}", p.name, p.id, p.paths.join(", "));
            }
            ProjectCmd::List => {
                let list = project::list(&ctx.conn)?;
                if cli.json {
                    println!("{}", serde_json::to_string(&list.iter().map(|p| serde_json::json!({"name": p.name, "id": p.id, "group": p.group, "paths": p.paths})).collect::<Vec<_>>())?);
                } else {
                    for p in list {
                        println!("{:<24} {:<12} {}", p.name, p.group.as_deref().unwrap_or("-"), p.paths.join(", "));
                    }
                }
            }
            ProjectCmd::Group { name, group } => {
                if !project::set_group(&ctx.conn, &name, group.as_deref())? {
                    return Err(format!("unknown project '{name}'").into());
                }
                println!("{name}: group {}", group.as_deref().unwrap_or("cleared"));
            }
            ProjectCmd::Gate { mode } => {
                let id = ctx.require_project()?.id;
                if let Some(m) = &mode {
                    db::meta_set(&ctx.conn, &memorycastle::gate::mode_key(id), m)?;
                }
                println!("edit gate: {}", memorycastle::gate::mode(&ctx.conn, id)?);
            }
            ProjectCmd::Judge { mode } => {
                let id = ctx.require_project()?.id;
                if let Some(m) = &mode {
                    db::meta_set(&ctx.conn, &memorycastle::judge::mode_key(id), m)?;
                }
                let on = memorycastle::judge::mode(&ctx.conn, id)?;
                let key = if memorycastle::judge::key().is_some() { "" } else { " (TYPESAFE_API_KEY is not set: the gate stays local)" };
                println!("edit gate judge: {on}{key}");
            }
            ProjectCmd::Relink => {
                let repo = ctx.repo.clone().ok_or("not inside a git repository")?;
                match project::relink(&mut ctx.conn, &repo)? {
                    Some((old, new)) => println!("relinked {old:x} -> {new:x}"),
                    None => println!("nothing to relink"),
                }
            }
        },
        Cmd::Reindex { space, keyword, code } => {
            if code {
                if space.is_some() || keyword {
                    return Err(memorycastle::err!("--code cannot be combined with --space or --keyword"));
                }
                let pid = ctx.project.as_ref().map(|p| p.id).ok_or("no project resolved; run inside a repo or pass --project NAME")?;
                let root = if let Some(r) = &ctx.repo {
                    r.root.clone()
                } else {
                    std::env::current_dir()?
                };
                let st = memorycastle::code::index_forced(&mut ctx.conn, pid, &root)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else {
                    println!(
                        "code rebuilt: seen={} indexed={} unchanged={} removed={} defs={} imports={} calls={} mentions={} fallbacks={} recovered={} ({:.1} ms)",
                        st.files_seen,
                        st.files_indexed,
                        st.files_unchanged,
                        st.files_removed,
                        st.defs,
                        st.imports,
                        st.calls,
                        st.mentions,
                        st.fallbacks,
                        st.recovered,
                        st.ms
                    );
                }
            } else {
                let (chunks, embedded) = ctx.reindex(space.is_some(), keyword)?;
                println!("rebuilt {chunks} chunks, embedded {embedded}");
            }
        }
        Cmd::Audit { show_repair } => {
            let root = ctx.repo.as_ref().map(|r| r.root.clone()).unwrap_or_else(|| std::path::PathBuf::from("."));
            if let Some(target) = show_repair {
                let p = if std::path::Path::new(&target).is_absolute() {
                    std::path::PathBuf::from(&target)
                } else {
                    root.join(&target)
                };
                let content = std::fs::read_to_string(&p)?;
                match memorycastle::validate::suggest_multi_decision_repair(&content) {
                    Some(repaired) => {
                        println!("--- {target}");
                        println!("+++ {target} (reviewed repair preview; no file modified)");
                        for (i, (a, b)) in content.lines().zip(repaired.lines()).enumerate() {
                            if a != b {
                                println!("@@ line {} @@", i + 1);
                                println!("-{a}");
                                println!("+{b}");
                            }
                        }
                    }
                    None => {
                        println!("{target}: no automatic legacy multi-decision heading repair applies");
                    }
                }
                return Ok(());
            }
            let project = ctx.require_project()?;
            let rep = memorycastle::validate::audit_journal(&ctx.conn, project.id, &root)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "incremental: indexed_live={}, on_disk={}, unchanged={}, would_add_ok={}, would_add_blocked={}, would_update_ok={}, would_update_blocked={}, db_only={}, blocked_files={}, diagnostics={}",
                    rep.indexed_live, rep.on_disk, rep.unchanged, rep.would_add_ok, rep.would_add_blocked,
                    rep.would_update_ok, rep.would_update_blocked, rep.db_only,
                    rep.blocked_files, rep.diagnostic_count
                );
                println!(
                    "rebuild: accept={}, blocked_files={}, diagnostics={}, indexed_at_risk={}",
                    rep.rebuild_would_accept, rep.rebuild_blocked_files, rep.rebuild_diagnostic_count, rep.indexed_at_risk
                );
                let print_group = |title: &str, entries: &[memorycastle::validate::AuditEntry]| {
                    if entries.is_empty() {
                        return;
                    }
                    println!("\n{title} ({}):", entries.len());
                    for e in entries {
                        let state = if e.indexed { "indexed" } else { "unindexed" };
                        println!("  [{state}] {}", e.path);
                        for iss in &e.issues {
                            println!("    - {}", iss.format_cli());
                        }
                        println!("    hint: {}", e.repair_hint);
                    }
                };
                if !rep.guides.is_empty() {
                    println!("\nguides ({}):", rep.guides.len());
                    for g in &rep.guides {
                        println!("  [guide] {g} (handled as living guide, not blocked for missing `## Decision`)");
                    }
                }
                print_group("legacy multi-decision — review required before changing history", &rep.legacy_multi_decision);
                print_group("unfilled drafts", &rep.unfilled_drafts);
                print_group("supersession cycles", &rep.supersession_cycles);
                print_group("invalid decisions", &rep.invalid_decisions);
                print_group("db_only — missing on disk", &rep.db_only_entries);
            }
        }
        Cmd::Lint { files } => {
            let root = ctx.repo.as_ref().map(|r| r.root.clone()).unwrap_or_else(|| std::path::PathBuf::from("."));
            let list: Vec<std::path::PathBuf> = if files.is_empty() {
                let mut v: Vec<_> = std::fs::read_dir(root.join("memorycastle/journal")).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md")).collect()).unwrap_or_default();
                v.sort();
                v
            } else {
                files.iter().map(std::path::PathBuf::from).collect()
            };
            let mut problems = 0;
            for p in &list {
                let content = std::fs::read_to_string(p)?;
                let rel = p.strip_prefix(&root).unwrap_or(p).display();
                for w in store::lint(&content) {
                    println!("{rel}: {w}");
                    problems += 1;
                }
            }
            if cli.json {
                println!("{}", serde_json::json!({"notes": list.len(), "problems": problems}));
            } else {
                println!("{} notes, {} problems", list.len(), problems);
            }
        }
        Cmd::Install { agents, all: _, repo_only, dry_run } => {
            use memorycastle::install::{self, Agent};
            let chosen: Vec<Agent> = match agents.as_deref() {
                Some(list) => {
                    let mut v = Vec::new();
                    for a in list.split(',') {
                        v.push(Agent::parse(a).ok_or_else(|| format!("unknown agent '{a}' (claude, codex, gemini, antigravity, cursor, copilot, opencode)"))?);
                    }
                    v
                }
                None => Agent::ALL.into_iter().filter(|a| a.detected()).collect(),
            };
            if chosen.is_empty() {
                return Err("no coding agent detected; name one: memcastle install claude,codex,gemini,antigravity,cursor,copilot,opencode".into());
            }
            let o = install::Options { dry_run, repo_only };
            let verb = if dry_run { "would" } else { "did" };
            println!("agents: {}", chosen.iter().map(|a| a.name()).collect::<Vec<_>>().join(", "));
            if !repo_only {
                for a in &chosen {
                    for st in install::install_global(*a, &o)? {
                        println!("  [{}] {}", if st.done { verb } else { "ok" }, st.what);
                    }
                }
            }
            let Some(repo) = ctx.repo.as_ref().map(|r| r.root.clone()) else {
                println!("done: every agent now follows the memory rules in every repo (user-level instruction files). Inside a repo, `memcastle install` also adds the section to its CLAUDE.md/AGENTS.md for teammates and indexes its notes.");
                return Ok(());
            };
            let p = ctx.require_project()?.clone();
            println!("repo: {}", repo.display());
            let mut files_done: Vec<&str> = Vec::new();
            for a in &chosen {
                if files_done.contains(&a.instruction_file()) {
                    continue;
                }
                files_done.push(a.instruction_file());
                let st = install::install_repo(&repo, *a, &o)?;
                println!("  [{}] {}", if st.done { verb } else { "ok" }, st.what);
            }
            let journal = repo.join("memorycastle/journal");
            if !journal.is_dir() {
                if !dry_run {
                    std::fs::create_dir_all(&journal)?;
                }
                println!("  [{verb}] memorycastle/journal/ created");
            }
            if !dry_run {
                let cr = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()).unwrap_or_else(|| repo.clone());
                memorycastle::code::refresh(&mut ctx.conn, p.id, &cr)?;
                let (files, defs): (i64, i64) = ctx.conn.query_row(
                    "SELECT (SELECT count(*) FROM code_files WHERE project_id = ?1), (SELECT count(*) FROM code_defs WHERE project_id = ?1)",
                    [p.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                println!("  [did] code index: {files} files, {defs} definitions");
                let mut notes: Vec<PathBuf> = std::fs::read_dir(&journal).map(|d| d.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md")).collect()).unwrap_or_default();
                notes.sort();
                if !notes.is_empty() {
                    let rep = ctx.save_files_validated(&notes, false, false, "user")?;
                    println!(
                        "  [did] notes: {} added, {} updated, {} unchanged, {} blocked, {} chunks embedded",
                        rep.added, rep.updated, rep.unchanged, rep.blocked.len(), rep.embedded
                    );
                }
                let mut imported = (0usize, 0usize, 0usize);
                for (path, kind) in memorycastle::importlog::transcripts_for(&repo) {
                    let (r, l) = match kind {
                        "codex" => memorycastle::importlog::import_codex(&ctx.conn, p.id, &repo, &path)?,
                        _ => memorycastle::importlog::import_claude(&ctx.conn, p.id, &repo, &path)?,
                    };
                    if r + l > 0 {
                        imported = (imported.0 + 1, imported.1 + r, imported.2 + l);
                    }
                }
                if imported.0 > 0 {
                    println!("  [did] ledger: {} past transcripts imported ({} reads, {} lookups)", imported.0, imported.1, imported.2);
                } else {
                    println!("  [ok] ledger: no new transcripts for this repo");
                }
                if cfg!(feature = "ort") && std::env::var_os("MEMORYCASTLE_STATIC_MODEL").is_none() {
                    match memorycastle::serve::spawn_detached() {
                        Ok(true) => println!("  [did] embedding server started (idle 30m)"),
                        Ok(false) => println!("  [ok] embedding server running"),
                        Err(e) => println!("  [--] embedding server not started: {e}"),
                    }
                }
            } else {
                println!("  [would] build the code index, save notes, import past transcripts, start the embedding server");
            }
            println!("done. Restart the agents so they load the new config.");
        }
        Cmd::Quality { flagged } => {
            let pid = ctx.require_project()?.id;
            let notes = memorycastle::quality::notes(&ctx.conn, pid)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&notes)?);
            } else {
                print!("{}", memorycastle::quality::render(&notes, flagged));
                let flagged_n = notes.iter().filter(|n| !n.flags.is_empty()).count();
                if notes.len() < memorycastle::limits::QUALITY_MIN_NOTES {
                    println!("{} notes, {flagged_n} flagged; percentile verdicts start at {} notes", notes.len(), memorycastle::limits::QUALITY_MIN_NOTES);
                } else {
                    println!("{} notes, {flagged_n} flagged", notes.len());
                }
            }
        }
        Cmd::Uninstall { agents, repo_only, purge, dry_run } => {
            use memorycastle::install::{self, Agent};
            let chosen: Vec<Agent> = match agents.as_deref() {
                Some(list) => list.split(',').map(|a| Agent::parse(a).ok_or_else(|| format!("unknown agent '{a}'"))).collect::<std::result::Result<_, _>>()?,
                None => Agent::ALL.into_iter().filter(|a| a.detected()).collect(),
            };
            let o = install::Options { dry_run, repo_only };
            let verb = if dry_run { "would" } else { "did" };
            println!("agents: {}", chosen.iter().map(|a| a.name()).collect::<Vec<_>>().join(", "));
            if !repo_only {
                for a in &chosen {
                    for st in install::uninstall_global(*a, &o)? {
                        println!("  [{}] {}", if st.done { verb } else { "ok" }, st.what);
                    }
                }
            }
            if let Some(repo) = ctx.repo.as_ref().map(|r| r.root.clone()) {
                println!("repo: {}", repo.display());
                let mut files_done: Vec<&str> = Vec::new();
                for a in &chosen {
                    if files_done.contains(&a.instruction_file()) {
                        continue;
                    }
                    files_done.push(a.instruction_file());
                    let st = install::uninstall_repo(&repo, *a, &o)?;
                    println!("  [{}] {}", if st.done { verb } else { "ok" }, st.what);
                }
                println!("  [ok] memorycastle/journal/ kept: the notes are yours; delete the directory if you want them gone");
            }
            if purge {
                let dir = memorycastle::sys::data_dir();
                let socket = memorycastle::serve::socket_path();
                if !dry_run {
                    drop(ctx);
                    let _ = std::fs::remove_file(&socket);
                    if dir.is_dir() {
                        std::fs::remove_dir_all(&dir)?;
                    }
                }
                println!("  [{verb}] {} deleted (store, models, runtime)", dir.display());
            } else {
                println!("  [ok] {} kept; add --purge to delete the store and models", memorycastle::sys::data_dir().display());
            }
            if let Ok(exe) = std::env::current_exe() {
                let dir = exe.parent().map(|p| p.display().to_string()).unwrap_or_default();
                println!("binaries left for you to remove: rm {dir}/memorycastle {dir}/memcastle   (or: cargo uninstall memorycastle)");
            }
            println!("restart the agents so they drop the old config.");
        }
        Cmd::Hook { agent, event } => {
            let Some(a) = memorycastle::hook::Agent::parse(&agent) else { return Err(format!("unknown agent {agent}: codex, gemini or cursor").into()) };
            let code = memorycastle::hook::run_hook(a, &event)?;
            std::process::exit(code);
        }
        Cmd::Guide => {
            print!("{}", include_str!("../docs/GUIDE.md"));
            return Ok(());
        }
        Cmd::Recall { text, explain } => {
            let text = match text {
                Some(t) => t,
                None => {
                    let mut s = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                    s
                }
            };
            // The prompt's prose, not its paste (`search::recall_query`).
            let text = memorycastle::search::recall_query(&text);
            // The edit gate's task: the session's last prompt, kept locally;
            // judged by Jev when the judge is on, by a local search otherwise.
            if let Some(pid) = ctx.project.as_ref().map(|p| p.id) {
                if let Some(sid) = store::current_session(&ctx.conn, pid)? {
                    memorycastle::judge::remember_prompt(&ctx.conn, &sid, &text)?;
                }
            }
            if explain {
                eprintln!("query: {}", text.trim().replace('\n', " / "));
            }
            let words = memorycastle::search::content_words(&text);
            if words.len() < memorycastle::limits::RECALL_MIN_WORDS {
                return Ok(());
            }
            let Some(pid) = ctx.project.as_ref().map(|p| p.id) else { return Ok(()) };
            ctx.explore = false;
            let (hits, _) = ctx.search(&text, &ScopeFlags::default(), &SearchOptions { k: memorycastle::limits::RECALL_MAX_NOTES * 2, mode: Mode::Auto, working: Vec::new() })?;
            let sid = store::current_session(&ctx.conn, pid)?;
            let now = memorycastle::sys::now();
            let mut out = String::new();
            let mut shown: Vec<i64> = Vec::new();
            // Judged without the identifier proof: a rare identifier in a
            // prompt (a pasted log, a file name) proves nothing about what
            // is asked; the model and the words must carry the hit.
            for h in hits.iter().filter(|h| h.trace.judged >= memorycastle::limits::RECALL_MIN_CONFIDENCE && h.superseded_by.is_none()) {
                if shown.contains(&h.note_id) || shown.len() >= memorycastle::limits::RECALL_MAX_NOTES {
                    continue;
                }
                let (bar, why) = memorycastle::quality::recall_bar(&ctx.conn, pid, h.note_id, now)?;
                if h.trace.judged < bar {
                    if explain {
                        eprintln!("held back: {} {:.2} < {bar:.2}: {}", h.path, h.trace.judged, why.unwrap_or_default());
                    }
                    continue;
                }
                if let Some(sid) = &sid {
                    let key = format!("recall:{sid}:{}", h.note_id);
                    if memorycastle::db::meta_get(&ctx.conn, &key)?.is_some() {
                        continue;
                    }
                    memorycastle::db::meta_set(&ctx.conn, &key, "1")?;
                }
                shown.push(h.note_id);
                let changed = if h.code_changed.is_empty() { String::new() } else { format!("  code changed since: {}", h.code_changed.join(", ")) };
                let modified = if h.draft_modified { "  draft modified (older indexed version)" } else { "" };
                out.push_str(&format!("{}:{}  {:.2}  {}{}{}\n", h.path, h.line, h.trace.judged, h.heading, changed, modified));
                // The decision in one sentence: a title gets skimmed, a decision gets read.
                if let Some(d) = store::decision_sentence(&ctx.conn, h.note_id)? {
                    out.push_str(&format!("    decision: {d}\n"));
                }
            }
            if !out.is_empty() {
                print!("{out}");
                store::record_served_notes(&ctx.conn, pid, &shown, "recall")?;
                store::record_usage(&ctx.conn, pid, "recall", out.len(), 0)?;
            }
        }
        Cmd::Owed { once, remind } => {
            let Some(p) = &ctx.project else { return Ok(()) };
            let owed = memorycastle::draft::owed(&ctx.conn, p.id)?;
            // Nothing edited since the last note: does that note's `Files:`
            // name what was edited for it? Held once per session on its own
            // key, so a session already held for the note is held for this too.
            // Only at stop (or asked plainly): compaction is no moment to
            // hold over a Files: line, and it has no draft to point at.
            let files_check = matches!(once.as_deref(), None | Some("stop"));
            if let (None, false, true, Some(repo)) = (&owed, remind, files_check, &ctx.repo) {
                if let Some((note, missing)) = memorycastle::draft::uncovered(&ctx.conn, p.id, &repo.root)? {
                    let line = format!("{note} does not name files edited for it: {}. Add them to its Files: line, then: memcastle save {note}", missing.join(", "));
                    if let Some(event) = once {
                        let key = format!("blocked:{event}-files:{}", p.id);
                        let session = store::current_session(&ctx.conn, p.id)?.unwrap_or_default();
                        if memorycastle::db::meta_get(&ctx.conn, &key)?.as_deref() != Some(session.as_str()) {
                            memorycastle::db::meta_set(&ctx.conn, &key, &session)?;
                            eprintln!("{line}");
                            std::process::exit(2);
                        }
                        return Ok(());
                    }
                    println!("{line}");
                }
                return Ok(());
            }
            if let Some(o) = owed {
                if remind {
                    use memorycastle::limits::{OWED_REMIND_COOLDOWN_SECS, OWED_REMIND_FILES, OWED_REMIND_SECS};
                    let now = memorycastle::sys::now();
                    let enough = o.files.len() >= OWED_REMIND_FILES || now - o.first_edit >= OWED_REMIND_SECS;
                    let key = format!("reminded:{}:{}", p.id, store::current_session(&ctx.conn, p.id)?.unwrap_or_default());
                    let last: i64 = memorycastle::db::meta_get(&ctx.conn, &key)?.and_then(|v| v.parse().ok()).unwrap_or(0);
                    if !enough || now - last < OWED_REMIND_COOLDOWN_SECS {
                        return Ok(());
                    }
                    memorycastle::db::meta_set(&ctx.conn, &key, &now.to_string())?;
                }
                let since = match &o.last_note {
                    Some((path, at)) => format!("since {} ({} min ago)", path, (memorycastle::sys::now() - at).max(0) / 60),
                    None => "and saved no note this session".into(),
                };
                let line = format!("note owed: {} edited {since}: {}", o.files.len(), o.files.join(", "));
                if let Some(event) = once {
                    // Block once per session and event: the agent gets the reason
                    // and a second attempt passes, so nothing can wedge.
                    let key = format!("blocked:{event}:{}", p.id);
                    let session = store::current_session(&ctx.conn, p.id)?.unwrap_or_default();
                    if memorycastle::db::meta_get(&ctx.conn, &key)?.as_deref() != Some(session.as_str()) {
                        memorycastle::db::meta_set(&ctx.conn, &key, &session)?;
                        eprintln!("{line}");
                        std::process::exit(2);
                    }
                }
                println!("{line}");
            }
        }
        Cmd::Draft => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            if let Some(path) = memorycastle::draft::write(&ctx.conn, p.id, &repo.root)? {
                println!("{}", path.strip_prefix(&repo.root).unwrap_or(&path).display());
            }
        }
        Cmd::Session { id, agent } => {
            if let Some(p) = &ctx.project {
                store::set_session(&ctx.conn, p.id, &id, agent.as_deref())?;
            }
        }
        Cmd::ImportLog { file, claude, codex, all } => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            if all {
                let mut n = (0usize, 0usize, 0usize);
                for (path, kind) in memorycastle::importlog::transcripts_for(&repo.root) {
                    let (r, l) = match kind {
                        "codex" => memorycastle::importlog::import_codex(&ctx.conn, p.id, &repo.root, &path)?,
                        _ => memorycastle::importlog::import_claude(&ctx.conn, p.id, &repo.root, &path)?,
                    };
                    if r + l > 0 {
                        n = (n.0 + 1, n.1 + r, n.2 + l);
                    }
                }
                if !cli.quiet {
                    eprintln!("memorycastle: {} transcripts imported ({} reads, {} lookups)", n.0, n.1, n.2);
                }
                return Ok(());
            }
            let file = file.ok_or("give a transcript file, or --all")?;
            if codex {
                let (r, l) = memorycastle::importlog::import_codex(&ctx.conn, p.id, &repo.root, std::path::Path::new(&file))?;
                if !cli.quiet {
                    eprintln!("memorycastle: {r} reads and {l} lookups imported from {file}");
                }
                return Ok(());
            }
            if claude {
                let (r, l) = memorycastle::importlog::import_claude(&ctx.conn, p.id, &repo.root, std::path::Path::new(&file))?;
                if !cli.quiet {
                    eprintln!("memorycastle: {r} reads and {l} lookups imported from {file}");
                }
                return Ok(());
            }
            let text = std::fs::read_to_string(&file)?;
            let n = memorycastle::importlog::import(&ctx.conn, p.id, &repo.root, &text)?;
            if !cli.quiet {
                eprintln!("memorycastle: {n} reads imported from {file}");
            }
        }
        Cmd::Guard { path, lines } => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            let rel = match std::path::Path::new(&path).strip_prefix(&repo.root) {
                Ok(r) => r.to_string_lossy().into_owned(),
                Err(_) if std::path::Path::new(&path).is_absolute() => return Ok(()),
                Err(_) => path.clone(),
            };
            let spans = store::unread_spans(&ctx.conn, p.id, &rel)?;
            let range = lines.as_deref().and_then(|l| l.split_once('-')).and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)));
            if spans.is_empty() || range.is_some_and(|(a, b)| spans.iter().any(|&(s, e)| a <= s && e <= b)) {
                return Ok(());
            }
            let ranges: Vec<String> = spans.iter().map(|(a, b)| format!("{a}-{b}")).collect();
            eprintln!(
                "memorycastle: a lookup already pointed at {rel} lines {}; read those ranges first (sed -n 'a,bp' {rel}, or Read with offset and limit). Reading the whole file is allowed on the next call.",
                ranges.join(", ")
            );
            std::process::exit(2);
        }
        Cmd::Embed { code: embed_code, limit, static_model } => {
            if embed_code {
                let pid = ctx.require_project()?.id;
                if let Some(ref r) = ctx.repo {
                    memorycastle::code::refresh(&mut ctx.conn, pid, r.code_root())?;
                }
                let t0 = std::time::Instant::now();
                let (space, mut embedder): (memorycastle::embed::Space, Box<dyn memorycastle::embed::Embedder>) =
                    if let Some(ref sp) = static_model {
                        let st = memorycastle::embed::static_emb::StaticEmbedder::open(sp)?.with_code_syntax_filter(true);
                        let sdef = st.space_def();
                        let space = memorycastle::embed::ensure_code_space(&ctx.conn, &sdef)?;
                        (space, Box::new(st))
                    } else if let Some(st) = memorycastle::embed::static_emb::StaticEmbedder::open_default() {
                        let st = st.with_code_syntax_filter(true);
                        let sdef = st.space_def();
                        let space = memorycastle::embed::ensure_code_space(&ctx.conn, &sdef)?;
                        (space, Box::new(st))
                    } else {
                        let space = memorycastle::embed::ensure_space(&ctx.conn, &memorycastle::embed::default_space_def())?;
                        let emb: Box<dyn memorycastle::embed::Embedder> =
                            match memorycastle::serve::RemoteEmbedder::connect(space.def.dims) {
                                Some(r) => Box::new(r),
                                None => memorycastle::embed::open_default(cli.quiet)?,
                            };
                        (space, emb)
                    };
                let r = memorycastle::discovery::embed_code_defs_report(&mut ctx.conn, pid, &space, embedder.as_mut(), limit)?;
                println!(
                    "embedded {} code defs, reused {}, pending {} ({}, {}d {}) in {:.0}ms",
                    r.embedded,
                    r.reused,
                    r.pending_remaining,
                    space.def.model,
                    space.def.dims,
                    space.def.precision,
                    t0.elapsed().as_secs_f64() * 1000.0
                );
                return Ok(());
            }
            // Detached, so nobody sees stderr: a failure is retried twice and
            // the last error kept in meta `embedding_error` (the first run on
            // the real store stopped 490 chunks in with the error discarded).
            memorycastle::db::meta_set(&ctx.conn, "embedding_at", &memorycastle::sys::now().to_string())?;
            let mut total = 0;
            let mut last = None;
            for _ in 0..3 {
                match ctx.embed_pending(None) {
                    Ok(n) => {
                        total += n;
                        last = None;
                        break;
                    }
                    Err(e) => last = Some(e.to_string()),
                }
            }
            memorycastle::db::meta_set(&ctx.conn, "embedding_error", last.as_deref().unwrap_or(""))?;
            memorycastle::db::meta_set(&ctx.conn, "embedding_at", "0")?;
            match last {
                Some(e) => return Err(memorycastle::err!("embed: {e}")),
                None => println!("embedded {total}"),
            }
        }
        Cmd::Sync => {
            let Some(root) = ctx.repo.as_ref().map(|r| r.root.clone()) else { return Ok(()) };
            let mut files: Vec<PathBuf> = Vec::new();
            for dir in ["memorycastle/journal", "journal"] {
                let Ok(rd) = std::fs::read_dir(root.join(dir)) else { continue };
                files.extend(rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md")));
            }
            files.sort();
            let mut parts = Vec::new();
            if !files.is_empty() {
                let rep = ctx.save_files_validated(&files, false, false, "sync")?;
                let (added, updated) = (rep.added, rep.updated);
                if added + updated > 0 {
                    parts.push(format!("ingested {} note{}{}", added + updated, if added + updated == 1 { "" } else { "s" }, if added > 0 && updated > 0 { format!(" ({added} new, {updated} updated)") } else if updated > 0 { " (updated)".into() } else { " (new)".into() }));
                }
            }
            if let Some(pid) = ctx.project.as_ref().map(|p| p.id) {
                let n = memorycastle::learned::derive(&ctx.conn, pid)?;
                memorycastle::learned::prune(&ctx.conn)?;
                if n > 0 {
                    parts.push(format!("learned {n} question{} from searches", if n == 1 { "" } else { "s" }));
                }
                // A repo that keeps a journal gets a code index even when
                // nobody ran `graph --code`: `links` answers from it.
                if memorycastle::code::has_index(&ctx.conn, pid)? || root.join("memorycastle/journal").is_dir() {
                    let cr = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()).unwrap_or_else(|| root.clone());
                    let st = memorycastle::code::index(&mut ctx.conn, pid, &cr)?;
                    if st.files_indexed + st.files_removed > 0 {
                        parts.push(format!("code index: {} file{} changed", st.files_indexed + st.files_removed, if st.files_indexed + st.files_removed == 1 { "" } else { "s" }));
                    }
                }
            }
            if !parts.is_empty() {
                println!("{}", parts.join("; "));
            }
        }
        Cmd::Changed { command } => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            let out = std::process::Command::new("git").args(["status", "--porcelain", "--untracked-files=all"]).current_dir(&repo.root).output();
            let Ok(out) = out else { return Ok(()) };
            let mut now: Vec<(String, i64)> = Vec::new();
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.len() < 4 {
                    continue;
                }
                let rel = line[3..].rsplit(" -> ").next().unwrap_or("").trim_matches('"').to_string();
                if rel.is_empty() || rel.starts_with("memorycastle/") || rel.ends_with('/') || memorycastle::limits::GENERATED_DIRS.iter().any(|d| rel.starts_with(d) || rel.contains(&format!("/{d}"))) {
                    continue;
                }
                // An instruction file `install` just wrote is not the agent's edit.
                if memorycastle::install::is_own_write(&repo.root.join(&rel)) {
                    continue;
                }
                let mtime = std::fs::metadata(repo.root.join(&rel)).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
                now.push((rel, mtime));
            }
            let sid = store::current_session(&ctx.conn, p.id)?.unwrap_or_else(|| "none".to_string());
            // Per checkout: a subagent in a linked worktree shares the
            // session id, and one key for both made each side's dirty files
            // look new to the other (one session recorded 118 copies of a
            // 1,100-file checkout).
            let key = format!("bashfiles:{sid}:{}", repo.root.display());
            let before: std::collections::HashMap<String, i64> = memorycastle::db::meta_get(&ctx.conn, &key)?
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.rsplit_once('\t').and_then(|(a, b)| b.parse().ok().map(|m| (a.to_string(), m))))
                .collect();
            // A file this session has not seen yet counts only when it was
            // written after the session began: a change already in the
            // checkout is the user's, and charging it to the agent made the
            // stop hook ask a read-only session for a note (7 of 12 benchmark
            // runs spent a turn answering it).
            let started = store::session_started(&ctx.conn, p.id)?.unwrap_or(0);
            let changed: Vec<&String> = now
                .iter()
                .filter(|(rel, m)| match before.get(rel) {
                    Some(b) => b != m,
                    None => *m >= started,
                })
                .map(|(rel, _)| rel)
                .collect();
            let state: String = now.iter().map(|(r, m)| format!("{r}\t{m}")).collect::<Vec<_>>().join("\n");
            memorycastle::db::meta_set(&ctx.conn, &key, &state)?;
            if before.is_empty() && started == 0 && changed.len() > memorycastle::limits::CHANGED_MAX_FILES {
                // First call with no session start to judge mtimes by, on a
                // dirty checkout: nothing to attribute to the command.
                return Ok(());
            }
            let exe = std::env::current_exe()?;
            let have = memorycastle::gate::seen(&ctx.conn, p.id)?;
            // A formatter, a build or a command that rewrote more files than
            // a hand edit would: its files are edits, but nobody decided on
            // them line by line, so no lookup is printed. The tripwire still
            // runs on the first few.
            let tool_run = command.as_deref().is_some_and(memorycastle::hook::is_bulk_command) || changed.len() > memorycastle::limits::CHANGED_MAX_FILES;
            // Every changed file is an edit; only the first few get the
            // tripwire and a lookup printed, to keep the output short.
            for rel in changed.iter().skip(memorycastle::limits::CHANGED_MAX_FILES) {
                let mtime = now.iter().find(|(r, _)| r == *rel).map(|(_, m)| m.to_string()).unwrap_or_default();
                let mut args = vec!["edited", rel.as_str()];
                if !mtime.is_empty() && mtime != "0" {
                    args.extend(["--mtime", mtime.as_str()]);
                }
                let _ = std::process::Command::new(&exe).args(&args).current_dir(&repo.root).stdin(std::process::Stdio::null()).output();
            }
            for rel in changed.iter().take(memorycastle::limits::CHANGED_MAX_FILES) {
                // The tripwire for shell edits: the lines the checkout added
                // against HEAD, the file at HEAD as the before.
                let git = |args: &[&str]| std::process::Command::new("git").args(args).current_dir(&repo.root).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
                // The file as this session last saw it (the edit hook keeps
                // it before every edit), else HEAD.
                let current = std::fs::read_to_string(repo.root.join(rel.as_str())).unwrap_or_default();
                let (before, added) = match memorycastle::tripwire::read_snapshot(&sid, rel) {
                    Some(snap) => {
                        let added = memorycastle::tripwire::added_lines(&snap, &current);
                        (snap, added)
                    }
                    None => {
                        let before = git(&["show", &format!("HEAD:{rel}")]);
                        let added = match before.is_empty() {
                            true => current.clone(),
                            false => git(&["diff", "-U0", "HEAD", "--", rel]).lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).map(|l| &l[1..]).collect::<Vec<_>>().join("\n"),
                        };
                        (before, added)
                    }
                };
                memorycastle::tripwire::write_snapshot(&sid, rel, &current);
                let trips: Vec<_> = memorycastle::tripwire::check(&ctx.conn, p.id, rel, &before, &added, None, None)?.into_iter().filter(|t| !have.contains(&format!("trip:{}:{}", t.note, t.name))).collect();
                if !trips.is_empty() {
                    memorycastle::gate::mark(&ctx.conn, p.id, &trips.iter().map(|t| format!("trip:{}:{}", t.note, t.name)).collect::<Vec<_>>())?;
                    println!("{}\nIf the note's reason no longer holds, say why and supersede the note; otherwise take the rejected approach back out.", memorycastle::tripwire::render(&trips));
                }
                let mtime = now.iter().find(|(r, _)| r == *rel).map(|(_, m)| m.to_string()).unwrap_or_default();
                let mut args = vec!["edited", rel.as_str()];
                if !mtime.is_empty() && mtime != "0" {
                    args.extend(["--mtime", mtime.as_str()]);
                }
                let _ = std::process::Command::new(&exe).args(&args).current_dir(&repo.root).stdin(std::process::Stdio::null()).output();
                if tool_run {
                    continue;
                }
                // The hook's lookup, not the agent's: logged as `changed-links`.
                let o = std::process::Command::new(&exe).args(["links", rel, "--once"]).env("MEMORYCASTLE_VIA", "changed").current_dir(&repo.root).stdin(std::process::Stdio::null()).output();
                if let Ok(o) = o {
                    let text = String::from_utf8_lossy(&o.stdout);
                    let text = text.trim_end();
                    if !text.is_empty() && !text.starts_with("no notes link to") {
                        println!("notes about {rel} (changed by that command; read the printed ranges, not the file):\n{text}");
                    }
                }
            }
        }
        Cmd::Edited { path, mtime } => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            let rel = match std::path::Path::new(&path).strip_prefix(&repo.root) {
                Ok(r) => r.to_string_lossy().into_owned(),
                Err(_) if std::path::Path::new(&path).is_absolute() => return Ok(()),
                Err(_) => path.clone(),
            };
            if !rel.starts_with("memorycastle/") {
                store::record_edit_at(&ctx.conn, p.id, &repo.root, &rel, mtime.unwrap_or_else(memorycastle::sys::now))?;
                // A file the code index has not seen (a Write that created
                // it): index it now, so `links` finds its definitions.
                if memorycastle::code::paths_ending_with(&ctx.conn, p.id, &rel)?.iter().all(|f| f != &rel) {
                    memorycastle::code::refresh(&mut ctx.conn, p.id, repo.code_root())?;
                }
            }
        }
        Cmd::Gate { path, at, reset, hook, new_stdin, replay, grep_hook } => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            if grep_hook {
                let mut input = String::new();
                let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
                if let memorycastle::gate::Outcome::Block(t) = memorycastle::gate::check_grep(&ctx.conn, p.id, &repo.root, &input)? {
                    eprintln!("{t}");
                    std::process::exit(2);
                }
                return Ok(());
            }
            if reset {
                return memorycastle::gate::reset(&ctx.conn, p.id);
            }
            if replay {
                let git = |args: &[&str]| std::process::Command::new("git").args(args).current_dir(&repo.root).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
                let first: i64 = ctx.conn.query_row("SELECT min(coalesce(dated, saved_at)) FROM notes WHERE project_id = ?1 AND deleted_at IS NULL", [p.id], |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0);
                let (mut commits, mut files, mut trips) = (0, 0, 0);
                // A note counts from the commit that added it, not its date:
                // the commit that writes a note often holds the code it describes.
                let mut known = std::collections::HashMap::new();
                let mut at = 0i64;
                for l in git(&["log", "--reverse", "--diff-filter=A", "--format=@%ct", "--name-only", "--", "memorycastle/journal"]).lines() {
                    if let Some(t) = l.strip_prefix('@') {
                        at = t.parse().unwrap_or(0);
                    } else if !l.is_empty() {
                        known.entry(l.to_string()).or_insert(at);
                    }
                }
                for line in git(&["log", "--reverse", "--no-merges", "--format=%H %ct", &format!("--since={first}")]).lines() {
                    let Some((c, t)) = line.split_once(' ') else { continue };
                    let t: i64 = t.parse().unwrap_or(0);
                    commits += 1;
                    for path in git(&["diff-tree", "--no-commit-id", "-r", "--name-only", c]).lines() {
                        if path.starts_with("memorycastle/") || path.ends_with(".md") {
                            continue;
                        }
                        files += 1;
                        let before = git(&["show", &format!("{c}^:{path}")]);
                        let added: String = git(&["diff", "-U0", &format!("{c}^"), c, "--", path]).lines().filter(|l| l.starts_with('+') && !l.starts_with("+++")).map(|l| &l[1..]).collect::<Vec<_>>().join("\n");
                        for tr in memorycastle::tripwire::check(&ctx.conn, p.id, path, &before, &added, Some(t), Some(&known))? {
                            trips += 1;
                            println!("{} {path}  `{}`  {}:{}", &c[..7], tr.name, tr.note, tr.line);
                        }
                        // Numbers per hunk, at the line it replaces in the parent.
                        let diff = git(&["diff", "-U0", &format!("{c}^"), c, "--", path]);
                        let mut hunk: Option<(u32, String)> = None;
                        let mut hunks = Vec::new();
                        for l in diff.lines() {
                            if let Some(h) = l.strip_prefix("@@ -") {
                                hunks.extend(hunk.take());
                                let a = h.split([',', ' ']).next().and_then(|x| x.parse().ok()).unwrap_or(0u32);
                                hunk = Some((a.max(1), String::new()));
                            } else if let (Some((_, text)), Some(added)) = (hunk.as_mut(), l.strip_prefix('+').filter(|_| !l.starts_with("+++"))) {
                                text.push_str(added);
                                text.push('\n');
                            }
                        }
                        hunks.extend(hunk);
                        for (a, text) in hunks {
                            for tr in memorycastle::tripwire::check_numbers(&ctx.conn, p.id, path, a, &before, &text, Some(t))? {
                                trips += 1;
                                println!("{} {path}:{a}  `{}`  {}:{}", &c[..7], tr.name, tr.note, tr.line);
                            }
                        }
                    }
                }
                println!("replay: {commits} commits, {files} file changes, {trips} trips");
                return Ok(());
            }
            let mut input = String::new();
            if hook || new_stdin {
                let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
            }
            let (path, at, new_text, old_text) = if hook {
                let Some(e) = memorycastle::gate::claude_edit(&input) else { return Ok(()) };
                (Some(e.file), e.at, e.new_text, e.old_text)
            } else {
                (path, at, new_stdin.then_some(input), None)
            };
            let Some(path) = path else { return Ok(()) };
            let abs = std::env::current_dir()?.join(&path);
            let Ok(rel) = abs.strip_prefix(&repo.root) else { return Ok(()) };
            let rel = rel.to_string_lossy().into_owned();
            match memorycastle::gate::check(&ctx.conn, p.id, &repo.root, &rel, at, abs.exists(), new_text.as_deref(), old_text.as_deref())? {
                memorycastle::gate::Outcome::Pass => {}
                memorycastle::gate::Outcome::Context(t) if hook => {
                    println!("{}", serde_json::json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": t}}));
                }
                memorycastle::gate::Outcome::Context(t) => println!("{t}"),
                memorycastle::gate::Outcome::Block(t) => {
                    eprintln!("{t}");
                    std::process::exit(2);
                }
            }
        }
        Cmd::Read { path, bytes, lines } => {
            let (Some(p), Some(repo)) = (&ctx.project, &ctx.repo) else { return Ok(()) };
            let rel = match std::path::Path::new(&path).strip_prefix(&repo.root) {
                Ok(r) => r.to_string_lossy().into_owned(),
                Err(_) if std::path::Path::new(&path).is_absolute() => return Ok(()),
                Err(_) => path.clone(),
            };
            if rel.starts_with("memorycastle/") {
                // A note file is not a code read for the savings ledger, but
                // reading it is the label log's open: without this row a note
                // served and then read in full never counted as opened.
                let id: Option<i64> = ctx.conn.query_row("SELECT id FROM notes WHERE project_id = ?1 AND path = ?2 AND deleted_at IS NULL", rusqlite::params![p.id, rel], |r| r.get(0)).ok();
                if let Some(id) = id {
                    store::record_served_notes(&ctx.conn, p.id, &[id], "read")?;
                }
                // Any read of the note, a range or whole, settles its spans:
                // the guard never stops a read after the agent followed one.
                ctx.conn.execute("UPDATE served_spans SET guarded = 1 WHERE project_id = ?1 AND path = ?2 AND guarded = 0", rusqlite::params![p.id, rel])?;
                return Ok(());
            }
            let range = lines.as_deref().and_then(|l| {
                let (a, b) = l.split_once('-')?;
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            });
            store::record_read_lines(&ctx.conn, p.id, &repo.root, &rel, bytes, range, None)?;
        }
        Cmd::Status { line, session } => {
            if let Some(s) = session.filter(|s| !s.is_empty()) {
                std::env::set_var("MEMORYCASTLE_SESSION", s);
            }
            let root = ctx.repo.as_ref().map(|r| r.root.clone());
            let st = store::status(&mut ctx.conn, ctx.project.as_ref(), root.as_deref(), &ctx.db_path)?;
            if line {
                let mut parts = Vec::new();
                if let Some(r) = &root {
                    parts.push(r.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                }
                parts.push(format!("{} notes", st.notes));
                let mut sav = Vec::new();
                if st.usage.session.is_some() {
                    let o = &st.usage.observed_session;
                    sav.push(format!("~{} ({:.0}%) this session", fmt_tokens(o.saved_tokens), o.saved_pct.round()));
                }
                if st.usage.observed.reads > 0 {
                    let o = &st.usage.observed;
                    sav.push(format!("~{} ({:.0}%) all sessions", fmt_tokens(o.saved_tokens), o.saved_pct.round()));
                }
                if !sav.is_empty() {
                    parts.push(format!("{} tokens saved", sav.join(", ")));
                }
                println!("{}", parts.join(" | "));
                return Ok(());
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                match &st.project {
                    Some(p) => println!("project: {p}{}", st.group.as_ref().map(|g| format!(" (group {g})")).unwrap_or_default()),
                    None => println!("project: none (not in a git checkout); store-wide counts"),
                }
                println!("notes: {}  chunks: {}  vectors: {}  projects: {}", st.notes, st.chunks, st.vectors, st.projects);
                println!("space: {}", st.space.as_deref().unwrap_or("none (keyword only)"));
                println!("store: {} ({:.1} MB)", ctx.db_path.display(), st.db_bytes as f64 / 1_048_576.0);
                if !st.notes_newer_on_disk.is_empty() {
                    println!("changed on disk since saved: {}", st.notes_newer_on_disk.join(", "));
                }
                if st.links > 0 {
                    println!("links: {}", st.links);
                }
                if !st.dangling_files.is_empty() {
                    let list: Vec<String> = st.dangling_files.iter().map(|(f, n)| format!("{f} ({n})")).collect();
                    println!("notes about files that no longer exist: {}", list.join(", "));
                }
                if let Some(pid) = ctx.project.as_ref().map(|p| p.id) {
                  if let Some((sp_label, idx_n, tot_n)) = memorycastle::discovery::code_vector_status(&ctx.conn, pid) {
                      println!("code_vectors: {idx_n}/{tot_n} indexed ({} pending) [{sp_label}]", tot_n.saturating_sub(idx_n));
                  }
                  if let Ok(wide) = memorycastle::code::wide_defs(&ctx.conn, pid, 5) {
                    if !wide.is_empty() {
                        let list: Vec<String> = wide.iter().map(|(p, n, w)| format!("{p} {n} ({w} lines)")).collect();
                        println!("definitions wider than {} lines, where a note points at nothing readable: {}", memorycastle::limits::SPAN_WIDE, list.join(", "));
                    }
                  }
                }
                let observed_line = |label: &str, o: &store::Observed| {
                    println!(
                        "observed ({label}): {}-{} tokens saved ({:.0}-{:.0}%) over {} reads guided by a printed span ({:.1} KB read of {:.1} KB) and {} files edited unread after a lookup ({:.1} KB); floor is a 40-line read, net of {} tokens of lookup output; {} file reads seen, {} guided reads followed by another read of the same file",
                        fmt_tokens(o.saved_tokens_min),
                        fmt_tokens(o.saved_tokens),
                        o.saved_pct_min.round(),
                        o.saved_pct.round(),
                        o.guided_reads,
                        o.guided_bytes as f64 / 1024.0,
                        o.guided_whole as f64 / 1024.0,
                        o.avoided_reads,
                        o.avoided_whole as f64 / 1024.0,
                        fmt_tokens(o.lookup_tokens),
                        o.reads,
                        o.rereads
                    );
                };
                if st.usage.session.is_some() {
                    observed_line("this session", &st.usage.observed_session);
                }
                if st.usage.recent_sessions > 1 {
                    observed_line(&format!("last {} sessions", st.usage.recent_sessions), &st.usage.observed_recent);
                }
                if st.usage.observed.reads > 0 {
                    observed_line("all time", &st.usage.observed);
                }
                if st.usage.observed.reads > 0 {
                    println!("{}", memorycastle::limits::BENCHMARK_LINE);
                }
                if st.usage.session.is_some() && (st.usage.calls_session > 0 || st.usage.edits_session > 0) {
                    println!(
                        "this session: {} search/links lookups, {} files edited{}",
                        st.usage.calls_session,
                        st.usage.edits_session,
                        match st.usage.unlooked_session.len() {
                            0 => String::new(),
                            n => format!(", {n} of them with no links of your own: {}", short_list(&st.usage.unlooked_session)),
                        }
                    );
                }
                if st.usage.served_notes > 0 {
                    println!(
                        "label log: {} notes served, {} opened after ({:.0}%)",
                        st.usage.served_notes,
                        st.usage.opened_notes,
                        100.0 * st.usage.opened_notes as f64 / st.usage.served_notes as f64
                    );
                }
                if st.usage.reads_by_rank.iter().any(|&n| n > 0) {
                    let parts: Vec<String> = st.usage.reads_by_rank.iter().enumerate().filter(|(_, &n)| n > 0).map(|(r, n)| if r == 0 { format!("links/code {n}") } else { format!("#{r} {n}") }).collect();
                    println!("guided reads by span rank: {}", parts.join(", "));
                }
                if st.usage.calls == 0 {
                    println!("ceiling: none yet (counted per search and links call)");
                } else {
                    println!(
                        "ceiling: {} tokens ({:.0}%) over {} search/links calls, if every note and file drawn from had been read whole (an upper bound, not a measurement); last 24 h: {:.0}% over {} calls",
                        fmt_tokens(st.usage.saved_tokens),
                        st.usage.saved_pct.round(),
                        st.usage.calls,
                        st.usage.saved_pct_today.round(),
                        st.usage.calls_today
                    );
                }
                if let Some(e) = &st.last_eval {
                    println!("last eval: {e}");
                }
                for f in &st.stale_instructions {
                    println!("warning: {f}");
                }
            }
        }
        Cmd::Serve { idle, detach } => {
            if detach {
                if serve::spawn_detached()? && !cli.quiet {
                    eprintln!("memorycastle: embedding server started");
                }
                return Ok(());
            }
            let idle = parse_duration(&idle)?;
            let Some(listener) = serve::claim()? else {
                if !cli.quiet {
                    eprintln!("memorycastle: an embedding server already answers on {}", serve::socket_path().display());
                }
                return Ok(());
            };
            let e = embed::open_default(cli.quiet)?;
            eprintln!("memorycastle: serving embeddings on {} (idle {}s)", serve::socket_path().display(), idle.as_secs());
            serve::run(listener, e, idle)?;
        }
        Cmd::Eval { gold, baseline, meaning, keyword, gate, gate_recall, gate_absent, compare, code: code_eval, details } => {
            if let Some(code_path) = code_eval {
                let pid = ctx.require_project()?.id;
                let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf());
                if let Some(ref r) = root {
                    memorycastle::code::refresh(&mut ctx.conn, pid, r)?;
                }
                let text = std::fs::read_to_string(&code_path).map_err(|e| format!("{}: {e}", code_path.display()))?;
                let cases: Vec<memorycastle::discovery::CodeEvalCase> = serde_json::from_str(&text)?;
                let report = memorycastle::discovery::eval_code_discovery_detailed(&ctx.conn, pid, root.as_deref(), &cases, details)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    let abs_str = match report.abstention_accuracy {
                        Some(v) => format!("{v:.3}"),
                        None => "unmeasured".to_string(),
                    };
                    println!(
                        "code eval ({} cases): hit@1={:.3} recall@8={:.3} mrr={:.3} abstain={abs_str} ({} abstain cases)",
                        report.total, report.hit_at_1, report.recall_at_8, report.mrr, report.abstain_cases
                    );
                    let mut cats: Vec<_> = report.by_category.iter().collect();
                    cats.sort_by_key(|(k, _)| k.as_str());
                    for (cat, (ok, tot)) in cats {
                        println!("  {cat}: {ok}/{tot}");
                    }
                    if details {
                        for d in &report.details {
                            let rk = d.target_rank.map(|r| r.to_string()).unwrap_or_else(|| "-".to_string());
                            let sel = d.selected.as_deref().unwrap_or("none");
                            let rsn = d.reason.as_deref().unwrap_or("");
                            println!("  [{}] rank={rk} sel={sel} ({rsn}) | {}", d.category, d.query);
                        }
                    }
                }
                return Ok(());
            }
            let gold_path = gold.unwrap_or_else(|| memorycastle::sys::data_dir().join("gold.json"));
            let set = eval::load_gold(&gold_path)?;
            let mode = if meaning { Mode::Meaning } else if keyword { Mode::Keyword } else { Mode::Auto };
            if let Some(reference) = compare {
                let flag: &[&str] = if meaning { &["--meaning"] } else if keyword { &["--keyword"] } else { &[] };
                print!("{}", eval::compare_run(&ctx.conn, &gold_path, &reference, flag)?);
                return Ok(());
            }
            let previous: Option<eval::Report> = db::meta_get(&ctx.conn, "last_eval")?.and_then(|v| serde_json::from_str(&v).ok());
            let report = match baseline.as_deref() {
                Some("grep") => eval::run(&ctx.conn, &set, &mut GrepMemory { conn: &ctx.conn }, mode, "grep")?,
                Some(other) => return Err(format!("unknown baseline '{other}' (try grep)").into()),
                None => {
                    let label = match mode { Mode::Keyword => "keyword", Mode::Meaning => "meaning", Mode::Auto => "auto" };
                    if mode != Mode::Keyword && embed::has_runtime() {
                        ctx.embedder()?;
                    }
                    let (conn, warm) = ctx.parts();
                    let mut mem = StoreMemory { conn, embedder: warm };
                    eval::run(conn, &set, &mut mem, mode, label)?
                }
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            if baseline.is_none() && std::env::var_os("MEMORYCASTLE_NO_LEDGER").is_none() {
                db::meta_set(&ctx.conn, "last_eval", &serde_json::to_string(&report)?)?;
            }
            let fails = eval::retrieval_gate(&report, gate_recall, gate_absent);
            if !fails.is_empty() {
                return Err(format!("retrieval gate failed: {}", fails.join("; ")).into());
            }
            if gate {
                let fails = eval::gate(&report, previous.as_ref(), mode == Mode::Keyword);
                if !fails.is_empty() {
                    return Err(format!("gate failed: {}", fails.join("; ")).into());
                }
                println!("gates passed");
            }
        }
        Cmd::Show { source } => {
            let pid = ctx.require_project()?.id;
            let Some((id, path, title, content)) = store::find_note_by_source(&ctx.conn, pid, &source)? else {
                println!("no note found for source '{source}'");
                return Ok(());
            };
            let meta = store::note_meta(&ctx.conn, id)?;
            if cli.json {
                let source_id = store::source_id_for(&meta.slug, &path);
                println!("{}", serde_json::json!({
                    "id": id,
                    "source": source_id,
                    "path": path,
                    "title": title,
                    "meta": meta,
                    "content": content,
                }));
            } else {
                println!("{path}");
                if !meta.status.is_empty() || !meta.scope.is_empty() {
                    let mut tags = Vec::new();
                    if !meta.status.is_empty() { tags.push(format!("status={}", meta.status)); }
                    if !meta.scope.is_empty() { tags.push(format!("scope={}", meta.scope)); }
                    println!("{}", tags.join("  "));
                }
                print!("{content}");
                if !content.ends_with('\n') {
                    println!();
                }
            }
        }
        Cmd::Trace { from, to, max_depth, mode } => {
            let t_total = std::time::Instant::now();
            let pid = ctx.require_project()?.id;
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf());
            let t_ref = std::time::Instant::now();
            if let Some(ref r) = root {
                memorycastle::code::refresh(&mut ctx.conn, pid, r)?;
            }
            let refresh_ms = t_ref.elapsed().as_secs_f64() * 1000.0;
            if mode == "data-flow" {
                let r = root.as_deref().ok_or("not in a git repository")?;
                let (res, events) = memorycastle::code::trace_data_flow(&ctx.conn, pid, r, &from, &to, max_depth)?;
                if cli.profile {
                    eprintln!("profile: trace mode=data-flow refresh_ms={refresh_ms:.1} total_ms={:.1} hops={} reachable={} events={}", t_total.elapsed().as_secs_f64() * 1000.0, res.hops.len(), res.reachable_count, events.len());
                }
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&serde_json::json!({"trace": res, "flow_events": events}))?);
                } else {
                    if res.found {
                        println!("PATH {} -> {} ({} hops, {})", res.from, res.to, res.hops.len(), res.evidence);
                        for (i, h) in res.hops.iter().enumerate() {
                            println!("  {}. {} --[{}]--> {}  ({}:{})", i + 1, h.from, h.edge_kind, h.to, h.src, h.line);
                        }
                    } else {
                        println!("NO_PATH {} -> {} ({})", res.from, res.to, res.evidence);
                        println!("GAP {}", res.gap_hint);
                    }
                    if !events.is_empty() {
                        println!("FLOW_EVENTS (static hypotheses)");
                        for ev in &events {
                            println!("  {}:{}  [{}] {}  — {}", ev.path, ev.line, ev.kind, ev.snippet, ev.note);
                        }
                    }
                }
                return Ok(());
            }
            let res = if mode == "structure" {
                memorycastle::code::trace_structure(&ctx.conn, pid, &from, &to, max_depth)?
            } else {
                memorycastle::code::trace_path_at(&ctx.conn, pid, root.as_deref(), &from, &to, max_depth)?
            };
            if cli.profile {
                eprintln!("profile: trace mode={mode} refresh_ms={refresh_ms:.1} total_ms={:.1} found={} hops={} reachable={}", t_total.elapsed().as_secs_f64() * 1000.0, res.found, res.hops.len(), res.reachable_count);
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if res.found {
                let async_note = if res.has_async_boundary { " [includes async/queue/callback boundary]" } else { "" };
                println!("PATH {} -> {} ({} hops, {}){async_note}", res.from, res.to, res.hops.len(), res.evidence);
                for (i, h) in res.hops.iter().enumerate() {
                    let q = if h.qual.is_empty() { String::new() } else { format!(" qual={}", h.qual) };
                    println!("  {}. {} --[{}]--> {}  ({}:{}{q})", i + 1, h.from, h.edge_kind, h.to, h.src, h.line);
                }
            } else {
                println!("NO_PATH {} -> {} ({})", res.from, res.to, res.evidence);
                println!("GAP {}", res.gap_hint);
            }
        }
        Cmd::Explore { query, max, ppr, explain } => {
            let pid = ctx.require_project()?.id;
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf());
            if let Some(ref r) = root {
                memorycastle::code::refresh(&mut ctx.conn, pid, r)?;
            }
            let res = memorycastle::code::explore_with_root(&ctx.conn, pid, root.as_deref(), &query, max, explain)?;
            let ppr_top: Vec<(String, f64)> = if ppr && !res.nodes.is_empty() {
                // Fast bounded local BFS adjacency keyed by resolved `(path, name)`
                // identity (avoids scanning the entire repo's multi-line signatures!).
                let t_ppr_build = std::time::Instant::now();
                let prep = memorycastle::code::local_ppr_graph_with_stats(&ctx.conn, pid, &res.nodes, 64)?;
                let build_ms = t_ppr_build.elapsed().as_secs_f64() * 1000.0;
                let t_ppr_rank = std::time::Instant::now();
                let pr = memorycastle::graph_math::ppr_push(&prep.adj, &prep.seeds, 0.85, 1e-4, 2000);
                let rank_ms = t_ppr_rank.elapsed().as_secs_f64() * 1000.0;
                let stop_label = if pr.stopped_reason == "max_pushes" {
                    "incomplete(max_pushes)"
                } else {
                    pr.stopped_reason
                };
                if cli.profile {
                    eprintln!(
                        "profile: explore ppr_build_ms={build_ms:.2} ppr_rank_ms={rank_ms:.2} ppr_nodes={} ppr_edges={} ppr_cache_hit={} ppr_gen={} ppr_pushes={} ppr_residual={:.6} ppr_stop={stop_label}",
                        prep.id_to_label.len(),
                        prep.inspected_edges,
                        prep.cache_hit,
                        prep.index_gen,
                        pr.pushes,
                        pr.residual_mass
                    );
                }
                let mut ranked: Vec<(String, f64)> = pr.scores.into_iter().map(|(id, sc)| (prep.id_to_label[id as usize].clone(), sc)).collect();
                ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
                ranked.truncate(6);
                ranked
            } else {
                Vec::new()
            };
            if cli.json {
                let mut obj = serde_json::to_value(&res)?;
                if !ppr_top.is_empty() {
                    obj.as_object_mut().unwrap().insert("ppr".into(), serde_json::json!(ppr_top.iter().map(|(n, s)| serde_json::json!({"name": n, "score": s})).collect::<Vec<_>>()));
                }
                println!("{}", serde_json::to_string_pretty(&obj)?);
            } else if res.abstained {
                let reason = res.explain.as_ref().map(|e| e.stop_reason.as_str()).unwrap_or("out of domain: unsupported concept");
                println!("NO_MATCH '{query}' ({reason})");
            } else if res.nodes.is_empty() {
                println!("no matching symbols found for '{query}'; try broader words or `memcastle clusters`");
            } else {
                println!("EXPLORE {query} ({} components, {} omitted)", res.nodes.len(), res.omitted);
                for n in &res.nodes {
                    let span = if n.end > n.line { format!("{}:{}-{}", n.path, n.line, n.end) } else { format!("{}:{}", n.path, n.line) };
                    println!("  {}  {span}  [{}]", n.name, n.community);
                    if !n.callers.is_empty() {
                        println!("    in:  {}", n.callers.join(", "));
                    }
                    if !n.callees.is_empty() {
                        println!("    out: {}", n.callees.join(", "));
                    }
                }
                if !res.alternatives.is_empty() {
                    println!("ALTERNATIVES {}", res.alternatives.join(" | "));
                }
                if !ppr_top.is_empty() {
                    println!("PPR (local residual-push, alpha=0.85)");
                    for (name, sc) in &ppr_top {
                        println!("  {name}  {sc:.4}");
                    }
                }
                if !res.boundaries.is_empty() {
                    println!("BOUNDARIES");
                    for b in &res.boundaries {
                        println!("  {b}");
                    }
                }
                if !res.tests.is_empty() {
                    println!("TESTS {}", res.tests.join(", "));
                }
                if res.omitted > 0 {
                    println!("+{} more omitted (increase --max)", res.omitted);
                }
            }
            if !cli.json {
                if let Some(ex) = &res.explain {
                    println!("EXPLAIN stop={}", ex.stop_reason);
                    if !ex.scope_constraints.is_empty() {
                        println!("  scopes: {}", ex.scope_constraints.join(", "));
                    }
                    if !ex.matched_concepts.is_empty() {
                        println!("  matched: {}", ex.matched_concepts.join(", "));
                    }
                    if !ex.unsupported_concepts.is_empty() {
                        println!("  unsupported: {}", ex.unsupported_concepts.join(", "));
                    }
                    if !ex.supporting_edges.is_empty() {
                        println!("  edges: {}", ex.supporting_edges.join("; "));
                    }
                    if !ex.missing_stages.is_empty() {
                        println!("  missing_stages: {}", ex.missing_stages.join(", "));
                    }
                    if !ex.rejected_alternatives.is_empty() {
                        println!("  rejected: {}", ex.rejected_alternatives.join("; "));
                    }
                    if !ex.sem_deltas.is_empty() {
                        println!("  sem_deltas: {}", ex.sem_deltas.join("; "));
                    }
                }
            }
        }
        Cmd::Brief { task, explain } => {
            let t_total = std::time::Instant::now();
            let pid = ctx.require_project()?.id;
            let t_ref = std::time::Instant::now();
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf());
            if let Some(ref r) = root {
                memorycastle::code::refresh(&mut ctx.conn, pid, r)?;
            }
            let refresh_ms = t_ref.elapsed().as_secs_f64() * 1000.0;
            let wants_metric = store::query_wants_metric(&task);
            let t_q = std::time::Instant::now();
            let candidates = store::brief_candidates(&ctx.conn, pid, &task, 8)?;
            let exp = memorycastle::code::explore_with_root(&ctx.conn, pid, root.as_deref(), &task, 4, explain || !wants_metric)?;
            let task_low = task.to_ascii_lowercase();
            let wants_bench = task_low.contains("bench") || task_low.contains("load") || task_low.contains("latency") || task_low.contains("throughput") || task_low.contains("alloc");
            let explicit_scopes: Vec<&str> = ["web", "android", "ios", "mobile", "server", "backend"]
                .into_iter()
                .filter(|s| task_low.split(|c: char| !c.is_alphanumeric()).any(|w| w == *s))
                .collect();
            let top_owner_or_name: Option<String> = exp.nodes.first().map(|n| n.name.clone());
            // Filter out journals incompatible with abstention or explicit scope/symbol target.
            let wants_test_artifact = memorycastle::code::query_wants_test_artifact(&task);
            let asks_routing_action = !wants_test_artifact
                && (task_low.contains("worker")
                    || task_low.contains("route")
                    || task_low.contains("forward")
                    || task_low.contains("send")
                    || task_low.contains("sent")
                    || task_low.contains("push")
                    || task_low.contains("dispatch")
                    || task_low.contains("distribute")
                    || task_low.contains("fanout")
                    || task_low.contains("stops message delivery")
                    || ((task_low.contains("deliver") || task_low.contains("delivers") || task_low.contains("delivered"))
                        && (task_low.contains("persisted")
                            || task_low.contains("committed")
                            || task_low.contains("recipient")
                            || task_low.contains("receiving")
                            || task_low.contains("live"))));
            let asks_coverage = task_low.contains("test") || task_low.contains("verify") || task_low.contains("coverage") || task_low.contains("without losing") || task_low.contains("preserv");
            let outcome_kind = memorycastle::code::classify_outcome_query(&task);
            let asks_failure = outcome_kind != memorycastle::code::OutcomeKind::Success;
            let is_location_q = asks_routing_action
                && (task_low.starts_with("where ")
                    || task_low.starts_with("who ")
                    || task_low.starts_with("which function")
                    || task_low.starts_with("which worker")
                    || task_low.starts_with("which code")
                    || task_low.starts_with("which path")
                    || task_low.starts_with("what code")
                    || task_low.starts_with("what stops")
                    || task_low.starts_with("in a mixed batch")
                    || task_low.starts_with("how does ")
                    || task_low.contains(" where ")
                    || task_low.contains(" which function")
                    || task_low.contains(" which worker")
                    || task_low.contains(" which code")
                    || task_low.contains(" who "));
            let mut best_note = if wants_metric {
                candidates.into_iter().next()
            } else if exp.abstained {
                let unsup: Vec<String> = exp
                    .explain
                    .as_ref()
                    .map(|e| e.unsupported_concepts.clone())
                    .unwrap_or_default();
                let task_cw: std::collections::HashSet<String> = memorycastle::search::content_words(&task).into_iter().collect();
                candidates.into_iter().find(|c| {
                    let hay = format!("{} {} {} {}", c.title, c.meta.slug, c.decision.as_deref().unwrap_or(""), c.meta.invariant).to_ascii_lowercase();
                    if !unsup.is_empty() && unsup.iter().all(|u| hay.contains(u)) {
                        return true;
                    }
                    let note_cw: std::collections::HashSet<String> = memorycastle::search::content_words(&hay).into_iter().collect();
                    task_cw.intersection(&note_cw).count() >= 2
                        && !memorycastle::discovery::missing_note_files(&ctx.conn, pid, c.note_id).is_empty()
                })
            } else {
                candidates.into_iter().find(|c| {
                    let hay = format!("{} {} {} {} {}", c.meta.scope, c.meta.slug, c.title, c.decision.as_deref().unwrap_or(""), c.meta.invariant).to_ascii_lowercase();
                    if !wants_metric && !wants_bench {
                        let sl = c.meta.slug.to_ascii_lowercase();
                        let tl = c.title.to_ascii_lowercase();
                        if sl.contains("bench") || tl.contains("benchmark") || tl.contains("before/after host") {
                            return false;
                        }
                    }
                    if memorycastle::code::text_mismatches_pq_standard(&task, &hay) {
                        return false;
                    }
                    if wants_test_artifact {
                        let matches_test_target = top_owner_or_name.as_deref().is_some_and(|tn| {
                            let short = tn.rsplit("::").next().unwrap_or(tn).to_ascii_lowercase();
                            short.len() >= 5 && hay.contains(&short)
                        });
                        if !matches_test_target {
                            return false;
                        }
                    }
                    if outcome_kind == memorycastle::code::OutcomeKind::LiveDelivered
                        && !hay.contains("live_delivered")
                        && !hay.contains("delivered live")
                        && !hay.contains("live delivery")
                    {
                        return false;
                    }
                    if outcome_kind == memorycastle::code::OutcomeKind::MixedBatch
                        && !hay.contains("mixed")
                        && !hay.contains("non-durable")
                        && !hay.contains("per-item")
                        && !hay.contains("per item")
                    {
                        return false;
                    }
                    if asks_failure && !memorycastle::code::query_asks_failure_outcome(&hay) {
                        return false;
                    }
                    if is_location_q && !memorycastle::code::journal_explains_handoff(&hay, top_owner_or_name.as_deref()) {
                        return false;
                    }
                    if !memorycastle::code::journal_supports_action(&task, &hay, top_owner_or_name.as_deref()) {
                        return false;
                    }
                    if explicit_scopes.is_empty() {
                        return true;
                    }
                    let mentions_scope = explicit_scopes.iter().any(|s| {
                        hay.contains(s) || (*s == "backend" && hay.contains("server")) || (*s == "server" && hay.contains("backend"))
                    });
                    let mentions_target = top_owner_or_name.as_deref().is_some_and(|tn| {
                        let short = tn.rsplit("::").next().unwrap_or(tn).to_ascii_lowercase();
                        let owner = tn.split("::").next().unwrap_or("").to_ascii_lowercase();
                        (!short.is_empty() && short.len() >= 4 && hay.contains(&short))
                            || (!owner.is_empty() && owner.len() >= 4 && hay.contains(&owner))
                    });
                    let task_cw: std::collections::HashSet<String> = memorycastle::search::content_words(&task).into_iter().collect();
                    let note_cw: std::collections::HashSet<String> = memorycastle::search::content_words(&hay).into_iter().collect();
                    let overlap = task_cw.intersection(&note_cw).count();
                    mentions_target || (mentions_scope && overlap >= 2)
                })
            };
            let mut keep_line = None;
            let mut test_line = None;
            let mut measured_line = None;
            let mut source_id = None;
            let mut connected_inspect: Option<String> = None;
            let mut proposed_override: Option<String> = None;
            let mut override_reason: Option<&'static str> = None;
            let mut missing_files_lead: Vec<String> = Vec::new();
            if let Some(c) = &best_note {
                let missing = memorycastle::discovery::missing_note_files(&ctx.conn, pid, c.note_id);
                if !missing.is_empty() {
                    missing_files_lead = missing;
                }
                let sid = store::source_id_for(&c.meta.slug, &c.path);
                let text = if !c.meta.invariant.is_empty() {
                    c.meta.invariant.clone()
                } else if let Some(d) = &c.decision {
                    d.clone()
                } else {
                    c.title.clone()
                };
                let label = if c.meta.status == "rejected" || c.meta.status == "abandoned" { "REJECTED" } else { "KEEP" };
                keep_line = Some((label.to_string(), text));
                if !wants_metric && !c.meta.tests.is_empty() {
                    let filtered: Vec<String> = c
                        .meta
                        .tests
                        .iter()
                        .filter(|t| {
                            let tl = t.to_ascii_lowercase();
                            wants_bench || (!tl.contains("bench") && !tl.contains("allocate_zero") && !tl.contains("load_test"))
                        })
                        .cloned()
                        .collect();
                    if !filtered.is_empty() {
                        test_line = Some(filtered.join(", "));
                    }
                }
                if !wants_metric {
                    let task_terms: std::collections::HashSet<String> = memorycastle::search::content_words(&task).into_iter().collect();
                    let asks_measure = task_low.contains("latency") || task_low.contains("throughput") || task_low.contains("perf") || task_low.contains("benchmark") || task_low.contains("measured");
                    if asks_measure {
                        if let Some(m) = store::section_body(&ctx.conn, c.note_id, "Measured")? {
                            if let Some(first) = m.lines().map(str::trim).find(|l| !l.is_empty()) {
                                let clean = first.trim_start_matches("- ").trim();
                                let m_terms: std::collections::HashSet<String> = memorycastle::search::content_words(clean).into_iter().collect();
                                if task_terms.intersection(&m_terms).count() >= 2 {
                                    measured_line = Some(if clean.chars().count() <= 200 {
                                        clean.to_string()
                                    } else {
                                        let pref: String = clean.chars().take(200).collect();
                                        pref.rfind(". ").map(|i| pref[..=i].trim().to_string())
                                            .or_else(|| pref.rfind(' ').map(|i| format!("{}…", pref[..i].trim_end_matches([',', ';', ':']))))
                                            .unwrap_or(pref)
                                    });
                                }
                            }
                        }
                    }
                }
                // Prefer a code span actually linked to the winning note over an unrelated FTS hit,
                // BUT never let an alphabetically earlier or rejected link (e.g. `is_same_subnet`)
                // override `exp.nodes.first()` when that winner is itself linked or named in the note!
                let top_short = top_owner_or_name
                    .as_deref()
                    .map(|tn| tn.rsplit("::").next().unwrap_or(tn).to_ascii_lowercase())
                    .unwrap_or_default();
                let note_text_low = format!("{} {} {}", c.title, c.decision.as_deref().unwrap_or(""), c.meta.invariant).to_ascii_lowercase();
                let top_cov = top_owner_or_name
                    .as_deref()
                    .map(|tn| memorycastle::code::symbol_query_overlap(&task, tn))
                    .unwrap_or(0);
                if let Ok(mut stmt) = ctx.conn.prepare("SELECT target FROM links WHERE note_id = ?1 AND kind = ?2 LIMIT 24") {
                    let syms: Vec<String> = stmt
                        .query_map(rusqlite::params![c.note_id, graph::Kind::Symbol as i64], |r| r.get(0))
                        .map(|rows| rows.flatten().collect())
                        .unwrap_or_default();
                    let top_is_linked = !top_short.is_empty()
                        && syms.iter().any(|s| s.rsplit("::").next().unwrap_or(s).eq_ignore_ascii_case(&top_short));
                    if !top_is_linked {
                        let mut best_link: Option<(i32, String)> = None;
                        for s in syms {
                            let s_low = s.rsplit("::").next().unwrap_or(&s).to_ascii_lowercase();
                            let looks_rejected = note_text_low.contains(&format!("instead of {s_low}"))
                                || note_text_low.contains(&format!("not {s_low}"))
                                || note_text_low.contains(&format!("reject {s_low}"))
                                || note_text_low.contains(&format!("rejected {s_low}"))
                                || note_text_low.contains(&format!("replaced {s_low}"))
                                || note_text_low.contains(&format!("replacing {s_low}"));
                            if looks_rejected {
                                continue;
                            }
                            if let Ok(defs) = memorycastle::code::defs_named(&ctx.conn, pid, &s) {
                                if let Some(d) = defs.first() {
                                    let asks_worker = task_low.contains("worker")
                                        || task_low.contains("where ")
                                        || task_low.contains("how does")
                                        || task_low.contains("how do we")
                                        || task_low.contains("checks if")
                                        || task_low.contains("still running")
                                        || task_low.contains("in progress");
                                    if asks_worker && d.kind != "fn" {
                                        continue;
                                    }
                                    if asks_routing_action && !memorycastle::code::has_outbound_routing_evidence(&ctx.conn, pid, &d.path, &d.name) {
                                        continue;
                                    }
                                    if memorycastle::code::text_mismatches_pq_standard(&task, &format!("{} {}", d.path, d.name)) {
                                        continue;
                                    }
                                    let cand_cov = memorycastle::code::symbol_query_overlap(&task, &d.name);
                                    if top_cov >= 1 && cand_cov < top_cov {
                                        continue;
                                    }
                                    let mut lscore = 0i32;
                                    if c.title.to_ascii_lowercase().contains(&s_low) {
                                        lscore += 6;
                                    }
                                    if c.decision.as_deref().unwrap_or("").to_ascii_lowercase().contains(&s_low) {
                                        lscore += 4;
                                    }
                                    if c.meta.invariant.to_ascii_lowercase().contains(&s_low) {
                                        lscore += 4;
                                    }
                                    if d.kind == "fn" {
                                        lscore += 2;
                                    }
                                    if best_link.as_ref().is_none_or(|(bs, _)| lscore > *bs) {
                                        let span = if d.end > d.line { format!("{}:{}-{}", d.path, d.line, d.end) } else { format!("{}:{}", d.path, d.line) };
                                        best_link = Some((lscore, format!("{} at {span}", d.name)));
                                    }
                                }
                            }
                        }
                        if let Some((_, chosen)) = best_link {
                            let cand_sym = chosen.split(" at ").next().unwrap_or(&chosen);
                            let (allow, why) = if !top_short.is_empty() {
                                memorycastle::code::journal_override_decision(&task, &top_short, cand_sym)
                            } else {
                                (true, "no_pre_journal_target")
                            };
                            proposed_override = Some(chosen.clone());
                            override_reason = Some(why);
                            if allow {
                                connected_inspect = Some(chosen);
                            }
                        }
                    }
                }
                source_id = Some(sid);
            }
            if measured_line.is_none() && wants_metric {
                let bench_obs = ctx.repo.as_ref().and_then(|r| store::find_bench_observation(r.code_root(), &task));
                if let Some(obs) = bench_obs {
                    let st = if obs.stage.is_empty() { String::new() } else { format!("stage={}, ", obs.stage) };
                    measured_line = Some(format!(
                        "{} {}: {} {} ({st}{})  [SOURCE {}]",
                        obs.metric, obs.stat, obs.value, obs.unit, obs.conditions, obs.source_id
                    ));
                } else {
                    let journal_m = store::find_comparable_measurement(&ctx.conn, pid, &task)?;
                    if let Some(cm) = journal_m {
                        measured_line = Some(format!("{}  [SOURCE {}]", cm.text, cm.source_id));
                    } else {
                        measured_line = Some(format!(
                            "unavailable (no verified journal or bench observation matching {})",
                            store::measurement_query_conditions(&task)
                        ));
                    }
                }
            }
            let conflicts = if best_note.is_some() {
                store::detect_conflicts(&ctx.conn, pid, best_note.as_ref().map(|c| c.meta.scope.as_str()).filter(|s| !s.is_empty()))?
            } else {
                Vec::new()
            };
            // On explicit scope/symbol tasks, prefer the source-discovered target when
            // it differs in scope from the journal link.
            let explicit_symbol_hit = exp
                .nodes
                .first()
                .is_some_and(|n| memorycastle::code::query_names_symbol(&task, &n.name));
            let inspect = if wants_metric {
                None
            } else if exp.abstained && (best_note.is_none() || wants_test_artifact) {
                None
            } else if !explicit_scopes.is_empty() || wants_test_artifact || explicit_symbol_hit {
                exp.nodes.first().map(|n| {
                    let span = if n.end > n.line { format!("{}:{}-{}", n.path, n.line, n.end) } else { format!("{}:{}", n.path, n.line) };
                    format!("{} at {span} [{}]", n.name, n.community)
                }).or(if wants_test_artifact { None } else { connected_inspect })
            } else {
                connected_inspect.or_else(|| {
                    exp.nodes.first().map(|n| {
                        let span = if n.end > n.line { format!("{}:{}-{}", n.path, n.line, n.end) } else { format!("{}:{}", n.path, n.line) };
                        format!("{} at {span} [{}]", n.name, n.community)
                    })
                })
            };
            // For location/handoff questions, inspect enclosing control-flow guards on
            // failure-outcome queries (`if !outcome.durable { continue; }`) instead of
            // claiming the send site is reached; otherwise attach the outbound call site.
            let mut guard_report: Option<memorycastle::code::CallGuardReport> = None;
            let inspect = if is_location_q || asks_failure {
                inspect.map(|ins| {
                    let target_sym = ins.split(" at ").next().unwrap_or(&ins);
                    let target_path = ins.split(" at ").nth(1).and_then(|r| r.split(':').next()).unwrap_or("");
                    if asks_failure {
                        if let Some(gr) = memorycastle::code::analyze_outbound_guards_for_query(&ctx.conn, pid, root.as_deref(), target_path, target_sym, outcome_kind, &task) {
                            let summary = gr.summary.clone();
                            guard_report = Some(gr);
                            format!("{ins} | {summary}")
                        } else {
                            format!("{ins} | failure-path reachability unverified (no local guard/call analysis available)")
                        }
                    } else if let Some(handoff) = memorycastle::code::resolve_outbound_handoff(&ctx.conn, pid, root.as_deref(), target_path, target_sym, &task) {
                        format!("{ins} -> {handoff}")
                    } else if let Some(site) = memorycastle::code::outbound_call_site(&ctx.conn, pid, target_path, target_sym) {
                        format!("{ins} -> {site}")
                    } else {
                        ins
                    }
                })
            } else if !wants_test_artifact {
                inspect.map(|ins| {
                    let target_sym = ins.split(" at ").next().unwrap_or(&ins);
                    let target_path = ins.split(" at ").nth(1).and_then(|r| r.split(':').next()).unwrap_or("");
                    if let Some(note) = memorycastle::code::broader_caller_callee_note(&ctx.conn, pid, target_path, target_sym, &task) {
                        format!("{ins} -> {note}")
                    } else {
                        ins
                    }
                })
            } else {
                inspect
            };
            // PR 3: Evidence-graded reverse-call verification plan starting from the
            // exact resolved `inspect` target (with assertion scan & explicit coverage gap).
            // For pure location or failure-outcome questions, omit VERIFY unless the user
            // explicitly asks about tests/coverage/preservation.
            let mut verify_plan: Option<memorycastle::code::VerificationPlan> = None;
            if (is_location_q || asks_failure) && !asks_coverage {
                test_line = None;
            } else if !wants_metric && !exp.abstained {
                if let Some(ins) = &inspect {
                    let target_sym = ins.split(" at ").next().unwrap_or(ins);
                    let target_path = ins
                        .split(" at ")
                        .nth(1)
                        .and_then(|r| r.split(':').next())
                        .unwrap_or("");
                    if let Ok(vp) = memorycastle::code::verify_tests_for(
                        &ctx.conn,
                        pid,
                        root.as_deref(),
                        target_sym,
                        target_path,
                        &task,
                        2,
                    ) {
                        if !vp.tests.is_empty() {
                            let target_short = target_sym.rsplit("::").next().unwrap_or(target_sym);
                            let formatted: Vec<String> = vp
                                .tests
                                .iter()
                                .filter(|te| !(wants_test_artifact && te.test_name == target_short && te.path == target_path))
                                .map(|te| {
                                    let loc = if te.line > 0 { format!("{}:{}", te.path, te.line) } else { te.path.clone() };
                                    format!("{loc} ({}) [{}, {}]", te.test_name, te.grade, te.run_status)
                                })
                                .collect();
                            test_line = if formatted.is_empty() { None } else { Some(formatted.join(", ")) };
                        } else if test_line.is_none() && !wants_test_artifact {
                            test_line = vp.coverage_gap.clone();
                        }
                        verify_plan = Some(vp);
                    }
                }
            }
            // When code search abstained on a missing hard platform anchor (e.g. `wasm`),
            // suppress unrelated journal notes (e.g. a Typst timing benchmark) so only
            // notes actually discussing that missing anchor appear as `LEAD`.
            let missing_hard_anchors: Vec<String> = exp
                .explain
                .as_ref()
                .map(|e| {
                    e.unsupported_concepts
                        .iter()
                        .filter(|c| memorycastle::code::is_hard_platform_anchor(c))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if exp.abstained && !missing_hard_anchors.is_empty() && best_note.is_some() {
                let note_hay = format!(
                    "{} {} {}",
                    best_note.as_ref().map(|c| c.title.as_str()).unwrap_or(""),
                    best_note.as_ref().and_then(|c| c.decision.as_deref()).unwrap_or(""),
                    best_note.as_ref().map(|c| c.meta.invariant.as_str()).unwrap_or("")
                )
                .to_ascii_lowercase();
                let mentions_anchor = missing_hard_anchors.iter().any(|a| {
                    note_hay.contains(a) || (a == "wasm" && note_hay.contains("webassembly"))
                });
                if !mentions_anchor {
                    keep_line = None;
                    source_id = None;
                    best_note = None;
                    missing_files_lead.clear();
                }
            }
            // When a journal override was rejected because the note describes a different
            // action (e.g. `startTransfer` vs `is_rush_transfer_in_progress`), omit the
            // unrelated KEEP note unless it actually mentions the selected source target.
            if override_reason.is_some_and(|r| r.starts_with("action_mismatch")) && best_note.is_some() {
                let pre_short = exp.nodes.first().map(|n| n.name.rsplit("::").next().unwrap_or(&n.name)).unwrap_or("");
                let note_hay = format!(
                    "{} {} {}",
                    best_note.as_ref().map(|c| c.title.as_str()).unwrap_or(""),
                    best_note.as_ref().and_then(|c| c.decision.as_deref()).unwrap_or(""),
                    best_note.as_ref().map(|c| c.meta.invariant.as_str()).unwrap_or("")
                )
                .to_ascii_lowercase();
                if pre_short.is_empty() || !note_hay.contains(&pre_short.to_ascii_lowercase()) {
                    keep_line = None;
                    source_id = None;
                    best_note = None;
                    missing_files_lead.clear();
                }
            }
            let abstain_msg = if exp.abstained && best_note.is_none() && inspect.is_none() {
                exp.explain.as_ref().map(|e| e.stop_reason.clone())
            } else {
                None
            };
            let next = if let Some(ref msg) = abstain_msg {
                format!("abstained ({msg}); verify repository scope or supply concrete domain symbols")
            } else if keep_line.is_none() && inspect.is_none() {
                "run `memcastle explore <subsystem>` with narrower code terms".to_string()
            } else if let Some(sid) = &source_id {
                let has_real_test = test_line.as_deref().is_some_and(|t| !t.starts_with("coverage unknown"));
                if has_real_test {
                    format!("run `memcastle show {sid}` for full evidence and verify the test above before editing")
                } else {
                    format!("run `memcastle show {sid}` for full evidence before editing")
                }
            } else {
                "no journal decision found; inspect the code span above and record a decision if behavior changes".to_string()
            };

            if cli.profile {
                eprintln!(
                    "profile: brief refresh_ms={refresh_ms:.1} query_ms={:.1} total_ms={:.1} hits={} explore_nodes={}",
                    t_q.elapsed().as_secs_f64() * 1000.0,
                    t_total.elapsed().as_secs_f64() * 1000.0,
                    usize::from(best_note.is_some()),
                    exp.nodes.len()
                );
            }
            let out_explain = explain.then(|| exp.explain.clone()).flatten();
            if cli.json {
                let mut obj = serde_json::json!({
                    "task": task,
                    "keep": keep_line.as_ref().map(|(l, t)| serde_json::json!({"label": l, "text": t})),
                    "source": source_id,
                    "inspect": inspect,
                    "verify": test_line,
                    "measured": measured_line,
                    "conflicts": conflicts,
                    "abstained": abstain_msg.is_some(),
                    "next": next,
                });
                if !missing_files_lead.is_empty() {
                    obj.as_object_mut().unwrap().insert("missing_files".into(), serde_json::to_value(&missing_files_lead)?);
                }
                if !exp.alternatives.is_empty() {
                    obj.as_object_mut().unwrap().insert("alternatives".into(), serde_json::to_value(&exp.alternatives)?);
                }
                if let Some(ex) = &out_explain {
                    obj.as_object_mut().unwrap().insert("explain".into(), serde_json::to_value(ex)?);
                }
                if explain {
                    let pre_j = exp.nodes.first().map(|n| format!("{} ({}:{})", n.name, n.path, n.line)).unwrap_or_else(|| "none".to_string());
                    let post_j = inspect.as_deref().map(|i| i.split(" | ").next().unwrap_or(i).split(" -> ").next().unwrap_or(i)).unwrap_or("none");
                    let j_override = best_note.is_some() && exp.nodes.first().is_some_and(|n| !post_j.starts_with(&n.name));
                    let prop_s = proposed_override.as_deref().unwrap_or("none");
                    let why_s = override_reason.unwrap_or("none");
                    obj.as_object_mut().unwrap().insert("candidate_trace".into(), serde_json::json!({
                        "pre_journal_top": pre_j,
                        "proposed_override": prop_s,
                        "journal_override": j_override,
                        "override_reason": why_s,
                        "final": post_j,
                    }));
                    if let Some(vp) = &verify_plan {
                        obj.as_object_mut().unwrap().insert("verify_plan".into(), serde_json::to_value(vp)?);
                    }
                    if let Some(gr) = &guard_report {
                        obj.as_object_mut().unwrap().insert("guard_report".into(), serde_json::to_value(gr)?);
                    }
                }
                println!("{}", obj);
            } else {
                if let Some((label, text)) = &keep_line {
                    let tag = source_id.as_ref().map(|s| format!("  [SOURCE {s}]")).unwrap_or_default();
                    if exp.abstained && !missing_files_lead.is_empty() {
                        println!("LEAD {text} (missing implementation file(s): {}){tag}", missing_files_lead.join(", "));
                    } else {
                        println!("{label} {text}{tag}");
                    }
                }
                if !exp.abstained && !missing_files_lead.is_empty() {
                    println!("MISSING_SOURCE {}", missing_files_lead.join(", "));
                }
                if exp.alternatives.len() > 1 {
                    println!("AMBIGUOUS {}", exp.alternatives.join(", "));
                }
                for c in &conflicts {
                    println!("CONFLICT {} declares contradicts: {}", c.source_id, c.contradicts);
                }
                if let Some(ins) = &inspect {
                    println!("INSPECT {ins}");
                }
                if let Some(t) = &test_line {
                    println!("VERIFY {t}");
                }
                if let Some(m) = &measured_line {
                    println!("MEASURED {m}");
                }
                println!("NEXT {next}");
                if let Some(ex) = &out_explain {
                    println!("EXPLAIN stop={}", ex.stop_reason);
                    if !ex.scope_constraints.is_empty() {
                        println!("  scopes: {}", ex.scope_constraints.join(", "));
                    }
                    if !ex.matched_concepts.is_empty() {
                        println!("  matched: {}", ex.matched_concepts.join(", "));
                    }
                    if !ex.unsupported_concepts.is_empty() {
                        println!("  unsupported: {}", ex.unsupported_concepts.join(", "));
                    }
                    if !ex.supporting_edges.is_empty() {
                        println!("  edges: {}", ex.supporting_edges.join("; "));
                    }
                    if !ex.missing_stages.is_empty() {
                        println!("  missing_stages: {}", ex.missing_stages.join(", "));
                    }
                    if !ex.rejected_alternatives.is_empty() {
                        println!("  rejected: {}", ex.rejected_alternatives.join("; "));
                    }
                    if !ex.sem_deltas.is_empty() {
                        println!("  sem_deltas: {}", ex.sem_deltas.join("; "));
                    }
                }
                if explain {
                    let pre_j = exp.nodes.first().map(|n| format!("{} ({}:{})", n.name, n.path, n.line)).unwrap_or_else(|| "none".to_string());
                    let post_j = inspect.as_deref().map(|i| i.split(" | ").next().unwrap_or(i).split(" -> ").next().unwrap_or(i)).unwrap_or("none");
                    let j_override = best_note.is_some() && exp.nodes.first().is_some_and(|n| !post_j.starts_with(&n.name));
                    let prop_s = proposed_override.as_deref().unwrap_or("none");
                    let why_s = override_reason.unwrap_or("none");
                    println!("  candidate_trace: pre_journal_top={pre_j} proposed_override={prop_s} journal_override={j_override} override_reason={why_s} final={post_j}");
                    if let Some(vp) = &verify_plan {
                        for te in &vp.tests {
                            let al = te.assertion_loc.as_deref().unwrap_or("none");
                            println!("  verify_evidence: {} [{} / {}] path={} assert={al}", te.test_name, te.grade, te.run_status, te.call_path.join(" -> "));
                        }
                        if !vp.uncovered_guarantees.is_empty() {
                            println!("  uncovered_guarantees: {}", vp.uncovered_guarantees.join(", "));
                        }
                        if let Some(gap) = &vp.coverage_gap {
                            println!("  coverage_gap: {gap}");
                        }
                    }
                }
            }
        }
        Cmd::Impact { diff: _, base, compact } => {
            let pid = ctx.require_project()?.id;
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()).ok_or("not in a git repository")?;
            memorycastle::code::refresh(&mut ctx.conn, pid, &root)?;
            let mut args = vec!["diff", "-U0"];
            if let Some(ref b) = base {
                args.push(b.as_str());
            } else {
                args.push("HEAD");
            }
            let output = std::process::Command::new("git")
                .args(&args)
                .current_dir(&root)
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let mut changes: Vec<(String, Vec<u32>)> = Vec::new();
            let mut cur_file: Option<String> = None;
            for line in stdout.lines() {
                if let Some(p) = line.strip_prefix("+++ b/") {
                    cur_file = Some(p.trim().to_string());
                    if !changes.iter().any(|(f, _)| f == p.trim()) {
                        changes.push((p.trim().to_string(), Vec::new()));
                    }
                } else if line.starts_with("@@ ") {
                    if let Some(cf) = &cur_file {
                        // Format: @@ -a,b +c,d @@
                        if let Some(plus) = line.split_whitespace().find(|t| t.starts_with('+')) {
                            let start_s = plus.trim_start_matches('+').split(',').next().unwrap_or("");
                            if let Ok(ln) = start_s.parse::<u32>() {
                                if let Some((_, lines)) = changes.iter_mut().find(|(f, _)| f == cf) {
                                    lines.push(ln.max(1));
                                }
                            }
                        }
                    }
                }
            }
            if changes.is_empty() {
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&store::ImpactReport::default())?);
                } else {
                    println!("no diff changes detected");
                }
                return Ok(());
            }
            graph::ensure_links(&mut ctx.conn, pid)?;
            let report = store::impact_for_changes(&ctx.conn, pid, &changes)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("FILES {}", report.files.join(", "));
                if !report.affected_defs.is_empty() {
                    if compact && report.affected_defs.len() > 5 {
                        println!("DEFS {}, +{} more", report.affected_defs[..5].join(", "), report.affected_defs.len() - 5);
                    } else {
                        println!("DEFS {}", report.affected_defs.join(", "));
                    }
                }
                for (src, inv) in &report.invariants {
                    println!("INVARIANT {inv}  [SOURCE {src}]");
                }
                for (src, rej) in &report.rejected {
                    println!("REJECTED {rej}  [SOURCE {src}]");
                }
                if !report.tests.is_empty() {
                    println!("TESTS {}", report.tests.join(", "));
                }
                if report.notes.is_empty() {
                    println!("NOTES none linked to changed files/definitions");
                } else if compact {
                    let shown = report.notes.len().min(3);
                    for n in report.notes.iter().take(shown) {
                        let st = if n.status.is_empty() { String::new() } else { format!(" ({})", n.status) };
                        println!("NOTE {}{st}  {}", n.source_id, n.title);
                    }
                    if report.notes.len() > shown {
                        println!("+{} more notes omitted (omit --compact for full list)", report.notes.len() - shown);
                    }
                } else {
                    for n in &report.notes {
                        let st = if n.status.is_empty() { String::new() } else { format!(" ({})", n.status) };
                        println!("NOTE {}{st}  {}", n.source_id, n.title);
                    }
                }
            }
        }
        Cmd::State { subsystem } => {
            let pid = ctx.require_project()?.id;
            let st = store::subsystem_state(&ctx.conn, pid, &subsystem)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                println!("STATE {}  (matched by {})", st.subsystem, st.matched_by);
                let show_group = |label: &str, items: &[store::StateEntry]| {
                    if !items.is_empty() {
                        println!("\n{label}");
                        for e in items {
                            let tag = if e.status.is_empty() { String::new() } else { format!(" [{}]", e.status) };
                            println!("  - {}{tag}  {}", e.summary, format!("(SOURCE {})", e.source_id));
                        }
                    }
                };
                show_group("ACTIVE", &st.active);
                show_group("PROPOSED", &st.proposed);
                show_group("REJECTED / ABANDONED", &st.rejected);
                show_group("SUPERSEDED", &st.superseded);
                if !st.measurements.is_empty() {
                    println!("\nMEASUREMENTS");
                    for (src, m) in &st.measurements {
                        println!("  - {m}  (SOURCE {src})");
                    }
                }
                if !st.open_items.is_empty() {
                    println!("\nOPEN");
                    for (src, o) in &st.open_items {
                        println!("  - {o}  (SOURCE {src})");
                    }
                }
                let conflicts = store::detect_conflicts(&ctx.conn, pid, Some(&subsystem))?;
                if !conflicts.is_empty() {
                    println!("\nCONFLICTS");
                    for c in &conflicts {
                        println!("  - {} contradicts {}  ({})", c.source_id, c.contradicts, c.path);
                    }
                }
                if st.active.is_empty() && st.proposed.is_empty() && st.rejected.is_empty() && st.superseded.is_empty() {
                    println!("no notes matched subsystem '{subsystem}'");
                }
            }
        }
        Cmd::Flow { value, in_file, limit } => {
            let pid = ctx.require_project()?.id;
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()).ok_or("not in a git repository")?;
            memorycastle::code::refresh(&mut ctx.conn, pid, &root)?;
            let events = memorycastle::code::ownership_flow(&ctx.conn, pid, &root, &value, in_file.as_deref(), limit)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&events)?);
            } else if events.is_empty() {
                println!("no ownership/cost events found for '{value}' (static scan)");
            } else {
                println!("FLOW {value} ({} static events; hypotheses until measured)", events.len());
                for ev in &events {
                    println!("  {}:{}  [{}] {}  — {}", ev.path, ev.line, ev.kind, ev.snippet, ev.note);
                }
            }
        }
        Cmd::Clusters { cpm, gamma } => {
            let pid = ctx.require_project()?.id;
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf());
            if let Some(ref r) = root {
                memorycastle::code::refresh(&mut ctx.conn, pid, r)?;
            }
            if cpm {
                let edges = memorycastle::code::resolve_call_edges_map_at(&ctx.conn, pid, root.as_deref())?;
                let mut f_to_id: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
                let mut id_to_f: Vec<String> = Vec::new();
                let mut intern = |f: String| -> u32 {
                    if let Some(&id) = f_to_id.get(&f) { return id; }
                    let id = id_to_f.len() as u32;
                    f_to_id.insert(f.clone(), id);
                    id_to_f.push(f);
                    id
                };
                let mut wmap: std::collections::BTreeMap<(u32, u32), f64> = std::collections::BTreeMap::new();
                for (src, _caller, _cl, dst, _callee, _dl) in edges {
                    let a = intern(src);
                    let b = intern(dst);
                    if a != b {
                        let key = if a < b { (a, b) } else { (b, a) };
                        *wmap.entry(key).or_insert(0.0) += 1.0;
                    }
                }
                let undir: Vec<(u32, u32, f64)> = wmap.into_iter().map(|((a, b), w)| (a, b, w)).collect();
                let (comm, score) = memorycastle::graph_math::detect_communities_cpm(id_to_f.len(), &undir, gamma, 42, 20);
                let mut groups: std::collections::BTreeMap<u32, Vec<String>> = std::collections::BTreeMap::new();
                for (i, &c) in comm.iter().enumerate() {
                    groups.entry(c).or_default().push(id_to_f[i].clone());
                }
                let mut out: Vec<(u32, Vec<String>)> = groups.into_iter().filter(|(_, v)| v.len() >= 2).collect();
                out.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
                if cli.profile {
                    eprintln!("profile: clusters mode=cpm gamma={gamma} score={score:.2} files={} communities={}", id_to_f.len(), out.len());
                }
                if cli.json {
                    let items: Vec<_> = out.iter().map(|(cid, files)| serde_json::json!({"id": cid, "size": files.len(), "files": files})).collect();
                    println!("{}", serde_json::to_string_pretty(&serde_json::json!({"method": "cpm", "gamma": gamma, "cpm_score": score, "communities": items}))?);
                } else {
                    println!("CPM COMMUNITIES (gamma={gamma}, score={score:.2}, {} groups with >=2 files)", out.len());
                    for (cid, files) in out.iter().take(15) {
                        let sample: Vec<&str> = files.iter().take(3).map(|s| s.as_str()).collect();
                        println!("  cpm:{cid}  files={}  {}", files.len(), sample.join(", "));
                    }
                }
                return Ok(());
            }
            let cls = memorycastle::code::clusters(&ctx.conn, pid)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&cls)?);
            } else if cls.is_empty() {
                println!("no indexed files found for clustering");
            } else {
                for c in &cls {
                    let hubs = if c.hubs.is_empty() { String::new() } else { format!("  hubs: {}", c.hubs.join(", ")) };
                    println!("{}  files={} defs={} internal={} out={} in={}{hubs}", c.id, c.files, c.defs, c.internal_calls, c.outgoing_calls, c.incoming_calls);
                }
            }
        }
        Cmd::Links { target, at, context, once, all, for_task, task, compact, depth } => {
            let t_links = std::time::Instant::now();
            let pid = ctx.require_project()?.id;
            // A line inside a file: the enclosing definition is the unit the
            // agent is editing, so notes about it come first and the file's
            // own notes are shown only when the symbol has none.
            let mut target = target;
            // The definition the line sits in, in this file only; when it is
            // wider than `SPAN_WIDE` the innermost block holding the line is
            // the span to read, and the `at:` line says so.
            let mut at_def: Option<memorycastle::code::Def> = None;
            let mut at_line = String::new();
            if let (Some(line), true) = (at, target.contains('/') || target.contains('.')) {
                let root = ctx.repo.as_ref().map(|r| r.root.clone());
                if let Some(r) = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()) {
                    memorycastle::code::refresh(&mut ctx.conn, pid, &r)?;
                }
                if let Some(d) = memorycastle::code::def_enclosing(&ctx.conn, pid, &target, line)? {
                    let width = d.end.saturating_sub(d.line) + 1;
                    let narrowed = root.as_ref().and_then(|r| memorycastle::code::narrow_span(r, &d, line));
                    at_line = match &narrowed {
                        Some((h, a, b)) => {
                            store::record_span(&ctx.conn, pid, &d.path, *a, *b, 0)?;
                            format!("at: {} ({}) {}:{}-{} holds line {line}, {width} lines, too wide: read {}:{}-{}  {}", d.name, d.kind, d.path, d.line, d.end, d.path, a, b, h)
                        }
                        None if width > memorycastle::limits::SPAN_WIDE => {
                            let (a, b) = (line.saturating_sub(20).max(d.line), (line + 20).min(d.end));
                            store::record_span(&ctx.conn, pid, &d.path, a, b, 0)?;
                            format!("at: {} ({}) {}:{}-{} holds line {line}, {width} lines, too wide: read {}:{}-{}", d.name, d.kind, d.path, d.line, d.end, d.path, a, b)
                        }
                        None => {
                            store::record_span(&ctx.conn, pid, &d.path, d.line, d.end, 0)?;
                            format!("at: {} ({}) {}:{}-{} holds line {line}", d.name, d.kind, d.path, d.line, d.end)
                        }
                    };
                    graph::ensure_links(&mut ctx.conn, pid)?;
                    if !graph::notes_for_def(&ctx.conn, pid, &d)?.is_empty() {
                        target = d.name.clone();
                    }
                    at_def = Some(d);
                } else {
                    // Outside every definition: say so, and name the
                    // neighbours, so the answer is never notes alone.
                    let (before, after) = memorycastle::code::defs_beside(&ctx.conn, pid, &target, line)?;
                    let side = |d: &memorycastle::code::Def| format!("{} ({}) {}:{}-{}", d.name, d.kind, d.path, d.line, d.end);
                    let near: Vec<String> = [before.as_ref().map(|d| format!("before: {}", side(d))), after.as_ref().map(|d| format!("after: {}", side(d)))].into_iter().flatten().collect();
                    if !near.is_empty() {
                        at_line = format!("at: line {line} is outside every definition; {}", near.join(", "));
                    }
                }
            }
            // Track lookups by session; `--once` suppresses unchanged notes
            // using content fingerprints, while reissuing any note whose
            // content changed since it was last delivered.
            let sid = store::current_session(&ctx.conn, pid)?;
            let target_key = sid.as_ref().map(|s| format!("links:{s}:{target}"));
            let target_seen_before = match &target_key {
                Some(k) => memorycastle::db::meta_get(&ctx.conn, k)?.is_some(),
                None => false,
            };
            if let Some(k) = &target_key {
                if !memorycastle::db::is_readonly(&ctx.conn) {
                    memorycastle::db::meta_set(&ctx.conn, k, "1")?;
                }
            }
            graph::ensure_links(&mut ctx.conn, pid)?;
            let root = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf());
            if let Some(ref r) = root {
                memorycastle::code::refresh(&mut ctx.conn, pid, r)?;
            }
            let kind = if target.ends_with(".md") && target.contains('/') { graph::Kind::Note } else if memorycastle::code::is_file_target(&ctx.conn, pid, &target)? { graph::Kind::File } else { graph::Kind::Symbol };
            // A qualified name (`render::search`) is one definition: its
            // notes, not every note naming some `search` (22 notes, 5.5 KB,
            // for a question about five call sites).
            let qualified = kind == graph::Kind::Symbol && (target.contains("::") || target.contains('.'));
            let qdefs = if qualified && at_def.is_none() { memorycastle::code::defs_named(&ctx.conn, pid, &target)? } else { Vec::new() };
            let mut notes = match &at_def {
                Some(d) if kind == graph::Kind::Symbol => graph::notes_for_def(&ctx.conn, pid, d)?,
                _ if !qdefs.is_empty() => {
                    let mut v: Vec<graph::NoteRef> = Vec::new();
                    for d in &qdefs {
                        for n in graph::notes_for_def(&ctx.conn, pid, d)? {
                            if !v.iter().any(|o| o.id == n.id) {
                                v.push(n);
                            }
                        }
                    }
                    v
                }
                _ => graph::notes_for(&ctx.conn, pid, kind, &target)?,
            };
            if notes.is_empty() && kind == graph::Kind::File {
                notes = graph::notes_for(&ctx.conn, pid, graph::Kind::Symbol, &target)?;
            }
            let mut notes = graph::with_successors(&ctx.conn, pid, notes)?;
            // The line is in a definition no note names: the file's notes
            // about its call neighbours come first, not merely the newest.
            // A note that names no neighbour is about some other part of
            // the file: its title stays, its Decision line would be noise.
            let mut decisions = memorycastle::limits::LINKS_DECISIONS;
            if let (Some(d), graph::Kind::File) = (&at_def, kind) {
                let names = memorycastle::code::neighbours(&ctx.conn, pid, d)?;
                decisions = decisions.min(graph::rank_by_neighbours(&ctx.conn, pid, &mut notes, &names)?);
            }
            let defs = match &at_def {
                Some(d) if kind == graph::Kind::Symbol => vec![d.clone()],
                _ if kind == graph::Kind::Symbol => memorycastle::code::defs_named(&ctx.conn, pid, &target)?,
                _ => Vec::new(),
            };
            // A lookup is what the edit gate asks for: the files it answered
            // about need no gate this session.
            let mut looked: Vec<String> = match (&at_def, kind) {
                (Some(d), _) => vec![d.path.clone()],
                (None, graph::Kind::File) => memorycastle::code::paths_ending_with(&ctx.conn, pid, &target)?,
                (None, graph::Kind::Symbol) => defs.iter().map(|d| d.path.clone()).collect(),
                _ => Vec::new(),
            };
            // A file the code index does not hold (`combined3.toml`, a
            // script) is still a file the agent looked up: without it the
            // next write to it was gated as never looked at.
            if looked.is_empty() && kind == graph::Kind::File {
                if let Some(rel) = ctx.repo.as_ref().and_then(|r| repo_relative(&r.root, &target)) {
                    looked.push(rel);
                }
            }
            memorycastle::gate::mark(&ctx.conn, pid, &looked)?;
            memorycastle::gate::mark_lookup(&ctx.conn, pid, &looked)?;
            // With no note, the code index still answers: what the file
            // defines and who uses it, or the definition the line sits in.
            let facts: Vec<String> = if notes.is_empty() && kind == graph::Kind::File {
                let mut f = memorycastle::code::file_facts(&ctx.conn, pid, &target, all)?;
                if !at_line.is_empty() {
                    f.insert(0, at_line.clone());
                }
                f
            } else {
                Vec::new()
            };
            // With notes, what the file defines still answers "where is X in
            // here" without a grep: the first fact line only.
            let defines_line = if !notes.is_empty() && kind == graph::Kind::File && at_def.is_none() {
                memorycastle::code::file_facts(&ctx.conn, pid, &target, all)?.into_iter().find(|f| f.starts_with("defines:"))
            } else {
                None
            };
            // `--for <task>`: the judge keeps the notes that matter for the
            // task, best first; the code facts are never judged. Superseded
            // notes are left out (their successors are in the list).
            // From the edit gate (`gate::check`), the edit too: the judge also
            // asks whether it brings back what each note rejected.
            let judge_edit = memorycastle::judge::edit_from_env();
            let mut judged: std::collections::HashMap<i64, f32> = std::collections::HashMap::new();
            let mut judged_rejected: std::collections::HashMap<i64, f32> = std::collections::HashMap::new();
            let mut judged_reverses: std::collections::HashSet<i64> = std::collections::HashSet::new();
            let mut judge_model: Option<(String, usize)> = None;
            if let Some(task) = for_task.as_deref() {
                let cand: Vec<graph::NoteRef> = notes.iter().filter(|n| n.superseded_by.is_none()).take(memorycastle::limits::JUDGE_NOTES).cloned().collect();
                if !cand.is_empty() {
                    let mut texts = Vec::with_capacity(cand.len());
                    for n in &cand {
                        texts.push((n.path.clone(), ctx.conn.query_row("SELECT content FROM notes WHERE id = ?1", [n.id], |r| r.get::<_, String>(0))?));
                    }
                    match memorycastle::judge::score(&target, task, &texts, judge_edit.as_ref()) {
                        Ok(v) => {
                            // Once per session: this is a network call with the notes' text.
                            let sid = store::current_session(&ctx.conn, pid)?.unwrap_or_default();
                            let key = format!("judge_notice:{sid}");
                            if memorycastle::db::meta_get(&ctx.conn, &key)?.is_none() {
                                eprintln!("memorycastle: judge: the task and {} notes' text sent to api.typesafe.ai ({})", cand.len(), v.model);
                                memorycastle::db::meta_set(&ctx.conn, &key, "1")?;
                            }
                            // A note the edit may contradict prints whatever its score.
                            let rej = |i: usize| v.rejected.get(i).copied().unwrap_or(0.0);
                            let cut = if judge_edit.is_some() { memorycastle::limits::JUDGE_GATE_CUT } else { memorycastle::limits::JUDGE_CUT };
                            let mut kept: Vec<(f32, usize)> = v
                                .scores
                                .iter()
                                .copied()
                                .enumerate()
                                .filter(|&(i, s)| s >= cut || rej(i) >= memorycastle::limits::JUDGE_REJECTED)
                                .map(|(i, s)| (s, i))
                                .collect();
                            kept.sort_by(|a, b| rej(b.1).ge(&memorycastle::limits::JUDGE_REJECTED).cmp(&rej(a.1).ge(&memorycastle::limits::JUDGE_REJECTED)).then(b.0.total_cmp(&a.0)).then(a.1.cmp(&b.1)));
                            judged = kept.iter().map(|&(s, i)| (cand[i].id, s)).collect();
                            judged_rejected = kept.iter().filter(|&&(_, i)| rej(i) >= memorycastle::limits::JUDGE_REJECTED).map(|&(_, i)| (cand[i].id, rej(i))).collect();
                            judged_reverses = kept.iter().filter(|&&(_, i)| v.reverses.get(i).copied().unwrap_or(0.0) >= memorycastle::limits::JUDGE_REVERSES).map(|&(_, i)| cand[i].id).collect();
                            notes = kept.iter().map(|&(_, i)| cand[i].clone()).collect();
                            decisions = notes.len();
                            judge_model = Some((v.model, cand.len()));
                        }
                        Err(e) => eprintln!("memorycastle: {e}; notes listed without the judge"),
                    }
                }
            }
            // `--task` (or `--for` when the judge did not answer): a local search
            // of the task orders the notes, and notes it ranks under its floor
            // are left out. On 36 labelled edits the first note listed was
            // relevant 12 to 20 of 30 times, precision 23% to 35%
            // (2026-10-27-local-stand-ins-for-jev.md).
            let mut task_left_out = None;
            if let (None, Some(t)) = (&judge_model, task.as_deref().or(for_task.as_deref())) {
                if !notes.is_empty() {
                    let (hits, _) = ctx.search(t, &ScopeFlags::default(), &SearchOptions { k: memorycastle::limits::TASK_RANK_K, mode: Mode::Auto, working: Vec::new() })?;
                    // A hit on a superseded note counts for the note that replaced it.
                    let mut conf: std::collections::HashMap<String, f32> = std::collections::HashMap::new();
                    for h in &hits {
                        for p in std::iter::once(h.path.clone()).chain(h.superseded_by.clone()) {
                            let c = conf.entry(p).or_insert(0.0);
                            *c = c.max(h.trace.confidence);
                        }
                    }
                    let before = notes.len();
                    let mut ranked: Vec<(f32, graph::NoteRef)> = notes.iter().filter(|n| n.superseded_by.is_none()).filter_map(|n| conf.get(&n.path).map(|&c| (c, n.clone()))).collect();
                    // Nothing matched (a prompt like "yes, do it" matches no
                    // note): the file's notes as a plain lookup lists them.
                    // "No note matches the task" alone blocked the edit gate
                    // with nothing to read (2026-10-27-gate-and-search-field-fixes.md).
                    if !ranked.is_empty() {
                        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
                        notes = ranked.into_iter().map(|(_, n)| n).collect();
                        decisions = decisions.min(notes.len());
                        task_left_out = Some(before - notes.len());
                    }
                }
            }
            let transitive = if depth > 1 {
                let seeds: Vec<String> = if defs.is_empty() {
                    vec![target.clone()]
                } else {
                    defs.iter().map(|d| d.name.clone()).collect()
                };
                Some(memorycastle::code::transitive_calls_bounded(&ctx.conn, pid, &seeds, depth, 16)?)
            } else {
                None
            };
            if cli.json && compact {
                let root = ctx.repo.as_ref().map(|r| r.root.clone());
                let read_ref = defs.first().map(|d| {
                    let span = root.as_ref().and_then(|r| memorycastle::code::current_span(&ctx.conn, pid, r, d).ok().flatten());
                    match span {
                        Some((a, b)) if b > a => format!("{}:{a}-{b} → {}", d.path, d.name),
                        Some((a, _)) => format!("{}:{a} → {}", d.path, d.name),
                        None => format!("{} → {}", d.path, d.name),
                    }
                });
                let cap = if kind == graph::Kind::File && judge_model.is_none() { memorycastle::limits::LINKS_NOTES } else { notes.len() };
                let mut items = Vec::new();
                for n in notes.iter().take(cap) {
                    let meta = store::note_meta(&ctx.conn, n.id)?;
                    let keep_text = if !meta.invariant.is_empty() {
                        meta.invariant.clone()
                    } else if let Some(d) = store::decision_sentence(&ctx.conn, n.id)? {
                        d
                    } else {
                        n.title.clone()
                    };
                    let mut obj = serde_json::Map::new();
                    obj.insert("source".into(), serde_json::json!(store::source_id_for(&meta.slug, &n.path)));
                    obj.insert("keep".into(), serde_json::json!(keep_text));
                    if !meta.status.is_empty() { obj.insert("status".into(), serde_json::json!(meta.status)); }
                    if let Some(sup) = &n.superseded_by { obj.insert("superseded_by".into(), serde_json::json!(sup)); }
                    if let Some(r) = &read_ref { obj.insert("read".into(), serde_json::json!(r)); }
                    if !meta.tests.is_empty() { obj.insert("tests".into(), serde_json::json!(meta.tests)); }
                    items.push(serde_json::Value::Object(obj));
                }
                let mut out_obj = serde_json::json!({"items": items});
                if notes.len() > cap {
                    out_obj.as_object_mut().unwrap().insert("omitted".into(), serde_json::json!(notes.len() - cap));
                }
                if let Some(tr) = &transitive {
                    let m = out_obj.as_object_mut().unwrap();
                    m.insert("transitive".into(), serde_json::to_value(&tr.hops)?);
                    m.insert("transitive_omitted".into(), serde_json::json!(tr.omitted));
                }
                println!("{out_obj}");
            } else if cli.json {
                // Callers and callees per definition, every one with its score.
                let mut calls = Vec::with_capacity(defs.len());
                for d in &defs {
                    let callers: Vec<_> = memorycastle::code::callers_for(&ctx.conn, pid, d)?
                        .into_iter()
                        .map(|(c, f, l, p)| serde_json::json!({"caller": c, "path": f, "line": l, "confidence": (p * 10.0).round() / 10.0}))
                        .collect();
                    let callees: Vec<_> = memorycastle::code::callees_for(&ctx.conn, pid, d)?
                        .into_iter()
                        .map(|(c, p)| serde_json::json!({"callee": c, "confidence": (p * 10.0).round() / 10.0}))
                        .collect();
                    calls.push(serde_json::json!({"path": d.path, "line": d.line, "name": d.name, "callers": callers, "callees": callees}));
                }
                let mut note_json = Vec::with_capacity(notes.len());
                for n in &notes {
                    let meta = store::note_meta(&ctx.conn, n.id)?;
                    let source_id = store::source_id_for(&meta.slug, &n.path);
                    let mut obj = serde_json::to_value(n)?;
                    if let Some(map) = obj.as_object_mut() {
                        map.insert("source_id".into(), serde_json::json!(source_id));
                        map.insert("fingerprint".into(), serde_json::json!(meta.fingerprint));
                        if !meta.scope.is_empty() { map.insert("scope".into(), serde_json::json!(meta.scope)); }
                        if !meta.invariant.is_empty() { map.insert("invariant".into(), serde_json::json!(meta.invariant)); }
                        if !meta.tests.is_empty() { map.insert("tests".into(), serde_json::json!(meta.tests)); }
                        if !meta.evidence.is_empty() { map.insert("evidence".into(), serde_json::json!(meta.evidence)); }
                    }
                    note_json.push(obj);
                }
                let sites = match (ctx.repo.as_ref().map(|r| r.root.clone()), context) {
                    (Some(r), true) => memorycastle::spans::context(&ctx.conn, pid, &r, &defs, true)?,
                    _ => Vec::new(),
                };
                let mut root_obj = serde_json::json!({"notes": note_json, "definitions": defs, "calls": calls, "context": sites, "code": facts});
                if let Some(tr) = &transitive {
                    if let Some(map) = root_obj.as_object_mut() {
                        map.insert("transitive".into(), serde_json::to_value(&tr.hops)?);
                        map.insert("transitive_omitted".into(), serde_json::json!(tr.omitted));
                    }
                }
                println!("{root_obj}");
            } else if compact {
                let root = ctx.repo.as_ref().map(|r| r.root.clone());
                let note_ids: Vec<i64> = notes.iter().map(|n| n.id).collect();
                let fps = store::note_fingerprints(&ctx.conn, &note_ids)?;
                let shown_before = match &sid {
                    Some(s) if once => memorycastle::gate::notes_shown_fingerprints(&ctx.conn, s)?,
                    _ => std::collections::HashMap::new(),
                };
                // With `--once`, suppress completely when this target was
                // already looked up and no linked note changed its fingerprint.
                let any_changed = notes.iter().any(|n| {
                    let cur = fps.get(&n.id).map(String::as_str).unwrap_or("");
                    shown_before.get(&n.id).map(String::as_str) != Some(cur)
                });
                if once && target_seen_before && !any_changed {
                    return Ok(());
                }
                if notes.is_empty() && defs.is_empty() {
                    println!("no notes link to {target}");
                    if let Some(l) = memorycastle::code::nearest_line(&ctx.conn, pid, &target)? {
                        println!("TRY {l}");
                    }
                    return Ok(());
                }
                let read_ref = defs.first().map(|d| {
                    let span = root.as_ref().and_then(|r| memorycastle::code::current_span(&ctx.conn, pid, r, d).ok().flatten());
                    match span {
                        Some((a, b)) if b > a => format!("{}:{a}-{b} → {}", d.path, d.name),
                        Some((a, _)) => format!("{}:{a} → {}", d.path, d.name),
                        None => format!("{} → {}", d.path, d.name),
                    }
                });
                let cap = if kind == graph::Kind::File && judge_model.is_none() { memorycastle::limits::LINKS_NOTES } else { notes.len() };
                let mut delivered = Vec::new();
                let mut blocks = Vec::new();
                for n in notes.iter().take(cap) {
                    let cur_fp = fps.get(&n.id).cloned().unwrap_or_default();
                    if once && shown_before.get(&n.id).map(String::as_str) == Some(cur_fp.as_str()) {
                        continue;
                    }
                    let meta = store::note_meta(&ctx.conn, n.id)?;
                    let label = match meta.status.as_str() {
                        "rejected" => "REJECTED",
                        "abandoned" => "ABANDONED",
                        "superseded" => "SUPERSEDED",
                        _ if n.superseded_by.is_some() => "SUPERSEDED",
                        _ => "KEEP",
                    };
                    let keep_text = if !meta.invariant.is_empty() {
                        meta.invariant.clone()
                    } else if let Some(d) = store::decision_sentence(&ctx.conn, n.id)? {
                        d
                    } else {
                        n.title.clone()
                    };
                    let mut lines = Vec::new();
                    lines.push(format!("{label} {keep_text}"));
                    if let Some(sup) = &n.superseded_by {
                        lines.push(format!("SUPERSEDED_BY {sup}"));
                    } else if !meta.status.is_empty() && meta.status != "rejected" && meta.status != "abandoned" {
                        lines.push(format!("STATUS {}", meta.status));
                    }
                    if let Some(r) = &read_ref {
                        lines.push(format!("READ {r}"));
                    }
                    if !meta.tests.is_empty() {
                        lines.push(format!("TEST {}", meta.tests.join(", ")));
                    }
                    let src_id = store::source_id_for(&meta.slug, &n.path);
                    lines.push(format!("SOURCE {src_id}"));
                    blocks.push(lines.join("\n"));
                    delivered.push((n.id, cur_fp));
                }
                if blocks.is_empty() && !once {
                    if let Some(r) = &read_ref {
                        println!("READ {r}");
                    } else {
                        println!("no notes link to {target}");
                    }
                } else if !blocks.is_empty() {
                    println!("{}", blocks.join("\n\n"));
                }
                if let Some(tr) = &transitive {
                    if !tr.hops.is_empty() {
                        println!("\nTRANSITIVE (call edges only, depth {depth})");
                        for h in &tr.hops {
                            let (src_n, dst_n) = if h.direction == "caller" {
                                (&h.name, &h.via)
                            } else {
                                (&h.via, &h.name)
                            };
                            println!("  hop {} {src_n} --[{}]--> {dst_n}  ({}:{})", h.hop, h.edge_kind, h.path, h.line);
                        }
                        if tr.omitted > 0 {
                            println!("  +{} more omitted", tr.omitted);
                        }
                    }
                }
                if let Some(s) = &sid {
                    memorycastle::gate::mark_notes_shown_fp(&ctx.conn, s, delivered.into_iter())?;
                }
                let shown: Vec<i64> = notes.iter().take(cap).map(|n| n.id).collect();
                store::record_served_notes(&ctx.conn, pid, &shown, "links")?;
                if cli.profile {
                    eprintln!("profile: links mode={} total_ms={:.1} defs={} notes={} depth={depth}", if compact { "compact" } else { "full" }, t_links.elapsed().as_secs_f64() * 1000.0, defs.len(), shown.len());
                }
            } else if notes.is_empty() && defs.is_empty() && judge_model.is_none() && task_left_out.is_none() {
                println!("no notes link to {target}");
                for f in &facts {
                    println!("   {f}");
                }
                if facts.is_empty() {
                    if let Some(l) = memorycastle::code::nearest_line(&ctx.conn, pid, &target)? {
                        println!("   {l}");
                    }
                }
                if !facts.is_empty() {
                    store::record_usage(&ctx.conn, pid, "links", facts.iter().map(|f| f.len() + 4).sum(), 0)?;
                }
            } else {
                let root = ctx.repo.as_ref().map(|r| r.root.clone());
                let mut out = String::new();
                let mut said = (false, false);
                let mut stood = 0usize;
                if !at_line.is_empty() {
                    out.push_str(&at_line);
                    out.push('\n');
                }
                if let Some(l) = &defines_line {
                    out.push_str(l);
                    out.push('\n');
                }
                for d in &defs {
                    let span = match &root {
                        Some(r) => memorycastle::code::current_span(&ctx.conn, pid, r, d)?,
                        None => Some((d.line, d.end)),
                    };
                    let label = memorycastle::code::kind_label(&ctx.conn, pid, d)?;
                    match span {
                        Some((a, b)) if b > a => {
                            out.push_str(&format!("defined: {}:{}-{}  ({label})\n", d.path, a, b));
                            if let Some(blocks) = root.as_ref().and_then(|r| memorycastle::code::wide_blocks(r, &d.path, a, b)) {
                                out.push_str(&blocks);
                                out.push('\n');
                            }
                        }
                        Some((a, _)) => out.push_str(&format!("defined: {}:{}  ({label})\n", d.path, a)),
                        None => out.push_str(&format!("defined: {}  ({label}; moved since the last `graph --code`)\n", d.path)),
                    }
                    if let Some(r) = &root {
                        stood += std::fs::metadata(r.join(&d.path)).map(|m| m.len() as usize).unwrap_or(0).min(memorycastle::limits::USAGE_FILE_CAP);
                    }
                    if let Some((a, b)) = span {
                        store::record_span(&ctx.conn, pid, &d.path, a, b, 0)?;
                    }
                    // Callers per definition, with `--context` too: its
                    // `read:` lines add the call sites, they do not replace
                    // the scored list.
                    let mut calls = memorycastle::code::call_lines(&ctx.conn, pid, d, true, all, root.as_deref())?;
                    if defs.len() > 1 {
                        for l in calls.iter_mut() {
                            let (c, u, k) = memorycastle::code::compact_call_line(l);
                            *l = c;
                            said.0 |= u;
                            said.1 |= k;
                        }
                    }
                    // A table or constant is read, not called: the functions
                    // reading it are its callers' next hop.
                    let used = match &root {
                        Some(r) if d.kind != "fn" && !calls.iter().any(|l| l.starts_with("called by")) => memorycastle::code::used_by_line(&ctx.conn, pid, r, d)?,
                        _ => None,
                    };
                    if let Some(l) = &used {
                        out.push_str(&format!("   {l}\n"));
                    } else if calls.is_empty() {
                        if let Some(l) = memorycastle::code::users_line(&ctx.conn, pid, &d.name, &d.path)? {
                            out.push_str(&format!("   {l}\n"));
                        }
                    }
                    for l in calls {
                        out.push_str(&format!("   {l}\n"));
                    }
                }
                if let Some(d) = defs.first() {
                    for l in memorycastle::code::calls_footer(&d.name, said.0, said.1 && !said.0) {
                        out.push_str(&format!("{l}\n"));
                    }
                }
                // A hub file names dozens of notes: the first few, then a count.
                // Every note only when `--at` narrowed to a definition a note
                // names; a line in one no note names, or outside any, lists
                // the first few like a plain file lookup: 21 notes otherwise.
                let cap = if kind == graph::Kind::File && judge_model.is_none() { memorycastle::limits::LINKS_NOTES } else { notes.len() };
                if let (Some((m, n)), true) = (&judge_model, notes.is_empty()) {
                    out.push_str(&format!("no note bears on this task (judge {m}, {n} notes judged)\n"));
                }
                if let Some(n) = task_left_out.filter(|&n| n > 0) {
                    out.push_str(&format!("{n} notes about {target} that do not match the task left out (links {target} lists them)\n"));
                }
                // A hook's lookup (`--once`) names a note it already printed
                // this session in one line unless its content changed since
                // then (different fingerprint). Compaction clears the record.
                let note_ids: Vec<i64> = notes.iter().take(cap).map(|n| n.id).collect();
                let fps = store::note_fingerprints(&ctx.conn, &note_ids)?;
                let shown_before = match &sid {
                    Some(s) if once => memorycastle::gate::notes_shown_fingerprints(&ctx.conn, s)?,
                    _ => std::collections::HashMap::new(),
                };
                let any_changed = notes.iter().take(cap).any(|n| {
                    let cur = fps.get(&n.id).map(String::as_str).unwrap_or("");
                    shown_before.get(&n.id).map(String::as_str) != Some(cur)
                });
                if once && target_seen_before && !any_changed {
                    return Ok(());
                }
                let mut again = Vec::new();
                let mut i = 0usize;
                for n in notes.iter().take(cap) {
                    let cur_fp = fps.get(&n.id).map(String::as_str).unwrap_or("");
                    if once && shown_before.get(&n.id).map(String::as_str) == Some(cur_fp) {
                        again.push(n.path.rsplit('/').next().unwrap_or(&n.path).to_string());
                        continue;
                    }
                    let sup = n.superseded_by.as_ref().map(|p| format!("  (superseded by {p})")).unwrap_or_default();
                    // A successor (`graph::with_successors`) is the current word
                    // on what the note it replaces decided: always its Decision.
                    let successor = n.via.starts_with("replaces ");
                    let via = if successor { format!("  ({})", n.via) } else if !n.via.is_empty() && n.via != target { format!("  as {}", n.via) } else { String::new() };
                    out.push_str(&format!("{}  {}  {}  ({}){}{}\n", n.path, n.title, fmt_date(n.dated.unwrap_or(n.saved_at)), n.author, sup, via));
                    if let (Some(sc), Some((m, _))) = (judged.get(&n.id), &judge_model) {
                        // The one consideration precise enough to print as the reason.
                        let why = if judged_reverses.contains(&n.id) && !judged_rejected.contains_key(&n.id) { ": the task changes or retries what it decided" } else { "" };
                        out.push_str(&format!("   judge      {sc:.2} for this task ({m}){why}\n"));
                    }
                    if let Some(p) = judged_rejected.get(&n.id) {
                        // The Rejected bullet sharing most words with the task and the
                        // new text (the judge says which note, not which bullet).
                        let body = store::section_body(&ctx.conn, n.id, "Rejected")?.unwrap_or_default();
                        let want: std::collections::HashSet<String> = memorycastle::search::content_words(&format!(
                            "{} {}",
                            for_task.as_deref().unwrap_or(""),
                            judge_edit.as_ref().map(|e| e.new.as_str()).unwrap_or("")
                        ))
                        .into_iter()
                        .collect();
                        let mut bullets: Vec<String> = Vec::new();
                        for l in body.lines() {
                            if l.trim_start().starts_with("- ") || bullets.is_empty() {
                                bullets.push(l.trim().trim_start_matches("- ").to_string());
                            } else if let Some(b) = bullets.last_mut() {
                                b.push(' ');
                                b.push_str(l.trim());
                            }
                        }
                        let line = bullets
                            .iter()
                            .enumerate()
                            .max_by_key(|(i, b)| (memorycastle::search::content_words(b).iter().filter(|w| want.contains(*w)).count(), std::cmp::Reverse(*i)))
                            .map(|(_, b)| b.clone())
                            .unwrap_or_default();
                        let line: String = line.chars().take(memorycastle::limits::TRIP_LINE_CHARS).collect();
                        out.push_str(&format!("   rejected   {p:.2} this edit may bring back what this note ruled out: {line}\n              If the reason no longer holds, say why and supersede the note; otherwise keep it out.\n"));
                    }
                    if (i < decisions || successor) && n.superseded_by.is_none() {
                        if let Some(d) = store::decision_sentence(&ctx.conn, n.id)? {
                            out.push_str(&format!("   decision   {d}\n"));
                        }
                    }
                    if let Some((l, ranges)) = store::lines_field(&ctx.conn, n.id, &target, &n.via)? {
                        out.push_str(&l);
                        store::record_note_spans(&ctx.conn, pid, n.id, &n.path, &ranges)?;
                    }
                    stood += store::note_bytes(&ctx.conn, n.id)?;
                    i += 1;
                }
                if !again.is_empty() {
                    out.push_str(&format!("   shown earlier this session: {}\n", again.join(", ")));
                }
                if let Some(s) = &sid {
                    let items = notes.iter().take(cap).map(|n| (n.id, fps.get(&n.id).cloned().unwrap_or_default()));
                    memorycastle::gate::mark_notes_shown_fp(&ctx.conn, s, items)?;
                }
                if notes.len() > cap {
                    out.push_str(&format!("   +{} more notes name {target}; `links {target} --at <line>` shows the ones about that definition\n", notes.len() - cap));
                }
                if kind == graph::Kind::File {
                    if let Some(l) = memorycastle::learned::asked_line(&ctx.conn, pid, &target)? {
                        out.push_str(&l);
                    }
                }
                // A note `links` printed is served like a search hit, so a
                // read of it afterwards counts as opened in the label log.
                let shown: Vec<i64> = notes.iter().take(cap).map(|n| n.id).collect();
                store::record_served_notes(&ctx.conn, pid, &shown, "links")?;
                if cli.profile {
                    eprintln!("profile: links mode={} total_ms={:.1} defs={} notes={} depth={depth}", if compact { "compact" } else { "full" }, t_links.elapsed().as_secs_f64() * 1000.0, defs.len(), shown.len());
                }
                if context {
                    if let Some(r) = &root {
                        for line in memorycastle::spans::context(&ctx.conn, pid, r, &defs, all)? {
                            // `read: path:a-b ...` lines are served spans too.
                            if let Some(rest) = line.strip_prefix("read: ") {
                                let loc = rest.split("  ").next().unwrap_or("");
                                if let Some((path, range)) = loc.rsplit_once(':') {
                                    if let Some((a, b)) = range.split_once('-') {
                                        if let (Ok(a), Ok(b)) = (a.parse::<u32>(), b.parse::<u32>()) {
                                            store::record_span(&ctx.conn, pid, path, a, b, 0)?;
                                        }
                                    }
                                }
                            }
                            out.push_str(&format!("   {line}\n"));
                        }
                    }
                }
                print!("{out}");
                store::record_usage(&ctx.conn, pid, "links", out.len(), stood)?;
            }
        }
        Cmd::Open { target, all, resume } => {
            let pid = ctx.require_project()?.id;
            if resume {
                // After a compaction: where the last note left the work, so the
                // summary's account of it is checked against what was written.
                let Some(since) = store::session_started(&ctx.conn, pid)? else { return Ok(()) };
                let last: Option<(i64, String, String)> = ctx
                    .conn
                    .query_row(
                        "SELECT id, path, title FROM notes WHERE project_id = ?1 AND deleted_at IS NULL AND superseded_by IS NULL AND saved_at >= ?2
                         AND EXISTS (SELECT 1 FROM sections s WHERE s.note_id = notes.id AND s.name = 'Open') ORDER BY saved_at DESC LIMIT 1",
                        rusqlite::params![pid, since],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map(Some)
                    .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
                let Some((id, path, title)) = last else { return Ok(()) };
                let items = store::open_items(&ctx.conn, pid, Some(&[id]))?;
                if !items.is_empty() {
                    println!("this session's last note with open items: {path}  {title}");
                    for it in items.iter().take(memorycastle::limits::RESUME_OPEN_ITEMS) {
                        let text: String = it.text.chars().take(memorycastle::limits::OPEN_ITEM_CHARS).collect();
                        println!("   {}:{}  {text}", it.path, it.line);
                    }
                }
                return Ok(());
            }
            graph::ensure_links(&mut ctx.conn, pid)?;
            let ids: Option<Vec<i64>> = match &target {
                Some(t) => {
                    let kind = if memorycastle::code::is_file_target(&ctx.conn, pid, t)? { graph::Kind::File } else { graph::Kind::Symbol };
                    let mut v: Vec<i64> = graph::notes_for(&ctx.conn, pid, kind, t)?.into_iter().map(|n| n.id).collect();
                    if v.is_empty() && kind == graph::Kind::File {
                        v = graph::notes_for(&ctx.conn, pid, graph::Kind::Symbol, t)?.into_iter().map(|n| n.id).collect();
                    }
                    Some(v)
                }
                None => None,
            };
            let items = store::open_items(&ctx.conn, pid, ids.as_deref())?;
            let shown = if all { items.len() } else { items.len().min(memorycastle::limits::OPEN_ITEMS) };
            if cli.json {
                println!("{}", serde_json::to_string(&items[..shown])?);
            } else if items.is_empty() {
                println!("no open items{}", target.as_ref().map(|t| format!(" in notes about {t}")).unwrap_or_default());
            } else {
                for it in &items[..shown] {
                    let text: String = it.text.chars().take(memorycastle::limits::OPEN_ITEM_CHARS).collect();
                    let cut = if it.text.chars().count() > memorycastle::limits::OPEN_ITEM_CHARS { "…" } else { "" };
                    println!("{}:{}  {}  {text}{cut}", it.path, it.line, fmt_date(it.dated));
                }
                if items.len() > shown {
                    println!("+{} more (--all); an item is closed by a later note that supersedes this one", items.len() - shown);
                }
            }
        }
        Cmd::History { note } => {
            let pid = ctx.require_project()?.id;
            let chain = graph::history(&ctx.conn, pid, &note)?;
            if cli.json {
                println!("{}", serde_json::to_string(&chain)?);
            } else if chain.is_empty() {
                println!("no note at {note}");
            } else {
                for (i, n) in chain.iter().enumerate() {
                    let mark = if n.superseded_by.is_some() { "superseded" } else { "live" };
                    println!("{}{}  {}  {}  [{}]", if i > 0 { "  -> " } else { "" }, n.path, n.title, fmt_date(n.saved_at), mark);
                }
            }
        }
        Cmd::Graph { dir, code, full, no_mentions, calls } => {
            let pid = ctx.require_project()?.id;
            let t = std::time::Instant::now();
            let built = graph::ensure_links(&mut ctx.conn, pid)?;
            let root = ctx.repo.as_ref().map(|r| r.root.clone());
            let code_stats = if code {
                let r = root.clone().ok_or("--code needs a git checkout")?;
                let cr = ctx.repo.as_ref().map(|r| r.code_root().to_path_buf()).unwrap_or_else(|| r.clone());
                let st = memorycastle::code::index(&mut ctx.conn, pid, &cr)?;
                if !cli.json {
                    println!("code index: {} files seen, {} indexed, {} unchanged, {} removed; {} definitions, {} imports, {} mentions in {:.0} ms", st.files_seen, st.files_indexed, st.files_unchanged, st.files_removed, st.defs, st.imports, st.mentions, st.ms);
                }
                Some(st)
            } else {
                None
            };
            let t_build = std::time::Instant::now();
            let g = graph::build_with_options(&ctx.conn, pid, root.as_deref(), !no_mentions, calls)?;
            let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
            let mentions_exported = g.edges.iter().filter(|e| e.kind == "mentions").count();
            let calls_exported = g.edges.iter().filter(|e| e.kind == "calls").count();
            let dir = match dir {
                Some(d) => d,
                None => ctx.repo.as_ref().map(|r| r.root.join("memorycastle/graph")).ok_or("not inside a git repository; pass --dir")?,
            };
            let bytes = graph::write(&g, &dir, full)?;
            let notes = g.nodes.iter().filter(|n| n.kind == "note").count();
            let files = g.nodes.iter().filter(|n| n.kind == "file").count();
            let symbols = g.nodes.iter().filter(|n| n.kind == "symbol").count();
            let missing_files = g.nodes.iter().filter(|n| n.kind == "file" && !n.exists).count();
            let unlocated = g.nodes.iter().filter(|n| n.kind == "symbol" && !n.exists).count();
            if cli.profile {
                eprintln!(
                    "profile: graph build_ms={build_ms:.1} total_ms={:.1} nodes={} edges={} mentions={} calls={} bytes={bytes}",
                    t.elapsed().as_secs_f64() * 1000.0,
                    g.nodes.len(),
                    g.edges.len(),
                    mentions_exported,
                    calls_exported
                );
            }
            if cli.json {
                println!("{}", serde_json::json!({"dir": dir, "notes": notes, "files": files, "symbols": symbols, "missing_files": missing_files, "unlocated_symbols": unlocated, "edges": g.edges.len(), "mentions": mentions_exported, "calls": calls_exported, "communities": g.communities, "bytes": bytes, "ms": t.elapsed().as_secs_f64() * 1000.0, "links_built": built, "code": code_stats}));
            } else {
                println!("{}: {notes} notes, {files} files ({missing_files} not in the checkout), {symbols} symbols ({unlocated} not found in the files their notes name), {} edges ({mentions_exported} mentions, {calls_exported} calls), {} communities; {:.1} KB in {:.1} ms", dir.display(), g.edges.len(), g.communities, bytes as f64 / 1024.0, t.elapsed().as_secs_f64() * 1000.0);
            }
        }
        Cmd::Export { dir } => {
            let pid = ctx.require_project()?.id;
            let root = match dir {
                Some(d) => d,
                None => ctx.repo.as_ref().map(|r| r.root.clone()).ok_or("not inside a git repository; pass --dir")?,
            };
            let n = store::export(&ctx.conn, pid, &root)?;
            println!("wrote {n} notes into {}", root.display());
        }
        Cmd::ImportEdges { file, source } => {
            let pid = ctx.require_project()?.id;
            let text = std::fs::read_to_string(&file)?;
            let (imported, skipped) = memorycastle::code::import_compiler_edges(&mut ctx.conn, pid, &text, &source)?;
            let counts = memorycastle::code::edge_source_counts(&ctx.conn, pid)?;
            if cli.json {
                println!("{}", serde_json::json!({
                    "imported": imported,
                    "skipped": skipped,
                    "sources": counts.iter().map(|(s, n)| serde_json::json!({"source": s, "count": n})).collect::<Vec<_>>(),
                }));
            } else {
                let summary: Vec<String> = counts.iter().map(|(s, n)| format!("{s}={n}")).collect();
                println!("imported {imported} edge(s), skipped {skipped} (sources: {})", summary.join(", "));
            }
        }
        Cmd::Init { .. } | Cmd::Mcp => unreachable!(),
    }
    Ok(())
}

/// `target` as a path to an existing file under `root` (absolute, relative
/// to the working directory, or to the root), repo-relative.
fn repo_relative(root: &std::path::Path, target: &str) -> Option<String> {
    let t = std::path::Path::new(target);
    let cands = if t.is_absolute() { vec![t.to_path_buf()] } else { vec![std::env::current_dir().ok()?.join(t), root.join(t)] };
    let root = root.canonicalize().ok()?;
    cands.into_iter().filter_map(|c| c.canonicalize().ok()).find(|c| c.is_file()).and_then(|c| c.strip_prefix(&root).ok().map(|r| r.to_string_lossy().into_owned()))
}

fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().map_err(|_| format!("bad duration '{s}'"))?;
    Ok(match unit {
        "" | "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n * 60),
        "h" => Duration::from_secs(n * 3600),
        _ => return Err(format!("bad duration unit in '{s}'").into()),
    })
}

/// YYYY-MM-DD from a unix timestamp, without a date crate.
fn fmt_date(ts: i64) -> String {
    memorycastle::render::fmt_date(ts)
}

/// 950 -> "950", 12_345 -> "12k", 1_234_567 -> "1.2M".
fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}
