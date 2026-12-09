//! The calls that `pumpkin`'s own code makes on AWS, and each principal's policy ([`policy`]).
//!
//! A principal's policy is what IAM must allow of each call that it makes. The controller's role
//! makes its jobs' calls: they run the providers and read their settings. The providers'
//! other principals make their own calls. A client's calls reach its controller.

use aws::Operation;
use aws::iam::{self, Allow, Call, Ecr, Fill, Placeholder, Resource};
use clap::ValueEnum;

/// A principal of a deployment of the controller, or a part of one, whose policy
/// `pumpkin-admin policy` prints.
#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Principal {
    /// The controller's role: its jobs' providers and their settings.
    Controller,
    /// The role of the EC2 timer, which terminates instances.
    Timer,
    /// The EC2 provider's instances' role, which pulls their images.
    Sandbox,
    /// The role that Modal assumes to import the roles' images.
    ModalPull,
    /// What a machine whose configuration names `[controllers.<name>]` needs.
    Client,
    /// What `pumpkin-admin check` needs to read the deployment.
    Check,
}

pub(crate) const SETTINGS: Placeholder = Placeholder::new(
    "settings_parameter_arn",
    "the ARN of the SSM parameter of the controller's settings",
);

pub(crate) const CONTROLLER: Placeholder = Placeholder::new(
    "controller_instance_arn",
    "the ARN of the controller's instance",
);

pub(crate) const MEMBERS: Placeholder = Placeholder::new(
    "members_parameter_arn",
    "the ARN of the SSM parameter of the controller's members",
);

pub(crate) const CACHE_REPOSITORY: Placeholder = Placeholder::new(
    "cache_repository_arn",
    "the ARN of the controller's build cache repository",
);

pub(crate) const MODAL_REPOSITORY: Placeholder = Placeholder::new(
    "modal_repository_arn",
    "the ARN of the repository that Modal imports images from",
);

pub(crate) const MODAL_PULL_ROLE: Placeholder = Placeholder::new(
    "modal_pull_role_arn",
    "the ARN of the role that Modal assumes to import images",
);

const CACHE_REPOSITORIES: &[Resource] = &[Resource::Arn(&CACHE_REPOSITORY)];
const MODAL_REPOSITORIES: &[Resource] = &[Resource::Arn(&MODAL_REPOSITORY)];
const CACHE_ECR: Ecr = Ecr::push_pull(CACHE_REPOSITORIES);
const MODAL_ECR: Ecr = Ecr::push_pull(MODAL_REPOSITORIES);
const MODAL_PULL: Ecr = Ecr::pull(MODAL_REPOSITORIES);

impl Principal {
    /// Its name, as `pumpkin-admin policy` takes it.
    pub(crate) fn name(self) -> String {
        let Some(name) = self.to_possible_value() else {
            unreachable!("every principal is a value of the command line's");
        };
        name.get_name().to_owned()
    }
}

/// The calls of a job of its own.
pub(crate) struct Job {
    pub(crate) settings: Call,
}

const READ_SETTINGS: Allow = Allow::new(&["ssm:GetParameter"], &[Resource::Arn(&SETTINGS)]);

pub(crate) const JOB: Job = Job {
    settings: Call::new(Operation::SsmGetParameter, READ_SETTINGS),
};

/// The calls of the controller's host.
pub(crate) struct Host {
    /// Reads the settings, whose `[deployment]` names the members' keys.
    pub(crate) settings: Call,
    /// Reads the members' keys.
    pub(crate) members: Call,
}

pub(crate) const HOST: Host = Host {
    settings: Call::new(Operation::SsmGetParameter, READ_SETTINGS),
    members: Call::new(Operation::SsmGetParameter, READ_MEMBERS),
};

const READ_MEMBERS: Allow = Allow::new(&["ssm:GetParameter"], &[Resource::Arn(&MEMBERS)]);

/// The calls of a client on its controller's instance.
pub(crate) struct Client {
    pub(crate) describe: Call,
    pub(crate) start: Call,
}

pub(crate) const CLIENT: Client = Client {
    describe: Call::new(
        Operation::Ec2DescribeInstances,
        Allow::new(&["ec2:DescribeInstances"], &[Resource::Any]),
    ),
    start: Call::new(
        Operation::Ec2StartInstances,
        Allow::new(&["ec2:StartInstances"], &[Resource::Arn(&CONTROLLER)]),
    ),
};

/// The calls that `pumpkin-admin check` makes of its own. Each is a read.
pub(crate) struct Check {
    pub(crate) settings: Call,
    pub(crate) members: Call,
    /// Finds the controller's instance by its tag.
    pub(crate) instances: Call,
    /// Reads the controller's instance profile, for its role.
    pub(crate) profile: Call,
    /// Simulates a principal's policy.
    pub(crate) simulate: Call,
}

