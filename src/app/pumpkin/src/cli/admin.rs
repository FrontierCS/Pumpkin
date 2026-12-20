// Each audience has a command of its own, so a member's `pumpkin --help` lists none of the admin's
// commands. Teleport splits its users' `tsh` from its admins' `tctl`, and Kubernetes its `kubectl`
// from the `kubeadm` that sets up a cluster's machines:
// https://github.com/gravitational/teleport/blob/0c2973dbae77a1a19ebb8bb1d7f059659a674038/tool/tctl/common/usage.go#L20
// https://github.com/gravitational/teleport/blob/0c2973dbae77a1a19ebb8bb1d7f059659a674038/tool/tsh/tsh.go#L516
// https://github.com/kubernetes/kubernetes/blob/a866cbe2e5bbaa01cfd5e969aa3e033f3282a8a2/cmd/kubeadm/app/cmd/cmd.go#L37
// https://github.com/kubernetes/kubernetes/blob/a866cbe2e5bbaa01cfd5e969aa3e033f3282a8a2/staging/src/k8s.io/kubectl/pkg/cmd/cmd.go#L273

use std::ffi::{OsStr, OsString};
use std::iter;
use std::path::PathBuf;

use aws::ParameterArn;
use aws_host::iam::{self, Principal};
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use clap::{Arg, CommandFactory as _, FromArgMatches as _, Parser};
use controller_host::host::{Kind, Target};

use super::{Command, Program, Refusal, docs, duration, first_word, flagged, help_of, printed};

const ADMIN_PAGE: &str = "controller.md";

const OWN_PAGE: &str = "controller.md#the-controllers-own-commands";

fn idle_about() -> String {
    let idle = duration(aws_host::IDLE);
    format!("Stop the controller once it has been idle for {idle}")
}

pub(crate) const NAME: &str = install::File::PumpkinAdmin.name();

/// Administer a Pumpkin controller.
#[derive(Parser)]
#[command(
    name = NAME,
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true,
    subcommand_value_name = "command",
    subcommand_help_heading = "Commands",
    after_help = docs(ADMIN_PAGE)
)]
enum Parsed {
    /// Install the controller host's software, as root.
    #[command(after_help = docs("controller.md#installing"))]
    Install {
        /// What the controller runs on, `ec2` with AWS CLI v2.
        #[arg(value_name = "target")]
        #[arg(value_parser = Named::new(Kind::ALL, Kind::name))]
        target: Kind,
        /// The settings' SSM parameter ARN, or absolute file path on `containerd`.
        #[arg(long, value_name = "settings")]
        settings: String,
    },
    /// Check the controller's deployment, with read-only calls on AWS.
    #[command(after_help = docs("controller.md#checking-a-deployment"))]
    Check {
        /// The ARN of the SSM parameter of the controller's settings.
        #[arg(long, value_name = "arn")]
        #[arg(value_parser = |arn: &str| ParameterArn::try_from(arn.to_owned()))]
        settings: ParameterArn,
    },
    /// Print the IAM policy of a principal of the controller's deployment.
    #[command(after_help = docs("controller.md#policies"))]
    Policy {
        /// The principal whose policy to print.
        #[arg(value_name = "principal")]
        #[arg(value_parser = Named::new(Principal::ALL, Principal::name))]
        principal: Principal,
    },
    #[command(about = idle_about(), after_help = docs(OWN_PAGE))]
    Idle,
    /// Copy the members' keys, which sshd admits, from the settings' list.
    #[command(after_help = docs(OWN_PAGE))]
    Members,
    /// Sync the controller's release from the pin in its settings, as root.
    #[command(after_help = docs(OWN_PAGE))]
    Release,
    /// List active jobs, printing nothing when none, or wait until none remain, as root.
    #[command(after_help = docs(OWN_PAGE))]
    Active {
        /// Wait until no active jobs remain; Ctrl-C stops the wait, not the jobs.
        #[arg(long)]
        wait: bool,
    },
    /// Check a directory of the members' keys, as a team's repository keeps them, saying where each
    /// refused name or key is.
    #[command(name = "check-members", after_help = docs("controller.md#installing"))]
    CheckMembers {
        /// A directory of `<member>.pub` files, a key a line, as key.pub holds it, blanks skipped.
        #[arg(value_name = "dir")]
        dir: PathBuf,
    },
    /// Print the help of a command.
    #[command(after_help = docs(ADMIN_PAGE))]
    Help {
        /// The command whose help to print.
        #[arg(value_name = "command")]
        command: Option<String>,
    },
}

#[derive(Clone)]
struct Named<T: 'static> {
    all: &'static [T],
    name: fn(T) -> &'static str,
    parser: PossibleValuesParser,
}

impl<T: Copy> Named<T> {
    fn new(all: &'static [T], name: fn(T) -> &'static str) -> Self {
        let named = (all.iter()).map(|value| PossibleValue::new(name(*value)));
        Self {
            all,
            name,
            parser: PossibleValuesParser::new(named),
        }
    }
}

impl<T: Copy + Send + Sync + 'static> TypedValueParser for Named<T> {
    type Value = T;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&Arg>,
        value: &OsStr,
    ) -> Result<T, clap::Error> {
        // A name that isn't UTF-8 is refused by its lossy text, among the values' names, as clap
        // refuses a value of a `ValueEnum`:
        // https://github.com/clap-rs/clap/blob/13f2db5072d600c11d8d6298e4e9ba53ffc6c1ab/clap_builder/src/builder/value_parser.rs#L1110-L1118
        let name = (self.parser).parse_ref(cmd, arg, OsStr::new(&*value.to_string_lossy()))?;
        let found = (self.all.iter()).find(|value| (self.name)(**value) == name);
        let Some(value) = found else {
            unreachable!("the parser admits only a value's name");
        };
        Ok(*value)
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        self.parser.possible_values()
    }
}

pub(super) fn command() -> clap::Command {
    flagged(Parsed::command())
}

pub(crate) fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, Refusal> {
    let args: Vec<OsString> = args.into_iter().collect();
    let mut cli = command();
    let (first, named) = first_word(&cli, &args);
    if let Some(print) = printed(Program::Admin, &args, first, named.as_deref(), None) {
        return Ok(print);
    }
    let refusal = |error| Refusal {
        error,
        help: match &named {
            Some(name) => format!("{NAME} {name} --help"),
            None => format!("{NAME} --help"),
        },
    };
    let line = iter::once(OsString::from(NAME)).chain(args);
    let matches = cli.try_get_matches_from_mut(line).map_err(refusal)?;
    let parsed = Parsed::from_arg_matches(&matches);
    let parsed = parsed.map_err(|error| refusal(error.format(&mut cli)))?;
    Ok(match parsed {
        Parsed::Install { target, settings } => {
            let target = Target::new(target, settings).map_err(|error| {
                let error = format!("invalid value for '--settings <settings>': {error}\n");
                let error = clap::Error::raw(clap::error::ErrorKind::ValueValidation, error);
                refusal(error.with_cmd(&cli))
            })?;
            Command::Install(target)
        }
        Parsed::Check { settings } => Command::CheckDeployment(settings),
        Parsed::Policy { principal } => Command::Print(iam::policy(principal).into()),
        Parsed::Idle => Command::Idle,
        Parsed::Members => Command::Members,
        Parsed::Release => Command::Release,
        Parsed::Active { wait } => Command::Active { wait },
        Parsed::CheckMembers { dir } => Command::CheckMembers(dir),
        Parsed::Help { command } => {
            return help_of(&mut cli, Program::Admin, command.as_deref()).map_err(refusal);
        }
    })
}
