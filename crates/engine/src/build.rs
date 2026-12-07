//! Building an image from its context and recipe, tagged by the digest of its inputs.
//!
//! A build that finds no image by its tag stages its own copy of the context and tags the image by
//! the SHA-256 of: `FORM` and `OPTIONS`; the recipe (`file` and its path or `text` and its
//! SHA-256); an optional `platform <os>/<architecture>`; each of what the build is [`Given`], a
//! named context by [`Built::tag`]; and each directory and regular file, root first as `./`, then
//! by path bytes (a directory without its `/`, so `bin/` precedes `bin-x`):
//!
//! ```text
//! pumpkin-build/4 <option>...
//! file <recipe>
//! platform <os>/<architecture>
//! target <stage>
//! arg <name> <sha256>
//! context <name> <tag>
//! ./ <mode>
//! <path>/ <mode>
//! <path> <mode> <sha256>
//! ```
//!
//! A mode is the staged bits ([`BuildContext`]) in four octal digits, and a SHA-256 is lowercase
//! hex. No name holds whitespace or a control character.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, UNIX_EPOCH};
use std::{fmt, io};

use recipe::Given;
use schema::ir::{Image, Sha256Digest};
use schema::sandbox::RelativePath;
use sha2::{Digest, Sha256};
use stdx::Context;
use stdx::terminal::Relay;
use tempfile::TempDir;

use crate::buildkit::{
    RegistryTarget, RegistryTargets, lookup_registry_targets, parse_metadata_digest,
};
use crate::registry::{CredentialHelper, RegistryAddress, Tag};
use crate::{ContextName, Engine, Platform, docker, docker_command, fix_reported, image_id};

// Git's two modes for a regular file, as a checkout under a 022 umask gives them, so that one
// commit has one tag whatever the umask of its checkout. The build reads the staged bits that the
// digest covers, so the tag still names what is built.
const DIR_MODE: u32 = 0o755;

const EXECUTABLE_MODE: u32 = 0o755;

const FILE_MODE: u32 = 0o644;

const OWNER_EXECUTE: u32 = 0o100;

// The time of every build, since the Unix epoch, 1980-01-01T00:00:00Z: when each file and
// directory of its stage was last modified, and, as `SOURCE_DATE_EPOCH`, when its image and each
// step its recipe adds to the image's history were created.
//
// One time for every build, so that a layer that holds only staged files and directories, as a
// `COPY` of them into `/` does, is the same bytes from any engine that compresses it alike, and
// after the build cache is lost, and so is an image whose every layer is: a registry, and a
// provider that imports images by their digests, then has it already. BuildKit gives the build's
// own time to what a `RUN` writes, and to each directory above what a copy copies, made or
// changed, such as a directory of the base it copies into, so such a layer differs still. Not the
// epoch itself: the ZIP format, which Python's wheels and Java's archives use, holds no time before
// 1980, and Python's `zipfile` refuses to write one, so a recipe that zips staged files would
// fail. The layers' own times are left as BuildKit gives them, not clamped to this one (its
// `rewrite-timestamp`): that would change what a `RUN` installs, such as a Python module whose
// compiled form records the module's time, so that it would be compiled again at each import. The
// days from 1970 to 1980, two of whose years are leap years.
pub(crate) const BUILD_TIME: Duration = Duration::from_hours(3_652 * 24);

// The name and number of the inputs' text's form, the first word of its first line. The number
// changes with what the text holds, how it is written, or how a build reads what it names, such as
// its stage's times, so that the texts of two forms never coincide, and no tag of one names an
// image of another. The lines of what a build is given share it with a build given nothing: each
// starts with a word, `target`, `arg` or `context`, where a text without them has `./ `, so no
// text with them is one without.
const FORM: &str = "pumpkin-build/4";

