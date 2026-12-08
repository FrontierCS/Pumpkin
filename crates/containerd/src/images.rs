//! Image metadata inspection, OCI `ChainID` calculation, and Transfer + Streaming pulls.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prost::Message as _;
use rustix::event::{self, PollFd, PollFlags};
use rustix::io::Errno;
use schema::ir::AbsolutePath;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use stdx::process::{self, Bound, Echo, Environment, Failure, Run};

use crate::h2::deadline_timespec;
use crate::proto::{
    self, AUTH_TYPE_CREDENTIALS, AUTH_TYPE_REFRESH, Any, AuthRequest, AuthResponse,
    DeleteImageRequest, Empty, GetImageRequest, GetImageResponse, ImageStore, ListImagesRequest,
    ListImagesResponse, OciRegistry, ReadContentRequest, ReadContentResponse, RegistryResolver,
    StreamInit, TYPE_URL_AUTH_REQUEST, TYPE_URL_AUTH_RESPONSE, TYPE_URL_IMAGE_STORE,
    TYPE_URL_OCI_REGISTRY, TYPE_URL_STREAM_INIT, TransferRequest, UnpackConfiguration,
};
use crate::transport::{
    CALL_TIMEOUT, GrpcCode, GrpcError, GrpcStream, Session, format_status, remaining,
};
use crate::{Platform, SNAPSHOTTER};

/// Accepted single-platform image manifest media types (OCI and Docker schema 2).
pub const MANIFEST_MEDIA_TYPES: [&str; 2] = [
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
];

const MAX_JSON_BLOB_BYTES: usize = 4 << 20;
const CREDENTIAL_HELPER_TIMEOUT: Duration = Duration::from_secs(30);

// Docker credential helper sentinel username indicating `Secret` is an OAuth2 identity token.
const IDENTITY_TOKEN_USER: &str = "<token>";

const PATH_IMAGES_GET: &str = "/containerd.services.images.v1.Images/Get";
const PATH_IMAGES_LIST: &str = "/containerd.services.images.v1.Images/List";
const PATH_IMAGES_DELETE: &str = "/containerd.services.images.v1.Images/Delete";
const PATH_CONTENT_READ: &str = "/containerd.services.content.v1.Content/Read";
const PATH_TRANSFER: &str = "/containerd.services.transfer.v1.Transfer/Transfer";
const PATH_STREAMING: &str = "/containerd.services.streaming.v1.Streaming/Stream";

