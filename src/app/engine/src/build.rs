//! A build tag must change whenever a change to the inputs could change the image.
//! Hash the same paths, contents and metadata that the builder will see in staging.

use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use std::{fmt, io};

use recipe::Given;
use schema::ir::{Image, Sha256Digest};
use schema::sandbox::RelativePath;
use sha2::{Digest, Sha256};
use stdx::Context;

use crate::Platform;
use crate::registry::{self, CredentialHelper, Registry, RegistryAddress, RepositoryName, Tag};

pub mod buildkit;
mod running;

use running::{BuildOutput, Scratch, building};
pub use running::{Building, cancel_all, sweep_dir, try_finish};

// Normalize modes to Git's 0755/0644 so checkout umask does not change image tags.
const DIR_MODE: u32 = 0o755;

const EXECUTABLE_MODE: u32 = 0o755;

const FILE_MODE: u32 = 0o644;

const OWNER_EXECUTE: u32 = 0o100;

// Fixed mtime and `SOURCE_DATE_EPOCH` (1980-01-01T00:00:00Z, 3,652 days after Unix epoch) for
// reproducible staged layers. Uses 1980 rather than 1970 because ZIP refuses pre-1980 timestamps;
// Avoids BuildKit's `rewrite-timestamp` because clamping `RUN` outputs invalidates `.pyc` files.
const BUILD_TIME: Duration = Duration::from_hours(3_652 * 24);

// Bump whenever the input digest format or staging semantics change.
const FORM: &str = "pumpkin-build/5";

// Hashed into input tags so changes invalidate cached images; disables provenance and uses zstd
// with OCI media types for faster transfer and unpack.
const OPTIONS: [&str; 2] = [
    "--provenance=false",
    "--output=type=image,compression=zstd,oci-mediatypes=true,force-compression=true",
];

fn options() -> impl Iterator<Item = String> {
    let time = format!("--build-arg=SOURCE_DATE_EPOCH={}", BUILD_TIME.as_secs());
    (OPTIONS.into_iter().map(str::to_owned)).chain([time])
}

#[derive(Clone, Debug)]
pub struct RegistryTarget {
    pub registry: Registry,
    pub repository: RepositoryName,
}

#[derive(Clone, Debug)]
pub struct RegistryTargets {
    primary: RegistryTarget,
    extra: Vec<RegistryTarget>,
}

impl RegistryTargets {
    pub fn single(primary: RegistryTarget) -> Self {
        Self {
            primary,
            extra: Vec::new(),
        }
    }

    pub fn new(primary: RegistryTarget, extra: Vec<RegistryTarget>) -> Result<Self, String> {
        let plain_http = registry::is_plain_http(&primary.registry);
        let mut deduped = Vec::with_capacity(extra.len());
        for target in extra {
            if registry::is_plain_http(&target.registry) != plain_http {
                return Err(format!(
                    "cannot export one image to both plain-HTTP and HTTPS registries (`{}` and \
                     `{}`)",
                    primary.registry.address(),
                    target.registry.address()
                ));
            }
            let duplicate = (target.registry.address() == primary.registry.address()
                && target.repository == primary.repository)
                || deduped.iter().any(|existing: &RegistryTarget| {
                    existing.registry.address() == target.registry.address()
                        && existing.repository == target.repository
                });
            if !duplicate {
                deduped.push(target);
            }
        }
        Ok(Self {
            primary,
            extra: deduped,
        })
    }

    fn iter(&self) -> impl Iterator<Item = &RegistryTarget> {
        std::iter::once(&self.primary).chain(&self.extra)
    }

    fn len(&self) -> usize {
        1 + self.extra.len()
    }

    fn is_plain_http(&self) -> bool {
        registry::is_plain_http(&self.primary.registry)
    }
}

/// An image built or found by [`crate::BuildKit`], usable as a named context by child builds.
#[derive(Clone, Debug)]
pub struct Built {
    image: Image,
    tag: String,
    context_ref: String,
    registry_auth: Option<(RegistryAddress, CredentialHelper)>,
}

impl Built {
    fn local(image: Image, tag: String, containerd_name: String) -> Self {
        Self {
            image,
            tag,
            context_ref: containerd_name,
            registry_auth: None,
        }
    }

    fn in_registry(image: Image, tag: String, target: &RegistryTarget) -> Self {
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

    /// Manifest digest by which a workflow names the image.
    pub fn image(&self) -> &Image {
        &self.image
    }

    /// Logical `<repository>:<input-digest>` tag keyed on by child builds.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    fn context_ref(&self) -> &str {
        &self.context_ref
    }

    fn registry_auth(&self) -> Option<(&RegistryAddress, &CredentialHelper)> {
        self.registry_auth.as_ref().map(|(a, h)| (a, h))
    }
}

