# Testing

This guide is for anyone adding or changing a test. Run a crate's tests with `cargo xtask test --package <crate> [filter]`. Like CI, it runs each test in its own process. Each package has at most one integration test binary, because each binary links the package again. It is a file or directory directly under `tests/`, such as `src/app/schema/tests/ir.rs` or `src/app/pumpkin/tests/it/`. The one unit test, `language_reference` in `src/app/lang/src/reference.rs`, generates the language guide's snapshot tables.

Test behavior a caller relies on through its public interface, from the package's integration test binary rather than a `#[cfg(test)]` module. Keep each test quick: nextest kills one still running at 5 s, or longer for the groups `.config/nextest.toml` names. A stand-in for another program pins only what its author expected. A local server can stand in for a documented network API, such as a model provider's.

## Snapshots

Make a snapshot show the behavior the test pins, so a diff shows the change it caught. Mask incidental values such as timestamps and temporary paths. `cargo xtask update snapshots --package <crate> [filter]` rewrites each snapshot that differs. Inspect the diff afterward. A snapshot takes one of three forms:

- An inline expectation, `expect![[...]]`, sits in the test's source. For example, `cargo xtask update snapshots --package schema whole_mib_memory` updates the memory-limit errors.
- CLI help snapshots are SVG files in `src/app/pumpkin/tests/it/help/`, which `cargo xtask update snapshots --package pumpkin help::` rewrites. When one differs, the test fails with that file and the command that updates it.
- A `snapshot` block holds a test's expected output directly in a guide. To find the test, search for the block's name, as in `git grep --line-number '"hello-summary"'`. When the output differs, the failing test prints the command that updates the block. For example, `cargo xtask update snapshots --package lang language_reference` updates the tables in the language guide.

The Hello summary in the README, its verdict in the record guide, and the inline expectation of `run::writes_only_in_its_workspace` come from a test that needs containerd and BuildKit. CI uses neither, so it cannot tell when a change to `docs/examples/hello/` leaves them stale. After such a change, refresh them on a local containerd and BuildKit setup:

```sh
cargo xtask update snapshots --containerd --package pumpkin run::writes_only_in_its_workspace
```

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

For a Rust API, use a rustdoc example with an assertion. `cargo xtask ci --full` runs `cargo test --doc --workspace --locked`. Pumpkin also tests the guides' hand-written Starlark tables, the way Cargo checks the examples in its SemVer chapter. In `src/app/lang/tests/it/guides.rs`, `guide_expressions` evaluates the language guide's Expressions table. Each row gives its example and its value in code spans. `guide_body_methods` runs each call of the workflow guide's Example call table. [Rustdoc book](https://doc.rust-lang.org/rustdoc/write-documentation/documentation-tests.html) · [Cargo's SemVer checks](https://github.com/rust-lang/cargo/blob/26bba48309d080ef3a3a00053f4e1dc879ef1de9/crates/semver-check/src/main.rs#L1-L9)

## CI and release checks

CI has two tiers, and the author runs both by hand. GitHub runs nothing for a PR. The repository's only workflow, `.github/workflows/release.yml`, runs on tags. `src/tools/xtask/src/ci.rs` orders the checks.

- `cargo xtask ci` runs on every finished change. It runs the guide excerpt check, Clippy, the tests, rustfmt, Prettier, the Starlark formatter, `tsc` with the page tests, and the repository lint. It embeds debug builds of `sandboxd` and `ec2-boot`. It leaves out the seven tests that `default-filter` in `.config/nextest.toml` lists, which time out on a busy machine.
- `cargo xtask ci --full` also runs the slower checks: the release musl build of `sandboxd` and `ec2-boot` with its static-link check, rustdoc with warnings denied, the doctests, Terraform's fmt, init and validate, and the seven tests. An author runs it on a change to `sandboxd`, `ec2-boot` or the dependencies, features or linker settings they build with, to a doc comment or a doctest, to `deploy/aws`, or to one of the seven tests or their timeout. The maintainer of a release runs it on the release candidate.

`cargo xtask test` and `cargo xtask update snapshots` run the seven tests too, with the 30 s limit that `.config/nextest.toml` gives them.

The repository lint is the test `tidy_repository::repository_tidy`, in `src/tools/xtask/tests/it/tidy_repository.rs` and its modules. Add a rule there, and test it in `src/tools/xtask/tests/it/main.rs`. API bans are in `.clippy.toml`, and test timeouts and the seven tests in `.config/nextest.toml`. The lint's messages state each rule and its fix, so no guide lists them.

CI retries a failed test twice. A test that then passes is reported as flaky, with the output of the try that failed, and does not fail the run. The last run's report stays in `target/nextest/default/junit.xml`.

Keep tests in `cargo xtask ci --full` independent of containerd, BuildKit, and external services. Loopback connections and temporary files are fine. A test depends only on what it sets up, never on the machine's own configuration, such as `/etc/pumpkin` or `~/.config`, so it passes the same on a laptop, a controller or CI.

The maintainer who makes a release chooses which release candidates get a live run. For those candidates, run the checks that `cargo xtask release --help` gives before teams upgrade.
