//! `sandboxd`, the supervisor that runs in every sandbox, and (when invoked as `sandboxctl`) the
//! op client shim ([`ctl`]).
//!
//! As PID 1 it reaps orphans and freezes the whole sandbox; with `--user` it drops root after
//! chowning `/pumpkin`, adopts descendant orphans, and freezes the user's processes. It marks
//! itself non-dumpable so role code cannot inspect it via `/proc`.

use std::ffi::OsString;
use std::fmt::{self, Display};
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener};
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, fchown};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use carrier::Carried;
use flags::{At, SandboxdCmd};
use schema::ir::{CompanionName, User};
use schema::sandbox::{
    Attestation, PRESENTATION_TIMEOUT, RegistrationGrant, SANDBOXD_ATTESTATION, SANDBOXD_GIVEN,
    SANDBOXD_GRANT, SANDBOXD_TLS_CERTIFICATE, SANDBOXD_TLS_KEY, TlsIdentity, pumpkin_dir,
};
use stdx::{Context, Deadline};

// Grace period past --by so host/sandbox clock skew does not exit a sandbox the gateway still
// tries to claim.
const UNCLAIMED_SLACK: Duration = PRESENTATION_TIMEOUT.saturating_mul(4);

mod clear;
mod commands;
mod ctl;
mod files;
mod model;
mod ops;
mod serve;
mod session;
mod sys;

