//! Controller jobs (`pumpkin controller job`) and local volume pruning.
//!
//! Settings come from the host file (`crate::host::target`); everything else lives under the
//! controller user's home (`store/`, `trees/<repo>/<id>/`, `jobs/<id>/`, and shared `.pumpkin/`).
//! Client-sent secrets (`SENT_CONFIG`, `SENT_MODAL`, upstream keys) and live image holds (`HELD`)
//! live under `$XDG_RUNTIME_DIR/pumpkin/<id>/`, which systemd removes when the job unit ends.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::net::Ipv4Addr;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use engine::prune::{HIGH_PERCENT, Held};
use provider::RunTag;
use runtime::Record;
use schema::ir::{Image, Sha256Digest};
use stdx::Context as _;

use crate::cli::Exit;
use crate::iam::JOB;
use crate::manifest::{Entry, INCOMING, Kind, MANIFESTS, Manifest};
use crate::{cli, config, say, workspace};

mod installs;
mod member;
mod records;
mod release;
mod settings;
mod source;
mod start;
mod store;
mod volumes;

pub(crate) use member::{member, run_member, write_member};
pub(crate) use records::mark_copied;
pub(crate) use settings::{
    Deployment, Drain, Taken, deployment, drained, tables as settings_tables, take,
};
pub(crate) use source::{Source, parameter_value};
pub(crate) use start::start;
pub(crate) use volumes::{EngineMount, Volumes};

pub(crate) const JOBS: &str = "jobs";

pub(crate) const TREES: &str = "trees";

pub(crate) const STORE: &str = "store";

pub(crate) fn runs() -> String {
    format!("{}/{}", workspace::DIR, workspace::RUNS)
}

pub(crate) const UNIT_PREFIX: &str = "pumpkin-job-";

pub(crate) fn unit_name(id: &RunTag) -> String {
    format!("{UNIT_PREFIX}{}", id.as_str())
}

pub(crate) const OWN: &str = "pumpkin";

const RUNTIME_SUBDIR: &str = "pumpkin";

pub(crate) const SENT_CONFIG: &str = "config.toml";

pub(crate) const SENT_MODAL: &str = "modal.toml";

// Image digests and tags pinned in a job's tmpfs dir while it runs.
const HELD: &str = "held";

pub(crate) struct DrainStatus {
    pub(crate) named: String,
    pub(crate) drain: Option<Drain>,
}

// Bound best-effort drain checks so an unreachable SSM endpoint cannot stall `pumpkin ls`,
// fail-fast job starts, or `pumpkin-admin active --wait`.
const DRAIN_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Best-effort read of the controller's drain state, bounded by [`DRAIN_CHECK_TIMEOUT`]. Returns
/// `None` when the host file is absent or the settings cannot be read within the bound.
pub(crate) fn drain_status(call: &'static aws::iam::Call) -> Option<DrainStatus> {
    let target = crate::host::target_if_present().ok()??;
    let source = target.settings();
    let value = source.read_within(call, DRAIN_CHECK_TIMEOUT).ok()?;
    let named = format!("the controller's settings, {source},");
    let mut tables = settings::tables(&value, &named).ok()?;
    let taken = settings::take(&mut tables, &named).ok()?;
    Some(DrainStatus {
        named,
        drain: taken.drain,
    })
}

/// Runs a controller job in its tree and keeps its unit alive until the run ends.
pub(crate) fn job(job: cli::Job) -> Result<Exit, String> {
    let cli::Job { id, tree, run } = job;
    let home = crate::home("run the job as the controller's user")?;
    let working = std::env::current_dir().context("finding the job's working directory failed")?;
    materialize(&home, &id, &tree, &working)?;
    let jobs = jobs()?;
    let sent = jobs.join(id.as_str());
    let dir = home.join(JOBS).join(id.as_str());
    fs::create_dir_all(&dir).context(dir.display())?;
    // Record that the unit ran even if its start receipt could not be written.
    point(&dir.join(OWN), &dir.join(format!(".{OWN}")))?;
    // Collect records first so `prune` removes job directories whose records were dropped. It
    // needs no settings, so a job refused for them still runs it.
    if let Err(error) = records::collect(&home, &jobs) {
        say(format_args!("the prune of the records failed: {error}"));
    }
    let target = crate::host::target()?;
    let (assembled, controller) = assemble(&target, &sent)?;
    let path = dir.join("pumpkin.toml");
    fs::write(&path, assembled).context(path.display())?;
    let Some(config) = path.to_str().map(str::to_owned) else {
        return Err(format!(
            "{} isn't UTF-8, as a run's record keeps it: give the controller's user a home \
             whose path is",
            path.display()
        ));
    };
    if let Err(error) = prune(&home, &path, &jobs) {
        say(format_args!("the prune at the job's start failed: {error}"));
    }
    let run = cli::Run {
        runs: None,
        config: Some(config),
        controller: Some(controller),
        wait: cli::Waiting(None),
        ..run
    };
    // Only one who follows the run reads the job's log.
    let exit = crate::start(&id, run, crate::Reader::Follower)?;
    // Keep the systemd unit alive until the run finishes.
    if exit == Exit::Success {
        let runs = crate::default_runs()?;
        let record = Record::open(&Path::new(&runs).join(id.as_str()))?;
        drop(record.wait(|| {})?);
    }
    Ok(exit)
}

