# Working on Pumpkin

Before you start, read the guide that covers your change: [style](docs/dev/style.md), [testing](docs/dev/testing.md), [writing](docs/dev/writing.md) for docs and GitHub text, or [review](docs/dev/review.md).

To write a commit message, follow [the commit skill](.agents/skills/writing-commit-messages/SKILL.md). To review a branch, follow [the review skill](.agents/skills/review-branch/SKILL.md). Some tools load these skills from `.agents/skills/` by themselves, and the rest find them here.

## Commands

- Run the narrowest affected test while editing, because the workspace's tests are slow. For example, `cargo xtask test --package schema placement` runs the schema tests whose names contain `placement`, each in its own process as CI does.
- For a change to shared behavior, run the crate's tests, such as `cargo xtask test --package schema`.
- Format Rust and Markdown with `cargo xtask fmt`. It formats only files Git tracks, so `git add` a new Markdown file first.
- Format Starlark with `.pumpkin/bin/pumpkin fmt <file>...` on the files you changed, after `cargo xtask build` has made `.pumpkin/bin/pumpkin`. Name them, because without paths it also rewrites the language test fixtures, which pin source locations.
- Run `cargo xtask ci` on the finished change, because it runs the checks every PR must pass.
- When you run a development build, pass `--config` to `check` and `run`, and `--runs .pumpkin/runs` to `wait`, `ls`, `view`, `cancel`, and `reap`, as the [quickstart](README.md#quickstart) does for `view`. The example READMEs omit `--config`, so add it. Otherwise `pumpkin` reads `~/.config/pumpkin/pumpkin.toml`, which may send commands to a live controller.

## Directory structure

[`docs/architecture.md`](docs/architecture.md) explains how Pumpkin runs a workflow and where each part's code lives.

- `crates/` holds the CLI, runtime, and shared libraries.
- `providers/` holds the Docker, EC2, and Modal implementations.
- `xtask/` holds contributor commands.
- `docs/dev/` holds the guides to coding style, testing, writing, and review.
- `docs/glossary.md` defines project terms.

## Issues and PRs

- Never push, and never open, edit, close, or comment on an issue or PR. The person you work for does that, after reading and editing what you drafted, because they answer for what is posted.
- Keep each PR to one change, and title it as the [review guide](docs/dev/review.md#commit-subjects-and-pr-titles) says.
- Draft GitHub text locally, outside the checkout, with the contents the [review guide](docs/dev/review.md#pr-descriptions) gives. For a draft saved as `pr-body.md`, run `cargo xtask prose pr-body.md`. Give the draft to the person you work for, who edits and posts it.
- End AI-assisted commits and GitHub text with `AI-assisted: <model IDs>`. List the contributing models by their lowercase IDs, separated by commas, such as `AI-assisted: claude-opus-5.5, gpt-6.2-sol`.
