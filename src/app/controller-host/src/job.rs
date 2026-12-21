use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use aws_host::JOB;
use config::ClientPartKind;
use controller_protocol::link;
use controller_protocol::manifest::{Kind, Manifest};
use engine::prune::{HIGH_PERCENT, Held};
use host::settings::{self, Drain, Envelopes, Host, Sent, Settings, Taken, drained};
use jobs::{OWN, UNIT_PREFIX};
use provider::RunTag;
use schema::ir::{Image, Sha256Digest};
use schema::words::counted;
use stdx::Context as _;
use voice::say;
use workspace::Workspace;

use self::store::{INCOMING, MANIFESTS};

mod installs;
mod records;
mod release;
mod start;
pub mod store;
mod volumes;

pub use records::mark_copied;
pub use start::start;
pub use volumes::{EngineMount, Volumes};

const TREES: &str = "trees";

// Each job prunes its own store. An unreadable manifest would pin every blob.
pub const STORE: &str = "store/2";

pub fn unit_name(id: &RunTag) -> String {
    format!("{UNIT_PREFIX}{}", id.as_str())
}

const OPERATOR_ARGS: &str = "operator-args.json";

pub fn operator_args(id: &RunTag) -> Result<Vec<String>, String> {
    let path = jobs::tmpfs()?.join(id.as_str()).join(OPERATOR_ARGS);
    let bytes = fs::read(&path).context(path.display())?;
    serde_json::from_slice(&bytes).context(path.display())
}

const SENT_CONFIG: &str = "config.toml";

fn credentials_file(kind: ClientPartKind) -> String {
    format!("{}.credentials", kind.name())
}

const HELD: &str = "held";

pub struct DrainStatus {
    named: String,
    envelopes: Envelopes,
    pub drain: Result<Option<Drain>, String>,
}

const DRAIN_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

pub fn drain_status(call: &'static aws::Call) -> Option<DrainStatus> {
    let target = crate::host::target().ok()?;
    let source = target.settings();
    let value = source.read_within(call, DRAIN_CHECK_TIMEOUT).ok()?;
    let named = format!("the controller's settings, {source},");
    let mut tables = settings::tables(&value, &named).ok()?;
    let envelopes = target.envelopes();
    let taken = settings::take(&mut tables, &named, envelopes);
    Some(DrainStatus {
        named,
        envelopes,
        drain: taken.map(|taken| taken.drain),
    })
}

pub fn staging_dir(home: &Path) -> Result<Option<PathBuf>, String> {
    Ok(Volumes::discover(home)?.staging_dir().map(Path::to_owned))
}

pub struct Prepared {
    pub config: String,
    pub controller: config::controller::Name,
}

pub fn prepare(id: &RunTag, tree: &Sha256Digest) -> Result<Prepared, String> {
    let home = workspace::home("run the job as the controller's user")?;
    let working = std::env::current_dir().context("finding the job's working directory failed")?;
    materialize(&home, id, tree, &working)?;
    let jobs = jobs::tmpfs()?;
    let sent = jobs.join(id.as_str());
    let dir = home.join(jobs::JOBS).join(id.as_str());
    fs::create_dir_all(&dir).context(dir.display())?;
    point(&dir.join(OWN), &dir.join(format!(".{OWN}")))?;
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
    Ok(Prepared { config, controller })
}

fn materialize(home: &Path, id: &RunTag, tree: &Sha256Digest, dir: &Path) -> Result<(), String> {
    let store = home.join(STORE);
    let path = store.join(MANIFESTS).join(tree.hex());
    let manifest = fs::read(&path).context(path.display())?;
    let manifest = Manifest::parse(&manifest).context(path.display())?;
    let trees = home.join(TREES);
    let above = dir.parent().and_then(Path::parent).map(fs::canonicalize);
    let own = dir.file_name() == Some(OsStr::new(id.as_str()))
        && matches!((fs::canonicalize(&trees), above), (Ok(trees), Some(Ok(above))) if trees == above);
    if !own && !manifest.0.is_empty() {
        return Err(format!(
            "the job's working directory, {}, isn't its tree, {}/<project>/{id}, which its \
             start makes: run the job there, as its unit does",
            dir.display(),
            trees.display(),
            id = id.as_str()
        ));
    }
    for (path, kind) in &manifest.0 {
        let to = dir.join(path.as_str());
        match kind {
            Kind::Directory => fs::create_dir_all(&to).context(to.display())?,
            Kind::File(blob) => {
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent).context(parent.display())?;
                }
                let from = if blob.executable {
                    executable(&store, &blob.digest)?
                } else {
                    store.join(blob.digest.hex())
                };
                fs::hard_link(from, &to).context(to.display())?;
            }
        }
    }
    Ok(())
}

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

