# The workflow language

A task is written in a subset of [Starlark](https://github.com/bazelbuild/starlark/blob/master/spec.md), a Python-like language, with optional type annotations. Its entry file declares the [workflow](workflows.md), and the files it loads define [bodies](glossary.md#body), the functions that calls run. This page says how those files are written and evaluated.

[`submit.star`](../examples/submit.star) defines the body of a [now function](glossary.md#now-function), which an agent calls to set its submission.

<!-- include: examples/submit.star#submit -->

<!-- prettier-ignore -->
```python
"""The agent's submissions."""

def submit(run: Run, payload: Payload, finalize: bool = False) -> dict[str, str]:
    """Sets the calling agent's submission, replacing its previous payload.

    Args:
      run: the run's state.
      payload: the agent's submission.
      finalize: whether the call also locks the submission and ends the agent's work.

    Returns:
      `stored`, or `accepted` if the call locks the submission.
    """
    run.set_submission(payload)
    if finalize:
        run.end_work()
        return {"state": "accepted"}
    return {"state": "stored"}
```

<!-- endinclude -->

Apart from type annotations, accepted code follows the Starlark specification. Pumpkin reports unsupported constructs at their source and suggests alternatives.

<!-- snapshot: loop-diagnostic -->

<!-- prettier-ignore -->
```text
lib.star:2:5: a `for` statement is not in Pumpkin's Starlark: build the list with a comprehension, as `[f(x) for x in xs]`
    2 |     for x in []:
      |     ^^^
```

<!-- endsnapshot -->

## Files and `load`

Starting in the entry file's directory, Pumpkin searches upward for the first `PUMPKIN.star`. Its directory is the task root. `PUMPKIN.star` may hold only comments. Labels starting with `//` resolve from that root. Labels starting with `@pumpkin//`, such as `@pumpkin//harness/codex/codex.star`, resolve from the standard library. Standard library files can load only other standard library files.

Put `load` statements first. Each imports a top-level name from another file and can give it a local name.

<!-- include: crates/lang/tests/fixtures/tasks/loaded/task.star#load-alias -->

<!-- prettier-ignore -->
```python
load(
    "//lib/parts.star",
    "AGENT",
    "JUDGE_IMAGE",
    "JUDGE_USER",
    ending = "FINAL",
)
```

<!-- endinclude -->

Names starting with `_` are private to their file. Pumpkin evaluates each file once per evaluation and freezes its values, even if several files load it.

The entry file is the file passed to `pumpkin check` or `pumpkin run`. Only its top-level statements and the functions they call can invoke `workflow()`, `image()`, and `package_name()`. Pumpkin rejects a `def` in the entry file, so define functions, bodies included, in a library: a file that the entry file loads.

## What the subset keeps

At the top level, use `load`, assignment, expression statements, and `pass`. Loaded files can also define functions with `def`. Assignments can unpack tuples and lists. Inside a function, use assignment, expression statements, `pass`, `return`, and `if`/`elif`/`else`. Parameters can have defaults and are positional until a bare `*` introduces keyword-only parameters.

| Expressions                                         | Example                                             | Value              |
| --------------------------------------------------- | --------------------------------------------------- | ------------------ |
| Literals and indexing                               | `(1, 2.5, ["a"], {"ok": True})[2]`                  | `["a"]`            |
| List comprehension                                  | `[n + 1 for n in [1, 2]]`                           | `[2, 3]`           |
| Dict comprehension and union                        | `{"a": 1} \| {k: 2 for k in ["b"]}`                 | `{"a": 1, "b": 2}` |
| Positional, keyword, and unpacked keyword arguments | `"{0}{b}{c}".format("a", b = "b", **{"c": "c"})`    | `"abc"`            |
| Conditions and comparisons                          | `"yes" if 3 > 2 and 1 in [1] or not True else "no"` | `"yes"`            |
| Membership                                          | `2 not in [1]`                                      | `True`             |
| Arithmetic                                          | `(-2 + 6 * 3 - 2) / 2 + 7 // 3 + 5 % 3`             | `11.0`             |

Compare two operands at a time. Call methods directly on their receiver. If method lookup fails, the arguments are never evaluated. (see [Starlark method calls](https://github.com/bazelbuild/starlark/blob/c0af0ea03dc90d3bbc021394b693e6957cc15030/spec.md#L2530-L2534))

Use a comprehension for a loop and a top-level function for a callback. Pumpkin rejects `for` statements, `lambda`, nested definitions, and direct or indirect recursion. It also rejects variadic parameters (`*args`, `**kwargs`) and positional argument unpacking (`*args` at a call site).

Other unsupported forms include augmented assignment, slices, bitwise operators, string formatting with `%`, sequence repetition with `*`, and bytes.

## Values

Values include `None`, booleans, integers, floats, strings, lists, tuples, and dicts.

- Integers are signed and 64-bit. Overflow fails the evaluation.
- Values are immutable. Use `+`, dict union, or a comprehension to build a new collection. Methods such as `append` and `update` are unavailable.
- Dict keys must be strings or numbers.
- Strings have neither length nor indexing because Starlark implementations count their elements differently.

<!-- snapshot: builtins -->

<!-- prettier-ignore -->
| Built-ins | Available names |
| --- | --- |
| Functions | `bool`, `fail`, `float`, `int`, `len`, `sorted`, `str` |
| String methods | `endswith`, `format`, `join`, `replace`, `split`, `startswith` |
| Dict methods | `get`, `items`, `keys`, `values` |
| JSON methods | `decode`, `encode` |

<!-- endsnapshot -->

The built-ins support a subset of Starlark's argument forms. For example, `sorted` sorts numbers or strings and takes no `key`. Give `split` a separator and use `{}`, `{0}`, or `{name}` fields with `format`. `json.encode` writes JSON text, and `json.decode` reads it.

## Types

A `def` can annotate a parameter after `:` and its return type after `->`, using these types.

- `None`, `bool`, `int`, `float`, and `str`
- `list[T]` and `dict[K, V]`, with `int`, `float`, or `str` for the dict key
- the host's [handles](#handles), `Target`, `Runner`, `Run`, and `Payload`

Specify element types for collections. Union types and variable annotations are unsupported.

Pumpkin checks annotated arguments on entry and the annotated result on return. Unannotated parameters accept any value.

<!-- snapshot: type-diagnostic -->

<!-- prettier-ignore -->
```text
lib/verify.star:5:5: `_verified`'s `target` can't be the payload: give a `Target`
    5 |     _verified(payload)
      |     ^^^^^^^^^^^^^^^^^^
    the argument, the payload, is made at lib/verify.star:4:5
    in `train_call()`, called at lib/verify.star:4:5
```

<!-- endsnapshot -->

## Pumpkin's functions and constants

<!-- snapshot: pumpkin-functions -->

<!-- prettier-ignore -->
| Function | Optional keywords |
| --- | --- |
| `workflow(*, name, roles, final, deadline_seconds)` | None |
| `arg(name, type, *, default)` | `default` |
| `image(recipe, *, context, mount, target, args, contexts)` | `context`, `mount`, `target`, `args`, `contexts` |
| `package_name()` | None |

<!-- endsnapshot -->

`arg` reads `--arg <name>=<value>` as `str`, `int`, or `bool`, requiring it unless supplied a default. `package_name()` returns the entry directory below the root, such as `tasks/bench`.

Give `image()` its Dockerfile's path within its build context. The context is a directory below the task root, by default the entry file's directory, so an entry file at the root must give `context`. Use `mount` to map repository directories into the context and `target` to select a stage. Pass build arguments in `args` and named contexts in `contexts`. [Roles](workflows.md#roles) says what a recipe must pin.

<!-- snapshot: pumpkin-constants -->

<!-- prettier-ignore -->
| Constant | Value |
| --- | --- |
| `KiB` | `1024` |
| `MiB` | `1048576` |
| `GiB` | `1073741824` |
| `USD` | `1000000` |
| `MODEL_URL` | `"http://127.0.0.1:11235"` |
| `MAX_MODEL_REQUESTS` | `7` |

<!-- endsnapshot -->

`USD` counts millionths of a dollar in model budgets. Each sandbox has a model endpoint (`MODEL_URL`) and a simultaneous request limit (`MAX_MODEL_REQUESTS`).

## Handles

Only the host makes handles. A body can pass them to functions in its file but cannot return them, since its return value is JSON.

<!-- snapshot: handles -->

<!-- prettier-ignore -->
| Handle | Methods |
| --- | --- |
| `Target` | `caller`, `capture`, `get`, `put`, `run`, `with_runner` |
| `Runner` | `get`, `put`, `run` |
| `Run` | `end_work`, `set_submission` |
| `Payload` | None |

<!-- endsnapshot -->

`Target` represents a job or final call's sandbox, `Runner` a callback's leased sandbox, and `Run` the calling agent's state. Pass a `Payload` to `target.put`, `target.capture` as stdin, or `run.set_submission`.

[Bodies](workflows.md#bodies) describes each method.

## Bounds

Workflow evaluation reads only labeled files, from the task and the standard library, and `--arg` values. It has no access to the clock, environment, or network, so the same files and arguments produce the same workflow.

Each workflow evaluation and each body call has its own limits.

<!-- snapshot: bounds -->

<!-- prettier-ignore -->
| Limit | Maximum |
| --- | --- |
| Expressions evaluated | 1000000 |
| Memory for values | 256 MiB |
| Nesting depth of code and values | 128 |
| Active function calls | 48 |

<!-- endsnapshot -->

Pumpkin reports the expression that exceeded a limit.

## Formatting and the lint

`pumpkin fmt` formats every `.star` file alike, with the bundled formatter and no configuration. `pumpkin check` ignores formatting, so use `pumpkin fmt --check` to list unformatted files.

Once a task passes its other checks, `pumpkin check` lints the files it read. The lint can catch mistakes on paths the supplied arguments never exercised.

- Unused imports, local variables, and private functions or globals
- Expressions whose values go unused
- Names that some paths use before binding
- Unreachable statements
- Functions that return a value on only some paths
- Unsupported uses of values, such as iterating over a string

Give each file and public function a docstring. Document a function's parameters under `Args:` and its return value under `Returns:`. Use `lower_snake_case` names and `UPPER_SNAKE_CASE` constants. Avoid the names `l`, `I`, and `O`.
