use std::fs::{self, File};
use std::os::unix::fs::symlink;

use host::{ReleasePin, settings};
use test_support::TestDir;

const OWN: &str = "pumpkin";

#[path = "../../src/job/start/preflight.rs"]
mod preflight;

const VALID_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const VALID_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn settings_name_the_containerd_daemon_in_its_provider() {
    let mut settings: toml::Table = toml::from_str(
        "[buildkit]\nhost = \"unix:///run/buildkit/buildkitd.sock\"\n\n\
         [containerd]\nsocket = \"/run/containerd/containerd.sock\"\n\n\
         [providers.local.containerd]\n",
    )
    .unwrap();
    let refused = config::remove_unknown(&mut settings).unwrap_err();
    assert_eq!(
        refused,
        "the containerd daemon's `socket` and `namespace` belong in \
         `[providers.local.containerd]`, not `[containerd]`: move them there, and remove \
         `[containerd]`"
    );
}

#[test]
fn settings_envelope_and_drain() {
    assert_eq!(aws_host::ENVELOPES.oldest.to_string(), "2.0");
    assert_eq!(aws_host::ENVELOPES.newest.to_string(), "2.0");

    let parse = |text: &str| {
        let mut table: toml::Table = toml::from_str(text).unwrap();
        settings::take(&mut table, "settings", aws_host::ENVELOPES)
    };

    let active = parse("envelope = \"2.0\"\n[deployment]\nname = \"a\"\n").unwrap();
    assert_eq!(active.envelope.to_string(), "2.0");
    assert_eq!(active.drain, None);

    let bare_drain = parse("envelope = \"2.0\"\ndrain = {}\n[deployment]\nname = \"a\"\n").unwrap();
    assert_eq!(bare_drain.drain, Some(settings::Drain { reason: None }));

    let with_reason = parse(
        "envelope = \"2.0\"\ndrain = { reason = \"  host upgrade  \" }\n\
         [deployment]\nname = \"a\"\n",
    )
    .unwrap();
    assert_eq!(
        with_reason
            .drain
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map(ToString::to_string)
            .as_deref(),
        Some("host upgrade")
    );

    let future_minor = parse(
        "envelope = \"2.1\"\n[drain]\nreason = \"planned maintenance\"\n\
         [deployment]\nname = \"a\"\n",
    )
    .unwrap();
    assert!(matches!(
        future_minor.envelope,
        settings::Envelope::Later { version, newest }
            if version.to_string() == "2.1" && newest.to_string() == "2.0"
    ));
    assert_eq!(
        future_minor
            .drain
            .as_ref()
            .and_then(|d| d.reason.as_ref())
            .map(ToString::to_string)
            .as_deref(),
        Some("planned maintenance")
    );

    let too_long = "x".repeat(257);
    for bad in [
        "envelope = \"1.0\"\n[deployment]\n",
        "envelope = \"3.0\"\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = true\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = \"host upgrade\"\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reasno = \"typo\" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = 42 }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"   \" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"a\\nb\" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"a\\tb\" }\n[deployment]\n",
        "envelope = \"2.0\"\ndrain = { reason = \"a\\u0007b\" }\n[deployment]\n",
        &format!("envelope = \"2.0\"\ndrain = {{ reason = \"{too_long}\" }}\n[deployment]\n"),
    ] {
        assert!(parse(bad).is_err(), "expected `{bad}` to be rejected");
    }

    let without_reason = settings::drained("settings", &settings::Drain::default());
    assert!(without_reason.contains("settings hold `drain`:"));
    assert!(without_reason.contains("removed `drain`"));
    let reason_drain = with_reason.drain.unwrap();
    let with_reason_msg = settings::drained("settings", &reason_drain);
    assert!(with_reason_msg.contains("settings hold `drain` (host upgrade):"));
}

