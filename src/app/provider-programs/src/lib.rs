use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use std::{iter, thread};

use engine::{BuildKit, Platform, Registry, RegistryTarget, RepositoryName};
use provider::{
    Assets, CompanionImage, Connected, Connects, Console, Create, Each, ImageRef, Listed, Meeting,
    Provider, PublishError, Ready, Reservation, Role, RunTag, SandboxId, SandboxdRef, Sweep, Tell,
    UnixTime, Unusable,
};
use provider_calls::{Container, User as Runs};
use schema::ir::{self, Asset, CpuFlag, CpuModel, Gpu, Image, Name, User};
use schema::sandbox::{SANDBOXCTL_PATH, SANDBOXD_PATH};
use schema::workflow::{Class, Offers, Resources, StartupSeconds, UsdPerHour};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stdx::{Deadline, unpoisoned};

mod program;
mod said;

use program::Patience;
pub use program::{Executable, Program, Recorded, Settings, Users};
use said::Said;

const MAIN: &str = "main";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Table {
    /// The program, which is one file: its path, such as `./my-cloud`, the name of one that Pumpkin
    /// holds, or `https://<address> <SHA-256>`. Each run keeps the copy that it began with.
    #[cfg_attr(feature = "schemars", schemars(with = "String"))]
    pub program: Executable,
    /// The variables of this machine's environment that it gets, beside HOME and PATH.
    #[serde(default)]
    environment: BTreeSet<String>,
    /// What it is told with each call, as its guide says. Any user of the machine can read them, so
    /// put a secret into one of its `files`.
    #[serde(default)]
    settings: Settings,
    /// The paths of the files that it reads, such as one with a login, each by the setting that
    /// tells it the path.
    #[serde(default)]
    pub files: BTreeMap<Name, PathBuf>,
    /// Where the images of the sandboxes are.
    images: Images,
    /// Whether it can start a runner's companions. Without it, none is placed there that has some,
    /// and the program is never asked for more than one container.
    #[serde(default)]
    companions: bool,
    /// The classes of sandbox that the provider offers roles, by name.
    classes: BTreeMap<Name, SandboxClass>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Images {
    /// The `[registries.<name>]` that holds them, which the provider's platform pulls them from.
    pub registry: Name,
    /// The repository of role images, such as `pumpkin/roles`.
    pub repository: RepositoryName,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SandboxClass {
    /// The most CPU that a role placed in the class may need, in thousandths of a CPU.
    cpu_millis: NonZeroU64,
    /// The most memory that a role placed in the class may need, in bytes.
    memory_bytes: NonZeroU64,
    /// How long a sandbox's start may take, with the first pull of its image.
    startup_seconds: StartupSeconds,
    /// What a sandbox costs. With it, `ls` and a run's summary price the class's sandboxes.
    usd_per_hour: Option<UsdPerHour>,
    /// The GPUs of each sandbox. The class then takes only roles that need them. The program knows
    /// what to ask its platform for by the class's `settings`.
    gpu: Option<Gpu>,
    /// Its CPU's flags. Without it, the class states none.
    #[serde(default)]
    cpu_features: BTreeSet<CpuFlag>,
    /// Its CPU's model, if it always has that one. The class then takes only roles that need it.
    cpu_model: Option<CpuModel>,
    /// What the program is told for a sandbox of the class, over the provider's own settings.
    #[serde(default)]
    settings: Settings,
}

impl Table {
    /// Refuses a setting that names one of `files` too. That of a class would do so for a create
    /// alone, and not for its delete.
    pub fn names_each_once(&self) -> Result<(), String> {
        let of_classes = self.classes.values().map(|class| &class.settings);
        let mut settings = iter::once(&self.settings)
            .chain(of_classes)
            .flat_map(Settings::keys);
        match settings.find(|&setting| self.files.keys().any(|file| file.as_str() == setting)) {
            Some(twice) => Err(format!(
                "`{}` is given `{twice}` by its `settings` and by its `files`: keep one of them",
                self.program.name()
            )),
            None => Ok(()),
        }
    }

    pub fn images(&self) -> &Images {
        &self.images
    }

    pub fn classes(&self) -> BTreeMap<Name, Class> {
        let classes = self.classes.iter().map(|(name, class)| {
            let offers = Offers {
                cpu_millis: class.cpu_millis,
                memory_bytes: class.memory_bytes,
                gpu: class.gpu.clone(),
                cpu_features: class.cpu_features.clone(),
                cpu_model: class.cpu_model.clone(),
                companions: self.companions,
                assets: true,
            };
            let class = Class {
                offers,
                startup_seconds: class.startup_seconds,
                usd_per_hour: class.usd_per_hour,
            };
            (name.clone(), class)
        });
        classes.collect()
    }

    pub fn connect<'e>(
        &self,
        used: &BTreeMap<Name, Users>,
        until: UnixTime,
        programs: &Path,
        registry: Registry,
        buildkit: &'e BuildKit,
    ) -> Result<Programs<'e>, String> {
        let repository = self.images.repository.clone();
        registry.check_repository(&repository)?;
        let recorded = Recorded {
            name: self.program.name(),
            sha256: self.program.kept(programs)?,
            environment: self.environment.clone(),
            settings: self.settings.clone(),
            files: self.files.clone(),
        };
        let mut report = json!(recorded);
        report["runtime"] = Value::from("program");
        let program = recorded.program(programs);
        let program = program.map_err(|(Unusable::Refused(why) | Unusable::Unreached(why))| why)?;
        let image = format!(
            "{}/{repository}@sha256:{}",
            registry.address(),
            "0".repeat(64)
        );
        let classes = used.iter().filter_map(|(name, users)| {
            let class = self.classes.get(name)?;
            Some((name, class, users))
        });
        program.check(&classes.collect::<Vec<_>>(), &image.into(), until)?;
        Ok(Programs {
            program,
            buildkit,
            target: RegistryTarget {
                registry,
                repository,
            },
            classes: self.classes.clone(),
            ready: Ready {
                report,
                classes: self.classes(),
            },
            sandboxes: Mutex::default(),
        })
    }
}