mod flags {
    #![expect(
        unreachable_pub,
        reason = "xflags declares the types it generates `pub`"
    )]
    #![expect(
        clippy::struct_excessive_bools,
        reason = "xflags generates a field of its own for each switch"
    )]
    #![expect(
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason,
        reason = "xflags generates `#[allow(dead_code)]`, without a reason, on its parsers"
    )]

    use std::net::SocketAddr;
    use std::path::PathBuf;

    use super::{Address, Companion, RoleUser};

    xflags::xflags! {
        src "./src/main.rs"

        /// Serves a sandbox's session as its supervisor, until the gateway ends it. Exits with
        /// 0 then, and with 1 on any error, bad arguments included.
        cmd sandboxd {
            /// Serves the session with a gateway at an address.
            default cmd at {
                /// The gateway's address, over which the session runs: the absolute path of the
                /// sandbox's own Unix socket, or a TCP address, such as `192.0.2.1:7433`. Over TCP,
                /// sandboxd presents the attestation that the environment's SANDBOXD_ATTESTATION
                /// holds, which it keeps from the commands it starts.
                required gateway: Address
                /// Listens at the gateway's address, a TCP address of the sandbox's own, such as
                /// `0.0.0.0:7434`, rather than dial it, until --by, and serves the first peer that
                /// presents the grant that SANDBOXD_GRANT holds as it connects, giving each peer 15 s,
                /// and no time past that deadline, to present it.
                /// Refused with a Unix socket's path.
                optional --listen
                /// With --listen, which needs it, when its start is due by, in whole seconds since the
                /// Unix epoch, as the host's clock reads it: a sandboxd that no peer has claimed a
                /// minute after it exits with 1, since the gateway that would claim it gives up then,
                /// which ends a sandbox that its provider made too late. Refused without --listen.
                optional --by seconds: u64
                /// With --listen, serves the session under TLS, as a companion behind its sandbox's
                /// relay does. SANDBOXD_TLS_CERTIFICATE and SANDBOXD_TLS_KEY hold the certificate
                /// and its PKCS #8 key, each as the lowercase hexadecimal digits of its DER. No
                /// command that sandboxd starts gets either. Refused without --listen.
                optional --tls
                /// With --listen, relays at this TCP address of the sandbox's own, such as
                /// `0.0.0.0:7435`, from before it listens for the gateway. A connection there first
                /// names a companion, in a line. It is then carried to that companion's sandboxd, or
                /// closed. Needs --relayed. Refused without --listen, and with --tls.
                optional --relay address: SocketAddr
                /// A companion that --relay carries connections to, by its name, which must resolve
                /// within the sandbox. It carries one connection a companion at a time. Repeatable,
                /// once for each companion. Refused without --relay.
                repeated --relayed companion: Companion
                /// Becomes this user, `uid:gid`, each a number but 0, as sandboxd starts, which must be
                /// as root, having given the user /pumpkin, made if absent: no command, nor sandboxd,
                /// then keeps or regains a privilege. Freezing then kills every other process of the
                /// user, whether or not sandboxd is its sandbox's first process.
                optional --user user: RoleUser
                /// Serves ops, which callers in the sandbox make through `sandboxctl`, at
                /// /pumpkin/sandboxctl/socket. sandboxd makes its directory, which must not exist
                /// yet, closed to all but its own user. Without it, nothing in the sandbox can make
                /// an op.
                optional --ops
                /// Serves the model endpoint, through which a harness in the sandbox makes model
                /// requests, at http://127.0.0.1:11235. The gateway must accept the session to take
                /// them, or the first ends it. Without it, nothing in the sandbox can make one.
                optional --model
            }
            /// Serves one session as the first process of a closed container, which ends with it. It
            /// refuses one that isn't closed.
            cmd serve {
                /// When to give up on a session, with a minute's slack.
                required --by-unix-seconds seconds: u64
                /// When to end the container, whatever its session does.
                required --until-unix-seconds seconds: u64
                /// Allows a network that leads to the sandbox's companions alone.
                optional --companions
                /// Serves ops, as `at` does.
                optional --ops
                /// Serves the model endpoint, as `at` does.
                optional --model
            }
            /// Carries the session of the container's `sandboxd serve` over the standard input and
            /// output.
            cmd stdio {}
            /// Removes what an image that is being built has at each path. Fails if the role could put
            /// something else in place of what is to go there.
            cmd clear {
                /// The user that the role's commands run as, as `at` takes it.
                required user: RoleUser
                /// Where an asset is to go, or Pumpkin's own directory.
                repeated path: PathBuf
            }
        }
    }
    // generated start
    // The following code is generated by `xflags` macro.
    // Run `env UPDATE_XFLAGS=1 cargo build` to regenerate.
    #[derive(Debug)]
    pub struct Sandboxd {
        pub subcommand: SandboxdCmd,
    }

    #[derive(Debug)]
    pub enum SandboxdCmd {
        At(At),
        Serve(Serve),
        Stdio(Stdio),
        Clear(Clear),
    }

    #[derive(Debug)]
    pub struct At {
        pub gateway: Address,

        pub listen: bool,
        pub by: Option<u64>,
        pub tls: bool,
        pub relay: Option<SocketAddr>,
        pub relayed: Vec<Companion>,
        pub user: Option<RoleUser>,
        pub ops: bool,
        pub model: bool,
    }

    #[derive(Debug)]
    pub struct Serve {
        pub by_unix_seconds: u64,
        pub until_unix_seconds: u64,
        pub companions: bool,
        pub ops: bool,
        pub model: bool,
    }

    #[derive(Debug)]
    pub struct Stdio;

    #[derive(Debug)]
    pub struct Clear {
        pub user: RoleUser,
        pub path: Vec<PathBuf>,
    }

    impl Sandboxd {
        #[allow(dead_code)]
        pub fn from_env_or_exit() -> Self {
            Self::from_env_or_exit_()
        }

        #[allow(dead_code)]
        pub fn from_env() -> xflags::Result<Self> {
            Self::from_env_()
        }

        #[allow(dead_code)]
        pub fn from_vec(args: Vec<std::ffi::OsString>) -> xflags::Result<Self> {
            Self::from_vec_(args)
        }
    }
    // generated end
}

