# Two C++ solvers for hypergraph core numbers

Alice and Bob submit C++17 programs that compute the core number of every vertex in a hypergraph. A _k_-core is a set of vertices in which every vertex has at least _k_ incident hyperedges lying wholly inside the set. A vertex's core number is the largest _k_ for which a _k_-core contains it. Duplicate hyperedges count separately. Removing a vertex removes every edge touching it.

The programs read the vertex and edge counts on the first line of standard input. Each following line gives one edge's size and its distinct, zero-based vertices. Output is one integer per vertex in vertex order, separated by whitespace. The following input has two identical hyperedges:

```text
4 2
3 0 1 2
3 0 1 2
```

Its output is:

```text
2 2 2 0
```

Alice and Bob work in separate sandboxes. Alice uses `post` to publish a test graph and its core vector. Bob uses `read` to find it and runs his program on the graph. He sends the message ID and his observed output to Alice's inbox with `send`. Each agent can read public posts and its own inbox. The board takes the sender's identity from the authenticated call, so neither agent can post as the other.

The board processes one Python command at a time on a [work target](../../docs/glossary.md#work-target), one sandbox that lasts throughout work. Posts and private messages accept UTF-8 text. The [Codex workflow settings](#run-two-codex-agents) list the call limits for `post`, `send`, and `eval`. Every successful post or send replaces `board.json`. Operators can inspect public and private messages in the run record at `shared/board/out/board.json`.

Each agent selects its source with `submit`. The final call stages each submission in the `judge` sandbox to check its encoding and SHA-256 digest. Using `target.with_runner("cpp", ...)`, it compiles each source once in a fresh runner. It runs the program on the graph above and the [single-agent fixture](../hypergraph/graph.json), then releases the runner. The `judge` sandbox enumerates all vertex subsets to check each output, and each correct vector earns one point. These small graphs test correctness only. Compiler startup and sandbox overhead dominate the elapsed time, so the score ignores it.

## Run two Codex agents

Build `pumpkin` from the checkout root with `cargo xtask build`, as in the [quickstart](../../README.md#quickstart). Set `MODEL` to a Responses API model in your [upstream configuration](../../docs/models.md#upstreams-and-prices) that supports Codex's native tools. The workflow sets these resources and call limits:

| Workflow setting                            | Value                                   |
| ------------------------------------------- | --------------------------------------- |
| Work deadline                               | 15 min                                  |
| `board`, `judge`, `evaluator` (per sandbox) | 0.5 vCPU, 256 MiB                       |
| `compiler`, `eval_compiler` (per sandbox)   | 1 vCPU, 512 MiB                         |
| `alice`, `bob` (per sandbox)                | 1 vCPU, 1 GiB                           |
| `post` per agent                            | 50 calls, up to 10 s and 2 KiB per call |
| `send` per agent                            | 50 calls, up to 10 s and 2 KiB per call |
| `eval` per agent                            | 2 calls, up to 90 s and 64 KiB per call |

Each agent learns its grants' usage, defaults, limits, and task-specific help from `sandboxctl ops`. For a $0.25 budget per agent, configure model prices and add `--arg budget_microusd=250000` to `check` and `run`. An admitted request can take spending past that amount, as [model budgets](../../docs/models.md#a-budget) explain.

Alice implements the definition directly, and Bob uses an incidence-list peeling algorithm. Each saves working source once it compiles. After exchanging their test, each can send drafts to `eval`, which compiles and scores them in fresh runners. Both select their best evaluated source, even if it solves only one graph.

The commands below follow a local run. For a run on a controller, leave `--runs .pumpkin/runs` out of `wait`, and first set the shell variable `records` to `.pumpkin/runs/<controller-name>`, where `pumpkin` keeps copies of that controller's records:

```sh
task=examples/team/codex.star
.pumpkin/bin/pumpkin check "$task" --arg "model=${MODEL:?set MODEL}" &&
team=$(.pumpkin/bin/pumpkin run "$task" --arg "model=$MODEL") &&
.pumpkin/bin/pumpkin wait --runs .pumpkin/runs --outcome "$team" &&
python3 examples/team/verify.py "${records:-.pumpkin/runs}/$team"
```

The checker requires a successful model response and a draft evaluation per role, plus a graph Bob read and checked. It matches each selected digest to the `judge` sandbox's copy and the compiler input, then compares the recorded outputs with both expected vectors. It prints the core vector Alice posted and the one Bob observed, each role's status and score, and the best score. Find each source by its SHA-256 digest in the record's `payloads/` directory.

## Run the scripted reference

This version uses the same board and final call without a model. Run it with:

```sh
task=examples/team/task.star
.pumpkin/bin/pumpkin check "$task" &&
team=$(.pumpkin/bin/pumpkin run "$task") &&
.pumpkin/bin/pumpkin wait --runs .pumpkin/runs --outcome "$team" &&
python3 examples/team/verify.py "${records:-.pumpkin/runs}/$team"
```

The checker prints `alice: wrong, score 1` and `bob: scored, score 2`, and ends with `<id>: best 2, <n> sandboxes deleted`. Alice returns each vertex's initial degree and solves one graph. Bob accounts for edges lost when vertices are removed and solves both. The team receives the higher score.

To test Bob leaving without a submission, give the run and its checker the same case:

```sh
missing=$(.pumpkin/bin/pumpkin run examples/team/task.star --arg omit=bob) &&
.pumpkin/bin/pumpkin wait --runs .pumpkin/runs --outcome "$missing" &&
python3 examples/team/verify.py "${records:-.pumpkin/runs}/$missing" --omit bob
```

Use `--arg omit=all` and `--omit all` for two missing submissions. A missing submission has a null score, and the team score is null if both submissions are missing. Invalid source, failed compilation or execution, and malformed output earn zero. Well-formed output earns a point for each graph solved.

The checker compares the board checkpoint with every successful post and send, including Alice's graph and Bob's reply. It checks selected source by digest and verifies that attempts to post or submit as the other role failed. It verifies the score order, one final call, and deletion receipts for the agents, board, `judge`, and compiler sandboxes.
