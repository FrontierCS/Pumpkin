use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, mem, thread};

use controller_link::retry::{self, AGAIN, Attempt};
use controller_link::stream::Unanswered;
use controller_protocol::link::{self, Request};
use controller_protocol::manifest;
use process::{Bound, Failure, Run};
use schema::ir::Sha256Digest;
use stdx::terminal::Text;
use stdx::{Context as _, Deadline};
use voice::{advise, say};

use super::{CONNECT_TIMEOUT, Reached, SHORT_TIMEOUT, when};
use crate::link::Link;
use crate::said::{SSH_FAILED, Said};

// Its machine may have to stop before it can start again, or be one that an update replaces.
const COMING: Duration = Duration::from_mins(5);

const ANSWERING: Duration = Duration::from_mins(3);

pub struct Build {
    pumpkin: PathBuf,
    pub digest: Sha256Digest,
}

impl Build {
    pub fn of_this(expected: &str) -> Result<Self, String> {
        let pumpkin = workspace::exe(expected)?;
        let (digest, _) = manifest::file_sha256(&pumpkin)?;
        Ok(Self { pumpkin, digest })
    }
}

pub enum Unlinked {
    Cut(String),
    Failed(String),
}

impl From<String> for Unlinked {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

pub struct Linked {
    link: Link,
}

pub enum Held {
    Unopened,
    Open(Linked),
    Lost,
}

impl Linked {
    pub fn open(reached: &Reached, build: &Build) -> Result<Self, Unlinked> {
        let key = &build.digest;
        if let Some(linked) = Self::connect(reached, key)? {
            return Ok(linked);
        }
        install(reached, build)?;
        Self::connect(reached, key)?.ok_or_else(|| {
            Unlinked::Failed(format!(
                "controller `{}` has no serve of this pumpkin though it was just installed \
                 there, in `~/{}/bin`: see that its user may run it, and run the command again",
                reached.name,
                link::install(key),
            ))
        })
    }
    pub fn ask<R: Request>(
        &mut self,
        reached: &Reached,
        request: R,
    ) -> Result<Result<R::Answer, String>, Unlinked> {
        self.ask_with_body(reached, request, &[])
    }

    pub fn ask_with_body<R: Request>(
        &mut self,
        reached: &Reached,
        request: R,
        body: &[u8],
    ) -> Result<Result<R::Answer, String>, Unlinked> {
        self.stream(reached, |link| {
            link.send(&request.ask(), body)?;
            link.answer::<R>()
        })
    }

    pub fn stream<T>(
        &mut self,
        reached: &Reached,
        read: impl FnOnce(&mut Link) -> Result<T, Unanswered>,
    ) -> Result<T, Unlinked> {
        read(&mut self.link).map_err(|error| unlinked(reached, &mut self.link, error))
    }

    fn connect(reached: &Reached, key: &Sha256Digest) -> Result<Option<Self>, Unlinked> {
        let ssh = reached.ssh(&[], &link::command(key));
        let mut link = Link::start(ssh).map_err(|error| failed(reached, &error))?;
        match link.hello() {
            Ok(true) => Ok(Some(Self { link })),
            Ok(false) => Ok(None),
            Err(error) => {
                let said = link.said(&error);
                Err(match unanswered(reached, &said, error) {
                    Unlinked::Cut(why) => reached.unheard(why, said.status),
                    failed @ Unlinked::Failed(_) => failed,
                })
            }
        }
    }
}

impl Reached {
    fn unheard(&self, why: String, status: Option<i32>) -> Unlinked {
        match status {
            Some(SSH_FAILED) if !self.configured() => Unlinked::Failed(why),
            None | Some(0 | SSH_FAILED) => Unlinked::Cut(why),
            // The command there failed, so the machine is on, and there is nothing to wait for.
            Some(_) => Unlinked::Failed(format!(
                "{why}, though `ssh` logged in there: see that `{}` names the controller's user, as \
                 its admin gives it",
                self.address
            )),
        }
    }

    /// Whether `ssh` can read its configuration. It connects to nothing, and looks up no name, as
    /// that would fail without a network too.
    fn configured(&self) -> bool {
        let offline = ["-o", "CanonicalizeHostname=no", "-o", "ProxyCommand=true"];
        let mut asked = self.ssh(&[&offline[..], &["-G"]].concat(), "true");
        let asked = process::run(&mut asked, Run::new(Bound::Within(CONNECT_TIMEOUT)));
        !matches!(asked, Err(Failure::Exited { .. }))
    }

    /// A `start` that fails twice ends it, as only a person can mend an expired login.
    pub fn opening(&self, build: &Build) -> Result<Linked, String> {
        let within = if self.start.is_some() {
            COMING
        } else {
            ANSWERING
        };
        let mut failed = false;
        let opened = self.opened(build, within, |failure| match failure {
            Failure::Exited { output, .. } if output.status.code() == Some(127) => true,
            Failure::Exited { .. } => mem::replace(&mut failed, true),
            Failure::Unstarted { .. } | Failure::Unwatched { .. } | Failure::Unended { .. } => true,
        });
        opened.map_err(|unopened| match unopened {
            Unlinked::Cut(said) => format!(
                "{said}: ask the controller's admin whether it runs and admits this machine's \
                 address, and whether the configuration should name another `address` than {}",
                self.address
            ),
            Unlinked::Failed(error) => error,
        })
    }

