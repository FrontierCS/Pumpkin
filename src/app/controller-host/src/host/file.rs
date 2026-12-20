use std::path::Path;
use std::{fs, io};

use serde::{Deserialize, Serialize};
use stdx::Context as _;

use crate::{Kind, Target};

const DIR: &str = "/etc/pumpkin";

const FILE: &str = "/etc/pumpkin/controller.toml";

#[derive(Deserialize, Serialize)]
struct HostFile {
    target: Option<Kind>,
    settings: String,
}

pub fn target() -> Result<Target, String> {
    let path = Path::new(FILE);
    let again = "the controller's admin writes it again with `sudo pumpkin-admin install`";
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(format!(
                "{FILE} is missing, and it names the controller's settings: the controller's admin \
                 writes it with `sudo pumpkin-admin install`"
            ));
        }
        Err(error) => return Err(error).context(path.display()),
    };
    let refused = |error: String| format!("{} is refused: {error}: {again}", path.display());
    let HostFile { target, settings } = toml::from_str(&text)
        .map_err(|error: toml::de::Error| refused(error.to_string().trim_end().to_owned()))?;
    Target::new(target.unwrap_or(Kind::Ec2), settings).map_err(refused)
}

pub fn write(target: &Target) -> Result<bool, String> {
    let path = Path::new(FILE);
    host::searchable(Path::new(DIR))?;
    let file = match target {
        Target::Ec2 { settings } => HostFile {
            target: Some(Kind::Ec2),
            settings: settings.to_string(),
        },
        Target::Containerd { settings } => HostFile {
            target: Some(Kind::Containerd),
            settings: settings.to_string_lossy().into_owned(),
        },
    };
    let text = toml::to_string(&file).map_err(|error| format!("writing the host file: {error}"))?;
    super::wrote(path, text.as_bytes(), 0o644)
}
