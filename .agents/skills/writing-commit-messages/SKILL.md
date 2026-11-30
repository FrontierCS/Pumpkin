---
name: writing-commit-messages
description: Draft a Pumpkin commit message from a diff when asked to write a message or commit a change.
---

# Writing commit messages

```text
<subsystem>: <summary>

<issue or PR reference, if relevant>

<why the change is needed, and how it meets that need>

<applicable trailers>
```

Read the diff for the intended commit. Write the subject in the form that the [review guide](../../../docs/dev/review.md#commit-subjects-and-pr-titles) gives, which PR titles share.

Omit empty optional blocks. Write the body as the [writing guide](../../../docs/dev/writing.md) says: for a reader who has the diff, in two short paragraphs at most. Wrap the body at about 72 characters. Follow the attribution rule in the root `AGENTS.md`.

When asked for a draft, reply with the message and do not commit. When asked to commit, check the staged diff before creating the local commit.