#[test]
fn each_deployment_versions_its_settings() {
    let taken = |envelope: &str, envelopes| {
        let text = format!("envelope = \"{envelope}\"\n[deployment]\nname = \"a\"\n");
        let mut table: toml::Table = toml::from_str(&text).unwrap();
        settings::take(&mut table, "the settings", envelopes).map(|taken| taken.envelope)
    };
    assert_eq!(
        taken("3.0", containerd_host::ENVELOPES)
            .unwrap()
            .to_string(),
        "3.0"
    );
    assert_eq!(
        taken("3.0", aws_host::ENVELOPES).unwrap_err(),
        "the settings are of deploy/aws's envelope 3.0, a major that this release, which takes \
         2.x from 2.0, doesn't know: raise `.pumpkinversion`, or run the `pumpkin-admin`, of a \
         release that takes 3.x"
    );
    assert_eq!(
        taken("2.0", containerd_host::ENVELOPES).unwrap_err(),
        "the settings are of deploy/containerd's envelope 2.0, older than this release takes, \
         3.x from 3.0: the controller's admin upgrades the controller to this release, settings \
         and all, as deploy/containerd's README says; until then, a member may keep a \
         `.pumpkinversion` of a release that takes 2.x"
    );
}

#[test]
fn release_pin_parsing() {
    let line = format!("v0.5.0-rc.1 {VALID_COMMIT} {VALID_SHA}");
    let pin = ReleasePin::try_from(line.clone()).unwrap();
    assert_eq!(pin.tag(), "v0.5.0-rc.1");
    assert_eq!(pin.commit(), VALID_COMMIT);
    assert_eq!(pin.sha256().hex(), VALID_SHA);
    assert_eq!(pin.to_string(), line);
    assert_eq!(ReleasePin::parse_file(&format!("{line}\n")).unwrap(), pin);

    let table: toml::Table = toml::from_str(&format!("release = \"{line}\"\n")).unwrap();
    let deserialized: ReleasePin = table["release"].clone().try_into().unwrap();
    assert_eq!(deserialized, pin);

    for bad in [
        "",
        "v0.5.0 only_two",
        &format!("v0.5.0 {VALID_COMMIT} {VALID_SHA} extra"),
        &format!(".hidden {VALID_COMMIT} {VALID_SHA}"),
        &format!("-dash {VALID_COMMIT} {VALID_SHA}"),
        &format!("a/b {VALID_COMMIT} {VALID_SHA}"),
        &format!("v0.5.0 {} {VALID_SHA}", "A".repeat(40)),
        &format!("v0.5.0 short {VALID_SHA}"),
        &format!("v0.5.0 {VALID_COMMIT} short"),
    ] {
        assert!(
            ReleasePin::try_from(bad.to_owned()).is_err(),
            "expected `{bad}` to be rejected"
        );
    }
}

#[test]
fn start_preflight_checks_retries_and_shape() {
    let dir = TestDir::new();
    let jobs_root = dir.path().join("home/jobs");
    let job_dir = jobs_root.join("20261207-000001-abcd1234");

    assert_eq!(
        preflight::check(&job_dir, "repo", true).unwrap(),
        preflight::Decision::Proceed
    );
    assert!(!jobs_root.exists());

    assert!(preflight::check(&job_dir, "a/b", true).is_err());
    assert!(preflight::check(&job_dir, "repo", false).is_err());
    assert!(!jobs_root.exists());

    fs::create_dir_all(&job_dir).unwrap();
    File::create(job_dir.join(preflight::STARTED)).unwrap();
    assert_eq!(
        preflight::check(&job_dir, "repo", true).unwrap(),
        preflight::Decision::AlreadyStarted
    );

    fs::remove_file(job_dir.join(preflight::STARTED)).unwrap();
    symlink("/opt/pumpkin/current/bin/pumpkin", job_dir.join(OWN)).unwrap();
    assert_eq!(
        preflight::check(&job_dir, "repo", true).unwrap(),
        preflight::Decision::AlreadyStarted
    );
}
