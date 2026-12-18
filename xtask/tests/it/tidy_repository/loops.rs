//! The check that a `for` loop's header builds no chain of iterator adapters with a closure,
//! which Google's Rust guide asks to name in a `let` before the loop.
//!
//! Without types, a chain is a run of method calls that starts with a range, or with a call of a
//! method in [`STARTS`] with as many arguments as `std`'s takes, and an adapter is a later call of
//! a method in [`ADAPTERS`] that takes a closure. `Option::map` or a type's own `split` with
//! another arity starts no chain. Chains passed as arguments to the chain count too.

use proc_macro2::LineColumn;
use syn::visit::{self, Visit};
use syn::{Expr, ExprForLoop, ExprMethodCall, File};

/// The methods of `Iterator` that take a closure and give an iterator.
const ADAPTERS: [&str; 9] = [
    "filter",
    "filter_map",
    "flat_map",
    "inspect",
    "map",
    "map_while",
    "scan",
    "skip_while",
    "take_while",
];

/// The methods of collections, `str` and slices that make an iterator, each with how many
/// arguments it takes.
const STARTS: [(&str, usize); 19] = [
    ("bytes", 0),
    ("char_indices", 0),
    ("chars", 0),
    ("chunks", 1),
    ("chunks_exact", 1),
    ("into_iter", 0),
    ("iter", 0),
    ("iter_mut", 0),
    ("lines", 0),
    ("rsplit", 1),
    ("rsplit_terminator", 1),
    ("rsplitn", 2),
    ("split", 1),
    ("split_ascii_whitespace", 0),
    ("split_inclusive", 1),
    ("split_terminator", 1),
    ("split_whitespace", 0),
    ("splitn", 2),
    ("windows", 1),
];

/// Each `for` loop in `file` whose header builds such a chain, by its `for`.
pub(super) fn check(file: &File) -> Vec<(LineColumn, String)> {
    let mut loops = Loops::default();
    loops.visit_file(file);
    loops.problems
}

#[derive(Default)]
struct Loops {
    problems: Vec<(LineColumn, String)>,
}

impl<'ast> Visit<'ast> for Loops {
    fn visit_expr_for_loop(&mut self, node: &'ast ExprForLoop) {
        if adapts(&node.expr) {
            self.problems.push((
                node.for_token.span.start(),
                "a `for` loop's header builds a chain with a closure: name the chain in a `let` \
                 before the loop, and loop over that"
                    .to_owned(),
            ));
        }
        visit::visit_expr_for_loop(self, node);
    }
}

/// Whether `expr`, through parentheses and references, is a chain that an adapter with a
/// closure follows, or a chain of calls of which one takes such a chain as an argument.
fn adapts(expr: &Expr) -> bool {
    let mut calls: Vec<&ExprMethodCall> = Vec::new();
    let mut root = peeled(expr);
    while let Expr::MethodCall(call) = root {
        calls.push(call);
        root = peeled(&call.receiver);
    }
    let mut started = matches!(root, Expr::Range(_));
    let mut adapted = false;
    for call in calls.iter().rev() {
        let method = call.method.to_string();
        let closure = (call.args.iter()).any(|argument| matches!(argument, Expr::Closure(_)));
        adapted |= started && closure && ADAPTERS.contains(&method.as_str());
        started |= STARTS.contains(&(method.as_str(), call.args.len()));
    }
    adapted || (calls.iter()).any(|call| call.args.iter().any(adapts))
}

/// `expr` without the parentheses and references around it.
fn peeled(mut expr: &Expr) -> &Expr {
    loop {
        if let Expr::Paren(inner) = expr {
            expr = &inner.expr;
        } else if let Expr::Reference(reference) = expr {
            expr = &reference.expr;
        } else {
            return expr;
        }
    }
}