impl AsRef<Image> for Built {
    fn as_ref(&self) -> &Image {
        &self.image
    }
}

/// Build context directory and mounted subdirectories (directories and regular files only, with
/// UTF-8 names free of whitespace or control characters).
#[derive(Debug, Default)]
pub struct BuildContext {
    pub dir: Option<PathBuf>,
    pub mounts: BTreeMap<RelativePath, PathBuf>,
}

/// Returns the deepest mount containing `path` along with the relative path beneath it.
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

/// A Dockerfile, either at a path in the context or inline text.
#[derive(Clone, Debug)]
pub enum Recipe {
    File(RelativePath),
    Text(String),
}

/// Pins a local image name before probing or exporting so concurrent pruning spares it.
pub trait Hold {
    fn hold(&mut self, tag: &str) -> Result<(), String>;
}

impl Hold for () {
    fn hold(&mut self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Checked build inputs and their deterministic digest.
#[derive(Debug)]
pub struct PreparedBuild {
    inputs: Inputs,
    recipe: Recipe,
    given: Given<String>,
    platform: Option<Platform>,
    digest: Tag,
    logical_tag: String,
    repository: String,
}

impl PreparedBuild {
    /// Reads `context`, checks `recipe` against `given` and `platform`, and computes the digest.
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

    fn digest(&self) -> &Tag {
        &self.digest
    }

    pub fn tag(&self) -> &str {
        &self.logical_tag
    }

    /// Recomputes inputs and digest if any parent context tag changed since [`Self::prepare`].
    fn refresh_for_contexts<B: std::borrow::Borrow<Built>>(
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

    fn update_digest(&mut self, digest: Tag) {
        self.logical_tag = format!("{}:{digest}", self.repository);
        self.digest = digest;
    }

    fn given_built<'b, B: std::borrow::Borrow<Built>>(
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

fn given_tags<'a>(given: &'a Given<&'a Built>) -> Given<&'a str> {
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

struct StagedInputs {
    shown: String,
    digest: Tag,
    staged: Inputs,
}

fn stage_inputs(
    scratch: &Scratch,
    inputs: Inputs,
    recipe: &Recipe,
    given: &Given<&Built>,
    platform: Option<&Platform>,
) -> Result<StagedInputs, String> {
    let staging = scratch.context();
    // Re-hash from the private stage so the digest matches what `buildctl` reads.
    let entries = inputs.stage(&staging)?;
    let staged = Inputs::checked(
        entries,
        Some(&staging),
        recipe,
        &given_tags(given),
        platform,
    )?;
    let digest = staged.tag();
    set_build_time(&staging)?;
    let shown = match recipe {
        Recipe::File(path) => format!("`{path}`"),
        Recipe::Text(text) => {
            let file = scratch.build_dir().join("Dockerfile");
            fs::write(&file, text).context(file.display())?;
            "its recipe's text".to_owned()
        }
    };
    Ok(StagedInputs {
        shown,
        digest,
        staged,
    })
}

#[derive(Debug)]
struct Inputs {
    recipe: String,
    given: Vec<String>,
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug)]
enum Entry {
    Dir,
    File {
        mode: u32,
        sha256: [u8; 32],
        from: PathBuf,
    },
}

impl Inputs {
    fn stage(mut self, stage: &Path) -> Result<BTreeMap<String, Entry>, String> {
        make_dir(stage)?;
        // BTreeMap order creates parent directories before their children.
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
                    // Hash the staged copy, which is what the build reads.
                    *sha256 = file_sha256(&to).context(to.display())?;
                }
            }
        }
        // Set mtimes last because creating entries updates their parent directory's mtime.
        for path in self.entries.keys() {
            set_build_time(&stage.join(path))?;
        }
        Ok(self.entries)
    }

    fn checked(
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
                // Hash the checked bytes in case the file changed since `read_dir`.
                *sha256 = Sha256::digest(&text).into();
                format!("file {path}")
            }
            Recipe::Text(text) => {
                recipe::check("Dockerfile", text.as_bytes(), given)?;
                format!("text {}", hex(Sha256::digest(text).into()))
            }
        };
        let Given {
            target,
            args,
            contexts,
        } = given;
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

    fn tag(&self) -> Tag {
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

fn read_context(context: &BuildContext) -> Result<BTreeMap<String, Entry>, String> {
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

fn set_build_time(path: &Path) -> Result<(), String> {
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
        // `DirEntry::metadata` does not follow symlinks.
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

fn file_sha256(path: &Path) -> io::Result<[u8; 32]> {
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

fn hex(sha256: [u8; 32]) -> String {
    Sha256Digest::from(sha256).hex().to_owned()
}
