# Sandboxes on Kubernetes

For whoever runs Pumpkin's drivers and wants the sandboxes in a Kubernetes cluster. `pumpkin-kubernetes` is a [provider's program](../../provider-programs.md) in one file. Copy it and change it.

It needs no more than `python3` 3.9 or newer, and `kubectl`. On the driver's machine, a sandbox takes a second of CPU, 45 MB while it starts and 15 MB while it runs.

The cluster needs Kubernetes 1.30 or newer, nodes of Linux on x86-64, and for companions, pods with IPv4 addresses and `nf_tables` in the nodes' kernel.

## Setting it up

1. Set the largest sandbox that a node has room for, at the end of [cluster.yaml](cluster.yaml). Then, as an administrator, run `kubectl apply --filename=cluster.yaml`. It makes the namespace `pumpkin`, and an account that may run sandboxes there.
2. If the registry needs a login, give the nodes one: a [pull secret](https://kubernetes.io/docs/tasks/configure-pod-container/configure-service-account/#add-imagepullsecrets-to-a-service-account) on the namespace's service account `default`.
3. As the administrator, write the driver's `kubeconfig`, and move it to the driver's machine:

```sh
(umask 077 && cat > pumpkin.kubeconfig) << END
apiVersion: v1
kind: Config
current-context: pumpkin
contexts: [{ name: pumpkin, context: { cluster: pumpkin, user: driver } }]
clusters:
  - name: pumpkin
    cluster:
      server: $(kubectl config view --minify --output='jsonpath={.clusters[0].cluster.server}')
      certificate-authority-data: $(kubectl --namespace=pumpkin get secret driver --output='jsonpath={.data.ca\.crt}')
users: [{ name: driver, user: { token: $(kubectl --namespace=pumpkin get secret driver --output='jsonpath={.data.token}' | base64 --decode) } }]
END
kubectl get namespace pumpkin --output='jsonpath={.metadata.uid}'
```

4. Write `pumpkin.toml`, with the UID that the last command printed:

```toml
[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.team]
address = "registry.example"
credential_helper = "example-login" # If it needs a login.

[providers.kube.program]
program = "/opt/pumpkin/pumpkin-kubernetes"
images = { registry = "team", repository = "pumpkin/roles" }
files = { kubeconfig = "/etc/pumpkin/pumpkin.kubeconfig" }

[providers.kube.program.settings]
namespace = "pumpkin"
namespace_uid = "75d35691-67f2-4e02-b2d2-f6886e69d629"

[providers.kube.program.classes.small]
cpu_millis = 2000
memory_bytes = 4294967296
startup_seconds = 300
```

A class may have `settings` too:

- `disk`: the most that a container may write, such as `"20Gi"`. Without it, that is 10 GiB.
- `pod`: more keys of the pods' [`spec`](https://kubernetes.io/docs/reference/kubernetes-api/workload-resources/pod-v1/#PodSpec), such as `{ nodeSelector = { pool = "sandboxes" } }`, if some nodes have that label.
- `annotations`: those of the pods, such as `{ "karpenter.sh/do-not-disrupt" = "true" }`.

The policy in `cluster.yaml` lists the keys and annotations that it lets through, and a refusal names the others.

## On EKS

[eks.yaml](eks.yaml) describes a cluster that runs this, for sandboxes of up to 7 CPUs and 28 GiB. Put your driver's address into it. Then make the cluster, which takes a quarter of an hour, and a repository:

```sh
eksctl create cluster --config-file=eks.yaml
aws ecr create-repository --repository-name=pumpkin/roles
```

Set it up as above. It needs no pull secret, as the nodes pull from ECR by their own role. The driver logs in with `credential_helper = "ecr-login"` in the registry's table.

To end it, run `eksctl delete cluster --config-file=eks.yaml --disable-nodegroup-eviction`, and delete the repository with its images.

## What keeps a sandbox in

Each container has a pod of its own, and no capability. Before it starts, an init container with `NET_ADMIN` turns the pod's network off. With companions, a filter in each pod leaves only the way to the sandbox's others. So it needs no network policy, and works beside any.

- **An escape** reaches the node. With Linux 6.3 and containerd 2.0 or newer, `pod = { hostUsers = false }` takes its rights there.
- **A companion that ends** leaves its address to the cluster's next pod, which the others reach until the delete. The policy in `cluster.yaml` prevents that where the cluster enforces policies.
- **Processes:** a pod can't limit them. Set `podPidsLimit` in the kubelet's configuration.
- **CPUs:** each sandbox sees all of its node's, and two that pin themselves to the first share it. With `cpuManagerPolicy: static` in the kubelet's configuration, a sandbox without companions that needs whole CPUs has them to itself, and sees no others. So a task must not name CPUs by number. Where two of a node's CPUs are one core, as on most, 4 CPUs are then 2 cores.

**Whoever has the driver's token,** which doesn't expire, can look into each sandbox, run commands there and end it. They can run any image, those of your registry too, in pods like a sandbox's, and as many as the nodes hold. They can keep the network of such a pod open, as `pumpkin-kubernetes` joins companions by a command in the container that closes it. So count the token as a way into the cluster's network, even beside a network policy, as `NET_ADMIN` lets a pod take another's address. Keep pods from the instance metadata of your cloud, as `disablePodIMDS` in `eks.yaml` does. Nor does the policy limit devices such as GPUs, the runtime class, or the nodes that a pod tolerates.

They can't read a secret, reach into another namespace by the API, or get a right on a node but by an escape. To revoke the token, run `kubectl --namespace=pumpkin delete serviceaccount driver`, which deletes the secret too. The secret alone wouldn't do, as the same account gets the same token again. For a new one, apply `cluster.yaml` and write the `kubeconfig` again.

## How a sandbox ends

- **Its session ends,** or its driver does: at once.
- **The driver's machine falls silent:** after more than five minutes, once the API server gives the connection up.
- **Its time is over:** at the [hard end](../../providers.md#how-long-a-sandbox-can-last), by the pods' own deadline.
- **The API server restarts.** That loses every sandbox, as its session goes through there.
- **Its node goes.** A drain, an autoscaler or a node group's update waits until the sandbox has ended, as the budget in `cluster.yaml` asks. What doesn't heed that, such as the end of a spot instance, loses it.
- **Its node falls silent.** The delete then fails after ten minutes, as nobody knows whether the sandbox still runs.
