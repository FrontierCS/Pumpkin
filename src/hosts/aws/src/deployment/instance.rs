use std::net::Ipv4Addr;

use aws::ec2::{InstanceState, State};
use aws::{InstanceProfile, Problem};
use serde::Deserialize;

pub struct Described {
    pub instance: Instance,
    pub profile: Option<Result<InstanceProfile, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Instance {
    #[serde(rename = "InstanceId")]
    pub id: String,
    pub state: InstanceState,
    public_ip_address: Option<Ipv4Addr>,
    pub iam_instance_profile: Option<ProfileNamed>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ProfileNamed {
    pub arn: String,
}

impl Described {
    pub fn problems(&self, resource: &str) -> Vec<Problem> {
        let mut problems = Vec::new();
        match &self.profile {
            None => problems.push(Problem::new(
                resource,
                "it has no instance profile, whose role its jobs call AWS with: apply deploy/aws, \
                 which gives it one",
            )),
            Some(Err(error)) => {
                problems.push(Problem::unread(
                    resource,
                    "reading its instance profile",
                    error,
                ));
            }
            Some(Ok(profile)) if profile.roles.is_empty() => problems.push(Problem::new(
                resource,
                format!(
                    "its instance profile {} holds no role: give it the controller's, as \
                     deploy/aws does",
                    profile.arn
                ),
            )),
            Some(Ok(_)) => {}
        }
        // An apply leaves the instance's public address as it is, so a hand edit holds until the
        // instance is replaced.
        if self.instance.state.name == State::Running && self.instance.public_ip_address.is_none() {
            problems.push(Problem::new(
                resource,
                "it runs with no public IPv4 address, which its jobs reach AWS and Modal \
                 through, and which Modal's tunnels admit: give it one, as its launch by \
                 deploy/aws does",
            ));
        }
        problems
    }

    pub fn unchecked(&self, resource: &str, name: &str) -> Option<Problem> {
        let state = self.instance.state.name;
        let wrong = match state {
            State::Running => return None,
            State::Pending => {
                "it is starting, so its public IPv4 address is unchecked: check again once it runs"
                    .to_owned()
            }
            State::Stopping | State::Stopped | State::ShuttingDown | State::Terminated => format!(
                "it is {state}, so its public IPv4 address is unchecked: run `pumpkin ls \
                 --controller {name}` to start it, then check again"
            ),
        };
        Some(Problem::new(resource, wrong))
    }

    pub fn role(&self) -> Option<&str> {
        let Some(Ok(profile)) = &self.profile else {
            return None;
        };
        // IAM holds an instance profile to one role at most.
        let [role] = &profile.roles[..] else {
            return None;
        };
        Some(&role.arn)
    }
}

#[cfg(test)]
mod tests;
