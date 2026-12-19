//! Finding a controller's EC2 instances by the tag that `deploy/aws` puts on them, valued with the
//! controller's name.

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
pub fn tagged(name: &str) -> String {
    format!("Name=tag:{TAG},Values={name}")
}

/// The tag of controller `name`'s instance, as `key=value`.
pub fn tag(name: &str) -> String {
    format!("{TAG}={name}")
}

/// Whether an instance in `state`, as EC2 names it, is live. An instance is live unless it is
/// `shutting-down` or `terminated`.
pub fn live(state: &str) -> bool {
    !matches!(state, "shutting-down" | "terminated")
}

/// The instances that `filter` matches, each as `T` reads what `aws ec2 describe-instances` prints
/// of it, by `call`.
pub fn instances<T: DeserializeOwned>(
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
