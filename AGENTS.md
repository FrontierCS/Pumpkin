# Working on Pumpkin

Before you start, read the guide that covers your change: [style](docs/dev/style.md), [testing](docs/dev/testing.md), [writing](docs/dev/writing.md) for docs and GitHub text, or [review](docs/dev/review.md).

To write a commit message, follow [the commit skill](.agents/skills/writing-commit-messages/SKILL.md). To review a branch, follow [the review skill](.agents/skills/review-branch/SKILL.md).

## Commands

- Build with `cargo xtask build`, which makes `.pumpkin/bin/pumpkin`. It needs Linux x86-64, Rustup, and a C toolchain, and the first build fetches pinned tools with `curl`, `tar`, and `xz`.
- Run the narrowest affected tests while editing, because the workspace's tests are slow. For example, `cargo xtask test --package schema placement` runs the schema tests whose names contain `placement`. For a change to shared behavior, run the crate's tests.
- Format Rust and Markdown with `cargo xtask fmt`. It formats only the Markdown that Git tracks, so `git add` a new Markdown file first.
- Format Starlark with `.pumpkin/bin/pumpkin fmt <file>...` on the files you changed. Name them, because without paths it also rewrites the language test fixtures, which pin source locations.
- Run `cargo xtask ci` on the finished change, because it runs the checks every PR must pass.
- When you run a development build, pass `--config` to `check` and `run`, and `--runs .pumpkin/runs` to `wait`, `ls`, `view`, `cancel`, and `reap`. The example READMEs omit `--config`, so add it. Otherwise `pumpkin` reads `~/.config/pumpkin/pumpkin.toml`, which may send commands to a live controller.

## Directory structure

[`docs/architecture.md`](docs/architecture.md) explains how Pumpkin runs a workflow and where each part's code lives.

- `crates/` holds the CLI, runtime, and shared libraries.
- `providers/` holds one crate for each sandbox provider.
- `xtask/` holds contributor commands.
- `docs/glossary.md` defines project terms.

## Issues and PRs

- Never push, and never open, edit, close, or comment on an issue or PR. The person you work for does that, after reading and editing what you drafted, because they answer for what is posted.
- Keep each PR to one change, and title and describe it as the [review guide](docs/dev/review.md) says.
- Draft GitHub text outside the checkout, where neither Git nor the repository lint picks it up, and check it with `cargo xtask prose <file>`. Give the draft to the person you work for, who edits and posts it.
- End AI-assisted commits and GitHub text with `AI-assisted: <model IDs>`. List the contributing models by their lowercase IDs, separated by commas, such as `AI-assisted: claude-opus-5.5, gpt-6.2-sol`.
