use std::net::Ipv4Addr;
use std::path::PathBuf;

use host::settings::{Envelopes, Version};

pub const ENVELOPES: Envelopes = Envelopes {
    deployment: "deploy/containerd",
    oldest: Version { major: 3, minor: 0 },
    newest: Version { major: 3, minor: 0 },
    update: "the controller's admin upgrades the controller to this release, settings and all, as \
             deploy/containerd's README says",
};

const _: () = assert!(ENVELOPES.one_major());

pub fn settings(settings: String) -> Result<PathBuf, String> {
    if !settings.starts_with('/') {
        return Err(format!(
            "`{}` is no absolute path: name the file of the controller's settings by one",
            settings.escape_debug()
        ));
    }
    Ok(settings.into())
}

pub fn public_ipv4() -> Result<Ipv4Addr, String> {
    Err("a containerd controller can't look up its public IPv4 address".to_owned())
}
