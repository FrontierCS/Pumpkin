//! The read of the envelope that the provider's [`Settings`] name, which fills the placeholders of
//! the provider's policies for their simulation ([`fill`]).
//!
//! The settings give the timer's role and group, the launch templates and the repositories. Each
//! class's launch template, at the version the settings name, gives the instance types. The one
//! instance profile that the templates name gives itself and its role. What else the envelope
//! holds, an apply of deploy/aws makes as the provider relies on, and the provider's own calls
//! fail on what a hand edit breaks.

use aws::ec2::LaunchTemplateData;
use aws::iam::Filling;
use aws::{Bound, Client, EcrHost, InstanceProfile, Problem, Region};
use engine::RegistryConfig;
use schema::ir::Name;
use templates::Named;

use crate::iam::{
    CHECKS, INSTANCE_TYPES, LAUNCH_TEMPLATES, ROLES_REPOSITORY, SANDBOX_PROFILE, SANDBOX_ROLE,
    SANDBOXD_REPOSITORY, TIMER_GROUP, TIMER_ROLE,
};
use crate::{Images, InstanceClass, Settings, Timer};

mod templates;

/// Fills in `filling` the placeholders of the provider's policies with what they stand for in the
/// envelope that `settings` name, with read-only calls on AWS. Returns a problem for each read
/// that fails.
pub fn fill(settings: &Settings, registry: &RegistryConfig, filling: &mut Filling) -> Vec<Problem> {
    fill_with(settings, registry, filling, |region| {
        Client::connect(region.clone())
    })
}

#[doc(hidden)]
pub fn fill_with_client(
    client: Client,
    settings: &Settings,
    registry: &RegistryConfig,
    filling: &mut Filling,
) -> Vec<Problem> {
    fill_with(settings, registry, filling, |_| Ok(client))
}

fn fill_with(
    settings: &Settings,
    registry: &RegistryConfig,
    filling: &mut Filling,
    connect: impl FnOnce(&Region) -> Result<Client, String>,
) -> Vec<Problem> {
    let Settings {
        region,
        classes,
        images: Images {
            roles, sandboxd, ..
        },
        timer: Timer { group, role_arn },
    } = settings;
    filling.set(&TIMER_ROLE, role_arn.as_str().to_owned());
    filling.set(&TIMER_GROUP, group.0.clone());
    let arns = (classes.values())
        .map(|class| filling.arn("ec2", &format!("launch-template/{}", class.template.0)));
    filling.list(&LAUNCH_TEMPLATES, arns.collect());
    if let Some(ecr) = EcrHost::parse(registry.address.host()) {
        filling.set(&ROLES_REPOSITORY, ecr.repository_arn(roles.as_str()));
        filling.set(&SANDBOXD_REPOSITORY, ecr.repository_arn(sandboxd.as_str()));
    }
    let client = match connect(region) {
        Ok(client) => client,
        Err(error) => return vec![Problem::new("the EC2 provider's envelope", error)],
    };
    let mut problems = Vec::new();
    let mut templates = Vec::new();
    for (name, class) in classes {
        match template(&client, class) {
            Ok(data) => templates.push(data),
            Err(error) => {
                problems.push(Problem::unread(named(name, class), "describing it", error));
            }
        }
    }
    let Named {
        instance_types,
        profiles,
    } = templates::named(&templates);
    // With no type to fill, the launch's statement goes unsimulated, not simulated for no type.
    if !instance_types.is_empty() {
        filling.list(&INSTANCE_TYPES, instance_types.into_iter().collect());
    }
    // Templates that name no profile, or several, leave the profile's statements unsimulated.
    let profiles: Vec<String> = profiles.into_iter().collect();
    if let [profile] = &profiles[..] {
        match client.iam_get_instance_profile(&CHECKS.profile, profile, Bound::Call) {
            // IAM holds an instance profile to one role at most.
            Ok(InstanceProfile { arn, roles }) => {
                if let [role] = &roles[..] {
                    filling.set(&SANDBOX_PROFILE, arn);
                    filling.set(&SANDBOX_ROLE, role.arn.clone());
                }
            }
            Err(error) => problems.push(Problem::unread(
                format!("instance profile {profile}"),
                "reading it",
                error,
            )),
        }
    }
    problems
}

fn template(client: &Client, class: &InstanceClass) -> Result<LaunchTemplateData, String> {
    let mut versions = client
        .ec2_describe_launch_template_versions(
            &CHECKS.templates,
            &class.template.0,
            class.version.get(),
            Bound::Call,
        )
        .map_err(|error| error.to_string())?;
    if versions.len() != 1 {
        return Err(format!(
            "expected exactly 1 launch template version for `{}` version {}, got {}",
            class.template.0,
            class.version,
            versions.len()
        ));
    }
    Ok(versions.remove(0))
}

/// How a problem names the template of class `class`, whose settings are `settings`.
fn named(class: &Name, settings: &InstanceClass) -> String {
    let InstanceClass {
        template, version, ..
    } = settings;
    format!(
        "launch template {}, version {version}, of class `{class}`",
        template.0
    )
}
