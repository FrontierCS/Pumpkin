use std::path::Path;

use members::Members;
use voice::Exit;

use super::deployment::Deployment;
use crate::machine;

const DIR: &str = "/etc/ssh/pumpkin";

pub const MEMBERS: &str = "/etc/ssh/pumpkin/members";

pub fn members() -> Result<Exit, String> {
    super::as_root("members")?;
    copy(&Deployment::read()?)?;
    Ok(Exit::Success)
}

pub fn copy(deployment: &Deployment) -> Result<(), String> {
    let list = deployment.members().map_err(|error| {
        format!(
            "reading the list of the controller's members failed: {error}; until it is read, \
             their keys stay as last copied"
        )
    })?;
    let keys = Members::parse(&list).map_err(|why| {
        format!(
            "the list of the controller's members is refused: {why}; none of its keys is copied"
        )
    })?;
    machine::searchable(Path::new(DIR))?;
    super::wrote(Path::new(MEMBERS), keys.authorized_keys().as_bytes(), 0o644)?;
    Ok(())
}
