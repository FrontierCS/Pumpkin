use std::fs;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use carrier::attested::Listener;
use decision::{Action, Outcome};
use schema::sandbox::RESULT_MAX_BYTES;
use stdx::Context;

use super::owner::Phase;
use super::trees::Destination;
use super::{Owner, linux, routing};
use crate::task::Bodies;
use crate::{Host, Runtime, Stopped};

pub(crate) fn run<'p, H: Host + Sync>(
    runtime: &mut Runtime<'_, H>,
    sandboxes: &mut crate::sandbox::Sandboxes<'p, H>,
    ownership: (
        crate::record::claim::Journal<crate::record::claim::Disk<'_, H>>,
        crate::sandbox::Inventory,
    ),
    bodies: &Bodies<'_>,
    controls: crate::sandbox::Controls<'p>,
    private: Option<Listener>,
    (core, actions): (decision::Core<'_>, Vec<Action>),
) -> Result<Outcome, Stopped> {
    let clock = runtime.clock.clone();
    let origin = runtime.unix_start;
    let file = runtime
        .log
        .writer()
        .context("opening the run log for append")?;
    let mut late = None;
    let routes = routing::tables(runtime.placed.workflow(), runtime.routes);
    let routing = routing::Routing::new(
        runtime.placed.workflow(),
        &routes,
        std::mem::take(&mut runtime.budgets),
    );
    let mut owner = Owner::new(runtime.placed, bodies, core, routing);
    let completed = linux::with(
        (sandboxes, controls, private),
        ownership,
        &clock,
        origin,
        file,
        &mut late,
        |io| {
            let mut phase = Phase::new(actions);
            loop {
                match phase.advance(&mut owner, runtime, io) {
                    ControlFlow::Continue(next) => phase = next,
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

pub(super) struct Files(pub(super) PathBuf);

impl Destination for Files {
    type Tree = PathBuf;
    type Reader = fs::File;

    fn directory(&mut self, path: &Path) -> Result<Self::Tree, String> {
        let root = self.0.join(path);
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent).context(parent.display())?;
        }
        fs::create_dir(&root).context(root.display())?;
        Ok(root)
    }

    fn readback(&self, path: &Path) -> Result<Vec<u8>, String> {
        let path = self.0.join(path);
        let file = fs::File::open(&path).context(path.display())?;
        let mut bytes = Vec::new();
        file.take(RESULT_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .context(path.display())?;
        Ok(bytes)
    }

    fn staged(&self, path: &Path) -> io::Result<Self::Reader> {
        fs::File::open(self.0.join(path))
    }

    fn discard(&self, root: &Path) -> io::Result<()> {
        fs::remove_dir_all(self.0.join(root))
    }
}
