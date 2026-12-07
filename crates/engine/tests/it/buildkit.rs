use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, thread};

use engine::{
    BuildContext, BuildKit, BuildKitConfig, BuildKitHost, ManifestRef, Platform, Recipe, Registry,
    RegistryAddress, RegistryConfig, RegistryTarget, RegistryTargets, RepositoryName, Started,
    finish, sandboxd_tag,
};
use recipe::Given;
use schema::ir::{Image, Sha256Digest};
use schema::sandbox::RelativePath;
use sha2::{Digest as _, Sha256};
use stdx::Deadline;
use test_support::{TestDir, docker};

use crate::registry::{EnvGuard, LiveRegistry, docker_ok};

#[test]
fn buildkit_host_parsing() {
    let unix = BuildKitHost::try_from("unix:///run/buildkit/buildkitd.sock".to_owned()).unwrap();
    assert_eq!(
        unix,
        BuildKitHost::Unix(PathBuf::from("/run/buildkit/buildkitd.sock"))
    );
    assert_eq!(unix.to_string(), "unix:///run/buildkit/buildkitd.sock");

    let tcp = BuildKitHost::try_from("tcp://127.0.0.1:1234".to_owned()).unwrap();
    assert_eq!(
        tcp,
        BuildKitHost::Tcp(RegistryAddress::try_from("127.0.0.1:1234".to_owned()).unwrap())
    );
    assert_eq!(tcp.to_string(), "tcp://127.0.0.1:1234");

    assert_eq!(
        BuildKitHost::try_from("tcp://BuildKit.Internal:1234".to_owned())
            .unwrap()
            .to_string(),
        "tcp://buildkit.internal:1234"
    );
    assert_eq!(
        BuildKitHost::try_from("tcp://[::1]:1234".to_owned())
            .unwrap()
            .to_string(),
        "tcp://[::1]:1234"
    );

    for bad in [
        "",
        "unix://relative.sock",
        "unix:///",
        "unix:////run/buildkit/buildkitd.sock",
        "unix:///run//buildkit/buildkitd.sock",
        "unix:///run/buildkit/",
        "unix:///run/buildkit/sock with space",
        "tcp://127.0.0.1",
        "tcp://[::1]",
        "tcp://127.0.0.1:0",
        "http://127.0.0.1:1234",
        "/run/buildkit/buildkitd.sock",
    ] {
        assert!(
            BuildKitHost::try_from(bad.to_owned()).is_err(),
            "expected `{bad}` to be rejected"
        );
    }
}

