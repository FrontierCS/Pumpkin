//! CI checks the AWS module and example with pinned Terraform and provider binaries.

use std::path::{Path, PathBuf};
use std::process::Command;

use stdx::process::{self, Environment};

use crate::{Result, root, tools};

pub(super) const MODULE: &str = "deploy/aws";

// Keep the example under MODULE so recursive formatting covers it.
pub(super) const EXAMPLE: &str = "deploy/aws/examples/team";

pub(super) struct Terraform {
    binary: PathBuf,
    plugins: PathBuf,
}

impl Terraform {
    pub(super) fn prepare() -> Result<Self> {
        Ok(Self {
            binary: tools::fetched(tools::TERRAFORM)?,
            plugins: tools::terraform_plugins()?,
        })
    }

    pub(super) fn fmt(&self) -> Command {
        let mut fmt = command(&self.binary);
        fmt.args(["fmt", "-check", "-diff", "-recursive", MODULE]);
        fmt
    }

    pub(super) fn format_error(&self) -> String {
        format!(
            "{MODULE} isn't formatted, as the diff above shows: run `{} fmt -recursive \
                 {MODULE}`, then run `cargo xtask ci --full` again",
            self.binary.display()
        )
    }

    pub(super) fn init(&self, directory: &str) -> Command {
        let mut init = command(&self.binary);
        init.arg(format!("-chdir={directory}"))
            .args(["init", "-backend=false", "-input=false"])
            .arg(format!("-plugin-dir={}", self.plugins.display()))
            // A lock from a registry init may name a newer provider than the pinned plugin.
            .arg("-upgrade");
        init
    }

    pub(super) fn validate(&self, directory: &str) -> Command {
        let mut validate = command(&self.binary);
        validate.arg(format!("-chdir={directory}")).arg("validate");
        validate
    }
}

fn command(terraform: &Path) -> Command {
    // Isolate Terraform from user settings, such as `TF_CLI_ARGS` and a CLI configuration file, and
    // from HashiCorp's update checks. Keep PATH for `fmt -diff`'s `diff`, and TMPDIR for its
    // temporary files and the provider's socket.
    // https://github.com/hashicorp/web-unified-docs/blob/45e8f63984f52111e8efbb7610095c195d31427a/content/terraform/v1.15.x/docs/cli/config/environment-variables.mdx#L161-L163
    // https://github.com/hashicorp/web-unified-docs/blob/45e8f63984f52111e8efbb7610095c195d31427a/content/terraform/v1.15.x/docs/cli/commands/index.mdx#L154-L155
    // https://github.com/hashicorp/terraform/blob/87488977e32a400445e0c0b4d95c0713a5eee941/internal/command/fmt.go#L593-L610
    // https://github.com/hashicorp/go-plugin/blob/155dcddc94873a285e14b7fa24b2f6ab6139668e/server.go#L578-L579
    let mut terraform = process::command(terraform, Environment::Only(&["PATH", "TMPDIR"]));
    terraform
        .current_dir(root())
        .env("TF_CLI_CONFIG_FILE", "/dev/null")
        .env("CHECKPOINT_DISABLE", "1");
    terraform
}