#[expect(
    clippy::print_stderr,
    reason = "sandboxd reports why it stopped on its standard error"
)]
fn main() -> ExitCode {
    stdx::abort_on_panic();
    let mut args = std::env::args_os();
    let name = args.next().unwrap_or_default();
    let args: Vec<OsString> = args.collect();
    if Path::new(&name).file_name() == Some("sandboxctl".as_ref()) {
        return ctl::main(args);
    }
    let given = Given::take();
    let flags = match flags::Sandboxd::from_vec(args) {
        Ok(flags) => flags,
        Err(error) if error.is_help() => {
            print_line(io::stdout(), error);
            return ExitCode::SUCCESS;
        }
        // Bad arguments exit with 1, as sandboxd's other errors do, and not with the 2 that
        // xflags exits with, which `--help` doesn't list.
        Err(error) => {
            eprintln!("sandboxd: {error}: see `sandboxd --help`");
            return ExitCode::FAILURE;
        }
    };
    let served = match flags.subcommand {
        SandboxdCmd::At(flags) => serve_at(flags, given),
        SandboxdCmd::Serve(flags) => serve::serve(&flags),
        SandboxdCmd::Stdio(_) => serve::stdio(),
        SandboxdCmd::Clear(flags) => clear::clear(&flags),
    };
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sandboxd: {error}");
            ExitCode::FAILURE
        }
    }
}

fn serve_at(flags: At, given: Result<Given, String>) -> Result<(), String> {
    let At {
        gateway,
        listen,
        by,
        tls,
        relay,
        relayed,
        user,
        ops,
        model,
    } = flags;
    if let Some(RoleUser(user)) = user {
        become_role(user)?;
    }
    // After the user is become, as becoming one may make the process dumpable again.
    sys::make_non_dumpable().context("making the process non-dumpable failed")?;
    let relaying = relaying(relay, relayed, listen, tls)?;
    let gateway = gateway_of(gateway, listen, by, tls, given?)?;
    // Before `sandboxd` listens for the gateway, which so finds the relay once it has met it.
    if let Some((address, relayed)) = relaying {
        carrier::relay(address, relayed)?;
    }
    // Query GPUs before connecting so slow `nvidia-smi` startup doesn't stall the hello.
    let gpus = session::gpus();
    // Leaked, as its one session lasts as long as the process.
    let carried: &Carried = Box::leak(Box::new(gateway.meet()?));
    session::serve((carried, carried), gpus, (ops, model), None)
}

fn gateway_of(
    address: Address,
    listen: bool,
    by: Option<u64>,
    tls: bool,
    given: Given,
) -> Result<Gateway, String> {
    let Given {
        attestation,
        grant,
        tls_certificate,
        tls_key,
    } = given;
    let by = by.map(|seconds| Deadline::at_unix(Duration::from_secs(seconds) + UNCLAIMED_SLACK));
    match (address, listen, by) {
        (Address::Socket(_) | Address::Tcp(_), false, _) if tls => Err(
            "--tls serves the session to a gateway that dials sandboxd: give it with --listen"
                .to_owned(),
        ),
        (Address::Socket(socket), false, None) => Ok(Gateway::Socket(socket)),
        (Address::Socket(_), true, _) => Err(
            "--listen takes a TCP address of the sandbox's own: give one, such as `0.0.0.0:7434`, \
             or no --listen with a socket"
                .to_owned(),
        ),
        (Address::Tcp(address), false, None) => {
            parsed_attestation(attestation)
                .map(|attestation| Gateway::Tcp(address, attestation))
        }
        (Address::Tcp(address), true, Some(by)) => {
            let server = tls.then(|| server(tls_certificate, tls_key)).transpose()?;
            parsed_grant(grant).map(|grant| Gateway::Listen(address, grant, by, server))
        }
        (Address::Tcp(_), true, None) => Err(
            "--listen waits until the start's deadline: give it as --by, in seconds since the Unix \
             epoch"
                .to_owned(),
        ),
        (Address::Socket(_) | Address::Tcp(_), false, Some(_)) => Err(
            "--by bounds how long a sandboxd that listens waits: give it with --listen".to_owned(),
        ),
    }
}

enum Gateway {
    Socket(PathBuf),
    Tcp(SocketAddr, Attestation),
    Listen(SocketAddr, RegistrationGrant, Deadline, Option<tls::Server>),
}

impl fmt::Display for Gateway {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Socket(socket) => socket.display().fmt(f),
            Self::Tcp(address, _) | Self::Listen(address, _, _, _) => address.fmt(f),
        }
    }
}

