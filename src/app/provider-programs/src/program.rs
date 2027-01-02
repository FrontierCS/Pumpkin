use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, SystemTime};

use embedded::Embedded;
use process::{Bound, Environment, Failure, Run};
use provider::{CompanionImage, Each, Found, ImageRef, SandboxId, Tell, UnixTime, Unusable};
use provider_calls::{Call, Checked, Create, Delete, Deleted, Session, VERSION};
use schema::ir::{CompanionName, Name, Sha256Digest, User};
use schema::sandbox::SANDBOXD_PATH;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use stdx::{Context as _, Deadline, unpoisoned};

use crate::said::{self, Said, Telling, plain};
use crate::{SandboxClass, containers};

pub type Settings = Map<String, Value>;

/// What a run records of its provider, by which a reap reaches the sandboxes, whatever the
/// configuration says then.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Recorded {
    pub name: String,
    /// Of the copy that the run keeps.
    pub sha256: Sha256Digest,
    pub environment: BTreeSet<String>,
    pub settings: Settings,
    /// The path of each file that the program reads, by the setting that tells it.
    pub files: BTreeMap<Name, PathBuf>,
}

pub struct Program {
    path: PathBuf,
    recorded: Recorded,
}

/// The program, as the configuration names it.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum Executable {
    Held(Embedded),
    Path(PathBuf),
    Fetched {
        address: String,
        sha256: Sha256Digest,
    },
}

impl TryFrom<String> for Executable {
    type Error = String;

    fn try_from(named: String) -> Result<Self, String> {
        let file = |program: &str| {
            if program.ends_with('/') || Path::new(program).file_name().is_none() {
                return Err(format!(
                    "`{program}` names a directory: name the program in it"
                ));
            }
            Ok(program.to_owned())
        };
        if named.starts_with("https://") {
            let fetched = named.split_once(' ').and_then(|(address, sha256)| {
                let sha256 = Sha256Digest::from_hex(sha256)?;
                Some((address, sha256))
            });
            let (address, sha256) = fetched.ok_or_else(|| {
                format!(
                    "`{named}` names no SHA-256: give 64 lowercase hexadecimal digits after the \
                     program's address and a space"
                )
            })?;
            let address = file(address)?;
            return Ok(Self::Fetched { address, sha256 });
        }
        if named.contains('/') && !named.contains("://") {
            return Ok(Self::Path(file(&named)?.into()));
        }
        let held = embedded::programs().find(|held| held.name() == named);
        held.map(Self::Held).ok_or_else(|| {
            let held: Vec<_> = embedded::programs().map(Embedded::name).collect();
            format!(
                "Pumpkin holds no program `{named}`: name one of `{}`, or give a path with a `/`, such \
                 as `./{named}`, or `https://<address> <SHA-256>`",
                held.join("`, `")
            )
        })
    }
}

impl From<Executable> for String {
    fn from(executable: Executable) -> Self {
        match executable {
            Executable::Held(held) => held.name().to_owned(),
            Executable::Path(path) => path.to_string_lossy().into_owned(),
            Executable::Fetched { address, sha256 } => format!("{address} {}", sha256.hex()),
        }
    }
}

/// The containers of a role, by whom they run as.
pub struct Users {
    pub main: User,
    pub companions: Vec<(CompanionName, User)>,
}

pub type Used<'a> = (&'a Name, &'a SandboxClass, &'a Users);

#[derive(Clone, Copy)]
pub enum Patience {
    Once,
    Minutes,
}

pub const GRACE: Duration = Duration::from_secs(10);

pub const OVERDUE: Duration = Duration::from_secs(2);

const DELETE_WITHIN: Duration = Duration::from_mins(10);
const PATIENCE: Duration = Duration::from_mins(5);
const BETWEEN_DELETES: Duration = Duration::from_secs(5);
const DELETES_AT_ONCE: usize = 16;

const WRITING: &str = "writing a program's request";

const NONE: &str = "pumpkin.none";

const FETCH_WITHIN: Duration = Duration::from_mins(5);

const CHECK_WITHIN: Duration = Duration::from_mins(1);

const CURL: Environment = Environment::Only(&[
    "ALL_PROXY",
    "CURL_CA_BUNDLE",
    "HTTPS_PROXY",
    "NO_PROXY",
    "PATH",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "all_proxy",
    "https_proxy",
    "no_proxy",
]);