// The options every build gives `docker build`, beside those that name its recipe, its context
// and the file it writes the image's ID to: these, and `BUILD_TIME` as `SOURCE_DATE_EPOCH`
// ([`options`]). They are in the inputs' text, so that a change to them is a change of every tag,
// rather than one that a found image hides until a task's files change.
//
// A provenance attestation records each build's own ID and times, so a build with one would make
// an image of its own even from the cache. `--provenance` is Buildx's, from its version 0.10.
// Docker 23.0 ships Buildx 0.10.2 as a plugin, which `docker build` runs when it is installed;
// without it, `docker build` falls back to the classic builder, which has no such option. And a
// recipe that fetches a file pins it with `ADD --checksum`, as `recipe::check` requires, which
// BuildKit's Dockerfile frontend takes outside its labs channel only from BuildKit 0.12, which
// Docker 25.0 is the first to ship. So builds need Docker 25.0 or later with its Buildx plugin,
// which the engine's own floor, Docker 28.0, meets.
//
// The image's layers are zstd's, in an OCI manifest, which a zstd layer needs: BuildKit compresses
// with zstd faster than with gzip, its default, and engines unpack it faster too.
// `force-compression` gives the base's layers zstd too, so that every layer of an image unpacks as
// fast, wherever it runs: Modal imports such an image, and Docker pulls one from its 23.0, which a
// provider that pulls images onto a Docker of its own requires, as the EC2 provider's boot does.
// So a base's layers are not its registry's: the engine compresses them again, once per base
// until its build cache is pruned, and their digests follow the version of its zstd encoder. The
// image exporter, given no name, keeps the image in the engine untagged, as `docker build` does
// without `--output`.
const OPTIONS: [&str; 2] = [
    "--provenance=false",
    "--output=type=image,compression=zstd,oci-mediatypes=true,force-compression=true",
];

fn options() -> impl Iterator<Item = String> {
    let time = format!("--build-arg=SOURCE_DATE_EPOCH={}", BUILD_TIME.as_secs());
    (OPTIONS.into_iter().map(str::to_owned)).chain([time])
}

/// An image that [`Engine::build`] or [`crate::BuildKit::start_to_registry`] built or found, so
/// that a build may be [`Given`] it as a named context.
#[derive(Debug)]
pub struct Built {
    image: Image,
    tag: String,
    context_ref: String,
    registry_auth: Option<(RegistryAddress, CredentialHelper)>,
}

impl Built {
    pub(crate) fn local(image: Image, tag: String) -> Self {
        let context_ref = format!("{tag}@{}", image.as_str());
        Self {
            image,
            tag,
            context_ref,
            registry_auth: None,
        }
    }

    pub(crate) fn in_registry(image: Image, tag: String, target: &RegistryTarget) -> Self {
        let context_ref = target.registry.reference(&target.repository, &image);
        let registry_auth = target
            .registry
            .credential_helper()
            .cloned()
            .map(|helper| (target.registry.address().clone(), helper));
        Self {
            image,
            tag,
            context_ref,
            registry_auth,
        }
    }

    /// The image's ID, the digest of its manifest, by which a workflow names the image.
    pub fn image(&self) -> &Image {
        &self.image
    }

    /// The tag `build` found the image by or gave it, `<repository>:<hex>`, by which a build on it
    /// keys its inputs. Its digest names the build's inputs, not the image: a key that finds what
    /// they built before, as two builds of the same inputs may make different images.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub(crate) fn context_ref(&self) -> &str {
        &self.context_ref
    }

    pub(crate) fn registry_auth(&self) -> Option<(&RegistryAddress, &CredentialHelper)> {
        self.registry_auth.as_ref().map(|(a, h)| (a, h))
    }
}

impl AsRef<Image> for Built {
    fn as_ref(&self) -> &Image {
        &self.image
    }
}

/// A build's context, which [`Engine::build`] copies to a stage of the build's own if it finds no
/// image by its tag.
///
/// It holds what `dir` holds, or nothing without one, and each directory of `mounts` at its path,
/// which must name nothing that `dir` or an earlier mount holds, in a directory that one of them
/// holds. It holds only directories and regular files, named in UTF-8 without whitespace or a
/// control character. Its stage gives each directory mode 0755, and each file 0755 if its owner may
/// execute it, else 0644, and each of them one time, the build's, as the time it was last
/// modified.
#[derive(Debug, Default)]
pub struct BuildContext {
    pub dir: Option<PathBuf>,
    pub mounts: BTreeMap<RelativePath, PathBuf>,
}

