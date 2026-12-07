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
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, UNIX_EPOCH};
use std::{fmt, io};

use recipe::Given;
use schema::ir::{Image, Sha256Digest};
use schema::sandbox::RelativePath;
use sha2::{Digest, Sha256};
use stdx::Context;

use crate::buildkit::RegistryTarget;
use crate::registry::{CredentialHelper, RegistryAddress, Tag};
use crate::{Engine, Platform, docker_command, fix_reported, image_id};

mod running;

pub(crate) use running::{BuildOutput, ChildGroup, Scratch, in_scratch};
pub use running::{Building, cancel_all, finish, sweep_dir, try_finish};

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
#[derive(Clone, Debug)]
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
#[derive(Clone, Debug)]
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

/// Checked build inputs and their deterministic digest, ready for cache lookup or building
/// without re-reading the context.
#[derive(Debug)]
pub struct PreparedBuild {
    pub(crate) inputs: Inputs,
    pub(crate) recipe: Recipe,
    pub(crate) given: Given<String>,
    pub(crate) platform: Option<Platform>,
    pub(crate) digest: Tag,
    pub(crate) logical_tag: String,
    pub(crate) repository: String,
}

impl PreparedBuild {
    /// Reads `context`, checks `recipe` against `given` (where each named context is its parent's
    /// logical tag) and optional `platform`, and computes the deterministic input digest and
    /// `<repository>:<digest>` tag.
    pub fn prepare(
        context: &BuildContext,
        recipe: &Recipe,
        given: &Given<&str>,
        repository: &str,
        platform: Option<&Platform>,
    ) -> Result<Self, String> {
        let inputs = Inputs::checked(read_context(context)?, None, recipe, given, platform)?;
        let digest = inputs.tag();
        let logical_tag = format!("{repository}:{digest}");
        let owned_given = Given {
            target: given.target.clone(),
            args: given.args.clone(),
            contexts: given
                .contexts
                .iter()
                .map(|(name, tag)| (name.clone(), (*tag).to_owned()))
                .collect(),
        };
        Ok(Self {
            inputs,
            recipe: recipe.clone(),
            given: owned_given,
            platform: platform.cloned(),
            digest,
            logical_tag,
            repository: repository.to_owned(),
        })
    }

    /// The deterministic input digest (`<hex>`).
    pub fn digest(&self) -> &Tag {
        &self.digest
    }

    /// The logical tag `<repository>:<digest>`, which child builds key their inputs on.
    pub fn tag(&self) -> &str {
        &self.logical_tag
    }

    /// Recomputes inputs and digest if any built parent context differs from the tags recorded
    /// during [`Self::prepare`] (for example after an ancestor drifted on disk while staging).
    pub(crate) fn refresh_for_contexts<B: std::borrow::Borrow<Built>>(
        &mut self,
        contexts: &BTreeMap<String, B>,
    ) -> Result<(), String> {
        let unchanged = self.given.contexts.len() == contexts.len()
            && self.given.contexts.iter().all(|(name, expected)| {
                contexts
                    .get(name)
                    .is_some_and(|b| b.borrow().tag() == expected)
            });
        if unchanged {
            return Ok(());
        }
        let updated_tags: Given<&str> = Given {
            target: self.given.target.clone(),
            args: self.given.args.clone(),
            contexts: contexts
                .iter()
                .map(|(name, built)| (name.clone(), built.borrow().tag()))
                .collect(),
        };
        let entries = std::mem::take(&mut self.inputs.entries);
        let inputs = Inputs::checked(
            entries,
            None,
            &self.recipe,
            &updated_tags,
            self.platform.as_ref(),
        )?;
        let digest = inputs.tag();
        let logical_tag = format!("{}:{digest}", self.repository);
        self.inputs = inputs;
        self.digest = digest;
        self.logical_tag = logical_tag;
        self.given.contexts = contexts
            .iter()
            .map(|(name, built)| (name.clone(), built.borrow().tag().to_owned()))
            .collect();
        Ok(())
    }

    pub(crate) fn update_digest(&mut self, digest: Tag) {
        self.logical_tag = format!("{}:{digest}", self.repository);
        self.digest = digest;
    }

    pub(crate) fn given_built<'b, B: std::borrow::Borrow<Built>>(
        &self,
        contexts: &'b BTreeMap<String, B>,
    ) -> Given<&'b Built> {
        Given {
            target: self.given.target.clone(),
            args: self.given.args.clone(),
            contexts: contexts
                .iter()
                .map(|(name, built)| (name.clone(), built.borrow()))
                .collect(),
        }
    }
}

