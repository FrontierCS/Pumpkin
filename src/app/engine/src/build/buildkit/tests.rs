#![expect(clippy::disallowed_methods, reason = "nextest bounds each test")]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, thread};

mod inflight;

use http_client::http::Request;
use process::{Bound, Run};
use recipe::Given;
use schema::ir::{Image, Sha256Digest};
use sha2::{Digest as _, Sha256};
use test_support::TestDir;

use super::{LaunchSpec, local_image_name, local_output_spec, sandboxd_tag};
use crate::build::Scratch;
use crate::registry::Tag;
use crate::test_env::EnvGuard;
use crate::{
    BuildContext, BuildKit, BuildKitConfig, BuildKitHost, CALL_TIMEOUT, Platform, PreparedBuild,
    Recipe, Registry, RegistryAddress, RegistryConfig, RegistryTarget, RegistryTargets,
    RepositoryName, Staging, TryStarted,
};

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
    assert_eq!(targets.primary.repository.as_str(), "pumpkin/a");

    let mixed = RegistryTargets::new(t1, vec![t_https]);
    assert!(mixed.is_err(), "expected mixed HTTP/HTTPS targets to fail");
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
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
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
                if method != "HEAD" {
                    let _ = stream.write_all(&resp.body);
                }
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

fn shutdown(addr: &str) {
    let request = Request::get(format!("http://{addr}/__shutdown"))
        .body(Vec::new())
        .unwrap();
    let timeout = Duration::from_secs(2);
    let response = http_client::live::send_http(request, timeout, timeout).unwrap();
    assert!(response.status().is_success());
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

    shutdown(&addr);
    shutdown(&blob_addr);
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

fn start(
    kit: &BuildKit,
    repository: &str,
    targets: &RegistryTargets,
    platform: &Platform,
) -> Result<TryStarted, String> {
    let prepared = PreparedBuild::prepare(
        &BuildContext::default(),
        &Recipe::Text("FROM scratch\n".to_owned()),
        &Given::default(),
        repository,
        Some(platform),
    )?;
    if let Some(built) = kit.probe_registry(&prepared, targets)? {
        return Ok(TryStarted::Found(built));
    }
    kit.try_start_prepared_to_registry(prepared, BTreeMap::new(), targets.clone(), &|| false)
        .map_err(|e| e.to_string())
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
        let err = start(&bk, "pumpkin/role", &pair(first, second), &platform).unwrap_err();
        assert!(
            err.contains("pumpkin/a") && err.contains(digest_a.as_str()),
            "{err}"
        );
        assert!(err.contains("pumpkin/b"), "{err}");
    }
    let err = start(
        &bk,
        "pumpkin/role",
        &pair("pumpkin/a", "pumpkin/c"),
        &platform,
    )
    .unwrap_err();
    assert!(
        err.contains("pumpkin/a") && err.contains(digest_a.as_str()),
        "{err}"
    );
    assert!(
        err.contains("pumpkin/c") && err.contains(digest_c.as_str()),
        "{err}"
    );

    let started = start(
        &bk,
        "pumpkin/role",
        &pair("pumpkin/a", "pumpkin/d"),
        &platform,
    )
    .unwrap();
    assert!(matches!(started, TryStarted::Found(b) if b.image() == &digest_a));
    assert!(!built_marker.exists(), "buildctl build must not be invoked");

    shutdown(&addr);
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

    let TryStarted::Found(built_amd64) = start(&bk, "pumpkin/role", &targets, &amd64).unwrap()
    else {
        panic!("expected cache hit for amd64");
    };
    let TryStarted::Found(built_arm64) = start(&bk, "pumpkin/role", &targets, &arm64).unwrap()
    else {
        panic!("expected cache hit for arm64");
    };
    assert_ne!(built_amd64.tag(), built_arm64.tag());
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_ne!(reqs[0].0, reqs[1].0);
    drop(reqs);

    shutdown(&addr);
    handle.join().unwrap();
}

#[test]
fn only_the_default_worker_shares_a_containerd_namespace() {
    let dir = TestDir::new();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let _path = EnvGuard::prepend_path(&bin);
    let containerd = r#"{"labels":{"org.mobyproject.buildkit.worker.executor":"containerd","org.mobyproject.buildkit.worker.containerd.namespace":"pumpkin"}}"#;
    let oci = r#"{"labels":{"org.mobyproject.buildkit.worker.executor":"oci"}}"#;
    let shares = |workers: &[&str], namespace: &str| {
        let buildctl = bin.join("buildctl");
        let script = format!("#!/bin/sh\necho '[{}]'\n", workers.join(","));
        fs::write(&buildctl, script).unwrap();
        fs::set_permissions(&buildctl, fs::Permissions::from_mode(0o755)).unwrap();
        let host = "unix:///run/buildkit/buildkitd.sock".to_owned();
        let host = BuildKitHost::try_from(host).unwrap();
        let buildkit = BuildKit::connect(BuildKitConfig { host }, &dir.path().join("state"));
        buildkit.unwrap().check_containerd_worker(namespace).is_ok()
    };
    assert!(shares(&[containerd], "pumpkin"));
    assert!(!shares(&[containerd], "other"));
    assert!(!shares(&[oci, containerd], "pumpkin"));
}