/// The mount of `mounts`, a [`BuildContext`]'s, that holds what is at `path` in the context.
///
/// It is the deepest of the mounts whose paths `path` is below, given with the rest of `path`
/// below it; or `None` if there is none, as the context's own directory then holds it. This is how
/// [`Engine::build`] lays the context out: its own directory, each mount laid over it, and a mount
/// below another laid over what that one holds.
pub fn mounted<'m, 'p, D>(
    mounts: &'m BTreeMap<RelativePath, D>,
    path: &'p str,
) -> Option<(&'m D, &'p str)> {
    let below = mounts.iter().filter_map(|(at, dir)| {
        let within = path.strip_prefix(at.as_str())?.strip_prefix('/')?;
        Some((dir, within))
    });
    below.min_by_key(|(_, within)| within.len())
}

/// A build's recipe, a Dockerfile.
#[derive(Debug)]
pub enum Recipe {
    /// The regular file at this path in the context.
    File(RelativePath),
    /// This text, which the context needn't hold.
    Text(String),
}

/// What [`Engine::start`] asks of its caller to hold each image before looking it up, so that a
/// prune spares it once found or built.
pub trait Hold {
    /// Holds the image tagged `tag`, from now until the caller lets it go; an error fails the
    /// build.
    fn hold(&mut self, tag: &str) -> Result<(), String>;
}