fn failures(asked: Vec<thread::ScopedJoinHandle<'_, Result<(), String>>>) -> Vec<String> {
    let went = asked.into_iter().map(thread::ScopedJoinHandle::join);
    let went = went.map(|it| it.unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
    went.filter_map(Result::err).collect()
}

fn fetched(address: &str, beside: &Path) -> Result<Vec<u8>, String> {
    let to = tempfile::NamedTempFile::new_in(beside).context(beside.display())?;
    let mut curl = process::command("curl", CURL);
    curl.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
    ]);
    curl.arg("--output").arg(to.path()).arg(address);
    let how = Run::new(Bound::Within(FETCH_WITHIN)).interruptible();
    let output = process::run(&mut curl, how);
    output.map_err(|failure| format!("fetching {address} failed: {failure}"))?;
    fs::read(to.path()).context(to.path().display())
}

impl Executable {
    pub fn name(&self) -> String {
        let named = match self {
            Self::Held(held) => Path::new(held.name()),
            Self::Path(path) => path,
            // A signed link's signature is in its query.
            Self::Fetched { address, .. } => {
                Path::new(address.split('?').next().unwrap_or(address))
            }
        };
        let name = named.file_name().unwrap_or(named.as_os_str());
        name.to_string_lossy().into_owned()
    }

    pub fn path(&mut self) -> Option<&mut PathBuf> {
        match self {
            Self::Path(path) => Some(path),
            Self::Held(_) | Self::Fetched { .. } => None,
        }
    }

    /// Copies it into `programs`, by its SHA-256, which this returns. A run goes on with the copy,
    /// whatever becomes of the program that it was started with.
    pub fn kept(&self, programs: &Path) -> Result<Sha256Digest, String> {
        let kept = |sha256: &Sha256Digest| programs.join(sha256.hex());
        let read = |path: &Path| fs::read(path).context(path.display());
        let bytes = match self {
            Self::Held(held) => read(&embedded::path(*held)?)?,
            Self::Path(path) => read(path)?,
            Self::Fetched { sha256, .. } if kept(sha256).exists() => read(&kept(sha256))?,
            Self::Fetched { address, .. } => fetched(address, programs)?,
        };
        let (found, _) = stdx::sha256::read(&*bytes).context(self.name())?;
        let found = Sha256Digest::from(found);
        if let Self::Fetched { address, sha256 } = self
            && found != *sha256
        {
            return Err(format!(
                "{address} holds the SHA-256 {}, and not {}: give the address of the program that \
                 you checked, or check this one",
                found.hex(),
                sha256.hex()
            ));
        }
        let copy = kept(&found);
        if !stdx::whole::converge(&copy, &bytes, 0o555)? {
            // A prune goes by its time until the run's record names it.
            let renewed = File::open(&copy).and_then(|it| it.set_modified(SystemTime::now()));
            renewed.context(copy.display())?;
        }
        Ok(found)
    }
}

impl Recorded {
    /// The program, by the copy that its run kept in `programs`.
    pub fn program(self, programs: &Path) -> Result<Program, Unusable> {
        let path = programs.join(self.sha256.hex());
        if !path.exists() {
            return Err(Unusable::Refused(format!(
                "the run's copy of `{}`, {}, is gone: put it back there",
                self.name,
                path.display()
            )));
        }
        let gone = self.files.iter().find(|(_, path)| !path.exists());
        if let Some((setting, path)) = gone {
            return Err(Unusable::Unreached(format!(
                "`{}` reads its `{setting}` from {}, and no such file is there: have the provider's \
                 `files` name one that is",
                self.name,
                path.display()
            )));
        }
        Ok(Program {
            path,
            recorded: self,
        })
    }

    /// What the program is told for each call: the settings, and the path of each file.
    fn settings(&self) -> Settings {
        let mut settings = self.settings.clone();
        for (setting, path) in &self.files {
            settings.insert(setting.to_string(), path.to_string_lossy().into());
        }
        settings
    }
}

