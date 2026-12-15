use expect_test::{Expect, expect};
use provider::RunTag;

#[cfg(target_os = "linux")]
#[test]
fn commands_distinguish_cancellation_expiry_and_failed_exits() {
    use std::time::Duration;

    use provider::command::{Cause, Command, Failure, execute, execute_interruptible};

    let bytes = vec![0xff; 8192];
    let command = Command {
        program: "sh",
        arguments: ["-c", "cat >&2; exit 17"].map(Into::into).into(),
        retain_env: &["PATH"],
        env: Vec::new(),
        input: Some(bytes.clone()),
        by: Duration::from_secs(3),
    };
    assert!(execute_interruptible(&command, Duration::ZERO, &|| true).is_none());
    assert!(matches!(
        execute_interruptible(&command, command.by, &|| false),
        Some(Err(Failure {
            cause: Cause::Expired,
            ..
        }))
    ));
    let left = Duration::from_millis(1);
    let delayed_check = || {
        assert!(stdx::time::wait_until(stdx::Deadline::after(left)).is_ok());
        false
    };
    assert!(matches!(
        execute_interruptible(&command, command.by.saturating_sub(left), &delayed_check),
        Some(Err(Failure {
            cause: Cause::Expired,
            ..
        }))
    ));
    assert!(matches!(
        execute(&command, Duration::ZERO),
        Err(Failure { cause: Cause::Exited { code: Some(17), stderr }, .. }) if stderr == bytes
    ));
}

fn check(tags: &[&str], expect: &Expect) {
    let outcomes: Vec<String> = (tags.iter())
        .map(|&tag| match RunTag::try_from(tag.to_owned()) {
            Ok(tag) => format!("`{}` parsed", tag.as_str()),
            Err(error) => error,
        })
        .collect();
    expect.assert_eq(&outcomes.join("\n"));
}

#[test]
fn run_tags() {
    check(
        &[
            "20261105-122057-9802092b",
            "pk-4242-cleanup-other",
            "selftest.v2_a",
            "",
            // Filter parsers may trim a value, so a trailing space could match another run.
            "pk-run ",
            "pk/run",
            "-pk",
            ".pk",
        ],
        &expect![[r#"
            `20261105-122057-9802092b` parsed
            `pk-4242-cleanup-other` parsed
            `selftest.v2_a` parsed
            the run tag is empty: use only ASCII letters, digits, `_`, `.` and `-`, at least one
            the run tag `pk-run ` holds ` `: use only ASCII letters, digits, `_`, `.` and `-`
            the run tag `pk/run` holds `/`: use only ASCII letters, digits, `_`, `.` and `-`
            the run tag `-pk` starts with `-`: start it with an ASCII letter or digit
            the run tag `.pk` starts with `.`: start it with an ASCII letter or digit"#]],
    );
}