static AUTH_STREAM_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Resolved metadata for a single-platform OCI image in containerd's store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub name: String,
    pub digest: String,
    pub media_type: String,
    pub platform: Platform,
    pub diff_ids: Vec<String>,
    /// OCI `ChainID` derived from `diff_ids`, used as the `overlayfs` parent snapshot key.
    pub chain_id: String,
    pub env: Vec<String>,
    pub working_dir: AbsolutePath,
    pub labels: BTreeMap<String, String>,
    /// Combined byte size of manifest, config, and layer blobs.
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedImage {
    pub name: String,
    pub digest: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullAuth {
    /// Suffix of `docker-credential-<helper> get` (e.g. `ecr-login`).
    CredentialHelper(String),
}

/// Computes the OCI image `ChainID` for an ordered slice of uncompressed layer `diff_ids`.
///
/// Follows OCI image-spec: empty slice yields `""`, one layer yields that digest verbatim, and
/// each subsequent layer hashes `sha256(parent + " " + diff_id)`.
pub fn chain_id<S: AsRef<str>>(diff_ids: &[S]) -> String {
    let Some((first, rest)) = diff_ids.split_first() else {
        return String::new();
    };
    let mut current = first.as_ref().to_owned();
    for layer in rest {
        let mut hasher = Sha256::new();
        hasher.update(current.as_bytes());
        hasher.update(b" ");
        hasher.update(layer.as_ref().as_bytes());
        let digest = hasher.finalize();
        current = format!("sha256:{}", hex_lower(&digest));
    }
    current
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[derive(Deserialize)]
struct ManifestJson {
    config: ManifestDescriptor,
    #[serde(default)]
    layers: Vec<ManifestDescriptor>,
}

#[derive(Deserialize)]
struct ManifestDescriptor {
    digest: String,
    #[serde(default)]
    size: i64,
}

#[derive(Deserialize)]
struct ImageConfigJson {
    os: String,
    architecture: String,
    #[serde(default)]
    variant: Option<String>,
    rootfs: RootfsJson,
    #[serde(default)]
    config: RuntimeConfigJson,
}

#[derive(Deserialize)]
struct RootfsJson {
    #[serde(default)]
    diff_ids: Vec<String>,
}

#[derive(Default, Deserialize)]
struct RuntimeConfigJson {
    #[serde(rename = "Env", default)]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir", default)]
    working_dir: Option<String>,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

pub(crate) fn get_image(
    socket: &Path,
    namespace: &str,
    name: &str,
) -> Result<Option<ImageInfo>, String> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status(&format!("getting image `{name}`"), &status))?;
    get_image_on(&mut session, name, deadline)
}

fn get_image_on(
    session: &mut Session<'_>,
    name: &str,
    deadline: Instant,
) -> Result<Option<ImageInfo>, String> {
    let step_deadline =
        Instant::now() + remaining(deadline, &format!("getting image `{name}`"))?.min(CALL_TIMEOUT);
    let response: GetImageResponse = match session.unary(
        PATH_IMAGES_GET,
        &GetImageRequest {
            name: name.to_owned(),
        },
        Some(step_deadline),
    ) {
        Ok(resp) => resp,
        Err(status) if status.code() == Some(GrpcCode::NotFound) => return Ok(None),
        Err(status) => return Err(format_status(&format!("getting image `{name}`"), &status)),
    };
    let Some(image) = response.image else {
        return Ok(None);
    };
    let target = image
        .target
        .ok_or_else(|| format!("containerd image `{name}` has no target descriptor"))?;
    if !MANIFEST_MEDIA_TYPES.contains(&target.media_type.as_str()) {
        return Err(format!(
            "`{name}` names an `{}`, not a single-platform image manifest: name an image built \
             for one platform with no attestation index",
            target.media_type
        ));
    }

    let manifest_deadline = Instant::now()
        + remaining(deadline, &format!("reading manifest `{}`", target.digest))?.min(CALL_TIMEOUT);
    let manifest_bytes = read_content_blob(session, &target.digest, manifest_deadline)?;
    let manifest: ManifestJson = serde_json::from_slice(&manifest_bytes).map_err(|error| {
        format!(
            "parsing manifest `{}` of image `{name}` failed: {error}",
            target.digest
        )
    })?;
    let config_deadline = Instant::now()
        + remaining(
            deadline,
            &format!("reading config `{}`", manifest.config.digest),
        )?
        .min(CALL_TIMEOUT);
    let config_bytes = read_content_blob(session, &manifest.config.digest, config_deadline)?;
    let config: ImageConfigJson = serde_json::from_slice(&config_bytes).map_err(|error| {
        format!(
            "parsing config `{}` of image `{name}` failed: {error}",
            manifest.config.digest
        )
    })?;

    let size_bytes = total_image_size(target.size, &manifest, manifest_bytes.len());
    let chain = chain_id(&config.rootfs.diff_ids);
    let working_dir = parse_working_dir(config.config.working_dir.as_deref(), name)?;
    Ok(Some(ImageInfo {
        name: image.name,
        digest: target.digest,
        media_type: target.media_type,
        platform: Platform {
            os: config.os,
            architecture: config.architecture,
            variant: config.variant.filter(|v| !v.is_empty()),
        },
        diff_ids: config.rootfs.diff_ids,
        chain_id: chain,
        env: config.config.env.unwrap_or_default(),
        working_dir,
        labels: config.config.labels.unwrap_or_default(),
        size_bytes,
    }))
}

fn parse_working_dir(raw: Option<&str>, image: &str) -> Result<AbsolutePath, String> {
    let Some(raw) = raw.filter(|dir| !dir.is_empty()) else {
        return Ok(AbsolutePath::root());
    };
    if !raw.starts_with('/') {
        return Err(format!(
            "image `{image}` has non-absolute WorkingDir `{}`",
            raw.escape_debug()
        ));
    }
    // Collapse redundant `/` and `.` segments (e.g. `WORKDIR /app/`) before checking
    // `AbsolutePath`.
    let mut normalized = String::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        normalized.push('/');
        normalized.push_str(segment);
    }
    if normalized.is_empty() {
        return Ok(AbsolutePath::root());
    }
    AbsolutePath::try_from(normalized)
        .map_err(|why| format!("image `{image}` has invalid WorkingDir `{raw}`: {why}"))
}

