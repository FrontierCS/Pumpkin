use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::Duration;
use std::{io, str};

use stdx::Context as _;
use stdx::terminal::Relay;
use tempfile::TempDir;

use super::buildkit::{lookup_registry_targets, parse_metadata_digest};
use super::{Built, RegistryTargets};
use crate::registry::{CredentialHelper, RegistryAddress, Tag};

const CANCEL_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Scratch {
    Shared(TempDir),
    Split { build: TempDir, stage: TempDir },
}

impl Scratch {
    pub fn make(build_dir: &Path, staging: &crate::Staging) -> Result<Self, String> {
        let build = make_scratch(build_dir, "build")?;
        match staging {
            crate::Staging::InEngineDir => Ok(Self::Shared(build)),
            crate::Staging::Separate(stage_dir) => match make_scratch(stage_dir, "stage") {
                Ok(stage) => Ok(Self::Split { build, stage }),
                Err(error) => removed(build, "build", Err(error)),
            },
        }
    }

    pub fn build_dir(&self) -> &Path {
        match self {
            Self::Shared(build) | Self::Split { build, .. } => build.path(),
        }
    }

    pub fn context(&self) -> PathBuf {
        match self {
            Self::Shared(dir) | Self::Split { stage: dir, .. } => dir.path().join("context"),
        }
    }

    pub fn remove<T>(self, done: Result<T, String>) -> Result<T, String> {
        match self {
            Self::Shared(build) => removed(build, "build", done),
            Self::Split { build, stage } => {
                let done = removed(stage, "stage", done);
                removed(build, "build", done)
            }
        }
    }
}

#[derive(Debug)]
pub enum BuildOutput {
    Containerd {
        name: String,
        logical_tag: String,
    },
    Registry {
        targets: Box<RegistryTargets>,
        tag: Tag,
        logical_tag: String,
    },
}

#[derive(Debug)]
struct ChildGroup {
    child: Child,
    reaped: bool,
}

impl ChildGroup {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    fn mark_reaped(&mut self) {
        self.reaped = true;
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if !self.reaped {
            process::terminate_groups(&mut [&mut self.child], CANCEL_GRACE);
        }
    }
}

/// Dropping a build terminates its process group.
#[derive(Debug)]
pub struct Building {
    // Fields drop in order. The child must stop using scratch before removal,
    // and a competing build must wait until cleanup finishes.
    child: ChildGroup,
    scratch: Scratch,
    recipe: String,
    output: BuildOutput,
    helpers: BTreeMap<RegistryAddress, CredentialHelper>,
    _inflight_lock: File,
}

/// Cancels every build in `building` under one grace period and returns their keys in order.
pub fn cancel_all<K>(building: &mut Vec<(K, Building)>) -> Vec<K> {
    let mut drained = std::mem::take(building);
    let mut children: Vec<&mut Child> = drained
        .iter_mut()
        .map(|(_, b)| b.child.child_mut())
        .collect();
    process::terminate_groups(&mut children, CANCEL_GRACE);
    for (_, b) in &mut drained {
        b.child.mark_reaped();
    }
    drained.into_iter().map(|(key, _)| key).collect()
}

/// One build in `building` that has finished, if any, flushing failed output to stderr.
pub fn try_finish<K>(building: &mut Vec<(K, Building)>) -> Option<(K, Result<Built, String>)> {
    let mut children: Vec<&mut Child> = building
        .iter_mut()
        .map(|(_, b)| b.child.child_mut())
        .collect();
    let (index, status) = process::try_wait_any(&mut children)?;
    let (key, ended) = building.remove(index);
    Some((key, finish_ended(ended, status)))
}

