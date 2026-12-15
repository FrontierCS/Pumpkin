use std::fs;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use carrier::attested::Listener;
use decision::{Action, Outcome};
use schema::sandbox::RESULT_MAX_BYTES;
use stdx::Context;

use super::{Destination, Owner, linux, routing};
use crate::task::Bodies;
use crate::{Host, Runtime, Stopped};

pub(crate) fn run<H: Host + Sync>(
    runtime: &mut Runtime<'_, H>,
    sandboxes: &mut crate::sandbox::Sandboxes<'_, H>,
    journal: crate::record::claim::Journal<crate::record::claim::Disk<'_, H>>,
    bodies: &Bodies<'_>,
    plans: crate::sandbox::Plans<'_>,
    private: Option<Listener>,
    (core, actions): (decision::Core<'_>, Vec<Action>),
) -> Result<Outcome, Stopped> {
    let clock = runtime.clock.clone();
    let origin = runtime.unix_start;
    let file = runtime
        .log
        .handle()
        .try_clone()
        .context("opening the run log for append")?;
    let mut late = None;
    let routes = routing::tables(runtime.placed.workflow(), runtime.routes);
    let routing = routing::Routing::new(&routes, std::mem::take(&mut runtime.budgets));
    let mut owner = Owner::new(
        runtime.placed,
        bodies,
        core,
        Files(runtime.dir.to_owned()),
        routing,
    );
    let completed = linux::with(
        (sandboxes, plans, private),
        journal,
        &clock,
        origin,
        &file,
        &mut late,
        |io| {
            let mut turns = super::owner::Turns::new(actions);
            let result = loop {
                match owner.turn(io, runtime, &mut turns) {
                    Ok(ControlFlow::Continue(())) => {}
                    Ok(ControlFlow::Break(())) => break Ok(()),
                    Err(why) => break Err(why),
                }
            };
            let mut shutdown = owner.shutdown(io, result);
            loop {
                match shutdown {
                    ControlFlow::Continue(drain) => shutdown = owner.drain(io, drain),
                    ControlFlow::Break(done) => break done,
                }
            }
        },
    );
    let settled = owner.settle(&mut runtime.log, late, &mut sandboxes.logged);
    crate::failed_also(completed, settled)?;
    owner
        .outcome()
        .ok_or_else(|| Stopped::Failed("the run ended without a verdict".into()))
}

#[derive(Clone)]
struct Files(PathBuf);

impl Destination for Files {
    type Tree = PathBuf;

    fn directory(&mut self, path: &Path) -> Result<Self::Tree, String> {
        let root = self.0.join(path);
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent).context(parent.display())?;
        }
        fs::create_dir(&root).context(root.display())?;
        Ok(root)
    }

    fn readback(&mut self, path: &Path) -> Result<Vec<u8>, String> {
        let path = self.0.join(path);
        let file = fs::File::open(&path).context(path.display())?;
        let mut bytes = Vec::new();
        file.take(RESULT_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .context(path.display())?;
        Ok(bytes)
    }

    fn staged(&self, path: &Path) -> io::Result<Box<dyn Read>> {
        Ok(Box::new(fs::File::open(self.0.join(path))?))
    }

    fn discard(&self, root: &Path) -> io::Result<()> {
        fs::remove_dir_all(self.0.join(root))
    }
}
