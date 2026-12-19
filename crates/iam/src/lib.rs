//! The calls that `pumpkin`'s own code makes on AWS, and each principal's policy ([`policy`]).
//!
//! A principal's policy is what IAM must allow of each call that it makes. The controller's role
//! makes its jobs' calls: they run the providers and read their settings. The providers'
//! other principals make their own calls. A client's calls reach its controller.

pub mod controller_instances;

use aws::iam::{self, Allow, Call, Ecr, Fill, Placeholder, Resource};

// Declares `Principal` and `ALL`, its principals in the order listed, as `voice`'s `statuses!`
// declares `Exit`, so a principal added to the list is in both.
macro_rules! principals {
    ($($principal:ident,)*) => {
        /// A principal of a deployment of the controller, or a part of one, whose policy
        /// `pumpkin-admin policy` prints.
        #[derive(Clone, Copy)]
        pub enum Principal {
            $($principal,)*
        }

        impl Principal {
            /// Each, in the order that `pumpkin-admin policy --help` lists them.
            pub const ALL: &[Self] = &[$(Self::$principal,)*];
        }
    };
}

principals! {
    Controller,
    Timer,
    Sandbox,
    ModalPull,
    Client,
    Check,
}

pub const SETTINGS: Placeholder = Placeholder::new(
    "settings_parameter_arn",
    "the ARN of the SSM parameter of the controller's settings",
);

pub const CONTROLLER: Placeholder = Placeholder::new(
    "controller_instance_arn",
    "the ARN of the controller's instance",
);

pub const MEMBERS: Placeholder = Placeholder::new(
    "members_parameter_arn",
    "the ARN of the SSM parameter of the controller's members",
);

pub const CACHE_REPOSITORY: Placeholder = Placeholder::new(
    "cache_repository_arn",
    "the ARN of the controller's build cache repository",
);

pub const MODAL_REPOSITORY: Placeholder = Placeholder::new(
    "modal_repository_arn",
    "the ARN of the repository that Modal imports images from",
);

pub const MODAL_PULL_ROLE: Placeholder = Placeholder::new(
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
    pub fn name(self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::Timer => "timer",
            Self::Sandbox => "sandbox",
            Self::ModalPull => "modal-pull",
            Self::Client => "client",
            Self::Check => "check",
        }
    }

    /// What it is, as `pumpkin-admin policy --help` says.
    pub fn about(self) -> &'static str {
        match self {
            Self::Controller => "The controller's role: its jobs' providers and their settings",
            Self::Timer => "The role of the EC2 timer, which terminates instances",
            Self::Sandbox => "The EC2 provider's instances' role, which pulls their images",
            Self::ModalPull => "The role that Modal assumes to import the roles' images",
            Self::Client => "What a machine whose configuration names `[controllers.<name>]` needs",
            Self::Check => "What `pumpkin-admin check` needs to read the deployment",
        }
    }
}

/// The calls of a job of its own.
pub struct Job {
    pub settings: Call,
}

const READ_SETTINGS: Allow = Allow::new(&["ssm:GetParameter"], &[Resource::Arn(&SETTINGS)]);

pub const JOB: Job = Job {
    settings: Call::new(["ssm", "get-parameter"], READ_SETTINGS),
};

/// The calls of the controller's host.
pub struct Host {
    /// Reads the settings, whose `[deployment]` names the members' keys.
    pub settings: Call,
    /// Reads the members' keys.
    pub members: Call,
}

pub const HOST: Host = Host {
    settings: Call::new(["ssm", "get-parameter"], READ_SETTINGS),
    members: Call::new(["ssm", "get-parameter"], READ_MEMBERS),
};

const READ_MEMBERS: Allow = Allow::new(&["ssm:GetParameter"], &[Resource::Arn(&MEMBERS)]);

/// The calls of a client on its controller's instance.
pub struct Client {
    pub describe: Call,
    pub start: Call,
}

pub const CLIENT: Client = Client {
    describe: Call::new(
        ["ec2", "describe-instances"],
        Allow::new(&["ec2:DescribeInstances"], &[Resource::Any]),
    ),
    start: Call::new(
        ["ec2", "start-instances"],
        Allow::new(&["ec2:StartInstances"], &[Resource::Arn(&CONTROLLER)]),
    ),
};

/// The calls that `pumpkin-admin check` makes of its own. Each is a read.
pub struct Check {
    pub settings: Call,
    pub members: Call,
    /// Finds the controller's instance by its tag.
    pub instances: Call,
    /// Reads the controller's instance profile, for its role.
    pub profile: Call,
    /// Simulates a principal's policy.
    pub simulate: Call,
}

pub const CHECK: Check = Check {
    settings: Call::new(["ssm", "get-parameter"], READ_SETTINGS),
    members: Call::new(["ssm", "get-parameter"], READ_MEMBERS),
    instances: Call::new(
        ["ec2", "describe-instances"],
        Allow::new(&["ec2:DescribeInstances"], &[Resource::Any]),
    ),
    profile: Call::new(
        ["iam", "get-instance-profile"],
        Allow::new(
            &["iam:GetInstanceProfile"],
            &[Resource::Arn(&CONTROLLER_PROFILE)],
        ),
    ),
    simulate: Call::new(
        ["iam", "simulate-principal-policy"],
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
pub fn allows(principal: Principal) -> Vec<&'static Allow> {
    principal_allows(principal)
}

// A call that its crate declares but lists in no principal's statements compiles all the same.
// IAM then refuses it with `AccessDenied` once a deployment applies these policies.
fn principal_allows(principal: Principal) -> Vec<&'static Allow> {
    match principal {
        Principal::Controller => controller_allows(true, true),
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
pub fn controller(runs_modal: bool, uses_cache: bool) -> Vec<&'static Allow> {
    controller_allows(runs_modal, uses_cache)
}

fn controller_allows(runs_modal: bool, uses_cache: bool) -> Vec<&'static Allow> {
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
pub fn policy(principal: Principal) -> String {
    iam::policy(&principal_allows(principal))
}

/// The help of `pumpkin-admin policy`'s placeholders. It says what each stands for, and which
/// each principal's policy holds.
pub fn placeholders() -> String {
    let principals = Principal::ALL.iter();
    let all: Vec<&Allow> = principals
        .clone()
        .flat_map(|principal| principal_allows(*principal))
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
        let names: Vec<&str> = iam::placeholders(&principal_allows(*principal))
            .into_keys()
            .collect();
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
