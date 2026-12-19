use std::path::Path;

use aws_host::iam::HOST;
use host::settings::{self, Deployment};
use members::Members;
use voice::Exit;

use super::Target;

const DIR: &str = "/etc/ssh/pumpkin";

pub(super) const MEMBERS: &str = "/etc/ssh/pumpkin/members";

pub fn members() -> Result<Exit, String> {
    copy(&super::target()?)?;
    Ok(Exit::Success)
}

pub(super) fn copy(target: &Target) -> Result<(), String> {
    let Deployment {
        name,
        members,
        modal_pull_role: _,
        release: _,
    } = deployment(target)?;
    let list = members.read(&HOST.members)?;
    let keys = Members::parse(&list).map_err(|why| {
        format!(
            "the list of controller `{name}`'s members, {members}, is refused: {why}; none of \
             its keys is copied"
        )
    })?;
    host::searchable(Path::new(DIR))?;
    super::wrote(Path::new(MEMBERS), keys.authorized_keys().as_bytes(), 0o644)?;
    Ok(())
}

fn deployment(target: &Target) -> Result<Deployment, String> {
    let settings = target.settings();
    let value = settings.read(&HOST.settings)?;
    let named = format!("the controller's settings, {settings},");
    let tables = settings::tables(&value, &named);
    let tables = tables.map_err(|error| format!("{error}: correct them"));
    let envelopes = target.envelopes();
    let deployment =
        tables.and_then(|mut tables| settings::deployment(&mut tables, &named, envelopes));
    let (_, deployment) = deployment
        .map_err(|error| format!("{error}; until then, the members' keys stay as last copied"))?;
    Ok(deployment)
}