impl Hold for () {
    fn hold(&mut self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

impl Engine {
    /// The image that `recipe` builds with `context`, given `given`, tagged `<repository>:<hex>`,
    /// as [`Engine::start`] starts its build, once that build has ended ([`finish`]).
    pub fn build(
        &self,
        context: &BuildContext,
        recipe: &Recipe,
        given: &Given<&Built>,
        repository: &str,
    ) -> Result<Built, String> {
        match self.start(context, recipe, given, repository, &mut ())? {
            Started::Found(built) => Ok(built),
            Started::Building(building) => finish(&mut Vec::from([((), building)])).1,
        }
    }

    /// Starts the build of the image that `recipe`, once [`recipe::check`] passes it, builds with
    /// `context` and `given`, tagged `<repository>:<hex>`, the digest of the build's inputs: once
    /// `hold` holds the tag, the engine's image under it, or a `docker build` of a stage of the
    /// context, to be tagged once it has ended ([`finish`]).
    ///
    /// Refuses a recipe that [`recipe::check`] refuses, a `context` that isn't as [`BuildContext`]
    /// says, and a [`Recipe::File`] that is no regular file of it; and fails if `hold` does.
    pub fn start(
        &self,
        context: &BuildContext,
        recipe: &Recipe,
        given: &Given<&Built>,
        repository: &str,
        hold: &mut dyn Hold,
    ) -> Result<Started, String> {
        // An image found by the tag was built from a stage whose inputs are those the context's own
        // files give now, so only a build needs a stage.
        let inputs = Inputs::checked(read_context(context)?, None, recipe, given, None)?;
        let tag = format!("{repository}:{}", inputs.tag());
        // Before the look, so that a prune that would remove what it finds spares it.
        hold.hold(&tag)?;
        if let Some(built) = self.tagged(&tag)? {
            return Ok(Started::Found(built));
        }
        let scratch = Scratch::make(&self.dir, &self.staging)?;
        match self.start_in(&scratch, inputs, recipe, given, repository) {
            Ok((child, recipe, tag)) => Ok(Started::Building(Building {
                child,
                scratch,
                recipe,
                output: BuildOutput::Local {
                    tag,
                    context: self.report.context.clone(),
                },
            })),
            Err(error) => scratch.remove(Err(error)),
        }
    }

    fn tagged(&self, tag: &str) -> Result<Option<Built>, String> {
        let found = image_id(&self.report.context, tag).map_err(|error| {
            let error = fix_reported(&error);
            format!("the image tagged `{tag}` can't be looked up: {error}")
        })?;
        let Some(id) = found else {
            return Ok(None);
        };
        let image = Image::try_from(id)?;
        Ok(Some(Built::local(image, tag.to_owned())))
    }

    fn start_in(
        &self,
        scratch: &Scratch,
        inputs: Inputs,
        recipe: &Recipe,
        given: &Given<&Built>,
        repository: &str,
    ) -> Result<(Child, String, String), String> {
        let (stage, file, shown, digest) = stage_inputs(scratch, inputs, recipe, given, None)?;
        let child = start_untagged(self, &stage, &file, given, scratch.build_dir())?;
        Ok((child, shown, format!("{repository}:{digest}")))
    }
}

pub(crate) fn stage_inputs(
    scratch: &Scratch,
    inputs: Inputs,
    recipe: &Recipe,
    given: &Given<&Built>,
    platform: Option<&Platform>,
) -> Result<(PathBuf, PathBuf, String, Tag), String> {
    let staging = scratch.stage_dir().join("context");
    // The stage is this build's alone, so the bytes the check reads there are those the digest
    // covers and the build reads, which may differ from those `inputs` read.
    let entries = inputs.stage(&staging)?;
    let staged = Inputs::checked(entries, Some(&staging), recipe, given, platform)?;
    let tag = staged.tag();
    // Named by its digest: Buildx keys what it sends of a build's directories, its context's
    // and its recipe's, by the name of the context's directory alone, and the machine, and
    // BuildKit skips each file it sent under that key before whose size, mode and time are as
    // they were. Every staged file has the same time, so no two stages of other files may share
    // that name, as `reproducible`, a test of a file changed to another of the same size,
    // checks.
    let stage = scratch.stage_dir().join(tag.as_str());
    fs::rename(&staging, &stage).context(format!(
        "{} to {}",
        staging.display(),
        stage.display()
    ))?;
    // Once renamed, which may change its time.
    set_build_time(&stage)?;
    let (file, shown) = match recipe {
        Recipe::File(path) => (stage.join(path.as_str()), format!("`{path}`")),
        Recipe::Text(text) => {
            let file = scratch.build_dir().join("Dockerfile");
            fs::write(&file, text).context(file.display())?;
            (file, "its recipe's text".to_owned())
        }
    };
    Ok((stage, file, shown, tag))
}

/// What [`Engine::start`] or [`crate::BuildKit::start_to_registry`] gives: a found image or a
/// started build.
#[derive(Debug)]
pub enum Started {
    /// The image already present under the tag of the build's inputs.
    Found(Built),
    /// The started build (`docker build` or `buildctl build`), running.
    Building(Building),
}

#[derive(Debug)]
pub(crate) enum Scratch {
    Shared(TempDir),
    Split { build: TempDir, stage: TempDir },
}

impl Scratch {
    pub(crate) fn make(build_dir: &Path, staging: &crate::Staging) -> Result<Self, String> {
        let build = make_scratch(build_dir, "build")?;
        match staging {
            crate::Staging::InEngineDir => Ok(Self::Shared(build)),
            crate::Staging::Separate(stage_dir) => match make_scratch(stage_dir, "stage") {
                Ok(stage) => Ok(Self::Split { build, stage }),
                Err(error) => removed(build, "build", Err(error)),
            },
        }
    }

    pub(crate) fn build_dir(&self) -> &Path {
        match self {
            Self::Shared(build) | Self::Split { build, .. } => build.path(),
        }
    }

    pub(crate) fn stage_dir(&self) -> &Path {
        match self {
            Self::Shared(dir) | Self::Split { stage: dir, .. } => dir.path(),
        }
    }

    pub(crate) fn remove<T>(self, done: Result<T, String>) -> Result<T, String> {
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
pub(crate) enum BuildOutput {
    Local {
        tag: String,
        context: ContextName,
    },
    Registry {
        targets: Box<RegistryTargets>,
        tag: Tag,
        logical_tag: String,
    },
}

/// A build that [`Engine::start`] or [`crate::BuildKit::start_to_registry`] has started, and
/// [`finish`] waits for.
#[derive(Debug)]
pub struct Building {
    pub(crate) child: Child,
    pub(crate) scratch: Scratch,
    pub(crate) recipe: String,
    pub(crate) output: BuildOutput,
}

/// Waits until one of `building` has ended, takes it out, and gives its key with its image.
///
/// A failed build has all it wrote put on standard error at once, as `make --output-sync` does.
///
/// # Panics
///
/// If `building` is empty, as none of it would ever end.
pub fn finish<K>(building: &mut Vec<(K, Building)>) -> (K, Result<Built, String>) {
    let mut children: Vec<&mut Child> = (building.iter_mut()).map(|(_, b)| &mut b.child).collect();
    let (index, status) = stdx::process::wait_any(&mut children);
    let (key, mut ended) = building.remove(index);
    let program = match ended.output {
        BuildOutput::Local { .. } => "docker build",
        BuildOutput::Registry { .. } => "buildctl build",
    };
    let built = match status {
        // A build that succeeds says nothing that its image doesn't: only a failure's output tells
        // the operator something to act on.
        Ok(status) if status.success() => ended.built(),
        Ok(status) => match ended.recover_immutable() {
            Some(built) => Ok(built),
            None => ended.shown().and_then(|output| {
                let advice = match output {
                    FailureOutput::NoSpace => {
                        "the build ran out of disk space: move large weights or datasets into \
                         Pumpkin assets, or free space on the engine's disk"
                            .to_owned()
                    }
                    FailureOutput::Other => format!("fix what {program} reports"),
                };
                Err(format!(
                    "`{program}` of {} failed with {status}: its output above says why: {advice}",
                    ended.recipe
                ))
            }),
        },
        Err(error) => {
            // Killed, and reaped, so that it stops using its directory before it is removed.
            let _ = ended.child.kill().and_then(|()| ended.child.wait());
            Err(format!(
                "`{program}` of {} can't be waited for, so it is killed: {error}",
                ended.recipe
            ))
        }
    };
    (key, ended.scratch.remove(built))
}

impl Building {
    fn shown(&self) -> Result<FailureOutput, String> {
        let path = self.scratch.build_dir().join("output");
        let mut output = File::open(&path).context(path.display())?;
        let mut relay = Relay::new(io::stderr().lock());
        let mut scanner = EnospcScan::new();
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
            targets.primary(),
        ))
    }

    fn built(&self) -> Result<Built, String> {
        match &self.output {
            BuildOutput::Local { tag, context } => {
                let id_file = self.scratch.build_dir().join("id");
                let id = fs::read_to_string(&id_file).map_err(|error| {
                    format!(
                        "the ID of the image `docker build` built can't be read from {}: {error}: \
                         the build should have written it there",
                        id_file.display()
                    )
                })?;
                // In the containerd image store, which `Engine::connect` requires, the ID of an
                // image built for the engine's platform alone, with no attestation (`OPTIONS`), is
                // its manifest's digest.
                let image = Image::try_from(id.trim().to_owned())?;
                // The tag moves only if an image of the same inputs has it: one that another build
                // tagged since the lookup, or one of what the context's files changed to since
                // they were read. And it is `docker tag`'s, not the build's: in the containerd
                // image store, a tag that a build moves to its image drops the image the tag
                // named, which a run may still be using, whereas one that `docker tag` moves
                // leaves that image, untagged.
                let tagged = docker(context, ["tag", "--", image.as_str(), tag]);
                tagged.map_err(|error| {
                    format!("{image} can't be tagged `{tag}`: {}", fix_reported(&error))
                })?;
                Ok(Built::local(image, tag.clone()))
            }
            BuildOutput::Registry {
                targets,
                logical_tag,
                ..
            } => {
                let metadata = self.scratch.build_dir().join("metadata.json");
                let bytes = fs::read(&metadata).map_err(|error| {
                    format!(
                        "the metadata `buildctl build` wrote can't be read from {}: {error}: \
                         the build should have written it there",
                        metadata.display()
                    )
                })?;
                let image = parse_metadata_digest(&bytes, &metadata)?;
                Ok(Built::in_registry(
                    image,
                    logical_tag.clone(),
                    targets.primary(),
                ))
            }
        }
    }
}

pub(crate) fn in_scratch<T>(
    dir: &Path,
    task: &str,
    run: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let scratch = make_scratch(dir, task)?;
    let done = run(scratch.path());
    removed(scratch, task, done)
}

// A process killed during its task leaves this directory, with what the task put there, such as a
// build's stage, a copy of the whole context, behind, until another process sweeps it.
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

fn flags_for_given(given: &Given<&Built>) -> Vec<String> {
    let Given {
        target,
        args,
        contexts,
    } = given;
    let mut flags: Vec<String> = Vec::new();
    if let Some(target) = target {
        flags.extend(["--target".to_owned(), target.to_string()]);
    }
    for (name, value) in args {
        flags.extend(["--build-arg".to_owned(), format!("{name}={value}")]);
    }
    for (name, built) in contexts {
        let named = format!("{name}=docker-image://{}", built.context_ref());
        flags.extend(["--build-context".to_owned(), named]);
    }
    flags
}

fn start_untagged(
    engine: &Engine,
    stage: &Path,
    recipe: &Path,
    given: &Given<&Built>,
    scratch: &Path,
) -> Result<Child, String> {
    let flags = flags_for_given(given);
    // `docker build` has no `--pull=never`: it pulls a base the engine lacks, by the reference its
    // recipe names, which pins it by digest.
    let id_file = scratch.join("id");
    // BuildKit's plain progress, as it writes it to a file, and not to a terminal, either way; it
    // shapes the output alone, not the image, so it is not among the inputs' `OPTIONS`.
    let options: Vec<String> = options().collect();
    let build = (["build", "--progress=plain"].into_iter().map(OsStr::new))
        .chain(options.iter().map(OsStr::new))
        .chain(flags.iter().map(OsStr::new))
        .chain([
            OsStr::new("--file"),
            recipe.as_os_str(),
            OsStr::new("--iidfile"),
            id_file.as_os_str(),
            OsStr::new("--"),
            stage.as_os_str(),
        ]);
    let output = scratch.join("output");
    let file = File::create(&output).context(output.display())?;
    let errors = file.try_clone().context(output.display())?;
    let mut command = docker_command(&engine.report.context, build);
    // Buildx keeps a state of its own, the builds' references and this machine's ID among it, in
    // the engine's directory, rather than in Docker's configuration.
    command.env("BUILDX_CONFIG", engine.dir.join("buildx"));
    // In this process's group, so that the terminal's interrupt reaches it too: a session that
    // BuildKit cancels once its client is gone.
    stdx::process::spawn(&mut command, Stdio::null(), file.into(), errors.into())
}

pub(crate) struct Inputs {
    recipe: String,
    given: Vec<String>,
    entries: BTreeMap<String, Entry>,
}

pub(crate) enum Entry {
    Dir,
    File {
        mode: u32,
        // Linus Torvalds's Git index keeps the object ID inline in each file's entry.
        // https://github.com/git/git/blob/e83c5163316f89bfbde7d9ab23ca2e25604af290/cache.h#L45-L57
        sha256: [u8; 32],
        from: PathBuf,
    },
}

impl Inputs {
    // Copies these inputs' entries to `stage`, which names nothing yet, each file from the path it
    // was read from, with its mode, and each entry below `stage` last modified at `BUILD_TIME`; and
    // returns the entries that the stage holds.
    fn stage(mut self, stage: &Path) -> Result<BTreeMap<String, Entry>, String> {
        make_dir(stage)?;
        // By their paths, so each directory is made before what is below it.
        for (path, entry) in &mut self.entries {
            let to = stage.join(path);
            match entry {
                Entry::Dir => make_dir(&to)?,
                Entry::File { mode, sha256, from } => {
                    fs::copy(from.as_path(), &to).context(format!(
                        "{} to {}",
                        from.display(),
                        to.display()
                    ))?;
                    fs::set_permissions(&to, Permissions::from_mode(*mode))
                        .context(to.display())?;
                    // Hashed from the copy, which is what the build reads.
                    *sha256 = file_sha256(&to).context(to.display())?;
                }
            }
        }
        // Once all is made, as making an entry changes the time of the directory it is in.
        for path in self.entries.keys() {
            set_build_time(&stage.join(path))?;
        }
        Ok(self.entries)
    }

    pub(crate) fn checked(
        mut entries: BTreeMap<String, Entry>,
        stage: Option<&Path>,
        recipe: &Recipe,
        given: &Given<&Built>,
        platform: Option<&Platform>,
    ) -> Result<Self, String> {
        let recipe = match recipe {
            Recipe::File(path) => {
                let Some(Entry::File { sha256, from, .. }) = entries.get_mut(path.as_str()) else {
                    return Err(format!(
                        "`{}` is no regular file in the build's context: name the build's \
                         recipe by its path there",
                        path.as_str().escape_debug()
                    ));
                };
                let file = stage.map_or_else(|| from.clone(), |stage| stage.join(path.as_str()));
                let text = fs::read(&file).context(file.display())?;
                recipe::check(&from.display().to_string(), &text, given)?;
                // The digest covers the bytes the check passed, even if the file has changed since
                // it was hashed.
                *sha256 = Sha256::digest(&text).into();
                format!("file {path}")
            }
            Recipe::Text(text) => {
                // Named as Docker names a recipe by default.
                recipe::check("Dockerfile", text.as_bytes(), given)?;
                format!("text {}", hex(Sha256::digest(text).into()))
            }
        };
        let Given {
            target,
            args,
            contexts,
        } = given;
        // No line holds a line feed: the check passes only a target that names a stage, and build
        // arguments and named contexts with names of the characters it says; and a tag holds none.
        let platform = platform
            .iter()
            .map(|platform| format!("platform {platform}"));
        let target = target.iter().map(|target| format!("target {target}"));
        let args = (args.iter())
            .map(|(name, value)| format!("arg {name} {}", hex(Sha256::digest(value).into())));
        let contexts =
            (contexts.iter()).map(|(name, built)| format!("context {name} {}", built.tag()));
        let lines = platform.chain(target).chain(args).chain(contexts).collect();
        Ok(Self {
            recipe,
            given: lines,
            entries,
        })
    }

    pub(crate) fn tag(&self) -> Tag {
        // The Go authors write each formatted file fingerprint straight into the build hash.
        // https://github.com/golang/go/blob/46cb016190389b7e37b21f04e5343a628ca1f662/src/cmd/go/internal/work/exec.go#L288-L295
        let mut hasher = Hasher(Sha256::new());
        write!(hasher, "{self}")
            .unwrap_or_else(|error| unreachable!("a hash takes every byte: {error}"));
        let digest = Sha256Digest::from(<[u8; 32]>::from(hasher.0.finalize()));
        Tag::from(&digest)
    }
}

impl fmt::Display for Inputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{FORM} {}", options().collect::<Vec<_>>().join(" "))?;
        writeln!(f, "{}", self.recipe)?;
        for line in &self.given {
            writeln!(f, "{line}")?;
        }
        writeln!(f, "./ {DIR_MODE:04o}")?;
        for (path, entry) in &self.entries {
            match entry {
                Entry::Dir => writeln!(f, "{path}/ {DIR_MODE:04o}")?,
                Entry::File {
                    mode,
                    sha256,
                    from: _,
                } => writeln!(f, "{path} {mode:04o} {}", Sha256Digest::from(*sha256).hex())?,
            }
        }
        Ok(())
    }
}

