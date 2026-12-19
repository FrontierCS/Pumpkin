use std::path::PathBuf;
use std::time::Duration;
use std::{fs, thread};

use controller_link::retry::{self, AGAIN, Attempt};
use controller_link::stream::Unanswered;
use controller_protocol::link::{self, Request};
use controller_protocol::manifest;
use schema::ir::Sha256Digest;
use stdx::Context as _;
use stdx::process::{Bound, Echo, Failure, Run};
use stdx::terminal::Text;
use voice::say;

use super::{Found, Located, OPENINGS, Reached, SHORT_TIMEOUT, when};
use crate::link::Link;
use crate::said::{Said, ssh_failed};

pub(super) struct Build {
    pumpkin: PathBuf,
    pub(super) digest: Sha256Digest,
}

impl Build {
    pub(super) fn of_this(expected: &str) -> Result<Self, String> {
        let pumpkin = workspace::exe(expected)?;
        let (digest, _) = manifest::file_sha256(&pumpkin)?;
        Ok(Self { pumpkin, digest })
    }
}

pub(super) enum Unlinked {
    Cut { said: String, denied: bool },
    HostKey(String),
    Failed(String),
}

impl From<String> for Unlinked {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

pub(super) struct Linked {
    link: Link,
}

impl Linked {
    pub(super) fn open(reached: &Reached, build: &Build, at: &Located) -> Result<Self, Unlinked> {
        let key = &build.digest;
        if let Some(linked) = Self::connect(reached, key, at)? {
            return Ok(linked);
        }
        install(reached, build, at)?;
        Self::connect(reached, key, at)?.ok_or_else(|| {
            Unlinked::Failed(format!(
                "controller `{}` has no serve of this pumpkin though it was just installed \
                 there, in `~/{}/bin`: see that its user may run it, and run the command again",
                reached.name,
                link::install(key),
            ))
        })
    }
    pub(super) fn ask<R: Request>(
        &mut self,
        reached: &Reached,
        request: R,
    ) -> Result<Result<R::Answer, String>, Unlinked> {
        self.ask_with_body(reached, request, &[])
    }

    pub(super) fn ask_with_body<R: Request>(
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

    pub(super) fn stream<T>(
        &mut self,
        reached: &Reached,
        read: impl FnOnce(&mut Link) -> Result<T, Unanswered>,
    ) -> Result<T, Unlinked> {
        read(&mut self.link).map_err(|error| unlinked(reached, &mut self.link, error))
    }

    fn connect(
        reached: &Reached,
        key: &Sha256Digest,
        at: &Located,
    ) -> Result<Option<Self>, Unlinked> {
        let mut ssh = Reached::ssh_command();
        reached.remote(&mut ssh, at, &link::command(key));
        let mut link = Link::start(ssh).map_err(|error| failed(reached, &error))?;
        match link.hello() {
            Ok(true) => Ok(Some(Self { link })),
            Ok(false) => Ok(None),
            Err(error) => Err(unlinked(reached, &mut link, error)),
        }
    }
}

impl Reached {
    fn connected(&self, build: &Build, mut found: Found) -> Result<(Linked, Found), String> {
        let mut repaired = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let said = match Linked::open(self, build, &found.at) {
                Ok(link) => return Ok((link, found)),
                Err(Unlinked::Failed(error)) => return Err(error),
                Err(Unlinked::HostKey(error)) => {
                    if !repaired && attempt < OPENINGS {
                        found = self.repair(&found, &error)?;
                        repaired = true;
                        continue;
                    }
                    self.location.failed(&self.name, &found, &error)?;
                    return Err(error);
                }
                Err(Unlinked::Cut { denied: true, .. }) => return Err(self.key_refused()?),
                Err(Unlinked::Cut {
                    said,
                    denied: false,
                }) => said,
            };
            if attempt == OPENINGS {
                let hosts = self.kept.join("known_hosts");
                let error = format!(
                    "{said}: check SSH access to the controller and the host key pinned for `{}` in {}, then run the command again",
                    self.alias,
                    hosts.display()
                );
                self.location.failed(&self.name, &found, &error)?;
                return Err(error);
            }
            if !repaired && attempt > 1 {
                found = self.repair(&found, &said)?;
                repaired = true;
            }
            let pause = Duration::from_secs(((1_u64 << (attempt - 1)) - 1).min(30));
            say(format_args!(
                "{said}: opening it again {}, attempt {} of {OPENINGS}",
                when(pause),
                attempt + 1
            ));
            thread::sleep(pause);
        }
    }

