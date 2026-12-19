# Writing

This guide is for anyone writing Pumpkin's docs, code comments, or GitHub text.

## Write simply

Use ordinary words and simple sentences. Write a sentence the way you would say it to a colleague. If you wouldn't say it that way, say what you mean out loud, then write that down. Plain writing costs the reader less, and a mistake is harder to hide in it.

When a sentence sounds wrong, ask what you mean. A clumsy sentence often hides an unclear idea. Then cut, because most editing is removal.

State plainly what is true. Qualify a statement only where the behavior it describes is uncertain or conditional. Delete a statement you cannot confirm.

## What to write

Document what callers need to know about an interface. Use a comment when a maintainer needs the reason for a choice. Keep each explanation where readers will look for it.

Open each page by saying what it covers and who it is for. Give the reason with each rule that is not obvious, so readers can apply it to a case the rule does not name.

Ask two questions of each comment and doc. What question does it answer for its reader? If you cannot name one, delete it. Would it change if the code changed and its purpose did not? If it would, it describes the implementation: say what the code is for instead, or delete it. A reason or invariant that the code can't show passes both questions.

Give readers a working example or a configuration file they can use directly. When the answer depends on their installation, show the command that reports it.

Name code, tests and comments after what they do. Leave out labels from the work that produced them, such as review rounds, finding numbers or PR numbers, which mean nothing to a later reader.

Describe what is, not how it came to be. Words such as "now", "no longer" and "used to" that mean "since a change" mean nothing once it has landed, and the commit or pull request already says what changed. Time as a program runs is another matter: "a job that no longer runs" says what a reader may meet. Code that handles what another release left behind says what it handles, as in "A host may have this unit enabled, whose `pumpkin-admin boot-all` this build lacks."

Use the names in the [glossary](../glossary.md), and define there each new term that users or the docs need. Put measurements in the issue or pull request that uses them to justify a change.

## Commit messages and PR descriptions

Write for a reader who has the diff. Say why the change is needed and how it meets that need, and leave out what the diff shows, such as the files touched or the new text. A commit body that needs more than two short paragraphs probably describes more than one change.
