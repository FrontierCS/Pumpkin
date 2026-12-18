//! The check that a `let` whose value a method with a generic return type gives, such as
//! `.collect()` or `.parse()`, states the type, which Google's Rust guide puts on the `let` rather
//! than in a turbofish.

use proc_macro2::LineColumn;
use syn::visit::{self, Visit};
use syn::{Expr, File, Local, Pat};

/// The methods whose caller picks their return type. Each of `std`'s takes no argument, so a call
/// with arguments is another method of the same name.
const GENERIC: [&str; 6] = ["collect", "into", "parse", "product", "sum", "try_into"];

/// The methods that keep the type of the value their receiver holds, so it still comes from the
/// call before them.
const KEEPING: [&str; 5] = ["context", "expect", "map_err", "ok", "unwrap"];

/// Each `let` in `file` that binds names without a type to what a [`GENERIC`] method returns.
pub(super) fn check(file: &File) -> Vec<(LineColumn, String)> {
    let mut lets = Lets::default();
    lets.visit_file(file);
    lets.problems
}

#[derive(Default)]
struct Lets {
    problems: Vec<(LineColumn, String)>,
}

impl<'ast> Visit<'ast> for Lets {
    fn visit_local(&mut self, local: &'ast Local) {
        if let Some(init) = &local.init
            && names(&local.pat)
            && let Some(method) = generic(&init.expr)
        {
            self.problems.push((
                local.let_token.span.start(),
                format!(
                    "a `let` holds what `.{method}()` returns, with no type: write the type on \
                     the `let`, and leave in a turbofish only what the compiler can't infer"
                ),
            ));
        }
        visit::visit_local(self, local);
    }
}

/// Whether `pattern` binds a name, or a tuple of names, with no type that a reader can see.
fn names(pattern: &Pat) -> bool {
    if let Pat::Ident(binding) = pattern {
        return binding.subpat.is_none();
    }
    if let Pat::Tuple(tuple) = pattern {
        return !tuple.elems.is_empty() && tuple.elems.iter().all(names);
    }
    false
}

/// The [`GENERIC`] method whose value `expr` is, through `?`, parentheses and the [`KEEPING`]
/// methods.
fn generic(mut expr: &Expr) -> Option<String> {
    loop {
        if let Expr::Try(tried) = expr {
            expr = &tried.expr;
        } else if let Expr::Paren(inner) = expr {
            expr = &inner.expr;
        } else if let Expr::MethodCall(call) = expr {
            let method = call.method.to_string();
            if GENERIC.contains(&method.as_str()) {
                return call.args.is_empty().then_some(method);
            }
            if !KEEPING.contains(&method.as_str()) {
                return None;
            }
            expr = &call.receiver;
        } else {
            return None;
        }
    }
}