    pub(super) fn opening(&self, build: &Build) -> Result<(Linked, Found), String> {
        self.connected(build, self.found()?)
    }

    fn attempt<T>(
        &mut self,
        build: &Build,
        ask: impl FnOnce(&Self, &mut Linked, &Located) -> Result<T, Unlinked>,
    ) -> Result<Attempt<T, Found>, String> {
        let (mut linked, found) = match self.linked.take() {
            Some(link) => link,
            None => self.opening(build)?,
        };
        match ask(self, &mut linked, &found.at) {
            Ok(answer) => {
                self.linked = Some((linked, found));
                Ok(Attempt::Done(answer))
            }
            Err(Unlinked::Cut { said, .. }) => Ok(Attempt::Cut {
                reason: said,
                at: found,
            }),
            Err(Unlinked::HostKey(error) | Unlinked::Failed(error)) => Err(error),
        }
    }

    pub(super) fn asked<T>(
        &mut self,
        build: &Build,
        what: &str,
        mut ask: impl FnMut(&Self, &mut Linked) -> Result<T, Unlinked>,
    ) -> Result<T, String> {
        self.carrying_on(build, what, |reached, linked, _, _| ask(reached, linked))
    }

    pub(super) fn carrying_on<T>(
        &mut self,
        build: &Build,
        what: &str,
        mut ask: impl FnMut(
            &Self,
            &mut Linked,
            &Located,
            &mut (dyn FnMut() + Send),
        ) -> Result<T, Unlinked>,
    ) -> Result<T, String> {
        let request = |progress: &mut (dyn FnMut() + Send)| {
            self.attempt(build, |reached, linked, at| {
                ask(reached, linked, at, progress)
            })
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
            Attempt::Cut { reason, at } => {
                let error =
                    format!("{reason}: run the command again when the controller is reachable");
                self.location.failed(&self.name, &at, &error)?;
                Err(error)
            }
        }
    }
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
    let last = if said.ssh_failed { lines.pop() } else { None };
    // OpenSSH's fatal when the server's host key cannot be verified. Before it, a changed key
    // gets a warning of many lines, which a repair may settle, and `host_refused` tells of.
    // https://github.com/openssh/openssh-portable/blob/5dba72adacbd39736960543373737bc01e35f778/sshconnect2.c#L104
    let host_refused = last == Some("Host key verification failed.");
    if !lines.is_empty() && !host_refused {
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
            let denied = last
                .is_some_and(|line| line.contains(": Permission denied (") && line.ends_with(")."));
            let said = last.map_or(ended, |line| format!("ssh says: {line}"));
            let said = format!("controller `{name}` didn't answer: {said}");
            if host_refused {
                Unlinked::HostKey(reached.host_refused(&said))
            } else {
                Unlinked::Cut { said, denied }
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

fn install(reached: &Reached, build: &Build, at: &Located) -> Result<(), Unlinked> {
    let name = &reached.name;
    say(format_args!(
        "controller `{name}` has no serve of this pumpkin: installing it there"
    ));
    let pumpkin = &build.pumpkin;
    let bytes = fs::read(pumpkin).context(pumpkin.display())?;
    let mut ssh = Reached::ssh_command();
    reached.remote(&mut ssh, at, &installing(&build.digest));
    let how = Run::new(Bound::Within(SHORT_TIMEOUT), Echo::Silent).input(&bytes);
    match stdx::process::run(&mut ssh, how) {
        Ok(_) => Ok(()),
        Err(Failure::Exited { output, .. })
            if ssh_failed(output.status) || output.stderr.trim_ascii().is_empty() =>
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