pub(crate) const CHECK: Check = Check {
    settings: Call::new(Operation::SsmGetParameter, READ_SETTINGS),
    members: Call::new(Operation::SsmGetParameter, READ_MEMBERS),
    instances: Call::new(
        Operation::Ec2DescribeInstances,
        Allow::new(&["ec2:DescribeInstances"], &[Resource::Any]),
    ),
    profile: Call::new(
        Operation::IamGetInstanceProfile,
        Allow::new(
            &["iam:GetInstanceProfile"],
            &[Resource::Arn(&CONTROLLER_PROFILE)],
        ),
    ),
    simulate: Call::new(
        Operation::IamSimulatePrincipalPolicy,
        Allow::new(
            &["iam:SimulatePrincipalPolicy"],
            &[
                Resource::Arn(&CONTROLLER_ROLE),
                Resource::Arn(&ec2::iam::TIMER_ROLE),
                Resource::Arn(&ec2::iam::SANDBOX_ROLE),
                Resource::Arn(&MODAL_PULL_ROLE),
            ],
        ),
    ),
};

const CONTROLLER_PROFILE: Placeholder = Placeholder::new(
    "controller_profile_arn",
    "the ARN of the controller's instance profile",
);

const CONTROLLER_ROLE: Placeholder =
    Placeholder::new("controller_role_arn", "the ARN of the controller's role");

/// What IAM must allow `principal`.
// A call that its crate declares but lists in no principal's statements compiles all the same.
// IAM then refuses it with `AccessDenied` once a deployment applies these policies.
pub(crate) fn allows(principal: Principal) -> Vec<&'static Allow> {
    match principal {
        Principal::Controller => controller(true, true),
        Principal::Timer => ec2::iam::timer().collect(),
        Principal::Sandbox => ec2::iam::sandbox().collect(),
        Principal::ModalPull => MODAL_PULL.allows().collect(),
        Principal::Client => {
            let Client { describe, start } = &CLIENT;
            [describe, start]
                .into_iter()
                .flat_map(Call::allows)
                .collect()
        }
        Principal::Check => {
            let Check {
                settings,
                members,
                instances,
                profile,
                simulate,
            } = &CHECK;
            [settings, members, instances, profile, simulate]
                .into_iter()
                .flat_map(Call::allows)
                .chain(ec2::iam::checker())
                .collect()
        }
    }
}

/// What IAM must allow the controller's role, whose jobs publish to Modal's ECR repository if
/// `runs_modal` and to an ECR build cache repository if `uses_cache`.
pub(crate) fn controller(runs_modal: bool, uses_cache: bool) -> Vec<&'static Allow> {
    let Job { settings } = &JOB;
    let Host {
        settings: host_settings,
        members,
    } = &HOST;
    let cache_access = uses_cache.then(|| CACHE_ECR.allows()).into_iter().flatten();
    let modal_access = runs_modal.then(|| MODAL_ECR.allows()).into_iter().flatten();
    (ec2::iam::caller())
        .chain(cache_access)
        .chain(modal_access)
        .chain(settings.allows())
        .chain(host_settings.allows())
        .chain(members.allows())
        .collect()
}

/// `principal`'s policy, as IAM's JSON, with each value that only a deployment knows as
/// Terraform's `templatefile` takes it.
pub(crate) fn policy(principal: Principal) -> String {
    iam::policy(&allows(principal))
}

/// The help of `pumpkin-admin policy`'s placeholders. It says what each stands for, and which
/// each principal's policy holds.
pub(crate) fn placeholders() -> String {
    let principals = Principal::value_variants().iter();
    let all: Vec<&Allow> = principals
        .clone()
        .flat_map(|principal| allows(*principal))
        .collect();
    let mut lines = vec![
        "Placeholders, which `templatefile` fills with a string where a policy holds".to_owned(),
        "${name}, and with a list where it holds ${jsonencode(name)}:".to_owned(),
    ];
    for (name, Fill { about, list }) in iam::placeholders(&all) {
        let about = if list {
            format!("a list of {about}")
        } else {
            about.to_owned()
        };
        lines.extend(wrapped(&format!("  {name}:"), about.split(' ')));
    }
    lines.push(String::new());
    lines.push("Each principal's placeholders:".to_owned());
    for principal in principals {
        let names: Vec<&str> = iam::placeholders(&allows(*principal)).into_keys().collect();
        let joined = names.join(", ");
        lines.extend(wrapped(
            &format!("  {}:", principal.name()),
            joined.split(' '),
        ));
    }
    lines.join("\n")
}

/// `words` after `head`, a space between each two, in lines of 80 columns at most. A longer word
/// takes a line of its own. Each line after the first is indented by 4.
fn wrapped<'a>(head: &str, words: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut lines = vec![head.to_owned()];
    for word in words {
        let Some(line) = lines.last_mut() else {
            unreachable!("the lines start with the head's");
        };
        if line.len() + 1 + word.len() > 80 {
            lines.push(format!("    {word}"));
        } else {
            line.push(' ');
            line.push_str(word);
        }
    }
    lines
}
