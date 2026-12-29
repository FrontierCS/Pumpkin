#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::num::NonZeroU64;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

use provider::{
    AssetDigest, Assets, Console, Create, Created, Creator, Each, Found, ImageRef, Listed, Meeting,
    Provider, PublishError, PublishedAsset, Ready, Reservation, Role, RunTag, SandboxId,
    SandboxdRef, Sweep, Tell,
};
use schema::ir::{Asset, AssetFiles, AssetPath, Image, Name, User};
use schema::sandbox::{SOCKET_NAME, SocketDial};
use schema::workflow::{Class, Offers, StartupSeconds};
use serde_json::json;

const NOTHING: &str = "the stand-in provider runs nothing: test only placing, preparing or reaping";

pub struct Sim {
    ready: Ready,
    cpus: u64,
    publishes_assets: bool,
    unheld: Option<&'static str>,
    sandbox: Option<fn(UnixStream)>,
    played: Mutex<Vec<JoinHandle<()>>>,
    // The simulated CPUs that each live reservation holds.
    reserved: Mutex<Vec<(Weak<()>, u64)>>,
}

impl Sim {
    pub fn new() -> Self {
        let offers = Offers {
            cpu_millis: NonZeroU64::new(1 << 20).unwrap(),
            memory_bytes: NonZeroU64::new(1 << 50).unwrap(),
            gpu: None,
            cpu_features: BTreeSet::new(),
            cpu_model: None,
            companions: false,
            assets: false,
        };
        let class = Class {
            offers,
            startup_seconds: StartupSeconds::new(30).unwrap(),
            usd_per_hour: None,
        };
        Self {
            ready: Ready {
                report: json!({ "provider": "sim" }),
                classes: BTreeMap::from([(Name::try_from("sim".to_owned()).unwrap(), class)]),
            },
            cpus: 1 << 10,
            publishes_assets: false,
            unheld: None,
            sandbox: None,
            played: Mutex::default(),
            reserved: Mutex::default(),
        }
    }

    /// Makes each class hold companions, though its sandboxes don't listen.
    #[must_use]
    pub fn offering_companions(mut self) -> Self {
        for class in self.ready.classes.values_mut() {
            class.offers.companions = true;
        }
        self
    }

    fn enable_assets(&mut self) {
        for class in self.ready.classes.values_mut() {
            class.offers.assets = true;
        }
    }

    /// Makes it publish assets, and hold none at `path`.
    #[must_use]
    pub fn holding_no_asset_at(mut self, path: &'static str) -> Self {
        self.enable_assets();
        self.publishes_assets = true;
        self.unheld = Some(path);
        self
    }

    #[must_use]
    pub fn playing(mut self, sandbox: fn(UnixStream)) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    fn played(&self) -> Result<fn(UnixStream), String> {
        self.sandbox.ok_or_else(|| NOTHING.to_owned())
    }

    /// Sets the simulated CPUs that reservations share, 1024 at first.
    #[must_use]
    pub fn with_cpus(self, cpus: u64) -> Self {
        Self { cpus, ..self }
    }
}

// A phase starts only once the one before has ended, so the run holds the most of any.
fn needed(phases: &[Vec<Role>]) -> u64 {
    let needs = |phase: &Vec<Role>| -> u64 {
        (phase.iter())
            .map(|role| {
                role.resources.cpu_millis.get().div_ceil(1000) * u64::from(role.instances.get())
            })
            .sum()
    };
    phases.iter().map(needs).max().unwrap_or(0)
}

impl Sweep for Sim {
    fn delete(&self, _run: &RunTag, ids: &[SandboxId], _tell: &Tell<'_>, each: &mut Each<'_>) {
        // A run that left a session open waits here for good, as only that session's end ends its
        // sandbox.
        for played in mem::take(&mut *self.played.lock().unwrap()) {
            played.join().unwrap();
        }
        for id in ids {
            each(id, Ok(Found::Unsaid));
        }
    }

    fn list(&self, _run: &RunTag) -> Result<Vec<Listed>, String> {
        Ok(Vec::new())
    }
}

impl Provider for Sim {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, _run: &RunTag, phases: &[Vec<Role>]) -> Result<Reservation, String> {
        let needed = needed(phases);
        let mut reserved = stdx::unpoisoned(self.reserved.lock());
        reserved.retain(|(live, _)| live.strong_count() > 0);
        let held: u64 = reserved.iter().map(|(_, cpus)| cpus).sum();
        if held.saturating_add(needed) > self.cpus {
            return Err(format!(
                "the run needs {needed} simulated CPUs, and {held} of the {} are held: run it \
                 once others end",
                self.cpus
            ));
        }
        let live = Arc::new(());
        reserved.push((Arc::downgrade(&live), needed));
        Ok(Reservation::new(live))
    }

    fn fits(&self, phases: &[Vec<Role>]) -> Result<(), String> {
        let needed = needed(phases);
        if needed > self.cpus {
            return Err(format!(
                "the run needs {needed} simulated CPUs, and it has {}: need fewer",
                self.cpus
            ));
        }
        Ok(())
    }

    fn publish_image(
        &self,
        _image: &Image,
        _user: User,
        _sandboxd: &SandboxdRef,
        _assets: &[Asset],
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        self.played()?;
        Ok("image".to_owned().into())
    }

    fn publish_sandboxd(
        &self,
        _path: &Path,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        self.played()?;
        Ok("sandboxd".to_owned().into())
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Local(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        self.publishes_assets.then_some(self)
    }

    fn console(&self, _run: &RunTag, _id: &SandboxId) -> Result<Console, String> {
        Err(NOTHING.to_owned())
    }
}

impl Assets for Sim {
    fn holds(&self, path: &AssetPath) -> Result<(), String> {
        if self.unheld == Some(path.as_str()) {
            return Err(format!(
                "its sandboxes hold none at `{path}`: hold it elsewhere"
            ));
        }
        Ok(())
    }

    fn publish_asset(
        &self,
        _run: &RunTag,
        _digest: &AssetDigest,
        _files: &AssetFiles,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<PublishedAsset, PublishError> {
        Err(NOTHING.to_owned().into())
    }
}

impl Creator<SocketDial> for Sim {
    fn create(&self, create: &Create, dial: SocketDial) -> Result<Created, String> {
        let sandbox = self.played()?;
        let gateway = UnixStream::connect(dial.dir.join(SOCKET_NAME)).unwrap();
        let played = thread::spawn(move || sandbox(gateway));
        self.played.lock().unwrap().push(played);
        Ok(Created {
            id: create.name.to_string().into(),
            phases: Vec::new(),
        })
    }
}