fn finish_ended(mut ended: Building, status: io::Result<ExitStatus>) -> Result<Built, String> {
    const PROGRAM: &str = "buildctl build";
    let built = match status {
        Ok(status) => {
            ended.child.mark_reaped();
            if status.success() {
                ended.built()
            } else {
                match ended.recover_immutable() {
                    Some(built) => Ok(built),
                    None => ended.shown().and_then(|output| {
                        let advice = match output {
                            FailureOutput::NoSpace => {
                                "the build ran out of disk space: move large weights or datasets \
                                 into Pumpkin assets, or free space on the engine's disk"
                                    .to_owned()
                            }
                            FailureOutput::Refused { image } => ended.refusal(&image),
                            FailureOutput::Other => format!("fix what {PROGRAM} reports"),
                        };
                        Err(format!(
                            "`{PROGRAM}` of {} failed with {status}: its output above says why: \
                             {advice}",
                            ended.recipe
                        ))
                    }),
                }
            }
        }
        Err(error) => {
            process::terminate_groups(&mut [ended.child.child_mut()], CANCEL_GRACE);
            ended.child.mark_reaped();
            Err(format!(
                "`{PROGRAM}` of {} can't be waited for, so it is killed: {error}",
                ended.recipe
            ))
        }
    };
    let Building {
        child,
        scratch,
        _inflight_lock: lock,
        ..
    } = ended;
    drop(child);
    let result = scratch.remove(built);
    drop(lock);
    result
}

pub fn building(
    child: Child,
    scratch: Scratch,
    recipe: String,
    output: BuildOutput,
    helpers: BTreeMap<RegistryAddress, CredentialHelper>,
    inflight_lock: File,
) -> Building {
    Building {
        child: ChildGroup::new(child),
        scratch,
        recipe,
        output,
        helpers,
        _inflight_lock: inflight_lock,
    }
}

