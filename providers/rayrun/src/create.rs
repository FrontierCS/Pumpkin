//! Creating a rayrun sandbox for a role, and the stream its session runs over.

use std::collections::BTreeSet;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, io, thread};

use provider::{AttachDial, Attached, Create, Created, SandboxId};
use schema::ir::Sha256Digest;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use stdx::Deadline;

use crate::{RUN_LABEL, Rayrun, attach};

/// The label that names the role a sandbox runs.
const ROLE_LABEL: &str = "pumpkin.role";

/// The label that names the sandbox within its run.
const SANDBOX_LABEL: &str = "pumpkin.sandbox";

/// How long the bridge first waits before it looks for the sandbox's `sandboxd` again, and the
/// longest it waits between two looks.
const ATTACH_FIRST: Duration = Duration::from_secs(1);
const ATTACH_MOST: Duration = Duration::from_secs(15);

/// Creates the sandbox that `create` describes, starts its `sandboxd`, and opens the stream that
/// the gateway speaks its session over. A sandbox made before a failure is deleted.
#[expect(
    clippy::needless_pass_by_value,
    reason = "`Creator::create` gives the grant by value"
)]
pub(super) fn create(
    provider: &Rayrun<'_>,
    create: &Create,
    dial: AttachDial,
) -> Result<Attached, String> {
    let Some(class) = provider.settings.classes.get(&create.class) else {
        return Err(format!(
            "class `{}` is none of the rayrun provider's: expected one it declared",
            create.class
        ));
    };
    let name = name(create);
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(name.as_bytes())));
    let idempotency = format!("pumpkin-{}", digest.hex());
    let labels = labels(create);
    let body = json!({
        "name": name,
        "labels": labels,
        "agent": create.image.as_str(),
        "cpu_cores": class.cpu_cores.get(),
        "memory_mb": class.memory_mb.get(),
        "workspace_mb": provider.settings.workspace_mb.get(),
        "max_lifetime_seconds": lifetime(create)?,
        "max_lifetime_action": "destroy",
        "idle_timeout_seconds": 0,
        "egress": { "allow": [], "allow_all": false },
    });
    let by = Deadline::at_unix(create.by.since_epoch());
    let sandbox = provider.client.create(&body, &idempotency, by).map_err(|error| {
        format!(
            "{error}: if rayrun made the sandbox before failing, the run's list finds it, as it \
             carries the run's label"
        )
    })?;
    let id = SandboxId::from(sandbox.id);
    if sandbox.status != "Running" {
        return Err(cleanup(
            provider,
            &id,
            format!(
                "rayrun made sandbox `{}` in state `{}`: expected it Running",
                id.as_str(),
                sandbox.status
            ),
        ));
    }
    let made = setup(provider, create, by, &dial, &id);
    made.map_err(|why| cleanup(provider, &id, why))
}

/// The steps after the sandbox exists, each of which a failure deletes it for.
fn setup(
    provider: &Rayrun<'_>,
    create: &Create,
    by: Deadline,
    dial: &AttachDial,
    id: &SandboxId,
) -> Result<Attached, String> {
    upload_assets(provider, create, by, id)?;
    upload_sandboxd(provider, create, by, id)?;
    start_sandboxd(provider, create, by, dial, id)?;
    let (gateway, bridge) = pair().map_err(|error| {
        format!(
            "the stream to sandbox `{}` can't be made: {error}",
            id.as_str()
        )
    })?;
    let settings = provider.settings.clone();
    let port = provider.settings.attach_port.get();
    let id_for_thread = id.clone();
    thread::Builder::new()
        .name("rayrun-attach".to_owned())
        .spawn(move || bridge_stream(settings, id_for_thread, port, by, bridge))
        .map_err(|error| {
            format!(
                "the stream to sandbox `{}` can't be bridged: {error}",
                id.as_str()
            )
        })?;
    Ok(Attached {
        created: Created {
            id: id.clone(),
            phases: Vec::new(),
        },
        stream: gateway,
    })
}

/// The name of the sandbox that `create` describes: a hash of its run, name, and instance, so
/// that no two sandboxes of a run collide, nor a retry make another.
fn name(create: &Create) -> String {
    let source = format!(
        "{}\0{}\0{}",
        create.run.as_str(),
        create.name.as_str(),
        create.instance
    );
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(source.as_bytes())));
    format!("pumpkin-{}", &digest.hex()[..32])
}

