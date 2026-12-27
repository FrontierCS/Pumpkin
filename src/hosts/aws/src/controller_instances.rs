use aws::ec2::State;
use aws::{Bound, Call, Cli};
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

pub fn tag(name: &str) -> String {
    format!("{TAG}={name}")
}

pub fn live(state: State) -> bool {
    match state {
        State::Pending | State::Running | State::Stopping | State::Stopped => true,
        State::ShuttingDown | State::Terminated => false,
    }
}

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
