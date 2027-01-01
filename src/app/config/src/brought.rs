use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use provider_programs::Table;
use schema::ir::Name;
use serde::{Deserialize, Serialize};
use stdx::Context as _;

use crate::{Upstreams, controller};

/// What a client sends with a job: tables of its own configuration, whose files go along.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sent {
    pub controller: controller::Name,
    #[serde(default)]
    pub upstreams: Upstreams,
    #[serde(default)]
    pub providers: BTreeMap<Name, Brought>,
}

/// A provider of a client's own.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Brought {
    Program(Table),
}

impl Brought {
    /// The files that its program reads, by the setting that tells it their paths.
    pub fn files(&mut self) -> &mut BTreeMap<Name, PathBuf> {
        let Self::Program(table) = self;
        &mut table.files
    }
}

impl Sent {
    /// Each file that goes along, by its path in the job's directory.
    // No two are the same, as no name of a table holds a dot. A program keeps its own name, by
    // which every message calls it.
    pub fn files(&mut self) -> impl Iterator<Item = (String, &mut PathBuf)> {
        let upstreams = self.upstreams.0.iter_mut();
        let keys =
            upstreams.map(|(name, upstream)| (format!("{name}.key"), &mut upstream.key_file));
        let brought = self.providers.iter_mut().flat_map(|(name, brought)| {
            let Brought::Program(Table { program, files, .. }) = brought;
            let called = program.name();
            let program = (program.path()).map(|path| (format!("{name}.program/{called}"), path));
            let named = move |(setting, path)| (format!("{name}.{setting}.file"), path);
            program.into_iter().chain(files.iter_mut().map(named))
        });
        keys.chain(brought)
    }

    /// Adds to a controller's `tables`, which `named` says the source of, what the client sent,
    /// whose files are in `dir`.
    pub fn complete(
        mut self,
        tables: &mut toml::Table,
        named: &str,
        dir: &Path,
    ) -> Result<(), String> {
        for (below, path) in self.files() {
            *path = dir.join(below);
        }
        let Self {
            controller,
            upstreams,
            providers,
        } = self;
        let written = "writing the job's configuration";
        if tables.contains_key("upstreams") {
            return Err(format!(
                "{named} hold `[upstreams]`, which each job sets: remove it from them"
            ));
        }
        let upstreams = toml::Value::try_from(upstreams).context(written)?;
        tables.insert("upstreams".to_owned(), upstreams);
        if providers.is_empty() {
            return Ok(());
        }
        let own = tables.entry("providers");
        let own = own.or_insert_with(|| toml::Table::new().into());
        let Some(own) = own.as_table_mut() else {
            return Err(format!("{named} hold `providers` that is no table"));
        };
        if own.values().any(|kind| kind.get("containerd").is_some()) {
            return Err(format!(
                "this controller runs every role on its own containerd, and takes no provider of a \
                 member's: remove `providers` from your `[controllers.{controller}]`"
            ));
        }
        for (name, brought) in providers {
            if own.contains_key(name.as_str()) {
                return Err(format!(
                    "{named} hold a provider `{name}` already: give the one of your \
                     `[controllers.{controller}.providers.{name}]` another name"
                ));
            }
            let brought = toml::Value::try_from(brought).context(written)?;
            own.insert(name.to_string(), brought);
        }
        Ok(())
    }
}
