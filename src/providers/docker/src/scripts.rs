//! What the program has a shell run with `docker`.

use std::fmt::Write as _;

use provider_calls::{Container, Create, Session};

pub const SANDBOX: &str = "pumpkin.sandbox";

// Not the role's user, whose commands could kill the session.
const NOBODY: &str = "65534:65534";

const PROCESSES: u32 = 4096;

// `docker run` sets these in every container by a person's `config.json`, and a proxy's address may
// hold a login:
// https://github.com/docker/cli/blob/360952c8d3f77a717af8aebba62b2dea81c7c259/cli/config/configfile/file.go#L214-L249
const PROXIES: [&str; 5] = [
    "ALL_PROXY",
    "FTP_PROXY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
];

fn container(id: &str, name: &str) -> String {
    format!("{id}.{name}")
}

pub fn create<S>(create: &Create<S>) -> String {
    let id = &create.id;
    let label = format!("--label={SANDBOX}={id}");
    let mut script = String::new();
    let mut docker = |words: &str| {
        let _ = writeln!(script, "docker {words} > /dev/null");
    };
    let alone = create.containers.len() == 1;
    if !alone {
        // So that the machine has no address there, nor one by IPv6, which a daemon may give each
        // network by default.
        docker(&quoted(&[
            "network",
            "create",
            "--internal",
            "--opt=com.docker.network.bridge.inhibit_ipv4=true",
            "--ipv6=false",
            &label,
            id,
        ]));
    }
    let proxies = PROXIES.map(|name| [name.to_owned(), name.to_lowercase()]);
    // `docker` leaves out one without a value, unless its own environment has it: then it's empty.
    let no_proxies = proxies.as_flattened().iter();
    let no_proxies = no_proxies.map(|name| format!("--env={name}${{{name}+=}}"));
    let no_proxies = no_proxies.collect::<Vec<_>>().join(" ");
    let millis = create.cpu_millis;
    let cpus = format!("--cpus={}.{:03}", millis / 1000, millis % 1000);
    let memory = format!("--memory={}", create.memory_bytes);
    let no_swap = format!("--memory-swap={}", create.memory_bytes);
    let processes = format!("--pids-limit={PROCESSES}");
    for Container {
        name,
        image,
        command,
        ..
    } in &create.containers
    {
        let named = format!("--name={}", container(id, name));
        // A daemon may be set to put a process of its own first in each container.
        let mut run = vec!["run", "--detach", "--init=false", &named, &label];
        run.extend([&*cpus, &memory, &no_swap, &processes]);
        let network = format!("--network={id}");
        let alias = format!("--network-alias={name}");
        if alone {
            run.push("--network=none");
        } else {
            run.extend([&*network, &alias]);
        }
        let image = quoted(&[image]);
        docker(&[&*quoted(&run), &no_proxies, &image, &quoted(command)].join(" "));
    }
    script
}

pub fn session<S>(session: &Session<S>) -> String {
    let name = &session.container;
    let container = container(&session.id, name);
    let user = format!("--user={NOBODY}");
    let mut exec = vec!["exec", "--interactive", &user, &container];
    exec.extend(session.command.iter().map(String::as_str));
    let exec = quoted(&exec);
    // Docker takes a moment to notice that a container has ended.
    format!(
        "docker {exec} && exit
sleep 0.5
{{
    docker ps --all --filter='name=^{container}$' --format='{name} {{{{.Status}}}}'
    docker logs --tail=5 '{container}'
}} >&2
exit 1
"
    )
}

fn quoted(words: &[impl AsRef<str>]) -> String {
    let quoted = words.iter().map(|word| {
        let word = word.as_ref().replace('\'', r"'\''");
        format!("'{word}'")
    });
    quoted.collect::<Vec<_>>().join(" ")
}
