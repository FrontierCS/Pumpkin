//! Direct SSH connections to this build's `serve`. A command keeps its first for its requests.
//! An opening repairs the destination if needed, and a cut request is retried from its progress.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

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
use crate::archive::archive;
use crate::hashed::{Hashed, Source};
use crate::link::Link;
use crate::said::{Said, ssh_failed};

/// This build's files, which the controller installs whole. The controller runs their `pumpkin`
/// as `serve`. They are this build's executable, and whichever of an install's other files lie
/// beside it, as they are. They omit the install's links, which a client never sends. So a
/// `pumpkin` run from cargo's `target/debug` brings that directory's debug builds.
pub(super) struct Build {
    files: Vec<(&'static str, PathBuf)>,
    pub(super) hashed: Hashed,
}

impl Build {
    /// Hashes this build's files; `expected` ends the message of a failure to find its executable.
    pub(super) fn of_this(expected: &str) -> Result<Self, String> {
        let exe = workspace::exe(expected)?;
        let mut files = Vec::new();
        let mut entries = Vec::new();
        let mut sources = BTreeMap::new();
        for file in install::File::ALL
            .into_iter()
            .filter(|file| !file.is_link())
        {
            let own = file == install::File::Pumpkin;
            let path = if own {
                exe.clone()
            } else {
                exe.with_file_name(file.name())
            };
            if !own && !path.try_exists().context(path.display())? {
                continue;
            }
            let (digest, size_bytes) = manifest::file_sha256(&path)?;
            let kind = if file.is_executable() {
                manifest::Kind::Executable
            } else {
                manifest::Kind::File
            };
            entries.push(manifest::Entry {
                kind,
                digest: digest.clone(),
                size_bytes,
                path: file.name().to_owned(),
            });
            sources.insert(digest, Source::File(path.clone()));
            files.push((file.name(), path));
        }
        files.sort_unstable_by_key(|&(name, _)| name);
        let manifest = manifest::Manifest::new(entries);
        let hashed = Hashed { manifest, sources };
        Ok(Self { files, hashed })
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
        let key = build.hashed.manifest.name();
        if let Some(linked) = Self::connect(reached, &key, at)? {
            return Ok(linked);
        }
        install(reached, build, at)?;
        Self::connect(reached, &key, at)?.ok_or_else(|| {
            Unlinked::Failed(format!(
                "controller `{}` has no serve of this pumpkin though it was just installed \
                 there, in `~/{}/bin`: see that its user may run it, and run the command again",
                reached.name,
                link::install(&key),
            ))
        })
    }
    /// The answer to `request`, or the message of its refusal: `reached` is the controller that
    /// the link goes to.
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
                        // The cached address may now belong to a different host. Check the pin
                        // against the discovered address before reporting a change there.
                        found = self.repair(&found, &error)?;
                        repaired = true;
                        continue;
                    }
                    self.location.failed(&self.name, &found, &error)?;
                    return Err(error);
                }
                // The controller refuses a key that its admin hasn't listed. No repair or retry
                // changes that.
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

    /// Opens the first link of a command, starting the controller if its opening needs repair.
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

    /// Keeps a link to this build across requests, asking again after a cut. `what` names the
    /// operation, as in "listing the runs".
    pub(super) fn asked<T>(
        &mut self,
        build: &Build,
        what: &str,
        mut ask: impl FnMut(&Self, &mut Linked) -> Result<T, Unlinked>,
    ) -> Result<T, String> {
        self.carrying_on(build, what, |reached, linked, _, _| ask(reached, linked))
    }

    /// As [`Self::asked`], with each attempt opening its link and reporting its progress.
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

/// Why `link`, a link to `reached`, gave no answer, `error`, with what its `ssh` wrote last.
fn unlinked(reached: &Reached, link: &mut Link, error: Unanswered) -> Unlinked {
    let said = link.said(&error);
    unanswered(reached, &said, error)
}

/// Why an `ssh` to `reached` gave no answer, `error`, with the error of its own that it wrote
/// last to its standard error, `said`, if it ended with one. Says first what else it wrote.
fn unanswered(reached: &Reached, said: &Said, error: Unanswered) -> Unlinked {
    let name = &reached.name;
    let text = String::from_utf8_lossy(&said.tail);
    let mut lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    if said.cut && lines.len() > 1 {
        // The tail starts within this line.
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

/// Uploads `build`'s files to the controller, as the install whose `serve` a link runs there.
fn install(reached: &Reached, build: &Build, at: &Located) -> Result<(), Unlinked> {
    let name = &reached.name;
    say(format_args!(
        "controller `{name}` has no serve of this pumpkin: installing it there"
    ));
    let archive = archive(&build.files)?;
    let mut ssh = Reached::ssh_command();
    reached.remote(&mut ssh, at, &installing(&build.hashed.manifest));
    let how = Run::new(Bound::Within(SHORT_TIMEOUT), Echo::Silent).input(&archive);
    match stdx::process::run(&mut ssh, how) {
        Ok(_) => Ok(()),
        // A cut, if `ssh` says so, or if nothing says why the install failed.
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

/// The script that installs the `tar` archive on standard input as the `serve` that [`command`]
/// runs.
///
/// Its files must match `manifest`. The script writes them into a directory of its own in the
/// install and checks them. It makes them 0555 and renames the directory into place whole as the
/// install's `bin/`, so that no `serve` or job runs a part of an install. An install that another
/// client renamed there first is as good.
///
/// [`command`]: link::command
fn installing(manifest: &manifest::Manifest) -> String {
    let install = link::install(&manifest.name());
    let listing: String = manifest
        .entries()
        .iter()
        .map(|entry| [entry.digest.hex(), "  ", &entry.path, "\n"].concat())
        .collect();
    let names: Vec<&str> = manifest
        .entries()
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    let names = names.join(" ");
    // The files are made in `.made.*` inside the install. That renews the time that the prune of
    // installs reads, and the prune removes what a cut script leaves there, with the install.
    format!(
        r#"install={install}
cd && mkdir --parents "$install" && cd "$install" || exit 1
made=$(mktemp --directory .made.XXXXXX) || exit 1
trap 'rm --recursive --force "$made"' EXIT
tar --extract --directory="$made" -- {names} || exit 1
if ! printf %s '{listing}' | (cd "$made" && sha256sum --check --status); then
    echo "the files that arrived differ from those that this pumpkin hashed, as one changed while they were sent: run the command again" >&2
    exit 1
fi
(cd "$made" && chmod 0555 -- {names}) || exit 1
mv --no-target-directory "$made" bin 2>/dev/null || [ -x bin/pumpkin ] || {{
    echo "moving the files that arrived to ~/$install/bin failed: see that the controller's user may write there, and run the command again" >&2
    exit 1
}}
"#
    )
}