// Hard-links store blobs into `dir` after verifying it is `trees/<repo>/<id>` under `home`.
fn materialize(home: &Path, id: &RunTag, tree: &Sha256Digest, dir: &Path) -> Result<(), String> {
    let store = home.join(STORE);
    let path = store.join(MANIFESTS).join(tree.hex());
    let manifest = fs::read(&path).context(path.display())?;
    let manifest = Manifest::parse(&manifest).context(path.display())?;
    let trees = home.join(TREES);
    let above = dir.parent().and_then(Path::parent).map(fs::canonicalize);
    let own = dir.file_name() == Some(OsStr::new(id.as_str()))
        && matches!((fs::canonicalize(&trees), above), (Ok(trees), Some(Ok(above))) if trees == above);
    if !own && !manifest.entries().is_empty() {
        return Err(format!(
            "the job's working directory, {}, isn't its tree, {}/<repository>/{id}, which its \
             start makes: run the job there, as its unit does",
            dir.display(),
            trees.display(),
            id = id.as_str()
        ));
    }
    for entry in manifest.entries() {
        let Entry {
            kind,
            digest,
            size_bytes: _,
            path,
        } = entry;
        let to = dir.join(path);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).context(parent.display())?;
        }
        let blob = store.join(digest.hex());
        let linked = match kind {
            Kind::File => fs::hard_link(&blob, &to),
            Kind::Executable => fs::hard_link(executable(&store, digest)?, &to),
            Kind::Link => {
                let target = fs::read(&blob).context(blob.display())?;
                symlink(OsStr::from_bytes(&target), &to)
            }
        };
        linked.context(to.display())?;
    }
    Ok(())
}

// Hard links share file mode, so executables link to an atomic 0555 `<sha256>.x` copy.
fn executable(store: &Path, digest: &Sha256Digest) -> Result<PathBuf, String> {
    let copy = store.join(format!("{}.x", digest.hex()));
    if copy.try_exists().context(copy.display())? {
        return Ok(copy);
    }
    let incoming = store.join(INCOMING);
    let aside = tempfile::Builder::new()
        .prefix("executable.")
        .tempfile_in(&incoming);
    let aside = aside.context(incoming.display())?;
    let blob = store.join(digest.hex());
    fs::copy(&blob, aside.path()).context(blob.display())?;
    let made = fs::set_permissions(aside.path(), fs::Permissions::from_mode(0o555));
    made.context(aside.path().display())?;
    aside.persist(&copy).context(copy.display())?;
    Ok(copy)
}

/// Per-job tmpfs root under `$XDG_RUNTIME_DIR/pumpkin/`.
pub(crate) fn jobs() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join(RUNTIME_SUBDIR))
}

pub(crate) fn runtime_dir_for(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

pub(crate) fn runtime_jobs_for(uid: u32) -> PathBuf {
    runtime_dir_for(uid).join(RUNTIME_SUBDIR)
}

pub(crate) fn runtime_dir() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty());
    let Some(runtime) = runtime else {
        return Err(
            "XDG_RUNTIME_DIR is unset or empty: run the job in a unit of the user's systemd, as \
             the controller target starts it"
                .to_owned(),
        );
    };
    Ok(runtime.into())
}

