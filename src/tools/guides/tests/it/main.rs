//! The tables of keys in the guides say what the types that read or write them document.

#![expect(clippy::unwrap_used, reason = "a test that can't read a guide fails")]

use std::fs;
use std::path::Path;

use schema::ir::Workflow;
use schema::sandbox::op::OpReply;
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema};
use table::Table;

mod table;

#[test]
fn configuration() {
    assert_tables("configuration.md", &[("Keys", config::schema())]);
}

#[test]
fn workflows() {
    let tables = [
        ("Op replies", written::<OpReply>()),
        ("Keys", written::<Workflow>()),
    ];
    assert_tables("workflows.md", &tables);
}

/// The schema of what `T` is written as.
fn written<T: JsonSchema>() -> Schema {
    let settings = SchemaSettings::draft2020_12().for_serialize();
    settings.into_generator().into_root_schema_for::<T>()
}

/// Checks the table under each heading of `guide`, or rewrites them on an update.
fn assert_tables(guide: &str, tables: &[(&str, Schema)]) {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3);
    let guide = checkout.unwrap().join("docs").join(guide);
    let mut text = fs::read_to_string(&guide).unwrap();
    for (heading, schema) in tables {
        let after =
            |start: usize, mark: &str| start + text[start..].find(mark).unwrap() + mark.len();
        let start = after(0, &format!("\n## {heading}\n"));
        let start = after(start, "\n| --- | --- | --- |\n");
        let end = text[start..]
            .find("\n\n")
            .map_or(text.len(), |end| start + end + 1);
        text.replace_range(start..end, &Table::rows(schema.as_value()));
    }
    expect_test::expect_file![guide].assert_eq(&text);
}
