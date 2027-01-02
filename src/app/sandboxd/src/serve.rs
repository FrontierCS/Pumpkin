//! `serve` is a container's first process, which the role's commands can't kill, and `stdio`
//! carries its session, as platforms keep a log of what a first process prints. `serve` refuses a
//! sandbox that isn't closed, as such a one would work all the same, and nobody would notice.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd as _;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use rustix::net::sockopt::socket_peercred;
use schema::sandbox::pumpkin_dir;
use stdx::{Context as _, Deadline};

use crate::flags::Serve;
use crate::{print_line, session, sys};

// Past the start's deadline, so that a skew between the clocks doesn't end a sandbox that the
// gateway still tries to claim.
const UNCLAIMED_SLACK: Duration = Duration::from_mins(1);

fn meeting() -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name("pumpkin-session")
}

pub fn serve(flags: &Serve) -> Result<(), String> {
    let refusals = refusals(flags.companions)?;
    let listening = "listening for the session failed";
    let listener = meeting().and_then(|name| UnixListener::bind_addr(&name));
    let listener = listener.context(listening)?;
    sys::renounce().context("giving up every privilege failed")?;
    sys::make_non_dumpable().context("making the process non-dumpable failed")?;
    end_at(flags.until_unix_seconds).context("starting the thread that ends the sandbox failed")?;
    let gpus = session::gpus();

    let by = Duration::from_secs(flags.by_unix_seconds) + UNCLAIMED_SLACK;
    let left = Deadline::at_unix(by).remaining().unwrap_or_default();
    listener.set_nonblocking(true).context(listening)?;
    stdx::net::wait_readable(&listener, left).context(listening)?;
    let Ok((mut stream, _)) = listener.accept() else {
        return Err("no session came by the start's deadline".to_owned());
    };
    drop(listener);
    if !refusals.is_empty() {
        let refusals = format!("this sandbox isn't closed: {}", refusals.join("; "));
        // The process that carries this to the gateway dies with this one, so it has to end first.
        stream
            .write_all(refusals.as_bytes())
            .and_then(|()| stream.shutdown(Shutdown::Write))
            .and_then(|()| io::copy(&mut stream, &mut io::sink()))
            .map_err(|_| refusals)?;
        std::process::exit(1);
    }
    let carrier = socket_peercred(&stream).context("finding who carries the session failed")?;
    let input = stream.try_clone().context("the session's connection")?;
    let (ops, model) = (flags.ops, flags.model);
    session::serve((&input, stream), gpus, (ops, model), Some(carrier.pid))
}

fn end_at(until: u64) -> io::Result<()> {
    let left = Deadline::at_unix(Duration::from_secs(until)).remaining();
    let end = move || {
        thread::sleep(left.unwrap_or_default());
        let ended = "sandboxd: the sandbox's hard end has come, by its machine's clock";
        print_line(io::stderr(), ended);
        std::process::exit(1);
    };
    thread::Builder::new().name("end".to_owned()).spawn(end)?;
    Ok(())
}

fn refusals(companions: bool) -> Result<Vec<String>, String> {
    let mut refusals = Vec::new();
    if std::process::id() != 1 {
        let why =
            "`sandboxd serve` isn't its container's first process: start the container with it";
        refusals.push(why.to_owned());
    }
    if sys::is_root() {
        refusals.push("it runs as root: start the container as its image's user".to_owned());
    }
    refusals.extend(if companions { beyond()? } else { interfaces()? });
    // The container's own, as it has a cgroup namespace:
    // https://docs.kernel.org/admin-guide/cgroup-v2.html#namespace
    let limit = "/sys/fs/cgroup/memory.max";
    if fs::read_to_string(limit).map_or(true, |limit| limit.trim() == "max") {
        refusals.push(format!(
            "{limit} holds no limit: limit the container's memory"
        ));
    }
    let sandboxd = std::env::current_exe().context("finding its own executable failed")?;
    if let Some(path) = sandboxd.ancestors().find(|path| sys::writable(path)) {
        refusals.push(format!(
            "the role could replace {}, as it may write {}: start each container from its image, \
             as the image has it",
            sandboxd.display(),
            path.display()
        ));
    }
    let pumpkin = pumpkin_dir();
    let mut held = fs::read_dir(Path::new(pumpkin.as_str())).context(&pumpkin)?;
    if held.next().is_some() {
        refusals.push(format!(
            "{pumpkin} holds files already: give each sandbox a root of its own"
        ));
    }
    Ok(refusals)
}

