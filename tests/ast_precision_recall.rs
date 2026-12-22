use memorycastle::{code_ast, code_ast::ParserMode};
use std::collections::{HashMap, HashSet};

struct GoldCase {
    lang: &'static str,
    path: &'static str,
    src: &'static str,
    files: &'static [(&'static str, &'static str)], // (basename, full_path)
    defs: &'static [(&'static str, &'static str)],  // (name, kind)
    imports: &'static [&'static str],
    calls: &'static [(&'static str, &'static str)], // (caller, callee)
}

fn prf(tp: usize, fp: usize, fn_: usize) -> (f64, f64, f64) {
    let p = if tp + fp == 0 { 1.0 } else { tp as f64 / (tp + fp) as f64 };
    let r = if tp + fn_ == 0 { 1.0 } else { tp as f64 / (tp + fn_) as f64 };
    let f1 = if p + r == 0.0 { 0.0 } else { 2.0 * p * r / (p + r) };
    (p, r, f1)
}

fn score_set<T: Eq + std::hash::Hash>(pred: &HashSet<T>, gold: &HashSet<T>) -> (usize, usize, usize) {
    let tp = pred.intersection(gold).count();
    let fp = pred.len() - tp;
    let fn_ = gold.len() - tp;
    (tp, fp, fn_)
}

fn gold_cases() -> Vec<GoldCase> {
    vec![
        GoldCase {
            lang: "rust",
            path: "src/service.rs",
            src: r#"// fn comment_trap() { fake_call(); }
use crate::util::normalize;
pub enum Status {
    Ready,
    Failed,
}
pub struct Runner;
impl Runner {
    pub fn execute(&self, input: &str) -> Status {
        let _s = "fn string_trap() { ghost(); }";
        if normalize(input) {
            Status::Ready
        } else {
            Status::Failed
        }
    }
}
"#,
            files: &[("util.rs", "src/util.rs")],
            defs: &[
                ("Status", "type"),
                ("Ready", "variant"),
                ("Failed", "variant"),
                ("Runner", "type"),
                ("execute", "fn"),
            ],
            imports: &["src/util.rs"],
            calls: &[("execute", "normalize")],
        },
        GoldCase {
            lang: "typescript",
            path: "src/widget.tsx",
            src: r#"import { formatPrice } from './price';
// function commentTrap() { fakeTs(); }
export interface Props { amount: number; }
export const calcTotal = (n: number) => {
  const s = 'function stringTrap() {}';
  return formatPrice(n) + s.length;
};
export function Widget(props: Props) {
  return <span>{calcTotal(props.amount)}</span>;
}
"#,
            files: &[("price.ts", "src/price.ts")],
            defs: &[
                ("Props", "type"),
                ("calcTotal", "fn"),
                ("Widget", "fn"),
            ],
            imports: &["src/price.ts"],
            calls: &[("calcTotal", "formatPrice"), ("Widget", "calcTotal")],
        },
        GoldCase {
            lang: "python",
            path: "pkg/job.py",
            src: r#"from helpers import clean_text
# def comment_py_trap(): fake_py()

class Job:
    async def run_job(self, raw):
        """def docstring_trap(): ghost_py()"""
        return clean_text(raw)

def dispatch():
    j = Job()
    return j.run_job("ok")
"#,
            files: &[("helpers.py", "pkg/helpers.py")],
            defs: &[
                ("Job", "type"),
                ("run_job", "fn"),
                ("dispatch", "fn"),
            ],
            imports: &["pkg/helpers.py"],
            calls: &[("run_job", "clean_text"), ("dispatch", "Job"), ("dispatch", "run_job")],
        },
    ]
}

