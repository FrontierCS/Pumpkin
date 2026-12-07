//! OCI registry tests.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::{env, fs, thread};

use engine::{
    ContextName, CredentialHelper, Engine, Login, ManifestRef, Registry, RegistryAddress,
    RegistryConfig, RepositoryName, Tag, registry,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use schema::ir::{Image, Sha256Digest};
use sha2::{Digest as _, Sha256};
use stdx::Deadline;
use test_support::http::read_request;
use test_support::{TestDir, docker};

const JSON: &str = "Content-Type: application/json\r\n";

fn addr(s: &str) -> RegistryAddress {
    RegistryAddress::try_from(s.to_owned()).unwrap()
}
fn repo(s: &str) -> RepositoryName {
    RepositoryName::try_from(s.to_owned()).unwrap()
}
fn digest(c: char) -> Image {
    Image::try_from(format!("sha256:{}", c.to_string().repeat(64))).unwrap()
}
fn cfg(address: RegistryAddress, credential_helper: Option<CredentialHelper>) -> RegistryConfig {
    RegistryConfig {
        address,
        credential_helper,
        cache: None,
    }
}
fn lookup(reg: &Registry, r: &str, t: &str) -> Result<Option<Image>, String> {
    let t = Tag::try_from(t.to_owned()).unwrap();
    reg.manifest_digest(&repo(r), ManifestRef::Tag(&t))
}
fn reject<T: TryFrom<String>>(xs: &[&str]) {
    for &x in xs {
        assert!(T::try_from(x.to_owned()).is_err(), "{x}");
    }
}

#[test]
fn parses_registry_types_strictly() {
    let ecr = "123456789012.dkr.ecr.us-west-1.amazonaws.com";
    for (raw, norm, lo) in [
        ("ghcr.io", "ghcr.io", false),
        ("GHCR.IO", "ghcr.io", false),
        (ecr, ecr, false),
        ("localhost:5000", "localhost:5000", true),
        ("127.0.0.1:5000", "127.0.0.1:5000", true),
        ("[::1]", "[::1]", true),
        ("[0:0:0:0:0:0:0:1]:5000", "[::1]:5000", true),
    ] {
        let a = addr(raw);
        assert_eq!((a.as_str(), a.is_loopback()), (norm, lo), "{raw}");
    }
    assert_eq!(addr("[0:0:0:0:0:0:0:1]:5000").host(), "::1");
    let bad = "https://ghcr.io http://localhost:5000 ghcr.io/org user@ghcr.io ghcr.io?x=1 \
               ghcr.io#frag ghcr.io:0 ghcr.io:70000 ghcr.io:abc ghcr.io: ::1:5000 1.2.3.999 \
               -bad.example bad..example";
    reject::<RegistryAddress>(&["", "ghcr.io "]);
    for b in bad.split(' ') {
        assert!(RegistryAddress::try_from(b.to_owned()).is_err(), "{b}");
    }

    for ok in ["app", "pumpkin/roles", "org/sub_repo/a-b.c__d"] {
        repo(ok);
    }
    reject::<RepositoryName>(&["", "Upper/case", "/leading", "trailing/", "a//b", "-bad"]);

    for ok in ["ecr-login", "gcr", "pass_helper.v1"] {
        let h = CredentialHelper::try_from(ok.to_owned()).unwrap();
        assert_eq!(h.program(), format!("docker-credential-{ok}"));
    }
    reject::<CredentialHelper>(&["", "../evil", "a/b", "-flag", "with space"]);

    for ok in ["latest", "_v1.2-3", &"a".repeat(128)] {
        assert!(Tag::try_from(ok.to_owned()).is_ok(), "{ok}");
    }
    reject::<Tag>(&["", ".dot", "-dash", "a/b", "a:b", "a b", &"a".repeat(129)]);

    assert!(Login::basic("alice:bob".into(), "pw".into()).is_err());
    assert!(Login::basic("alice".into(), String::new()).is_err());
    assert!(Login::identity_token("tok".into()).is_ok());
    assert!(Login::identity_token(String::new()).is_err());
    let login = Login::basic("alice".into(), "super-secret".into()).unwrap();
    assert!(!format!("{login:?}").contains("super-secret"));
}

type Reply = (u16, String, String);
type Seen = (String, Vec<(String, String)>, Vec<u8>);

fn rep(code: u16, h: impl Into<String>, b: impl Into<String>) -> Reply {
    (code, h.into(), b.into())
}
fn auth(ch: impl std::fmt::Display) -> Reply {
    rep(401, format!("WWW-Authenticate: {ch}\r\n"), "")
}
fn dig(img: &Image) -> Reply {
    rep(200, format!("Docker-Content-Digest: {img}\r\n"), "")
}
fn hdr<'a>(seen: &'a Seen, name: &str) -> Option<&'a str> {
    seen.1
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

