use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;

use carrier::{Dialer, GatewayAddress, Listener};
use containerd_provider::Containerd;
use ec2::Ec2;
use embedded::Embedded;
use engine::{BuildKit, BuildKitConfig, Registry, RegistryTarget};
use lang::SourceMap;
use modal::Modal;
use placement::{ByProvider, Placed};
use progress::ending::{Printed, closing, end, follow, followed, following};
use provider::{Provider, RunTag};
use runtime::{Budgets, ModelRoutes, Record, Recorded, Run, System, TokenPrices};
use rustix::process::{Resource, Signal};
use schema::ir::{ModelName, Name};
use schema::words::counted;
use schema::workflow::{ByRole, Class, ParseErrors, Workflow};
use stdx::Context;
use task::{Bodies, Sources, arg_flags};
use voice::paint::{self, Paint};
use voice::{Exit, advise, next, print, say, say_painted};
use workspace::{Workspace, absolute_utf8};

use crate::driver::{Driver, Handoff};
use crate::{cli, driver, runs_dir};

pub fn start(id: &RunTag, run: &cli::Run) -> Result<Exit, String> {
    let (_, runs) = runs_dir(run.recording.runs())?;
    let mut args: Vec<OsString> = vec!["run".into()];
    match &run.recording {
        cli::Recording::Here(None) => {}
        cli::Recording::Here(Some(_)) => args.extend(["--runs".into(), runs.clone().into()]),
        cli::Recording::On(name) => {
            args.extend(["--controller".into(), name.to_string().into()]);
        }
    }
    if let Some(config) = &run.config {
        args.extend(["--config".into(), config.into()]);
    }
    args.extend(arg_flags(&run.args).map(OsString::from));
    args.extend(["--".into(), run.entry.path().into()]);
    let handoff = Driver::spawn(id, &args)?.started(Path::new(&runs))?;
    let named = &next::At::Runs(runs);
    match handoff {
        Handoff::Started(record) => {
            let id = record.id();
            say(format_args!("run {id} started"));
            if let Some(printed) = run.wait {
                following(&record, "run");
                let ending = followed(&record)?;
                return end(&record, &ending, printed, named);
            }
            if let cli::Recording::Here(_) = run.recording {
                advise("follow it", &next::of_run("wait", named, id));
                advise("stop it", &next::of_run("cancel", named, id));
            }
            print(format!("{id}\n").as_bytes()).context(format_args!(
                "run {id} has started, but printing its id failed"
            ))?;
            Ok(Exit::Success)
        }
        Handoff::Ended(status, record) => {
            let printed = run.wait.unwrap_or(Printed::Nothing);
            // The client follows a controller's record and gives commands for its own machine.
            let local = match run.recording {
                cli::Recording::Here(_) => record.as_ref(),
                cli::Recording::On(_) => None,
            };
            unstarted(status, local, named, printed)
        }
    }
}

fn unstarted(
    status: ExitStatus,
    record: Option<&Record>,
    runs: &next::At,
    printed: Printed,
) -> Result<Exit, String> {
    if status.code().is_some() {
        if let Some(record) = record {
            let recorded = record.dir().join("outcome.json");
            if recorded.try_exists().context(recorded.display())? {
                printed.print(record.dir())?;
            }
        }
        return Ok(Exit::Failure);
    }
    let ended = format!("the driver ended before the run started, by {status}");
    match record {
        None => Err(ended),
        Some(record) => {
            say(ended);
            follow(record, "run", runs, printed)
        }
    }
}

fn recorded_args(run: &cli::Run) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let paths = [
        ("--runs", run.recording.runs()),
        ("--config", run.config.as_deref()),
    ];
    for (flag, path) in paths {
        if let Some(path) = path {
            let what = format!("the path that `{flag}` names");
            words.extend([flag.to_owned(), absolute_utf8(path, &what)?]);
        }
    }
    words.extend(arg_flags(&run.args));
    words.push(absolute_utf8(run.entry.path(), "the entry")?);
    Ok(words)
}

