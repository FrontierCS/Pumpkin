# Preparing a change for review

This guide is for anyone who prepares or reviews a Pumpkin PR. A [maintainer](../glossary.md#maintainer) reviews each PR and merges it.

For a new command, public API, or feature, name its consumer in this change or a linked one. Discuss a proposal without a caller before implementing it. Explain why a new crate, dependency, or public item belongs in Pumpkin. For a breaking change, show what task authors gain and how they migrate.

Compare mature implementations and check current documentation for interfaces that change. Cite the upstream code that shaped a design, using a commit permalink. Check that the link opens. Discuss options or safeguards without precedent before adding them.

When a choice depends on a deployment, measure the outcome in the smallest representative run with the real client, transport, and service. Keep a measuring tool in `cargo xtask` when others will need to repeat the measurement.

## Commit subjects and PR titles

Pumpkin squash-merges each PR, so the PR's title becomes the subject of its commit on `main`. Write the title, and each commit subject, as `<subsystem>: <summary>`.

- The subsystem is the crate or top-level directory the change is about, such as `route`, `xtask`, or `docs`. Use `treewide` for a change across many.
- The summary starts with a lowercase imperative verb and has no final period.
- Aim for a subject under 60 characters.

## PR descriptions

Say what the change does and why it matters, and link the issue when it gives the reviewer context. Name the checks you ran, and list the review findings you left for the maintainer. Draft the text locally and check it with `cargo xtask prose <file>`, which flags links to code at a moving revision and retired words.

## Reviewing a PR

Give each change to code under `crates/` or `providers/` an independent review and a round of fixes. The reviewer reads only the code, not the author's account of it. Fix the findings a caller can reach, and list the rest in the PR description for the maintainer. Investigate a failing check before attributing it to the base. When a mistake recurs, consider a test or a clearer instruction. Add a rule only when it helps a contributor make a decision.

Keep a PR in draft while it is not ready to merge, such as while it waits on another PR or conflicts with its base. Append commits for review fixes. If the base moves, check out the PR branch and run `git rebase --onto NEW_BASE OLD_BASE`. Substitute the updated parent for `NEW_BASE` and the commit the branch was based on for `OLD_BASE`. Rebase stacked branches in parent-first order. Use `--force-with-lease` when pushing the rebased branch.

Run tests after the rebase, not through `git rebase --exec` or a Git hook. Both export `GIT_DIR`, so a test that runs `git` in a scratch repository would act on the repository being rebased.

Mark the PR ready once `cargo xtask ci` passes on its head and its [description](#pr-descriptions) matches the change.
