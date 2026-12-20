"""Qwen Code writes a greeting with the model named by `--arg model=<name>`. The final call counts
the submitted bytes."""

load("//harness/qwen_code/qwen_code.star", "qwen_code")
load("//qwen_code/final.star", "final_call")

MODEL = arg("model", str)

IMAGE = image("Dockerfile")

agent = qwen_code(
    IMAGE,
    model = MODEL,
    effort = "low",
    workspace = "/workspace",
    prompt = "Write a greeting to the file `greeting`, then run `sandboxctl call final greeting --arg finalize=true`.\n",
    finalize_grace_seconds = 60,
    max_output_tokens = 8192,
    context_tokens = 131072,
    extra_body = {},
)

workflow(
    deadline_seconds = 600,
    name = "examples/qwen_code",
    roles = [
        {
            "name": "agent",
            "image": agent["image"],
            "user": {"uid": 1000, "gid": 1000},
            "needs": {"cpu_millis": 1000, "memory_bytes": 1 * GiB},
            "runtime": {"agent": agent["runtime"]["agent"] | {"grants": [{"name": "final", "output": "submit"}]}},
        },
        {
            "name": "counter",
            "image": IMAGE,
            "user": {"uid": 65532, "gid": 65532},
            "needs": {"cpu_millis": 500, "memory_bytes": 256 * MiB},
            "runtime": {"target": {"cwd": "/pumpkin/home"}},
        },
    ],
    final = {"target": "counter", "body": final_call, "payload_max_bytes": 1 * KiB, "timeout_seconds": 60},
)
