use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;
use std::{io, iter};

use decision::Direction;
use gateway::{Put, Trees};
use schema::sandbox::tree::Limits;
use schema::sandbox::{Entry, Root};
use stdx::Context;

use super::{ENTRIES, SandboxFiles};
use crate::Clock;
use crate::lease::Transfer;

impl SandboxFiles {
    pub fn transfer(
        &self,
        runner: &Trees,
        order: &Transfer,
        by: (&impl Clock, Duration),
        stopped: &mut dyn FnMut() -> bool,
        note: impl FnOnce(String),
    ) -> Result<(u64, u64), String> {
        let staging = self.dir.join("transfer");
        let moved = staged_move(runner, order, &staging, by, stopped);
        if let Err(error) = fs::remove_dir_all(&staging)
            && error.kind() != io::ErrorKind::NotFound
        {
            note(format!("{} can't be removed: {error}", staging.display()));
        }
        moved
    }
}

fn staged_move(
    runner: &Trees,
    order: &Transfer,
    staging: &Path,
    by: (&impl Clock, Duration),
    stopped: &mut dyn FnMut() -> bool,
) -> Result<(u64, u64), String> {
    // Where the tree goes, and the rule that a failed put restates.
    let (source, from, sink, to, root, rule) = match &order.direction {
        Direction::Put {
            tree,
            to,
            replace: false,
        } => {
            let rule = ", which must not exist: give `--replace` to replace it";
            (&order.holder, tree, runner, to, Root::New, rule)
        }
        Direction::Put {
            tree,
            to,
            replace: true,
        } => (&order.holder, tree, runner, to, Root::Replaced, ""),
        Direction::Get { from, to } => {
            let rule = ", which must not exist";
            (runner, from, &order.holder, to, Root::New, rule)
        }
    };
    let to_where = match &order.direction {
        Direction::Put { .. } => "in the runner",
        Direction::Get { .. } => "here",
    };
    let limits = Limits {
        bytes: order.max_bytes.get(),
        entries: ENTRIES,
    };
    let collected = source.collect(from, staging, limits, by, stopped);
    let listed = collected.context(format_args!("collecting {from} failed"))?;
    let entries = listed.len() as u64;
    let bytes = (listed.iter())
        .map(|entry| match entry {
            Entry::Dir { .. } => 0,
            Entry::File { size, .. } => *size,
        })
        .sum();
    // Why the put went short, if it did: a file that couldn't be opened, or the lease's end.
    let mut cut = None;
    let mut listed = listed.into_iter();
    let puts = iter::from_fn(|| {
        if stopped() {
            cut = Some(format!("{to} holds only part of the tree"));
            return None;
        }
        // Each entry with the mode its source sent, which the host's umask may have narrowed in
        // `staging`.
        match listed.next()? {
            Entry::Dir { path, mode } => Some(Put::Dir(path, mode)),
            Entry::File { path, mode, .. } => match File::open(staging.join(path.as_str())) {
                Ok(file) => Some(Put::Read(path, mode, file)),
                Err(error) => {
                    cut = Some(format!("{path} can't be read back on the host: {error}"));
                    None
                }
            },
        }
    });
    let put = sink.put(to, root, puts, by).map_err(|error| {
        format!(
            "putting the tree at {to} {to_where} failed: {error}: the tree's root becomes \
             {to}{rule}"
        )
    });
    match cut {
        Some(cut) => Err(cut),
        None => put.map(|()| (entries, bytes)),
    }
}
