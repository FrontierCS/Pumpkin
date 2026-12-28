#![expect(
    unreachable_pub,
    reason = "xflags declares the types it generates `pub`"
)]
#![expect(
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason,
    reason = "xflags generates `#[allow(dead_code)]`, without a reason, on its parsers"
)]

use std::ffi::OsString;

const ARG: &str = "Set a task argument as name=value. Repeat for more arguments.";
const CONFIG: &str = "Read this configuration instead of the machine's.";
const RUNS: &str = "Read local records from this directory.";
const CONTROLLER: &str = "Select a configured controller.";
const PATH: &str = "Print the absolute file path or, without a name, the directory.";

program! {
    src "./src/cli/flags.rs"
    cmd pumpkin ("Run workflows of agents in sandboxes", "running.md", Some("configuration.md")) {
        cmd check ("Check tasks without building or running them", "running.md#checking-a-task") {
            [repeated entry: OsString] required;
            [repeated --arg arg: OsString] ARG;
            [optional --config file: OsString] CONFIG;
        }
        cmd fmt ("Format .star files in place (default: the current directory tree)", "language.md#formatting-and-the-lint") {
            [repeated path: OsString] optional;
            [optional --check] "Report unformatted files without changing them.";
        }
        cmd run ("Build a task and start a run", "running.md#running") {
            [optional entry: OsString] required;
            [repeated --arg arg: OsString] ARG;
            [optional --runs dir: OsString] "Write the local run's record here.";
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
            [optional --wait] "Follow the run to its end.";
            [optional --outcome] "Print outcome.json to stdout. Requires --wait.";
        }
        cmd wait ("Follow a run to its end", "running.md#following-and-listing-runs") {
            [optional run: OsString] required;
            [optional --runs dir: OsString] RUNS;
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
            [optional --outcome] "Print outcome.json to stdout.";
        }
        cmd ls ("List runs and their states", "running.md#following-and-listing-runs") {
            [repeated prefix: OsString] optional;
            [optional --runs dir: OsString] RUNS;
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
            [optional --all] "Include all runs.";
            [optional --json] "Print the listing as JSON.";
        }
        cmd show ("Show how a run stands or ended", "running.md#following-and-listing-runs") {
            [optional run: OsString] required;
            [optional --runs dir: OsString] RUNS;
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
            [optional --json] "Print the run as the page reads it, as JSON.";
        }
        cmd cancel ("Stop a run and clean up its sandboxes", "running.md#stopping-runs-and-cleaning-up") {
            [optional run: OsString] required;
            [optional --runs dir: OsString] RUNS;
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
            [optional --any-member] "Include runs by other members on the controller.";
        }
        cmd view ("Serve the runs to a local browser", "record.md#the-page") {
            [optional --runs dir: OsString] RUNS;
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
            [optional --port port: u16] "Listen on this port on 127.0.0.1.";
        }
        cmd docs ("List guides or read a topic such as workflows#roles", "running.md#guides-and-examples") {
            [optional topic: String] optional;
            [optional --path] PATH;
        }
        cmd examples ("List examples or read a task or containerd.toml", "running.md#guides-and-examples") {
            [optional name: String] optional;
            [optional --path] PATH;
        }
        cmd help ("Print help for a command", "running.md") {
            [optional command: String] optional;
        }
        cmd reap ("Clean up sandboxes left by ended runs", "running.md#stopping-runs-and-cleaning-up") {
            [optional --runs dir: OsString] RUNS;
            [optional --config file: OsString] CONFIG;
            [optional --controller name: OsString] CONTROLLER;
        }
        cmd controller ("Run the controller's own commands", "providers.md#the-controller") {
            cmd job ("Run a client's `run` command as a job") {
                [optional id: String] required;
                [required --tree sha256: String] "SHA-256 of the job's tree manifest.";
                [repeated command: OsString] trailing;
            }
            cmd serve ("Answer a client on standard input and output") {
                [required --member member: String] "Member named by the forced SSH command.";
            }
        }
        hidden driver {
            required run_pid: u32
            required id: String
            repeated command: OsString
        }
    }
}
// generated start
// The following code is generated by `xflags` macro.
// Run `env UPDATE_XFLAGS=1 cargo build` to regenerate.
#[derive(Debug)]
pub struct Pumpkin {
    pub subcommand: PumpkinCmd,
}

#[derive(Debug)]
pub enum PumpkinCmd {
    Check(Check),
    Fmt(Fmt),
    Run(Run),
    Wait(Wait),
    Ls(Ls),
    Show(Show),
    Cancel(Cancel),
    View(View),
    Docs(Docs),
    Examples(Examples),
    Help(Help),
    Reap(Reap),
    Controller(Controller),
    Driver(Driver),
}

#[derive(Debug)]
pub struct Check {
    pub entry: Vec<OsString>,

    pub arg: Vec<OsString>,
    pub config: Option<OsString>,
}

#[derive(Debug)]
pub struct Fmt {
    pub path: Vec<OsString>,

    pub check: bool,
}

#[derive(Debug)]
pub struct Run {
    pub entry: Option<OsString>,

    pub arg: Vec<OsString>,
    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
    pub wait: bool,
    pub outcome: bool,
}

#[derive(Debug)]
pub struct Wait {
    pub run: Option<OsString>,

    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
    pub outcome: bool,
}

#[derive(Debug)]
pub struct Ls {
    pub prefix: Vec<OsString>,

    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
    pub all: bool,
    pub json: bool,
}

#[derive(Debug)]
pub struct Show {
    pub run: Option<OsString>,

    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
    pub json: bool,
}

#[derive(Debug)]
pub struct Cancel {
    pub run: Option<OsString>,

    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
    pub any_member: bool,
}

#[derive(Debug)]
pub struct View {
    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
    pub port: Option<u16>,
}

#[derive(Debug)]
pub struct Docs {
    pub topic: Option<String>,

    pub path: bool,
}

#[derive(Debug)]
pub struct Examples {
    pub name: Option<String>,

    pub path: bool,
}

#[derive(Debug)]
pub struct Help {
    pub command: Option<String>,
}

#[derive(Debug)]
pub struct Reap {
    pub runs: Option<OsString>,
    pub config: Option<OsString>,
    pub controller: Option<OsString>,
}

#[derive(Debug)]
pub struct Controller {
    pub subcommand: ControllerCmd,
}

#[derive(Debug)]
pub enum ControllerCmd {
    Job(Job),
    Serve(Serve),
}

#[derive(Debug)]
pub struct Job {
    pub id: Option<String>,
    pub command: Vec<OsString>,

    pub tree: String,
}

#[derive(Debug)]
pub struct Serve {
    pub member: String,
}

#[derive(Debug)]
pub struct Driver {
    pub run_pid: u32,
    pub id: String,
    pub command: Vec<OsString>,
}

impl Pumpkin {
    #[allow(dead_code)]
    pub fn from_env_or_exit() -> Self {
        Self::from_env_or_exit_()
    }

    #[allow(dead_code)]
    pub fn from_env() -> xflags::Result<Self> {
        Self::from_env_()
    }

    #[allow(dead_code)]
    pub fn from_vec(args: Vec<std::ffi::OsString>) -> xflags::Result<Self> {
        Self::from_vec_(args)
    }
}
// generated end
