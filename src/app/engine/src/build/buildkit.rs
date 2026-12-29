use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use process::{Bound, Environment, Run};
use recipe::Given;
use schema::ir::{Asset, Image, Sha256Digest, User};
use schema::sandbox::{RelativePath, SANDBOXD_PATH, pumpkin_dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stdx::{Context as _, WaitError};

use crate::build::{
    BUILD_TIME, Built, Recipe, RegistryTarget, RegistryTargets, Scratch, file_sha256, hex,
    set_build_time,
};
use crate::registry::{self, CredentialHelper, RegistryAddress, Tag};
use crate::{CALL_TIMEOUT, PUSH_TIMEOUT, Platform, Staging, fix_reported};

mod inflight;

pub use inflight::{PendingBuild, TryStarted};

const WHOLE_FORM: &str = "pumpkin-whole/1";

const CONTEXT_LOCAL: &str = "context";

// Use an explicit registry name so the exporter and the resolver agree on
// the image name even when the resolver normalizes unqualified references.
const LOCAL_REGISTRY: &str = "pumpkin.invalid";

// `buildctl` itself fetches the token that a pull of a public image needs, unless one of these
// leaves it to the daemon:
// https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/session/auth/authprovider/authprovider.go#L159-L203
// https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/session/auth/authprovider/authprovider.go#L322-L325
const BUILDCTL: Environment = Environment::Only(&[
    "BUILDKIT_NO_CLIENT_TOKEN",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "PATH",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "http_proxy",
    "https_proxy",
    "no_proxy",
]);

const WORKER_EXECUTOR_LABEL: &str = "org.mobyproject.buildkit.worker.executor";
const WORKER_CONTAINERD_NAMESPACE_LABEL: &str =
    "org.mobyproject.buildkit.worker.containerd.namespace";

pub fn local_image_name(repository: &str, digest: &Tag) -> String {
    format!("{LOCAL_REGISTRY}/{repository}:{digest}")
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum BuildKitHost {
    Unix(PathBuf),
    Tcp(RegistryAddress),
}

impl fmt::Display for BuildKitHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
            Self::Tcp(address) => write!(f, "tcp://{address}"),
        }
    }
}

impl From<BuildKitHost> for String {
    fn from(host: BuildKitHost) -> Self {
        host.to_string()
    }
}

impl TryFrom<String> for BuildKitHost {
    type Error = String;