impl Gateway {
    fn meet(&self) -> Result<Carried, String> {
        match self {
            Self::Socket(socket) => carrier::dial_socket(socket)
                .context(format_args!("connecting to the gateway at {self} failed")),
            Self::Tcp(address, attestation) => carrier::dial_attested(*address, attestation),
            Self::Listen(address, grant, by, server) => {
                let listener = TcpListener::bind(address).context(format_args!(
                    "listening for the gateway at {address} failed"
                ))?;
                // It closes as it drops, so no other peer reaches the session's sandbox.
                carrier::listen(&listener, (grant, server.as_ref()), *by)
            }
        }
    }
}

/// Where `--relay` says to relay, and the companions that `--relayed` names, if it relays.
fn relaying(
    relay: Option<SocketAddr>,
    relayed: Vec<Companion>,
    listen: bool,
    tls: bool,
) -> Result<Option<(SocketAddr, Vec<CompanionName>)>, String> {
    match (relay, relayed.is_empty()) {
        (None, true) => Ok(None),
        (None, false) => Err(
            "--relayed names a companion that --relay carries to: give it with --relay".to_owned(),
        ),
        (Some(_), true) => Err(
            "--relay carries connections to the companions that --relayed names: name each \
             with a --relayed"
                .to_owned(),
        ),
        (Some(_), false) if !listen => Err(
            "--relay carries the connections of a gateway that dials the sandbox: give it with \
             --listen"
                .to_owned(),
        ),
        (Some(_), false) if tls => Err(
            "--relay runs in a sandbox's `main`, and --tls in a companion: give one of them"
                .to_owned(),
        ),
        (Some(address), false) => {
            let relayed = relayed.into_iter().map(|Companion(name)| name);
            Ok(Some((address, relayed.collect())))
        }
    }
}

/// Where the command line says the gateway is: at the absolute path of a Unix socket of the
/// sandbox's own, or at a TCP address.
#[derive(Debug)]
enum Address {
    Socket(PathBuf),
    Tcp(SocketAddr),
}

impl FromStr for Address {
    type Err = String;

    fn from_str(address: &str) -> Result<Self, Self::Err> {
        // An absolute path begins with `/`, and a TCP address never does.
        if address.starts_with('/') {
            return Ok(Self::Socket(PathBuf::from(address)));
        }
        address.parse().map(Self::Tcp).map_err(|_| {
            format!(
                "`{address}` is neither a Unix socket's absolute path nor a TCP address: give \
                 one, such as `/run/gateway.sock` or `192.0.2.1:7433`"
            )
        })
    }
}

/// The user `--user` names, `uid:gid`.
#[derive(Debug)]
struct RoleUser(User);

impl FromStr for RoleUser {
    type Err = String;

    fn from_str(user: &str) -> Result<Self, Self::Err> {
        let id = |id: &str| id.parse::<NonZeroU32>().ok();
        match user.split_once(':').map(|(uid, gid)| (id(uid), id(gid))) {
            Some((Some(uid), Some(gid))) => Ok(Self(User { uid, gid })),
            _ => Err(format!(
                "`{user}` is not a user's `uid:gid`: give two numbers but 0, such as `1000:1000`"
            )),
        }
    }
}

/// A companion that `--relayed` names.
#[derive(Debug)]
struct Companion(CompanionName);

impl FromStr for Companion {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        CompanionName::try_from(name.to_owned()).map(Self)
    }
}

/// Gives [`pumpkin_dir`] to `user`, made with mode 0755 if absent, then becomes `user`, and has
/// the kernel hand `sandboxd` the orphans of what it starts, as what starts it as root may put a
/// process of its own first in the sandbox. Refuses, before any of it, a process that isn't root.
fn become_role(User { uid, gid }: User) -> Result<(), String> {
    if !sys::is_root() {
        return Err(format!(
            "started as a user that isn't root: `--user` needs sandboxd to start as root to drop \
             to {uid}:{gid}"
        ));
    }
    let pumpkin = pumpkin_dir();
    let path = Path::new(pumpkin.as_str());
    match DirBuilder::new().mode(0o755).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("making {pumpkin} failed: {error}")),
    }
    // Without following a link, which the image may hold there, to give the user what it leads to.
    let dir = (OpenOptions::new().read(true))
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .context(format_args!("opening {pumpkin} failed"))?;
    fchown(&dir, Some(uid.get()), Some(gid.get()))
        .context(format_args!("giving {pumpkin} to {uid}:{gid} failed"))?;
    sys::become_user(uid.get(), gid.get()).context(format_args!("becoming {uid}:{gid} failed"))?;
    sys::adopt_orphans().context("taking the orphans of sandboxd's commands failed")
}

