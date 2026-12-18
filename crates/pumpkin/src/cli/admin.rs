//! `pumpkin-admin`'s command line. Its commands are the controller admin's, and those that the
//! units written by the admin's install run. `pumpkin` parses this command line when it runs by
//! the name [`NAME`].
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
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use clap::{Arg, CommandFactory as _, FromArgMatches as _, Parser};
use controller_host::host::{Kind, Target};
use iam::Principal;

use super::notes::ADMIN;
use super::{Command, Program, Refusal, first_word, flagged, noted, printed};

/// The name that makes `pumpkin` run as `pumpkin-admin`. An install holds a link to `pumpkin` by
/// that name.
pub(crate) const NAME: &str = install::File::PumpkinAdmin.name();

/// Administer a Pumpkin controller.
///
/// Host commands run as root on the controller; deployment checks and policy output run anywhere.
#[derive(Parser)]
#[command(
    name = NAME,
    disable_help_flag = true,
    disable_help_subcommand = true,
    disable_version_flag = true,
    subcommand_value_name = "command",
    subcommand_help_heading = "Commands"
)]
enum Parsed {
    /// Install the controller host's software, as root.
    ///
    /// `install` converges the `pumpkin` user, this `pumpkin-admin`, /etc/pumpkin/controller.toml,
    /// the controller's systemd units, and sshd's member-only configuration.
    ///
    /// It copies the members' keys first, and changes nothing else if the copy fails. On `ec2`, it
    /// needs AWS CLI v2 to read SSM. It writes a file only where it differs, reloads only what
    /// changed, and says each change, so a second run says nothing.
    Install {
        /// What the controller runs on.
        #[arg(value_name = "target")]
        #[arg(value_parser = Named::new(Kind::ALL, Kind::name, Kind::about))]
        target: Kind,
        /// Where the controller's settings are: on `ec2`, the ARN of their SSM parameter; on
        /// `containerd`, the absolute path of their file. The host file names it.
        #[arg(long, value_name = "settings")]
        settings: String,
    },
    /// Check the controller's deployment, with read-only calls on AWS.
    ///
    /// `check` reads the settings that the ARN names, what they name, and the controller's
    /// instance. It asks IAM's policy simulator about the policy of each role that `pumpkin-admin
    /// policy` prints. It runs every check, and says each problem on a line of its own: the
    /// resource, what is wrong, and what to fix. It says nothing if there is none. It starts
    /// nothing, so it leaves unchecked what only a running controller shows, and says so.
    Check {
        /// The ARN of the SSM parameter of the controller's settings.
        #[arg(long, value_name = "arn")]
        #[arg(value_parser = |arn: &str| ParameterArn::try_from(arn.to_owned()))]
        settings: ParameterArn,
    },
    /// Print the IAM policy of a principal of the controller's deployment.
    ///
    /// `policy` prints the policy as IAM's JSON. It holds each statement that this build's calls
    /// on AWS need as that principal, and nothing else. A value that only the deployment knows,
    /// such as its account, is a placeholder that Terraform's `templatefile` fills.
    #[command(after_help = iam::placeholders())]
    Policy {
        /// The principal whose policy to print.
        #[arg(value_name = "principal")]
        #[arg(value_parser = Named::new(Principal::ALL, Principal::name, Principal::about))]
        principal: Principal,
    },
    /// Stop the controller once it has been idle for 30 minutes.
    Idle,
    /// Copy the members' keys, which sshd admits, from SSM.
    Members,
    /// Sync the controller's release from the pin in its settings.
    Release,
    /// List active jobs on the controller, or wait until none remain.
    ///
    /// `active` reads the controller user's active job units and runtime directories, printing
    /// each job's id, member, state, release and envelope. It prints nothing and exits 0 when no
    /// jobs are active. With `--wait`, it polls until all active jobs end.
    Active {
        /// Poll until no active jobs remain. Ctrl-C detaches without stopping any job.
        #[arg(long)]
        wait: bool,
    },
    /// Check a directory of the members' keys, as a team's repository keeps them.
    ///
    /// `check-members` reads each `<member>.pub` file in the directory. Each of its lines is one
    /// of the member's keys, as the member's ~/.config/pumpkin/ssh/key.pub holds it. Blank lines
    /// are skipped. It refuses a name or a key that the controller refuses, and says where it is.
    #[command(name = "check-members")]
    CheckMembers {
        /// The directory of the members' files.
        #[arg(value_name = "dir")]
        dir: PathBuf,
    },
}

/// The parser of a value among `all`, such as `policy`'s principal, by its name, whose help lists
/// each value with what it is.
#[derive(Clone)]
struct Named<T: 'static> {
    all: &'static [T],
    name: fn(T) -> &'static str,
    parser: PossibleValuesParser,
}

impl<T: Copy> Named<T> {
    fn new(all: &'static [T], name: fn(T) -> &'static str, about: fn(T) -> &'static str) -> Self {
        let named = (all.iter()).map(|value| PossibleValue::new(name(*value)).help(about(*value)));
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

/// The admin's command line, with the examples and statuses that end each help.
pub(super) fn command() -> clap::Command {
    noted(flagged(Parsed::command()), ADMIN)
}

/// Reads `args` into the admin's command that they ask for, as [`super::parse`] does for
/// `pumpkin`. `args` leave out the program's name.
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
    })
}