    fn try_from(host: String) -> Result<Self, Self::Error> {
        let refused = |why: &str| {
            format!(
                "`{}` is not a BuildKit host ({why}): give `unix://<absolute-path>` such as \
                 `unix:///run/buildkit/buildkitd.sock` or `tcp://<host>:<port>`",
                host.escape_debug()
            )
        };
        if host.is_empty() || host.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(refused("must not be empty or contain whitespace"));
        }
        if let Some(path) = host.strip_prefix("unix://") {
            if !path.starts_with('/') || path.len() < 2 {
                return Err(refused("unix socket path must be absolute"));
            }
            if path.contains("//") || path.ends_with('/') {
                return Err(refused(
                    "unix socket path must not contain empty segments or end with `/`",
                ));
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if let Some(authority) = host.strip_prefix("tcp://") {
            return registry::tcp_address(authority)
                .map(Self::Tcp)
                .map_err(refused);
        }
        Err(refused("scheme must be `unix://` or `tcp://`"))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct BuildKitConfig {
    /// The daemon's address: `unix://<absolute-path>`, such as
    /// `unix:///run/buildkit/buildkitd.sock`, or `tcp://<host>:<port>`.
    pub host: BuildKitHost,
}

#[derive(Debug)]
pub struct BuildKit {
    host: BuildKitHost,
    platforms: Vec<Platform>,
    containerd_namespace: Option<String>,
    dir: PathBuf,
    staging: Staging,
}

struct LaunchSpec<'a> {
    recipe: &'a Recipe,
    given: &'a Given<&'a Built>,
    output_spec: &'a str,
    helpers: &'a BTreeMap<RegistryAddress, CredentialHelper>,
    prefer_local: bool,
    platform: &'a Platform,
}

impl BuildKit {
    pub fn connect(config: BuildKitConfig, dir: &Path) -> Result<Self, String> {
        let host = config.host;
        let host_uri = host.to_string();
        let mut command = process::command("buildctl", Environment::Only(&["PATH"]));
        command.args([
            "--addr",
            &host_uri,
            "debug",
            "workers",
            "--format",
            "{{json .}}",
        ]);
        let output = process::run(
            &mut command,
            Run::new(Bound::Within(CALL_TIMEOUT)).named("buildctl debug workers"),
        )
        .map_err(|error| {
            format!(
                "reaching BuildKit daemon at `{host}` failed: {}",
                fix_reported(&error)
            )
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let ParsedWorkers {
            platforms,
            containerd_namespace,
        } = parse_workers(&stdout, &host)?;
        Ok(Self {
            host,
            platforms,
            containerd_namespace,
            dir: dir.to_owned(),
            staging: Staging::InEngineDir,
        })
    }

    pub fn check_containerd_worker(&self, namespace: &str) -> Result<(), String> {
        let (builds_in, or) = match &self.containerd_namespace {
            Some(builds_in) if builds_in == namespace => return Ok(()),
            Some(builds_in) => (
                format!("containerd namespace `{builds_in}`"),
                "give the containerd provider that `namespace`, or ",
            ),
            None => ("a store of its own".to_owned(), ""),
        };
        Err(format!(
            "the BuildKit daemon at `{}` builds in {builds_in}, where containerd namespace \
             `{namespace}` finds no image: {or}put this in BuildKit's \
             `/etc/buildkit/buildkitd.toml`, and restart it\n\n\
             [worker.oci]\nenabled = false\n\n\
             [worker.containerd]\nenabled = true\nnamespace = \"{namespace}\"",
            self.host
        ))
    }

    #[must_use]
    pub fn with_staging_dir(mut self, dir: PathBuf) -> Self {
        self.staging = if dir == self.dir {
            Staging::InEngineDir
        } else {
            Staging::Separate(dir)
        };
        self
    }

    fn check_platform_supported(&self, platform: &Platform) -> Result<(), String> {
        if self.platforms.is_empty() || self.platforms.contains(platform) {
            return Ok(());
        }
        let supported = self
            .platforms
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "the BuildKit daemon at `{}` does not support `{platform}` (supported: {supported})",
            self.host,
        ))
    }

    fn build_command(&self, scratch: &Scratch, launch: &LaunchSpec<'_>) -> Result<Command, String> {
        let context = scratch.context();
        let stage = context.as_path();
        let (dockerfile_dir, filename) = match launch.recipe {
            Recipe::File(path) => (stage, path.as_str()),
            Recipe::Text(_) => (scratch.build_dir(), "Dockerfile"),
        };
        let docker_cfg = scratch.build_dir().join("docker");
        write_docker_config(&docker_cfg, launch.helpers)?;

        let mut opts = buildctl_opts_for_given(launch.given);
        if launch.prefer_local {
            opts.extend(["--opt".to_owned(), "image-resolve-mode=local".to_owned()]);
        }
        opts.extend([
            "--opt".to_owned(),
            format!("filename={filename}"),
            "--opt".to_owned(),
            format!("platform={}", launch.platform),
            "--opt".to_owned(),
            format!("build-arg:SOURCE_DATE_EPOCH={}", BUILD_TIME.as_secs()),
        ]);
        // BuildKit keys its copy of a local by the local's name, a hint and the client's shared
        // key. The Dockerfile frontend gives the name as the hint, and `buildctl` gives no shared
        // key, so a build reuses the copy that any earlier build on the daemon left, whatever
        // directory either named. By default BuildKit then resends only the files whose metadata,
        // such as size and mtime, changed. Every staged file has the same mtime, so an edit that
        // keeps a file's size would build the old bytes. `local.differ=none` resends every file.
        // Layer caching still compares content.
        // https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/source/local/source.go#L209-L224
        // https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/frontend/dockerui/config.go#L470-L477
        // https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/cmd/buildctl/build.go#L255-L268
        // https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/vendor/github.com/tonistiigi/fsutil/diff_containerd.go#L186-L206
        let policy = scratch.build_dir().join("source-policy.json");
        let rules = serde_json::json!({"rules": [{
            "action": "CONVERT",
            "selector": {"identifier": format!("local://{CONTEXT_LOCAL}")},
            "updates": {"attrs": {"local.differ": "none"}},
        }]});
        fs::write(&policy, rules.to_string()).context(policy.display())?;

        let environment = if launch.helpers.is_empty() {
            BUILDCTL
        } else {
            registry::HELPER_ENVIRONMENT
        };
        let mut command = process::command("buildctl", environment);
        #[expect(
            clippy::disallowed_methods,
            reason = "`buildctl` has no flag for Docker's configuration"
        )]
        command.env("DOCKER_CONFIG", docker_cfg);
        command
            .env_remove("DOCKER_AUTH_CONFIG")
            .arg("--addr")
            .arg(self.host.to_string())
            .args(["build", "--progress=plain", "--frontend=dockerfile.v0"])
            .arg("--source-policy-file")
            .arg(policy)
            .arg("--local")
            .arg(local_mount(CONTEXT_LOCAL, stage))
            .arg("--local")
            .arg(local_mount("dockerfile", dockerfile_dir))
            .arg("--output")
            .arg(launch.output_spec)
            .arg("--metadata-file")
            .arg(scratch.build_dir().join("metadata.json"))
            .args(opts);
        Ok(command)
    }

