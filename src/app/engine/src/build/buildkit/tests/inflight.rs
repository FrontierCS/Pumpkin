use std::collections::BTreeMap;
use std::fs::{self, File, Permissions, TryLockError};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use recipe::Given;
use schema::ir::Image;

use super::{
    MockResponse, RecordedRequests, manifest_fixture, ok_response, sha256_image, shutdown,
    spawn_mock_http, start, write_stub_buildctl,
};
use crate::test_env::EnvGuard;
use crate::{
    BuildContext, BuildKit, BuildKitHost, CredentialHelper, Platform, PreparedBuild, Recipe,
    Registry, RegistryAddress, RegistryConfig, RegistryTarget, RegistryTargets, RepositoryName,
    TryStarted,
};

fn start_scratch_registry_build(
    kit: &BuildKit,
    repository: &str,
    targets: &RegistryTargets,
) -> TryStarted {
    start(kit, repository, targets, &Platform::sandboxd()).unwrap()
}

fn finish(building: crate::Building) -> Result<crate::Built, String> {
    let mut running = vec![((), building)];
    loop {
        if let Some(((), result)) = crate::try_finish(&mut running) {
            return result;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

type DynamicRoutes = Arc<Mutex<BTreeMap<String, MockResponse>>>;

fn spawn_dynamic_registry() -> (
    String,
    DynamicRoutes,
    RecordedRequests,
    thread::JoinHandle<()>,
) {
    let routes: DynamicRoutes = Arc::new(Mutex::new(BTreeMap::new()));
    let routes_bg = Arc::clone(&routes);
    let (addr, seen, handle) =
        spawn_mock_http(move |path| routes_bg.lock().unwrap().get(path).cloned());
    (addr, routes, seen, handle)
}

fn install_fake_buildctl(dir: &Path, build_body: &str) -> EnvGuard {
    let bin = dir.join("bin");
    let state = dir.join("state");
    let runtime = dir.join("runtime");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    let body = format!(
        r#"set -eu
STATE="{state}"
if [ "${{1:-}}" = "--addr" ]; then
    shift 2
fi
case "${{1:-}}" in
    debug)
        printf '[{{"id":"w1","platforms":[{{"os":"linux","architecture":"amd64"}}]}}]\n'
        ;;
    build)
        shift
        METADATA=""
        while [ $# -gt 0 ]; do
            if [ "$1" = "--metadata-file" ]; then
                METADATA="$2"
                shift 2
            else
                shift
            fi
        done
        {build_body}
        ;;
    *)
        exit 1
        ;;
esac"#,
        state = state.display(),
    );
    write_stub_buildctl(&bin, &body);
    EnvGuard::set_all(vec![
        ("PATH", EnvGuard::prepended_path(&bin)),
        ("XDG_RUNTIME_DIR", runtime.into_os_string()),
    ])
}

fn connect_fake_buildkit(dir: &Path) -> BuildKit {
    let host = BuildKitHost::try_from("unix:///run/buildkit/test.sock".to_owned()).unwrap();
    BuildKit::connect(host, BTreeMap::new(), &dir.join("buildkit")).unwrap()
}

fn wait_until(timeout: Duration, check: impl Fn() -> bool, what: &str) {
    let deadline = Instant::now() + timeout;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn loopback_targets(addr: &str) -> RegistryTargets {
    let registry = Registry::new(RegistryConfig {
        address: RegistryAddress::try_from(addr.to_owned()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap();
    RegistryTargets::single(RegistryTarget {
        registry,
        repository: RepositoryName::try_from("pumpkin/roles".to_owned()).unwrap(),
    })
}

fn publish_mock_tag(routes: &DynamicRoutes, tag: &str, digest: &Image, manifest: Vec<u8>) {
    routes.lock().unwrap().insert(
        format!("/v2/pumpkin/roles/manifests/{tag}"),
        ok_response(
            "application/vnd.oci.image.manifest.v1+json",
            vec![(
                "Docker-Content-Digest".to_owned(),
                digest.as_str().to_owned(),
            )],
            manifest,
        ),
    );
}

fn read_pid(path: &Path) -> u32 {
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

fn build_count(state: &Path) -> usize {
    fs::read_to_string(state.join("builds"))
        .unwrap()
        .lines()
        .count()
}

fn prepare_three_node_dag(
    ctx_a: &Path,
    file_contents: &str,
) -> (PreparedBuild, PreparedBuild, PreparedBuild) {
    fs::write(ctx_a.join("file.txt"), file_contents).unwrap();
    let platform = Platform::sandboxd();
    let a = PreparedBuild::prepare(
        &BuildContext {
            base: Some(crate::inputs::Source::all(ctx_a.to_owned())),
            mounts: BTreeMap::new(),
        },
        &Recipe::Text("FROM scratch\nCOPY file.txt /file.txt\n".to_owned()),
        &Given::default(),
        "pumpkin/a",
        Some(&platform),
    )
    .unwrap();
    let b = PreparedBuild::prepare(
        &BuildContext::default(),
        &Recipe::Text("FROM a\n".to_owned()),
        &Given {
            contexts: BTreeMap::from([("a".to_owned(), a.tag())]),
            ..Given::default()
        },
        "pumpkin/b",
        Some(&platform),
    )
    .unwrap();
    let c = PreparedBuild::prepare(
        &BuildContext::default(),
        &Recipe::Text("FROM b\n".to_owned()),
        &Given {
            contexts: BTreeMap::from([("b".to_owned(), b.tag())]),
            ..Given::default()
        },
        "pumpkin/c",
        Some(&platform),
    )
    .unwrap();
    (a, b, c)
}

#[test]
fn a_contended_build_rechecks_the_cache_after_acquiring_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let (digest, manifest, _, _) = manifest_fixture(br#"{"architecture":"amd64","os":"linux"}"#);
    let build_body = format!(
        r#"printf 'x\n' >> "$STATE/builds"
        printf '{{"containerimage.digest":"{digest}"}}\n' > "$METADATA"
        printf '1' > "$STATE/started"
        while [ ! -f "$STATE/release" ]; do sleep 0.01; done"#
    );
    let _env = install_fake_buildctl(dir.path(), &build_body);
    let buildkit = connect_fake_buildkit(dir.path());
    let (addr, routes, _, server) = spawn_dynamic_registry();
    let targets = loopback_targets(&addr);
    let input_digest = PreparedBuild::prepare(
        &BuildContext::default(),
        &Recipe::Text("FROM scratch\n".to_owned()),
        &Given::default(),
        "pumpkin/app",
        Some(&Platform::sandboxd()),
    )
    .unwrap()
    .digest()
    .clone();

    let start_build = || start_scratch_registry_build(&buildkit, "pumpkin/app", &targets);
    let TryStarted::Building(first) = start_build() else {
        unreachable!("the first caller must start building");
    };
    wait_until(
        Duration::from_secs(5),
        || state.join("started").exists(),
        "first build to start",
    );

    let TryStarted::Contended(pending) = start_build() else {
        unreachable!("the second caller must wait for the same input lock");
    };
    assert_eq!(build_count(&state), 1);

    publish_mock_tag(&routes, &input_digest.to_string(), &digest, manifest);
    fs::write(state.join("release"), "go").unwrap();

    let built1 = finish(first).unwrap();
    let TryStarted::Found(built2) = buildkit
        .try_start_pending(*pending, &mut (), &|| false)
        .unwrap()
    else {
        unreachable!("the pending build must find the published image");
    };
    assert_eq!(built1.image(), &digest);
    assert_eq!(built2.image(), &digest);
    assert_eq!(build_count(&state), 1);

    let lock_path = dir
        .path()
        .join("runtime/pumpkin/inflight")
        .join(format!("{input_digest}.lock"));
    assert!(lock_path.exists(), "lockfile must not be unlinked");
    assert!(File::open(&lock_path).unwrap().try_lock().is_ok());

    shutdown(&addr);
    server.join().unwrap();
}

#[test]
fn dropping_building_terminates_process_group_and_releases_lock() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let build_body = r#"sleep 30 &
        echo $! > "$STATE/grandchild.pid"
        echo $$ > "$STATE/child.pid"
        : > "$STATE/started"
        wait"#;
    let _env = install_fake_buildctl(dir.path(), build_body);
    let buildkit = connect_fake_buildkit(dir.path());
    let (addr, _, _, server) = spawn_dynamic_registry();
    let targets = loopback_targets(&addr);
    let context = BuildContext::default();
    let recipe = Recipe::Text("FROM scratch\n".to_owned());
    let input_digest = PreparedBuild::prepare(
        &context,
        &recipe,
        &Given::default(),
        "pumpkin/cancel",
        Some(&Platform::sandboxd()),
    )
    .unwrap()
    .digest()
    .clone();

    let TryStarted::Building(building) =
        start_scratch_registry_build(&buildkit, "pumpkin/cancel", &targets)
    else {
        unreachable!("expected Building");
    };
    wait_until(
        Duration::from_secs(5),
        || state.join("started").exists(),
        "child and grandchild pids",
    );
    let (child_pid, grandchild_pid) = (
        read_pid(&state.join("child.pid")),
        read_pid(&state.join("grandchild.pid")),
    );
    let lock_path = dir
        .path()
        .join("runtime/pumpkin/inflight")
        .join(format!("{input_digest}.lock"));
    assert!(matches!(
        File::open(&lock_path).unwrap().try_lock(),
        Err(TryLockError::WouldBlock)
    ));

    drop(building);

    wait_until(
        Duration::from_secs(5),
        || {
            !Path::new("/proc").join(child_pid.to_string()).exists()
                && !Path::new("/proc").join(grandchild_pid.to_string()).exists()
        },
        "child and grandchild processes to exit",
    );
    assert!(File::open(&lock_path).unwrap().try_lock().is_ok());

    shutdown(&addr);
    server.join().unwrap();
}

#[test]
fn prepared_build_digest_propagates_and_invalidates_across_dag() {
    let dir = tempfile::tempdir().unwrap();
    let _env = install_fake_buildctl(dir.path(), "exit 1");
    let buildkit = connect_fake_buildkit(dir.path());

    let ctx_a = dir.path().join("a");
    fs::create_dir_all(&ctx_a).unwrap();
    let (a1, b1, c1) = prepare_three_node_dag(&ctx_a, "v1");
    let (a2, b2, c2) = prepare_three_node_dag(&ctx_a, "v2");
    assert_ne!(a1.digest(), a2.digest());
    assert_ne!(b1.digest(), b2.digest());
    assert_ne!(c1.digest(), c2.digest());

    let (addr, routes, seen, server) = spawn_dynamic_registry();
    let (c_digest, c_manifest, _, _) =
        manifest_fixture(br#"{"architecture":"amd64","os":"linux"}"#);
    publish_mock_tag(&routes, &c1.digest().to_string(), &c_digest, c_manifest);
    let targets = loopback_targets(&addr);

    let found = buildkit
        .probe_registry(&c1, &targets)
        .unwrap()
        .expect("root C should hit registry cache");
    assert_eq!(found.image(), &c_digest);
    assert_eq!(found.tag(), c1.tag());
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].0.ends_with(&c1.digest().to_string()));
    drop(requests);

    assert!(buildkit.probe_registry(&c2, &targets).unwrap().is_none());

    shutdown(&addr);
    server.join().unwrap();
}

fn prepare_drift_build(ctx_dir: &Path, contents: &str) -> PreparedBuild {
    fs::write(ctx_dir.join("file.txt"), contents).unwrap();
    let context = BuildContext {
        base: Some(crate::inputs::Source::all(ctx_dir.to_owned())),
        mounts: BTreeMap::new(),
    };
    let recipe = Recipe::Text("FROM scratch\nCOPY file.txt /file.txt\n".to_owned());
    PreparedBuild::prepare(
        &context,
        &recipe,
        &Given::default(),
        "pumpkin/drift",
        Some(&Platform::sandboxd()),
    )
    .unwrap()
}

#[test]
fn buildkit_file_drift_switches_lock_and_reprobes_new_digest() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let (v2_digest, v2_manifest, _, _) =
        manifest_fixture(br#"{"architecture":"amd64","os":"linux"}"#);
    let build_body = format!(
        r#"printf 'x\n' >> "$STATE/builds"
        printf '{{"containerimage.digest":"{v2_digest}"}}\n' > "$METADATA"
        printf '1' > "$STATE/started"
        while [ ! -f "$STATE/release" ]; do sleep 0.01; done"#
    );
    let _env = install_fake_buildctl(dir.path(), &build_body);
    let buildkit = connect_fake_buildkit(dir.path());
    let (addr, routes, _, server) = spawn_dynamic_registry();
    let targets = loopback_targets(&addr);

    let ctx_dir = dir.path().join("ctx");
    fs::create_dir_all(&ctx_dir).unwrap();
    let prep_v1_cached = prepare_drift_build(&ctx_dir, "v1");
    let prep_v1_build = prepare_drift_build(&ctx_dir, "v1");
    let d1 = prep_v1_cached.digest().clone();

    let d2 = prepare_drift_build(&ctx_dir, "v2").digest().clone();
    assert_ne!(d1, d2);

    publish_mock_tag(&routes, &d2.to_string(), &v2_digest, v2_manifest);
    let TryStarted::Found(found) = buildkit
        .try_start_prepared_to_registry(prep_v1_cached, BTreeMap::new(), targets.clone(), &|| false)
        .unwrap()
    else {
        unreachable!("drifted file already in registry must hit cache");
    };
    assert_eq!(found.image(), &v2_digest);
    assert_eq!(found.tag(), format!("pumpkin/drift:{d2}"));
    assert!(!state.join("builds").exists());

    routes.lock().unwrap().clear();
    let TryStarted::Building(building) = buildkit
        .try_start_prepared_to_registry(prep_v1_build, BTreeMap::new(), targets, &|| false)
        .unwrap()
    else {
        unreachable!("drifted file missing from registry must start building under new lock");
    };
    wait_until(
        Duration::from_secs(5),
        || state.join("started").exists(),
        "drifted build to start",
    );
    let inflight = dir.path().join("runtime/pumpkin/inflight");
    assert!(
        File::open(inflight.join(format!("{d1}.lock")))
            .unwrap()
            .try_lock()
            .is_ok()
    );
    assert!(matches!(
        File::open(inflight.join(format!("{d2}.lock")))
            .unwrap()
            .try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    fs::write(state.join("release"), "go").unwrap();
    let built = finish(building).unwrap();
    assert_eq!(built.tag(), format!("pumpkin/drift:{d2}"));

    shutdown(&addr);
    server.join().unwrap();
}

#[test]
fn buildkit_parent_tag_drift_recomputes_child_digest_before_locking() {
    let dir = tempfile::tempdir().unwrap();
    let _env = install_fake_buildctl(dir.path(), "exit 1");
    let buildkit = connect_fake_buildkit(dir.path());
    let (addr, routes, _, server) = spawn_dynamic_registry();
    let targets = loopback_targets(&addr);

    let ctx_a = dir.path().join("a");
    fs::create_dir_all(&ctx_a).unwrap();
    let (_a1, b1, _c1) = prepare_three_node_dag(&ctx_a, "v1");
    let (a2, b2, _c2) = prepare_three_node_dag(&ctx_a, "v2");

    let (a2_img, a2_manifest, _, _) =
        manifest_fixture(br#"{"architecture":"amd64","os":"linux","a":"v2"}"#);
    let (b2_img, b2_manifest, _, _) =
        manifest_fixture(br#"{"architecture":"amd64","os":"linux","b":"v2"}"#);
    publish_mock_tag(&routes, &a2.digest().to_string(), &a2_img, a2_manifest);
    publish_mock_tag(&routes, &b2.digest().to_string(), &b2_img, b2_manifest);

    let built_a2 = buildkit
        .probe_registry(&a2, &targets)
        .unwrap()
        .expect("A_v2 must hit");

    let TryStarted::Found(found_b) = buildkit
        .try_start_prepared_to_registry(
            b1,
            BTreeMap::from([("a".to_owned(), built_a2)]),
            targets,
            &|| false,
        )
        .unwrap()
    else {
        unreachable!("B must refresh its digest from A_v2 and hit B_v2 in registry");
    };
    assert_eq!(found_b.image(), &b2_img);
    assert_eq!(found_b.tag(), b2.tag());

    shutdown(&addr);
    server.join().unwrap();
}

#[test]
#[ignore = "needs BuildKit: run cargo xtask live containerd"]
fn a_base_image_is_pulled_with_its_registrys_helper() {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("docker-credential-base");
    let login = r#"{"Username":"puller","Secret":"pull-me"}"#;
    fs::write(&helper, format!("#!/bin/sh\necho '{login}'\n")).unwrap();
    fs::set_permissions(&helper, Permissions::from_mode(0o755)).unwrap();
    let _env = EnvGuard::set_all(vec![
        ("PATH", EnvGuard::prepended_path(dir.path())),
        ("XDG_RUNTIME_DIR", dir.path().into()),
    ]);
    let (base, asked, base_end) = spawn_mock_http(|_| {
        Some(MockResponse {
            status: "401 Unauthorized",
            headers: vec![(
                "WWW-Authenticate".to_owned(),
                "Basic realm=\"any\"".to_owned(),
            )],
            body: Vec::new(),
        })
    });
    let (roles, _, _, roles_end) = spawn_dynamic_registry();

    let host = BuildKitHost::try_from(test_support::buildkit_host()).unwrap();
    let address = RegistryAddress::try_from(base.clone()).unwrap();
    let helper = CredentialHelper::try_from("base".to_owned()).unwrap();
    let helpers = BTreeMap::from([(address, helper)]);
    let kit = BuildKit::connect(host, helpers, dir.path()).unwrap();
    let prepared = PreparedBuild::prepare(
        &BuildContext::default(),
        &Recipe::Text(format!("FROM {base}/any@{}\n", sha256_image(b"any"))),
        &Given::default(),
        "pumpkin/based",
        Some(&Platform::sandboxd()),
    )
    .unwrap();
    let targets = loopback_targets(&roles);
    let TryStarted::Building(building) = kit
        .try_start_prepared_to_registry(prepared, BTreeMap::new(), targets, &|| false)
        .unwrap()
    else {
        unreachable!("the registry of roles holds nothing");
    };
    let refused = finish(building).unwrap_err();

    let asked = asked.lock().unwrap();
    let mut headers = asked.iter().flat_map(|(_, headers)| headers);
    assert!(
        headers.any(|(name, _)| name == "authorization"),
        "{refused}"
    );
    drop(asked);
    assert!(
        refused.contains(&format!("registry `{base}` refused")),
        "{refused}"
    );

    for (addr, end) in [(base, base_end), (roles, roles_end)] {
        shutdown(&addr);
        end.join().unwrap();
    }
}
