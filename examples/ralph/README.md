# Ralph loop on Pumpkin

This task runs a bounded Ralph loop on this repository as one Pumpkin run. It is for the operator who improves Pumpkin with Claude Code between releases. Each round starts Claude Code 2.1.348 in a fresh local sandbox. The session gets the same prompt, [PROMPT.md](PROMPT.md), and a clone of the last verified commit, and nothing from earlier rounds. The final call runs the rounds and verifies each result on its own sandbox. It accepts a clean descendant commit, and stops on a failure, a usage limit, or a round that changes nothing.

Claude Code signs in with the owner's subscription, directly to Anthropic. So its sandbox is a trusted role: it shares the host's network and reads one secret file, read-only, at `/run/secrets/claude_code_oauth_token`. The task names the secret but never holds it, so the token stays out of the source, image, and record. Only a machine whose configuration has `[containerd.trusted]` places a trusted role.

## Setup

You need Linux x86-64 with containerd and BuildKit as in the [Start](../../README.md#start), 8 free cores and 16 GiB of memory for a round (`--arg cpus=<n>` changes both), and `cargo xtask build`'s Pumpkin.

Make a long-lived token with `claude setup-token` and save it in a file that only your user can read. The sandbox runs as `--arg uid=<uid>`, 1000 by default, which must own it.

```sh
install -D --mode=0600 /dev/null ~/.config/pumpkin/secrets/claude_code_oauth_token
"${EDITOR:-vi}" ~/.config/pumpkin/secrets/claude_code_oauth_token
cp examples/containerd.toml ~/.config/pumpkin/ralph.toml
printf '\n[containerd.trusted.secrets]\nclaude_code_oauth_token = "%s"\n' "$HOME/.config/pumpkin/secrets/claude_code_oauth_token" >>~/.config/pumpkin/ralph.toml
```

## A batch

From a clean checkout, bundle the commit to start from, then run. Each run defaults to three rounds. Use `--arg rounds=1` for a smoke test.

The default is Fable 5.2 at `xhigh` effort. Set `--arg model=claude-fable-5-2` and `--arg effort=xhigh` to choose the model and effort for every round in the run. Claude Code accepts `low`, `medium`, `high`, `xhigh` and `max` for effort.

```sh
git bundle create examples/ralph/seed.bundle HEAD
.pumpkin/bin/pumpkin check examples/ralph/task.star --config ~/.config/pumpkin/ralph.toml --arg uid="$(id --user)"
.pumpkin/bin/pumpkin run examples/ralph/task.star --config ~/.config/pumpkin/ralph.toml --arg uid="$(id --user)" --arg rounds=3 --wait
```

The result gives the rounds run, the commits and line changes since the seed, the last verified commit (`head`), and why the loop stopped. Each round's result is in `.pumpkin/runs/<id>/leases/<n>/out/`: `project.bundle` with the whole history, `report.json`, and Claude Code's last message in `claude.txt`. `jobs/<n>/got/` keeps the verifier's record of each round as it was accepted.

To take the verified result, fetch the head that the summary or the last accepted round names, then rebuild and check:

```sh
git fetch .pumpkin/runs/<id>/leases/<n>/out/project.bundle HEAD
git merge --ff-only <head>
cargo xtask build && cargo xtask ci
```

After an interruption, the accepted rounds' bundles remain in the record. Fetch the last accepted one the same way, then start the next batch from it with a new seed bundle.
