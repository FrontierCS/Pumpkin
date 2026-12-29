use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use schema::ir::Name;
use serde::{Deserialize, Serialize};
use stdx::Context as _;

use crate::SandboxClass;
use crate::helper::Profile;

#[derive(Clone, Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a table of the `profile` and `classes` that the client brings to the controller's \
                 Modal providers"
)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ClientPart {
    /// The profile in Modal's configuration file, ~/.modal.toml, whose section each run is sent
    /// if the file has it. Its workspace is one that the controller's deployment admits.
    profile: Profile,
    /// As a Modal provider's `classes`.
    classes: BTreeMap<Name, SandboxClass>,
}

const GIVEN: [&str; 3] = ["profile", "classes", "config"];

impl ClientPart {
    pub fn credentials(&self, instead: &str) -> Result<Option<Vec<u8>>, String> {
        let path = workspace::home(instead)?.join(".modal.toml");
        if !path.try_exists().context(path.display())? {
            return Ok(None);
        }
        let read = fs::read(&path).map_err(|error| {
            format!(
                "Modal's configuration file {} can't be read ({error}): let this user read it",
                path.display()
            )
        })?;
        let Some(alone) = self.profile.alone_in(read) else {
            return Ok(None);
        };
        let written = toml::to_string(&alone)
            .map_err(|error| format!("writing Modal's profile `{}`: {error}", self.profile))?;
        Ok(Some(written.into_bytes()))
    }

    pub fn complete(
        &self,
        providers: Vec<(&str, &mut toml::Table)>,
        config: Option<&Path>,
        named: &str,
    ) -> Result<(), String> {
        if providers.is_empty() {
            return Err(format!(
                "{named} name no Modal provider, which the `modal` of the client's controller \
                 completes: ask the controller's admin to set Modal up, or remove that `modal`"
            ));
        }
        let written = |error: toml::ser::Error| format!("writing the job's configuration: {error}");
        let classes = toml::Value::try_from(&self.classes).map_err(written)?;
        let mut given = toml::Table::from_iter([
            ("profile".to_owned(), self.profile.to_string().into()),
            ("classes".to_owned(), classes),
        ]);
        if let Some(config) = config {
            let config = config.to_string_lossy().into_owned();
            given.insert("config".to_owned(), config.into());
        }
        for (_, settings) in providers {
            settings.retain(|key, _| !GIVEN.contains(&key));
            settings.extend(given.clone());
        }
        Ok(())
    }
}