fn interfaces() -> Result<Option<String>, String> {
    let interfaces = "/proc/net/dev";
    let interfaces = fs::read_to_string(interfaces).context(interfaces)?;
    let names = interfaces.lines().skip(2).filter_map(|line| {
        let (name, _) = line.split_once(':')?;
        Some(name.trim())
    });
    // Linux gives each namespace some that are down, such as `tunl0`, by the modules it has loaded.
    let up = |name: &str| {
        let flags = fs::read_to_string(format!("/sys/class/net/{name}/flags")).ok()?;
        let flags = u32::from_str_radix(flags.trim().strip_prefix("0x")?, 16).ok()?;
        Some(flags & libc::IFF_UP.cast_unsigned() != 0)
    };
    let names = names.filter(|name| *name != "lo" && up(name) != Some(false));
    let names: Vec<&str> = names.collect();
    Ok((!names.is_empty()).then(|| {
        let names = names.join("`, `");
        format!("it has a network, by `{names}`: leave it loopback alone")
    }))
}

fn beyond() -> Result<Option<String>, String> {
    let routes = |path: &str| match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        read => read.context(path),
    };
    let (v4, v6) = (routes("/proc/net/route")?, routes("/proc/net/ipv6_route")?);
    let v4 = v4.lines().skip(1).filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        Some((*fields.first()?, *fields.get(7)?, *fields.get(2)?))
    });
    let v6 = v6.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        Some((*fields.last()?, *fields.get(1)?, *fields.get(4)?))
    });
    let zero = |digits: &str| digits.bytes().all(|digit| digit == b'0');
    let leads = v4
        .chain(v6)
        .find(|(interface, mask, gateway)| *interface != "lo" && (zero(mask) || !zero(gateway)));
    Ok(leads.map(|(interface, ..)| {
        format!(
            "its network leads beyond its companions, by a gateway or a default route on \
             `{interface}`: give the sandbox a network of its own, which leads nowhere"
        )
    }))
}

pub fn stdio() -> Result<(), String> {
    const STARTS_WITHIN: Duration = Duration::from_secs(10);
    // As the role's commands may run as the same user.
    sys::make_non_dumpable().context("making the process non-dumpable failed")?;
    let by = Deadline::after(STARTS_WITHIN);
    let mut serving = loop {
        match meeting().and_then(|name| UnixStream::connect_addr(&name)) {
            Ok(stream) => break stream,
            Err(_) if by.remaining().is_some() => thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                return Err(format!(
                    "the container runs no `sandboxd serve` that waits for a session ({error}): \
                     start it with the command that its create was given, and open one session"
                ));
            }
        }
    };
    // Not by `std`'s own handles, whose output waits for a line's end.
    let input = io::stdin().as_fd().try_clone_to_owned();
    let output = io::stdout().as_fd().try_clone_to_owned();
    let mut input = File::from(input.context("the standard input")?);
    let mut output = File::from(output.context("the standard output")?);
    let mut to = serving.try_clone().context("the session's connection")?;
    thread::spawn(move || {
        let _ = carried(&mut input, &mut to);
        // Both ways, as nobody may read what the session still writes, and it would wait.
        let _ = to.shutdown(Shutdown::Both);
    });
    carried(&mut serving, &mut output).context("carrying the session failed")
}

// By hand, as `io::copy` may splice, and what it splices into a container's output can stay in the
// pipe until the next write.
fn carried(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 1 << 18];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => to.write_all(&buffer[..read])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
