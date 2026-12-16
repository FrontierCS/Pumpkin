//! The asset cache's fetch over HTTPS, on the loopback, from a stand-in server behind the
//! stand-in TLS edge ([`test_support::edge`]). The server behind the edge answers plain HTTP/1.1
//! `GET`, a documented API that the cache speaks as a client, as `docs/dev/testing.md` allows.

use std::cell::Cell;
use std::fs::{DirBuilder, Permissions};
use std::io::{BufReader, Write as _};
use std::net::TcpStream;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::{fs, thread};

use containerd_provider::AssetCache;
use expect_test::{Expect, expect};
use provider::{AssetDigest, Assets as _, Publication, PublishError, PublishedAsset};
use schema::ir::{AssetFiles, AssetPath, Sha256Digest};
use serde_json::json;
use test_support::asset::{B, CONFIG, SHARD};
use test_support::{TestDir, edge, http};

/// Any digest, as the cache only names an entry by it.
const DIGEST: &str = "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

fn serving(
    files: Vec<(&'static str, &'static [u8])>,
    asked: Option<Sender<()>>,
    gate: Option<Receiver<()>>,
) -> u16 {
    edge::front_of(move |stream: TcpStream| {
        let (line, _, _) = http::read_request(&mut BufReader::new(&stream));
        if let Some(asked) = &asked {
            asked.send(()).unwrap();
        }
        if let Some(gate) = &gate {
            gate.recv().unwrap();
        }
        let path = line.split(' ').nth(1).unwrap().trim_start_matches('/');
        let (_, bytes) = files.iter().find(|(served, _)| *served == path).unwrap();
        let mut stream = &stream;
        let head = "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length";
        write!(stream, "{head}: {}\r\n\r\n", bytes.len()).unwrap();
        stream.write_all(bytes).unwrap();
    })
}

fn files(port: u16, pinned: &[(&str, &str, u64)]) -> AssetFiles {
    let files = (pinned.iter()).map(|(path, sha256, size)| {
        json!({
            "path": path, "url": format!("https://{}:{port}/{path}", edge::NAME),
            "size": size, "sha256": format!("sha256:{sha256}"),
        })
    });
    serde_json::from_value(files.collect()).unwrap()
}

fn digest() -> AssetDigest {
    AssetDigest::from(Sha256Digest::try_from(DIGEST.to_owned()).unwrap())
}

fn publish(
    dir: &Path,
    files: &AssetFiles,
    cancelled: &dyn Fn() -> bool,
) -> Result<PublishedAsset, PublishError> {
    let cache = AssetCache::trusting(dir, edge::root()).unwrap();
    let Publication::Ready(published) = cache.publish_asset(&digest(), files, cancelled)? else {
        panic!("local cache must not launch a sandbox")
    };
    Ok(published)
}

fn published(dir: &Path, files: &AssetFiles) -> String {
    match publish(dir, files, &|| false) {
        Ok(PublishedAsset { reference, fetched }) => {
            let kept = reference
                .as_str()
                .replace(&dir.display().to_string(), "<cache>");
            format!("fetched: {fetched}, at {kept}")
        }
        Err(error) => error.to_string(),
    }
}

fn check(dir: &Path, outcomes: &[String], masked: &[(&str, &str)], expect: &Expect) {
    let mut lines = outcomes.to_vec();
    lines.push("the cache holds:".to_owned());
    if dir.exists() {
        listed(dir, dir, &mut lines);
    }
    let shown = lines
        .join("\n")
        .replace(&DIGEST["sha256:".len()..], "<digest>");
    let shown = (masked.iter()).fold(shown, |shown, (from, to)| shown.replace(from, to));
    expect.assert_eq(&shown);
}

fn listed(base: &Path, dir: &Path, lines: &mut Vec<String>) {
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    if dir == base {
        lines.push(format!("  {:04o} .", mode(dir)));
    }
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(Result::unwrap).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let shown = path.strip_prefix(base).unwrap().display().to_string();
        if path.is_dir() {
            lines.push(format!("  {:04o} {shown}/", mode(&path)));
            listed(base, &path, lines);
        } else {
            let bytes = String::from_utf8_lossy(&fs::read(&path).unwrap())
                .escape_debug()
                .to_string();
            let held = format!("  {:04o} {shown}: {bytes}", mode(&path));
            lines.push(held.trim_end().to_owned());
        }
    }
}

