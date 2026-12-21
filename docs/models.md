# Models: routes, budgets, and prices

Choose models, set budgets and configure upstreams and prices.

A workflow's model route says which APIs and models a role can use. The operator configures the upstream that serves each model, its prices, and its key.

![The harness sends a request to sandboxd. The driver checks the model and budget, records the exchange, and sends the request upstream with the upstream's key.](figures/model-route.svg)

## Harnesses

The task repository owns its harness adapters and version pins. Copy the adapters you use from `harness/` under the directory printed by `./pumpkin examples --path` into `harness/` beside your `PUMPKIN.star`, including each adapter's `layer/` directory, and `harness/node/` for an adapter that loads it. Loads and image contexts then start with `//harness/`.

## A route

List the route's entries under the role's `egress.model`. The [Codex harness](examples/harness/codex/codex.star) lets its agent use the model that the workflow selects, through the Responses API.

<!-- include: docs/examples/harness/codex/codex.star#model-route -->

<!-- prettier-ignore -->
```python
"egress": {"model": [{
    "api": "responses",
    "models": [model],
    "request_headers": _REQUEST_HEADERS,
    "response_headers": _RESPONSE_HEADERS,
}]},
```

<!-- endinclude -->

Choose an `api` from its [values](workflows.md#keys).

The route refuses requests that use provider-side state, run provider-side tools, or ask the model provider to fetch external URLs.

Each API passes its own headers, and `request_headers` and `response_headers` add others. `pumpkin check` refuses names that it knows carry a credential, select an account, or sign a request, such as `authorization`. It cannot know every such header, so keep any it misses off the lists.

Inside the sandbox, a harness sends requests to `MODEL_URL`, the endpoint that `sandboxd` serves. The route drops any key the harness sends, and the driver adds the upstream's.

## A budget

A route entry's [`budget`](workflows.md#keys) limits what a role spends across the entry's models, in millionths of a US dollar: `15 * USD` is $15. An entry with no `budget` is unbounded.

Pumpkin charges the tokens each response reports, including usage received before a stream was cut short, at the prices in the machine's configuration. `pumpkin check --config` finds a missing price or an unreadable key file before a run does.

Once recorded spend reaches the budget, the entry refuses later requests. Other entries remain available. Requests already in flight are still answered, so spend can pass the budget. A response that reports no usage adds nothing, so a budget never caps an upstream that doesn't report usage.

## Upstreams and prices

For each upstream, add an `[upstreams.<name>]` table to the machine's configuration, with the keys that [Configuration](configuration.md#keys) gives.

If a model goes quiet while producing a response, you can allow longer gaps with its upstream's `idle_read_timeout_seconds`. If the agent itself gives up sooner, increasing this setting won't extend the agent's wait.

The driver reads the key and adds it to admitted requests. See the [record](record.md) for exchanges and the prices in effect at startup.

`pumpkin run` reads each upstream's key file as it starts a run, and the run uses that key until it ends. A run on a controller gets the key that `pumpkin run` read on the member's machine. So a replaced key file affects only the runs started after it, and the old key can be revoked once the earlier runs have ended.
