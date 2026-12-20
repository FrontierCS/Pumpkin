use aws::iam::Call;
use aws::{Bound, Cli};
use serde::Deserialize;
use serde::de::DeserializeOwned;

const TAG: &str = "pumpkin:controller";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reservations<T> {
    reservations: Vec<Reservation<T>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reservation<T> {
    instances: Vec<T>,
}

/// The filter of `aws ec2 describe-instances` that matches the instances of controller `name` by
/// their tag. It matches terminated instances too.
pub(crate) fn tagged(name: &str) -> String {
    format!("Name=tag:{TAG},Values={name}")
}

pub(crate) fn tag(name: &str) -> String {
    format!("{TAG}={name}")
}

pub(crate) fn live(state: &str) -> bool {
    !matches!(state, "shutting-down" | "terminated")
}

pub(crate) fn instances<T: DeserializeOwned>(
    cli: &Cli,
    call: &'static Call,
    filter: &str,
) -> Result<Vec<T>, String> {
    let found: Reservations<T> = cli.json(call, &["--filters", filter], Bound::Call)?;
    Ok(found
        .reservations
        .into_iter()
        .flat_map(|found| found.instances)
        .collect())
}
