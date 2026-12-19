//! The files of a job's directory that name the build that runs it. A controller's admin reads them
//! to see which releases its jobs run, before a change that an older release would meet. `release`
//! names the build, as `pumpkin --version` shows it. `envelope` names the envelopes whose settings
//! it takes, as Cargo's caret requirement `^M.m` writes them: the minor `M.m` or a later one of
//! major `M`
//! (<https://github.com/rust-lang/cargo/blob/111443f3dc4d82a65e2306a93028f122406401c1/doc/book/src/reference/specifying-dependencies.md#L51-L57>).
//! The job's `pumpkin` link names its install.

use std::path::Path;

use stdx::whole;

use super::Envelopes;

const RELEASE: &str = "release";

const ENVELOPE: &str = "envelope";

pub(super) fn write(job: &Path, envelopes: Option<Envelopes>) -> Result<(), String> {
    // GitHub's runner likewise names its version to the service on each poll. That tells when an
    // older one may be retired:
    // https://github.com/actions/runner/blob/d1eb12d4b115c301201de27d667284e1a80f2ab5/src/Runner.Listener/BrokerMessageListener.cs#L299-L305
    let release = format!("{}\n", runtime::BUILD);
    whole::replace(&job.join(RELEASE), release.as_bytes(), 0o644)?;
    let Some(envelopes) = envelopes else {
        return Ok(());
    };
    let envelope = format!("^{}\n", envelopes.oldest);
    whole::replace(&job.join(ENVELOPE), envelope.as_bytes(), 0o644)
}
