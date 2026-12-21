//! The help of each command, one test each.

use std::fs;
use std::process::Command;
use std::time::Duration;

use aws_host::Principal;
use controller_host::Kind;
use expect_test::{Expect, expect};

use super::{PUMPKIN, Scratch};

// Each command has a test of its own, as in cargo and rustup. A test asserts what
// both assert: a success, and an empty standard error.
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/tests/testsuite/cargo_build/help/mod.rs#L5-L14
// https://github.com/rust-lang/rustup/blob/08f60b0a9f445bf25153692139700a2cbc1a869b/tests/suite/cli_rustup_ui.rs#L6-L26
#[track_caller]
fn check(args: &[&str], expected: &Expect) {
    printed(Scratch::pumpkin, args, expected);
}

#[track_caller]
fn admin(args: &[&str], expected: &Expect) {
    printed(Scratch::admin, args, expected);
}

#[track_caller]
fn printed(program: fn(&Scratch, &[&str]) -> Command, args: &[&str], expected: &Expect) {
    let scratch = Scratch::new();
    let output = program(&scratch, args).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
    expected.assert_eq(&String::from_utf8(output.stdout).unwrap());
}

#[test]
fn pumpkin_help() {
    check(
        &["--help"],
        &expect![[r#"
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

            Docs:
              docs/running.md
        "#]],
    );
}

#[test]
fn pumpkin_help_names_the_docs_that_ship() {
    let scratch = Scratch::new();
    let release = scratch.0.join("a release");
    fs::create_dir_all(release.join("bin")).unwrap();
    fs::hard_link(PUMPKIN, release.join("bin/pumpkin")).unwrap();
    fs::write(release.join("commit"), "").unwrap();
    let docs = release.join("docs");
    fs::create_dir(&docs).unwrap();
    fs::write(
        docs.join("configuration.md"),
        "# Configuration\n\nSettings.\n",
    )
    .unwrap();
    let output = (scratch
        .program(release.join("bin/pumpkin"), &["help"])
        .output())
    .unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    let named = format!("in this directory:\n  {}\n", docs.display());
    assert!(help.ends_with(&named), "{help}");
    let output = (scratch.program(release.join("bin/pumpkin"), &["help", "config"]))
        .output()
        .unwrap();
    let refused = String::from_utf8(output.stderr).unwrap();
    let page = format!("docs at {}\n", docs.join("configuration.md").display());
    assert!(refused.contains(&page), "{refused}");
    let checkout = scratch.0.join("checkout");
    fs::create_dir_all(checkout.join(".pumpkin/bin")).unwrap();
    fs::create_dir(checkout.join("docs")).unwrap();
    fs::write(checkout.join("docs/configuration.md"), "").unwrap();
    fs::hard_link(PUMPKIN, checkout.join(".pumpkin/bin/pumpkin")).unwrap();
    let output = (scratch.program(checkout.join(".pumpkin/bin/pumpkin"), &["help", "config"]))
        .output()
        .unwrap();
    let refused = String::from_utf8(output.stderr).unwrap();
    let page = format!(
        "docs at {}\n",
        checkout.join("docs/configuration.md").display()
    );
    assert!(refused.contains(&page), "{refused}");
}

#[test]
fn bundled_guides_and_examples() {
    use std::path::Path;

    let scratch = Scratch::new();
    let release = scratch.0.join("a release");
    let bin = super::install(&scratch, "a release/bin");
    fs::write(release.join("commit"), "").unwrap();
    let docs = release.join("docs");
    super::copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../docs"),
        &docs,
    );
    let read = |args: &[&str]| {
        let output = scratch.program(&bin, args).output().unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{args:?}: {output:?}"
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let file = |path: &str| fs::read_to_string(docs.join(path)).unwrap();
    let path = |relative: &str| format!("{}\n", docs.join(relative).display());
    assert!(read(&["docs"]).contains("Define roles, grants"));
    assert_eq!(read(&["docs", "--path"]), format!("{}\n", docs.display()));
    assert_eq!(read(&["docs", "workflows"]), file("workflows.md"));
    assert_eq!(
        read(&["docs", "--path", "workflows#roles"]),
        path("workflows.md")
    );
    let roles = read(&["docs", "workflows#roles"]);
    assert!(roles.starts_with("## Roles\n") && !roles.contains("## Grants"));
    assert!(read(&["examples"]).contains("team/codex"));
    assert_eq!(read(&["examples", "--path"]), path("examples"));
    for (name, entry) in [
        ("hello", "hello/task.star"),
        ("team/codex", "team/codex.star"),
        ("containerd.toml", "containerd.toml"),
    ] {
        let relative = format!("examples/{entry}");
        assert_eq!(read(&["examples", name]), file(&relative));
        assert_eq!(read(&["examples", name, "--path"]), path(&relative));
    }
    let error = |args: &[&str]| {
        let output = scratch.program(&bin, args).output().unwrap();
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(error(&["docs", "workflows#missing"]).contains("#missing"));
    assert!(error(&["examples", "../workflows"]).contains("invalid name"));
    std::os::unix::fs::symlink(release.join("commit"), docs.join("outside.md")).unwrap();
    assert!(error(&["docs", "--path", "outside"]).contains("expected a regular file"));
    fs::rename(&docs, release.join("missing")).unwrap();
    assert!(error(&["docs", "--path"]).contains(&docs.display().to_string()));
    assert!(read(&["check", "--help"]).contains("documentation unavailable"));
}

#[test]
fn check_help() {
    check(
        &["check", "--help"],
        &expect![[r#"
            Check tasks without building or running them

            Usage: pumpkin check [OPTIONS] <entry>...

            Arguments:
              <entry>...  A task's entry file

            Options:
                  --arg <name>=<value>  Set the arg that an `arg()` call declares as <name>
                  --config <file>       The configuration, if any, instead of the machine's
              -h, --help                Print help

            Docs:
              docs/running.md (#checking-a-task)
        "#]],
    );
}

#[test]
fn fmt_help() {
    check(
        &["fmt", "--help"],
        &expect![[r#"
            Format `.star` files, going on past one that fails

            Usage: pumpkin fmt [OPTIONS] [path]...

            Arguments:
              [path]...  A `.star` file or directory, skipping `.`-names and symlinks below (default: `.`)

            Options:
                  --check  Name each file that isn't formatted, change none, and fail if there is one
              -h, --help   Print help

            Docs:
              docs/language.md (#formatting-and-the-lint)
        "#]],
    );
}

#[test]
fn run_help() {
    check(
        &["run", "--help"],
        &expect![[r#"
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

            Docs:
              docs/running.md (#running)
        "#]],
    );
}

#[test]
fn wait_help() {
    check(
        &["wait", "--help"],
        &expect![[r#"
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

            Docs:
              docs/running.md (#following-and-listing-runs)
        "#]],
    );
}

#[test]
fn ls_help() {
    check(
        &["ls", "--help"],
        &expect![[r#"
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

            Docs:
              docs/running.md (#following-and-listing-runs)
        "#]],
    );
}

#[test]
fn cancel_help() {
    check(
        &["cancel", "--help"],
        &expect![[r#"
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

            Docs:
              docs/running.md (#stopping-runs-and-cleaning-up)
        "#]],
    );
}

#[test]
fn view_help() {
    check(
        &["view", "--help"],
        &expect![[r#"
            Serve the runs to this machine's browser until a signal stops it

            Usage: pumpkin view [OPTIONS]

            Options:
                  --runs <dir>         Where runs are (default: where `run` records them)
                  --config <file>      The configuration to read instead of the machine's
                  --controller <name>  The configured controller to reach (default: the only one)
                  --port <port>        The port on 127.0.0.1 to serve at (default: a free one)
              -h, --help               Print help

            Docs:
              docs/record.md (#the-page)
        "#]],
    );
}

#[test]
fn help_help() {
    check(
        &["help", "--help"],
        &expect![[r#"
            Print the help of a command

            Usage: pumpkin help [command]

            Arguments:
              [command]  The command whose help to print

            Options:
              -h, --help  Print help

            Docs:
              docs/running.md
        "#]],
    );
}

#[test]
fn reap_help() {
    check(
        &["reap", "--help"],
        &expect![[r#"
            Remove what ended runs left, printing the ids of the runs it cleaned

            Usage: pumpkin reap [OPTIONS]

            Options:
                  --runs <dir>         Where runs are (default: where `run` records them)
                  --config <file>      The configuration to read instead of the machine's
                  --controller <name>  The configured controller to reach (default: the only one)
              -h, --help               Print help

            Docs:
              docs/running.md (#stopping-runs-and-cleaning-up)
        "#]],
    );
}

#[test]
fn controller_help() {
    check(
        &["controller", "--help"],
        &expect![[r#"
            Run the controller's own commands

            Usage: pumpkin controller <action>

            Actions:
              job    Run a client's `run` as a job
              serve  Answer a client on the standard input and output

            Options:
              -h, --help  Print help

            Docs:
              docs/providers.md (#the-controller)
        "#]],
    );
}

#[test]
fn controller_job_help() {
    check(
        &["controller", "job", "--help"],
        &expect![[r#"
            Run a client's `run` as a job

            Usage: pumpkin controller job --tree <sha256> <id> -- <command>...

            Arguments:
              <id>          The job's id, which its run takes
              <command>...  `run` with its arguments, but not `--config`, which the job writes

            Options:
                  --tree <sha256>  The SHA-256 of the manifest of the job's tree in the controller's store
              -h, --help           Print help

            Docs:
              docs/providers.md (#the-controller)
        "#]],
    );
}

#[test]
fn controller_serve_help() {
    check(
        &["controller", "serve", "--help"],
        &expect![[r#"
            Answer a client on the standard input and output

            Usage: pumpkin controller serve --member <member>

            Options:
                  --member <member>  The member that the controller's forced command names for the link
              -h, --help             Print help

            Docs:
              docs/providers.md (#the-controller)
        "#]],
    );
}

#[test]
fn admin_help() {
    admin(
        &["--help"],
        &expect![[r#"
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

            Docs:
              docs/controller.md
        "#]],
    );
}

#[test]
fn admin_help_command() {
    let scratch = Scratch::new();
    let output = |args: &[&str]| scratch.admin(args).output().unwrap();
    for (args, like) in [
        (&["help"][..], &["--help"][..]),
        (&["help", "idle"], &["idle", "--help"]),
    ] {
        let (asked, helped) = (output(args), output(like));
        assert_eq!(asked.status.code(), Some(0));
        assert_eq!(asked.stdout, helped.stdout);
    }
}

#[test]
fn admin_install_help() {
    admin(
        &["install", "--help"],
        &expect![[r#"
            Install the controller host's software, as root

            Usage: pumpkin-admin install --settings <settings> <target>

            Arguments:
              <target>  What the controller runs on, `ec2` with AWS CLI v2 [possible values: ec2, containerd]

            Options:
                  --settings <settings>  The settings' SSM parameter ARN, or absolute file path on `containerd`
              -h, --help                 Print help

            Docs:
              docs/controller.md (#installing)
        "#]],
    );
}

#[test]
fn admin_check_help() {
    admin(
        &["check", "--help"],
        &expect![[r#"
            Check the controller's deployment, with read-only calls on AWS

            Usage: pumpkin-admin check --settings <arn>

            Options:
                  --settings <arn>  The ARN of the SSM parameter of the controller's settings
              -h, --help            Print help

            Docs:
              docs/controller.md (#checking-a-deployment)
        "#]],
    );
}

#[test]
fn admin_policy_help() {
    admin(
        &["policy", "--help"],
        &expect![[r#"
            Print the IAM policy of a principal of the controller's deployment

            Usage: pumpkin-admin policy <principal>

            Arguments:
              <principal>  The principal whose policy to print [possible values: controller, timer, sandbox,
                           modal-pull, client, check]

            Options:
              -h, --help  Print help

            Docs:
              docs/controller.md (#policies)
        "#]],
    );
}

#[test]
fn admin_check_members_help() {
    admin(
        &["check-members", "--help"],
        &expect![[r#"
            Check a directory of the members' keys, as a team's repository keeps them, saying where each refused
            name or key is

            Usage: pumpkin-admin check-members <dir>

            Arguments:
              <dir>  A directory of `<member>.pub` files, a key a line, as key.pub holds it, blanks skipped

            Options:
              -h, --help  Print help

            Docs:
              docs/controller.md (#installing)
        "#]],
    );
}

#[test]
fn admin_active_help() {
    admin(
        &["active", "--help"],
        &expect![[r#"
            List active jobs, printing nothing when none, or wait until none remain, as root

            Usage: pumpkin-admin active [OPTIONS]

            Options:
                  --wait  Wait until no active jobs remain; Ctrl-C stops the wait, not the jobs
              -h, --help  Print help

            Docs:
              docs/controller.md (#the-controllers-own-commands)
        "#]],
    );
}

#[test]
fn admin_idle_help() {
    admin(
        &["idle", "--help"],
        &expect![[r#"
            Stop the controller once it has been idle for 30 minutes

            Usage: pumpkin-admin idle

            Options:
              -h, --help  Print help

            Docs:
              docs/controller.md (#the-controllers-own-commands)
        "#]],
    );
}

#[test]
fn admin_members_help() {
    admin(
        &["members", "--help"],
        &expect![[r#"
            Copy the members' keys, which sshd admits, from the settings' list

            Usage: pumpkin-admin members

            Options:
              -h, --help  Print help

            Docs:
              docs/controller.md (#the-controllers-own-commands)
        "#]],
    );
}

#[test]
fn admin_release_help() {
    admin(
        &["release", "--help"],
        &expect![[r#"
            Sync the controller's release from the pin in its settings, as root

            Usage: pumpkin-admin release

            Options:
              -h, --help  Print help

            Docs:
              docs/controller.md (#the-controllers-own-commands)
        "#]],
    );
}

#[test]
fn admin_help_help() {
    admin(
        &["help", "--help"],
        &expect![[r#"
            Print the help of a command

            Usage: pumpkin-admin help [command]

            Arguments:
              [command]  The command whose help to print

            Options:
              -h, --help  Print help

            Docs:
              docs/controller.md
        "#]],
    );
}

fn raw(program: fn(&Scratch, &[&str]) -> Command, args: &[&str]) -> String {
    let scratch = Scratch::new();
    let output = program(&scratch, args).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{args:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn said(program: fn(&Scratch, &[&str]) -> Command, args: &[&str]) -> String {
    raw(program, args)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn help_says_what_the_code_sets() {
    assert_eq!(progress::LISTED_FOR, Duration::from_hours(24));
    assert_eq!(aws_host::IDLE, Duration::from_mins(30));
    let ls = said(Scratch::pumpkin, &["ls", "--help"]);
    let shown = progress::ENDED_SHOWN;
    assert!(ls.contains(&format!("the newest {shown} that ended within a day")));
    assert!(said(Scratch::admin, &["idle", "--help"]).contains("idle for 30 minutes"));
    let kinds: Vec<&str> = Kind::ALL.iter().map(|kind| kind.name()).collect();
    let install = said(Scratch::admin, &["install", "--help"]);
    assert!(install.contains(&format!("[possible values: {}]", kinds.join(", "))));
    let principals: Vec<&str> = (Principal::ALL.iter())
        .map(|principal| principal.name())
        .collect();
    let policy = said(Scratch::admin, &["policy", "--help"]);
    assert!(policy.contains(&format!("[possible values: {}]", principals.join(", "))));
}

fn fits(page: &str) {
    for line in page.lines() {
        assert!(line.chars().count() <= 100, "{line}");
    }
}

#[test]
fn every_listed_command_has_help_that_fits() {
    for action in ["job", "serve"] {
        fits(&raw(Scratch::pumpkin, &["controller", action, "--help"]));
    }
    for program in [Scratch::pumpkin, Scratch::admin] {
        let top = raw(program, &["--help"]);
        fits(&top);
        let mut listing = false;
        for line in top.lines() {
            if let Some(heading) = line.strip_suffix(':') {
                listing = heading == "Commands" || heading == "Rarely needed";
            } else if let Some(row) = line.strip_prefix("  ")
                && listing
                && !row.starts_with(' ')
                && let Some(name) = row.split_whitespace().next()
            {
                fits(&raw(program, &[name, "--help"]));
            }
        }
    }
}