#[test]
fn registry_targets_deduplication_and_scheme_isolation() {
    let loopback_reg = Registry::loopback_http(RegistryConfig {
        address: RegistryAddress::try_from("127.0.0.1:5000".to_owned()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap();
    let tls_reg = Registry::new(RegistryConfig {
        address: RegistryAddress::try_from("ghcr.io".to_owned()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap();
    let repo_a = RepositoryName::try_from("pumpkin/a".to_owned()).unwrap();
    let repo_b = RepositoryName::try_from("pumpkin/b".to_owned()).unwrap();

    let t1 = RegistryTarget {
        registry: loopback_reg.clone(),
        repository: repo_a.clone(),
    };
    let t2 = RegistryTarget {
        registry: loopback_reg,
        repository: repo_b,
    };
    let t_https = RegistryTarget {
        registry: tls_reg,
        repository: repo_a,
    };

    let targets = RegistryTargets::new(t1.clone(), vec![t1.clone(), t2.clone(), t2]).unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets.primary().repository.as_str(), "pumpkin/a");

    let mixed = RegistryTargets::new(t1, vec![t_https]);
    assert!(mixed.is_err(), "expected mixed HTTP/HTTPS targets to fail");
}

#[test]
fn sandboxd_tag_determinism() {
    let dir = tempfile::tempdir().unwrap();
    let bin1 = dir.path().join("sandboxd");
    let bin2 = dir.path().join("sandboxd-copy");
    let bin3 = dir.path().join("sandboxd-other");
    fs::write(&bin1, b"binary-v1").unwrap();
    fs::write(&bin2, b"binary-v1").unwrap();
    fs::write(&bin3, b"binary-v2").unwrap();

    let tag_a = sandboxd_tag(&[("/sandboxd", &bin1)]).unwrap();
    let tag_b = sandboxd_tag(&[("/sandboxd", &bin2)]).unwrap();
    let tag_c = sandboxd_tag(&[("/sandboxd", &bin3)]).unwrap();
    let tag_path = sandboxd_tag(&[("/usr/bin/sandboxd", &bin1)]).unwrap();

    assert_eq!(tag_a, tag_b);
    assert_ne!(tag_a, tag_c);
    assert_ne!(tag_a, tag_path);

    for bad_path in ["", "relative/sandboxd", "/with space", "/with\nnewline"] {
        assert!(
            sandboxd_tag(&[(bad_path, &bin1)]).is_err(),
            "expected `{bad_path}` to be rejected"
        );
    }
}

#[derive(Clone)]
struct MockResponse {
    status: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn sha256_image(bytes: &[u8]) -> Image {
    let digest = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(bytes)));
    Image::try_from(digest.as_str().to_owned()).unwrap()
}

type RecordedRequests = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

fn spawn_mock_http(
    handler: impl Fn(&str) -> Option<MockResponse> + Send + 'static,
) -> (String, RecordedRequests, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let handle = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_owned();
            let mut req_headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    req_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                }
            }
            if path == "/__shutdown" {
                let mut stream = stream;
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                break;
            }
            seen_bg.lock().unwrap().push((path.clone(), req_headers));
            let mut stream = stream;
            if let Some(resp) = handler(&path) {
                let _ = write!(stream, "HTTP/1.1 {}\r\n", resp.status);
                for (k, v) in &resp.headers {
                    let _ = write!(stream, "{k}: {v}\r\n");
                }
                let _ = write!(stream, "Content-Length: {}\r\n\r\n", resp.body.len());
                let _ = stream.write_all(&resp.body);
            } else {
                let _ = write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
                );
            }
        }
    });
    (addr, seen, handle)
}

fn spawn_mock_server(
    routes: BTreeMap<String, MockResponse>,
) -> (String, RecordedRequests, thread::JoinHandle<()>) {
    spawn_mock_http(move |path| routes.get(path).cloned())
}

fn manifest_fixture(cfg_json: &[u8]) -> (Image, Vec<u8>, Image, Vec<u8>) {
    let cfg = cfg_json.to_vec();
    let cfg_digest = sha256_image(&cfg);
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"digest":"{cfg_digest}"}}}}"#
    )
    .into_bytes();
    let digest = sha256_image(&manifest);
    (digest, manifest, cfg_digest, cfg)
}

