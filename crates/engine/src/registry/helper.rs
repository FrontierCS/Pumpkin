//! Docker credential helper protocol (`docker-credential-<name> get`).

use std::time::Duration;

use serde::Deserialize;
use stdx::Deadline;
use stdx::process::{self, Bound, Echo, Environment, Failure, Run};

use super::{CredentialHelper, Login, RegistryAddress};

const HELPER_TIMEOUT: Duration = Duration::from_secs(30);

// Docker's credential helper protocol signals an OAuth2 identity token with this username:
// https://docs.docker.com/reference/cli/docker/login/#credential-helper-protocol
const IDENTITY_TOKEN_USER: &str = "<token>";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HelperOutput {
    username: String,
    secret: String,
}

/// Server URL key expected by Docker credential helpers and `config.json`.
///
/// Matches `buildkit`'s `authprovider.go` and `docker-cli`'s `configfile/file.go`: Docker Hub's
/// v2 host (`registry-1.docker.io`) maps to `https://index.docker.io/v1/`, and every other registry
/// uses its `host` or `host:port`.
pub(crate) fn docker_credential_key(address: &RegistryAddress) -> &str {
    match address.as_str() {
        "registry-1.docker.io" => "https://index.docker.io/v1/",
        other => other,
    }
}

pub(super) fn get(
    helper: &CredentialHelper,
    address: &RegistryAddress,
    by: Deadline,
) -> Result<Login, String> {
    let program = helper.program();
    let mut command = process::command(&program, Environment::Inherited);
    command.arg("get");
    let by = by.earlier(Deadline::after(HELPER_TIMEOUT));
    // Docker's credential helper client sends the server URL without a trailing newline.
    let run =
        Run::new(Bound::By(by), Echo::Silent).input(docker_credential_key(address).as_bytes());
    let result =
        process::run_interruptible(&mut command, run, &|| stdx::signal::caught().is_some());
    let output = result.map_err(|failure| match failure {
        Failure::Unstarted { name, error, .. } => Failure::Unstarted {
            name,
            error,
            expected: format!(
                "install `{program}` on `PATH` or update `credential_helper` in `[registries]`"
            ),
        }
        .to_string(),
        Failure::Exited { ref output, .. }
            if output.stderr.is_empty() && !output.stdout.is_empty() =>
        {
            // `docker-credential-helpers` writes error messages to stdout on non-zero exit.
            let detail = String::from_utf8_lossy(&output.stdout);
            format!(
                "`{program} get` for `{address}` failed ({}): {}",
                output.status,
                detail.trim()
            )
        }
        failure => format!("`{program} get` for `{address}` failed: {failure}"),
    })?;
    let output =
        output.ok_or_else(|| format!("`{program} get` for `{address}` was interrupted"))?;
    let parsed: HelperOutput = serde_json::from_slice(&output.stdout).map_err(|error| {
        format!("`{program} get` for `{address}` did not return valid credential JSON: {error}")
    })?;
    let login = if parsed.username == IDENTITY_TOKEN_USER {
        Login::identity_token(parsed.secret)
    } else {
        Login::basic(parsed.username, parsed.secret)
    };
    login.map_err(|error| {
        format!("`{program} get` for `{address}` returned invalid credentials: {error}")
    })
}
