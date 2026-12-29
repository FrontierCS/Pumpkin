# Testing

Run a crate's tests with `cargo xtask test --package <crate> [filter]`. Like CI, it runs each test in its own process.

Test behavior that a caller relies on. Use an integration test when the public interface lets you exercise that behavior. When a test needs private access, put a `#[cfg(test)]` module beside the code it exercises and remove `test = false` from the target in `Cargo.toml`. Keep test helpers out of the public API.

Each integration test binary links the package again. Keep at most one per package, with a single entry point under `tests/`.

Make sure that a test passes until what it checks is broken. One that pins a whole message, page or transcript, or a number that no caller relies on, fails on changes that nobody would mind, and teaches people to update it unread. Check the part that a reader or a caller acts on. If there is none, delete the test.

Make sure that a test fails when what it checks is broken. A bug often makes Pumpkin wait where it should act, as when it no longer kills a child. Nextest kills a test that runs for too long, so let a stand-in that must be killed outlast that limit.

A stand-in for another program pins only what its author expected. A local server can stand in for a documented network API, such as a model provider's.

## Snapshots

Use a snapshot when all that it shows is what the test checks, such as the steps that a body takes, or how a problem shows its line and the calls it is in. Otherwise, assert the part that matters.

Make a snapshot show the behavior the test pins, so a diff shows the change it caught. Mask incidental values such as timestamps and temporary paths. `cargo xtask test --update --package <crate> [filter]` rewrites each snapshot that differs, and then runs the tests as usual; inspect the diff afterward.

A snapshot is an inline expectation, `expect![[...]]`, in the test's source, or an SVG file of styled terminal output beside the test.

CI runs neither containerd nor BuildKit, so it can't tell when a snapshot of a test that needs them goes stale. After a change to what such a test shows, refresh it on a machine with both: `cargo xtask live containerd --update` takes a package and a filter too.

The tables of keys in the guides, and the JSON Schema of the calls of a provider's program, come from the doc comments of the types they describe. `cargo xtask test --update --package guides` rewrites them.

[expect-test's inline expectations](https://github.com/rust-analyzer/expect-test/blob/9e616f9e8e94cd80b0f09155b7d9b4c57e133dbc/src/lib.rs#L21-L37)

## Examples in documentation

For a Rust API, use a rustdoc example with an assertion, which `cargo xtask ci --full` runs. Tests also run the Starlark examples in the tables of the language guide and the workflow guide.

## CI and release checks

CI has two tiers, and the author runs both by hand. GitHub runs nothing for a PR.

- `cargo xtask ci` runs on every finished change.
- `cargo xtask ci --full` also runs the slower checks that a release needs. An author runs it on a change to `sandboxd`, `pumpkin-docker` or the dependencies, features or linker settings they build with, or to a doc comment or a doctest. The maintainer of a release runs it on the release candidate.

CI checks no example for a cloud or a cluster, so try a change to one there. After a change to one in Terraform, run `terraform fmt -recursive` in its directory, and `terraform init -backend=false` and `terraform validate` in its root. These read no policy, so after a change to one, also run `terraform plan` on a deployment.

CI retries a failed test. A test that then passes is reported as flaky, and does not fail the run. What each check printed stays in `target/ci`, and what a failed try printed in `target/nextest/default/junit.xml`.

Keep tests in `cargo xtask ci --full` independent of containerd, BuildKit, and external services. Loopback connections, temporary files and a stand-in provider are fine. `cargo xtask live` runs the checks that need containerd and BuildKit. A test depends only on what it sets up, never on the machine's own configuration, such as `/etc/pumpkin` or `~/.config`, so it passes the same on a laptop, a controller or CI.

The maintainer who makes a release chooses which release candidates get a live run. For those, run `cargo xtask live containerd` and `cargo xtask live controller` from a clean checkout before teams upgrade. They need local containerd and BuildKit, Docker, `nerdctl` and `ssh-keygen`. For a provider that is a program, run `cargo xtask live provider <configuration>` too, which [tries all that a program has to do](../provider-programs.md#trying-it). Its probes are the example `probe`.

Most trials of an untagged build need no upload. `pumpkin run --controller` installs itself on the controller for its own jobs. The image of `deploy/containerd` takes a local install as the build context `pumpkin`, as `cargo xtask live controller` gives it. Only a controller that updates itself, or a member's launcher, downloads its build:

1. `cargo xtask release <name>` makes an archive, its `pumpkinversion` and its launcher, under any name.
2. Put the archive at an HTTPS address that a plain `curl` can fetch.
3. In the `pumpkinversion` line, put that address in place of GitHub's, and set the line as `release` in the controller's settings. As the `.pumpkinversion` beside the launcher that step 1 made, it gives a member the same build.

The address has to last as long as a new controller or a new member may need it.