pub(crate) fn given_tags<'a>(given: &'a Given<&'a Built>) -> Given<&'a str> {
    Given {
        target: given.target.clone(),
        args: given.args.clone(),
        contexts: given
            .contexts
            .iter()
            .map(|(name, built)| (name.clone(), built.tag()))
            .collect(),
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

    /// Holds `prepared`'s tag and looks up an already-built image under it in the engine.
    pub fn probe(
        &self,
        prepared: &PreparedBuild,
        hold: &mut dyn Hold,
    ) -> Result<Option<Built>, String> {
        if let Some(platform) = &prepared.platform {
            return Err(format!(
                "local Docker builds do not take an explicit target platform (`{platform}`)"
            ));
        }
        // Before the look, so that a prune that would remove what it finds spares it.
        hold.hold(prepared.tag())?;
        self.tagged(prepared.tag())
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
        let prepared =
            PreparedBuild::prepare(context, recipe, &given_tags(given), repository, None)?;
        self.start_prepared(prepared, &given.contexts, hold)
    }

    /// Starts a build from already-checked [`PreparedBuild`] inputs and resolved parent contexts,
    /// refreshing the digest if parent tags or context files drifted since
    /// [`PreparedBuild::prepare`].
    pub fn start_prepared(
        &self,
        mut prepared: PreparedBuild,
        contexts: &BTreeMap<String, &Built>,
        hold: &mut dyn Hold,
    ) -> Result<Started, String> {
        if let Some(platform) = &prepared.platform {
            return Err(format!(
                "local Docker builds do not take an explicit target platform (`{platform}`)"
            ));
        }
        prepared.refresh_for_contexts(contexts)?;
        if let Some(built) = self.probe(&prepared, hold)? {
            return Ok(Started::Found(built));
        }
        let given = prepared.given_built(contexts);
        let scratch = Scratch::make(&self.dir, &self.staging)?;
        let staged = match stage_inputs(&scratch, prepared.inputs, &prepared.recipe, &given, None) {
            Ok(staged) => staged,
            Err(error) => return scratch.remove(Err(error)),
        };
        let staged_tag = format!("{}:{}", prepared.repository, staged.digest);
        if staged.digest != prepared.digest {
            // Context files changed on disk between `prepare` and staging: hold the staged tag
            // before probing so pruning spares it, and reuse an existing image if present.
            if let Err(error) = hold.hold(&staged_tag) {
                return scratch.remove(Err(error));
            }
            match self.tagged(&staged_tag) {
                Ok(Some(built)) => return scratch.remove(Ok(Started::Found(built))),
                Ok(None) => {}
                Err(error) => return scratch.remove(Err(error)),
            }
        }
        match start_untagged(
            self,
            &staged.stage,
            &staged.file,
            &given,
            scratch.build_dir(),
        ) {
            Ok(child) => Ok(Started::Building(Building {
                child: ChildGroup::new(child),
                scratch,
                recipe: staged.shown,
                output: BuildOutput::Local {
                    tag: staged_tag,
                    context: self.report.context.clone(),
                },
                _inflight_lock: None,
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
}

pub(crate) struct StagedInputs {
    pub(crate) stage: PathBuf,
    pub(crate) file: PathBuf,
    pub(crate) shown: String,
    pub(crate) digest: Tag,
    pub(crate) staged: Inputs,
}

pub(crate) fn stage_inputs(
    scratch: &Scratch,
    inputs: Inputs,
    recipe: &Recipe,
    given: &Given<&Built>,
    platform: Option<&Platform>,
) -> Result<StagedInputs, String> {
    let staging = scratch.stage_dir().join("context");
    // The stage is this build's alone, so the bytes the check reads there are those the digest
    // covers and the build reads, which may differ from those `inputs` read.
    let entries = inputs.stage(&staging)?;
    let staged = Inputs::checked(
        entries,
        Some(&staging),
        recipe,
        &given_tags(given),
        platform,
    )?;
    let digest = staged.tag();
    // Named by its digest: Buildx keys what it sends of a build's directories, its context's
    // and its recipe's, by the name of the context's directory alone, and the machine, and
    // BuildKit skips each file it sent under that key before whose size, mode and time are as
    // they were. Every staged file has the same time, so no two stages of other files may share
    // that name, as `reproducible`, a test of a file changed to another of the same size,
    // checks.
    let stage = scratch.stage_dir().join(digest.as_str());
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
    Ok(StagedInputs {
        stage,
        file,
        shown,
        digest,
        staged,
    })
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
    // In its own process group so dropping `Building` terminates both `docker build` and any
    // helper processes it spawns.
    stdx::process::spawn_group(&mut command, Stdio::null(), file.into(), errors.into())
}

#[derive(Debug)]
pub(crate) struct Inputs {
    recipe: String,
    given: Vec<String>,
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug)]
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
        given: &Given<&str>,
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
        let contexts = (contexts.iter()).map(|(name, tag)| format!("context {name} {tag}"));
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
