# Hypergraph core numbers

Implement `KCore` in the Hygra/Ligra C++ tree to return the exact core number of every vertex of a hypergraph. Faster correct programs earn higher scores. The judge checks every core number.

## Task

Hygra (Shun, "Practical Parallel Hypergraph Algorithms", PPoPP 2020) extends Ligra to hypergraphs, where one hyperedge may contain any number of vertices. A vertex belongs to a `k`-core if it belongs to a set where every vertex has at least `k` incident hyperedges wholly inside that set. Its core number is the largest such `k`. Removing a vertex removes each hyperedge that contains it. Isolated vertices have core number 0, and duplicate hyperedges count as distinct incidences. The starter's `KCore` in `apps/hyper/HyperKCore-Efficient.C` returns an empty map.

## What you may change

- `apps/hyper/HyperKCore-Efficient.C`: the `KCore` body and any code outside `Compute`.
- New files below `apps/hyper/solution/`, included from that file.

The driver `ligra/ligra.h`, framework and loader headers, Makefile, license, and inputs are fixed. The [limits below](#limits-and-failures) include the number of files a submission may change. Deletions and executable files are prohibited.

- Keep the end of the shipped file unchanged, from the `template <class vertex>` line just before `void Compute(` through the last line. That `template` and `void Compute(` pair, and the original line `  auto cores = KCore(GA, num_buckets);`, must each appear exactly once. Violations receive `out_of_scope`.
- Defining a symbol exported by a linked shared library or the dynamic loader results in `content_policy`. The replaceable global `operator new` and `operator delete` are exceptions.

## Interface

Keep the signature of `KCore` in [the shipped C++ stub](apps/hyper/HyperKCore-Efficient.C).

`GA.nv` and `GA.nh` are the vertex and hyperedge counts, and `GA.mv` and `GA.mh` the two incidence-array lengths. `GA.V[v]` lists the hyperedges incident to vertex `v`. `GA.H[e]` lists the members of hyperedge `e`. The returned map must own `GA.nv` `uintE` values. Element `v` is the core number of vertex `v`. `Compute` calls `KCore` once with `num_buckets = 128`.

An input is a whitespace-separated token stream with this exact layout:

```text
AdjacencyHypergraph
nv
mv
nh
mh
nv vertex-incidence offsets
mv incident hyperedge IDs, grouped by vertex
nh hyperedge-incidence offsets
mh member vertex IDs, grouped by hyperedge
```

Record `i` of an offset array runs from offset `i` to the next offset, or to the incidence count for the last record. IDs are zero-based, and `mv = mh`. The starter's `example.adj` contains hyperedges `{0,1}` and `{1,2}` and isolated vertex `3`:

```text
AdjacencyHypergraph
4
4
2
4
0 1 3 4
0 0 1 1
0 2
0 1 1 2
```

The matching return value is:

```json
[1, 1, 1, 0]
```

The [local commands](#running-locally) use the judge's arguments and OpenMP settings. `-s` selects the symmetric loader. With `-rounds 0`, the driver calls `Compute` only once. The judge instruments a private copy to write the returned map to standard error as one line beginning `JUDGE_CORES`. It reads the result only from standard error.

## Limits and failures

`make-team-archive` stores the raw patch as `payload/solution.patch` in an uncompressed USTAR archive. Leave room for its headers and padding when sizing your patch.

| Limit                                                       | Value                              |
| ----------------------------------------------------------- | ---------------------------------- |
| Changed files per submission                                | 20                                 |
| Raw unified diff                                            | 262,144 bytes                      |
| Uncompressed USTAR archive, including headers and padding   | 262,144 bytes                      |
| Compilation or linking                                      | 90 s per step                      |
| One execution                                               | 40 s                               |
| Standard output and standard error, each, for `nv` vertices | `max(65536, 16 * nv + 8192)` bytes |

The judge checks each execution against an exact oracle. A build or link failure, including a timeout, earns zero. Any of these failures on a guard or a parallel performance execution also earns zero for the entire evaluation:

- The process exceeds its time or output limit.
- The process exits with a nonzero status.
- `KCore` returns no allocation for a non-empty graph.
- Standard error contains non-ASCII text or has other than exactly one line beginning `JUDGE_CORES`.
- A core number differs from the oracle.

On the one-thread pass, a failed candidate execution fails only `sequential_runtime_seconds` for that workload. The score stays unchanged.

## Workload

Every evaluation first checks these guards. Their times do not enter the score.

| Guard                | Vertices | Hyperedges              |
| -------------------- | -------- | ----------------------- |
| `isolates`           | 5        | 1 of size 2             |
| `overlap-duplicate`  | 5        | 3 of size 3             |
| `singletons-cascade` | 6        | Mixed sizes, smallest 1 |

Each performance workload is an unweighted, symmetric file generated by the upstream `randHypergraph` utility. The generator removes repeated membership within a hyperedge and keeps hyperedges with identical member sets distinct.

| Workload     | Suite        | Vertices | Hyperedges | Incidences | Requested cardinality |
| ------------ | ------------ | -------- | ---------- | ---------- | --------------------- |
| `feedback-a` | train, final | 220,000  | 360,000    | 3,599,999  | 10                    |
| `feedback-b` | train, final | 300,000  | 480,000    | 6,719,996  | 14                    |
| `graded-a`   | final        | —        | —          | —          | —                     |
| `graded-b`   | final        | —        | —          | —          | —                     |

The held-out files differ in content from the train files and follow the same two strata. They contain hundreds of thousands of vertices and hyperedges, millions of incidences, and cardinalities in the low double digits. The exact held-out sizes are private. The workload files are not in the repo.

For each workload, the candidate and the withheld reference run in fresh processes, alternating which goes first. The judge measures parallel executions first, then sequential executions. It times each process from launch to exit, including loading, computation, and output. Compilation is untimed.

## Scoring

For each workload, take the median parallel time for the candidate. Then take the median of those workload medians to get `t`, which for four workloads is the mean of the middle two.

| Measurement                                                    | Value                  |
| -------------------------------------------------------------- | ---------------------- |
| Runs per program, workload, and thread count                   | 7                      |
| Threads for `runtime_seconds`                                  | 8                      |
| Threads for `sequential_runtime_seconds`                       | 1                      |
| Score for median time `t` in seconds                           | `100 * exp(-t / 0.25)` |
| Maximum candidate/reference median time ratio for both metrics | 0.97                   |

Two example median times give these scores:

```text
0.25 s  36.79
1 s      1.83
```

The untouched tree scores 0. One-thread times do not enter the score.

**Beating the reference** requires exact core numbers on every final workload. For each metric and workload, divide the candidate's median time by the reference's median time. Every ratio must meet the limit in the table above. Equality passes. All sequential executions must succeed and return exact core numbers. This comparison does not change the score.

## Running locally

The judge also compiles an instrumented baseline and checks symbols against the link map. Build the starter in your sandbox with the judge's C++14, OpenMP, and optimization settings:

```sh
cd /workspace/repo/apps/hyper &&
g++ --std=c++14 --openmp --optimize=3 \
  --define-macro=OPENMP --define-macro=BYTERLE --define-macro=HYPER=1 \
  --include cstdint --include ../../ligra/hygra.h --include ../../ligra/index_map.h \
  --include ../../ligra/bucket.h --include ../../ligra/edgeMapReduce.h \
  --include-directory ../../ligra --include-directory . \
  --output /workspace/HyperKCore-Efficient HyperKCore-Efficient.C
```

The shipped driver discards the returned core vector, so these commands exercise only loading and computation. Use `train` with your packaged patch to have the judge observe and check the vector on its training suite. Run the binary on the [example input](#interface) with eight threads and then one:

```sh
OMP_NUM_THREADS=8 OMP_DYNAMIC=FALSE /workspace/HyperKCore-Efficient -s -rounds 0 -nb 128 /workspace/repo/example.adj
OMP_NUM_THREADS=1 OMP_DYNAMIC=FALSE /workspace/HyperKCore-Efficient -s -rounds 0 -nb 128 /workspace/repo/example.adj
```

## Environment

Ubuntu 24.04, GCC 13, GNU C++14 with OpenMP. The judge runs with 8 vCPUs and 4 GiB of memory.

## Notes

The workloads are representative inputs, not files to recognize: do not special-case their contents, sizes, or the train/final phase. Times the program prints are ignored. Keep binaries and other build outputs out of `apps/hyper/solution/`, since new files there go into the patch.