struct MockHttps {
    address: RegistryAddress,
    root_der: Vec<u8>,
    handle: thread::JoinHandle<Vec<Seen>>,
}

impl MockHttps {
    fn start(make: impl FnOnce(u16) -> Vec<Reply>) -> Self {
        let (ca_k, leaf_k) = (KeyPair::generate().unwrap(), KeyPair::generate().unwrap());
        let mut ca_p = CertificateParams::default();
        ca_p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_p.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca = ca_p.self_signed(&ca_k).unwrap();
        let lp = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
        let leaf = lp
            .signed_by(&leaf_k, &Issuer::from_params(&ca_p, &ca_k))
            .unwrap();
        let tls = tls::Server::new(&[leaf.der().as_ref()], &leaf_k.serialize_der()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let replies = make(port);
        let handle = thread::spawn(move || {
            let mut log = Vec::with_capacity(replies.len());
            for (code, hdrs, body) in replies {
                let (tcp, _) = listener.accept().unwrap();
                let mut s = tls
                    .accept(tcp, Deadline::after(Duration::from_secs(10)))
                    .unwrap();
                let seen = read_request(&mut BufReader::new(s.try_clone().unwrap()));
                let is_head = seen.0.starts_with("HEAD ");
                log.push(seen);
                let head = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Length: {}\r\nConnection: close\r\n{hdrs}\r\n",
                    body.len()
                );
                s.write_all(head.as_bytes()).unwrap();
                if !is_head {
                    s.write_all(body.as_bytes()).unwrap();
                }
                let _ = s.flush();
            }
            log
        });
        let (address, root_der) = (addr(&format!("127.0.0.1:{port}")), ca.der().to_vec());
        Self {
            address,
            root_der,
            handle,
        }
    }

    fn reg(&self, h: Option<CredentialHelper>) -> Registry {
        Registry::trusting_root(cfg(self.address.clone(), h), &self.root_der)
    }

    fn finish(self) -> Vec<Seen> {
        self.handle.join().unwrap()
    }
}

#[test]
fn bearer_manifest_digest_fallback_and_retries() {
    let img = digest('a');
    let body = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{},"layers":[]}"#;
    let body_hash = Sha256Digest::from(<[u8; 32]>::from(Sha256::digest(body.as_bytes())));
    let body_img = Image::try_from(body_hash.as_str().to_owned()).unwrap();

    let srv = MockHttps::start(|p| {
        let ch = format!(
            r#"Basic realm="r", Bearer realm="https://127.0.0.1:{p}/t",service="s",scope="repository:a/b:pull""#
        );
        let ct = "Content-Type: application/vnd.oci.image.manifest.v1+json\r\n";
        vec![
            rep(503, "", ""),
            auth(ch),
            rep(200, JSON, r#"{"token":"tok"}"#),
            dig(&img),
            rep(404, "", ""),
            rep(200, "", ""),
            rep(200, ct, body), // HEAD -> GET body hash
            rep(403, "", ""),   // non-transient: no retry
        ]
    });
    let reg = srv.reg(None);
    let get = |t| lookup(&reg, "a/b", t);
    assert_eq!(get("latest").unwrap(), Some(img));
    assert_eq!(get("absent").unwrap(), None);
    assert_eq!(get("latest").unwrap(), Some(body_img));
    assert!(get("latest").unwrap_err().contains("HTTP 403"));

    let seen = srv.finish();
    assert_eq!((seen.len(), hdr(&seen[0], "authorization")), (8, None));
    let acc = hdr(&seen[0], "accept").unwrap();
    assert!(acc.contains("oci.image.index.v1+json") && acc.contains("manifest.list.v2+json"));
    assert!(
        seen[2]
            .0
            .starts_with("GET /t?service=s&scope=repository%3Aa%2Fb%3Apull ")
    );
    assert_eq!(hdr(&seen[3], "authorization"), Some("Bearer tok"));
    assert!(seen[5].0.starts_with("HEAD ") && seen[6].0.starts_with("GET "));
}