fn eval_mode(mode: ParserMode) -> ((f64, f64, f64), (f64, f64, f64), (f64, f64, f64)) {
    let cases = gold_cases();
    let (mut d_tp, mut d_fp, mut d_fn) = (0, 0, 0);
    let (mut i_tp, mut i_fp, mut i_fn) = (0, 0, 0);
    let (mut c_tp, mut c_fp, mut c_fn) = (0, 0, 0);

    for gc in &cases {
        let owned_paths: Vec<String> = gc.files.iter().map(|(_, p)| (*p).to_string()).collect();
        let mut by_name: HashMap<&str, Vec<&String>> = HashMap::new();
        for ((bn, _), p) in gc.files.iter().zip(owned_paths.iter()) {
            by_name.entry(*bn).or_default().push(p);
        }
        // No gold-derived call filter: pass `None` to eliminate evaluation leakage.
        let facts = code_ast::extract_file(gc.path, gc.src, &by_name, None, mode).unwrap();

        let p_defs: HashSet<(&str, &str)> = facts.defs.iter().map(|d| (d.name.as_str(), d.kind)).collect();
        let g_defs: HashSet<(&str, &str)> = gc.defs.iter().copied().collect();
        let (tp, fp, fn_) = score_set(&p_defs, &g_defs);
        d_tp += tp;
        d_fp += fp;
        d_fn += fn_;

        let p_imp: HashSet<&str> = facts.imports.iter().map(|s| s.as_str()).collect();
        let g_imp: HashSet<&str> = gc.imports.iter().copied().collect();
        let (tp, fp, fn_) = score_set(&p_imp, &g_imp);
        i_tp += tp;
        i_fp += fp;
        i_fn += fn_;

        let p_calls: HashSet<(&str, &str)> = facts.calls.iter().map(|(a, b, _, _)| (a.as_str(), b.as_str())).collect();
        let g_calls: HashSet<(&str, &str)> = gc.calls.iter().copied().collect();
        let (tp, fp, fn_) = score_set(&p_calls, &g_calls);
        c_tp += tp;
        c_fp += fp;
        c_fn += fn_;

        let (dp, dr, df) = prf(
            p_defs.intersection(&g_defs).count(),
            p_defs.len() - p_defs.intersection(&g_defs).count(),
            g_defs.len() - p_defs.intersection(&g_defs).count(),
        );
        let (cp, cr, cf) = prf(
            p_calls.intersection(&g_calls).count(),
            p_calls.len() - p_calls.intersection(&g_calls).count(),
            g_calls.len() - p_calls.intersection(&g_calls).count(),
        );
        eprintln!(
            "  [{:?}] {:10} defs P={:.2} R={:.2} F1={:.2} | calls P={:.2} R={:.2} F1={:.2}",
            mode, gc.lang, dp, dr, df, cp, cr, cf
        );
    }

    (prf(d_tp, d_fp, d_fn), prf(i_tp, i_fp, i_fn), prf(c_tp, c_fp, c_fn))
}

#[test]
fn labeled_precision_recall_ast_beats_or_matches_scanner() {
    let (s_def, s_imp, s_call) = eval_mode(ParserMode::Scanner);
    let (a_def, a_imp, a_call) = eval_mode(ParserMode::Auto);
    eprintln!(
        "MICRO scanner: defs F1={:.3} (P={:.3} R={:.3}) | imports F1={:.3} | calls F1={:.3} (P={:.3} R={:.3})",
        s_def.2, s_def.0, s_def.1, s_imp.2, s_call.2, s_call.0, s_call.1
    );
    eprintln!(
        "MICRO auto:    defs F1={:.3} (P={:.3} R={:.3}) | imports F1={:.3} | calls F1={:.3} (P={:.3} R={:.3})",
        a_def.2, a_def.0, a_def.1, a_imp.2, a_call.2, a_call.0, a_call.1
    );
    assert!(a_def.2 >= 0.99, "expected near-perfect AST def F1, got {:.3}", a_def.2);
    assert!(a_imp.2 >= 0.99, "expected near-perfect AST import F1, got {:.3}", a_imp.2);
    assert!(a_call.2 >= 0.99, "expected near-perfect AST call F1, got {:.3}", a_call.2);
    assert!(a_def.2 >= s_def.2, "AST defs F1 must >= scanner");
    assert!(a_call.2 >= s_call.2, "AST calls F1 must >= scanner");
}