// Collects digests and tags pinned by live jobs (tmpfs dir exists) and their started IRs.
fn held(jobs: &Path, runs: &Path) -> Result<Held, String> {
    let mut held = Held::default();
    for id in ids(jobs)? {
        let job = jobs.join(&id);
        // Gone, if the job has ended since it was listed.
        let named = job.join(HELD);
        match fs::read_to_string(&named) {
            Ok(named) => {
                for line in named.lines() {
                    match Image::try_from(line.to_owned()) {
                        Ok(image) => held.images.insert(image),
                        Err(_) => held.tags.insert(line.to_owned()),
                    };
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", named.display())),
        }
        let record = runs.join(&id);
        let log = record.join("log.jsonl");
        if log.try_exists().context(log.display())? {
            held.images.extend(images(&record.join("ir.json"))?);
        }
    }
    Ok(held)
}

// Locked exclusively by prunes and shared by `LocalHold` so held images are never evicted.
fn open_jobs(jobs: &Path) -> Result<File, String> {
    File::open(jobs).context(jobs.display())
}

fn lock_jobs(jobs: &Path) -> Result<File, String> {
    let file = open_jobs(jobs)?;
    file.lock().context(jobs_named(jobs))?;
    Ok(file)
}

// Serializes image prunes separately from `open_jobs` so cancels and starts do not block.
const PRUNING: &str = ".pruning";

fn point(link: &Path, staged: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().context("finding this `pumpkin`'s executable failed")?;
    symlink(&exe, staged).context(staged.display())?;
    fs::rename(staged, link).context(link.display())
}

// Combines controller settings with client-sent upstreams and Modal config; fails when draining.
fn assemble(
    target: &crate::host::Target,
    sent: &Path,
) -> Result<(String, crate::controller::Name), String> {
    let settings = target.settings();
    let value = settings.read(&JOB.settings)?;
    let named = format!("the controller's settings, {settings},");
    let mut tables = settings::tables(&value, &named)?;
    let Taken {
        version: envelope,
        drain,
    } = settings::take(&mut tables, &named)?;
    if let Some(drain) = drain {
        return Err(settings::drained(&named, &drain));
    }
    // Only query IMDS when an EC2 provider is configured.
    let private = names_kind(&tables, "ec2")
        .then(|| target.local_ipv4())
        .transpose()?;
    let config = sent.join(SENT_CONFIG);
    let text = match fs::read_to_string(&config) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", config.display())),
    };
    let config::Sent {
        controller,
        mut upstreams,
        modal,
    } = toml::from_str(&text).map_err(|error| {
        let error = error.to_string();
        format!(
            "what the run sent, {SENT_CONFIG}, is refused: {}",
            error.trim_end()
        )
    })?;
    let mut modal = modal
        .map(toml::Table::try_from)
        .transpose()
        .map_err(|error| written(&error))?;
    let modal_config = sent.join(SENT_MODAL);
    let modal_config = modal_config
        .try_exists()
        .context(modal_config.display())?
        .then(|| modal_config.to_string_lossy().into_owned());
    if let Some(modal) = &mut modal {
        let public = target.public_ipv4()?;
        modal.insert("dials_from".to_owned(), public.to_string().into());
        if let Some(config) = modal_config {
            modal.insert("config".to_owned(), config.into());
        }
    }
    upstreams.keys_in(sent);
    let upstreams = toml::Value::try_from(upstreams).map_err(|error| written(&error))?;
    let assembled = configuration(tables, &named, envelope, private, modal.as_ref(), upstreams)?;
    Ok((assembled, controller))
}

/// Renders a job's `pumpkin.toml` from controller settings, optional gateway/Modal, and upstreams.
pub(crate) fn configuration(
    mut tables: toml::Table,
    named: &str,
    envelope: settings::Version,
    private: Option<Ipv4Addr>,
    modal: Option<&toml::Table>,
    upstreams: toml::Value,
) -> Result<String, String> {
    for key in ["gateway", "upstreams"] {
        if tables.contains_key(key) {
            return Err(format!(
                "{named} hold `[{key}]`, which each job sets: remove it from them"
            ));
        }
    }
    if let Some(private) = private {
        let gateway =
            toml::Table::from_iter([("private".to_owned(), format!("{private}:0").into())]);
        tables.insert("gateway".to_owned(), gateway.into());
    }
    take_modal(&mut tables, modal, named)?;
    tables.insert("upstreams".to_owned(), upstreams);
    settings::remove_unknown(&mut tables, named, envelope)?;
    toml::to_string(&tables).map_err(|error| written(&error))
}

fn written(error: &toml::ser::Error) -> String {
    format!("writing the job's configuration: {error}")
}

// Replaces controller Modal settings with the client's (keeping `images`), or drops Modal and its
// unused registries when the client sent none.
fn take_modal(
    tables: &mut toml::Table,
    sent: Option<&toml::Table>,
    named: &str,
) -> Result<(), String> {
    let providers = tables
        .get_mut("providers")
        .and_then(toml::Value::as_table_mut);
    let Some(sent) = sent else {
        let mut removed_registries = BTreeSet::new();
        let mut kept_registries = BTreeSet::new();
        if let Some(providers) = providers {
            providers.retain(|_, kinds| {
                let is_modal = kinds.get("modal").and_then(toml::Value::as_table).is_some();
                if let Some(table) = kinds.as_table() {
                    for provider in table.values() {
                        if let Some(reg) = provider
                            .get("images")
                            .and_then(|images| images.get("registry"))
                            .and_then(toml::Value::as_str)
                        {
                            if is_modal {
                                removed_registries.insert(reg.to_owned());
                            } else {
                                kept_registries.insert(reg.to_owned());
                            }
                        }
                    }
                }
                !is_modal
            });
        }
        if let Some(registries) = tables
            .get_mut("registries")
            .and_then(toml::Value::as_table_mut)
        {
            for reg in removed_registries {
                if !kept_registries.contains(&reg) {
                    registries.remove(&reg);
                }
            }
        }
        return Ok(());
    };
    let modal: Vec<&mut toml::Table> = (providers.into_iter())
        .flat_map(|providers| providers.iter_mut().map(|(_, kinds)| kinds))
        .filter_map(|kinds| kinds.get_mut("modal")?.as_table_mut())
        .collect();
    if modal.is_empty() {
        return Err(format!(
            "{named} name no Modal provider, whose `images` the client's controller's `modal` \
             needs: list the profile's workspace in deploy/aws's `modal_workspaces`, and apply it"
        ));
    }
    for settings in modal {
        let images = settings.remove("images");
        *settings = sent.clone();
        if let Some(images) = images {
            settings.insert("images".to_owned(), images);
        }
    }
    Ok(())
}

pub(crate) fn names_kind(tables: &toml::Table, kind: &str) -> bool {
    let providers = tables.get("providers").and_then(toml::Value::as_table);
    (providers.into_iter().flatten()).any(|(_, kinds)| kinds.get(kind).is_some())
}

/// Sorted run IDs (digit-prefixed entries) under `dir`, or empty if absent.
pub(crate) fn ids(dir: &Path) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry.context(dir.display())?.file_name();
        // A repository's directory of trees may hold other names beside its trees' ids.
        if let Some(name) = name
            .to_str()
            .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()))
        {
            ids.push(name.to_owned());
        }
    }
    ids.sort();
    Ok(ids)
}

