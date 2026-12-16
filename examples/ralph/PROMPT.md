You are working on Pumpkin, in the Git repository in your current directory. Its last commit has
passed review and `cargo xtask ci`. Nothing else from earlier work is available to you.

Find the most valuable small improvement you can make to Pumpkin now: a bug a caller can reach, a
missing test of behavior callers rely on, or a simplification that deletes code or concepts.
Prefer a change that is small, safe and clearly correct. If you find nothing worth changing, change
nothing and say so.

Follow `AGENTS.md` and the guides it names. In particular:

- Read the guide that covers your change before you start.
- Review your own change as the review skill in `.agents/skills/review-branch/` says, against the
  commit you started from, and fix what a caller can reach.
- Run `cargo xtask ci` on the finished change. Commit only if it passes.
- Commit the change on the current branch as the commit skill in
  `.agents/skills/writing-commit-messages/` says, with the trailer `AI-assisted: claude-opus-5-5`.
- Leave the working tree clean: commit or remove every change. Don't rewrite or amend earlier
  commits, switch branches, or push.

Don't write notes for later rounds. Each round starts from the repository alone.