fn total_image_size(target_size: i64, manifest: &ManifestJson, manifest_len: usize) -> u64 {
    let manifest_bytes = u64::try_from(target_size).unwrap_or(manifest_len as u64);
    let config_bytes = u64::try_from(manifest.config.size).unwrap_or(0);
    let layers_bytes: u64 = manifest
        .layers
        .iter()
        .map(|layer| u64::try_from(layer.size).unwrap_or(0))
        .fold(0_u64, u64::saturating_add);
    manifest_bytes
        .saturating_add(config_bytes)
        .saturating_add(layers_bytes)
}

pub(crate) fn find_image_by_digest(
    socket: &Path,
    namespace: &str,
    digest: &str,
) -> Result<Option<ImageInfo>, String> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status(&format!("finding image `{digest}`"), &status))?;
    let response: ListImagesResponse = session
        .unary(
            PATH_IMAGES_LIST,
            &ListImagesRequest {
                filters: vec![format!("target.digest=={digest}")],
            },
            Some(deadline),
        )
        .map_err(|status| format_status(&format!("finding image `{digest}`"), &status))?;
    let chosen = response
        .images
        .iter()
        .find(|image| {
            image
                .target
                .as_ref()
                .is_some_and(|t| MANIFEST_MEDIA_TYPES.contains(&t.media_type.as_str()))
        })
        .or_else(|| response.images.first());
    let Some(image) = chosen else {
        return Ok(None);
    };
    get_image_on(&mut session, &image.name, deadline)
}

pub(crate) fn list_images(socket: &Path, namespace: &str) -> Result<Vec<ListedImage>, String> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status("listing images", &status))?;
    let response: ListImagesResponse = session
        .unary(
            PATH_IMAGES_LIST,
            &ListImagesRequest {
                filters: Vec::new(),
            },
            Some(deadline),
        )
        .map_err(|status| format_status("listing images", &status))?;

    Ok(response
        .images
        .into_iter()
        .map(|image| {
            let (digest, media_type, size_bytes) = image.target.map_or_else(
                || (String::new(), String::new(), 0),
                |desc| {
                    (
                        desc.digest,
                        desc.media_type,
                        u64::try_from(desc.size).unwrap_or(0),
                    )
                },
            );
            ListedImage {
                name: image.name,
                digest,
                media_type,
                size_bytes,
                labels: image.labels,
            }
        })
        .collect())
}

pub(crate) fn delete_image(socket: &Path, namespace: &str, name: &str) -> Result<(), String> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut session = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status(&format!("deleting image `{name}`"), &status))?;
    let result: Result<Empty, _> = session.unary(
        PATH_IMAGES_DELETE,
        &DeleteImageRequest {
            name: name.to_owned(),
            sync: true,
            target: None,
        },
        Some(deadline),
    );
    match result {
        Ok(_) => Ok(()),
        Err(status) if status.code() == Some(GrpcCode::NotFound) => Ok(()),
        Err(status) => Err(format_status(&format!("deleting image `{name}`"), &status)),
    }
}

fn read_content_blob(
    session: &mut Session<'_>,
    digest: &str,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let chunks: Vec<ReadContentResponse> = session
        .server_streaming(
            PATH_CONTENT_READ,
            &ReadContentRequest {
                digest: digest.to_owned(),
                offset: 0,
                size: 0,
            },
            Some(deadline),
            MAX_JSON_BLOB_BYTES,
        )
        .map_err(|status| format_status(&format!("reading content `{digest}`"), &status))?;

    let mut data = Vec::new();
    for chunk in chunks {
        if data.len().saturating_add(chunk.data.len()) > MAX_JSON_BLOB_BYTES {
            return Err(format!(
                "content blob `{digest}` exceeds the {MAX_JSON_BLOB_BYTES}-byte metadata cap"
            ));
        }
        data.extend_from_slice(&chunk.data);
    }
    Ok(data)
}

