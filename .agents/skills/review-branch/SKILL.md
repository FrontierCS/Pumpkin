---
name: review-branch
description: Review a Pumpkin branch locally, including a follow-up after fixes or a rebase.
---

# Reviewing a branch

## First review

Identify the branch this change targets. For a stacked PR, use its parent branch. Record the merge base and head commits. Read their diff in a worktree at the reviewed head.

Trace the changed behavior through a real caller. Identify a plausible regression and check whether a test would catch it. Use the [architecture guide](../../../docs/architecture.md) for affected boundaries and the [review guide](../../../docs/dev/review.md) for Pumpkin's review expectations.

Ask two questions of each new comment or doc, as the [writing guide](../../../docs/dev/writing.md) does.

- What question does it answer for its reader? If you cannot name one, report it as a candidate for deletion.
- Would it change if the implementation changed and its purpose stayed the same? If so, report that it describes the implementation, and suggest saying what the code is for instead.

## Follow-up

Read the previous findings. After a rebase, run this command with the recorded merge base and head as `OLD_BASE` and `OLD_HEAD`, and the current ones as `NEW_BASE` and `NEW_HEAD`.

```sh
git range-diff OLD_BASE..OLD_HEAD NEW_BASE..NEW_HEAD
```

Read changed patches and conflict resolutions in context. Check whether changes in the new base affect previously reviewed behavior. If the old revisions are unavailable, review the current branch from its merge base.

## Findings

Return a review summary for the author. Identify the commits reviewed. Lead with the findings that matter most. Give each a file and line, explain its consequence, and suggest a fix where one is clear. For a bug, name the condition that triggers it. Distinguish what you observed from what you inferred. On follow-up, say which earlier findings remain. If you found none, say so. List the checks you ran and any material gaps.