pub fn driver_run(driver: cli::Driver) -> Result<Exit, String> {
    let (id, run) = driver_started(driver)?;
    let words = recorded_args(&run)?;
    // A client says how to run a job again, and `operator_args` holds that for it.
    let (again, unit, operator_args) = match &run.recording {
        cli::Recording::Here(_) => (Some(next::run_again(&words)), None, None),
        cli::Recording::On(_) => {
            let unit = format!("{}.service", controller_host::unit_name(&id));
            let operator_args = controller_host::operator_args(&id)?;
            (None, Some(unit), Some(operator_args))
        }
    };
    let (runs, _) = runs_dir(run.recording.runs())?;
    let config = (run.config.as_ref())
        .map_or_else(config::default_path, |config| Ok(PathBuf::from(config)))?;
    let sandboxd = embedded::path(Embedded::Sandboxd).map_err(|error| {
        format!("a run's sandboxes run the `sandboxd` that `pumpkin` embeds: {error}")
    })?;
    let caught = stdx::signal::catch(&[Signal::INT, Signal::TERM, Signal::HUP]);
    caught.context("setting the handlers of SIGINT, SIGTERM and SIGHUP failed")?;
    let mut buildkit = None;
    let prepared = build_local(&id, &run, &config, &mut buildkit);
    let Prepared {
        placed,
        placed_on,
        sources,
        gateway,
        servings,
        budgets,
        prices,
    } = prepared.map_err(|error| refused(error, again.as_deref()))?;
    let private = gateway
        .as_ref()
        .map(|address| listen(address, &config))
        .transpose()?;
    let on = placed_on.as_ref().map(Connected::provider);
    let kept = Recorded {
        operator_args: operator_args.as_deref(),
        args: &words,
        prices: &prices,
        sources: sources.texts(),
    };
    let models = ModelRoutes {
        servings: &servings,
        budgets,
    };
    let prepared = Run::prepare(&System, placed, on, Path::new(&runs), id, models, kept)?;
    let (id, dir) = (prepared.id().to_owned(), prepared.dir().to_owned());
    if let cli::Recording::Here(_) = run.recording {
        say(format_args!("run {id} records into {}", dir.display()));
    }
    say_publishing(&id, &placed_on);
    driver::locked(&id)?;
    let dialer = Dialer::new(tls::Client::trusting_roots(webpki_roots::TLS_SERVER_ROOTS));
    let bodies = Bodies::new(&sources, &run.args);
    let executed = prepared.execute(
        &sandboxd,
        private.as_ref(),
        &dialer,
        &bodies,
        || driver::announce(&dir),
        || driver::used(unit.as_deref()),
    );
    if let Err(stopped) = executed {
        if let Some(again) = &again {
            say(closing(&id, &stopped.to_string(), &dir));
            advise("run it again", again);
        }
        return Ok(Exit::Failure);
    }
    Ok(Exit::Success)
}

fn say_publishing(id: &str, placed_on: &ByProvider<Connected<'_>>) {
    let pushed = placed_on.iter().filter(|(_, connected)| connected.pushes());
    let pushing: Vec<String> = pushed.map(|(name, _)| format!("`{name}`")).collect();
    if pushing.is_empty() {
        return;
    }
    let providers = if pushing.len() == 1 {
        "provider"
    } else {
        "providers"
    };
    say(format_args!(
        "publishing run {id}'s images on {providers} {}: it starts once they are there",
        pushing.join(", ")
    ));
}

fn driver_started(driver: cli::Driver) -> Result<(RunTag, cli::Run), String> {
    let cli::Driver { run_pid, id, run } = driver;
    driver::die_with_run(run_pid)?;
    rustix::thread::set_name(driver::NAME).context("naming the driver failed")?;
    // Each of the driver's sessions holds descriptors open while its sandbox lasts. The driver
    // never calls `select`, so it takes its hard limit, as systemd's `LimitNOFILE=` doc advises:
    // https://github.com/systemd/systemd/blob/ca78951bd398e191ebc4550710e33ef34190514e/man/systemd.exec.xml#L1179
    // Its children inherit the limit, as Buck2's do. A child meets a descriptor past 1023 only by
    // opening that many itself:
    // https://github.com/facebook/buck2/blob/e3dc98f84acf5f70c40b857819556baa7ec9c929/app/buck2_common/src/rlimits.rs#L42
    let mut limit = rustix::process::getrlimit(Resource::Nofile);
    limit.current = limit.maximum;
    let raised = rustix::process::setrlimit(Resource::Nofile, limit);
    raised.context("raising the driver's soft limit on open files to its hard limit failed")?;
    let Ok(cli::Command::Run(run)) = cli::parse(run) else {
        let refused = "the driver was asked for something other than `pumpkin run` asks of it: \
                       start a run with `pumpkin run`";
        return Err(refused.to_owned());
    };
    Ok((id, run))
}