pub(crate) fn pull_image(
    socket: &Path,
    namespace: &str,
    reference: &str,
    platform: &Platform,
    auth: Option<&PullAuth>,
    plain_http: bool,
    timeout: Duration,
) -> Result<ImageInfo, String> {
    let deadline = Instant::now() + timeout;
    if let Some(auth) = auth {
        let (stream_id, auth_stream) = open_auth_stream(socket, namespace, deadline)?;
        let request = build_transfer_request(reference, platform, stream_id, plain_http);
        let transfer_stream =
            GrpcStream::start_unary(socket, namespace, PATH_TRANSFER, &request, deadline)
                .map_err(|status| format_transfer_error(reference, &status, None))?;
        run_authenticated_transfer(transfer_stream, auth_stream, auth, reference, deadline)?;
    } else {
        let request = build_transfer_request(reference, platform, String::new(), plain_http);
        let _ = remaining(deadline, &format!("pulling image `{reference}`"))?;
        let mut session = Session::connect(socket, namespace, Some(deadline))
            .map_err(|status| format_transfer_error(reference, &status, None))?;
        let result: Result<Empty, _> = session.unary(PATH_TRANSFER, &request, Some(deadline));
        if let Err(status) = result {
            return Err(format_transfer_error(reference, &status, None));
        }
    }

    let mut inspect = Session::connect(socket, namespace, Some(deadline))
        .map_err(|status| format_status(&format!("getting image `{reference}`"), &status))?;
    get_image_on(&mut inspect, reference, deadline)?.ok_or_else(|| {
        format!("pulling `{reference}` succeeded, but containerd does not list the image")
    })
}

fn format_transfer_error(reference: &str, status: &GrpcError, auth_error: Option<&str>) -> String {
    let mut message = if status.code() == Some(GrpcCode::Unimplemented) {
        format!(
            "pulling image `{reference}` failed: containerd's Transfer service is unimplemented: \
             upgrade containerd to 1.7 or later"
        )
    } else {
        format_status(&format!("pulling image `{reference}`"), status)
    };
    if let Some(cred_err) = auth_error {
        message = format!("{message}; credential error: {cred_err}");
    }
    message
}

fn build_transfer_request(
    reference: &str,
    platform: &Platform,
    auth_stream_id: String,
    plain_http: bool,
) -> TransferRequest {
    let source = OciRegistry {
        reference: reference.to_owned(),
        resolver: Some(RegistryResolver {
            auth_stream: auth_stream_id,
            headers: BTreeMap::new(),
            host_dir: String::new(),
            default_scheme: if plain_http { "http" } else { "https" }.to_owned(),
            http_debug: 0,
            logs_stream: String::new(),
        }),
    };
    let proto_platform = proto::Platform {
        os: platform.os.clone(),
        architecture: platform.architecture.clone(),
        variant: platform.variant.clone().unwrap_or_default(),
        os_version: String::new(),
        os_features: Vec::new(),
    };
    let destination = ImageStore {
        name: reference.to_owned(),
        labels: BTreeMap::new(),
        platforms: vec![proto_platform.clone()],
        all_metadata: false,
        manifest_limit: 0,
        unpacks: vec![UnpackConfiguration {
            platform: Some(proto_platform),
            snapshotter: SNAPSHOTTER.to_owned(),
        }],
    };
    TransferRequest {
        source: Some(Any::pack(TYPE_URL_OCI_REGISTRY, &source)),
        destination: Some(Any::pack(TYPE_URL_IMAGE_STORE, &destination)),
        options: None,
    }
}

fn open_auth_stream(
    socket: &Path,
    namespace: &str,
    deadline: Instant,
) -> Result<(String, GrpcStream), String> {
    let seq = AUTH_STREAM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stream_id = format!("pumpkin-creds-{pid}-{nanos}-{seq}");

    let mut stream = GrpcStream::open_bidi(socket, namespace, PATH_STREAMING, deadline)
        .map_err(|status| format_status("opening containerd auth stream", &status))?;
    let init = Any::pack(
        TYPE_URL_STREAM_INIT,
        &StreamInit {
            id: stream_id.clone(),
        },
    );
    stream
        .send_message(&init, Some(deadline))
        .map_err(|status| format_status("sending containerd auth stream init", &status))?;

    // Containerd sends an empty Any ack once the stream ID is registered in its StreamManager.
    let ack: Option<Any> = stream
        .read_message(Some(deadline))
        .map_err(|status| format_status("acknowledging containerd auth stream", &status))?;
    if ack.is_none() {
        return Err("containerd closed the auth stream before acknowledging init".to_owned());
    }
    Ok((stream_id, stream))
}