pub(crate) fn read_context(context: &BuildContext) -> Result<BTreeMap<String, Entry>, String> {
    let mut entries = BTreeMap::new();
    if let Some(dir) = &context.dir {
        read_dir(dir, "", &mut entries)?;
    }
    for (at, dir) in &context.mounts {
        let at = at.as_str();
        if ambiguous(at) {
            return Err(format!(
                "`{}` holds whitespace or a control character: mount {} at a path without them",
                at.escape_debug(),
                dir.display()
            ));
        }
        if entries.contains_key(at) {
            return Err(format!(
                "the build's context holds `{at}` already, where {} is to be mounted: mount it \
                 where the context holds nothing",
                dir.display()
            ));
        }
        if let Some((parent, _)) = at.rsplit_once('/')
            && !matches!(entries.get(parent), Some(Entry::Dir))
        {
            return Err(format!(
                "the build's context holds no directory `{parent}` for {} to be mounted in: \
                 mount it in a directory the context holds",
                dir.display()
            ));
        }
        read_dir(dir, &format!("{at}/"), &mut entries)?;
        entries.insert(at.to_owned(), Entry::Dir);
    }
    Ok(entries)
}

fn make_dir(dir: &Path) -> Result<(), String> {
    (fs::create_dir(dir))
        .and_then(|()| fs::set_permissions(dir, Permissions::from_mode(DIR_MODE)))
        .context(dir.display())
}