struct Prepared<'e> {
    placed: Placed,
    placed_on: ByProvider<Connected<'e>>,
    sources: Sources,
    gateway: Option<GatewayAddress>,
    servings: ByRole<Vec<route::Serving>>,
    budgets: Budgets,
    prices: BTreeMap<ModelName, TokenPrices>,
}

fn build_local<'e>(
    id: &RunTag,
    run: &cli::Run,
    config: &Path,
    buildkit: &'e mut Option<BuildKit>,
) -> Result<Prepared<'e>, String> {
    let offered = match &run.recording {
        cli::Recording::Here(_) => Offered::Here {
            entry: Path::new(run.entry.path()),
            config,
        },
        cli::Recording::On(name) => Offered::Controller { name },
    };
    task::checked(&run.entry, &run.args, |task| {
        build(id, task, config, &offered, buildkit)
    })?
    .map_err(|problems| task::problems(&run.entry, &problems))
}

fn connect_remote<'e>(
    remote: &config::RemoteKind,
    buildkit: &'e BuildKit,
) -> Result<(Connected<'e>, RegistryTarget), String> {
    match remote {
        config::RemoteKind::Ec2 { settings, registry } => {
            let workspace = Workspace::find()?;
            let registry = Registry::new(registry.clone())?;
            let target = RegistryTarget {
                registry: registry.clone(),
                repository: settings.images().roles.clone(),
            };
            let ec2 = Ec2::connect(settings, registry, buildkit, &workspace)?;
            Ok((Connected::Ec2(ec2), target))
        }
        config::RemoteKind::Modal { settings, registry } => {
            let registry = Registry::new(registry.clone())?;
            let target = RegistryTarget {
                registry: registry.clone(),
                repository: settings.images().repository.clone(),
            };
            let modal = Modal::connect(settings, registry, &Workspace::find()?)?;
            Ok((Connected::Modal(modal), target))
        }
    }
}

fn build_containerd_images(
    id: &RunTag,
    images: task::TaskImages<'_>,
    placed: Placed,
    buildkit: &BuildKit,
    containerd: Arc<containerd::Client>,
    offered: &Offered<'_>,
) -> Result<Result<(Placed, Sources), lang::Problems>, String> {
    let mode = |hold| task::BuildMode::Local {
        buildkit,
        containerd,
        hold,
    };
    let built = match offered {
        Offered::Here { .. } => images.build(placed, mode(&mut ()))?,
        Offered::Controller { .. } => {
            let mut hold = controller_host::LocalHold::start(id)?;
            let built = images.build(placed, mode(&mut hold))?;
            if let Ok((_, _, tags)) = &built {
                hold.hold_images(tags.keys())?;
            }
            built
        }
    };
    Ok(built.map(|(placed, sources, _)| (placed, sources)))
}

fn connect_buildkit(config: BuildKitConfig, offered: &Offered<'_>) -> Result<BuildKit, String> {
    let workspace = Workspace::find()?;
    let buildkit = BuildKit::connect(config, &workspace.buildkit())?;
    let staging = match offered {
        Offered::Here { .. } => None,
        Offered::Controller { .. } => controller_host::staging_dir(workspace.parent())?,
    };
    Ok(match staging {
        Some(staging) => buildkit.with_staging_dir(staging),
        None => buildkit,
    })
}

type BuiltExecution<'e> = (
    ByProvider<Connected<'e>>,
    Option<GatewayAddress>,
    Result<(Placed, Sources), lang::Problems>,
);