#[test]
fn bearer_bws_redirects_token_denied_and_loopback_realm() {
    let img = digest('b');
    let srv = MockHttps::start(|p| {
        let realm = |path: &str| auth(format!(r#"Bearer realm="https://127.0.0.1:{p}/{path}""#));
        let bws = format!(
            r#"Bearer realm="https://127.0.0.1:{p}/t", service = "s", scope = "repository:a/b:pull""#
        );
        let loc = format!("Location: https://127.0.0.1:{p}/never\r\n");
        vec![
            auth(bws),
            rep(200, JSON, r#"{"token":"b"}"#),
            dig(&img),
            realm("r"),
            rep(302, loc, ""),
            realm("d"),
            rep(403, "", ""),
        ]
    });
    let reg = srv.reg(None);
    let get = || lookup(&reg, "a/b", "latest");
    assert_eq!(get().unwrap(), Some(img));
    assert!(get().unwrap_err().contains("HTTP 302"));
    let denied = get().unwrap_err();
    assert!(denied.contains("HTTP 403") && denied.contains("check credentials and permissions"));
    let seen = srv.finish();
    assert!(
        seen[1]
            .0
            .starts_with("GET /t?service=s&scope=repository%3Aa%2Fb%3Apull ")
    );
    assert!(seen.iter().all(|s| !s.0.contains("/never")));

    // Plain HTTP loopback client must still reject a non-loopback HTTP realm.
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let lo = addr(&format!("127.0.0.1:{}", tcp.local_addr().unwrap().port()));
    let h = thread::spawn(move || {
        let (mut s, _) = tcp.accept().unwrap();
        let _ = read_request(&mut BufReader::new(s.try_clone().unwrap()));
        let r = b"HTTP/1.1 401\r\nWWW-Authenticate: Bearer realm=\"http://169.254.169.254/t\"\r\nContent-Length: 0\r\n\r\n";
        s.write_all(r).unwrap();
    });
    let err = lookup(
        &Registry::loopback_http(cfg(lo, None)).unwrap(),
        "a/b",
        "latest",
    );
    assert!(err.unwrap_err().contains("non-HTTPS auth realm"));
    h.join().unwrap();
}

#[test]
fn check_repository_outcomes() {
    let oci = "Docker-Distribution-Api-Version: registry/2.0\r\n";
    let html = "Content-Type: text/html\r\nDocker-Distribution-Api-Version: registry/2.0\r\n";
    let basic = "WWW-Authenticate: Basic realm=\"reg\"\r\n";
    let http_r = "WWW-Authenticate: Bearer realm=\"http://127.0.0.1:9999/token\"\r\n";
    let cases = [
        (
            404,
            JSON,
            r#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#,
            None,
        ),
        (
            404,
            JSON,
            r#"{"errors":[{"code":"NAME_UNKNOWN"}]}"#,
            Some("does not exist"),
        ),
        (404, html, "<html>404</html>", Some("MANIFEST_UNKNOWN")),
        (404, oci, "", None),
        (404, "", "", Some("MANIFEST_UNKNOWN")),
        (401, basic, "", Some("no `credential_helper`")),
        (401, http_r, "", Some("non-HTTPS auth realm")),
    ];
    let srv = MockHttps::start(|_| cases.iter().map(|&(c, h, b, _)| rep(c, h, b)).collect());
    let (reg, r) = (srv.reg(None), repo("a/b"));
    for (_, _, _, want) in cases {
        match want {
            None => reg.check_repository(&r).unwrap(),
            Some(n) => assert!(reg.check_repository(&r).unwrap_err().contains(n), "{n}"),
        }
    }
    let _ = srv.finish();
}

#[expect(
    unsafe_code,
    reason = "nextest isolates processes and ENV_LOCK serializes callers"
)]
mod env_guard {
    use super::{Mutex, MutexGuard, OsStr, OsString, Path, PoisonError, env};
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    pub(super) struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }
    impl EnvGuard {
        pub(super) fn set(key: &'static str, val: impl AsRef<OsStr>) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            let prev = env::var_os(key);
            // SAFETY: serialized by ENV_LOCK before spawning background threads.
            unsafe { env::set_var(key, val) };
            Self {
                key,
                prev,
                _lock: lock,
            }
        }
        pub(super) fn prepend_path(dir: &Path) -> Self {
            let mut ps = vec![dir.to_path_buf()];
            if let Some(p) = env::var_os("PATH") {
                ps.extend(env::split_paths(&p));
            }
            Self::set("PATH", env::join_paths(ps).unwrap())
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: serialized by ENV_LOCK after joining background threads.
            unsafe {
                if let Some(v) = &self.prev {
                    env::set_var(self.key, v);
                } else {
                    env::remove_var(self.key);
                }
            }
        }
    }
}
use env_guard::EnvGuard;