/// Prunes expired trees, installs, store blobs, jobs, and (under disk pressure) local images.
fn prune(home: &Path, config: &Path, jobs: &Path) -> Result<(), String> {
    let runs = PathBuf::from(crate::default_runs()?);
    let now = SystemTime::now();
    for repo in fs::read_dir(home.join(TREES)).into_iter().flatten() {
        let repo = repo.context("listing the trees failed")?.path();
        for id in ids(&repo)? {
            if retention::jobs::expired(started(&id), now) {
                let tree = repo.join(id);
                fs::remove_dir_all(&tree).context(tree.display())?;
            }
        }
    }
    if let Err(error) = installs::collect(home, jobs) {
        say(format_args!("pruning the installs failed: {error}"));
    }
    store::collect(&home.join(STORE))?;
    let mut observed = Vec::new();
    // Only an expired job's directory may go, so only those are read.
    let expired = |id: &String| retention::jobs::expired(started(id), now);
    for id in ids(&home.join(JOBS))?.into_iter().filter(expired) {
        let record = runs.join(&id);
        let recorded = record.try_exists().context(record.display())?;
        observed.push(retention::jobs::Job {
            started: started(&id),
            id,
            recorded,
        });
    }
    for job in retention::jobs::removed(&observed, now) {
        let dir = home.join(JOBS).join(&job.id);
        fs::remove_dir_all(&dir).context(dir.display())?;
    }
    let volumes = Volumes::discover(home)?;
    volumes.sweep_scratch();
    if !volumes.engine_disk()?.full() {
        return Ok(());
    }
    let config::Config { execution, .. } = config::read(config)?;
    let config::Execution::Local { containerd, .. } = execution else {
        return Ok(());
    };
    let client = containerd::Client::connect(&containerd.socket, &containerd.namespace)?;
    collect(&volumes, &client, jobs)
}