impl Program {
    #[expect(
        clippy::disallowed_methods,
        reason = "the configuration names the variables that a cloud's own tools take from a person"
    )]
    fn given_environment(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = process::command(program, Environment::Only(&["HOME", "PATH"]));
        let given = self.recorded.environment.iter();
        command.envs(given.filter_map(|name| Some((name, std::env::var_os(name)?))));
        command
    }

    fn command(&self, args: [String; 2]) -> Command {
        let mut command = self.given_environment(&self.path);
        command.args(args);
        command
    }

    pub fn check(
        &self,
        classes: &[Used<'_>],
        image: &ImageRef,
        until: UnixTime,
    ) -> Result<(), String> {
        let name = &self.recorded.name;
        let now = UnixTime::of(SystemTime::now())?;
        let would_do = |&(class_name, class, users): &Used<'_>| {
            let by = now.saturating_add(Duration::from_secs(class.startup_seconds.get()));
            let companions = users.companions.iter().map(|(name, user)| CompanionImage {
                name: name.clone(),
                image: image.clone(),
                user: *user,
            });
            let companions: Vec<_> = companions.collect();
            let check = Call::Check(Create {
                settings: &self.settings_for(class),
                id: NONE.to_owned(),
                containers: containers(
                    (image, users.main, &companions),
                    (by, until),
                    (false, false),
                ),
                cpu_millis: class.cpu_millis.get(),
                memory_bytes: class.memory_bytes.get(),
                until_unix_seconds: until.since_epoch().as_secs(),
            });
            let answer = self.checked(check.args().context(WRITING)?);
            self.is_for_this_version(&answer.context(format_args!("class `{class_name}`"))?)
        };
        let mut would_do = thread::scope(|scope| {
            let asked = classes.iter().map(|class| scope.spawn(|| would_do(class)));
            failures(asked.collect())
        });
        // The same version is wrong for each class.
        would_do.dedup();
        let answered = if would_do.is_empty() {
            self.finds_none()
        } else {
            Err(would_do.join("; "))
        };
        if stdx::signal::caught().is_some() {
            return Err(format!(
                "the run was interrupted before `{name}` had answered"
            ));
        }
        answered
    }

    // As a CNI plugin says by its `VERSION` which versions it was written for:
    // https://github.com/containernetworking/cni/blob/42e11794c073c4a7f3db324a33d266bdd0344e58/SPEC.md#version-probe-plugin-version-support
    fn is_for_this_version(&self, answer: &[u8]) -> Result<(), String> {
        let name = &self.recorded.name;
        match serde_json::from_slice(answer) {
            Ok(Checked { version: VERSION }) => Ok(()),
            Ok(Checked { version }) => Err(format!(
                "`{name}` was written for version {version} of the calls, and this `pumpkin` makes \
                 those of version {VERSION}: use the `pumpkin` or the `{name}` that goes with the other"
            )),
            Err(_) => Err(format!(
                "`{name}` didn't say for which version of the calls it was written: bring it in step \
                 with `docs/provider-programs.md`, and have its check print `{{\"version\": {VERSION}}}`"
            )),
        }
    }

    /// Not for a session or a delete, which a reap asks for without knowing the class.
    pub fn settings_for(&self, class: &SandboxClass) -> Settings {
        let mut settings = self.recorded.settings();
        settings.extend(class.settings.clone());
        settings
    }

    fn finds_none(&self) -> Result<(), String> {
        match self.found(&self.checked(self.deletion(NONE)?)?)? {
            Found::Something(state) => Err(format!(
                "`{}` found something, {state}, of a sandbox that never was: let its delete look for \
                 the id that it is given alone",
                self.recorded.name
            )),
            Found::Nothing | Found::Unsaid => Ok(()),
        }
    }

    pub fn reached(self) -> Result<Self, Unusable> {
        self.finds_none().map_err(Unusable::Unreached)?;
        Ok(self)
    }

    pub fn create(
        &self,
        create: Create<&Settings>,
        by: UnixTime,
        interrupted: &dyn Fn() -> bool,
        tell: &dyn Fn(&str),
    ) -> Result<(), String> {
        let by = Deadline::at_unix(by.since_epoch());
        let request = Call::Create(create).args().context(WRITING)?;
        // `timeout` ends the create even if this process has died, as a reap counts on.
        let within = by.remaining().unwrap_or_default() + OVERDUE;
        let mut command = self.given_environment("timeout");
        command.arg(format!("--kill-after={}", GRACE.as_secs()));
        command.arg(within.as_secs().to_string());
        command.arg(&self.path).args(request);
        let (null, piped) = (Stdio::null, Stdio::piped);
        let mut program = process::spawn_group(&mut command, null(), null(), piped())?;
        let Some(stderr) = program.stderr.take() else {
            unreachable!("a child has the standard error that it was started with")
        };
        let said = Said::by(stderr)?;
        let name = &self.recorded.name;
        let telling = Telling::to(tell);
        loop {
            if let Some(status) = program.try_wait().context("waiting for a program")? {
                if status.success() {
                    return Ok(());
                }
                let why = match said.whole(Duration::from_secs(1)) {
                    why if why.is_empty() => format!("it ended with {status}, and said nothing"),
                    why => why,
                };
                return Err(format!("`{name}` made no sandbox: {why}"));
            }
            let Some(left) = by.remaining().filter(|_| !interrupted()) else {
                break;
            };
            telling.look(|| said.text());
            thread::sleep(left.min(Duration::from_millis(10)));
        }
        let when = if by.remaining().is_none() {
            "by its deadline"
        } else {
            "before the run was interrupted"
        };
        process::terminate_groups(&mut [&mut program], GRACE);
        let last = said::last_words(&said.text());
        Err(format!("`{name}` hadn't ended its create {when}, {last}"))
    }

    pub fn session(&self, id: &str, name: &str) -> Result<(UnixStream, Child, Said), String> {
        let call = Call::Session(Session {
            settings: &self.recorded.settings(),
            id: id.to_owned(),
            container: name.to_owned(),
            command: [SANDBOXD_PATH, "stdio"].map(str::to_owned).into(),
        });
        let mut command = self.command(call.args().context(WRITING)?);
        let failed = "connecting a session's program";
        let (ours, theirs) = UnixStream::pair().context(failed)?;
        let input = OwnedFd::from(theirs.try_clone().context(failed)?);
        let output = OwnedFd::from(theirs);
        let mut program =
            process::spawn_group(&mut command, input.into(), output.into(), Stdio::piped())?;
        let Some(stderr) = program.stderr.take() else {
            unreachable!("a child has the standard error that it was started with")
        };
        Ok((ours, program, Said::by(stderr)?))
    }

    fn answer(
        &self,
        request: [String; 2],
        how: Run<'_>,
        tell: &dyn Fn(&str),
    ) -> Result<Vec<u8>, String> {
        let mut command = self.command(request);
        let (telling, said) = (Telling::to(tell), RefCell::default());
        let watched = |written: &[u8]| {
            said.replace(said::end(written));
            telling.look(|| said.borrow().clone());
        };
        let output = process::run(
            &mut command,
            how.named(&self.recorded.name).watched(&watched),
        );
        let output = output.map_err(|failure| match failure {
            Failure::Unended { started: true, .. } => {
                let last = said::last_words(&said.borrow());
                format!("{}, {last}", failure.unadvised())
            }
            failure => failure.to_string(),
        });
        Ok(output?.stdout)
    }

    fn checked(&self, request: [String; 2]) -> Result<Vec<u8>, String> {
        let how = Run::new(Bound::Within(CHECK_WITHIN)).interruptible();
        self.answer(request, how, &|_| {})
    }

    fn deletion(&self, id: &str) -> Result<[String; 2], String> {
        let call = Call::Delete(Delete {
            settings: &self.recorded.settings(),
            id: id.to_owned(),
        });
        call.args().context(WRITING)
    }

    fn found(&self, answer: &[u8]) -> Result<Found, String> {
        let answer = serde_json::from_slice::<Deleted>(answer);
        let Deleted { found } = answer.context(format_args!(
            "`{}` didn't answer whether it found the sandbox",
            self.recorded.name
        ))?;
        Ok(found.map_or(Found::Nothing, |state| Found::Something(plain(&state))))
    }

    pub fn delete_all(
        &self,
        ids: &[SandboxId],
        patience: Patience,
        tell: &Tell<'_>,
        each: &mut Each<'_>,
    ) {
        let until = Deadline::after(match patience {
            Patience::Once => Duration::ZERO,
            Patience::Minutes => PATIENCE,
        });
        let one = |id: &SandboxId| {
            let tell = |said: &str| tell(id, said);
            let how = Run::new(Bound::Within(DELETE_WITHIN));
            let request = self.deletion(id.as_str())?;
            self.found(&self.answer(request, how, &tell)?)
        };
        let left: VecDeque<_> = ids.iter().map(|id| (id, false)).collect();
        let left = &Mutex::new(left);
        let next = || unpoisoned(left.lock()).pop_front();
        let work = |settled: mpsc::Sender<_>| {
            while let Some((id, failed)) = next() {
                let went = match one(id) {
                    Err(why) if until.remaining().is_some() => {
                        if !failed {
                            tell(id, &why);
                        }
                        thread::sleep(BETWEEN_DELETES);
                        // Behind the others, so that it holds none of them up.
                        unpoisoned(left.lock()).push_back((id, true));
                        continue;
                    }
                    // The one that failed may have done it.
                    Ok(Found::Nothing) if failed => Ok(Found::Unsaid),
                    went => went,
                };
                let _ = settled.send((id, went));
            }
        };
        thread::scope(|scope| {
            let (settled, went) = mpsc::channel();
            for _ in 0..ids.len().min(DELETES_AT_ONCE) {
                let settled = settled.clone();
                scope.spawn(|| work(settled));
            }
            drop(settled);
            for (id, went) in went {
                each(id, went);
            }
        });
    }
}