fn run_authenticated_transfer(
    mut transfer_stream: GrpcStream,
    auth_stream: GrpcStream,
    auth: &PullAuth,
    reference: &str,
    deadline: Instant,
) -> Result<(), String> {
    let mut auth_stream = Some(auth_stream);
    let mut auth_error: Option<String> = None;

    loop {
        // Drain every frame/message already buffered in userspace before sleeping in `poll(2)`,
        // including coalesced `StreamInit`+`AuthRequest` reads or frames queued during writes.
        while transfer_stream.has_buffered_data()
            || auth_stream
                .as_ref()
                .is_some_and(GrpcStream::has_buffered_data)
        {
            if auth_stream
                .as_ref()
                .is_some_and(GrpcStream::has_buffered_data)
            {
                pump_auth_stream(&mut auth_stream, auth, deadline, &mut auth_error, false);
            }
            if transfer_stream.has_buffered_data()
                && let Some(result) = drain_transfer(&mut transfer_stream, deadline, false)
            {
                drop(auth_stream);
                return result
                    .map_err(|err| format_transfer_error(reference, &err, auth_error.as_deref()));
            }
        }

        let (transfer_ready, auth_ready) =
            poll_transfer_pair(&transfer_stream, auth_stream.as_ref(), deadline, reference)?;

        if auth_ready {
            pump_auth_stream(&mut auth_stream, auth, deadline, &mut auth_error, true);
        }
        if transfer_ready && let Some(result) = drain_transfer(&mut transfer_stream, deadline, true)
        {
            drop(auth_stream);
            return result
                .map_err(|err| format_transfer_error(reference, &err, auth_error.as_deref()));
        }
    }
}

fn poll_transfer_pair(
    transfer_stream: &GrpcStream,
    auth_stream: Option<&GrpcStream>,
    deadline: Instant,
    reference: &str,
) -> Result<(bool, bool), String> {
    loop {
        let timeout = deadline_timespec(Some(deadline))
            .map_err(|_| format!("timed out before pulling image `{reference}`"))?;
        let result = if let Some(auth) = auth_stream {
            let mut polled = [
                PollFd::new(transfer_stream, PollFlags::IN),
                PollFd::new(auth, PollFlags::IN),
            ];
            match event::poll(&mut polled, timeout.as_ref()) {
                Ok(0) => return Err(format!("timed out before pulling image `{reference}`")),
                Ok(_) => Ok((
                    !polled[0].revents().is_empty(),
                    !polled[1].revents().is_empty(),
                )),
                Err(err) => Err(err),
            }
        } else {
            let mut polled = [PollFd::new(transfer_stream, PollFlags::IN)];
            match event::poll(&mut polled, timeout.as_ref()) {
                Ok(0) => return Err(format!("timed out before pulling image `{reference}`")),
                Ok(_) => Ok((!polled[0].revents().is_empty(), false)),
                Err(err) => Err(err),
            }
        };
        match result {
            Ok(flags) => return Ok(flags),
            Err(Errno::INTR) => {}
            Err(err) => {
                return Err(format!(
                    "polling containerd transfer streams for `{reference}` failed: {err}"
                ));
            }
        }
    }
}

fn drain_transfer(
    transfer_stream: &mut GrpcStream,
    deadline: Instant,
    read_socket: bool,
) -> Option<Result<(), GrpcError>> {
    let pump = if read_socket {
        transfer_stream.pump_readable(Some(deadline))
    } else {
        transfer_stream.drain_buffered(Some(deadline))
    };
    match pump {
        Ok(outcome) => outcome.ended,
        Err(err) => Some(Err(err)),
    }
}

fn pump_auth_stream(
    auth_slot: &mut Option<GrpcStream>,
    auth: &PullAuth,
    deadline: Instant,
    auth_error: &mut Option<String>,
    read_socket: bool,
) {
    let Some(stream) = auth_slot.as_mut() else {
        return;
    };
    let pump = if read_socket {
        stream.pump_readable(Some(deadline))
    } else {
        stream.drain_buffered(Some(deadline))
    };
    let outcome = match pump {
        Ok(outcome) => outcome,
        Err(status) => {
            if auth_error.is_none() {
                *auth_error = Some(format_status("reading containerd auth stream", &status));
            }
            *auth_slot = None;
            return;
        }
    };

    for raw in outcome.messages {
        if let Err(err) = handle_auth_message(stream, auth, &raw, deadline) {
            if auth_error.is_none() {
                *auth_error = Some(err);
            }
            // Drop the stream so containerd sees EOF immediately instead of waiting for a reply.
            *auth_slot = None;
            return;
        }
    }

    if let Some(ended) = outcome.ended {
        if let Err(status) = ended
            && auth_error.is_none()
        {
            *auth_error = Some(format_status("reading containerd auth stream", &status));
        }
        *auth_slot = None;
    }
}

