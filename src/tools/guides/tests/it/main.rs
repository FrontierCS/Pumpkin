//! The tables of keys in the guides say what the types that read or write them document.

#![expect(clippy::unwrap_used, reason = "a test that can't read a guide fails")]

use std::fs;
use std::path::{Path, PathBuf};

use provider_calls::{Checked, Create, Delete, Deleted, Session};
use schema::ir::Workflow;
use schema::sandbox::op::OpReply;
use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema};
use serde_json::{Map, Value, json};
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

type Settings = Map<String, Value>;

#[test]
fn provider_programs() {
    let create = written::<Create<Settings>>();
    assert_tables("provider-programs.md", &[("Create", create)]);
    let settings = SchemaSettings::draft2020_12().for_serialize();
    let mut calls = settings.into_generator();
    calls.subschema_for::<Create<Settings>>();
    calls.subschema_for::<Checked>();
    calls.subschema_for::<Session<Settings>>();
    calls.subschema_for::<Delete<Settings>>();
    calls.subschema_for::<Deleted>();
    let calls = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "What Pumpkin asks of a provider's program, and what that answers",
        "$defs": calls.take_definitions(true),
    });
    let file = docs().join("provider-programs.schema.json");
    expect_test::expect_file![file].assert_eq(&format!("{calls:#}\n"));
}

/// The schema of what `T` is written as.
fn written<T: JsonSchema>() -> Schema {
    let settings = SchemaSettings::draft2020_12().for_serialize();
    settings.into_generator().into_root_schema_for::<T>()
}

fn docs() -> PathBuf {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3);
    checkout.unwrap().join("docs")
}

/// Checks the table under each heading of `guide`, or rewrites them on an update.
fn assert_tables(guide: &str, tables: &[(&str, Schema)]) {
    let guide = docs().join(guide);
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