fn prepare_local<'e>(
    id: &RunTag,
    task: task::Task<'_>,
    bk_config: BuildKitConfig,
    cd_config: &config::ContainerdConfig,
    provider: Name,
    offered: &Offered<'_>,
    buildkit_slot: &'e mut Option<BuildKit>,
) -> Result<BuiltExecution<'e>, String> {
    containerd_provider::HOST
        .check(&task.workflow, &provider)
        .map_err(|errors| misplaced(errors, &task.source_map, offered))?;
    let buildkit = buildkit_slot.insert(connect_buildkit(bk_config, offered)?);
    buildkit.check_containerd_worker(&cd_config.namespace)?;
    let client = Arc::new(
        containerd::Client::connect(&cd_config.socket, &cd_config.namespace)
            .context(format_args!("reaching provider `{provider}` failed"))?,
    );
    let workspace = Workspace::find()?;
    let local = Containerd::connect(Arc::clone(&client), &workspace.provider("containerd"))
        .context(format_args!("reaching provider `{provider}` failed"))?;
    let (placed, placed_on) = placement::place(
        task.workflow,
        BTreeMap::from([(provider, Connected::Containerd(local))]),
        |c| placement::Offer {
            classes: &c.provider().ready().classes,
            policy: containerd_provider::HOST.policy,
        },
    )
    .map_err(|errors| misplaced(errors, &task.source_map, offered))?;
    check_fits(&placed, &placed_on, &task.source_map, offered)?;
    let built = build_containerd_images(id, task.images, placed, buildkit, client, offered)?;
    Ok((placed_on, None, built))
}

fn prepare_remote<'e>(
    task: task::Task<'_>,
    bk_config: BuildKitConfig,
    providers: &config::Providers<config::RemoteKind>,
    gateway: &config::Gateway,
    offered: &Offered<'_>,
    buildkit_slot: &'e mut Option<BuildKit>,
) -> Result<BuiltExecution<'e>, String> {
    let (placed, selected, private) =
        select_remote(task.workflow, &task.source_map, providers, gateway, offered)?;
    let buildkit = buildkit_slot.insert(connect_buildkit(bk_config, offered)?);
    let (placed_on, targets) = selected
        .try_map(|name, remote| {
            connect_remote(remote, buildkit)
                .context(format_args!("reaching provider `{name}` failed"))
        })?
        .unzip();
    check_fits(&placed, &placed_on, &task.source_map, offered)?;
    let built = task
        .images
        .build(
            placed,
            task::BuildMode::Remote {
                buildkit,
                provider_targets: &targets,
            },
        )?
        .map(|(placed, sources, _)| (placed, sources));
    Ok((placed_on, private, built))
}

fn build<'e>(
    id: &RunTag,
    task: task::Task<'_>,
    config: &Path,
    offered: &Offered<'_>,
    buildkit: &'e mut Option<BuildKit>,
) -> Result<Result<Prepared<'e>, lang::Problems>, String> {
    let config::Config {
        execution,
        gateway,
        upstreams,
    } = config::read(config)?;
    let config::Models {
        servings,
        budgets,
        prices,
    } = upstreams.models(&task.workflow).context(offered.source())?;
    let (placed_on, private, built) = match execution {
        config::Execution::Local {
            buildkit: bk_config,
            containerd,
            provider,
        } => prepare_local(
            id,
            task,
            bk_config,
            &containerd,
            provider,
            offered,
            buildkit,
        )?,
        config::Execution::Remote {
            buildkit: bk_config,
            providers,
        } => prepare_remote(task, bk_config, &providers, &gateway, offered, buildkit)?,
    };
    let (placed, sources) = match built {
        Ok(built) => built,
        Err(problems) => return Ok(Err(problems)),
    };
    Ok(Ok(Prepared {
        placed,
        placed_on,
        sources,
        gateway: private,
        servings,
        budgets,
        prices,
    }))
}

fn check_fits(
    placed: &Placed,
    placed_on: &ByProvider<Connected<'_>>,
    source_map: &SourceMap,
    offered: &Offered<'_>,
) -> Result<(), String> {
    let fits = runtime::fits(placed, &placed_on.as_ref().map(Connected::provider));
    fits.context(offered.source())?.map_err(|errors| {
        let running = format!("running the workflow's roles on {}", offered.providers());
        problems(errors, source_map, offered, &running)
    })
}

struct Declaration<'a> {
    remote: &'a config::RemoteKind,
    classes: BTreeMap<Name, Class>,
    policy: placement::Policy,
}

fn select_remote<'a>(
    workflow: Workflow,
    source_map: &SourceMap,
    providers: &'a config::Providers<config::RemoteKind>,
    gateway: &config::Gateway,
    offered: &Offered<'_>,
) -> Result<
    (
        Placed,
        ByProvider<&'a config::RemoteKind>,
        Option<GatewayAddress>,
    ),
    String,
