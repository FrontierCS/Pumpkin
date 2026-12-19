# Glossary

This page defines the terms of Pumpkin's guides, help, and code, once each. An entry says what kind of thing a term names and links to where it is explained. **Not** names a word to avoid for that thing, and gives that word's own meaning, if any. The repository lint rejects a few [retired words](../xtask/src/tidy/retired_words.rs) outright.

### Action

An instruction from the [decision core](#decision-core) to the [driver](#driver), such as to start a [call](#call).

### Administrator

The person who deploys a [team](#team)'s [controller](#controller), edits its settings, and adds its [members](#member).

### Agent

A [role](#role) that runs a [harness](#harness) in its own [sandbox](#sandbox) to work on the [task](#task), with whatever [grants](#grant) and [model route](#model-route) the workflow gives it ([roles](workflows.md#roles)).

### Asset

Read-only files, such as model weights, mounted in the [`main`](#main) container of each [sandbox](#sandbox) of a [role](#role).

### Body

A [task](#task) function that a [call](#call) runs with a handle to its [target](#target) ([bodies](workflows.md#bodies)).

### Budget

A spending limit for one [model route](#model-route) entry, in millionths of a US dollar.

### Call

A request to invoke a function through a role's [grant](#grant), or the [final call](#final-call).

### Class

A [provider](#provider)'s [sandbox](#sandbox) offering with specified resources, startup bound, and price.

### Client

A [machine](#machine) that sends [runs](#run) and commands over SSH to a [controller](#controller) described in its `[controllers.<name>]` configuration. **Not** for what sends a [model request](#model-request) inside a sandbox, which is the caller.

### Companion

A [container](#container) listed in a [runner](#runner)'s `companions`, alongside [`main`](#main), with its own image and user.

### Container

An isolated set of processes in a [sandbox](#sandbox), started from an [image](#image), with its own files, user, and address: [`main`](#main) or a [companion](#companion). **Not** for a sandbox as a whole.

### Controller

A [team](#team)'s shared computer, an EC2 instance or a privileged container, that runs its members' [runs](#run) ([the controller](providers.md#the-controller)).

### Decision core

The part of the [driver](#driver) that decides the run's next [actions](#action) from each [event](#event), without I/O or a clock. Also **core**.

### Driver

The process responsible for one [run](#run). It feeds events to the [decision core](#decision-core), operates [providers](#provider), and writes the [record](#record).

### Engine

The BuildKit daemon—and, for local runs, containerd—on the [driver](#driver)'s [machine](#machine).

### Entry file

The Starlark file of a [task](#task) that `pumpkin check` and `pumpkin run` take. It declares the [workflow](#workflow) and defines no function ([the language](language.md)).

### Envelope

What a deployment makes for its [controller](#controller)'s jobs: their settings and, on AWS, what EC2 [sandboxes](#sandbox) need. The settings give its version, `envelope = "M.m"` ([versions on AWS](../deploy/aws/README.md#versions), [on containerd](../deploy/containerd/README.md#versions)).

### Event

An observation, such as a call's end, that the [driver](#driver) logs and passes to the [decision core](#decision-core).

### Final call

The one [call](#call) that every [workflow](#workflow) declares. It receives the agents' [outputs](#output) once their work ends, and its [body](#body) returns the run's [result](#result) ([the final call](workflows.md#the-final-call)). **Not** judge, or final target for its target.

### Gateway

The part of the [driver](#driver) that holds its end of each [sandbox](#sandbox)'s [sessions](#session).

### Grant

A role's permission to call a [job function](#job-function), save or lock its [output](#output), or use a [session](#session)'s lease functions, such as `<name>.open`.

### Hard end

The latest time any sandbox of a [run](#run) may exist, counted from its start. The core abandons the run then ([sandbox lifetimes](providers.md#how-long-a-sandbox-can-last)).

### Harness

An [agent](#agent)'s program and supporting files, such as Codex.

### Holder

The [agent](#agent) or [target](#target) call entitled to a [lease](#lease).

### Host

The side of a [session](#session) outside the sandbox, where the [driver](#driver) runs. In the [containerd deployment](../deploy/containerd/README.md), also the computer that runs the controller's container.

### Image

A packaged OCI container filesystem built from a [recipe](#recipe) by BuildKit.

### Instance

In EC2, a virtual machine. In a [workflow](#workflow), a role's [sandbox](#sandbox).

### IR

The intermediate representation of a [workflow](#workflow): the JSON that evaluating a [task](#task) produces.

### Job

One [job function](#job-function) call or the [final call](#final-call), whose files a [record](#record) keeps in `jobs/<n>/`. On a [controller](#controller), a whole run in its own systemd unit.

### Job function

A [grant](#grant) that runs a [body](#body) on its [target](#target) and returns a job number at once. It accepts one call at a time.

### Launcher

The `./pumpkin` script at a [task repository](#task-repository)'s root. It downloads and verifies the release that `.pumpkinversion` pins, then runs it ([installing](running.md#installing)).

### Lease

A fresh [runner](#runner) sandbox lent to an agent or target's call.

### Lost

Said of a [run](#run) whose [driver](#driver) ended before writing its [outcome](#outcome). A [reap](#reap) records it as failed.

### Machine

A computer that runs `pumpkin`: the operator's own, or a [controller](#controller). **Not** host, which has [its own meanings](#host).

### `main`

The [container](#container) of each [sandbox](#sandbox) that runs its [role](#role)'s [image](#image).

### Maintainer

A person who can merge PRs into Pumpkin's `main` branch. Maintainers review PRs and make releases.

### Meeting

How a [container](#container) sets up its [session](#session) with the [gateway](#gateway).

### Member

A person allowed to send runs to a [controller](#controller) through a listed SSH key.

### Model provider

The company, such as OpenAI, that answers [model requests](#model-request) sent with its key. **Not** provider alone, which is a sandbox's.

### Model request

A request from a [sandbox](#sandbox) to an AI model. The [model route](#model-route) decides whether to forward it to an [upstream](#upstream).

### Model route

A [role](#role)'s list of the model APIs its code may use, each with the models it allows and any [budget](#budget). Also **route**.

### Op

A request, such as a [call](#call), that code in a [sandbox](#sandbox) makes with the `sandboxctl` command. The [decision core](#decision-core) answers each. **Not** operation.

### Operator

Whoever runs `pumpkin` on a [machine](#machine). **Not** user, a role's numeric Unix user.

### Outcome

The account of how a [run](#run) ended, in `outcome.json`. For a finished run it includes each agent's [output](#output) and the [verdict](#verdict).

### Output

The last [payload](#payload) an [agent](#agent) saved through an [output grant](workflows.md#agent-output). The [final call](#final-call) receives it once work ends.

### Payload

The bytes a caller sends with a [job function](#job-function) call or saves as its [output](#output). A [body](#body) receives them as a `Payload`.

### Placing

Choosing for each [role](#role) the [provider](#provider) and the smallest [class](#class) that fits its needs ([placing a run](providers.md#placing-a-run)).

### Provider

Pumpkin's interface to a platform that creates, lists, and deletes [sandboxes](#sandbox). The providers are containerd, EC2, and Modal ([providers](providers.md)).

### Prune

A [controller](#controller)'s removal of old [records](#record), installs, job files, and [images](#image).

### Reap

Cleaning up an ended [run](#run)'s [provider](#provider) resources using its [record](#record) and tag ([stopping runs](running.md#stopping-runs-and-cleaning-up)).

### Record

The [run](#run)'s directory, holding its log, outputs, and [outcome](#outcome). The [driver](#driver) writes it outside all sandboxes ([records](record.md)).

### Recipe

A Dockerfile for an [image](#image). `pumpkin check` refuses one that makes BuildKit fetch anything not pinned by digest, checksum, or commit, but cannot see what a `RUN` command downloads ([roles](workflows.md#roles)).

### Relay

The part of [`main`](#main)'s `sandboxd` that forwards a connection to a [companion](#companion).

### Result

The named values the [final call](#final-call)'s [body](#body) returns, in the order it returns them.

### Role

A template for [sandboxes](#sandbox): an [image](#image), a Unix user, and what each sandbox needs. Its `runtime` key gives its kind: [agent](#agent), [target](#target), or [runner](#runner).

### Run

One execution of a [workflow](#workflow) by `pumpkin run`, with its own [record](#record) and [outcome](#outcome).

### Runner

A [role](#role) that provides a fresh sandbox for each [lease](#lease).

### Runtime

A [role](#role)'s `runtime` key, which gives its kind and settings. Also the `runtime` crate, which implements the [driver](#driver).

### Sandbox

The isolated environment a [provider](#provider) creates for one instance of a [role](#role): its [`main`](#main) [container](#container) and any [companions](#companion).

### `sandboxd`

The program in each [container](#container) that holds its [session](#session) with the [gateway](#gateway), runs the commands it is sent, and carries `sandboxctl`'s [ops](#op) and the requests to `MODEL_URL`. It runs as its container's user.

### Session

In a workflow, a [grant](#grant) that lets its holder open [leases](#lease) and use their [runners](#runner). In the [gateway](#gateway), the connection to one [container](#container)'s `sandboxd`, so a sandbox has one session per container.

### Sweep

The [provider](#provider) interface a [reap](#reap) uses to list and delete sandboxes by [run](#run) tag.

### Target

A [role](#role) whose sandbox runs commands from a [call](#call)'s [body](#body), outside the calling agent's reach ([roles](workflows.md#roles)).

### Task

A piece of work for agents, written in Starlark. Its [entry file](#entry-file) evaluates to a [workflow](#workflow) and its images.

### Task repository

A Git repository that holds [tasks](#task) and pins one Pumpkin release with its [launcher](#launcher) and `.pumpkinversion`.

### Team

The [members](#member) who share a [controller](#controller).

### Upstream

A [model provider](#model-provider)'s endpoint, which a [machine](#machine) configures in `[upstreams.<name>]` ([upstreams](models.md#upstreams-and-prices)).

### Verdict

The part of an [outcome](#outcome) that records the [final call](#final-call): the [result](#result) it returned, or why it returned none.

### Work

The first of a run's two phases, in which [agents](#agent) run and may save their outputs, until each finishes or the [work deadline](#work-deadline) passes.

### Work deadline

How long [agents](#agent) may [work](#work), counted from their start: the workflow's `deadline_seconds`.

### Work target

A [target](#target) whose one [sandbox](#sandbox) serves successive [calls](#call) throughout [work](#work), keeping their files (`lifetime: work_phase`). **Not** shared target or work sandbox.

### Workflow

The data that sets out a [run](#run): its [roles](#role), [grants](#grant), [model routes](#model-route), [work deadline](#work-deadline), and [final call](#final-call) ([workflows](workflows.md)).
