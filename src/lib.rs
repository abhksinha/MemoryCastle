//! memorycastle: a per-project memory of decisions, rejected attempts,
//! measurements and preferences, stored in one SQLite file and searched
//! without an LLM.
//!
//! Module map:
//! - [`db`]      opening the store, schema, migrations
//! - [`project`] project identity from the git remote, the `projects` table, [`project::Scope`]
//! - [`chunk`]   heading chunking and the `text_indexed` normalisation
//! - [`fts`]     the quoted FTS5 query builder
//! - [`store`]   save, forget, status, reindex
//! - [`search`]  BM25, vector scan, reciprocal rank fusion, traces
//! - [`embed`]   the `Embedder` trait, spaces, the query cache, the ONNX runtime
//! - [`eval`]    the gold-set harness
//! - [`mcp`]     the stdio MCP server
//! - [`serve`]   the warm embedding server and its client

pub mod adaptive;
pub mod bit_rerank;
pub mod bit_rerank_v2;
pub mod cfamily;
pub mod chunk;
pub mod code;
pub mod code_ast;
pub mod db;
pub mod discovery;
pub mod embed;
pub mod error;
pub mod eval;
pub mod evidence;
pub mod fts;
pub mod gate;
pub mod graph;
pub mod graph_math;
pub mod journal_graph;
pub mod hook;
pub mod judge;
pub mod importlog;
pub mod install;
pub mod learned;
pub mod limits;
pub mod mcp;
pub mod draft;
pub mod policy;
pub mod project;
pub mod quality;
pub mod reader;
pub mod render;
pub mod rerank;
pub mod search;
pub mod spans;
pub mod secrets;
pub mod serve;
pub mod store;
pub mod validate;
pub mod sys;
pub mod tripwire;
pub mod typed_relations;

pub use error::{Error, Result};
pub use project::Repo;
pub mod app;