fn held(jobs: &Path, runs: &Path) -> Result<Held, String> {
    let mut held = Held::default();
    for id in jobs::ids(jobs)? {
        let job = jobs.join(&id);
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

fn open_jobs(jobs: &Path) -> Result<File, String> {
    File::open(jobs).context(jobs.display())
}

fn lock_jobs(jobs: &Path) -> Result<File, String> {
    let file = open_jobs(jobs)?;
    file.lock().context(jobs_named(jobs))?;
    Ok(file)
}

const PRUNING: &str = ".pruning";

fn point(link: &Path, staged: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().context("finding this `pumpkin`'s executable failed")?;
    symlink(&exe, staged).context(staged.display())?;
    fs::rename(staged, link).context(link.display())
}

fn assemble(
    target: &crate::Target,
    sent: &Path,
) -> Result<(String, config::controller::Name), String> {
    let settings = target.settings();
    let value = settings.read(&JOB.settings)?;
    let named = format!("the controller's settings, {settings},");
    let mut tables = settings::tables(&value, &named)?;
    let Taken { envelope, drain } = settings::take(&mut tables, &named, target.envelopes())?;
    if let Some(drain) = drain {
        return Err(drained(&named, &drain));
    }
    let private = target.private_ipv4()?;
    let config = sent.join(SENT_CONFIG);
    let text = match fs::read_to_string(&config) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", config.display())),
    };
    let config::Sent {
        controller,
        mut upstreams,
        parts,
    } = toml::from_str(&text).map_err(|error| {
        let error = error.to_string();
        format!(
            "what the run sent, {SENT_CONFIG}, is refused: {}",
            error.trim_end()
        )
    })?;
    let credentials = (parts.kinds())
        .map(|kind| (kind, sent.join(credentials_file(kind))))
        .collect();
    upstreams.keys_in(sent);
    let assembled = settings::configuration(
        Settings {
            tables,
            named: &named,
            envelope,
        },
        Host {
            private,
            public_ipv4: target.public_ipv4(),
        },
        Sent {
            parts,
            credentials,
            upstreams,
        },
    )?;
    Ok((assembled, controller))
}

fn prune(home: &Path, config: &Path, jobs: &Path) -> Result<(), String> {
    let runs = PathBuf::from(Workspace::find()?.runs_utf8()?);
    let now = SystemTime::now();
    for project in fs::read_dir(home.join(TREES)).into_iter().flatten() {
        let project = project.context("listing the trees failed")?.path();
        for id in jobs::ids(&project)? {
            if retention::jobs::expired(link::started(&id), now) {
                let tree = project.join(id);
                fs::remove_dir_all(&tree).context(tree.display())?;
            }
        }
    }
    if let Err(error) = installs::collect(home, jobs) {
        say(format_args!("pruning the installs failed: {error}"));
    }
    if let Err(error) = embedded::prune() {
        say(format_args!("pruning the extracted files failed: {error}"));
    }
    store::collect(&home.join(STORE))?;
    let mut observed = Vec::new();
    let expired = |id: &String| retention::jobs::expired(link::started(id), now);
    let ids = jobs::ids(&home.join(jobs::JOBS))?;
    for id in ids.into_iter().filter(expired) {
        let record = runs.join(&id);
        let recorded = record.try_exists().context(record.display())?;
        observed.push(retention::jobs::Job {
            started: link::started(&id),
            id,
            recorded,
        });
    }
    for job in retention::jobs::removed(&observed, now) {
        let dir = home.join(jobs::JOBS).join(&job.id);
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

fn collect(volumes: &Volumes, client: &containerd::Client, jobs: &Path) -> Result<(), String> {
    let runs = PathBuf::from(Workspace::find()?.runs_utf8()?);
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
                counted(removed, "image")
            ));
        }
    }
    Ok(())
}

fn jobs_named(jobs: &Path) -> String {
    format!("locking {} failed", jobs.display())
}

pub struct LocalHold {
    jobs: PathBuf,
    sent: PathBuf,
    seen_tags: BTreeSet<String>,
}

impl LocalHold {
    pub fn start(id: &RunTag) -> Result<Self, String> {
        let jobs = jobs::tmpfs()?;
        let sent = jobs.join(id.as_str());
        Ok(Self {
            jobs,
            sent,
            seen_tags: BTreeSet::new(),
        })
    }

    pub fn hold_images<'a>(&self, images: impl Iterator<Item = &'a Image>) -> Result<(), String> {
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

fn last_used(home: &Path, runs: &Path) -> Result<BTreeMap<Image, String>, String> {
    let mut last_used = BTreeMap::new();
    for id in jobs::ids(&home.join(jobs::JOBS))? {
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
    let roles = ir["roles"].as_array().map_or_default(Vec::as_slice);
    let named = roles.iter().filter_map(|role| role["image"].as_str());
    Ok(named
        .filter_map(|image| Image::try_from(image.to_owned()).ok())
        .collect())
}