impl Building {
    fn shown(&self) -> Result<FailureOutput, String> {
        let path = self.scratch.build_dir().join("output");
        let mut output = File::open(&path).context(path.display())?;
        let mut relay = Relay::new(io::stderr().lock());
        let mut scanner = FailureScan::default();
        let mut buf = [0_u8; 8192];
        loop {
            match io::Read::read(&mut output, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    scanner.push(&buf[..n]);
                    // Showing the output is best effort: the build's outcome stands either way.
                    let _ = relay.write_all(&buf[..n]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = relay.end_line();
        Ok(scanner.outcome())
    }

    /// Asks the registry's helper again, as BuildKit says little of one that gives no login.
    fn refusal(&self, image: &str) -> String {
        let registry = image.split('/').next().unwrap_or_default();
        let address = RegistryAddress::try_from(registry.to_owned());
        let named = address
            .ok()
            .and_then(|address| self.helpers.get_key_value(&address));
        let Some((address, helper)) = named else {
            return format!(
                "registry `{registry}` refused to give `{image}`: check that name, and if it needs \
                 a login, name a `credential_helper` whose login may pull it, in a \
                 `[registries.<name>]` with `address = \"{registry}\"`"
            );
        };
        match helper.check(address) {
            Ok(()) => format!(
                "registry `{registry}` refused to give `{image}`: check that name, and that the \
                 login that `{}` gives for `{registry}` may pull it",
                helper.program()
            ),
            Err(error) => format!("`{image}` needs a login: {error}"),
        }
    }

    fn recover_immutable(&self) -> Option<Built> {
        let BuildOutput::Registry {
            targets,
            tag,
            logical_tag,
        } = &self.output
        else {
            return None;
        };
        let found = lookup_registry_targets(targets, tag).ok().flatten()?;
        Some(Built::in_registry(
            found,
            logical_tag.clone(),
            &targets.primary,
        ))
    }

    fn built(&self) -> Result<Built, String> {
        let metadata = self.scratch.build_dir().join("metadata.json");
        let bytes = fs::read(&metadata).map_err(|error| {
            format!(
                "the metadata `buildctl build` wrote can't be read from {}: {error}: the build \
                 should have written it there",
                metadata.display()
            )
        })?;
        let image = parse_metadata_digest(&bytes, &metadata)?;
        match &self.output {
            BuildOutput::Containerd { name, logical_tag } => {
                Ok(Built::local(image, logical_tag.clone(), name.clone()))
            }
            BuildOutput::Registry {
                targets,
                tag: _,
                logical_tag,
            } => Ok(Built::in_registry(
                image,
                logical_tag.clone(),
                &targets.primary,
            )),
        }
    }
}

fn make_scratch(dir: &Path, task: &str) -> Result<TempDir, String> {
    fs::create_dir_all(dir).context(dir.display())?;
    sweep_dir(dir);
    tempfile::Builder::new()
        .prefix(&format!("pumpkin-{task}-{}-", std::process::id()))
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(dir)
        .map_err(|error| {
            format!(
                "a directory for the {task} can't be made in {}: {error}: let this user make one \
                 there",
                dir.display()
            )
        })
}

/// Removes scratch directories in `dir` left behind by ended processes of this user.
pub fn sweep_dir(dir: &Path) {
    let Ok(self_meta) = fs::metadata("/proc/self") else {
        return;
    };
    let uid = self_meta.uid();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(scratch_pid) else {
            continue;
        };
        let ended = !Path::new("/proc").join(pid.to_string()).exists();
        let path = entry.path();
        let theirs =
            fs::symlink_metadata(&path).is_ok_and(|found| found.is_dir() && found.uid() == uid);
        if ended && theirs {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn scratch_pid(name: &str) -> Option<u32> {
    let mut words = name.rsplitn(3, '-');
    let (word, pid, task) = (words.next()?, words.next()?, words.next()?);
    let task = task.strip_prefix("pumpkin-")?;
    let named = !task.is_empty() && task.bytes().all(|b| b.is_ascii_lowercase());
    let digits = !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit());
    (named && digits && !word.is_empty()).then(|| pid.parse().ok())?
}

fn removed<T>(scratch: TempDir, task: &str, done: Result<T, String>) -> Result<T, String> {
    let path = scratch.path().to_owned();
    let left = |removing: io::Error| {
        format!(
            "{} can't be removed after the {task}: {removing}: remove it",
            path.display()
        )
    };
    match (done, scratch.close()) {
        (done, Ok(())) => done,
        (Ok(_), Err(removing)) => Err(left(removing)),
        (Err(error), Err(removing)) => Err(format!("{error}; and {}", left(removing))),
    }
}

const NO_SPACE: &[u8] = b"no space left on device";

// Has room for what BuildKit ends a failed build with: the step, the recipe's lines, and the error.
const TAIL_BYTES: usize = 16 * 1024;

enum FailureOutput {
    NoSpace,
    Refused { image: String },
    Other,
}

#[derive(Default)]
struct FailureScan {
    no_space: bool,
    tail: Vec<u8>,
}

impl FailureScan {
    fn push(&mut self, bytes: &[u8]) {
        self.tail.extend_from_slice(bytes);
        let mut windows = self.tail.windows(NO_SPACE.len());
        self.no_space |= windows.any(|window| window.eq_ignore_ascii_case(NO_SPACE));
        let surplus = self.tail.len().saturating_sub(TAIL_BYTES);
        self.tail.drain(..surplus);
    }

    fn outcome(&self) -> FailureOutput {
        if self.no_space {
            return FailureOutput::NoSpace;
        }
        match refused_image(&String::from_utf8_lossy(&self.tail)) {
            Some(image) => FailureOutput::Refused {
                image: image.to_owned(),
            },
            None => FailureOutput::Other,
        }
    }
}

fn refused_image(output: &str) -> Option<&str> {
    let (_, failed) = output.rsplit_once("\n > [internal] load metadata for ")?;
    let (image, rest) = failed.split_once(":\n")?;
    let (_, error) = rest.rsplit_once("\nerror: failed to solve: ")?;
    let error = error.to_ascii_lowercase();
    let refused = [
        "error getting credentials",
        "unauthorized",
        "forbidden",
        "denied",
    ];
    (refused.iter().any(|word| error.contains(word))).then_some(image)
}
