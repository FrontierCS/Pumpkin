//! The host file, [`FILE`], says what the controller's host knows of its deployment.
//! `pumpkin-admin install` writes it, and the host's units and its jobs read it. It holds the
//! controller's target ([`Target`]) and where its settings are. It holds no secret, so any user may
//! read it.
// Installers keep their units' inputs in a file at a fixed path. k3s keeps its environment file,
// and kubeadm the kubelet's configuration:
// https://github.com/k3s-io/k3s/blob/647ad6706757349803c34d1e33bc3e7384c68544/install.sh#L1027-L1033
// https://github.com/kubernetes/kubernetes/blob/8db047b9682a763d9110f321919afdd6e522fe72/cmd/kubeadm/app/constants/constants.go#L303-L308

use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::{fs, io};

use aws::ParameterArn;
use serde::{Deserialize, Serialize};
use stdx::Context as _;

use crate::job::{CONTAINERD, EC2, Envelopes, Source};

const DIR: &str = "/etc/pumpkin";

const FILE: &str = "/etc/pumpkin/controller.toml";

pub enum Target {
    Ec2 { settings: ParameterArn },
    Containerd { settings: PathBuf },
}

impl Target {
    pub fn new(kind: Kind, settings: String) -> Result<Self, String> {
        match kind {
            Kind::Ec2 => ParameterArn::try_from(settings).map(|settings| Self::Ec2 { settings }),
            Kind::Containerd if settings.starts_with('/') => Ok(Self::Containerd {
                settings: settings.into(),
            }),
            Kind::Containerd => Err(format!(
                "`{}` is no absolute path: name the file of the controller's settings by one",
                settings.escape_debug()
            )),
        }
    }

    pub(crate) const fn envelopes(&self) -> Envelopes {
        match self {
            Self::Ec2 { .. } => EC2,
            Self::Containerd { .. } => CONTAINERD,
        }
    }

    pub(crate) fn settings(&self) -> Source {
        match self {
            Self::Ec2 { settings } => Source::Parameter(settings.clone()),
            Self::Containerd { settings } => Source::File(settings.clone()),
        }
    }

    pub(super) const fn syncs_release(&self) -> bool {
        match self {
            Self::Ec2 { .. } => true,
            Self::Containerd { .. } => false,
        }
    }

    pub(super) fn install_args(&self) -> [OsString; 4] {
        let (kind, settings) = match self {
            Self::Ec2 { settings } => ("ec2", OsString::from(settings.as_str())),
            Self::Containerd { settings } => ("containerd", settings.as_os_str().to_owned()),
        };
        [
            OsString::from("install"),
            OsString::from(kind),
            OsString::from("--settings"),
            settings,
        ]
    }

    pub(super) const fn idles(&self) -> bool {
        match self {
            Self::Ec2 { .. } => true,
            Self::Containerd { .. } => false,
        }
    }

    pub(super) const fn checks_gateway_ports(&self) -> bool {
        match self {
            Self::Ec2 { .. } => true,
            Self::Containerd { .. } => false,
        }
    }

    pub(crate) fn local_ipv4(&self) -> Result<Ipv4Addr, String> {
        match self {
            Self::Ec2 { .. } => aws::imds::Imds::ec2().local_ipv4(),
            Self::Containerd { .. } => Err(no_imds("private IPv4 address")),
        }
    }

    pub(crate) fn public_ipv4(&self) -> Result<Ipv4Addr, String> {
        match self {
            Self::Ec2 { .. } => aws::imds::Imds::ec2().public_ipv4(),
            Self::Containerd { .. } => Err(no_imds("public IPv4 address")),
        }
    }
}

fn no_imds(what: &str) -> String {
    format!(
        "a containerd controller has no EC2 instance metadata service for its {what}: run jobs \
         that need one on an EC2 controller"
    )
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Ec2,
    Containerd,
}

impl Kind {
    pub const ALL: &[Self] = &[Self::Ec2, Self::Containerd];

    pub fn name(self) -> &'static str {
        match self {
            Self::Ec2 => "ec2",
            Self::Containerd => "containerd",
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Self::Ec2 => {
                "An EC2 instance that deploy/aws made. It stops once idle, and a client starts it \
                 again"
            }
            Self::Containerd => {
                "The container that deploy/containerd makes. It never stops by itself"
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
struct HostFile {
    target: Option<Kind>,
    settings: String,
}

pub(crate) fn target() -> Result<Target, String> {
    target_if_present()?.ok_or_else(|| {
        format!(
            "{FILE} is missing, and it names the controller's settings: the controller's admin \
             writes it with `sudo pumpkin-admin install`"
        )
    })
}

pub(crate) fn target_if_present() -> Result<Option<Target>, String> {
    let path = Path::new(FILE);
    let again = "the controller's admin writes it again with `sudo pumpkin-admin install`";
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context(path.display()),
    };
    let refused = |error: String| format!("{} is refused: {error}: {again}", path.display());
    let HostFile { target, settings } = toml::from_str(&text)
        .map_err(|error: toml::de::Error| refused(error.to_string().trim_end().to_owned()))?;
    Target::new(target.unwrap_or(Kind::Ec2), settings)
        .map(Some)
        .map_err(refused)
}

pub(super) fn write(target: &Target) -> Result<bool, String> {
    let path = Path::new(FILE);
    super::searchable(Path::new(DIR))?;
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