pub(crate) fn set_build_time(path: &Path) -> Result<(), String> {
    (File::open(path))
        .and_then(|file| file.set_modified(UNIX_EPOCH + BUILD_TIME))
        .context(path.display())
}

fn read_dir(dir: &Path, prefix: &str, entries: &mut BTreeMap<String, Entry>) -> Result<(), String> {
    for entry in fs::read_dir(dir).context(dir.display())? {
        let entry = entry.context(dir.display())?;
        let found = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(format!(
                "{} isn't named in UTF-8: name a build context's files in UTF-8",
                found.display()
            ));
        };
        if ambiguous(name) {
            return Err(format!(
                "`{}` holds whitespace or a control character: name a build context's files \
                 without them",
                found.display().to_string().escape_debug()
            ));
        }
        let path = format!("{prefix}{name}");
        // Not followed: a link is neither a directory nor a regular file.
        let metadata = entry.metadata().context(found.display())?;
        if metadata.is_dir() {
            read_dir(&found, &format!("{path}/"), entries)?;
            entries.insert(path, Entry::Dir);
        } else if metadata.is_file() {
            let executable = metadata.permissions().mode() & OWNER_EXECUTE != 0;
            let file = Entry::File {
                mode: if executable {
                    EXECUTABLE_MODE
                } else {
                    FILE_MODE
                },
                sha256: file_sha256(&found).context(found.display())?,
                from: found,
            };
            entries.insert(path, file);
        } else {
            return Err(format!(
                "{} is neither a directory nor a regular file: give a build's context only those",
                found.display()
            ));
        }
    }
    Ok(())
}