pub(crate) fn started(id: &str) -> Option<SystemTime> {
    runtime::minted(id).and_then(|since| SystemTime::UNIX_EPOCH.checked_add(since))
}

// Serializes prunes via `PRUNING`, locks `jobs`, re-checks disk pressure, and evicts unheld LRU
// containerd images.
fn collect(volumes: &Volumes, client: &containerd::Client, jobs: &Path) -> Result<(), String> {
    let runs = PathBuf::from(crate::default_runs()?);
    let last_used = last_used(volumes.home(), &runs)?;
    let path = jobs.join(PRUNING);
    let pruning = (OpenOptions::new().write(true).create(true).truncate(false))
        .mode(0o600)
        .open(&path)
        .context(path.display())?;
    pruning.lock().context(path.display())?;
    let locked = lock_jobs(jobs)?;
    let held = held(jobs, &runs)?;
    let last_used = |image: &Image| last_used.get(image).cloned();
    let collected = engine::prune::collect(client, || volumes.engine_disk(), last_used, &held)?;
    drop(locked);
    if let engine::prune::Collected::Pruned { removed } = collected {
        if removed == 0 {
            say(format_args!(
                "the volume is more than {HIGH_PERCENT}% used: no unheld cached image could be \
                 pruned"
            ));
        } else {
            say(format_args!(
                "the volume is more than {HIGH_PERCENT}% used: the prune removed {}, least \
                 recently used first",
                crate::counted(removed, "image")
            ));
        }
    }
    Ok(())
}

fn jobs_named(jobs: &Path) -> String {
    format!("locking {} failed", jobs.display())
}

/// Holds a local controller job's tags and built image digests so local image pruning spares them.
pub(crate) struct LocalHold {
    jobs: PathBuf,
    sent: PathBuf,
    seen_tags: BTreeSet<String>,
}

impl LocalHold {
    pub(crate) fn start(id: &RunTag) -> Result<Self, String> {
        let jobs = jobs()?;
        let sent = jobs.join(id.as_str());
        Ok(Self {
            jobs,
            sent,
            seen_tags: BTreeSet::new(),
        })
    }

    pub(crate) fn hold_images<'a>(
        &self,
        images: impl Iterator<Item = &'a Image>,
    ) -> Result<(), String> {
        self.held(images.map(Image::as_str))
    }

    fn held<'n>(&self, named: impl Iterator<Item = &'n str>) -> Result<(), String> {
        let mut lines = String::new();
        for named in named {
            lines.push_str(named);
            lines.push('\n');
        }
        if lines.is_empty() {
            return Ok(());
        }
        let jobs = open_jobs(&self.jobs)?;
        jobs.lock_shared().context(jobs_named(&self.jobs))?;
        let path = self.sent.join(HELD);
        // As private as what the client sent beside it.
        let held = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path);
        let written = held.and_then(|mut held| held.write_all(lines.as_bytes()));
        written.context(path.display())
    }
}

impl engine::Hold for LocalHold {
    fn hold(&mut self, tag: &str) -> Result<(), String> {
        if !self.seen_tags.insert(tag.to_owned()) {
            return Ok(());
        }
        self.held([tag].into_iter())
    }
}

// Maps each image to the newest job ID whose `ir.json` references it.
fn last_used(home: &Path, runs: &Path) -> Result<BTreeMap<Image, String>, String> {
    let mut last_used = BTreeMap::new();
    for id in ids(&home.join(JOBS))? {
        let ir = runs.join(&id).join("ir.json");
        for image in images(&ir)? {
            last_used.insert(image, id.clone());
        }
    }
    Ok(last_used)
}

fn images(path: &Path) -> Result<Vec<Image>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let ir: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("{} isn't JSON: {error}", path.display()))?;
    let roles = ir["roles"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let named = roles.iter().filter_map(|role| role["image"].as_str());
    Ok(named
        .filter_map(|image| Image::try_from(image.to_owned()).ok())
        .collect())
}