// The cache refuses an asset at `/tmp`, and not one below it.
#[test]
fn holds_none_at_tmp() {
    let dir = TestDir::new();
    let cache = dir.path().join("assets");
    let holds = |path: &str| {
        let path = AssetPath::try_from(path.to_owned()).unwrap();
        let held = AssetCache::new(&cache).holds(&path);
        format!(
            "{path}: {}",
            held.err().unwrap_or_else(|| "held".to_owned())
        )
    };
    check(
        &cache,
        &[holds("/tmp"), holds("/tmp/model")],
        &[],
        &expect![[r#"
        /tmp: each sandbox has an empty read-only tmpfs at `/tmp`: hold the asset at another path, such as one below `/tmp`
        /tmp/model: held
        the cache holds:"#]],
    );
}

// The first publish of a digest fetches its files, read-only, into an entry that only the
// cache's owner reaches. A later publish finds them there.
#[test]
fn fetches_each_digest_once() {
    let dir = TestDir::new();
    let cache = dir.path().join("assets");
    let port = serving(vec![(CONFIG.0, CONFIG.1), (SHARD.0, SHARD.1)], None, None);
    let model = files(port, &[(CONFIG.0, CONFIG.2, 3), (SHARD.0, SHARD.2, 2)]);
    let outcomes = [published(&cache, &model), published(&cache, &model)];
    check(
        &cache,
        &outcomes,
        &[],
        &expect![[r#"
        fetched: true, at <cache>/<digest>
        fetched: false, at <cache>/<digest>
        the cache holds:
          0700 .
          0600 .<digest>.lock:
          0555 <digest>/
          0444 <digest>/config.json: {}\n
          0555 <digest>/shards/
          0444 <digest>/shards/1.bin: 1\n"#]],
    );
}

#[test]
fn fresh_and_reused_assets_resolve_the_cache_directory_at_publication() {
    let dir = TestDir::new();
    let cache = dir.path().join("cache");
    fs::create_dir(&cache).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&cache, &alias).unwrap();
    let port = serving(vec![(CONFIG.0, CONFIG.1)], None, None);
    let model = files(port, &[(CONFIG.0, CONFIG.2, 3)]);
    let expected = cache.canonicalize().unwrap().join(digest().hex());
    for fresh in [true, false] {
        let asset = publish(&alias, &model, &|| false).unwrap();
        assert_eq!(asset.fetched, fresh);
        assert_eq!(Path::new(asset.reference.as_str()), expected);
    }
}

// A file that isn't what its asset pins fails the publish, which keeps none of the asset's files.
#[test]
fn refuses_what_isnt_pinned() {
    let dir = TestDir::new();
    let cache = dir.path().join("assets");
    let served = vec![
        (CONFIG.0, CONFIG.1),
        (B.0, B.1),
        ("long", b"bb\n"),
        ("short", b"b"),
    ];
    let port = serving(served, None, None);
    let pinned = |path| files(port, &[(CONFIG.0, CONFIG.2, 3), (path, B.2, 2)]);
    let mut wrong = vec![(CONFIG.0, CONFIG.2, 3), (B.0, B.2, 2)];
    wrong[1].1 = SHARD.2;
    let outcomes = [
        published(&cache, &files(port, &wrong)),
        published(&cache, &pinned("short")),
        published(&cache, &pinned("long")),
    ];
    let at = format!("{}:{port}", edge::NAME);
    check(
        &cache,
        &outcomes,
        &[(&at, "localhost:PORT")],
        &expect![[r#"
        `b` from https://localhost:PORT/b has the SHA-256 sha256:0263829989b6fd954f72baaf2fc64bc2e2f01d692d4de72986ea808f6e99813f, not the pinned sha256:4355a46b19d348dc2f57c046f8ef63d4538ebb936000f3c9ee954a27460dd865: give the SHA-256 of the file that the URL serves
        `short` from https://localhost:PORT/short ends after 1 of its 2 bytes: give the size of the file that the URL serves
        `long` from https://localhost:PORT/long holds more than its 2 bytes: give the size of the file that the URL serves
        the cache holds:
          0700 .
          0600 .<digest>.lock:"#]],
    );
}

// Two fetches of a digest at once fetch its files once.
#[test]
fn fetches_at_once() {
    let dir = TestDir::new();
    let cache = dir.path().join("assets");
    let (asked, first_asked) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let held = serving(vec![(CONFIG.0, CONFIG.1)], Some(asked), Some(gate));
    let (asked, second_asked) = mpsc::channel();
    let free = serving(vec![(CONFIG.0, CONFIG.1)], Some(asked), None);
    let publishing = |port| {
        let (cache, files) = (cache.clone(), files(port, &[(CONFIG.0, CONFIG.2, 3)]));
        thread::spawn(move || published(&cache, &files))
    };
    let first = publishing(held);
    first_asked.recv().unwrap();
    // Cancel a waiter after its first check while the holder is still serving its request.
    let waited = Cell::new(false);
    let waiting = files(free, &[(CONFIG.0, CONFIG.2, 3)]);
    let stopped = publish(&cache, &waiting, &|| waited.replace(true));
    assert!(matches!(stopped, Err(PublishError::Interrupted)));

    let second = publishing(free);
    // Whether the second waits for the lock by then or takes it later, it finds the entry.
    release.send(()).unwrap();
    let (first, second) = (first.join().unwrap(), second.join().unwrap());
    let asked = format!(
        "the second's server was asked {} times",
        second_asked.try_iter().count()
    );
    check(
        &cache,
        &[first, second, asked],
        &[],
        &expect![[r#"
        fetched: true, at <cache>/<digest>
        fetched: false, at <cache>/<digest>
        the second's server was asked 0 times
        the cache holds:
          0700 .
          0600 .<digest>.lock:
          0555 <digest>/
          0444 <digest>/config.json: {}\n"#]],
    );
}

// A fetch replaces what a killed fetch of its digest left in its staging directory, though
// read-only.
#[test]
fn replaces_what_a_killed_fetch_left() {
    let dir = TestDir::new();
    let cache = dir.path().join("assets");
    // As the cache makes itself.
    DirBuilder::new().mode(0o700).create(&cache).unwrap();
    let left = cache.join(format!(".{}.part", &DIGEST["sha256:".len()..]));
    let shards = left.join("shards");
    fs::create_dir_all(&shards).unwrap();
    fs::write(shards.join("1.bin"), SHARD.1).unwrap();
    fs::set_permissions(shards.join("1.bin"), Permissions::from_mode(0o444)).unwrap();
    for read_only in [&shards, &left] {
        fs::set_permissions(read_only, Permissions::from_mode(0o555)).unwrap();
    }
    let port = serving(vec![(CONFIG.0, CONFIG.1)], None, None);
    let outcomes = [published(&cache, &files(port, &[(CONFIG.0, CONFIG.2, 3)]))];
    check(
        &cache,
        &outcomes,
        &[],
        &expect![[r#"
        fetched: true, at <cache>/<digest>
        the cache holds:
          0700 .
          0600 .<digest>.lock:
          0555 <digest>/
          0444 <digest>/config.json: {}\n"#]],
    );
}

#[test]
fn a_non_utf8_cache_target_is_rejected_before_fetching() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = TestDir::new();
    let cache = dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"invalid-\xff"));
    fs::create_dir(&cache).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&cache, &alias).unwrap();
    let (asked, seen) = mpsc::channel();
    let port = serving(vec![(CONFIG.0, CONFIG.1)], Some(asked), None);
    let model = files(port, &[(CONFIG.0, CONFIG.2, 3)]);
    let result = publish(&alias, &model, &|| false);
    assert!(matches!(result, Err(PublishError::Failed(why)) if why.contains("not valid UTF-8")));
    assert_eq!(seen.try_iter().count(), 0);
    assert!(!cache.join(digest().hex()).exists());
}