    fn launch_staged(
        &self,
        scratch: &Scratch,
        launch: &LaunchSpec<'_>,
    ) -> Result<std::process::Child, String> {
        let mut command = self.build_command(scratch, launch)?;
        let output = scratch.build_dir().join("output");
        let file = File::create(&output).context(output.display())?;
        let errors = file.try_clone().context(output.display())?;
        process::spawn_group(&mut command, Stdio::null(), file.into(), errors.into())
    }

    pub fn publish_whole(
        &self,
        image: &Image,
        user: User,
        (binaries, assets): (&[(&str, &Path)], &[Asset]),
        target: &RegistryTarget,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<String, WaitError> {
        let whole = Whole {
            base: target.registry.reference(&target.repository, image),
            user,
            binaries,
            assets,
        };
        if interrupted() {
            return Err(WaitError::Interrupted);
        }
        let platform = Platform::sandboxd();
        self.check_platform_supported(&platform)
            .map_err(WaitError::Failed)?;
        let tag = whole.tag().map_err(WaitError::Failed)?;
        if let Some(found) = registry::tag_digest(&target.registry, &target.repository, &tag)
            .map_err(WaitError::Failed)?
        {
            return Ok(target.registry.reference(&target.repository, &found));
        }
        if interrupted() {
            return Err(WaitError::Interrupted);
        }
        let scratch = Scratch::make(&self.dir, &Staging::InEngineDir).map_err(WaitError::Failed)?;
        let built = (whole.stage(&scratch.context()))
            .and_then(|()| self.build_whole_in(&scratch, target, &tag));
        scratch.remove(built).map_err(|error| {
            if interrupted() {
                WaitError::Interrupted
            } else {
                WaitError::Failed(error)
            }
        })
    }

    fn build_whole_in(
        &self,
        scratch: &Scratch,
        target: &RegistryTarget,
        tag: &Tag,
    ) -> Result<String, String> {
        let targets = RegistryTargets::single(target.clone());
        let metadata = scratch.build_dir().join("metadata.json");
        let target_ref = format!("{}/{}:{tag}", target.registry.address(), target.repository);
        let launch = LaunchSpec {
            recipe: &Recipe::File(RelativePath::from_static("Dockerfile")),
            given: &Given::default(),
            output_spec: &registry_output_spec(&targets, tag),
            helpers: &collect_target_helpers(&targets),
            prefer_local: false,
            platform: &Platform::sandboxd(),
        };
        let mut command = self.build_command(scratch, &launch)?;
        match process::run(
            &mut command,
            Run::new(Bound::Within(PUSH_TIMEOUT))
                .named("buildctl build")
                .interruptible(),
        ) {
            Ok(_) => {
                let bytes = fs::read(&metadata).context(metadata.display())?;
                let image = parse_metadata_digest(&bytes, &metadata)?;
                Ok(target.registry.reference(&target.repository, &image))
            }
            Err(error) => {
                if let Ok(Some(found)) =
                    registry::tag_digest(&target.registry, &target.repository, tag)
                {
                    return Ok(target.registry.reference(&target.repository, &found));
                }
                Err(format!(
                    "building and pushing image `{target_ref}` failed: {}",
                    fix_reported(&error)
                ))
            }
        }
    }
}

#[derive(Deserialize)]
struct WorkerInfo {
    #[serde(default)]
    platforms: Option<Vec<WorkerPlatform>>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct WorkerPlatform {
    #[serde(default)]
    os: String,
    #[serde(default)]
    architecture: String,
}

struct ParsedWorkers {
    platforms: Vec<Platform>,
    containerd_namespace: Option<String>,
}

fn parse_workers(stdout: &str, host: &BuildKitHost) -> Result<ParsedWorkers, String> {
    let workers: Option<Vec<WorkerInfo>> = serde_json::from_str(stdout).map_err(|error| {
        format!(
            "`buildctl debug workers --format '{{{{json .}}}}'` for `{host}` printed invalid \
             JSON: {error}"
        )
    })?;
    let workers = workers.unwrap_or_default();
    if workers.is_empty() {
        return Err(format!(
            "the BuildKit daemon at `{host}` reports no workers: check `buildkitd` configuration"
        ));
    }
    // Builds go to the first, the default:
    // https://github.com/moby/buildkit/blob/1d510a3097d9fbd85a42d162d42c3a79eda1f795/worker/workercontroller.go#L29-L51
    let default = (workers.first().and_then(|worker| worker.labels.as_ref())).filter(|labels| {
        labels
            .get(WORKER_EXECUTOR_LABEL)
            .is_some_and(|of| of == "containerd")
    });
    let containerd_namespace =
        default.and_then(|labels| labels.get(WORKER_CONTAINERD_NAMESPACE_LABEL).cloned());
    let mut platforms = Vec::new();
    for worker in workers {
        for platform in worker.platforms.unwrap_or_default() {
            if platform.os.is_empty() || platform.architecture.is_empty() {
                continue;
            }
            let parsed = Platform::new(platform.os, platform.architecture);
            if !platforms.contains(&parsed) {
                platforms.push(parsed);
            }
        }
    }
    Ok(ParsedWorkers {
        platforms,
        containerd_namespace,
    })
}

pub fn lookup_registry_targets(
    targets: &RegistryTargets,
    tag: &Tag,
) -> Result<Option<Image>, String> {
    let mut present: Vec<(&RegistryTarget, Image)> = Vec::new();
    let mut missing: Vec<&RegistryTarget> = Vec::new();
    for target in targets.iter() {
        let Some(digest) = registry::tag_digest(&target.registry, &target.repository, tag)? else {
            missing.push(target);
            continue;
        };
        if let Some((first_target, first_digest)) = present.first()
            && *first_digest != digest
        {
            return Err(format!(
                "targets `{}/{}:{tag}` ({first_digest}) and `{}/{}:{tag}` ({digest}) hold \
                 different manifests for the same build inputs: re-tag or remove one so both \
                 repositories agree",
                first_target.registry.address(),
                first_target.repository,
                target.registry.address(),
                target.repository,
            ));
        }
        present.push((target, digest));
    }
    if present.is_empty() {
        return Ok(None);
    }
    if !missing.is_empty() {
        let held = present
            .iter()
            .map(|(target, digest)| {
                format!(
                    "`{}/{}:{tag}` ({digest})",
                    target.registry.address(),
                    target.repository,
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let absent = missing
            .iter()
            .map(|target| {
                format!(
                    "`{}/{}:{tag}`",
                    target.registry.address(),
                    target.repository
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "tag `{tag}` is already present in {held} but missing from {absent}: copy that \
             manifest to each missing repository or remove the existing tag before rebuilding"
        ));
    }
    Ok(present.into_iter().next().map(|(_, digest)| digest))
}

#[derive(Deserialize)]
struct MetadataFile {
    #[serde(rename = "containerimage.digest")]
    digest: Option<String>,
}

pub fn parse_metadata_digest(bytes: &[u8], path: &Path) -> Result<Image, String> {
    let parsed: MetadataFile = serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "the metadata `buildctl build` wrote to {} isn't valid JSON: {error}",
            path.display()
        )
    })?;
    let Some(digest) = parsed.digest else {
        return Err(format!(
            "the metadata `buildctl build` wrote to {} has no `containerimage.digest`",
            path.display()
        ));
    };
    Image::try_from(digest.trim().to_owned())
}

fn local_mount(name: &str, dir: &Path) -> OsString {
    let mut arg = OsString::from(name);
    arg.push("=");
    arg.push(dir);
    arg
}

fn buildctl_opts_for_given(given: &Given<&Built>) -> Vec<String> {
    let Given {
        target,
        args,
        contexts,
    } = given;
    let mut opts: Vec<String> = Vec::new();
    if let Some(target) = target {
        opts.extend(["--opt".to_owned(), format!("target={target}")]);
    }
    for (name, value) in args {
        opts.extend(["--opt".to_owned(), format!("build-arg:{name}={value}")]);
    }
    for (name, built) in contexts {
        opts.extend([
            "--opt".to_owned(),
            format!("context:{name}=docker-image://{}", built.context_ref()),
        ]);
    }
    opts
}

fn local_output_spec(name: &str) -> String {
    format!(
        "type=image,name={name},unpack=true,compression=zstd,oci-mediatypes=true,\
         force-compression=true"
    )
}

fn registry_output_spec(targets: &RegistryTargets, tag: &Tag) -> String {
    let names = targets
        .iter()
        .map(|target| format!("{}/{}:{tag}", target.registry.address(), target.repository))
        .collect::<Vec<_>>()
        .join(",");
    let name_field = if targets.len() > 1 {
        format!("\"name={names}\"")
    } else {
        format!("name={names}")
    };
    let insecure = if targets.is_plain_http() {
        ",registry.insecure=true"
    } else {
        ""
    };
    format!(
        "type=image,{name_field},push=true,compression=zstd,oci-mediatypes=true,\
         force-compression=true{insecure}"
    )
}

fn collect_target_helpers(
    targets: &RegistryTargets,
) -> BTreeMap<RegistryAddress, CredentialHelper> {
    let mut helpers = BTreeMap::new();
    for target in targets.iter() {
        if let Some(helper) = target.registry.credential_helper() {
            helpers.insert(target.registry.address().clone(), helper.clone());
        }
    }
    helpers
}

fn collect_helpers(
    targets: &RegistryTargets,
    given: &Given<&Built>,
) -> BTreeMap<RegistryAddress, CredentialHelper> {
    let mut helpers = collect_target_helpers(targets);
    for built in given.contexts.values() {
        if let Some((address, helper)) = built.registry_auth() {
            helpers.insert(address.clone(), helper.clone());
        }
    }
    helpers
}

fn write_docker_config(
    dir: &Path,
    helpers: &BTreeMap<RegistryAddress, CredentialHelper>,
) -> Result<(), String> {
    fs::create_dir_all(dir).context(dir.display())?;
    fs::set_permissions(dir, Permissions::from_mode(0o700)).context(dir.display())?;
    let helpers: BTreeMap<&str, &str> = helpers
        .iter()
        .map(|(addr, helper)| (registry::docker_credential_key(addr), helper.as_str()))
        .collect();
    // The empty login keeps `buildctl` from the person's own store, which it asks if this names none:
    // https://github.com/moby/buildkit/blob/412cc86ad3c4252b82e929f9b1b1ad167376ded8/vendor/github.com/docker/cli/cli/config/config.go#L173-L175
    let json = serde_json::json!({ "auths": { LOCAL_REGISTRY: {} }, "credHelpers": helpers });
    let path = dir.join("config.json");
    fs::write(&path, format!("{json}\n")).context(path.display())?;
    Ok(())
}

struct Whole<'a> {
    base: String,
    user: User,
    binaries: &'a [(&'a str, &'a Path)],
    assets: &'a [Asset],
}

// A layer for each file would soon be more than an image may have, or than a build can mount.
const FILES_IN_LAYER: usize = 100;

impl Whole<'_> {
    fn tag(&self) -> Result<Tag, String> {
        let Self {
            base,
            user,
            binaries,
            assets,
        } = self;
        let mut hasher = Sha256::new();
        let User { uid, gid } = user;
        hasher.update(format!("{WHOLE_FORM}\n{base} {uid}:{gid}\n").as_bytes());
        for &(in_image, path) in *binaries {
            if in_image.is_empty()
                || !in_image.starts_with('/')
                || in_image.contains(|c: char| c.is_whitespace() || c.is_control())
            {
                return Err(format!(
                    "`{}` is not a valid absolute image path for sandboxd",
                    in_image.escape_debug()
                ));
            }
            let sha = file_sha256(path).context(path.display())?;
            hasher.update(in_image.as_bytes());
            hasher.update(b" ");
            hasher.update(hex(sha).as_bytes());
            hasher.update(b"\n");
        }
        for Asset { path: at, files } in *assets {
            for file in files.as_slice() {
                hasher.update(format!("{at}\n{}  {}\n", file.sha256.hex(), file.path).as_bytes());
            }
        }
        let digest = Sha256Digest::from(<[u8; 32]>::from(hasher.finalize()));
        Ok(Tag::from(&digest))
    }