fn labels(create: &Create) -> Value {
    let mut labels = Map::new();
    labels.insert(RUN_LABEL.to_owned(), json!(create.run.as_str()));
    labels.insert(ROLE_LABEL.to_owned(), json!(create.role.name.as_str()));
    labels.insert(SANDBOX_LABEL.to_owned(), json!(create.name.as_str()));
    Value::Object(labels)
}

/// How many seconds the sandbox may exist, from now until its run's hard end.
fn lifetime(create: &Create) -> Result<u64, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "the clock reads before 1970-01-01: set the system clock".to_owned())?
        .as_secs();
    let hard_end = create.hard_end.since_epoch().as_secs();
    Ok(hard_end.saturating_sub(now).max(1))
}

/// Uploads each of the role's assets, and copies it to its path, read-only, before `sandboxd`
/// starts. The files travel through the workdir, which the files API may write; the copy is made
/// by root, so the role's user can't change the asset.
fn upload_assets(
    provider: &Rayrun<'_>,
    create: &Create,
    by: Deadline,
    id: &SandboxId,
) -> Result<(), String> {
    if create.assets.is_empty() {
        return Ok(());
    }
    let staging = format!("bin/rayrun-assets/{}", create.name.as_str());
    for asset in &create.assets {
        let root = Path::new(asset.reference.as_str());
        let mut files = Vec::new();
        files_under(root, root, &mut files)?;
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let target_root = asset.path.as_str();
        let mut dirs = BTreeSet::from([target_root.to_owned()]);
        provider.client.exec_argv(
            id,
            &["mkdir".to_owned(), "-p".to_owned(), target_root.to_owned()],
            by,
        )?;
        for (relative, source) in &files {
            let from = format!("{staging}/{relative}");
            let file = fs::File::open(source).map_err(|error| {
                format!("the asset file {} can't be read: {error}", source.display())
            })?;
            provider.client.put_file_path(id, &from, file, by)?;
            let target = Path::new(target_root).join(relative);
            let Some(target) = target.to_str() else {
                return Err(format!(
                    "the asset path {} isn't UTF-8: give one that is",
                    target.display()
                ));
            };
            let target = target.to_owned();
            let parent = Path::new(&target).parent().map(Path::to_path_buf);
            if let Some(parent) = parent {
                let parent = parent.to_string_lossy().into_owned();
                if dirs.insert(parent.clone()) {
                    provider.client.exec_argv(
                        id,
                        &["mkdir".to_owned(), "-p".to_owned(), parent],
                        by,
                    )?;
                }
            }
            provider
                .client
                .exec_argv(id, &["cp".to_owned(), from, target.clone()], by)?;
            provider
                .client
                .exec_argv(id, &["chmod".to_owned(), "0444".to_owned(), target], by)?;
        }
        for dir in dirs {
            provider
                .client
                .exec_argv(id, &["chmod".to_owned(), "0555".to_owned(), dir], by)?;
        }
    }
    Ok(())
}

fn files_under(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|error| {
        format!(
            "the asset directory {} can't be read: {error}",
            dir.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if kind.is_dir() {
            files_under(root, &path, files)?;
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let Some(relative) = relative.to_str() else {
                return Err(format!(
                    "the asset file {} isn't at a path of UTF-8: give one",
                    path.display()
                ));
            };
            files.push((relative.to_owned(), path));
        } else {
            return Err(format!(
                "the asset file {} is neither a regular file nor a directory: give regular files",
                path.display()
            ));
        }
    }
    Ok(())
}

fn upload_sandboxd(
    provider: &Rayrun<'_>,
    create: &Create,
    by: Deadline,
    id: &SandboxId,
) -> Result<(), String> {
    let Some((path, expected)) = create.sandboxd.as_str().rsplit_once("@sha256:") else {
        return Err(
            "the published sandboxd is not a path and digest: publish one first".to_owned(),
        );
    };
    let bytes =
        fs::read(path).map_err(|error| format!("the sandboxd {path} can't be read: {error}"))?;
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(&bytes)));
    if digest.hex() != expected {
        return Err(format!(
            "the sandboxd {path} changed since it was published: publish it again"
        ));
    }
    provider
        .client
        .put_file(id, "bin/pumpkin-sandboxd", bytes, by)
        .map_err(|error| format!("the sandboxd can't be uploaded: {error}"))?;
    let user = create.role.user;
    let mut command = format!(
        "mkdir -p /.pumpkin/bin /pumpkin && chown {uid}:{gid} /workspace && chmod 0755 \
         /workspace && install -m 0755 bin/pumpkin-sandboxd /.pumpkin/sandboxd",
        uid = user.uid,
        gid = user.gid
    );
    if create.ops {
        command.push_str(" && install -m 0755 bin/pumpkin-sandboxd /.pumpkin/bin/sandboxctl");
    }
    provider
        .client
        .exec(id, &command, by)
        .map_err(|error| format!("the sandboxd can't be installed: {error}"))
}

