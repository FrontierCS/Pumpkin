# Writing

This guide is for anyone writing Pumpkin's docs, code comments, or GitHub text. Document what callers need to know about an interface. Use a comment when a maintainer needs the reason for a choice. Keep each explanation where readers will look for it.

Open each page by saying what it covers and who it is for. Give the reason with each rule that is not obvious, so readers can apply it to a case it does not name. Keep each sentence short enough to read once, and carry its link to the one before in words such as "so", "because", and "but".

Ask two questions of each comment and doc. What question does it answer for its reader? If you cannot name one, delete it. Would it change if the code changed and its purpose did not? If it would, it describes the implementation: say what the code is for instead, or delete it.

Write a commit message or a PR description for a reader who has the diff. Say why the change is needed and how it meets that need, and leave out what the diff shows, such as the files touched or the new text. A commit body that needs more than two short paragraphs probably describes more than one change.

Give readers a working example or a configuration file they can use directly. When the answer depends on their installation, show the command that reports it.

Use the names in the [glossary](../glossary.md), and define a new term there. Put measurements in the issue or pull request that uses them to justify a change.
