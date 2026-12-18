//! The language guide's reference tables, made from the lists that the interpreter itself reads.
//! The guide thus names each builtin, method, constant and limit the language has, and no other.

use alloc::borrow::ToOwned as _;
use alloc::format;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt::Write as _;

use guide::assert_snapshot;

use crate::builtins::{DICT_METHODS, JSON_METHODS, STRING_METHODS, Universal};
use crate::eval::MAX_CALLS;
use crate::pumpkin::{CONSTANTS, Pumpkin};
use crate::value::Hosted;
use crate::{Bounds, MAX_NESTING};

fn table<A: AsRef<str>, B: AsRef<str>>(
    headers: (&str, &str),
    rows: impl IntoIterator<Item = (A, B)>,
) -> String {
    let mut table = format!("| {} | {} |\n| --- | --- |\n", headers.0, headers.1);
    for (a, b) in rows {
        writeln!(table, "| {} | {} |", a.as_ref(), b.as_ref()).unwrap();
    }
    table
}

fn names(group: &[&str]) -> String {
    if group.is_empty() {
        return "None".to_owned();
    }
    group
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn language_reference() {
    let builtins = [
        ("Functions", names(&Universal::ALL.map(Universal::name))),
        (
            "String methods",
            names(&STRING_METHODS.map(|(name, _)| name)),
        ),
        ("Dict methods", names(&DICT_METHODS.map(|(name, _)| name))),
        ("JSON methods", names(&JSON_METHODS.map(|(name, _)| name))),
    ];
    assert_snapshot(
        "docs/language.md",
        "builtins",
        &table(("Built-ins", "Available names"), builtins),
    );
    let functions = Pumpkin::ALL.map(|function| {
        let (signature, optional) = function.signature();
        (format!("`{signature}`"), names(optional))
    });
    assert_snapshot(
        "docs/language.md",
        "pumpkin-functions",
        &table(("Function", "Optional keywords"), functions),
    );
    let constants = CONSTANTS
        .iter()
        .map(|(name, value)| (format!("`{name}`"), value().shown()));
    assert_snapshot(
        "docs/language.md",
        "pumpkin-constants",
        &table(("Constant", "Value"), constants),
    );
    let handles = Hosted::TYPES.map(|(handle, ty)| {
        let methods = ty.methods().unwrap_or_default();
        let method_names: Vec<&str> = methods.iter().map(|(name, _)| *name).collect();
        (format!("`{handle}`"), names(&method_names))
    });
    assert_snapshot(
        "docs/language.md",
        "handles",
        &table(("Handle", "Methods"), handles),
    );
    let Bounds { steps, bytes } = Bounds::WORKFLOW;
    let memory = if bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{bytes} bytes")
    };
    assert_snapshot(
        "docs/language.md",
        "bounds",
        &table(
            ("Limit", "Maximum"),
            [
                ("Expressions evaluated", steps.to_string()),
                ("Memory for values", memory),
                ("Nesting depth of code and values", MAX_NESTING.to_string()),
                ("Active function calls", MAX_CALLS.to_string()),
            ],
        ),
    );
}
