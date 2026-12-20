use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize as _, Deserializer};
use stdx::Context as _;
use toml::Spanned;
use toml::de::DeTable;

use super::Tables;

enum Step {
    Key(String),
    Index(usize),
    Variant,
}

pub fn parse(path: &Path, text: &str) -> Result<Tables, String> {
    let shown = |mut error: toml::de::Error| {
        error.set_input(Some(text));
        error.to_string().trim_end().to_owned()
    };
    let document = DeTable::parse(text)
        .map_err(shown)
        .context(path.display())?;
    match tables(toml::Deserializer::from(document.clone())) {
        Ok((tables, unknown)) if unknown.is_empty() => Ok(tables),
        parsed => {
            let parsed = parsed.map(|(_, unknown)| unknown).map_err(shown);
            Err(refused(path, document, parsed))
        }
    }
}

fn refused(
    path: &Path,
    document: Spanned<DeTable<'_>>,
    parsed: Result<Vec<Vec<Step>>, String>,
) -> String {
    let Ok(tables) = toml::Table::deserialize(toml::Deserializer::from(document)) else {
        unreachable!("a parsed TOML document is a table")
    };
    let path = path.display();
    if let Some(moved) = moved(&tables) {
        return format!("{path}: {moved}");
    }
    let unknown = match parsed {
        Ok(unknown) => unknown,
        Err(error) => return format!("{path}: {error}"),
    };
    let names = removed(&mut toml::Value::Table(tables), &unknown);
    let them = if names.len() == 1 { "it" } else { "them" };
    format!(
        "{path}: no table of a configuration takes {}: remove {them}, as {} says what each table \
         takes",
        names.join(", "),
        super::reference()
    )
}

pub fn remove_unknown(tables: &mut toml::Table) -> Result<Vec<String>, String> {
    if let Some(moved) = moved(tables) {
        return Err(moved);
    }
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

fn moved(tables: &toml::Table) -> Option<String> {
    let moves = [
        single_controller(tables),
        containerd_moved(tables),
        controllers_moved(tables),
        gpus_moved(tables),
    ];
    let moves: Vec<String> = moves.into_iter().flatten().collect();
    (!moves.is_empty()).then(|| moves.join("; "))
}

fn single_controller(tables: &toml::Table) -> Option<String> {
    let single = tables.get("controller")?;
    let name = single.get("name").and_then(toml::Value::as_str);
    let name = name.filter(|name| super::controller::Name::try_from((*name).to_owned()).is_ok());
    let name = name.unwrap_or("<name>");
    let kind = single.as_table().map_or("<kind>", kind_of);
    Some(format!(
        "a configuration names each controller in `[controllers.<name>.<kind>]`, not \
         `[controller]`: rename `[controller]` to `[controllers.{name}.{kind}]`, \
         `[controller.modal]` to `[controllers.{name}.{kind}.modal]` and so on, and remove `name`"
    ))
}

const AWS_KEYS: [&str; 3] = ["region", "ssh_interface", "modal"];

fn kind_of(table: &toml::Table) -> &'static str {
    let aws = AWS_KEYS.iter().any(|key| table.contains_key(*key));
    match (aws, table.contains_key("address")) {
        (true, false) => "aws",
        (false, true) => "ssh",
        _ => "<kind>",
    }
}