pub struct Programs<'e> {
    program: Program,
    buildkit: &'e BuildKit,
    target: RegistryTarget,
    classes: BTreeMap<Name, SandboxClass>,
    ready: Ready,
    sandboxes: Mutex<Sandboxes>,
}

#[derive(Default)]
struct Sandboxes {
    /// `main`'s first.
    sessions: BTreeMap<String, Vec<Carrying>>,
    /// Until then, something may come of a failed create that a delete wouldn't find.
    settled: BTreeMap<String, Deadline>,
}

const SETTLES_WITHIN: Duration = Duration::from_secs(5);

struct Carrying {
    container: String,
    program: Child,
    said: Said,
}

impl Carrying {
    fn goes_on(&mut self) -> bool {
        matches!(self.program.try_wait(), Ok(None))
    }
}

impl Sweep for Program {
    fn delete(&self, _run: &RunTag, ids: &[SandboxId], tell: &Tell<'_>, each: &mut Each<'_>) {
        self.delete_all(ids, Patience::Once, tell, each);
    }

    /// No program lists any, as a run's record names each before it exists.
    fn list(&self, _run: &RunTag) -> Result<Vec<Listed>, String> {
        Ok(Vec::new())
    }
}

impl Sweep for Programs<'_> {
    fn delete(&self, _run: &RunTag, ids: &[SandboxId], tell: &Tell<'_>, each: &mut Each<'_>) {
        let settled = {
            let settled = &unpoisoned(self.sandboxes.lock()).settled;
            let settled = ids.iter().filter_map(|id| settled.get(id.as_str()));
            settled.filter_map(|settled| settled.remaining()).max()
        };
        thread::sleep(settled.unwrap_or_default());
        let mut ended = Vec::new();
        let mut each = |id: &SandboxId, went: Result<_, _>| {
            // Even if the delete failed, as the sandbox ends with its sessions.
            let sessions = &mut unpoisoned(self.sandboxes.lock()).sessions;
            ended.extend(sessions.remove(id.as_str()).into_iter().flatten());
            each(id, went);
        };
        (self.program).delete_all(ids, Patience::Minutes, tell, &mut each);
        let mut programs: Vec<&mut Child> = ended.iter_mut().map(|it| &mut it.program).collect();
        process::terminate_groups(&mut programs, program::GRACE);
    }

    fn list(&self, _run: &RunTag) -> Result<Vec<Listed>, String> {
        let mut sandboxes = unpoisoned(self.sandboxes.lock());
        let listed = sandboxes.sessions.iter_mut().map(|(id, sessions)| {
            let main = sessions.first_mut();
            Listed {
                id: SandboxId::from(id.clone()),
                ended: !main.is_some_and(Carrying::goes_on),
            }
        });
        Ok(listed.collect())
    }
}

impl Provider for Programs<'_> {
    fn ready(&self) -> &Ready {
        &self.ready
    }

    fn reserve(&self, _run: &RunTag, _phases: &[Vec<Role>]) -> Result<Reservation, String> {
        Ok(Reservation::new(()))
    }

    fn publish_image(
        &self,
        image: &Image,
        user: User,
        sandboxd: &SandboxdRef,
        assets: &[Asset],
        interrupted: &dyn Fn() -> bool,
    ) -> Result<ImageRef, PublishError> {
        let RegistryTarget {
            registry,
            repository,
        } = &self.target;
        registry.check_manifest_platform(
            repository,
            image,
            &Platform::sandboxd(),
            "sandboxes run",
        )?;
        let sandboxd = Path::new(sandboxd.as_str());
        let binaries = [(SANDBOXD_PATH, sandboxd), (SANDBOXCTL_PATH, sandboxd)];
        let whole = (self.buildkit).publish_whole(
            image,
            user,
            (&binaries, assets),
            &self.target,
            interrupted,
        )?;
        Ok(ImageRef::from(whole))
    }

    fn publish_sandboxd(
        &self,
        path: &Path,
        _interrupted: &dyn Fn() -> bool,
    ) -> Result<SandboxdRef, PublishError> {
        Ok(SandboxdRef::from(path.to_string_lossy().into_owned()))
    }

    fn meeting(&self) -> Meeting<'_> {
        Meeting::Connected(self)
    }

    fn assets(&self) -> Option<&dyn Assets> {
        None
    }

    fn console(&self, _run: &RunTag, _id: &SandboxId) -> Result<Console, String> {
        Ok(Console {
            text: String::new(),
        })
    }
}