fn ambiguous(name: &str) -> bool {
    name.contains(|char: char| char.is_whitespace() || char.is_control())
}

pub(crate) fn file_sha256(path: &Path) -> io::Result<[u8; 32]> {
    let mut hasher = Hasher(Sha256::new());
    io::copy(&mut File::open(path)?, &mut hasher)?;
    let Hasher(sha256) = hasher;
    Ok(sha256.finalize().into())
}

struct Hasher(Sha256);

impl io::Write for Hasher {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn hex(sha256: [u8; 32]) -> String {
    Sha256Digest::from(sha256).hex().to_owned()
}

const NO_SPACE: &[u8] = b"no space left on device";

enum FailureOutput {
    NoSpace,
    Other,
}

enum EnospcScan {
    Scanning(Vec<u8>),
    Found,
}

impl EnospcScan {
    fn new() -> Self {
        Self::Scanning(Vec::new())
    }

    fn push(&mut self, bytes: &[u8]) {
        let Self::Scanning(tail) = self else {
            return;
        };
        let mut window = Vec::with_capacity(tail.len() + bytes.len());
        window.extend_from_slice(tail);
        window.extend(bytes.iter().map(u8::to_ascii_lowercase));
        if window.windows(NO_SPACE.len()).any(|w| w == NO_SPACE) {
            *self = Self::Found;
            return;
        }
        let keep = NO_SPACE.len() - 1;
        let start = window.len().saturating_sub(keep);
        tail.clear();
        tail.extend_from_slice(&window[start..]);
    }

    fn outcome(self) -> FailureOutput {
        match self {
            Self::Found => FailureOutput::NoSpace,
            Self::Scanning(_) => FailureOutput::Other,
        }
    }
}
