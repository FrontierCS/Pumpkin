use std::ffi::OsString;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::{env, io};

use schema::ir::Env;
use schema::sandbox::{Launch, SANDBOXCTL_PATH};
use stdx::process::Environment;

use crate::sys;

/// Outside a sandbox we may kill only the process groups whose leaders
/// are still ours. An exited leader's ID could have been reused.
pub(crate) fn kill_all(running: &[i32]) -> io::Result<()> {
    if sys::gets_orphans()? {
        return sys::kill_all_others();
    }
    let killed = running.iter().copied().map(stdx::process::kill_group);
    killed.fold(Ok(()), Result::and)
}

/// Starts a command in a process group of its own, which its process leads.
pub(crate) fn spawn(launch: &Launch, serve_ops: bool) -> Result<i32, String> {
    let Launch {
        argv,
        env,
        cwd,
        stdin,
        stdout,
        stderr,
    } = launch;
    let program = argv.program();
    let stdin = match stdin {
        Some(stdin) => {
            let path = Path::new(stdin.as_str());
            Stdio::from(sys::open_regular(path, OpenOptions::new().read(true))?)
        }
        None => Stdio::null(),
    };
    let mut output = OpenOptions::new();
    output.write(true).create(true).truncate(true);
    let stdout = sys::open_regular(Path::new(stdout.as_str()), &mut output)?;
    let stderr = sys::open_regular(Path::new(stderr.as_str()), &mut output)?;
    let mut command = stdx::process::command(program, Environment::Inherited);
    command
        .args(argv.args())
        .envs(env.as_slice().iter().map(|var| (var.name(), var.value())));
    if serve_ops {
        command.env("PATH", ops_path(env));
    }
    command.current_dir(cwd.as_str());
    let child = stdx::process::spawn_group(&mut command, stdin, stdout.into(), stderr.into())?;
    // The session reaps the child by PID, including adopted orphans.
    Ok(child.id().cast_signed())
}

fn ops_path(env: &Env) -> OsString {
    let mut dir = PathBuf::from(SANDBOXCTL_PATH);
    dir.pop();
    let mut path = dir.into_os_string();
    path.push(":");
    let configured = env.as_slice().iter().find(|var| var.name() == "PATH");
    let search = configured
        .map(|var| OsString::from(var.value()))
        .or_else(|| env::var_os("PATH"))
        // musl's execvp searches these directories for an unset PATH and the cwd for an empty one.
        .unwrap_or_else(|| "/usr/local/bin:/bin:/usr/bin".into());
    path.push(search);
    path
}