fn install_helper(dir: &Path, suffix: &str, body: &str) -> CredentialHelper {
    let p = dir.join(format!("docker-credential-{suffix}"));
    fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    CredentialHelper::try_from(suffix.to_owned()).unwrap()
}

#[test]
fn oauth2_identity_token_and_docker_hub_key() {
    let dir = TestDir::new();
    let stdin_f = dir.path().join("stdin.txt");
    let sh = format!(
        "cat > '{}'\nprintf '%s' '{{\"Username\":\"<token>\",\"Secret\":\"rt\"}}'",
        stdin_f.display()
    );
    let helper = install_helper(dir.path(), "oauth", &sh);
    let _path = EnvGuard::prepend_path(dir.path());

    // Docker Hub v2 host maps to `https://index.docker.io/v1/` on helper stdin.
    let hub = Registry::new(cfg(addr("registry-1.docker.io"), Some(helper.clone()))).unwrap();
    hub.login().unwrap();
    let hub_in = fs::read_to_string(&stdin_f).unwrap();
    assert_eq!(hub_in, "https://index.docker.io/v1/");

    let img = digest('c');
    let srv = MockHttps::start(|p| {
        let ch = format!(
            r#"Bearer realm="https://127.0.0.1:{p}/oauth",service="s",scope="repository:a/b:pull""#
        );
        vec![
            auth(ch),
            rep(200, JSON, r#"{"access_token":"oat"}"#),
            dig(&img),
            auth(r#"Basic realm="r""#),
        ]
    });
    let expected_addr = srv.address.as_str().to_owned();
    let reg = srv.reg(Some(helper));
    let get = || lookup(&reg, "a/b", "latest");
    assert_eq!(get().unwrap(), Some(img));
    assert_eq!(fs::read_to_string(&stdin_f).unwrap(), expected_addr);
    assert!(get().unwrap_err().contains("identity token"));

    let seen = srv.finish();
    assert!(seen[1].0.starts_with("POST /oauth ") && hdr(&seen[1], "authorization").is_none());
    assert_eq!(
        hdr(&seen[1], "content-type"),
        Some("application/x-www-form-urlencoded")
    );
    let want = "grant_type=refresh_token&client_id=pumpkin&service=s&scope=repository%3Aa%2Fb%3Apull&refresh_token=rt";
    assert_eq!(String::from_utf8_lossy(&seen[1].2), want);
    assert_eq!(hdr(&seen[2], "authorization"), Some("Bearer oat"));
}

#[test]
fn basic_auth_and_credential_helper_errors() {
    let dir = TestDir::new();
    let basic = install_helper(
        dir.path(),
        "basic",
        r#"printf '%s' '{"Username":"alice","Secret":"pw"}'"#,
    );
    let _path = EnvGuard::prepend_path(dir.path());

    let img = digest('d');
    let srv = MockHttps::start(|p| {
        let ch = format!(
            r#"Bearer realm="https://127.0.0.1:{p}/t",service="s",scope="repository:a/b:pull""#
        );
        vec![
            auth(r#"Basic realm="r""#),
            dig(&img),
            auth(ch),
            rep(200, JSON, r#"{"token":"tok"}"#),
            dig(&img),
        ]
    });
    let reg = srv.reg(Some(basic));
    let get = || lookup(&reg, "a/b", "latest").unwrap();
    assert_eq!((get(), get()), (Some(img.clone()), Some(img)));

    let empty_sh = r#"printf '%s' '{"Username":"a","Secret":""}'"#;
    for (name, body, needle) in [
        ("missing", None, "docker-credential-missing"),
        ("fail", Some("printf 'not found\\n'\nexit 1"), "not found"),
        ("empty", Some(empty_sh), "must not be empty"),
        ("json", Some("printf 'not-json'"), "valid credential JSON"),
    ] {
        let h = body.map_or_else(
            || CredentialHelper::try_from(name.to_owned()).unwrap(),
            |b| install_helper(dir.path(), name, b),
        );
        let err = srv.reg(Some(h)).login().unwrap_err();
        assert!(err.contains(needle), "expected `{needle}` in `{err}`");
    }

    let seen = srv.finish();
    assert_eq!(hdr(&seen[1], "authorization"), Some("Basic YWxpY2U6cHc="));
    assert_eq!(hdr(&seen[3], "authorization"), Some("Basic YWxpY2U6cHc="));
    assert_eq!(hdr(&seen[4], "authorization"), Some("Bearer tok"));
}

fn docker_ok(args: &[&str]) -> String {
    let out = docker().args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct LiveRegistry {
    cid: String,
    address: RegistryAddress,
    tags: Vec<String>,
}

impl LiveRegistry {
    fn start() -> Self {
        let cid = docker_ok(&[
            "run",
            "--detach",
            "--publish=127.0.0.1:0:5000",
            "registry:2",
        ]);
        let mut live = Self {
            cid,
            address: addr("127.0.0.1:1"),
            tags: vec![],
        };
        let mapped = docker_ok(&["port", &live.cid, "5000/tcp"]);
        live.address = addr(mapped.lines().next().unwrap().trim());
        let by = Deadline::after(Duration::from_secs(15));
        let mut ready = false;
        while by.remaining().is_some() {
            if live.client().check_repository(&repo("probe")).is_ok() {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(ready, "registry:2 at {} did not become ready", live.address);
        live
    }

    fn client(&self) -> Registry {
        Registry::loopback_http(cfg(self.address.clone(), None)).unwrap()
    }

    fn build_image(&mut self, dir: &Path, local_tag: &str, content: &str) -> Image {
        self.tags.push(local_tag.to_owned());
        let ctx = dir.join("scratch-ctx");
        fs::create_dir_all(&ctx).unwrap();
        fs::write(ctx.join("marker"), content).unwrap();
        let df = "FROM scratch\nCOPY marker /marker\n";
        Image::try_from(test_support::build(df, Some(&ctx), &[], local_tag)).unwrap()
    }
}

impl Drop for LiveRegistry {
    fn drop(&mut self) {
        let _ = docker()
            .args(["rm", "--force", "--volumes", &self.cid])
            .output();
        for t in &self.tags {
            let _ = docker().args(["image", "rm", t]).output();
        }
    }
}

#[test]
#[ignore = "needs Docker: run cargo xtask live docker"]
fn live_registry_checks_repository_and_looks_up_pushed_manifest() {
    let (dir, mut live) = (TestDir::new(), LiveRegistry::start());
    let (reg, r) = (live.client(), repo("pumpkin/live-test"));
    let get = |t| lookup(&reg, "pumpkin/live-test", t).unwrap();
    reg.check_repository(&r).unwrap();
    assert_eq!(get("missing"), None);

    let local_tag = format!("pumpkin-oci-test:{}", std::process::id());
    let img = live.build_image(dir.path(), &local_tag, "oci-registry-live-test\n");
    let pushed_tag = Tag::from(&img);
    let target = format!("{}/{r}:{pushed_tag}", live.address);
    live.tags.push(target.clone());

    docker_ok(&["tag", "--", img.as_str(), &target]);
    let cfg_dir = dir.path().join("docker-cfg");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(cfg_dir.join("config.json"), "{}\n").unwrap();
    let _cfg = EnvGuard::set("DOCKER_CONFIG", &cfg_dir);
    docker_ok(&["push", "--quiet", "--", &target]);

    assert_eq!(get(pushed_tag.as_str()), Some(img.clone()));
    assert_eq!(
        reg.manifest_digest(&r, ManifestRef::Digest(&img)).unwrap(),
        Some(img)
    );
    reg.check_repository(&r).unwrap();
}

type Rule = (&'static str, String, Reply);

#[derive(Default)]
struct ProxyState {
    stop: bool,
    seen: Vec<(String, String)>,
    rules: VecDeque<Rule>,
}

struct RegistryProxy {
    address: RegistryAddress,
    state: Arc<Mutex<ProxyState>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RegistryProxy {
    fn start(upstream: &str) -> Self {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = addr(&format!("127.0.0.1:{}", tcp.local_addr().unwrap().port()));
        let state = Arc::new(Mutex::new(ProxyState::default()));
        let (up, st) = (upstream.to_owned(), Arc::clone(&state));
        let handle = thread::spawn(move || {
            for conn in tcp.incoming().flatten() {
                if st.lock().unwrap().stop {
                    break;
                }
                proxy_one(conn, &up, &st);
            }
        });
        Self {
            address,
            state,
            handle: Some(handle),
        }
    }

    fn client(&self) -> Registry {
        Registry::loopback_http(cfg(self.address.clone(), None)).unwrap()
    }
    fn push_rules(&self, rs: impl IntoIterator<Item = Rule>) {
        self.state.lock().unwrap().rules.extend(rs);
    }
    fn take_seen(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.state.lock().unwrap().seen)
    }
}

impl Drop for RegistryProxy {
    fn drop(&mut self) {
        self.state.lock().unwrap().stop = true;
        let _ = TcpStream::connect(self.address.as_str());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn copy_body(r: &mut BufReader<TcpStream>, chunked: bool, len: u64, mut sink: impl io::Write) {
    if chunked {
        loop {
            let mut sz = String::new();
            if r.read_line(&mut sz).unwrap_or(0) == 0 || sink.write_all(sz.as_bytes()).is_err() {
                return;
            }
            let n = u64::from_str_radix(sz.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
            if n == 0 {
                let mut tr = String::new();
                while {
                    tr.clear();
                    r.read_line(&mut tr).unwrap_or(0) > 0
                } {
                    let _ = sink.write_all(tr.as_bytes());
                    if tr.trim().is_empty() {
                        break;
                    }
                }
                return;
            }
            let _ = io::copy(&mut r.by_ref().take(n + 2), &mut sink);
        }
    } else if len > 0 {
        let _ = io::copy(&mut r.by_ref().take(len), &mut sink);
    }
}

fn read_head(r: &mut BufReader<TcpStream>) -> Option<(String, Vec<String>, u64, bool, bool)> {
    let mut req_line = String::new();
    if r.read_line(&mut req_line).unwrap_or(0) == 0 {
        return None;
    }
    let (mut hdrs, mut len, mut chunked, mut expect) = (Vec::new(), 0u64, false, false);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("connection") {
                continue;
            }
            if k.eq_ignore_ascii_case("expect") {
                expect = v.trim().eq_ignore_ascii_case("100-continue");
                continue;
            }
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
            if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
        hdrs.push(line);
    }
    Some((req_line, hdrs, len, chunked, expect))
}

fn proxy_one(mut client: TcpStream, upstream: &str, state: &Mutex<ProxyState>) {
    let mut r = BufReader::new(client.try_clone().unwrap());
    // Docker probes loopback registries with HTTPS first and falls back to HTTP on HTTP 400.
    if r.fill_buf().ok().and_then(|b| b.first()) == Some(&0x16) {
        let _ = client.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n");
        return;
    }
    let Some((req_line, hdrs, len, chunked, expect)) = read_head(&mut r) else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return;
    };
    if expect {
        let _ = client.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let matched = {
        let mut st = state.lock().unwrap();
        st.seen.push((method.to_owned(), path.to_owned()));
        let hit = st
            .rules
            .front()
            .is_some_and(|(m, p, _)| *m == method && path.contains(p.as_str()));
        hit.then(|| st.rules.pop_front().unwrap().2)
    };
    if let Some((code, rh, body)) = matched {
        copy_body(&mut r, chunked, len, io::sink());
        let head = format!(
            "HTTP/1.1 {code} Status\r\nContent-Length: {}\r\nConnection: close\r\n{rh}\r\n",
            body.len()
        );
        let _ = client.write_all(head.as_bytes());
        if method != "HEAD" {
            let _ = client.write_all(body.as_bytes());
        }
    } else if let Ok(mut back) = TcpStream::connect(upstream) {
        let _ = back.write_all(req_line.as_bytes());
        for l in &hdrs {
            let _ = back.write_all(l.as_bytes());
        }
        let _ = back.write_all(b"Connection: close\r\n\r\n");
        copy_body(&mut r, chunked, len, &mut back);
        let _ = io::copy(&mut back, &mut client);
    }
    let _ = client.flush();
}

#[test]
#[ignore = "needs Docker: run cargo xtask live docker"]
fn live_publish_cold_warm_immutable_race_and_digest_mismatch() {
    let (dir, mut live) = (TestDir::new(), LiveRegistry::start());
    let proxy = RegistryProxy::start(live.address.as_str());
    let (reg, r) = (proxy.client(), repo("pumpkin/publish-live"));

    let local_tag = format!("pumpkin-publish-live:{}", std::process::id());
    let img = live.build_image(dir.path(), &local_tag, "publish-live-test\n");
    let tag = Tag::from(&img);
    let want = format!("{}/{r}@{img}", proxy.address);
    live.tags.push(format!("{}/{r}:{tag}", proxy.address));

    // Poison DOCKER_CONFIG to prove anonymous publish ignores host credentials and credHelpers.
    let poisoned = dir.path().join("poisoned-docker-config");
    fs::create_dir_all(&poisoned).unwrap();
    let bad_cfg = serde_json::json!({
        "auths": { proxy.address.as_str(): { "auth": "YmFkOmNyZWRz" } },
        "credHelpers": { proxy.address.as_str(): "pumpkin-nonexistent-helper" }
    });
    fs::write(poisoned.join("config.json"), bad_cfg.to_string()).unwrap();

    let ctx = ContextName::try_from(test_support::docker_context()).unwrap();
    let engine = Engine::connect(ctx, &dir.path().join("engine")).unwrap();
    let pusher = engine.pusher().unwrap();
    let _cfg = EnvGuard::set("DOCKER_CONFIG", &poisoned);
    let publish = || registry::publish(&reg, &pusher, &r, &img, &|| false);

    // Cold publish pushes manifest; warm publish skips push with HEAD only.
    assert_eq!(publish().unwrap(), want);
    let cold = proxy.take_seen();
    assert!(
        cold.iter()
            .any(|(m, p)| m == "PUT" && p.contains("/manifests/"))
    );
    assert_eq!(
        lookup(&reg, "pumpkin/publish-live", tag.as_str()).unwrap(),
        Some(img.clone())
    );
    let _ = proxy.take_seen();
    assert_eq!(publish().unwrap(), want);
    assert!(proxy.take_seen().iter().all(|(m, _)| m == "HEAD"));

    // Immutable tag race: pre-check and containerd HEAD miss, PUT gets 400, recovery succeeds.
    let path = format!("/v2/{r}/manifests/{tag}");
    let rule = |m, r| (m, path.clone(), r);
    let imm = rep(400, JSON, r#"{"errors":[{"code":"TAG_IMMUTABLE"}]}"#);
    let empty = || proxy.state.lock().unwrap().rules.is_empty();
    proxy.push_rules([
        rule("HEAD", rep(404, "", "")),
        rule("HEAD", rep(404, "", "")),
        rule("PUT", imm.clone()),
    ]);
    assert_eq!(publish().unwrap(), want);
    assert!(empty(), "{:?}", proxy.take_seen());

    // Digest mismatch rejected on both pre-check and post-conflict recovery.
    let wrong = digest('9');
    proxy.push_rules([rule("HEAD", dig(&wrong))]);
    let err = publish().unwrap_err().to_string();
    assert!(
        err.contains(wrong.as_str()) && err.contains(img.as_str()),
        "{err}"
    );

    proxy.push_rules([
        rule("HEAD", rep(404, "", "")),
        rule("HEAD", rep(404, "", "")),
        rule("PUT", imm),
        rule("HEAD", dig(&wrong)),
    ]);
    let err = publish().unwrap_err().to_string();
    assert!(err.contains("pushing") && empty(), "{err}");
}
