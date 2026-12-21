use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use ::host::Source;
use ::host::settings::Envelopes;
use aws::ParameterArn;
use serde::{Deserialize, Serialize};
use voice::Exit;

mod host;
mod job;
mod serve;

pub use host::{active, install, members, release};
pub use job::{LocalHold, Prepared, operator_args, prepare, staging_dir, unit_name};
pub use serve::serve;

pub enum Target {
    Ec2 { settings: ParameterArn },
    Containerd { settings: PathBuf },
}

impl Target {
    pub fn new(kind: Kind, settings: String) -> Result<Self, String> {
        match kind {
            Kind::Ec2 => ParameterArn::try_from(settings).map(|settings| Self::Ec2 { settings }),
            Kind::Containerd => {
                containerd_host::settings(settings).map(|settings| Self::Containerd { settings })
            }
        }
    }

    const fn envelopes(&self) -> Envelopes {
        match self {
            Self::Ec2 { .. } => aws_host::ENVELOPES,
            Self::Containerd { .. } => containerd_host::ENVELOPES,
        }
    }

    fn settings(&self) -> Source {
        match self {
            Self::Ec2 { settings } => Source::Parameter(settings.clone()),
            Self::Containerd { settings } => Source::File(settings.clone()),
        }
    }

    fn check_ports(&self) -> Result<(), String> {
        match self {
            Self::Ec2 { .. } => aws_host::check_ports(),
            Self::Containerd { .. } => Ok(()),
        }
    }

    fn install_links(&self, exe: &Path) -> Result<bool, String> {
        match self {
            Self::Ec2 { .. } => aws_host::install_links(exe),
            Self::Containerd { .. } => Ok(false),
        }
    }

    fn mark_converged(&self, exe: &Path) -> Result<(), String> {
        match self {
            Self::Ec2 { .. } => aws_host::mark_converged(exe),
            Self::Containerd { .. } => Ok(()),
        }
    }

    const fn units(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Ec2 { .. } => &aws_host::UNITS,
            Self::Containerd { .. } => &[],
        }
    }

    const fn timers(&self) -> &'static [&'static str] {
        match self {
            Self::Ec2 { .. } => &aws_host::TIMERS,
            Self::Containerd { .. } => &[],
        }
    }

    fn release(&self) -> Result<Exit, String> {
        match self {
            Self::Ec2 { settings } => aws_host::release(settings, &self.install_args()),
            Self::Containerd { .. } => Err(
                "`pumpkin-admin release` syncs releases only on an EC2 controller, not containerd"
                    .to_owned(),
            ),
        }
    }

    fn install_args(&self) -> [OsString; 4] {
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

    fn private_ipv4(&self) -> Result<Option<Ipv4Addr>, String> {
        match self {
            Self::Ec2 { .. } => aws_host::private_ipv4().map(Some),
            Self::Containerd { .. } => Ok(None),
        }
    }

    fn public_ipv4(&self) -> Result<Ipv4Addr, String> {
        match self {
            Self::Ec2 { .. } => aws_host::public_ipv4(),
            Self::Containerd { .. } => containerd_host::public_ipv4(),
        }
    }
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
}
