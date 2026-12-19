use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::controller;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientParts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) modal: Option<modal::ClientPart>,
}

macro_rules! kinds {
    ($($kind:ident = $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum ClientPartKind {
            $(#[serde(rename = $name)] $kind,)*
        }

        impl ClientPartKind {
            const ALL: &[Self] = &[$(Self::$kind,)*];

            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$kind => $name,)*
                }
            }
        }
    };
}

kinds! {
    Modal = "modal",
}

enum Part<'a> {
    Modal(&'a modal::ClientPart),
}

impl ClientParts {
    pub fn stand_ins(settings: &toml::Table) -> Self {
        Self {
            modal: named_in(settings, ClientPartKind::Modal).then(modal::ClientPart::stand_in),
        }
    }

    pub fn credentials(
        &self,
        controller: &controller::Name,
    ) -> Result<BTreeMap<ClientPartKind, Vec<u8>>, String> {
        let mut credentials = BTreeMap::new();
        for part in self.parts() {
            let kind = part.kind();
            let instead = format!("remove `[controllers.{controller}.{}]`", kind.name());
            let read = match part {
                Part::Modal(_) => modal::ClientPart::credentials(&instead)?,
            };
            credentials.extend(read.map(|read| (kind, read)));
        }
        Ok(credentials)
    }

    pub fn kinds(&self) -> impl Iterator<Item = ClientPartKind> {
        self.parts().into_iter().map(|part| part.kind())
    }

    pub fn complete(
        &self,
        tables: &mut toml::Table,
        credentials: &BTreeMap<ClientPartKind, PathBuf>,
        public_ipv4: &Result<Ipv4Addr, String>,
        named: &str,
    ) -> Result<(), String> {
        let parts = self.parts();
        let brought: BTreeSet<ClientPartKind> = parts.iter().map(Part::kind).collect();
        for kind in ClientPartKind::ALL
            .iter()
            .filter(|kind| !brought.contains(kind))
        {
            crate::remove_providers(tables, *kind);
        }
        for part in parts {
            let kind = part.kind();
            let providers = providers(tables, kind);
            let credentials = credentials.get(&kind).map(PathBuf::as_path);
            match part {
                Part::Modal(part) => part.complete(providers, credentials, public_ipv4, named)?,
            }
        }
        Ok(())
    }

    fn parts(&self) -> Vec<Part<'_>> {
        let Self { modal } = self;
        modal.iter().map(Part::Modal).collect()
    }
}

impl Part<'_> {
    fn kind(&self) -> ClientPartKind {
        match self {
            Self::Modal(_) => ClientPartKind::Modal,
        }
    }
}

impl ClientPartKind {
    pub(crate) fn beside_address(self, controller: &controller::Name) -> Result<(), String> {
        match self {
            Self::Modal => modal::ClientPart::beside_address(controller),
        }
    }
}

fn named_in(settings: &toml::Table, kind: ClientPartKind) -> bool {
    let providers = settings.get("providers").and_then(toml::Value::as_table);
    (providers.into_iter().flatten()).any(|(_, kinds)| kinds.get(kind.name()).is_some())
}

fn providers(tables: &mut toml::Table, kind: ClientPartKind) -> Vec<(&str, &mut toml::Table)> {
    let providers = tables
        .get_mut("providers")
        .and_then(toml::Value::as_table_mut);
    (providers.into_iter().flatten())
        .filter_map(|(name, kinds)| {
            let settings = kinds.get_mut(kind.name())?.as_table_mut()?;
            Some((name.as_str(), settings))
        })
        .collect()
}
