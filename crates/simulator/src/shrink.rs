//! Replay each candidate in a fresh process. Release panics abort, and even
//! in debug builds a failed check can leave the simulator in an unknown state.

use std::cell::Cell;
use std::fmt::{Debug, Write as _};
use std::io::{self, Write as _};
use std::panic::{self, PanicHookInfo};
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::str::FromStr;
use std::time::Duration;

use clap::ValueEnum as _;
use schema::ir::Sha256Digest;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;

use super::{Case, Options, Suite, builder};

const DRAWS: usize = 256;
const MAX_PROBES: usize = 256;
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
// A passing probe exits zero. A panic with a different signature or a command
// line error must also be distinguishable from reproducing the failure.
const REPRODUCED: i32 = 86;

#[derive(Clone)]
pub(super) struct Choices(pub(super) Vec<u8>);

impl FromStr for Choices {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() > 2 * DRAWS
            || !value.len().is_multiple_of(2)
            || !value.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("use up to 256 hexadecimal byte pairs");
        }
        (0..value.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&value[i..i + 2], 16).map_err(|_| "use hexadecimal bytes"))
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

fn padded<const N: usize>(choices: &[u8]) -> [u8; N] {
    let mut bytes = [0; N];
    bytes[..choices.len()].copy_from_slice(choices);
    bytes
}

pub(super) fn bytes(seed: u64, choices: Option<&[u8]>) -> [u8; 32] {
    choices.map_or_else(|| Sha256::digest(seed.to_le_bytes()).into(), padded)
}

fn generated(suite: Suite, seed: u64) -> Option<Vec<u8>> {
    match suite {
        Suite::Driver | Suite::Offers | Suite::Quotas => Some(bytes(seed, None).to_vec()),
        Suite::Language => Some(bytes(seed, None)[..18].to_vec()),
        Suite::Topology | Suite::Installation => Some(Draw::seeded(seed).to_vec()),
        Suite::Mixed | Suite::Hosted => None,
    }
}

pub(super) struct Draw(std::array::IntoIter<u8, DRAWS>);

impl Draw {
    fn seeded(seed: u64) -> [u8; DRAWS] {
        let bits = Sha256::digest(seed.to_be_bytes());
        let mut state = u64::from_be_bytes(bits[..8].try_into().unwrap());
        std::array::from_fn(|_| {
            state = stdx::lcg_next(state);
            state.to_be_bytes()[0]
        })
    }

    pub(super) fn new(seed: u64, choices: Option<&[u8]>) -> Self {
        Self(
            choices
                .map_or_else(|| Self::seeded(seed), padded)
                .into_iter(),
        )
    }

    pub(super) fn below(&mut self, bound: usize) -> usize {
        assert!((1..=usize::from(u8::MAX) + 1).contains(&bound));
        usize::from(self.0.next().unwrap()) % bound
    }

    pub(super) fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in 1..items.len() {
            items.swap(i, self.below(i + 1));
        }
    }
}

#[derive(Clone, Copy)]
struct Current {
    seed: u64,
    suite: Suite,
    class: Option<[u8; 32]>,
}

thread_local! { static CURRENT: Cell<Option<Current>> = const { Cell::new(None) }; }

pub(super) fn track(seed: u64, suite: Suite, run: impl FnOnce()) {
    CURRENT.set(Some(Current {
        seed,
        suite,
        class: None,
    }));
    run();
    CURRENT.set(None);
}

// One assertion can check several distinct injected faults.
pub(super) fn context(class: impl Debug) {
    CURRENT.update(|current| {
        current.map(|mut run| {
            let hash = Sha256::new_with_prefix(run.class.unwrap_or_default())
                .chain_update(format!("{class:?}"))
                .finalize();
            run.class = Some(hash.into());
            run
        })
    });
}

impl Current {
    fn signature(self, failure: &PanicHookInfo<'_>) -> Option<Sha256Digest> {
        let hash = Sha256::new_with_prefix(self.class?)
            .chain_update(format!("{:?} {}", self.suite, failure.location()?))
            .chain_update([0])
            .chain_update(failure.payload_as_str()?)
            .finalize();
        Some(Sha256Digest::from(<[u8; 32]>::from(hash)))
    }
}

fn arguments(seed: u64, only: Option<Suite>, choices: Option<&[u8]>) -> Vec<String> {
    let mut args = vec![
        "--seed".into(),
        seed.to_string(),
        "--count".into(),
        "1".into(),
    ];
    if let Some(value) = only.and_then(|suite| suite.to_possible_value()) {
        args.extend(["--only".into(), value.get_name().into()]);
    }
    if let Some(bytes) = choices {
        let mut flag = String::from("--choices=");
        for byte in bytes {
            write!(flag, "{byte:02x}").unwrap();
        }
        args.push(flag);
    }
    args
}

