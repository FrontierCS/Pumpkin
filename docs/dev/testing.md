# Testing

This guide is for anyone adding or changing a test. Run a crate's tests with `cargo xtask test --package <crate> [filter]`. Like CI, it runs each test in its own process. Each package has at most one integration test binary, because each binary links the package again. It is a file or directory directly under `tests/`, such as `src/app/schema/tests/ir.rs` or `src/app/pumpkin/tests/it/`.

Test behavior a caller relies on through its public interface, from the package's integration test binary rather than a `#[cfg(test)]` module. Keep each test quick: nextest kills a test that runs too long, as `.config/nextest.toml` sets. A stand-in for another program pins only what its author expected. A local server can stand in for a documented network API, such as a model provider's.

## Snapshots

Make a snapshot show the behavior the test pins, so a diff shows the change it caught. Mask incidental values such as timestamps and temporary paths. `cargo xtask update snapshots --package <crate> [filter]` rewrites each snapshot that differs; inspect the diff afterward.

A snapshot is an inline expectation, `expect![[...]]`, in the test's source; an SVG file of styled terminal output beside the test; or a `snapshot` block in a guide, which `git grep` on its name finds the test of. When an SVG or a guide's block differs, the failing test prints the command that updates it.

CI runs neither containerd nor BuildKit, so it can't tell when a snapshot of a test that needs them goes stale. After a change to what such a test shows, refresh it on a machine with both by adding `--containerd`.

[expect-test's inline expectations](https://github.com/rust-analyzer/expect-test/blob/9e616f9e8e94cd80b0f09155b7d9b4c57e133dbc/src/lib.rs#L21-L37) · [xflags' marked regions](https://github.com/matklad/xflags/blob/bc37dc0b02dd3853aff7cafff1c4f0dd4293af45/crates/xflags-macros/src/update.rs#L3-L66)

## Examples in documentation

In [docs/examples/hello/count.star](../examples/hello/count.star), `# section:count` and `# endsection:count` mark the lines shown in the [language guide](../language.md). To include that section in another guide, copy the following Markdown:

````markdown
<!-- include: docs/examples/hello/count.star#count -->

```python

```

<!-- endinclude -->
````

Keep the blank lines around the fenced block. Paths start at the repository root. The anchor after `#` names the section, so omit it to copy the whole file.

The excerpt tool sees only files in Git's index, so stage a new guide or source file with `git add` first. Run `cargo xtask update excerpts` to fill the block. CI checks the result.

For a Rust API, use a rustdoc example with an assertion. `cargo xtask ci --full` runs `cargo test --doc --workspace --locked`. Pumpkin also tests the guides' hand-written Starlark tables, the way Cargo checks the examples in its SemVer chapter. The tests in `src/app/lang/tests/it/guides.rs` evaluate the language guide's Expressions table and run each call of the workflow guide's Example call table. [Rustdoc book](https://doc.rust-lang.org/rustdoc/write-documentation/documentation-tests.html) · [Cargo's SemVer checks](https://github.com/rust-lang/cargo/blob/26bba48309d080ef3a3a00053f4e1dc879ef1de9/crates/semver-check/src/main.rs#L1-L9)

## CI and release checks

CI has two tiers, and the author runs both by hand. GitHub runs nothing for a PR. `src/tools/xtask/src/ci.rs` orders the checks.

- `cargo xtask ci` runs on every finished change. It leaves out the slow tests that `default-filter` in `.config/nextest.toml` lists, which time out on a busy machine.
- `cargo xtask ci --full` also runs the slower checks, among them those tests. An author runs it on a change to `sandboxd`, `ec2-boot` or the dependencies, features or linker settings they build with, to a doc comment or a doctest, to `deploy/aws`, or to one of the slow tests or their timeout. The maintainer of a release runs it on the release candidate.

`cargo xtask test` runs the slow tests too, with the limit that `.config/nextest.toml` gives them.

The repository lint is the test `tidy_repository::repository_tidy`, in `src/tools/xtask/tests/it/tidy_repository.rs` and its modules. Add a rule there, and test it in `src/tools/xtask/tests/it/main.rs`. API bans are in `.clippy.toml`, and test timeouts and the slow tests in `.config/nextest.toml`. The lint's messages state each rule and its fix, so no guide lists them.

CI retries a failed test. A test that then passes is reported as flaky, with the output of the try that failed, and does not fail the run.

Keep tests in `cargo xtask ci --full` independent of containerd, BuildKit, and external services. Loopback connections and temporary files are fine. A test depends only on what it sets up, never on the machine's own configuration, such as `/etc/pumpkin` or `~/.config`, so it passes the same on a laptop, a controller or CI.

The maintainer who makes a release chooses which release candidates get a live run. For those candidates, run the checks that `cargo xtask release --help` gives before teams upgrade.
