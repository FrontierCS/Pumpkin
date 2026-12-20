//! The help of each command, one test each: what `pumpkin` prints with its colour
//! forced is drawn as an SVG and compared with a file in `help/`.
//! Run `cargo xtask update snapshots --package pumpkin help::` to rewrite these files.

use std::fs;
use std::process::Command;

use super::{PUMPKIN, Scratch, assert_svg};

// Each command has a file of its own, as in cargo and rustup. A test asserts what
// both assert: a success, and an empty standard error.
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/tests/testsuite/cargo_build/help/mod.rs#L5-L14
// https://github.com/rust-lang/rustup/blob/08f60b0a9f445bf25153692139700a2cbc1a869b/tests/suite/cli_rustup_ui.rs#L6-L26
//
// The help's colour is forced, as cargo's tests force cargo's. The help is drawn as an SVG with
// anstyle-svg, which snapbox uses for cargo's `.term.svg` files. A pipe gets the text unstyled.
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/tests/testsuite/utils/ext.rs#L41-L48
// https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/tests/testsuite/cargo_build/help/mod.rs#L12
// https://github.com/assert-rs/snapbox/blob/62b0cda401c0d8a49bedb4f1f727eb762775f354/crates/snapbox/src/data/mod.rs#L735-L738
#[track_caller]
fn check(args: &[&str], expected: &str) {
    drawn(Scratch::pumpkin, args, expected);
}

#[track_caller]
fn admin(args: &[&str], expected: &str) {
    drawn(Scratch::admin, args, expected);
}

#[track_caller]
fn drawn(program: fn(&Scratch, &[&str]) -> Command, args: &[&str], expected: &str) {
    let scratch = Scratch::new();
    let print = |colour: Option<&str>| {
        let mut pumpkin = program(&scratch, args);
        pumpkin.envs(colour.map(|forced| ("CLICOLOR_FORCE", forced)));
        let output = pumpkin.output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
        String::from_utf8(output.stdout).unwrap()
    };
    let styled = print(Some("1"));
    let plain = print(None);
    assert_eq!(plain, anstream::adapter::strip_str(&styled).to_string());
    assert_svg(expected, &styled);
}

#[test]
fn pumpkin_help() {
    check(&["--help"], "help/pumpkin.svg");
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
fn check_help() {
    check(&["check", "--help"], "help/check.svg");
}

#[test]
fn fmt_help() {
    check(&["fmt", "--help"], "help/fmt.svg");
}

#[test]
fn run_help() {
    check(&["run", "--help"], "help/run.svg");
}

#[test]
fn wait_help() {
    check(&["wait", "--help"], "help/wait.svg");
}

#[test]
fn ls_help() {
    check(&["ls", "--help"], "help/ls.svg");
}

#[test]
fn cancel_help() {
    check(&["cancel", "--help"], "help/cancel.svg");
}

#[test]
fn view_help() {
    check(&["view", "--help"], "help/view.svg");
}

#[test]
fn help_help() {
    check(&["help", "--help"], "help/help.svg");
}

#[test]
fn reap_help() {
    check(&["reap", "--help"], "help/reap.svg");
}

#[test]
fn controller_help() {
    check(&["controller", "--help"], "help/controller.svg");
}

#[test]
fn admin_help() {
    admin(&["--help"], "help/admin.svg");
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
    admin(&["install", "--help"], "help/admin_install.svg");
}

#[test]
fn admin_check_help() {
    admin(&["check", "--help"], "help/admin_check.svg");
}

#[test]
fn admin_policy_help() {
    admin(&["policy", "--help"], "help/admin_policy.svg");
}

#[test]
fn admin_check_members_help() {
    admin(&["check-members", "--help"], "help/admin_check_members.svg");
}

#[test]
fn admin_active_help() {
    admin(&["active", "--help"], "help/admin_active.svg");
}
