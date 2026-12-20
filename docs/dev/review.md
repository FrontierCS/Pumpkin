# Preparing a change for review

This guide is for anyone who prepares or reviews a Pumpkin PR. A maintainer reviews and merges each PR. Keep each PR to one change. Write an issue so that someone can start the work from it.

For a new command, public API, or feature, name its consumer in this change or a linked one. Discuss a proposal with no caller before you implement it. Explain why a new crate, dependency, or public item belongs in Pumpkin. For a breaking change, show what task authors gain and how they migrate.

Compare mature implementations. For interfaces that change, check current documentation. Cite the upstream code that shaped a design, using a commit permalink. Check that the link opens. Discuss options or safeguards without precedent before adding them.

When a choice depends on a deployment, measure the outcome in the smallest representative run with the real client, transport, and service. Keep a measuring tool in `cargo xtask` when others will need to repeat the measurement.

## Commit subjects and PR titles

Pumpkin squash-merges each PR, so the PR's title becomes the subject of its commit on `main`. Write the title, and each commit subject, as `<subsystem>: <summary>`.

- The subsystem is the crate or top-level directory the change is about, such as `route`, `xtask`, or `docs`. Use `treewide` for a change across many.
- The summary starts with a lowercase imperative verb and has no final period.
- Aim for a subject under 60 characters.

## PR descriptions

Say why the change is needed and how it meets that need, as the [writing guide](writing.md) says. Link the issue when it gives the reviewer context. Name the checks you ran, and list the review findings you left for the maintainer. Draft the text outside the checkout, where neither Git nor the repository lint picks it up. Check it with `cargo xtask prose <file>`, which flags retired words and links to code at a moving revision. Disclose AI assistance with the `AI-assisted:` trailer that [AGENTS.md](../../AGENTS.md) describes. An agent may draft an issue or a PR, but you open it yourself, after reading and editing the draft. Be prepared to explain any code you submit.

## Reviewing a PR

Give each change to code under `src/` an independent review and a round of fixes. The reviewer reads only the code, not the author's account of it. Fix the findings a caller can reach, and list the rest in the PR description for the maintainer. Investigate a failing check before blaming it on the base.

Keep a PR in draft while it is not ready to merge, for example while it waits on another PR or conflicts with its base. Append commits for review fixes. If the base moves, rebase each PR branch with `git rebase --onto <new base> <old base>`, a stack's parents first. Then push with `--force-with-lease`. Run tests after the rebase, not through `git rebase --exec` or a Git hook, which export `GIT_DIR`.

Mark the PR ready once `cargo xtask ci` passes on its head, and `cargo xtask ci --full` where [the testing guide](testing.md#ci-and-release-checks) calls for it, and its [description](#pr-descriptions) matches the change.
