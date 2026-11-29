# Models: routes, budgets, and prices

A workflow's model route specifies which APIs and models a role can use. The operator configures the upstream that serves each model, its prices, and its key.

![The harness sends a request to sandboxd. The driver checks the model and budget, records the exchange, and sends the request upstream with the upstream's key.](figures/model-route.svg)

## A route

List the route's entries under the role's `egress.model`. The [Codex harness](../library/harness/codex/codex.star) gives its agent access to the model selected by the workflow through the Responses API.

<!-- include: library/harness/codex/codex.star#model-route -->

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

Choose an `api` from the schema's [`Api` values](../crates/schema/src/ir.rs). Several entries may use the same API, but each model can appear only once per API. If a request names an unavailable model, the route lists the allowed models for that API.

The route refuses requests that use provider-side state, run provider-side tools, or ask the model provider to fetch external URLs. It forwards the request body it checked, using the upstream's name for the model.

Each API passes its own headers. Use `request_headers` to forward additional headers upstream and `response_headers` to pass others back to the code in the sandbox. These lists exclude headers that carry credentials, select accounts, or sign requests.

A library harness such as `@pumpkin//harness/codex/codex.star` supplies the image, runtime, and route, including the headers its agent's model calls need. Inside the sandbox, send requests to `MODEL_URL`, the endpoint served by `sandboxd`. The harness needs no key.

## A budget

Set `budget.microusd` in millionths of a US dollar. For example, `15 * USD` gives the role $15 to spend across all models in that entry. Omit `budget` to leave the entry unbounded.

Pumpkin charges the tokens each response reports at the prices in the machine's configuration, including usage received before a stream was cut short. A run needs prices for every token kind of every budgeted model. `pumpkin check` checks those prices too when it finds a configuration, at `--config` or `~/.config/pumpkin/pumpkin.toml`.

Once recorded spend reaches the budget, further requests through that entry receive HTTP 400 with the entry's model names, and other entries remain available. Spend can still pass the budget. Requests already in flight are answered. A response that reports no usage adds nothing, so a budget never caps an upstream that doesn't report usage.

In the `pumpkin wait` summary, each `budget <role> (<models>)` line compares spend with the entry's budget.

## Upstreams and prices

For each upstream, add an `[upstreams.<name>]` table to the machine's configuration. Give its base URL and the path to its key file. For each model, map the workflow's name to the upstream's name and set `usd_per_mtok`, its price in US dollars per million tokens of each kind. Run `pumpkin help config` for the keys and an example.

The driver reads the key and adds it to admitted requests. See the [record](record.md) for exchanges and the prices in effect at startup.