fn start_sandboxd(
    provider: &Rayrun<'_>,
    create: &Create,
    by: Deadline,
    dial: &AttachDial,
    id: &SandboxId,
) -> Result<(), String> {
    let port = provider.settings.attach_port.get();
    let user = create.role.user;
    let mut args = vec![
        "/.pumpkin/sandboxd".to_owned(),
        "--listen".to_owned(),
        format!("0.0.0.0:{port}"),
        "--by".to_owned(),
        create.by.since_epoch().as_secs().to_string(),
        "--user".to_owned(),
        format!("{}:{}", user.uid, user.gid),
    ];
    if create.ops {
        args.push("--ops".to_owned());
    }
    if create.model {
        args.push("--model".to_owned());
    }
    // The shell puts `sandboxd`'s output on the serial console, where the run's console reads it
    // if it fails to meet the gateway. The arguments hold no whitespace or shell syntax.
    let mut command = format!("exec {}", args.join(" "));
    command.push_str(" >/dev/console 2>&1");
    let spec = json!({
        "argv": ["/bin/sh", "-c", command],
        "env": { "SANDBOXD_GRANT": dial.grant.digits() },
        "restart": "no",
        "autostart": true,
        "keep_alive": true,
    });
    provider
        .client
        .put_runtime(id, "sandboxd", &spec, by)
        .map_err(|error| format!("the sandboxd's runtime can't be started: {error}"))
}

fn pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    let gateway = TcpStream::connect(address)?;
    let (bridge, _) = listener.accept()?;
    Ok((gateway, bridge))
}

/// Opens the attach stream, retrying until it is there or `deadline` passes, and then carries
/// bytes both ways between it and the gateway's end.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the thread owns the settings and the sandbox's id"
)]
fn bridge_stream(
    settings: crate::Settings,
    id: SandboxId,
    port: u16,
    deadline: Deadline,
    local: TcpStream,
) {
    let mut wait = ATTACH_FIRST;
    let mut last: Option<String> = None;
    let remote = loop {
        if deadline.remaining().is_none() {
            if let Some(error) = last.as_deref() {
                report_attach_error(error, &id);
            }
            let _ = local.shutdown(Shutdown::Both);
            return;
        }
        match attach::open(&settings, &id, port, deadline) {
            Ok(remote) => break remote,
            Err(error) => last = Some(error),
        }
        // An attempt may have used the time that was left, so the sleep takes what remains now.
        let Some(left) = deadline.remaining() else {
            if let Some(error) = last.as_deref() {
                report_attach_error(error, &id);
            }
            let _ = local.shutdown(Shutdown::Both);
            return;
        };
        thread::sleep(wait.min(left));
        wait = (wait * 2).min(ATTACH_MOST);
    };
    let Ok(remote_read) = remote.try_clone() else {
        let _ = local.shutdown(Shutdown::Both);
        return;
    };
    let Ok(local_read) = local.try_clone() else {
        let _ = remote.shutdown();
        return;
    };
    let up = thread::spawn(move || {
        let mut remote = remote;
        let mut local_read = local_read;
        let _ = io::copy(&mut local_read, &mut remote);
        let _ = remote.shutdown();
    });
    let down = thread::spawn(move || {
        let mut local = local;
        let mut remote_read = remote_read;
        let _ = io::copy(&mut remote_read, &mut local);
        let _ = local.shutdown(Shutdown::Both);
    });
    let _ = up.join();
    let _ = down.join();
}

/// Tells the driver's operator why the attach never opened, before the gateway reports only that
/// the sandbox sent no hello.
#[expect(
    clippy::print_stderr,
    reason = "the operator needs rayrun's refusal, which the gateway's session error doesn't hold"
)]
fn report_attach_error(error: &str, id: &SandboxId) {
    eprintln!(
        "rayrun: attaching to sandbox `{}` failed: {error}",
        id.as_str()
    );
}

fn cleanup(provider: &Rayrun<'_>, id: &SandboxId, why: String) -> String {
    match provider.client.delete_sandbox(id) {
        Ok(()) => why,
        Err(error) => format!("{why}; sandbox `{}` can't be deleted: {error}", id.as_str()),
    }
}
