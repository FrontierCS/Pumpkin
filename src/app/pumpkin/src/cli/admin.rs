// Each audience has a command of its own, so a member's `pumpkin --help` lists none of the admin's
// commands. Teleport splits its users' `tsh` from its admins' `tctl`, and Kubernetes its `kubectl`
// from the `kubeadm` that sets up a cluster's machines:
// https://github.com/gravitational/teleport/blob/0c2973dbae77a1a19ebb8bb1d7f059659a674038/tool/tctl/common/usage.go#L20
// https://github.com/gravitational/teleport/blob/0c2973dbae77a1a19ebb8bb1d7f059659a674038/tool/tsh/tsh.go#L516
// https://github.com/kubernetes/kubernetes/blob/a866cbe2e5bbaa01cfd5e969aa3e033f3282a8a2/cmd/kubeadm/app/cmd/cmd.go#L37
// https://github.com/kubernetes/kubernetes/blob/a866cbe2e5bbaa01cfd5e969aa3e033f3282a8a2/staging/src/k8s.io/kubectl/pkg/cmd/cmd.go#L273

mod flags;

use std::ffi::OsString;

use aws::ParameterArn;
use aws_host::iam::{self, Principal};
use controller_host::host::{Kind, Target};

use super::help::ADMIN;
use super::{Asked, Command, Refusal, help_of, invalid, named, needed, one_of, printed};

pub(crate) const NAME: &str = install::File::PumpkinAdmin.name();

pub(crate) fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, Refusal> {
    let args: Vec<OsString> = args.into_iter().collect();
    let asked = Asked::of(&ADMIN, &args);
    if let Some(print) = printed(&ADMIN, &args, &asked) {
        return Ok(print);
    }
    let help = match asked.command {
        Some(command) => format!("{NAME} {} --help", command.name),
        None => format!("{NAME} --help"),
    };
    let parsed = named(&ADMIN, &args, &asked)
        .and_then(|()| flags::PumpkinAdmin::from_vec(args).map_err(|error| error.to_string()));
    parsed
        .and_then(|parsed| command_of(parsed.subcommand))
        .map_err(|message| Refusal { message, help })
}

fn command_of(command: flags::PumpkinAdminCmd) -> Result<Command, String> {
    use flags::PumpkinAdminCmd as Cmd;
    Ok(match command {
        Cmd::Install(install) => {
            let kind = one_of("<target>", Kind::ALL, Kind::name, install.target)?;
            Command::Install(invalid("--settings", Target::new(kind, install.settings))?)
        }
        Cmd::Check(check) => Command::CheckDeployment(invalid(
            "--settings",
            ParameterArn::try_from(check.settings),
        )?),
        Cmd::Policy(policy) => {
            let all = Principal::ALL;
            let principal = one_of("<principal>", all, Principal::name, policy.principal)?;
            Command::Print(iam::policy(principal))
        }
        Cmd::Idle(_) => Command::Idle,
        Cmd::Members(_) => Command::Members,
        Cmd::Release(_) => Command::Release,
        Cmd::Active(active) => Command::Active { wait: active.wait },
        Cmd::CheckMembers(check) => {
            let hint = "name a directory of the members' keys";
            Command::CheckMembers(needed("<dir>", check.dir, hint)?.into())
        }
        Cmd::Help(topic) => help_of(&ADMIN, topic.command)?,
    })
}
