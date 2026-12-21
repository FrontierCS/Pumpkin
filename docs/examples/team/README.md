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

The board processes one Python command at a time on a [work target](../../glossary.md#work-target), one sandbox that lasts throughout work. Posts and private messages accept UTF-8 text. Each agent's `sandboxctl ops` lists its call limits for `post`, `send`, and `eval`. Every successful post or send replaces `board.json`. Operators can inspect public and private messages in the run record at `shared/board/out/board.json`.

Each agent selects its source with `submit`. The final call stages each source file in the `judge` sandbox to check that it is UTF-8 and record its SHA-256 digest. Using `target.with_runner("cpp", ...)`, it compiles each source once in a fresh runner. It runs the program on the graph above and a [larger graph](judge/graph.json), then releases the runner. The `judge` sandbox enumerates all vertex subsets to check each output, and each correct vector earns one point. These small graphs test correctness only. Compiler startup and sandbox overhead dominate the elapsed time, so the score ignores it.

## Run two Codex agents

Give a Responses API model that supports Codex's native tools, from a configuration with its upstream, as [the examples' guide](../README.md) says.

For a $0.25 budget per agent, add `--arg budget_microusd=250000`, as [model budgets](../../models.md#a-budget) explain.

The prompt asks Alice to implement the definition directly and Bob to use an incidence-list peeling algorithm. It asks each to save source once it compiles, exchange a test, send drafts to `eval`, and select its best evaluated source. `eval` compiles and scores drafts in fresh runners.

```sh
./pumpkin run "$(./pumpkin examples --path team/codex)" --config ~/.config/pumpkin/examples.toml --arg model=model-a --wait --outcome |
python3 "$(./pumpkin examples --path)/team/verify.py"
```

The checker prints each role's status and score, and the best score. Find each source by its SHA-256 digest in the record's `payloads/` directory.

## Run the scripted reference

This version uses the same board and final call without a model. Run it with:

```sh
./pumpkin run "$(./pumpkin examples --path team)" --config "$(./pumpkin examples --path containerd.toml)" --wait --outcome |
python3 "$(./pumpkin examples --path)/team/verify.py"
```

Alice returns each vertex's initial degree and solves one graph. Bob accounts for edges lost when vertices are removed and solves both. The team receives the higher score.

To test Bob leaving without selecting a source file, add `--arg omit=bob` to `run`. Use `--arg omit=all` to have both agents leave without selecting a source file. An agent that selects no file has a null score, and the team score is null if neither selects a file. Invalid source, failed compilation or execution, and malformed output earn zero. Well-formed output earns a point for each graph solved.
