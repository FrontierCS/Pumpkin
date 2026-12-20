use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;

use schema::ir::Name;
use serde::{Deserialize, Serialize};
use stdx::Context as _;

use crate::helper::Profile;
use crate::{Images, SandboxClass};

#[derive(Clone, Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a table of the `profile` and `classes` that the client brings to the controller's \
                 Modal providers"
)]
pub struct ClientPart {
    /// The profile in Modal's configuration file, ~/.modal.toml, whose section each run is sent
    /// if the file has it. Its workspace is one that deploy/aws's `modal_workspaces` lists.
    profile: Profile,
    /// As a Modal provider's `classes`.
    classes: BTreeMap<Name, SandboxClass>,
}

const GIVEN: [&str; 4] = ["profile", "classes", "config", "dials_from"];

impl ClientPart {
    pub fn beside_address(controller: &impl Display) -> Result<(), String> {
        Err(format!(
            "`[controllers.{controller}]` names `modal` beside `address`, but a Modal provider needs \
             a controller that deploy/aws made: remove `[controllers.{controller}.modal]`"
        ))
    }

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

    pub fn stand_in() -> Self {
        Self {
            profile: Profile::from("check"),
            classes: BTreeMap::new(),
        }
    }

    pub fn complete(
        &self,
        providers: Vec<(&str, &mut toml::Table)>,
        config: Option<&Path>,
        public_ipv4: &Result<Ipv4Addr, String>,
        named: &str,
    ) -> Result<(), String> {
        if providers.is_empty() {
            return Err(format!(
                "{named} name no Modal provider, whose `images` the client's controller's `modal` \
                 needs: list the profile's workspace in deploy/aws's `modal_workspaces`, and apply it"
            ));
        }
        for (name, settings) in &providers {
            let Some(images) = settings.get("images") else {
                return Err(format!(
                    "{named} hold Modal provider `{name}` with no `images`: give it the `images` \
                     that deploy/aws writes"
                ));
            };
            images.clone().try_into::<Images>().map_err(|error| {
                let error = error.to_string().trim_end().replace('\n', " ");
                format!(
                    "{named} hold Modal provider `{name}`, whose `images` are refused ({error}): \
                     correct them as deploy/aws writes them"
                )
            })?;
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
        let dials_from = public_ipv4.clone().map_err(|error| {
            format!(
                "Modal's sandboxes take connections only from the controller's public IPv4 address, \
                 and {error}: bring Modal's part to a controller that deploy/aws made"
            )
        })?;
        given.insert("dials_from".to_owned(), dials_from.to_string().into());
        for (_, settings) in providers {
            settings.retain(|key, _| !GIVEN.contains(&key));
            settings.extend(given.clone());
        }
        Ok(())
    }
}
