//! Docker credential helper protocol (`docker-credential-<name> get`).

use std::time::Duration;

use process::{Bound, Environment, Failure, Run};
use serde::Deserialize;

use super::{CredentialHelper, Login, RegistryAddress};

const HELPER_TIMEOUT: Duration = Duration::from_secs(30);

// Docker's credential helper protocol signals an OAuth2 identity token with this username:
// https://docs.docker.com/reference/cli/docker/login/#credential-helper-protocol
const IDENTITY_TOKEN_USER: &str = "<token>";

pub const HELPER_ENVIRONMENT: Environment =
    Environment::Inherited("each credential helper takes variables of its own");

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HelperOutput {
    username: String,
    secret: String,
}

/// The key by which BuildKit finds a registry's helper in Docker's `config.json`, and
/// [asks it for a login](https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/session/auth/authprovider/authconfigprovider.go#L35-L40).
pub fn docker_credential_key(address: &RegistryAddress) -> &str {
    match address.as_str() {
        "docker.io" | "registry-1.docker.io" => "https://index.docker.io/v1/",
        other => other,
    }
}

pub fn get(helper: &CredentialHelper, address: &RegistryAddress) -> Result<Login, String> {
    let program = helper.program();
    let mut command = process::command(&program, HELPER_ENVIRONMENT);
    command.arg("get");
    // Docker's credential helper client sends the server URL without a trailing newline.
    let run =
        Run::new(Bound::Within(HELPER_TIMEOUT)).input(docker_credential_key(address).as_bytes());
    let output = process::run(&mut command, run).map_err(|failure| match failure {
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
