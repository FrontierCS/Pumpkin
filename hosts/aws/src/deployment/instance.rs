use std::net::Ipv4Addr;

use aws::{InstanceProfile, Problem};
use serde::Deserialize;

pub(crate) struct Described {
    pub(crate) instance: Instance,
    pub(crate) profile: Option<Result<InstanceProfile, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Instance {
    #[serde(rename = "InstanceId")]
    pub(crate) id: String,
    pub(crate) state: State,
    public_ip_address: Option<Ipv4Addr>,
    pub(crate) iam_instance_profile: Option<ProfileNamed>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct State {
    pub(crate) name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ProfileNamed {
    pub(crate) arn: String,
}

impl Described {
    pub(crate) fn problems(&self, resource: &str) -> Vec<Problem> {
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
        if self.instance.state.name == "running" && self.instance.public_ip_address.is_none() {
            problems.push(Problem::new(
                resource,
                "it runs with no public IPv4 address, which its jobs reach AWS and Modal \
                 through, and which Modal's tunnels admit: give it one, as its launch by \
                 deploy/aws does",
            ));
        }
        problems
    }

    pub(crate) fn unchecked(&self, resource: &str, name: &str) -> Option<Problem> {
        let wrong = match self.instance.state.name.as_str() {
            "running" => return None,
            "pending" => {
                "it is starting, so its public IPv4 address is unchecked: check again once it runs"
                    .to_owned()
            }
            state => format!(
                "it is {state}, so its public IPv4 address is unchecked: run `pumpkin ls \
                 --controller {name}` to start it, then check again"
            ),
        };
        Some(Problem::new(resource, wrong))
    }

    pub(crate) fn role(&self) -> Option<&str> {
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