fn ok_response(
    content_type: &str,
    extra_headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> MockResponse {
    let mut headers = vec![("Content-Type".to_owned(), content_type.to_owned())];
    headers.extend(extra_headers);
    MockResponse {
        status: "200 OK",
        headers,
        body,
    }
}

fn build_mock_oci_routes(
    blob_addr: &str,
) -> (BTreeMap<String, MockResponse>, Image, Image, Image, Image) {
    let (amd64_digest, amd64_manifest, amd64_cfg_digest, amd64_cfg) =
        manifest_fixture(br#"{"architecture":"amd64","os":"linux"}"#);
    let (arm64_digest, arm64_manifest, arm64_cfg_digest, arm64_cfg) =
        manifest_fixture(br#"{"architecture":"arm64","os":"linux"}"#);
    let (redirect_digest, redirect_manifest, redirect_cfg_digest, _) =
        manifest_fixture(br#"{"architecture":"amd64","os":"linux","variant":"redirect"}"#);
    let index_body =
        br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[]}"#
            .to_vec();
    let index_digest = sha256_image(&index_body);

    let oci = "application/vnd.oci.image.manifest.v1+json";
    let mut routes = BTreeMap::new();
    routes.insert(
        format!("/v2/pumpkin/roles/manifests/{amd64_digest}"),
        ok_response(
            oci,
            vec![(
                "Docker-Content-Digest".to_owned(),
                amd64_digest.as_str().to_owned(),
            )],
            amd64_manifest,
        ),
    );
    routes.insert(
        format!("/v2/pumpkin/roles/blobs/{amd64_cfg_digest}"),
        ok_response("application/json", Vec::new(), amd64_cfg),
    );
    routes.insert(
        format!("/v2/pumpkin/roles/manifests/{arm64_digest}"),
        ok_response(oci, Vec::new(), arm64_manifest),
    );
    routes.insert(
        format!("/v2/pumpkin/roles/blobs/{arm64_cfg_digest}"),
        ok_response("application/json", Vec::new(), arm64_cfg),
    );
    routes.insert(
        format!("/v2/pumpkin/roles/manifests/{index_digest}"),
        ok_response(
            "application/vnd.oci.image.index.v1+json",
            Vec::new(),
            index_body,
        ),
    );
    routes.insert(
        format!("/v2/pumpkin/roles/manifests/{redirect_digest}"),
        ok_response(oci, Vec::new(), redirect_manifest),
    );
    routes.insert(
        format!("/v2/pumpkin/roles/blobs/{redirect_cfg_digest}"),
        MockResponse {
            status: "307 Temporary Redirect",
            headers: vec![(
                "Location".to_owned(),
                format!("http://{blob_addr}/presigned/config"),
            )],
            body: Vec::new(),
        },
    );
    (
        routes,
        amd64_digest,
        arm64_digest,
        index_digest,
        redirect_digest,
    )
}

#[test]
fn check_manifest_platform_validates_manifest_index_platform_and_blob_redirect() {
    let redirect_cfg = br#"{"architecture":"amd64","os":"linux","variant":"redirect"}"#.to_vec();
    let blob_routes = BTreeMap::from([(
        "/presigned/config".to_owned(),
        ok_response("application/octet-stream", Vec::new(), redirect_cfg),
    )]);
    let (blob_addr, blob_seen, blob_handle) = spawn_mock_server(blob_routes);
    let (routes, amd64_digest, arm64_digest, index_digest, redirect_digest) =
        build_mock_oci_routes(&blob_addr);
    let (addr, _, handle) = spawn_mock_server(routes);

    let registry = Registry::loopback_http(RegistryConfig {
        address: RegistryAddress::try_from(addr.clone()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap();
    let repo = RepositoryName::try_from("pumpkin/roles".to_owned()).unwrap();
    let platform = Platform::sandboxd();

    registry
        .check_manifest_platform(&repo, &amd64_digest, &platform, "sandboxes run")
        .unwrap();

    registry
        .check_manifest_platform(&repo, &redirect_digest, &platform, "sandboxes run")
        .unwrap();
    let blob_reqs = blob_seen.lock().unwrap();
    assert_eq!(blob_reqs.len(), 1);
    assert!(
        !blob_reqs[0]
            .1
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
        "Authorization must not be forwarded on blob redirect"
    );
    drop(blob_reqs);

    let mismatch = registry
        .check_manifest_platform(&repo, &arm64_digest, &platform, "sandboxes run")
        .unwrap_err();
    assert!(mismatch.contains("linux/arm64"), "{mismatch}");
    assert!(mismatch.contains("linux/amd64"), "{mismatch}");

    let index_err = registry
        .check_manifest_platform(&repo, &index_digest, &platform, "sandboxes run")
        .unwrap_err();
    assert!(
        index_err.contains("application/vnd.oci.image.index.v1+json"),
        "{index_err}"
    );

    let missing = sha256_image(b"absent");
    let absent_err = registry
        .check_manifest_platform(&repo, &missing, &platform, "sandboxes run")
        .unwrap_err();
    assert!(
        absent_err.contains("is not in the registry"),
        "{absent_err}"
    );

    let _ = ureq::get(&format!("http://{addr}/__shutdown")).call();
    let _ = ureq::get(&format!("http://{blob_addr}/__shutdown")).call();
    handle.join().unwrap();
    blob_handle.join().unwrap();
}

fn write_stub_buildctl(dir: &Path, body: &str) {
    let path = dir.join("buildctl");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn buildctl_worker_json_parsing_and_platform_check() {
    let dir = TestDir::new();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let _path = EnvGuard::prepend_path(&bin);
    let host = BuildKitHost::try_from("unix:///run/buildkit/buildkitd.sock".to_owned()).unwrap();
    let cfg = || BuildKitConfig { host: host.clone() };

    let args_file = dir.path().join("args.txt");
    write_stub_buildctl(
        &bin,
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\n\
             printf '%s\\n' '[{{\"id\":\"w1\",\"platforms\":[\
             {{\"os\":\"linux\",\"architecture\":\"arm64\",\"variant\":\"v8\"}},\
             {{\"os\":\"linux\",\"architecture\":\"arm64\"}}\
             ]}}]'",
            args_file.display()
        ),
    );
    let bk = BuildKit::connect(cfg(), dir.path()).unwrap();
    assert_eq!(
        fs::read_to_string(&args_file).unwrap(),
        "--addr\nunix:///run/buildkit/buildkitd.sock\ndebug\nworkers\n--format\n{{json .}}\n"
    );

    let dummy_bin = dir.path().join("sandboxd");
    fs::write(&dummy_bin, b"elf").unwrap();
    let reg = Registry::loopback_http(RegistryConfig {
        address: RegistryAddress::try_from("127.0.0.1:5000".to_owned()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap();
    let target = RegistryTarget {
        registry: reg,
        repository: RepositoryName::try_from("pumpkin/sandboxd".to_owned()).unwrap(),
    };
    let err = bk
        .publish_sandboxd(&[("/sandboxd", &dummy_bin)], &target, &|| false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not support `linux/amd64`"), "{err}");
    assert!(err.contains("supported: linux/arm64"), "{err}");

    for (output, needle) in [
        ("[]", "reports no workers"),
        ("null", "reports no workers"),
        ("not-json", "printed invalid JSON"),
    ] {
        write_stub_buildctl(&bin, &format!("printf '%s\\n' '{output}'"));
        let err = BuildKit::connect(cfg(), dir.path()).unwrap_err();
        assert!(err.contains(needle), "expected `{needle}` in `{err}`");
    }

    write_stub_buildctl(&bin, "printf '%s\\n' '[{\"platforms\": null}]'");
    BuildKit::connect(cfg(), dir.path()).unwrap();
}

fn connect_stub_buildkit(dir: &Path, script: &str) -> (EnvGuard, BuildKit) {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path_guard = EnvGuard::prepend_path(&bin);
    write_stub_buildctl(&bin, script);
    let host = BuildKitHost::try_from("unix:///run/buildkit/buildkitd.sock".to_owned()).unwrap();
    let bk = BuildKit::connect(BuildKitConfig { host }, dir).unwrap();
    (path_guard, bk)
}

fn head_digest_ok(digest: &Image) -> MockResponse {
    ok_response(
        "application/vnd.oci.image.manifest.v1+json",
        vec![(
            "Docker-Content-Digest".to_owned(),
            digest.as_str().to_owned(),
        )],
        Vec::new(),
    )
}

fn loopback_registry(addr: &str) -> Registry {
    Registry::loopback_http(RegistryConfig {
        address: RegistryAddress::try_from(addr.to_owned()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap()
}

fn scratch_start(
    bk: &BuildKit,
    targets: &RegistryTargets,
    platform: &Platform,
) -> Result<Started, String> {
    let ctx = BuildContext::default();
    let recipe = Recipe::Text("FROM scratch\n".to_owned());
    bk.start_to_registry(
        &ctx,
        &recipe,
        &Given::default(),
        "pumpkin/role",
        targets,
        platform,
    )
}

#[test]
fn multi_target_lookup_rejects_partial_hit_and_digest_mismatch() {
    let dir = TestDir::new();
    let built_marker = dir.path().join("build-invoked");
    let (_path, bk) = connect_stub_buildkit(
        dir.path(),
        &format!(
            "case \"$*\" in\n\
             *\"debug workers\"*) printf '%s\\n' '[{{\"id\":\"w1\",\"platforms\":[\
             {{\"os\":\"linux\",\"architecture\":\"amd64\"}}]}}]' ;;\n\
             *) touch '{}'; exit 99 ;;\n\
             esac",
            built_marker.display()
        ),
    );
    let (digest_a, digest_c) = (sha256_image(b"manifest-a"), sha256_image(b"manifest-c"));
    let (d_a, d_c) = (digest_a.clone(), digest_c.clone());
    let (addr, _, handle) = spawn_mock_http(move |path| {
        if path.starts_with("/v2/pumpkin/a/manifests/")
            || path.starts_with("/v2/pumpkin/d/manifests/")
        {
            Some(head_digest_ok(&d_a))
        } else if path.starts_with("/v2/pumpkin/c/manifests/") {
            Some(head_digest_ok(&d_c))
        } else {
            None
        }
    });
    let reg = loopback_registry(&addr);
    let pair = |first: &str, second: &str| {
        let mk = |repo: &str| RegistryTarget {
            registry: reg.clone(),
            repository: RepositoryName::try_from(repo.to_owned()).unwrap(),
        };
        RegistryTargets::new(mk(first), vec![mk(second)]).unwrap()
    };
    let platform = Platform::sandboxd();

    for (first, second) in [("pumpkin/a", "pumpkin/b"), ("pumpkin/b", "pumpkin/a")] {
        let err = scratch_start(&bk, &pair(first, second), &platform).unwrap_err();
        assert!(
            err.contains("pumpkin/a") && err.contains(digest_a.as_str()),
            "{err}"
        );
        assert!(err.contains("pumpkin/b"), "{err}");
    }
    let err = scratch_start(&bk, &pair("pumpkin/a", "pumpkin/c"), &platform).unwrap_err();
    assert!(
        err.contains("pumpkin/a") && err.contains(digest_a.as_str()),
        "{err}"
    );
    assert!(
        err.contains("pumpkin/c") && err.contains(digest_c.as_str()),
        "{err}"
    );

    let started = scratch_start(&bk, &pair("pumpkin/a", "pumpkin/d"), &platform).unwrap();
    assert!(matches!(started, Started::Found(b) if b.image() == &digest_a));
    assert!(!built_marker.exists(), "buildctl build must not be invoked");

    let _ = ureq::get(&format!("http://{addr}/__shutdown")).call();
    handle.join().unwrap();
}

#[test]
fn registry_cache_tag_varies_by_platform() {
    let dir = TestDir::new();
    let (_path, bk) = connect_stub_buildkit(
        dir.path(),
        "printf '%s\\n' '[{\"id\":\"w1\",\"platforms\":[\
         {\"os\":\"linux\",\"architecture\":\"amd64\"},\
         {\"os\":\"linux\",\"architecture\":\"arm64\"}\
         ]}]'",
    );
    let digest = sha256_image(b"manifest-any");
    let (addr, seen, handle) = spawn_mock_http(move |path| {
        path.starts_with("/v2/pumpkin/roles/manifests/")
            .then(|| head_digest_ok(&digest))
    });
    let targets = RegistryTargets::single(RegistryTarget {
        registry: loopback_registry(&addr),
        repository: RepositoryName::try_from("pumpkin/roles".to_owned()).unwrap(),
    });
    let amd64 = Platform::sandboxd();
    let arm64 = Platform::try_from("linux/arm64".to_owned()).unwrap();
    for bad in [
        "",
        "linux",
        "linux/",
        "/amd64",
        "linux/arm/v7",
        "linux/amd64\n",
    ] {
        assert!(Platform::try_from(bad.to_owned()).is_err(), "{bad}");
    }

    let Started::Found(built_amd64) = scratch_start(&bk, &targets, &amd64).unwrap() else {
        panic!("expected cache hit for amd64");
    };
    let Started::Found(built_arm64) = scratch_start(&bk, &targets, &arm64).unwrap() else {
        panic!("expected cache hit for arm64");
    };
    assert_ne!(built_amd64.tag(), built_arm64.tag());
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_ne!(reqs[0].0, reqs[1].0);
    drop(reqs);

    let _ = ureq::get(&format!("http://{addr}/__shutdown")).call();
    handle.join().unwrap();
}

struct LiveBuildKit {
    cid: String,
    host: BuildKitHost,
}

impl LiveBuildKit {
    fn start(bin_dir: &Path) -> Self {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let addr = format!("tcp://127.0.0.1:{port}");
        let cid = docker_ok(&[
            "run",
            "--detach",
            "--privileged",
            "--network=host",
            "moby/buildkit:v0.35.1",
            "--addr",
            &addr,
        ]);
        let live = Self {
            cid,
            host: BuildKitHost::try_from(addr).unwrap(),
        };
        fs::create_dir_all(bin_dir).unwrap();
        let buildctl = bin_dir.join("buildctl");
        docker_ok(&[
            "cp",
            &format!("{}:/usr/bin/buildctl", live.cid),
            buildctl.to_str().unwrap(),
        ]);
        fs::set_permissions(&buildctl, fs::Permissions::from_mode(0o755)).unwrap();
        live
    }

    fn connect(&self, state_dir: &Path) -> BuildKit {
        let by = Deadline::after(Duration::from_secs(20));
        while by.remaining().is_some() {
            if let Ok(bk) = BuildKit::connect(
                BuildKitConfig {
                    host: self.host.clone(),
                },
                state_dir,
            ) {
                return bk;
            }
            thread::sleep(Duration::from_millis(100));
        }
        BuildKit::connect(
            BuildKitConfig {
                host: self.host.clone(),
            },
            state_dir,
        )
        .unwrap()
    }
}

impl Drop for LiveBuildKit {
    fn drop(&mut self) {
        let _ = docker()
            .args(["rm", "--force", "--volumes", &self.cid])
            .output();
    }
}

fn build_to_registry(
    bk: &BuildKit,
    ctx: &BuildContext,
    recipe: &Recipe,
    given: &Given<&engine::Built>,
    logical_repo: &str,
    targets: &RegistryTargets,
) -> engine::Built {
    match bk
        .start_to_registry(
            ctx,
            recipe,
            given,
            logical_repo,
            targets,
            &Platform::sandboxd(),
        )
        .unwrap()
    {
        Started::Found(built) => built,
        Started::Building(building) => finish(&mut vec![((), building)]).1.unwrap(),
    }
}

fn assert_pushed_role_image(bk: &BuildKit, reg: &Registry, dir: &Path, base_built: &engine::Built) {
    let repo_b = RepositoryName::try_from("pumpkin/role-a".to_owned()).unwrap();
    let repo_c = RepositoryName::try_from("pumpkin/role-b".to_owned()).unwrap();
    let role_ctx_dir = dir.join("role-ctx");
    fs::create_dir_all(role_ctx_dir.join("sub")).unwrap();
    fs::write(
        role_ctx_dir.join("sub/Dockerfile"),
        "ARG WHO\nFROM base AS chosen\nCOPY extra.txt /extra.txt\nLABEL who=$WHO\nFROM scratch AS other\n",
    )
    .unwrap();
    fs::write(role_ctx_dir.join("extra.txt"), "extra\n").unwrap();
    let role_ctx = BuildContext {
        dir: Some(role_ctx_dir),
        mounts: BTreeMap::new(),
    };
    let role_recipe = Recipe::File(RelativePath::try_from("sub/Dockerfile".to_owned()).unwrap());
    let given = Given {
        target: Some(recipe::Stage::try_from("chosen".to_owned()).unwrap()),
        args: BTreeMap::from([("WHO".to_owned(), "pumpkin".to_owned())]),
        contexts: BTreeMap::from([("base".to_owned(), base_built)]),
    };
    let dual_targets = RegistryTargets::new(
        RegistryTarget {
            registry: reg.clone(),
            repository: repo_b.clone(),
        },
        vec![RegistryTarget {
            registry: reg.clone(),
            repository: repo_c.clone(),
        }],
    )
    .unwrap();
    let role_built = build_to_registry(
        bk,
        &role_ctx,
        &role_recipe,
        &given,
        "pumpkin/role",
        &dual_targets,
    );
    for r in [&repo_b, &repo_c] {
        reg.check_manifest_platform(r, role_built.image(), &Platform::sandboxd(), "runs")
            .unwrap();
        assert_eq!(
            reg.manifest_digest(r, ManifestRef::Digest(role_built.image()))
                .unwrap(),
            Some(role_built.image().clone())
        );
    }
}

#[test]
#[ignore = "needs Docker: run cargo xtask live docker"]
fn live_buildkit_builds_and_exports_to_registry() {
    let dir = TestDir::new();
    let live_reg = LiveRegistry::start();
    let bin_dir = dir.path().join("bin");
    let live_bk = LiveBuildKit::start(&bin_dir);
    let _path = EnvGuard::prepend_path(&bin_dir);
    let bk = live_bk.connect(&dir.path().join("bk"));

    let reg = live_reg.client();
    let repo_a = RepositoryName::try_from("pumpkin/base".to_owned()).unwrap();
    let repo_sd = RepositoryName::try_from("pumpkin/sandboxd".to_owned()).unwrap();
    let target = |repository: &RepositoryName| RegistryTarget {
        registry: reg.clone(),
        repository: repository.clone(),
    };

    // 1. Single-target build from Recipe::Text -> OCI zstd manifest (no provenance index) + cache
    // hit.
    let base_ctx_dir = dir.path().join("base-ctx");
    fs::create_dir_all(&base_ctx_dir).unwrap();
    fs::write(base_ctx_dir.join("hello.txt"), "hello-buildctl\n").unwrap();
    let base_ctx = BuildContext {
        dir: Some(base_ctx_dir),
        mounts: BTreeMap::new(),
    };
    let base_recipe = Recipe::Text("FROM scratch\nCOPY hello.txt /hello.txt\n".to_owned());
    let base_targets = RegistryTargets::single(target(&repo_a));
    let base_built = build_to_registry(
        &bk,
        &base_ctx,
        &base_recipe,
        &Given::default(),
        "pumpkin/base",
        &base_targets,
    );
    reg.check_manifest_platform(&repo_a, base_built.image(), &Platform::sandboxd(), "runs")
        .unwrap();
    let cached = bk
        .start_to_registry(
            &base_ctx,
            &base_recipe,
            &Given::default(),
            "pumpkin/base",
            &base_targets,
            &Platform::sandboxd(),
        )
        .unwrap();
    assert!(matches!(cached, Started::Found(b) if b.image() == base_built.image()));

    // 2. Two-target build with Recipe::File in subdir, target, build-arg, AND named context.
    assert_pushed_role_image(&bk, &reg, dir.path(), &base_built);

    // 3. publish_sandboxd builds FROM scratch, exports cleanly, and hits cache on retry.
    let fake_sd = dir.path().join("fake-sandboxd");
    fs::write(&fake_sd, b"sandboxd-bytes").unwrap();
    let sd_target = target(&repo_sd);
    let sd_ref = bk
        .publish_sandboxd(&[("/sandboxd", &fake_sd)], &sd_target, &|| false)
        .unwrap();
    let sd_digest = Image::try_from(sd_ref.split_once('@').unwrap().1.to_owned()).unwrap();
    reg.check_manifest_platform(&repo_sd, &sd_digest, &Platform::sandboxd(), "runs")
        .unwrap();
    let sd_ref_cached = bk
        .publish_sandboxd(&[("/sandboxd", &fake_sd)], &sd_target, &|| false)
        .unwrap();
    assert_eq!(sd_ref, sd_ref_cached);
}
