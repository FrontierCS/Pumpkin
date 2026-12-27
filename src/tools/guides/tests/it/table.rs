//! Renders the JSON Schema that `schemars` derives from a type as a guide's table of its keys.

use std::fmt::Write as _;

use serde_json::{Number, Value};

pub struct Table<'a> {
    schema: &'a Value,
    rows: String,
}

impl<'a> Table<'a> {
    /// A row for each key of `schema`.
    pub fn rows(schema: &'a Value) -> String {
        let rows = String::new();
        let mut table = Self { schema, rows };
        table.keys("", schema);
        table.rows
    }

    /// Adds a row for each key of an object at `at`, and for each key below it.
    fn keys(&mut self, at: &str, object: &'a Value) {
        // The schema sorts its properties, but lists the required ones as their type does.
        let required = object["required"].as_array().into_iter().flatten();
        let required: Vec<&str> = required.filter_map(Value::as_str).collect();
        let properties = object["properties"].as_object().into_iter().flatten();
        let others = properties.map(|(name, _)| name.as_str());
        let others = others.filter(|name| !required.contains(name));
        for name in required.iter().copied().chain(others) {
            let property = &object["properties"][name];
            let presence = match (required.contains(&name), nullable(property)) {
                (true, true) => "yes, or `null`",
                (true, false) => "yes",
                (false, _) => "",
            };
            // The tag of a variant has its row already.
            if property["const"].is_null() {
                self.key(&joined(at, name), property, presence, Vec::new());
            }
        }
        if object["$ref"].is_string() {
            let held = self.held(object, &mut Vec::new());
            self.keys(at, held);
        }
        let variants = ["oneOf", "anyOf"].map(|of| object[of].as_array());
        let mut either = "Either:";
        for variant in variants.into_iter().flatten().flatten() {
            self.variant(at, either, variant);
            either = "Or:";
        }
    }

    fn variant(&mut self, at: &str, either: &'a str, variant: &'a Value) {
        let mut docs = vec![either];
        let held = self.held(variant, &mut docs);
        if held["const"].is_string() {
            return self.row(&format!("`{at} = {}`", held["const"]), "", &docs);
        }
        let mut properties = variant["properties"].as_object().into_iter().flatten();
        let tag = (properties.clone()).find(|(_, property)| property["const"].is_string());
        if let Some((tag, property)) = tag {
            let tag = format!("`{} = {}`", joined(at, tag), property["const"]);
            self.row(&tag, "yes", &docs);
        } else if let Some((name, property)) = properties.next() {
            return self.key(&joined(at, name), property, "", docs);
        } else {
            // It has no key of its own: those below tell it apart.
            self.row("", "", &docs);
        }
        self.keys(at, variant);
    }

    fn key(&mut self, key: &str, value: &'a Value, presence: &str, mut docs: Vec<&'a str>) {
        let mut at = key.to_owned();
        let mut held = self.held(value, &mut docs);
        loop {
            let (step, entry) = match (&held["items"], &held["additionalProperties"]) {
                (entry @ Value::Object(_), _) => ("[]", entry),
                (_, entry @ Value::Object(_)) => (".<name>", entry),
                _ => break,
            };
            at.push_str(step);
            held = self.held(entry, &mut docs);
        }
        let default = match &value["default"] {
            Value::String(default) => format!("Defaults to `{default}`."),
            Value::Number(seconds) if key.ends_with("_seconds") => {
                format!("Defaults to `{seconds}`{}.", in_minutes(seconds))
            }
            default @ (Value::Number(_) | Value::Bool(_)) => format!("Defaults to `{default}`."),
            _ => String::new(),
        };
        self.row(&format!("`{key}`"), presence, &[&docs.join(" "), &default]);
        self.keys(&at, held);
    }

    /// The schema behind the references in `schema`, whose descriptions go to `docs`.
    fn held(&self, mut schema: &'a Value, docs: &mut Vec<&'a str>) -> &'a Value {
        loop {
            docs.extend(schema["description"].as_str());
            schema = match schema["$ref"].as_str() {
                Some(name) => &self.schema["$defs"][name.trim_start_matches("#/$defs/")],
                None if schema["anyOf"][1]["type"] == "null" => &schema["anyOf"][0],
                None => return schema,
            };
        }
    }

    fn row(&mut self, key: &str, presence: &str, docs: &[&str]) {
        let words: Vec<&str> = docs.iter().flat_map(|doc| doc.split_whitespace()).collect();
        let meaning = words.join(" ").replace('|', "\\|");
        // A guide's reader can't follow a link to an item.
        assert!(
            !meaning.contains("[`"),
            "the doc of {key} links an item: {meaning}"
        );
        let _ = writeln!(self.rows, "| {key} | {presence} | {meaning} |");
    }
}

fn joined(at: &str, name: &str) -> String {
    let dot = if at.is_empty() { "" } else { "." };
    format!("{at}{dot}{name}")
}

fn nullable(schema: &Value) -> bool {
    schema["type"][1] == "null" || schema["anyOf"][1]["type"] == "null"
}

fn in_minutes(seconds: &Number) -> String {
    match seconds.as_u64() {
        Some(seconds) if seconds % 60 == 0 => format!(", {} minutes", seconds / 60),
        _ => String::new(),
    }
}
