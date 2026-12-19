use std::fs;

use stdx::Context as _;
use stdx::process::{self, Environment};

use crate::repo::STEP_TIMEOUT;
use crate::{Result, read, root};

mod table;

const PATH: &str = "src/providers/ec2/src/identity/certificates.rs";

// The fetch's bounds on its time and size. AWS's page is about 150 KiB, so each leaves it ample
// room.
const FETCH_SECONDS: u64 = 60;
const FETCH_MAX_BYTES: u64 = 4 << 20;

pub(crate) fn write() -> Result<()> {
    let (source, regions_count) = table::generate(&fetch()?)?;
    fs::write(root().join(PATH), source).context(format_args!("writing {PATH} failed"))?;
    println!("xtask: wrote the certificates of {regions_count} regions to {PATH}");
    Ok(())
}

fn fetch() -> Result<String> {
    let mut curl = process::command("curl", Environment::Inherited);
    curl.args(["--location", "--silent", "--show-error", "--fail"])
        .args(["--proto", "=https", "--tlsv1.2"])
        .args(["--max-time", &FETCH_SECONDS.to_string()])
        .args(["--max-filesize", &FETCH_MAX_BYTES.to_string()])
        .arg(table::URL);
    read(&mut curl, STEP_TIMEOUT)
}