/// What a provider gives `sandboxd` alone ([`SANDBOXD_GIVEN`]), each `None` where it is unset.
struct Given {
    attestation: Option<OsString>,
    grant: Option<OsString>,
    tls_certificate: Option<OsString>,
    tls_key: Option<OsString>,
}

impl Given {
    /// Takes what a provider gives `sandboxd` alone from its environment. It is to be called
    /// before `sandboxd` starts a thread, as `stdx::env::take` needs.
    fn take() -> Result<Self, String> {
        // Taken as it starts, as Buildkite's agent unsets its configuration and GitHub's runner
        // its inputs, so that nothing it starts inherits them:
        // https://github.com/buildkite/agent/blob/dc696c5ecad164b5aafc678b76bba69eef5111be/clicommand/agent_start.go#L902-L905
        // https://github.com/actions/runner/blob/d1eb12d4b115c301201de27d667284e1a80f2ab5/src/Runner.Listener/CommandSettings.cs#L110-L139
        let taken = stdx::env::take(SANDBOXD_GIVEN);
        // In the list's order.
        let [attestation, grant, tls_certificate, tls_key] =
            taken.context("listing sandboxd's threads in /proc/self/task failed")?;
        Ok(Self {
            attestation,
            grant,
            tls_certificate,
            tls_key,
        })
    }
}

fn parsed_grant(grant: Option<OsString>) -> Result<RegistrationGrant, String> {
    let Some(grant) = grant else {
        return Err(format!(
            "{SANDBOXD_GRANT} is not set: set it to the registration grant issued for the \
             sandbox, which the gateway that dials a sandboxd that listens presents"
        ));
    };
    // A value that isn't UTF-8 isn't hexadecimal digits either, so it is refused as any other
    // value that isn't a grant's digits.
    let digits = grant.into_string().unwrap_or_default();
    RegistrationGrant::try_from(digits).context(SANDBOXD_GRANT)
}

/// The TLS server that shows the identity whose digits `certificate` and `key` hold.
fn server(certificate: Option<OsString>, key: Option<OsString>) -> Result<tls::Server, String> {
    let digits = |digits: Option<OsString>, variable: &str| {
        let Some(digits) = digits else {
            return Err(format!(
                "{variable} is not set: set it to the digits of the identity issued for the \
                 companion, which a sandboxd that listens with --tls serves TLS with"
            ));
        };
        Ok(digits.into_string().unwrap_or_default())
    };
    let certificate = digits(certificate, SANDBOXD_TLS_CERTIFICATE)?;
    let key = digits(key, SANDBOXD_TLS_KEY)?;
    let identity = TlsIdentity::from_digits(&certificate, &key)?;
    tls::Server::new(&[identity.certificate()], identity.key()).map_err(|error| {
        format!(
            "the identity in {SANDBOXD_TLS_CERTIFICATE} and {SANDBOXD_TLS_KEY} can't serve TLS: \
             {error}: expected the certificate and the key issued for the companion"
        )
    })
}

fn parsed_attestation(attestation: Option<OsString>) -> Result<Attestation, String> {
    let Some(attestation) = attestation else {
        return Err(format!(
            "{SANDBOXD_ATTESTATION} is not set: set it to the sandbox's attestation, which a \
             sandboxd that dials its gateway over TCP presents"
        ));
    };
    Attestation::try_from(attestation.into_vec()).context(SANDBOXD_ATTESTATION)
}

fn print_line(mut stream: impl Write, line: impl Display) {
    // A failed write is ignored: what `sandboxd` and `sandboxctl` print never changes their
    // outcome, which their exit code reports even when nobody reads their output.
    let _ = writeln!(stream, "{line}");
}
