use std::fs;
use std::process::Command;

use aws_host::Principal;
use controller_host::Kind;

use super::{PUMPKIN, Scratch};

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

fn raw(program: fn(&Scratch, &[&str]) -> Command, args: &[&str]) -> String {
    let scratch = Scratch::new();
    let output = program(&scratch, args).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{args:?}");
    assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn documented_defaults() {
    let running = include_str!("../../../../../docs/running.md");
    let controller = include_str!("../../../../../docs/controller.md");
    let shown = progress::ENDED_SHOWN;
    let hours = progress::LISTED_FOR.as_secs() / 3600;
    let minutes = aws_host::IDLE.as_secs() / 60;
    assert!(running.contains(&format!("newest {shown} runs")));
    assert!(running.contains(&format!("{hours} hours")));
    assert!(controller.contains(&format!("{minutes} minutes")));
}

#[test]
fn usage_distinguishes_semantic_requirements_and_internal_commands() {
    let top = raw(Scratch::pumpkin, &["--help"]);
    assert!(!top.contains("driver"));
    let controller = raw(Scratch::pumpkin, &["controller", "--help"]);
    assert!(!controller.contains("boot"));
    let job = raw(Scratch::pumpkin, &["controller", "job", "--help"]);
    assert!(job.contains("controller job --tree <sha256> <id> -- <command>..."));
    let run = raw(Scratch::pumpkin, &["run", "--help"]);
    assert!(run.contains("run [OPTIONS] <entry>"));
    assert!(
        run.lines()
            .any(|line| line.contains("--outcome") && line.contains("--wait"))
    );
    let check = raw(Scratch::pumpkin, &["check", "--help"]);
    assert!(check.contains("<entry>..."));
    let install = raw(Scratch::admin, &["install", "--help"]);
    let choices = |help: &str, label: &str| {
        help.lines()
            .find_map(|line| line.strip_prefix(label))
            .unwrap()
            .split(", ")
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let targets: Vec<_> = Kind::ALL.iter().map(|target| target.name()).collect();
    assert_eq!(choices(&install, "target: "), targets);
    let policy = raw(Scratch::admin, &["policy", "--help"]);
    let principals: Vec<_> = Principal::ALL.iter().map(|p| p.name()).collect();
    assert_eq!(choices(&policy, "principal: "), principals);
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
                listing = heading == "Commands";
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