> {
    let mut declarations = BTreeMap::new();
    for (name, remote) in providers.by_name() {
        let (classes, policy) = match remote {
            config::RemoteKind::Ec2 { settings, .. } => (settings.classes(), ec2::POLICY),
            config::RemoteKind::Modal { settings, .. } => (settings.classes(), modal::POLICY),
        };
        declarations.insert(
            name.clone(),
            Declaration {
                remote,
                classes,
                policy,
            },
        );
    }
    let (placed, selected) = placement::place(workflow, declarations, |d| placement::Offer {
        classes: &d.classes,
        policy: d.policy,
    })
    .map_err(|errors| misplaced(errors, source_map, offered))?;
    let selected = selected.map(|d| d.remote);
    let private: Vec<_> = selected
        .iter()
        .filter_map(|(name, remote)| match remote {
            config::RemoteKind::Ec2 { .. } => Some(format!("`{name}`")),
            config::RemoteKind::Modal { .. } => None,
        })
        .collect();
    let address = if private.is_empty() {
        None
    } else {
        let s = if private.len() == 1 { "" } else { "s" };
        Some(gateway.private.ok_or_else(|| format!(
            "{}: roles are placed on provider{s} {}, whose sandboxes dial the gateway on a private \
             network, but `[gateway]` names no `private` address: name the address of this \
             machine's that they dial", offered.source(), private.join(", ")
        ))?)
    };
    Ok((placed, selected, address))
}

pub fn check_placement(
    workflow: Workflow,
    source_map: &SourceMap,
    execution: &config::Execution,
    gateway: &config::Gateway,
    entry: &Path,
    config: &Path,
) -> Result<(), String> {
    let offered = Offered::Here { entry, config };
    match execution {
        config::Execution::Local { provider, .. } => containerd_provider::HOST
            .check(&workflow, provider)
            .map_err(|errors| misplaced(errors, source_map, &offered)),
        config::Execution::Remote { providers, .. } => {
            select_remote(workflow, source_map, providers, gateway, &offered).map(drop)
        }
    }
}

enum Connected<'e> {
    Containerd(Containerd),
    Ec2(Ec2<'e>),
    Modal(Modal),
}

impl Connected<'_> {
    fn provider(&self) -> &dyn Provider {
        match self {
            Self::Containerd(containerd) => containerd,
            Self::Ec2(ec2) => ec2,
            Self::Modal(modal) => modal,
        }
    }

    fn pushes(&self) -> bool {
        match self {
            Self::Containerd(_) => false,
            Self::Ec2(_) | Self::Modal(_) => true,
        }
    }
}

enum Offered<'a> {
    Here { entry: &'a Path, config: &'a Path },
    Controller { name: &'a config::controller::Name },
}

impl Offered<'_> {
    fn source(&self) -> String {
        match self {
            Self::Here { config, .. } => config.display().to_string(),
            Self::Controller { name } => format!("controller `{name}`"),
        }
    }

    fn providers(&self) -> String {
        match self {
            Self::Here { config, .. } => format!("{}'s providers", config.display()),
            Self::Controller { .. } => "its providers".to_owned(),
        }
    }
}

fn misplaced(errors: ParseErrors, source_map: &SourceMap, offered: &Offered<'_>) -> String {
    let placing = format!(
        "placing the workflow's roles in the classes that {} offer",
        offered.providers()
    );
    problems(errors, source_map, offered, &placing)
}

/// Says each of `errors`, which `doing` met, and returns the line that closes them.
fn problems(
    errors: ParseErrors,
    source_map: &SourceMap,
    offered: &Offered<'_>,
    doing: &str,
) -> String {
    let errors = errors.in_source(|at| source_map.place(at));
    let paint = Paint(paint::styled(&io::stderr()));
    for error in errors.as_slice() {
        say_painted(&paint.error(error));
    }
    let subject = match offered {
        Offered::Here { entry, .. } => entry.display().to_string(),
        Offered::Controller { .. } => offered.source(),
    };
    let count = counted(errors.as_slice().len(), "problem");
    format!("{subject}: {doing} has {count}")
}

fn refused(error: String, again: Option<&str>) -> String {
    let Some(again) = again else {
        return error;
    };
    say(error);
    format!("to run it again: {again}")
}

fn listen(address: &GatewayAddress, config: &Path) -> Result<Listener, String> {
    Listener::bind(address).map_err(|error| {
        format!(
            "{}: {error}: name in `[gateway] private` an address of this machine's where no other \
             run listens",
            config.display()
        )
    })
}