    fn stage(&self, stage: &Path) -> Result<(), String> {
        let Self {
            base,
            user,
            binaries,
            assets,
        } = self;
        fs::create_dir(stage).context(stage.display())?;
        fs::set_permissions(stage, Permissions::from_mode(0o755)).context(stage.display())?;
        let mut recipe = String::new();
        let mut held = String::new();
        let layers = assets.iter().flat_map(|asset| {
            let layers = asset.files.as_slice().chunks(FILES_IN_LAYER);
            layers.map(|files| (&asset.path, files))
        });
        for (index, (at, files)) in layers.enumerate() {
            let _ = writeln!(recipe, "FROM scratch AS assets{index}");
            for file in files {
                let from = literal(file.url.as_str());
                let from_to = serde_json::json!([from, literal(&format!("/held/{}", file.path))]);
                // BuildKit gives the directories in the file's path this mode too.
                let _ = writeln!(
                    recipe,
                    "ADD --checksum={} --chmod=0555 {from_to}",
                    file.sha256
                );
            }
            let to = serde_json::json!(["/held", literal(at.as_str())]);
            // Linked, its layer is the same whatever is below it, so that another image or `sandboxd`
            // doesn't push and pull it again.
            let _ = writeln!(held, "COPY --link --from=assets{index} {to}");
        }
        let _ = writeln!(recipe, "FROM {base}");
        for (index, &(in_image, path)) in binaries.iter().enumerate() {
            let name = format!("bin{index}");
            let dst = stage.join(&name);
            fs::copy(path, &dst).context(format!("{} to {}", path.display(), dst.display()))?;
            fs::set_permissions(&dst, Permissions::from_mode(0o755)).context(dst.display())?;
            set_build_time(&dst)?;
            let _ = writeln!(recipe, "COPY {name} {in_image}");
        }
        let User { uid, gid } = user;
        let pumpkin = pumpkin_dir();
        let mut clear = vec![SANDBOXD_PATH.to_owned(), "clear".to_owned()];
        clear.extend([format!("{uid}:{gid}"), pumpkin.to_string()]);
        clear.extend(assets.iter().map(|asset| asset.path.to_string()));
        let clear = serde_json::json!(clear);
        let _ = writeln!(recipe, "USER 0:0\nRUN --network=none {clear}\n{held}");
        let empty = stage.join("empty");
        fs::create_dir(&empty).context(empty.display())?;
        set_build_time(&empty)?;
        let _ = writeln!(recipe, "COPY --chown={uid}:{gid} empty {pumpkin}");
        // Or a platform would make the image's own again, which may be below an asset's path.
        let _ = writeln!(recipe, "WORKDIR /");
        // An image's own check would run beside the role's commands.
        let _ = writeln!(recipe, "USER {uid}:{gid}\nENTRYPOINT []\nHEALTHCHECK NONE");
        let dockerfile = stage.join("Dockerfile");
        fs::write(&dockerfile, &recipe).context(dockerfile.display())?;
        set_build_time(&dockerfile)?;
        set_build_time(stage)?;
        Ok(())
    }
}

/// BuildKit reads variables and quotes in a path or an address even where JSON gives it.
fn literal(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests;
