//! The provider kinds and their settings, which `pumpkin help config` describes.

use super::{Part, Row};

pub(super) const PART: Part = Part {
    text: "[providers.<name>.<kind>] is a provider that the machine's runs may place roles \
           on. <name> names it, and <kind> is its kind. A leased runner has its class's startup \
           to be frozen and collected once its lease ends. The provider's table holds the \
           kind's settings:",
    rows: &[
        Row {
            literal: "docker",
            about: "Sandboxes on the engine of [docker]. This kind takes no settings. A \
                    docker provider must be the configuration's only provider: a machine \
                    runs its roles either on its own engine or on providers of kind ec2, \
                    modal, and rayrun. Its one class, `container`, offers the machine's \
                    online CPUs and its memory. It offers the CPU flags that /proc/cpuinfo \
                    lists for every CPU, no CPU model and no GPU.",
            keys: &[],
        },
        Row {
            literal: "ec2",
            about: "Sandboxes on EC2 instances of their own, in the envelope that its \
                    settings name. The instances pull their images from the envelope, which \
                    the engine of [docker] pushes them to. They dial the private address of \
                    [gateway]. The provider runs AWS CLI v2 as `aws` from PATH. It uses the \
                    credentials that `aws` finds, such as the instance's role. Its settings:",
            keys: &[
                (
                    "region",
                    "The envelope's AWS region, which every call names.",
                ),
                (
                    "classes",
                    "Sandbox classes, by name. `template` and `version` select the launch \
                     template and version used by the class's instances. `vcpus` and \
                     `memory_mib` give the instance's CPU count and memory in MiB. The class \
                     offers all its CPUs and reserves some memory for the instance. \
                     `cpu_features` are its CPU's flags, and `cpu_model` is its CPU's model, \
                     as /proc/cpuinfo names them. Without `cpu_features`, the class states no \
                     flag. Without `cpu_model`, it states no model. A class that states a \
                     model is offered only to roles that need it. `usd_per_hour` is what an \
                     instance costs an hour. With it, `ls` and a run's summary price the \
                     class's sandboxes. `startup_seconds` is the most seconds that an \
                     instance's start may take, its images' pulls included. Without it, the \
                     start may take 1740 seconds.",
                ),
                (
                    "repositories",
                    "The envelope's ECR repositories: `roles` holds the roles' images, and \
                     `sandboxd` the images that hold sandboxd.",
                ),
                (
                    "timer",
                    "The sandboxes' timer, which terminates each instance at its run's hard \
                     end. `group` is its EventBridge Scheduler schedule group. `role_arn` is \
                     the ARN of the role that its schedules terminate instances with.",
                ),
            ],
        },
        Row {
            literal: "modal",
            about: "Sandboxes in a Modal workspace. Modal imports their images from an ECR \
                    repository, which the engine of [docker] pushes them to. Each sandbox \
                    listens behind Modal's TLS tunnel, which the run dials. The provider runs \
                    Modal's helper, pumpkin-modal.py, beside `pumpkin`, with `uv` from PATH. \
                    It runs `aws`, AWS CLI v2, as ec2 does. Its settings:",
            keys: &[
                (
                    "profile",
                    "The profile of Modal's configuration whose token reaches the workspace.",
                ),
                (
                    "config",
                    "The absolute path of Modal's configuration file that holds the profile. \
                     Without it, the file is ~/.modal.toml.",
                ),
                (
                    "dials_from",
                    "This machine's public IPv4 address. The sandboxes' tunnels take \
                     connections from it alone.",
                ),
                (
                    "images",
                    "Where Modal imports images from. `region` is an AWS region, and \
                     `repository` an ECR repository there. `role_arn` is the ARN of the AWS \
                     role that Modal pulls with, which trusts Modal's identity.",
                ),
                (
                    "classes",
                    "Sandbox classes, by name. `cpu_millis` and `memory_bytes` are upper limits \
                     for each role. `startup_seconds` bounds sandbox startup time. A class \
                     with a GPU has `gpu`, as Modal names one, such as \"H100!\", or \
                     \"A100-80GB:2\" for two. It then has `gpu_model`, the model as nvidia-smi \
                     names it, such as \"NVIDIA H100 80GB HBM3\". A class with a GPU is \
                     offered only to roles that need its GPUs. A runner's CPU and memory \
                     limits determine how many companions it can have. With `usd_per_hour`, \
                     `ls` and the run summary show the cost of the class's sandboxes.",
                ),
            ],
        },
        Row {
            literal: "rayrun",
            about: "Sandboxes on rayrun, which the provider reaches at `url` with the API \
                    token in `token_file`. Each sandbox's image is a Docker archive that the \
                    engine of [docker] saves and rayrun imports. The sandbox's `sandboxd` \
                    listens on `attach_port`, and the provider opens rayrun's attach stream \
                    to it, which carries the gateway's session. Its settings:",
            keys: &[
                (
                    "url",
                    "The rayrun API's base URL, such as https://api.rayrunos.com/v1.",
                ),
                (
                    "token_file",
                    "The file that holds the API token. Write the token alone, readable by \
                     this user alone. A relative path is relative to this configuration \
                     file's directory; on a controller, name an absolute path, because a job \
                     writes its settings into a directory of its own.",
                ),
                (
                    "ca_file",
                    "The DER certificate that the provider trusts as the API's CA, for a \
                     rayrun deployment of its own. Without it, the provider trusts Web PKI's \
                     roots. A relative path is relative to this configuration file's \
                     directory; on a controller, name an absolute path.",
                ),
                (
                    "image_prefix",
                    "The prefix of the names under which rayrun holds the images that this \
                     provider imports. It keeps one image per image digest and attach port.",
                ),
                (
                    "workspace_mb",
                    "The size of each sandbox's workspace in MiB. Without it, 32768.",
                ),
                (
                    "attach_port",
                    "The port at which each sandbox's `sandboxd` listens, and which the \
                     image must declare. Without it, 7434.",
                ),
                (
                    "startup_seconds",
                    "The most seconds that a sandbox's start may take. Without it, 120. A \
                     class may name its own.",
                ),
                (
                    "classes",
                    "The classes of sandbox, by name. There is at least one. Each class has \
                     `cpu_cores`, whole cores from 1 to 32, and `memory_mb`, at least 512. A \
                     class may name its own `startup_seconds`. `usd_per_hour` is what a \
                     sandbox costs an hour. With it, `ls` and a run's summary price the \
                     class's sandboxes. Rayrun has no GPUs and no companions, and its \
                     sandboxes hold assets.",
                ),
            ],
        },
    ],
};