pub(super) fn install(options: &Options) -> Result<(), String> {
    let only = options.only;
    let choices = options.choices.clone().map(|c| c.0);
    if let Some(bytes) = &choices {
        let Some(original) = only.and_then(|suite| generated(suite, options.seed)) else {
            return Err("--choices needs a generated workload".into());
        };
        let limit = original.len();
        if options.count.get() != 1 || bytes.len() > limit {
            return Err(format!("use --count 1 and at most {limit} choice bytes"));
        }
    }
    let probe = options.probe.clone();
    let hook = panic::take_hook();
    panic::set_hook(Box::new(move |failure| {
        let current = CURRENT.get();
        let signature = current.and_then(|run| run.signature(failure));
        if let Some(expected) = &probe {
            process::exit(if signature.as_ref() == Some(expected) {
                REPRODUCED
            } else {
                1
            });
        }
        hook(failure);
        let Some(run) = current else { return };
        let args = arguments(run.seed, only, choices.as_deref());
        let _ = writeln!(io::stderr(), "replay {}", args.join(" "));
        if run.suite == Suite::Driver && run.class.is_some() {
            let _ = writeln!(
                io::stderr(),
                "{:?}",
                Case::new(run.seed, choices.as_deref())
            );
        }
        if let (Some(signature), None) = (signature, &choices)
            && let Err(error) = reduce(run, &signature)
        {
            let _ = writeln!(io::stderr(), "could not shrink the replay: {error}");
        }
    }));
    Ok(())
}

fn reduce(run: Current, signature: &Sha256Digest) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let suite = Some(run.suite);
    let same = |seed, choices: Option<&[u8]>| {
        matches_failure(&exe, &arguments(seed, suite, choices), signature)
    };
    let mut seed = run.seed;
    let mut choices = generated(run.suite, seed);
    if !same(seed, choices.as_deref())? {
        return Err(io::Error::other(
            "the isolated case failed to reproduce the check",
        ));
    }
    if let Some(bytes) = &mut choices {
        let original = bytes.clone();
        minimize(bytes, |candidate| same(seed, Some(candidate)))?;
        if original == *bytes {
            return Ok(());
        }
    } else {
        // Removing a single bit always changes the selected builder fault.
        let scenario = builder::Competition::draw(seed).scenario;
        let candidates = (0..seed)
            .filter(|&trial| builder::Competition::draw(trial).scenario == scenario)
            .take(MAX_PROBES);
        for smaller in candidates {
            if same(smaller, None)? {
                seed = smaller;
                break;
            }
        }
        if seed == run.seed {
            return Ok(());
        }
    }
    let args = arguments(seed, suite, choices.as_deref());
    if !matches_failure(&exe, &args, signature)? {
        return Err(io::Error::other("the smaller input did not fail twice"));
    }
    let _ = writeln!(io::stderr(), "smaller replay {}", args.join(" "));
    Ok(())
}

fn minimize(
    bytes: &mut Vec<u8>,
    mut same: impl FnMut(&[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    let mut attempts = 0;
    let mut accept = |candidate: &[u8]| {
        attempts += 1;
        if attempts > MAX_PROBES {
            return Ok(false);
        }
        same(candidate)
    };
    let mut width = bytes.len().next_power_of_two();
    while width > 0 {
        let mut end = bytes.len();
        while end > 0 {
            let start = end.saturating_sub(width);
            for delete in [true, false] {
                let mut candidate = bytes.clone();
                if delete {
                    candidate.drain(start..end);
                } else if end == bytes.len() {
                    continue;
                } else {
                    candidate[start..end].fill(0);
                }
                while candidate.last() == Some(&0) {
                    candidate.pop();
                }
                if candidate != *bytes && accept(&candidate)? {
                    *bytes = candidate;
                    break;
                }
            }
            end = start.min(bytes.len());
        }
        width /= 2;
    }
    'byte: for i in 0..bytes.len() {
        // Small residues often select the same branch as a large draw.
        const LINEAR_SEARCH_END: u8 = 10;
        for value in 1..bytes[i].min(LINEAR_SEARCH_END) {
            let original = std::mem::replace(&mut bytes[i], value);
            if accept(bytes)? {
                continue 'byte;
            }
            bytes[i] = original;
        }
        for bit in (0..u8::BITS).rev() {
            if let Some(value) = bytes[i].checked_sub(1 << bit)
                && value >= LINEAR_SEARCH_END
            {
                let original = std::mem::replace(&mut bytes[i], value);
                if !accept(bytes)? {
                    bytes[i] = original;
                }
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "stdx::process needs the live Linux backend. Bound this portable child here."
)]
fn matches_failure(exe: &Path, args: &[String], signature: &Sha256Digest) -> io::Result<bool> {
    let deadline = Deadline::after(PROBE_TIMEOUT);
    let mut child = Command::new(exe)
        .env_clear()
        .args(args)
        .arg("--probe")
        .arg(signature.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        let result = match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code() == Some(REPRODUCED)),
            Ok(None) if deadline.remaining().is_some() => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            Ok(None) => io::Error::new(io::ErrorKind::TimedOut, "simulation replay timed out"),
            Err(error) => error,
        };
        let _ = child.kill();
        let _ = child.wait();
        return Err(result);
    }
}