#[test]
fn image_tag_depends_only_on_selected_inputs() {
    use schema::sandbox::RelativePath;

    use crate::inputs::Source;

    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, contents: &str| fs::write(dir.path().join(name), contents).unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::create_dir(dir.path().join("mounted")).unwrap();
    file("src/in", "one");
    let context = BuildContext {
        base: Some(Source {
            dir: dir.path().to_owned(),
            include: Some([RelativePath::from_static("src")].into()),
        }),
        mounts: [(
            RelativePath::from_static("assets/data"),
            dir.path().join("mounted"),
        )]
        .into(),
    };
    let tag = || {
        PreparedBuild::prepare(
            &context,
            &Recipe::Text("FROM scratch\nCOPY src /src\n".to_owned()),
            &Given::default(),
            "pumpkin/selected",
            None,
        )
        .unwrap()
        .tag()
        .to_owned()
    };
    let original = tag();
    file("outside", "omitted");
    file("src/.git", "gitdir: private");
    assert_eq!(original, tag());
    file("src/in", "two");
    let edited = tag();
    assert_ne!(original, edited);
    file("mounted/data", "new");
    assert_ne!(edited, tag());
}

#[test]
fn sandboxd_tag_determinism() {
    let dir = TestDir::new();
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

#[test]
fn local_image_name_holds_the_repository_and_digest() {
    let digest = Tag::try_from("a".repeat(64)).unwrap();
    assert_eq!(
        local_image_name("pumpkin/hello", &digest),
        format!("pumpkin.invalid/pumpkin/hello:{digest}")
    );
}

#[test]
fn registry_targets_deduplicate() {
    let registry = Registry::loopback_http(RegistryConfig {
        address: RegistryAddress::try_from("127.0.0.1:5000".to_owned()).unwrap(),
        credential_helper: None,
        cache: None,
    })
    .unwrap();
    let target = |repository: &str| RegistryTarget {
        registry: registry.clone(),
        repository: RepositoryName::try_from(repository.to_owned()).unwrap(),
    };
    let (a, b) = (target("pumpkin/a"), target("pumpkin/b"));
    let targets = RegistryTargets::new(a.clone(), vec![a, b.clone(), b]).unwrap();
    assert_eq!(targets.len(), 2);
}

#[test]
#[ignore = "needs BuildKit: run cargo xtask live containerd"]
fn pulls_without_the_login_store_that_docker_finds() {
    let dir = TestDir::new();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for store in ["pass", "secretservice"] {
        let store = bin.join(format!("docker-credential-{store}"));
        fs::write(&store, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = EnvGuard::prepend_path(&bin);
    let (tokens, asked, tokens_end) = spawn_mock_http(|_| None);
    let challenge = format!("Bearer realm=\"http://{tokens}/token\",service=\"any\"");
    let (registry, _, registry_end) = spawn_mock_http(move |_| {
        Some(MockResponse {
            status: "401 Unauthorized",
            headers: vec![("WWW-Authenticate".to_owned(), challenge.clone())],
            body: Vec::new(),
        })
    });

    let host = BuildKitHost::try_from(test_support::buildkit_host()).unwrap();
    let kit = BuildKit::connect(BuildKitConfig { host }, dir.path()).unwrap();
    let scratch = Scratch::make(dir.path(), &Staging::InEngineDir).unwrap();
    fs::create_dir(scratch.context()).unwrap();
    let recipe = format!("FROM {registry}/any@{}\n", sha256_image(b"any"));
    fs::write(scratch.build_dir().join("Dockerfile"), &recipe).unwrap();
    let launch = LaunchSpec {
        recipe: &Recipe::Text(recipe),
        given: &Given::default(),
        output_spec: &local_output_spec("any"),
        helpers: &BTreeMap::new(),
        prefer_local: false,
        platform: &Platform::sandboxd(),
    };
    let mut build = kit.build_command(&scratch, &launch).unwrap();
    let failure = process::run(&mut build, Run::new(Bound::Within(CALL_TIMEOUT))).unwrap_err();
    assert!(!asked.lock().unwrap().is_empty(), "{failure}");

    for (addr, end) in [(tokens, tokens_end), (registry, registry_end)] {
        shutdown(&addr);
        end.join().unwrap();
    }
}