    /// A `start` that fails doesn't end it, as what cut the link may hold up `start` too.
    fn reopening(&self, build: &Build) -> Result<Linked, String> {
        let opened = self.opened(build, COMING, |_| false);
        opened.map_err(|unopened| match unopened {
            Unlinked::Cut(said) => run_again(&said),
            Unlinked::Failed(error) => error,
        })
    }

    fn opened(
        &self,
        build: &Build,
        within: Duration,
        mut ends: impl FnMut(&Failure) -> bool,
    ) -> Result<Linked, Unlinked> {
        let mut said = match Linked::open(self, build) {
            Err(Unlinked::Cut(said)) => said,
            opened => return opened,
        };
        let (since, by) = (Instant::now(), Deadline::after(within));
        let name = &self.name;
        let within = progress::span(within);
        if self.start.is_some() {
            say(format_args!(
                "{said}, as when it is off or shutting down: running its `start`, and waiting for it \
                 for {within} at most"
            ));
        } else {
            say(format_args!("{said}: waiting for it for {within} at most"));
        }
        let mut last = String::new();
        let mut pause_seconds = 0;
        loop {
            if let Some(start) = &self.start {
                // Each time, as a machine that is shutting down may count as one that runs.
                let found = match super::start(start) {
                    Ok(found) if found.is_empty() => found,
                    Ok(found) => format!("its `start` says: {found}"),
                    Err(failure) if ends(&failure) => {
                        let why = match failure {
                            Failure::Unended { .. } => {
                                ": run it in a terminal, to see what it waits for"
                            }
                            Failure::Unstarted { .. }
                            | Failure::Unwatched { .. }
                            | Failure::Exited { .. } => "",
                        };
                        return Err(Unlinked::Failed(format!("{said}, and its {failure}{why}")));
                    }
                    Err(failure) => format!("its {failure}"),
                };
                if !found.is_empty() && found != last {
                    say(&found);
                    last = found;
                }
            }
            thread::sleep(Duration::from_secs(pause_seconds));
            pause_seconds = (2 * pause_seconds + 1).min(30);
            match Linked::open(self, build) {
                Ok(linked) => {
                    let after = progress::span(since.elapsed());
                    say(format_args!("controller `{name}` answers, after {after}"));
                    return Ok(linked);
                }
                Err(Unlinked::Cut(cut)) if by.remaining().is_some() => said = cut,
                unopened => return unopened,
            }
        }
    }

    pub fn left_off(&self, said: &str, to: &str, starting: &str) {
        say(format_args!(
            "{said}: it may be off, as when no run is live, or out of this machine's reach: only \
             the runs copied here are read"
        ));
        match &self.start {
            Some(_) => advise(&format!("start it and {to}"), starting),
            None => say(format_args!("to {to}, ask its admin to start it")),
        }
    }

    fn attempt<T>(
        &mut self,
        build: &Build,
        ask: impl FnOnce(&Self, &mut Linked) -> Result<T, Unlinked>,
    ) -> Result<Attempt<T>, String> {
        let mut linked = match mem::replace(&mut self.held, Held::Lost) {
            Held::Unopened => self.opening(build)?,
            Held::Open(linked) => linked,
            Held::Lost => self.reopening(build)?,
        };
        match ask(self, &mut linked) {
            Ok(answer) => {
                self.held = Held::Open(linked);
                Ok(Attempt::Done(answer))
            }
            Err(Unlinked::Cut(said)) => Ok(Attempt::Cut(said)),
            Err(Unlinked::Failed(error)) => Err(error),
        }
    }

    pub fn asked<T>(
        &mut self,
        build: &Build,
        what: &str,
        mut ask: impl FnMut(&Self, &mut Linked) -> Result<T, Unlinked>,
    ) -> Result<T, String> {
        self.carrying_on(build, what, |reached, linked, _| ask(reached, linked))
    }