impl Connects for Programs<'_> {
    fn id(&self, create: &Create) -> SandboxId {
        SandboxId::from(format!("{}.{}", create.run, create.name))
    }

    fn settled(&self, create: &Create) -> UnixTime {
        let after = program::OVERDUE + program::GRACE + SETTLES_WITHIN;
        create.by.saturating_add(after)
    }

    fn said(&self, id: &SandboxId, container: &ir::Container) -> String {
        let said = {
            let sandboxes = unpoisoned(self.sandboxes.lock());
            let mut sessions = sandboxes.sessions.get(id.as_str()).into_iter().flatten();
            let session = sessions.find(|it| it.container == container.to_string());
            session.map(|it| it.said.clone())
        };
        // The program of a lost session has exited, or is about to, and knows why.
        said.map_or_else(String::new, |said| said.whole(Duration::from_millis(100)))
    }

    fn connect(
        &self,
        create: &Create,
        companions: &[CompanionImage],
        interrupted: &dyn Fn() -> bool,
        tell: &dyn Fn(&str),
    ) -> Result<Connected, String> {
        let id = self.id(create).as_str().to_owned();
        let class = (self.classes.get(&create.class))
            .ok_or_else(|| format!("class `{}` is none of the provider's", create.class))?;
        let Resources {
            cpu_millis,
            memory_bytes,
        } = create.role.resources;
        let asked = provider_calls::Create {
            settings: &self.program.settings_for(class),
            id: id.clone(),
            containers: containers(
                (&create.image, create.role.user, companions),
                (create.by, create.hard_end),
                (create.ops, create.model),
            ),
            cpu_millis: cpu_millis.get(),
            memory_bytes: NonZeroU64::from(memory_bytes).get(),
            until_unix_seconds: create.hard_end.since_epoch().as_secs(),
        };
        if let Err(why) = self.program.create(asked, create.by, interrupted, tell) {
            let settled = Deadline::after(SETTLES_WITHIN);
            unpoisoned(self.sandboxes.lock())
                .settled
                .insert(id, settled);
            let seconds = |time: UnixTime| time.since_epoch().as_secs();
            if seconds(UnixTime::of(SystemTime::now())?) < seconds(create.by) {
                return Err(why);
            }
            return Err(format!(
                "{why}; if it needs longer, as to pull an image for the first time, raise class `{}`'s \
                 `startup_seconds`",
                create.class
            ));
        }
        let names = [MAIN].into_iter();
        let names = names.chain(companions.iter().map(|it| it.name.as_str()));
        let mut streams = Vec::new();
        for name in names {
            let (stream, program, said) = self.program.session(&id, name)?;
            streams.push(stream);
            // Before the next can fail, as the delete then ends those that are here.
            let sessions = &mut unpoisoned(self.sandboxes.lock()).sessions;
            let sessions = sessions.entry(id.clone()).or_default();
            sessions.push(Carrying {
                container: name.to_owned(),
                program,
                said,
            });
        }
        let main = streams.remove(0);
        Ok(Connected {
            main,
            companions: streams,
        })
    }
}

fn containers(
    (image, user, companions): (&ImageRef, User, &[CompanionImage]),
    (by, until): (UnixTime, UnixTime),
    (ops, model): (bool, bool),
) -> Vec<Container> {
    let seconds = |time: UnixTime| time.since_epoch().as_secs().to_string();
    let mut serve = vec![SANDBOXD_PATH.to_owned(), "serve".to_owned()];
    serve.extend(["--by-unix-seconds".to_owned(), seconds(by)]);
    serve.extend(["--until-unix-seconds".to_owned(), seconds(until)]);
    serve.extend((!companions.is_empty()).then(|| "--companions".to_owned()));
    let mut own = serve.clone();
    own.extend(ops.then(|| "--ops".to_owned()));
    own.extend(model.then(|| "--model".to_owned()));
    let container = |name: &str, image: &ImageRef, user: User, command: &[String]| Container {
        name: name.to_owned(),
        image: image.as_str().to_owned(),
        user: Runs {
            uid: user.uid.get(),
            gid: user.gid.get(),
        },
        command: command.to_vec(),
    };
    let main = container(MAIN, image, user, &own);
    let companions = companions.iter();
    let companions = companions.map(|it| container(it.name.as_str(), &it.image, it.user, &serve));
    [main].into_iter().chain(companions).collect()
}
