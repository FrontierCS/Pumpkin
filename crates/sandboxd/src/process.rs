//! A command owns its Start stream until its process is reaped.

use std::collections::BTreeMap;
use std::io;

use schema::sandbox::op::REASON_BYTES;
use schema::sandbox::{ExitStatus, FromSandbox};

#[derive(Default)]
pub(crate) struct Commands {
    running: BTreeMap<i32, u32>,
    frozen: bool,
}

impl Commands {
    pub(crate) fn start(
        &mut self,
        stream: u32,
        spawn: impl FnOnce() -> Result<i32, String>,
    ) -> Result<(), String> {
        if self.frozen {
            return Err("the sandbox is frozen: start commands before freezing it".to_owned());
        }
        let pid = spawn().map_err(|mut message| {
            // A diagnostic quoting the command must still fit in a reply frame.
            message.truncate(message.floor_char_boundary(REASON_BYTES));
            message
        })?;
        self.running.insert(pid, stream);
        Ok(())
    }

    /// A kill can race a natural exit. The reaper alone records how the command ended.
    pub(crate) fn kill(
        &self,
        command: u32,
        signal: impl FnOnce(i32) -> io::Result<()>,
    ) -> Result<(), String> {
        let Some((&pid, _)) = self.running.iter().find(|(_, stream)| **stream == command) else {
            return Ok(());
        };
        signal(pid)
            .map_err(|why| format!("the command on stream {command} couldn't be killed: {why}"))
    }

    pub(crate) fn exited(&mut self, pid: i32, status: ExitStatus) -> Option<FromSandbox> {
        let stream = self.running.remove(&pid)?;
        Some(FromSandbox::Exited { stream, status })
    }

    pub(crate) fn begin_freeze(&mut self) {
        self.frozen = true;
    }

    pub(crate) fn frozen(&self) -> bool {
        self.frozen
    }

    pub(crate) fn running(&self) -> impl Iterator<Item = i32> + '_ {
        self.running.keys().copied()
    }

    /// Adopted orphans may outlive all registered commands. Freeze waits for both.
    pub(crate) fn children_left(&self, has_children: bool) -> Result<bool, String> {
        if !has_children && !self.running.is_empty() {
            return Err("sandboxd has running commands but no child left to wait for".to_owned());
        }
        Ok(has_children)
    }
}

#[test]
fn freezing_stops_admission_and_waits_for_reaping() -> Result<(), String> {
    let mut commands = Commands::default();
    commands.start(7, || Ok(32))?;
    commands.begin_freeze();
    assert!(commands.start(8, || Ok(33)).is_err());
    commands.kill(7, |pid| {
        assert_eq!(pid, 32);
        Ok(())
    })?;
    assert!(commands.children_left(true)?);
    let status = ExitStatus::Signal(9);
    assert_eq!(
        commands.exited(32, status),
        Some(FromSandbox::Exited { stream: 7, status })
    );
    commands.kill(7, |_| {
        unreachable!("a reaped command has no process to signal")
    })?;
    assert!(!commands.children_left(false)?);
    Ok(())
}
