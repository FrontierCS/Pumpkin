//! Tracking and removing unknown TOML keys during configuration parsing.

use std::fmt::Write as _;
use std::path::Path;

use serde::Deserializer;
use stdx::Context;

use super::Tables;

// A step from a value into one it holds. It goes by a table's key, by an array's index, or into the
// value of an enum's variant. An enum's variant is its table's one key.
pub(super) enum Step {
    Key(String),
    Index(usize),
    Variant,
}

/// Fails if `unknown` names any key, naming `path` and each key. `unknown` holds the keys that no
/// table of the configuration `text` takes.
pub(super) fn known(path: &Path, text: &str, unknown: &[Vec<Step>]) -> Result<(), String> {
    if unknown.is_empty() {
        return Ok(());
    }
    let document = toml::from_str(text).map_err(|error| error.to_string().trim_end().to_owned());
    let mut document = document.context(path.display())?;
    if let toml::Value::Table(tables) = &document
        && let Some(single) = tables.get("controller")
    {
        return Err(format!("{}: {}", path.display(), single_controller(single)));
    }
    let names = removed(&mut document, unknown);
    let them = if names.len() == 1 { "it" } else { "them" };
    Err(format!(
        "{}: no table of a configuration takes {}: remove {them}, as `pumpkin help config` says \
         what each table takes",
        path.display(),
        names.join(", ")
    ))
}

/// Removes from `tables` each key that no table of a configuration takes, and returns their names.
///
/// The names are as `removed` gives them. Fails if `tables` isn't a configuration once they are
/// gone. The error says where as `toml` does: by the keys that lead there, without an enum's
/// variant, such as a provider's kind.
pub fn remove_unknown(tables: &mut toml::Table) -> Result<Vec<String>, String> {
    // `toml` puts the keys on a line of their own, and ends with a newline.
    let shown = |error: toml::de::Error| error.to_string().trim_end().replace('\n', " ");
    let (_, unknown) = self::tables(tables.clone()).map_err(shown)?;
    let mut document = toml::Value::Table(std::mem::take(tables));
    let names = removed(&mut document, &unknown);
    let toml::Value::Table(document) = document else {
        unreachable!("`removed` keeps the top of the document a table")
    };
    *tables = document;
    Ok(names)
}

/// The edit that a configuration with `[controller]`, the table `single`, needs.
fn single_controller(single: &toml::Value) -> String {
    let name = single.get("name").and_then(toml::Value::as_str);
    let name = name.filter(|name| super::controller::Name::try_from((*name).to_owned()).is_ok());
    let name = name.unwrap_or("<name>");
    format!(
        "a configuration names each controller in `[controllers.<name>]`, not `[controller]`: \
         rename `[controller]` to `[controllers.{name}]`, `[controller.modal]` to \
         `[controllers.{name}.modal]` and so on, and remove `name`"
    )
}

/// The tables of the configuration that `deserializer` reads, and each key in it that no table
/// takes, as the steps that lead to it from the top.
pub(super) fn tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<(Tables, Vec<Vec<Step>>), D::Error> {
    let mut unknown = Vec::new();
    // Cargo reads a manifest this way, and warns of the keys it doesn't know rather than refusing
    // them:
    // https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/src/workspace/parser/mod.rs#L192-L206
    let tables = serde_ignored::deserialize(deserializer, |path| {
        let mut steps = Vec::new();
        let mut at = &path;
        loop {
            at = match at {
                serde_ignored::Path::Root => break,
                serde_ignored::Path::Map { parent, key } => {
                    steps.push(Step::Key(key.clone()));
                    parent
                }
                serde_ignored::Path::Seq { parent, index } => {
                    steps.push(Step::Index(*index));
                    parent
                }
                serde_ignored::Path::NewtypeVariant { parent } => {
                    steps.push(Step::Variant);
                    parent
                }
                serde_ignored::Path::Some { parent }
                | serde_ignored::Path::NewtypeStruct { parent } => parent,
            };
        }
        steps.reverse();
        unknown.push(steps);
    })?;
    Ok((tables, unknown))
}

/// Removes from `document` each key that `unknown` leads to, as [`tables`] found them there.
/// Returns their names, each set as code. A name joins the keys from the top by `.`, with an
/// array's index in `[]`.
fn removed(document: &mut toml::Value, unknown: &[Vec<Step>]) -> Vec<String> {
    let mut names = Vec::new();
    for steps in unknown {
        let mut name = String::new();
        let dotted = |name: &mut String, key: &str| {
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(key);
        };
        let Some((Step::Key(last), steps)) = steps.split_last() else {
            unreachable!("serde_ignored names only a table's entry as ignored, by its key")
        };
        let mut value = &mut *document;
        for step in steps {
            let next = match (step, value) {
                (Step::Key(key), toml::Value::Table(table)) => {
                    dotted(&mut name, key);
                    table.get_mut(key)
                }
                (Step::Variant, toml::Value::Table(table)) => {
                    table.iter_mut().next().map(|(key, value)| {
                        dotted(&mut name, key);
                        value
                    })
                }
                (Step::Index(index), toml::Value::Array(array)) => {
                    let _ = write!(name, "[{index}]");
                    array.get_mut(*index)
                }
                _ => None,
            };
            value = next.unwrap_or_else(|| {
                unreachable!("each step that serde_ignored took is in the document it read")
            });
        }
        let toml::Value::Table(table) = value else {
            unreachable!("serde_ignored names only a table's entry as ignored")
        };
        table.remove(last);
        dotted(&mut name, last);
        names.push(format!("`{name}`"));
    }
    names
}
