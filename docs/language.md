# The workflow language

Write and format tasks in Pumpkin's subset of Starlark.

A task is written in a subset of [Starlark](https://github.com/bazelbuild/starlark/blob/master/spec.md), a Python-like language, with optional type annotations. Its entry file declares the [workflow](workflows.md), and the files it loads define [bodies](glossary.md#body), the functions that calls run.

In [Hello](examples/hello/task.star), the agent calls the job function `count`, which runs [this body](examples/hello/count.star) on a fresh sandbox of the `counter` target. The target counts the lines and bytes in the agent's file.

Apart from type annotations, accepted code follows the Starlark specification. Pumpkin reports unsupported constructs at their source and suggests alternatives.

## Files and `load`

Pumpkin searches upward from the entry file's directory for the first `PUMPKIN.star`. Its directory is the task root. `PUMPKIN.star` may hold only comments. Labels starting with `//` resolve from that root. For harnesses, see [Models](models.md#harnesses).

Use only ASCII letters, digits, `.`, `_` and `-` in each component of a label below the task root. Components must be nonempty and cannot be `.` or `..`. For example, `//my_greeting/task.star` is a valid label. `//my greeting/task.star` contains a space.

Put `load` statements first. Each imports top-level names from another file and can give each a local name.

```python
load("//lib/parts.star", "AGENT", "JUDGE_IMAGE", ending = "FINAL")
```

Names starting with `_` are private to their file. Pumpkin evaluates each file once per evaluation, even if several files load it.

The entry file is the file passed to `pumpkin check` or `pumpkin run`. `workflow()`, `image()`, and `package_name()` work only while the entry file's own statements run, directly or in a function they call. Pumpkin rejects a `def` in the entry file, so define functions, bodies included, in a library: a file the entry file loads.

## What the subset keeps

At the top level, use `load`, assignment, expression statements, and `pass`. Loaded files can also define functions with `def`. Assignments can unpack tuples and lists. Inside a function, use assignment, expression statements, `pass`, `return`, and `if`/`elif`/`else`. Parameters can have defaults and are positional until a bare `*` introduces keyword-only parameters.

| Expressions                                         | Example                                             | Value              |
| --------------------------------------------------- | --------------------------------------------------- | ------------------ |
| Literals and indexing                               | `(1, 2.5, ["a"], {"ok": True})[2]`                  | `["a"]`            |
| List comprehension                                  | `[n + 1 for n in [1, 2]]`                           | `[2, 3]`           |
| Dict comprehension and union                        | `{"a": 1} \| {k: 2 for k in ["b"]}`                 | `{"a": 1, "b": 2}` |
| Positional, keyword, and unpacked keyword arguments | `"{0}{b}{c}".format("a", b = "b", **{"c": "c"})`    | `"abc"`            |
| Conditions and comparisons                          | `"yes" if 3 > 2 and 1 in [1] or not True else "no"` | `"yes"`            |
| Number that a command printed                       | `int("3\n".strip())`                                | `3`                |
| Membership                                          | `2 not in [1]`                                      | `True`             |
| Arithmetic                                          | `(-2 + 6 * 3 - 2) / 2.0 + 7 // 3 + 5 % 3`           | `11.0`             |

Comparisons don't chain. Call a method where you name it: `f = s.join` is refused.

Use a comprehension for a loop and a top-level function for a callback.

## Values

- Integers are signed and 64-bit. Overflow fails the evaluation.
- Values are immutable. Use `+`, dict union, or a comprehension to build a new collection.
- Dict keys must be strings or numbers.
- Strings have neither length nor indexing because Starlark implementations count their elements differently.

<!-- prettier-ignore -->
| Built-ins | Available names |
| --- | --- |
| Functions | `bool`, `fail`, `float`, `int`, `len`, `sorted`, `str` |
| String methods | `endswith`, `format`, `join`, `replace`, `split`, `startswith`, `strip` |
| Dict methods | `get`, `items`, `keys`, `values` |
| JSON methods | `decode`, `encode` |

## Types

A `def` can annotate a parameter after `:` and its return type after `->`, using these types.

- `None`, `bool`, `int`, `float`, and `str`
- `list[T]` and `dict[K, V]`, with `int`, `float`, or `str` for the dict key
- the host's [handles](#handles): `Target`, `Runner`, and `Payload`

Specify element types for collections. Union types and variable annotations are unsupported.

Pumpkin checks annotated arguments on entry and the annotated result on return. Unannotated parameters accept any value.

## Pumpkin's functions and constants

<!-- prettier-ignore -->
| Function | Optional keywords |
| --- | --- |
| `workflow(*, name, roles, final, deadline_seconds)` | None |
| `arg(name, type, *, default)` | `default` |
| `image(recipe, *, context, include, mount, target, args, contexts)` | `context`, `include`, `mount`, `target`, `args`, `contexts` |
| `package_name()` | None |

`arg` reads a task's `--arg <name>=<value>`. `package_name()` returns the entry directory below the root, such as `tasks/greet`.

Give `image()` its Dockerfile's path within its build context. The context is the entry file's directory unless `context` names another below the task root. Use `mount` to map task directories into the context and `target` to select a stage. Pass build arguments in `args` and named contexts in `contexts`. [Roles](workflows.md#roles) says what a recipe must pin.

`KiB`, `MiB` and `GiB` are counts of bytes. `USD` is one US dollar in the millionths that a model budget counts. A sandbox whose role has a model route serves it at `MODEL_URL` and takes at most `MAX_MODEL_REQUESTS` requests at once.

### Build inputs

By default, `image()` takes the whole context directory. Use `include` to give the complete list of files and directories you want from it. For example, `image("Dockerfile", include = ["Cargo.toml", "Cargo.lock", ".cargo", "src"])` leaves out `target/` and other unlisted siblings.

- Write exact paths relative to the context. Use the same path components as in [labels](#files-and-load). Globs, `//` labels and `..` are invalid.
- A directory includes its contents recursively. A missing path fails `pumpkin check`.
- The Dockerfile and all mounts are always included. Leave mounted paths out of `include`. Use `include = []` when you need only the Dockerfile and mounts.

Each image sees its own selection. The controller receives the union of all declared images' inputs and the Starlark files needed to evaluate the task.

Local builds and controller submissions use the same rules. Empty directories and executable files keep their meaning. Use regular files and directories with UTF-8 names free of whitespace and control characters. Symbolic links are refused.

Directories that Pumpkin or a version control system keeps, such as `.pumpkin` and `.git`, are skipped at every depth, including in mounts. Other hidden files and directories follow the same selection rules as visible ones. For example, `.cargo/` and `.env` go into a build of the whole directory. Pumpkin does not consult Git or read ignore rules. Keep secrets out of your inputs.

## Handles

Only the host makes handles. A body can pass them to other functions but cannot return them, since its return value is JSON.

`Target` represents a job or final call's sandbox and `Runner` a callback's leased sandbox. Pass a `Payload` to `target.put` or as stdin to `target.capture`.

[Bodies](workflows.md#bodies) describes each method.

## Bounds

Workflow evaluation reads only `--arg` values and labeled files from the task. It has no access to the clock, environment, or network, so the same files and arguments produce the same workflow.

Each workflow evaluation and each body call has its own limits on steps, on memory for values, on nesting, and on active function calls.

A step is one expression evaluated, or one value visited while comparing values, checking one against an annotation, using one as a dict key, or reading the workflow into its IR.

Pumpkin reports the expression that exceeded a limit.

## Formatting and the lint

`pumpkin fmt` formats every `.star` file alike, with the bundled formatter and no configuration. `pumpkin check` ignores formatting, so use `pumpkin fmt --check` to list unformatted files.

Once a task passes its other checks, `pumpkin check` lints the files it read, which can catch mistakes on paths the supplied arguments never exercised. Its messages say what to change.