fn handle_auth_message(
    stream: &mut GrpcStream,
    auth: &PullAuth,
    raw: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    let message = Any::decode(raw)
        .map_err(|_| "containerd sent a malformed Any envelope on the auth stream".to_owned())?;
    if message.type_url != TYPE_URL_AUTH_REQUEST {
        return Ok(());
    }
    let req = AuthRequest::decode(message.value.as_slice())
        .map_err(|_| "containerd sent a malformed AuthRequest message".to_owned())?;
    let helper_timeout =
        remaining(deadline, "resolving registry credentials")?.min(CREDENTIAL_HELPER_TIMEOUT);
    let response = resolve_auth(auth, &req.host, helper_timeout)?;
    let packed = Any::pack(TYPE_URL_AUTH_RESPONSE, &response);
    stream
        .send_message(&packed, Some(deadline))
        .map_err(|status| format_status("sending containerd auth response", &status))
}

fn resolve_auth(auth: &PullAuth, host: &str, timeout: Duration) -> Result<AuthResponse, String> {
    match auth {
        PullAuth::CredentialHelper(helper) => invoke_credential_helper(helper, host, timeout),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CredentialHelperOutput {
    username: String,
    secret: String,
}

fn docker_credential_key(host: &str) -> &str {
    match host {
        "registry-1.docker.io" | "docker.io" => "https://index.docker.io/v1/",
        other => other,
    }
}

fn invoke_credential_helper(
    helper: &str,
    host: &str,
    timeout: Duration,
) -> Result<AuthResponse, String> {
    let program = format!("docker-credential-{helper}");
    let mut command = process::command(&program, Environment::Inherited);
    command.arg("get");
    let run = Run::new(Bound::Within(timeout), Echo::Silent)
        .input(docker_credential_key(host).as_bytes());
    let output = process::run(&mut command, run).map_err(|failure| match failure {
        Failure::Exited { ref output, .. }
            if output.stderr.is_empty() && !output.stdout.is_empty() =>
        {
            let detail = String::from_utf8_lossy(&output.stdout);
            format!(
                "`{program} get` for `{host}` failed ({}): {}",
                output.status,
                detail.trim()
            )
        }
        other => format!("`{program} get` for `{host}` failed: {other}"),
    })?;
    let parsed: CredentialHelperOutput =
        serde_json::from_slice(&output.stdout).map_err(|error| {
            format!("`{program} get` for `{host}` did not return valid JSON: {error}")
        })?;
    if parsed.username == IDENTITY_TOKEN_USER {
        Ok(AuthResponse {
            auth_type: AUTH_TYPE_REFRESH,
            secret: parsed.secret,
            username: String::new(),
            expire_at: None,
        })
    } else {
        Ok(AuthResponse {
            auth_type: AUTH_TYPE_CREDENTIALS,
            secret: parsed.secret,
            username: parsed.username,
            expire_at: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use schema::ir::AbsolutePath;

    use super::parse_working_dir;

    #[test]
    fn working_dir_normalization_and_validation() {
        assert_eq!(parse_working_dir(None, "img"), Ok(AbsolutePath::root()));
        assert_eq!(parse_working_dir(Some(""), "img"), Ok(AbsolutePath::root()));
        assert_eq!(
            parse_working_dir(Some("///"), "img"),
            Ok(AbsolutePath::root())
        );
        assert_eq!(
            parse_working_dir(Some("/app/"), "img"),
            Ok(AbsolutePath::from_static("/app"))
        );
        assert_eq!(
            parse_working_dir(Some("/app//sub/./work/"), "img"),
            Ok(AbsolutePath::from_static("/app/sub/work"))
        );
        assert!(parse_working_dir(Some("relative/dir"), "img").is_err());
        assert!(parse_working_dir(Some("/app/../etc"), "img").is_err());
    }
}