fn controllers_moved(tables: &toml::Table) -> Option<String> {
    let mut refusals = Vec::new();
    for (name, table) in entries(tables.get("controllers")) {
        let Some(table) = table.as_table() else {
            continue;
        };
        let at = format!("`[controllers.{name}]`");
        let moved = |kind: &str, key: &&str| match &table[*key] {
            toml::Value::Table(_) => {
                format!("`[controllers.{name}.{key}]` to `[controllers.{name}.{kind}.{key}]`")
            }
            _ => format!("`{key}` to `[controllers.{name}.{kind}]`"),
        };
        let aws: Vec<&str> = (AWS_KEYS.into_iter())
            .filter(|key| table.contains_key(*key))
            .collect();
        let address = table.contains_key("address");
        let kinds = ["aws", "ssh"].map(|kind| table.contains_key(kind));
        let refusal = match (aws.as_slice(), address, kinds) {
            ([], false, [true, false] | [false, true]) => continue,
            ([], false, [false, false]) => format!(
                "{at} names no kind: name `[controllers.{name}.aws]` for a controller that \
                 deploy/aws made, or `[controllers.{name}.ssh]` for one elsewhere"
            ),
            ([], false, [true, true]) => format!(
                "{at} names both `aws` and `ssh`: keep the one of how the client finds the \
                 controller"
            ),
            ([], true, _) => format!(
                "{at} takes its keys under the key of how the client finds the controller: move {}",
                moved("ssh", &"address")
            ),
            (aws, false, _) => {
                let each: Vec<String> = aws.iter().map(|key| moved("aws", key)).collect();
                format!(
                    "{at} takes its keys under the key of how the client finds the controller: \
                     move {}",
                    each.join(", ")
                )
            }
            (aws, true, _) => {
                let aws: Vec<String> = (aws.iter())
                    .map(|key| match &table[*key] {
                        toml::Value::Table(_) => format!("`[controllers.{name}.{key}]`"),
                        _ => format!("`{key}`"),
                    })
                    .collect();
                format!(
                    "{at} names `address`, of a controller elsewhere, beside {}, of one that \
                     deploy/aws made: keep the keys of one kind, under \
                     `[controllers.{name}.ssh]` or `[controllers.{name}.aws]`",
                    aws.join(" and ")
                )
            }
        };
        refusals.push(refusal);
    }
    (!refusals.is_empty()).then(|| refusals.join("; "))
}

fn gpus_moved(tables: &toml::Table) -> Option<String> {
    let mut modals = Vec::new();
    for (name, kinds) in entries(tables.get("providers")) {
        modals.push((format!("providers.{name}.modal"), kinds.get("modal")));
    }
    for (name, kinds) in entries(tables.get("controllers")) {
        modals.push((format!("controllers.{name}.modal"), kinds.get("modal")));
        let aws = kinds.get("aws").and_then(|aws| aws.get("modal"));
        modals.push((format!("controllers.{name}.aws.modal"), aws));
    }
    let single = tables
        .get("controller")
        .and_then(|single| single.get("modal"));
    modals.push(("controller.modal".to_owned(), single));
    let mut moves = Vec::new();
    for (key, modal) in modals {
        for (class, held) in entries(modal.and_then(|modal| modal.get("classes"))) {
            let (gpu, model) = (held.get("gpu"), held.get("gpu_model"));
            if gpu.is_some_and(toml::Value::is_table) || gpu.is_none() && model.is_none() {
                continue;
            }
            let written = |value: Option<&toml::Value>, absent: &str| {
                value.map_or_else(|| format!("\"{absent}\""), toml::Value::to_string)
            };
            let given = match (gpu, model) {
                (Some(_), Some(_)) => "`gpu` and `gpu_model`",
                (Some(_), None) => "`gpu`",
                (None, _) => "`gpu_model`",
            };
            let (gpu, model) = (written(gpu, "<name>"), written(model, "<model>"));
            moves.push(format!(
                "in `[{key}.classes.{class}]`, replace {given} with `gpu = {{ name = {gpu}, model \
                 = {model} }}`"
            ));
        }
    }
    (!moves.is_empty()).then(|| {
        format!(
            "a class names its GPU's Modal name and model in one table: {}",
            moves.join(", ")
        )
    })
}

fn entries(value: Option<&toml::Value>) -> impl Iterator<Item = (&String, &toml::Value)> {
    value.and_then(toml::Value::as_table).into_iter().flatten()
}

fn containerd_moved(tables: &toml::Table) -> Option<String> {
    tables.get("containerd")?;
    let providers = tables.get("providers").and_then(toml::Value::as_table);
    let local = (providers.into_iter().flatten())
        .filter(|(_, kinds)| kinds.get("containerd").is_some())
        .map(|(name, _)| name.as_str());
    let name = match local.collect::<Vec<&str>>().as_slice() {
        [name] => (*name).to_owned(),
        _ => "<name>".to_owned(),
    };
    Some(format!(
        "the containerd daemon's `socket` and `namespace` belong in \
         `[providers.{name}.containerd]`, not `[containerd]`: move them there, and remove \
         `[containerd]`"
    ))
}

fn tables<'de, D: Deserializer<'de>>(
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
