//! Check the portable libraries independently of the simulator's dependency features.

use std::time::Instant;

use stdx::process::{Bound, Echo, Failure, Run, Runs, Stream};

use crate::flags::Portability;
use crate::{BUILD_TIMEOUT, Result, STEP_TIMEOUT, cargo, read, tools};

const TARGETS: [&str; 3] = [
    "x86_64-pc-windows-gnu",
    "aarch64-apple-darwin",
    "i686-pc-windows-gnu",
];

pub(super) fn run(mut args: Portability) -> Result<()> {
    if args.core && args.replay {
        return Err("choose either --core or --replay".into());
    }
    if args.target.is_empty() {
        args.target.extend(TARGETS.map(str::to_owned));
    }
    let started = Instant::now();
    if !args.core {
        dependencies()?;
    }
    let mut runs = Runs::default();
    let how = Run::new(Bound::Within(BUILD_TIMEOUT), Echo::Line).foreground();
    let check = || {
        let mut check = cargo(&[
            "check",
            "--locked",
            "--quiet",
            "--keep-going",
            "--message-format",
            "short",
        ]);
        for target in &args.target {
            check.arg("--target").arg(target);
        }
        check
    };
    let mut libraries = check();
    libraries.args(["--lib", "--no-default-features"]);
    for package in [
        "stdx",
        "schema",
        "ownership",
        "controller-link",
        "retention",
        "oci",
        "placement",
        "decision",
        "lang",
        "worker",
        "provider",
        "gateway",
        "sandboxd",
        "route",
        "runtime",
        "containerd",
        "containerd-provider",
    ] {
        libraries.args(["--package", package]);
    }
    runs.start("portable libraries", &mut libraries, how);
    if !args.core {
        let mut simulator = check();
        simulator.args(["--package", "simulator", "--bin", "simulator"]);
        runs.start("simulator", &mut simulator, how);
    }
    checked(runs)?;
    eprintln!(
        "Checked {} in {:.2}s",
        args.target.join(", "),
        started.elapsed().as_secs_f64()
    );
    if args.replay {
        replay()?;
    }
    Ok(())
}

fn dependencies() -> Result<()> {
    // Check the native graph too. Target-specific dependencies can disappear
    // from every cross build while still reaching a simulator built on Linux.
    let mut tree = cargo(&[
        "tree",
        "--target",
        "host-tuple",
        "--locked",
        "--package",
        "simulator",
        "--edges",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{f}:{p}",
    ]);
    for line in read(&mut tree, STEP_TIMEOUT)?.lines() {
        let (features, package) = line
            .split_once(':')
            .ok_or("missing features in cargo tree")?;
        let name = package
            .split_whitespace()
            .next()
            .ok_or("missing package in cargo tree")?;
        if features.split(',').any(|feature| feature == "live")
            || matches!(
                name,
                "carrier" | "engine" | "io-uring" | "rustix" | "simple-dns" | "tls" | "ureq"
            )
        {
            return Err(format!("the simulator pulls in a live backend ({line})").into());
        }
    }
    eprintln!("Checked native simulator dependencies");
    Ok(())
}

fn checked(runs: Runs<&str>) -> Result<()> {
    let mut failed = Vec::new();
    for (name, result) in runs {
        match result {
            Ok(output) => {
                eprint!("{}", String::from_utf8_lossy(&output.stderr));
                eprintln!("Checked {name}");
            }
            Err(failure) => {
                match failure {
                    Failure::Exited { output, .. } => {
                        eprintln!("{name} failed ({})", output.status);
                        eprint!("{}", String::from_utf8_lossy(&output.stderr));
                    }
                    failure => eprintln!("{name} failed: {failure}"),
                }
                failed.push(name);
            }
        }
    }
    if !failed.is_empty() {
        failed.sort_unstable();
        return Err(format!("portability checks failed ({})", failed.join(", ")).into());
    }
    Ok(())
}

fn replay() -> Result<()> {
    const I686: &str = "i686-unknown-linux-gnu";
    #[derive(Debug)]
    enum Profile {
        Debug,
        Release,
    }

    let started = Instant::now();
    let mut runs = Runs::default();
    let how = Run::new(Bound::Within(BUILD_TIMEOUT), Echo::Line).stderr(Stream::Inherited);
    let simulator = |target| {
        cargo(&[
            "run",
            "--locked",
            "--quiet",
            "--package",
            "simulator",
            "--target",
            target,
        ])
    };
    // The dev profile optimizes Wasmi but leaves its host callbacks unoptimized.
    runs.start(
        (I686, Profile::Debug),
        simulator(I686).args(["--", "--seed", "343", "--count", "1"]),
        how,
    );
    for target in ["x86_64-unknown-linux-gnu", I686] {
        runs.start(
            (target, Profile::Release),
            simulator(target).args(["--release", "--", "--seed", "0", "--count", "1024"]),
            how,
        );
    }
    let mut first = None;
    for ((target, profile), result) in runs {
        let bytes = result
            .map_err(|failure| format!("{profile:?} replay on {target}: {failure}"))?
            .stdout;
        if let Profile::Debug = profile {
            check_debug(&bytes).map_err(|why| format!("Debug replay on {target}: {why}"))?;
            eprintln!("Judged seed 343 in the i686 debug simulator");
            continue;
        }
        if bytes.is_empty() {
            return Err(format!("Release replay on {target} produced no JSON").into());
        }
        eprintln!("{target} SHA-256 {}", tools::sha256(&bytes));
        if let Some(expected) = &first {
            if &bytes != expected {
                return Err("release output differs between x86_64 and i686 Linux".into());
            }
        } else {
            first = Some(bytes);
        }
    }
    eprintln!(
        "Matched simulator output for seeds 0 through 1023 in {:.2}s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn check_debug(bytes: &[u8]) -> Result<()> {
    #[derive(Debug, serde::Deserialize)]
    struct Batch {
        seed: u64,
        count: u64,
        judged: u64,
    }

    let batch: Batch = serde_json::from_slice(bytes)?;
    if batch.seed != 343 || batch.count != 1 || batch.judged != 1 {
        return Err(format!("expected one judged run of seed 343, got {batch:?}").into());
    }
    Ok(())
}