    pub fn carrying_on<T>(
        &mut self,
        build: &Build,
        what: &str,
        mut ask: impl FnMut(&Self, &mut Linked, &mut (dyn FnMut() + Send)) -> Result<T, Unlinked>,
    ) -> Result<T, String> {
        let request = |progress: &mut (dyn FnMut() + Send)| {
            self.attempt(build, |reached, linked| ask(reached, linked, progress))
        };
        let result = retry::run(request, |error, pause, attempt| {
            say(format_args!(
                "{error}: {what} again {}, attempt {attempt} of {}",
                when(pause),
                AGAIN.len() + 1
            ));
            thread::sleep(pause);
        })?;
        match result {
            Attempt::Done(answer) => Ok(answer),
            Attempt::Cut(reason) => Err(run_again(&reason)),
        }
    }
}

/// It doesn't start a controller that is off, as a script that asks all day would keep it on.
pub fn if_on<T>(ask: impl Fn() -> Result<T, Unlinked>) -> Result<T, Unlinked> {
    let asked = Instant::now();
    match ask() {
        // What ends a connection sooner may pass, as one to a machine that is off times out.
        Err(Unlinked::Cut(_)) if asked.elapsed() < CONNECT_TIMEOUT => {
            thread::sleep(Duration::from_secs(1));
            ask()
        }
        answered => answered,
    }
}

fn run_again(said: &str) -> String {
    format!("{said}: run the command again when the controller is reachable")
}

fn unlinked(reached: &Reached, link: &mut Link, error: Unanswered) -> Unlinked {
    let said = link.said(&error);
    unanswered(reached, &said, error)
}

fn unanswered(reached: &Reached, said: &Said, error: Unanswered) -> Unlinked {
    let name = &reached.name;
    let text = String::from_utf8_lossy(&said.tail);
    let mut lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    if said.cut && lines.len() > 1 {
        lines.remove(0);
    }
    let last = if said.status == Some(SSH_FAILED) {
        lines.pop()
    } else {
        None
    };
    // OpenSSH's fatal when the server's host key cannot be verified:
    // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/sshconnect2.c#L104
    let host_refused = last == Some("Host key verification failed.");
    if !lines.is_empty() {
        let lines = lines.iter().map(|line| format!("  {}", Text::line(line)));
        let lines = (said.cut.then(|| "  …".to_owned()).into_iter()).chain(lines);
        say(format_args!(
            "the link to controller `{name}` wrote to its standard error:\n{}",
            lines.collect::<Vec<String>>().join("\n")
        ));
    }
    match error {
        Unanswered::Unreached(ended) => {
            // OpenSSH's fatal when the server refuses every key, in its own form, which an error of
            // another program that `ssh` runs, such as `Permission denied (os error 13)`, isn't.
            // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/sshconnect2.c#L543
            let key_refused = last
                .is_some_and(|line| line.contains(": Permission denied (") && line.ends_with(")."));
            let said = last.map_or(ended, |line| {
                format!("ssh says: {}", line.trim_end_matches('.'))
            });
            if key_refused {
                return Unlinked::Failed(reached.key_refused(&said));
            }
            if said.ends_with(": Too many authentication failures") {
                return Unlinked::Failed(reached.keys_refused(&said));
            }
            let said = format!("controller `{name}` didn't answer: {said}");
            if host_refused {
                Unlinked::Failed(reached.host_refused(&said))
            } else {
                Unlinked::Cut(said)
            }
        }
        Unanswered::Failed(error) => failed(reached, &error),
    }
}

fn failed(reached: &Reached, error: &str) -> Unlinked {
    Unlinked::Failed(format!(
        "linking to controller `{}` failed: {error}",
        reached.name
    ))
}

fn install(reached: &Reached, build: &Build) -> Result<(), Unlinked> {
    let name = &reached.name;
    say(format_args!(
        "controller `{name}` has no serve of this pumpkin: installing it there"
    ));
    let pumpkin = &build.pumpkin;
    let bytes = fs::read(pumpkin).context(pumpkin.display())?;
    let mut ssh = reached.ssh(&[], &installing(&build.digest));
    let how = Run::new(Bound::Within(SHORT_TIMEOUT)).input(&bytes);
    match process::run(&mut ssh, how) {
        Ok(_) => Ok(()),
        Err(Failure::Exited { output, .. })
            if output.status.code() == Some(SSH_FAILED)
                || output.stderr.trim_ascii().is_empty() =>
        {
            let said = Said::whole(output.stderr, output.status);
            let ended = Unanswered::Unreached("ended during the install".to_owned());
            Err(unanswered(reached, &said, ended))
        }
        Err(failure @ Failure::Exited { .. }) => Err(Unlinked::Failed(format!(
            "installing serve failed: {}",
            failure.unadvised()
        ))),
        Err(
            failure @ (Failure::Unstarted { .. }
            | Failure::Unwatched { .. }
            | Failure::Unended { .. }),
        ) => Err(Unlinked::Failed(format!(
            "installing serve failed: {failure}"
        ))),
    }
}

fn installing(digest: &Sha256Digest) -> String {
    let install = link::install(digest);
    let hex = digest.hex();
    let pumpkin = install::File::Pumpkin.name();
    format!(
        r#"install={install}
cd && mkdir --parents "$install" && cd "$install" || exit 1
made=$(mktemp --directory .made.XXXXXX) || exit 1
trap 'rm --recursive --force "$made"' EXIT
cat > "$made/{pumpkin}" || exit 1
if ! printf '%s  {pumpkin}\n' {hex} | (cd "$made" && sha256sum --check --status); then
    echo "the pumpkin that arrived differs from the one that this pumpkin hashed, as it changed while it was sent: run the command again" >&2
    exit 1
fi
chmod 0555 "$made/{pumpkin}" || exit 1
mv --no-target-directory "$made" bin 2>/dev/null || [ -x bin/pumpkin ] || {{
    echo "moving the pumpkin that arrived to ~/$install/bin failed: see that the controller's user may write there, and run the command again" >&2
    exit 1
}}
"#
    )
}
