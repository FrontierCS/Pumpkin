use std::ffi::OsStr;

use super::admin;

pub struct Page {
    pub name: &'static str,
    text: &'static str,
    pub docs: &'static str,
    actions: &'static [&'static Self],
}

impl Page {
    pub fn render(&self) -> String {
        format!("{}\nDocs:\n  {}\n", self.text, workspace::docs(self.docs))
    }

    pub fn action(&self, name: &OsStr) -> Option<&'static Self> {
        find(self.actions, name)
    }

    pub fn has_actions(&self) -> bool {
        !self.actions.is_empty()
    }
}

pub struct Program {
    pub name: &'static str,
    pub top: &'static Page,
    commands: &'static [&'static Page],
    pub hidden: &'static [&'static str],
    pub shipped_docs: bool,
    pub config_docs: Option<&'static str>,
}

impl Program {
    pub fn command(&self, name: &OsStr) -> Option<&'static Page> {
        find(self.commands, name)
    }

    pub fn names(&self) -> String {
        let names: Vec<String> = (self.commands.iter())
            .map(|page| format!("`{}`", page.name))
            .collect();
        names.join(", ")
    }
}

fn find(pages: &[&'static Page], name: &OsStr) -> Option<&'static Page> {
    pages.iter().copied().find(|page| page.name == name)
}

pub static PUMPKIN: Program = Program {
    name: "pumpkin",
    top: &PUMPKIN_PAGE,
    commands: &[
        &CHECK,
        &FMT,
        &RUN,
        &WAIT,
        &LS,
        &CANCEL,
        &VIEW,
        &DOCS,
        &EXAMPLES,
        &HELP,
        &REAP,
        &CONTROLLER,
    ],
    hidden: &["driver"],
    shipped_docs: true,
    config_docs: Some("configuration.md"),
};

pub static ADMIN: Program = Program {
    name: admin::NAME,
    top: &ADMIN_PAGE,
    commands: &[
        &INSTALL,
        &ADMIN_CHECK,
        &POLICY,
        &IDLE,
        &MEMBERS,
        &RELEASE,
        &ACTIVE,
        &CHECK_MEMBERS,
        &ADMIN_HELP,
    ],
    hidden: &[],
    shipped_docs: false,
    config_docs: None,
};

static PUMPKIN_PAGE: Page = Page {
    name: "pumpkin",
    text: "\
Run workflows of agents in sandboxes

Usage: pumpkin <command>

Commands:
  check     Check tasks without building or running them
  fmt       Format `.star` files, going on past one that fails
  run       Build a task and start a run of it
  wait      Wait for a run's end: its milestones on stderr, then its summary and how to rerun it
  ls        List runs and their states
  cancel    Stop a run and remove what it left; ending `cancel` doesn't end the stop
  view      Serve the runs to this machine's browser until a signal stops it
  docs      List guides or read a guide or section
  examples  List examples or read an entry file
  help      Print the help of a command

Options:
  -V, --version  Print version
  -h, --help     Print help

Rarely needed:
  reap        Remove what ended runs left, printing the ids of the runs it cleaned
  controller  Run the controller's own commands
",
    docs: "running.md",
    actions: &[],
};

static CHECK: Page = Page {
    name: "check",
    text: "\
Check tasks without building or running them

Usage: pumpkin check [OPTIONS] <entry>...

Arguments:
  <entry>...  A task's entry file

Options:
      --arg <name>=<value>  Set the arg that an `arg()` call declares as <name>
      --config <file>       The configuration, if any, instead of the machine's
  -h, --help                Print help
",
    docs: "running.md#checking-a-task",
    actions: &[],
};

static FMT: Page = Page {
    name: "fmt",
    text: "\
Format `.star` files, going on past one that fails

Usage: pumpkin fmt [OPTIONS] [path]...

Arguments:
  [path]...  A `.star` file or directory, skipping `.`-names and symlinks below (default: `.`)

Options:
      --check  Name each file that isn't formatted, change none, and fail if there is one
  -h, --help   Print help
",
    docs: "language.md#formatting-and-the-lint",
    actions: &[],
};

static RUN: Page = Page {
    name: "run",
    text: "\
Build a task and start a run of it

Usage: pumpkin run [OPTIONS] <entry>

Arguments:
  <entry>  A task's entry file

Options:
      --arg <name>=<value>  Set the arg that an `arg()` call declares as <name>
      --runs <dir>          Where to record the run, refused whenever a controller is configured
                            (default: `runs` in `$PUMPKIN_WORKSPACE`, or in the .pumpkin directory
                            above this executable)
      --config <file>       The configuration to read instead of the machine's
      --controller <name>   The configured controller to reach (default: the only one)
      --wait                Follow the run to its end and exit as `pumpkin wait` does
      --outcome             Print the run's outcome.json on standard output once it ends, even if it
                            never started
  -h, --help                Print help
",
    docs: "running.md#running",
    actions: &[],
};

static WAIT: Page = Page {
    name: "wait",
    text: "\
Wait for a run's end: its milestones on stderr, then its summary and how to rerun it

Usage: pumpkin wait [OPTIONS] <run>

Arguments:
  <run>  A unique prefix of its id or random digits, or a record's path with a `/`

Options:
      --runs <dir>         Where runs are (default: where `run` records them)
      --config <file>      The configuration to read instead of the machine's
      --controller <name>  The configured controller to reach (default: the only one)
      --outcome            Print the run's outcome.json on standard output once it ends, even if it
                           never started
  -h, --help               Print help
",
    docs: "running.md#following-and-listing-runs",
    actions: &[],
};

static LS: Page = Page {
    name: "ls",
    text: "\
List runs and their states

Usage: pumpkin ls [OPTIONS] [prefix]...

Arguments:
  [prefix]...  A prefix of runs' ids, listing every run it matches; an id is its UTC time and random
               digits, as 20261110-142233-9f3a2c1d

Options:
      --runs <dir>         Where runs are (default: where `run` records them)
      --config <file>      The configuration to read instead of the machine's
      --controller <name>  The configured controller to reach (default: the only one)
      --all                List every run, not just the live and the newest 5 that ended within a
                           day
      --json               Print the listing as JSON: `runs`, each run's row with its whole result,
                           newest first; `older`, the ids of the runs that ended over a day ago,
                           which aren't read; and `unlisted`, those that can't be read
  -h, --help               Print help
",
    docs: "running.md#following-and-listing-runs",
    actions: &[],
};

static CANCEL: Page = Page {
    name: "cancel",
    text: "\
Stop a run and remove what it left; ending `cancel` doesn't end the stop

Usage: pumpkin cancel [OPTIONS] <run>

Arguments:
  <run>  A unique prefix of its id or random digits, or a record's path with a `/`

Options:
      --runs <dir>         Where runs are (default: where `run` records them)
      --config <file>      The configuration to read instead of the machine's
      --controller <name>  The configured controller to reach (default: the only one)
      --any-member         Match any member's runs on the controller, not only yours
  -h, --help               Print help
",
    docs: "running.md#stopping-runs-and-cleaning-up",
    actions: &[],
};

static VIEW: Page = Page {
    name: "view",
    text: "\
Serve the runs to this machine's browser until a signal stops it

Usage: pumpkin view [OPTIONS]

Options:
      --runs <dir>         Where runs are (default: where `run` records them)
      --config <file>      The configuration to read instead of the machine's
      --controller <name>  The configured controller to reach (default: the only one)
      --port <port>        The port on 127.0.0.1 to serve at (default: a free one)
  -h, --help               Print help
",
    docs: "record.md#the-page",
    actions: &[],
};

static DOCS: Page = Page {
    name: "docs",
    text: "\
List guides or print a guide or section as Markdown

Usage: pumpkin docs [topic] [--path]

Arguments:
  [topic]  A guide or section, such as workflows or workflows#roles

Options:
  --path      Print the absolute path to the guide or, without a topic, the docs directory
  -h, --help  Print help
",
    docs: "running.md#guides-and-examples",
    actions: &[],
};

static EXAMPLES: Page = Page {
    name: "examples",
    text: "\
List examples or print an example's entry file

Usage: pumpkin examples [name] [--path]

Arguments:
  [name]  An example such as hello or team/codex, or the local configuration containerd.toml

Options:
  --path      Print the absolute path to the file or, without a name, the examples directory
  -h, --help  Print help
",
    docs: "running.md#guides-and-examples",
    actions: &[],
};

static HELP: Page = Page {
    name: "help",
    text: "\
Print the help of a command

Usage: pumpkin help [command]

Arguments:
  [command]  The command whose help to print

Options:
  -h, --help  Print help
",
    docs: "running.md",
    actions: &[],
};

static REAP: Page = Page {
    name: "reap",
    text: "\
Remove what ended runs left, printing the ids of the runs it cleaned

Usage: pumpkin reap [OPTIONS]

Options:
      --runs <dir>         Where runs are (default: where `run` records them)
      --config <file>      The configuration to read instead of the machine's
      --controller <name>  The configured controller to reach (default: the only one)
  -h, --help               Print help
",
    docs: "running.md#stopping-runs-and-cleaning-up",
    actions: &[],
};

static CONTROLLER: Page = Page {
    name: "controller",
    text: "\
Run the controller's own commands

Usage: pumpkin controller <action>

Actions:
  job    Run a client's `run` as a job
  serve  Answer a client on the standard input and output

Options:
  -h, --help  Print help
",
    docs: "providers.md#the-controller",
    actions: &[&JOB, &SERVE],
};

static JOB: Page = Page {
    name: "job",
    text: "\
Run a client's `run` as a job

Usage: pumpkin controller job --tree <sha256> <id> -- <command>...

Arguments:
  <id>          The job's id, which its run takes
  <command>...  `run` with its arguments, but not `--config`, which the job writes

Options:
      --tree <sha256>  The SHA-256 of the manifest of the job's tree in the controller's store
  -h, --help           Print help
",
    docs: "providers.md#the-controller",
    actions: &[],
};

static SERVE: Page = Page {
    name: "serve",
    text: "\
Answer a client on the standard input and output

Usage: pumpkin controller serve --member <member>

Options:
      --member <member>  The member that the controller's forced command names for the link
  -h, --help             Print help
",
    docs: "providers.md#the-controller",
    actions: &[],
};

static ADMIN_PAGE: Page = Page {
    name: "pumpkin-admin",
    text: "\
Administer a Pumpkin controller

Usage: pumpkin-admin <command>

Commands:
  install        Install the controller host's software, as root
  check          Check the controller's deployment, with read-only calls on AWS
  policy         Print the IAM policy of a principal of the controller's deployment
  idle           Stop the controller once it has been idle for 30 minutes
  members        Copy the members' keys, which sshd admits, from the settings' list
  release        Sync the controller's release from the pin in its settings, as root
  active         List active jobs, printing nothing when none, or wait until none remain, as root
  check-members  Check a directory of the members' keys, as a team's repository keeps them, saying
                 where each refused name or key is
  help           Print the help of a command

Options:
  -V, --version  Print version
  -h, --help     Print help
",
    docs: "controller.md",
    actions: &[],
};

static INSTALL: Page = Page {
    name: "install",
    text: "\
Install the controller host's software, as root

Usage: pumpkin-admin install --settings <settings> <target>

Arguments:
  <target>  What the controller runs on, `ec2` with AWS CLI v2 [possible values: ec2, containerd]

Options:
      --settings <settings>  The settings' SSM parameter ARN, or absolute file path on `containerd`
  -h, --help                 Print help
",
    docs: "controller.md#installing",
    actions: &[],
};

static ADMIN_CHECK: Page = Page {
    name: "check",
    text: "\
Check the controller's deployment, with read-only calls on AWS

Usage: pumpkin-admin check --settings <arn>

Options:
      --settings <arn>  The ARN of the SSM parameter of the controller's settings
  -h, --help            Print help
",
    docs: "controller.md#checking-a-deployment",
    actions: &[],
};

static POLICY: Page = Page {
    name: "policy",
    text: "\
Print the IAM policy of a principal of the controller's deployment

Usage: pumpkin-admin policy <principal>

Arguments:
  <principal>  The principal whose policy to print [possible values: controller, timer, sandbox,
               modal-pull, client, check]

Options:
  -h, --help  Print help
",
    docs: "controller.md#policies",
    actions: &[],
};

static IDLE: Page = Page {
    name: "idle",
    text: "\
Stop the controller once it has been idle for 30 minutes

Usage: pumpkin-admin idle

Options:
  -h, --help  Print help
",
    docs: "controller.md#the-controllers-own-commands",
    actions: &[],
};

static MEMBERS: Page = Page {
    name: "members",
    text: "\
Copy the members' keys, which sshd admits, from the settings' list

Usage: pumpkin-admin members

Options:
  -h, --help  Print help
",
    docs: "controller.md#the-controllers-own-commands",
    actions: &[],
};

static RELEASE: Page = Page {
    name: "release",
    text: "\
Sync the controller's release from the pin in its settings, as root

Usage: pumpkin-admin release

Options:
  -h, --help  Print help
",
    docs: "controller.md#the-controllers-own-commands",
    actions: &[],
};

static ACTIVE: Page = Page {
    name: "active",
    text: "\
List active jobs, printing nothing when none, or wait until none remain, as root

Usage: pumpkin-admin active [OPTIONS]

Options:
      --wait  Wait until no active jobs remain; Ctrl-C stops the wait, not the jobs
  -h, --help  Print help
",
    docs: "controller.md#the-controllers-own-commands",
    actions: &[],
};

static CHECK_MEMBERS: Page = Page {
    name: "check-members",
    text: "\
Check a directory of the members' keys, as a team's repository keeps them, saying where each refused
name or key is

Usage: pumpkin-admin check-members <dir>

Arguments:
  <dir>  A directory of `<member>.pub` files, a key a line, as key.pub holds it, blanks skipped

Options:
  -h, --help  Print help
",
    docs: "controller.md#installing",
    actions: &[],
};

static ADMIN_HELP: Page = Page {
    name: "help",
    text: "\
Print the help of a command

Usage: pumpkin-admin help [command]

Arguments:
  [command]  The command whose help to print

Options:
  -h, --help  Print help
",
    docs: "controller.md",
    actions: &[],
};
