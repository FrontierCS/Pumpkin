---
name: writing-commit-messages
description: Draft a Pumpkin commit message from a diff when asked to write a message or commit a change.
---

# Writing commit messages

```text
<subsystem>: <summary>

<issue or PR reference, if relevant>

<what changed and why>

<applicable trailers>
```

Read the diff for the intended commit. Write the subject in the form that the [review guide](../../../docs/dev/review.md#commit-subjects-and-pr-titles) gives, which PR titles share.

Omit empty optional blocks. Explain what happened before, what happens now, and why the change was needed. Wrap the body at about 72 characters. Follow the attribution rule in the root `AGENTS.md`.

When asked for a draft, reply with the message and do not commit. When asked to commit, check the staged diff before creating the local commit.
