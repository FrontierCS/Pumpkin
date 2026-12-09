//! Fail-closed AWS credential resolution, coalescing refresh cache, and testable clock/env sources.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{env, fmt, io};

use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use stdx::Deadline;
use stdx::process::{self, Echo, Environment, Failure, Run};

use crate::Region;
use crate::imds::Imds;
use crate::transport::Sleeper;

const EXPORT_CREDENTIALS_TIMEOUT: Duration = Duration::from_secs(30);
const ADVISORY_REFRESH_WINDOW: SignedDuration = SignedDuration::from_mins(5);
const MANDATORY_REFRESH_WINDOW: SignedDuration = SignedDuration::from_mins(1);
const ADVISORY_COOLDOWN: Duration = Duration::from_secs(60);
const ADVISORY_MIN_CALLER_BUDGET: Duration = Duration::from_secs(5);
const ADVISORY_REFRESH_TIMEOUT: Duration = Duration::from_secs(2);

const EXPLICIT_CREDENTIAL_VARS: &[&str] = &[
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONFIG_FILE",
];

const EXPORT_ALLOWLIST: &[&str] = &[
    "HOME",
    "PATH",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_CA_BUNDLE",
    "SSL_CERT_FILE",
    "ALL_PROXY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "all_proxy",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// AWS signing credentials; [`Debug`](fmt::Debug) always redacts secret material.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub expiration: Option<Timestamp>,
}

impl Credentials {
    /// Rejects empty fields or bytes outside printable ASCII (`0x21..=0x7e`).
    pub(crate) fn validate(&self) -> Result<(), String> {
        validate_graphic_field("AWS access key ID", &self.access_key_id)?;
        validate_graphic_field("AWS secret access key", &self.secret_access_key)?;
        if let Some(token) = &self.session_token {
            validate_graphic_field("AWS session token", token)?;
        }
        Ok(())
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expiration", &self.expiration)
            .finish()
    }
}

fn validate_graphic_field(label: &'static str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} is empty"));
    }
    if !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{label} contains whitespace, control, or non-ASCII bytes"
        ));
    }
    Ok(())
}

/// Environment lookup abstraction avoiding `std::env::set_var` in tests.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub enum Env {
    Process,
    Map(BTreeMap<String, OsString>),
}

impl Env {
    /// Preserves non-UTF-8 OS values losslessly, normalizing empty values to `None`.
    pub fn get_non_empty_os(&self, name: &str) -> Option<Cow<'_, OsStr>> {
        self.get_os(name)
    }

    /// Returns a non-empty UTF-8 value, normalizing `""` to `None`.
    pub fn get_non_empty(&self, name: &str) -> Option<Cow<'_, str>> {
        match self.get_os(name)? {
            Cow::Borrowed(os) => os.to_str().map(Cow::Borrowed),
            Cow::Owned(os) => os.into_string().ok().map(Cow::Owned),
        }
    }

    fn get_os(&self, name: &str) -> Option<Cow<'_, OsStr>> {
        match self {
            Self::Process => env::var_os(name).filter(|v| !v.is_empty()).map(Cow::Owned),
            Self::Map(map) => map
                .get(name)
                .filter(|v| !v.is_empty())
                .map(|v| Cow::Borrowed(v.as_os_str())),
        }
    }
}

/// Monotonic timestamp from [`ClockSource`], immune to wall-clock steps and skew offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MonotonicInstant(Duration);

impl MonotonicInstant {
    pub(crate) fn saturating_add(self, delta: Duration) -> Self {
        Self(self.0.saturating_add(delta))
    }
}

/// Injectable wall and monotonic clock source for deterministic expiry and skew tests.
#[doc(hidden)]
#[derive(Clone)]
pub struct ClockSource(ClockInner);

#[derive(Clone)]
enum ClockInner {
    System { origin: Instant },
    Manual(Arc<Mutex<ManualClock>>),
}

struct ManualClock {
    wall: Timestamp,
    mono: Duration,
}

impl ClockSource {
    pub fn system() -> Self {
        Self(ClockInner::System {
            origin: Instant::now(),
        })
    }

    pub fn manual(wall: Timestamp) -> Self {
        Self(ClockInner::Manual(Arc::new(Mutex::new(ManualClock {
            wall,
            mono: Duration::ZERO,
        }))))
    }

    pub fn now(&self) -> Timestamp {
        match &self.0 {
            ClockInner::System { .. } => Timestamp::now(),
            ClockInner::Manual(state) => stdx::unpoisoned(state.lock()).wall,
        }
    }

    pub(crate) fn monotonic_now(&self) -> MonotonicInstant {
        match &self.0 {
            ClockInner::System { origin } => MonotonicInstant(origin.elapsed()),
            ClockInner::Manual(state) => MonotonicInstant(stdx::unpoisoned(state.lock()).mono),
        }
    }

    pub fn advance_wall(&self, delta: SignedDuration) {
        if let ClockInner::Manual(state) = &self.0 {
            let mut guard = stdx::unpoisoned(state.lock());
            guard.wall = guard.wall.checked_add(delta).unwrap_or(guard.wall);
        }
    }

    pub fn advance_monotonic(&self, delta: Duration) {
        if let ClockInner::Manual(state) = &self.0 {
            let mut guard = stdx::unpoisoned(state.lock());
            guard.mono = guard.mono.saturating_add(delta);
        }
    }
}

impl fmt::Debug for ClockSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            ClockInner::System { .. } => f.write_str("ClockSource::System"),
            ClockInner::Manual(_) => f.write_str("ClockSource::Manual"),
        }
    }
}

/// Categorized credential resolution or refresh failure.
#[doc(hidden)]
#[derive(Debug)]
pub enum CredentialError {
    Failed(String),
    DeadlineExceeded,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) => f.write_str(message),
            Self::DeadlineExceeded => f.write_str("AWS credential retrieval timed out"),
        }
    }
}

pub(crate) struct LeasedCredentials {
    pub(crate) credentials: Credentials,
    pub(crate) generation: Option<u64>,
}

impl LeasedCredentials {
    fn fixed(credentials: &Credentials) -> Self {
        Self {
            credentials: credentials.clone(),
            generation: None,
        }
    }

    fn refreshable(credentials: &Credentials, generation: u64) -> Self {
        Self {
            credentials: credentials.clone(),
            generation: Some(generation),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshSource {
    Imds,
    ExportProcess,
}

enum CacheState {
    Fixed(Credentials),
    Refreshable {
        source: RefreshSource,
        current: Credentials,
        generation: u64,
        next_advisory_refresh_at: Option<MonotonicInstant>,
        refreshing: bool,
        allow_uncalibrated_initial: bool,
    },
}

pub(crate) struct CredentialCache {
    state: Mutex<CacheState>,
    ready: Condvar,
    imds_base: String,
    export_program: OsString,
    env: Env,
    region: Region,
    clock: ClockSource,
    sleeper: Sleeper,
    clock_offset_secs: AtomicI64,
    calibrated: AtomicBool,
}

impl fmt::Debug for CredentialCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never acquire `self.state` inside `Debug`, and print non-secret metadata only.
        f.debug_struct("CredentialCache")
            .field("region", &self.region)
            .field("imds_base", &self.imds_base)
            .finish_non_exhaustive()
    }
}

pub(crate) struct CacheInit {
    pub(crate) env: Env,
    pub(crate) region: Region,
    pub(crate) imds_base: String,
    pub(crate) export_program: OsString,
    pub(crate) static_credentials: Option<Credentials>,
    pub(crate) clock: ClockSource,
    pub(crate) sleeper: Sleeper,
}

impl CredentialCache {
    pub(crate) fn connect(init: CacheInit, deadline: Deadline) -> Result<Self, String> {
        let state = resolve_initial(&init, deadline)?;
        Ok(Self {
            state: Mutex::new(state),
            ready: Condvar::new(),
            imds_base: init.imds_base,
            export_program: init.export_program,
            env: init.env,
            region: init.region,
            clock: init.clock,
            sleeper: init.sleeper,
            clock_offset_secs: AtomicI64::new(0),
            calibrated: AtomicBool::new(false),
        })
    }

    pub(crate) fn effective_now(&self) -> Timestamp {
        let local_now = self.clock.now();
        let offset = self.clock_offset_secs.load(Ordering::Acquire);
        local_now
            .checked_add(SignedDuration::from_secs(offset))
            .unwrap_or(local_now)
    }

    pub(crate) fn note_response_observed(&self) {
        self.calibrated.store(true, Ordering::Release);
    }

    pub(crate) fn calibrate_clock_skew(
        &self,
        server_time: Timestamp,
        signing_time: Timestamp,
        threshold: SignedDuration,
    ) -> bool {
        if server_time.duration_since(signing_time).abs() <= threshold {
            return false;
        }
        let fresh_local_now = self.clock.now();
        let offset = server_time
            .as_second()
            .saturating_sub(fresh_local_now.as_second());
        if fresh_local_now
            .checked_add(SignedDuration::from_secs(offset))
            .is_err()
        {
            return false;
        }
        self.clock_offset_secs.store(offset, Ordering::Release);
        self.calibrated.store(true, Ordering::Release);
        true
    }

    pub(crate) fn lease(&self, deadline: Deadline) -> Result<LeasedCredentials, CredentialError> {
        loop {
            match self.inspect_for_lease(deadline)? {
                LeaseAction::Return(leased) => return Ok(leased),
                LeaseAction::AdvisoryRefresh { source, fallback } => {
                    let attempt_deadline =
                        deadline.earlier(Deadline::after(ADVISORY_REFRESH_TIMEOUT));
                    return self.run_refresh(source, deadline, attempt_deadline, Some(fallback));
                }
                LeaseAction::MandatoryRefresh { source } => {
                    return self.run_refresh(source, deadline, deadline, None);
                }
                LeaseAction::Waited => {}
            }
        }
    }

    pub(crate) fn force_refresh(
        &self,
        failed_generation: u64,
        deadline: Deadline,
    ) -> Result<LeasedCredentials, CredentialError> {
        loop {
            let mut guard = stdx::unpoisoned(self.state.lock());
            match &mut *guard {
                CacheState::Fixed(creds) => return Ok(LeasedCredentials::fixed(creds)),
                CacheState::Refreshable {
                    source,
                    current,
                    generation,
                    refreshing,
                    allow_uncalibrated_initial,
                    ..
                } => {
                    *allow_uncalibrated_initial = false;
                    if *generation != failed_generation {
                        return Ok(LeasedCredentials::refreshable(current, *generation));
                    }
                    if *refreshing {
                        let Some(left) = deadline.remaining() else {
                            return Err(CredentialError::DeadlineExceeded);
                        };
                        let _ = stdx::unpoisoned(self.ready.wait_timeout(guard, left));
                        continue;
                    }
                    *refreshing = true;
                    let source = *source;
                    drop(guard);
                    return self.run_refresh(source, deadline, deadline, None);
                }
            }
        }
    }

    fn inspect_for_lease(&self, deadline: Deadline) -> Result<LeaseAction, CredentialError> {
        let mut guard = stdx::unpoisoned(self.state.lock());
        match &mut *guard {
            CacheState::Fixed(creds) => Ok(LeaseAction::Return(LeasedCredentials::fixed(creds))),
            CacheState::Refreshable {
                source,
                current,
                generation,
                next_advisory_refresh_at,
                refreshing,
                allow_uncalibrated_initial,
            } => {
                let leased = || LeasedCredentials::refreshable(current, *generation);
                let Some(until_expiry) = current
                    .expiration
                    .map(|exp| exp.duration_since(self.effective_now()))
                else {
                    return Ok(LeaseAction::Return(leased()));
                };
                if until_expiry > ADVISORY_REFRESH_WINDOW {
                    return Ok(LeaseAction::Return(leased()));
                }
                if until_expiry > MANDATORY_REFRESH_WINDOW {
                    let mono_now = self.clock.monotonic_now();
                    let skip = deadline.remaining() < Some(ADVISORY_MIN_CALLER_BUDGET)
                        || *refreshing
                        || next_advisory_refresh_at.is_some_and(|at| mono_now < at);
                    if skip {
                        return Ok(LeaseAction::Return(leased()));
                    }
                    *refreshing = true;
                    return Ok(LeaseAction::AdvisoryRefresh {
                        source: *source,
                        fallback: leased(),
                    });
                }
                if *allow_uncalibrated_initial
                    && *generation == 1
                    && !self.calibrated.load(Ordering::Acquire)
                {
                    return Ok(LeaseAction::Return(leased()));
                }
                if *refreshing {
                    let Some(left) = deadline.remaining() else {
                        return Err(CredentialError::DeadlineExceeded);
                    };
                    let _ = stdx::unpoisoned(self.ready.wait_timeout(guard, left));
                    return Ok(LeaseAction::Waited);
                }
                *refreshing = true;
                Ok(LeaseAction::MandatoryRefresh { source: *source })
            }
        }
    }

    fn run_refresh(
        &self,
        source: RefreshSource,
        caller_deadline: Deadline,
        attempt_deadline: Deadline,
        fallback: Option<LeasedCredentials>,
    ) -> Result<LeasedCredentials, CredentialError> {
        let mut guard_flag = RefreshGuard {
            state: &self.state,
            ready: &self.ready,
            armed: true,
        };
        let refreshed = self.refresh_from(source, caller_deadline, attempt_deadline);
        let mut guard = stdx::unpoisoned(self.state.lock());
        guard_flag.armed = false;
        let mono_after = self.clock.monotonic_now();
        let now = self.effective_now();
        let outcome = match &mut *guard {
            CacheState::Fixed(_) => fallback.ok_or_else(|| {
                CredentialError::Failed("cannot refresh fixed AWS credentials".to_owned())
            }),
            CacheState::Refreshable {
                current,
                generation,
                next_advisory_refresh_at,
                refreshing,
                allow_uncalibrated_initial,
                ..
            } => {
                *refreshing = false;
                match refreshed {
                    Ok(new) if new.expiration.is_none_or(|exp| exp > now) => {
                        *current = new;
                        *generation += 1;
                        *allow_uncalibrated_initial = false;
                        *next_advisory_refresh_at =
                            advisory_cooldown(current.expiration, now, mono_after);
                        Ok(LeasedCredentials::refreshable(current, *generation))
                    }
                    other => {
                        if let Some(leased) = fallback {
                            *next_advisory_refresh_at =
                                Some(mono_after.saturating_add(ADVISORY_COOLDOWN));
                            Ok(leased)
                        } else {
                            Err(match other {
                                Ok(_) => CredentialError::Failed(
                                    "refreshed AWS credentials are already expired".to_owned(),
                                ),
                                Err(error) => error,
                            })
                        }
                    }
                }
            }
        };
        drop(guard);
        self.ready.notify_all();
        outcome
    }

    fn refresh_from(
        &self,
        source: RefreshSource,
        caller_deadline: Deadline,
        attempt_deadline: Deadline,
    ) -> Result<Credentials, CredentialError> {
        match source {
            RefreshSource::Imds => Imds::at(&self.imds_base).credentials(
                caller_deadline,
                attempt_deadline,
                3,
                &self.sleeper,
            ),
            RefreshSource::ExportProcess => export_credentials(
                &self.export_program,
                &self.env,
                &self.region,
                caller_deadline,
                attempt_deadline,
            )
            .map_err(ExportFailure::into_credential_error),
        }
    }
}

fn advisory_cooldown(
    expiration: Option<Timestamp>,
    now: Timestamp,
    mono_after: MonotonicInstant,
) -> Option<MonotonicInstant> {
    expiration.and_then(|exp| {
        (exp.duration_since(now) <= ADVISORY_REFRESH_WINDOW)
            .then(|| mono_after.saturating_add(ADVISORY_COOLDOWN))
    })
}

enum LeaseAction {
    Return(LeasedCredentials),
    AdvisoryRefresh {
        source: RefreshSource,
        fallback: LeasedCredentials,
    },
    MandatoryRefresh {
        source: RefreshSource,
    },
    Waited,
}

/// Ensures `refreshing` is cleared and waiting threads are woken if I/O panics or returns early.
struct RefreshGuard<'a> {
    state: &'a Mutex<CacheState>,
    ready: &'a Condvar,
    armed: bool,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = stdx::unpoisoned(self.state.lock());
            if let CacheState::Refreshable { refreshing, .. } = &mut *guard {
                *refreshing = false;
            }
            drop(guard);
            self.ready.notify_all();
        }
    }
}

enum ExportTrigger {
    None,
    Strict,
    ImplicitConfigOnly,
}

enum ExportFailure {
    DeadlineExceeded,
    UnstartedNotFound(String),
    NoCredentialsFound(String),
    Failed(String),
}

impl ExportFailure {
    fn into_credential_error(self) -> CredentialError {
        match self {
            Self::DeadlineExceeded => CredentialError::DeadlineExceeded,
            Self::UnstartedNotFound(msg) | Self::NoCredentialsFound(msg) | Self::Failed(msg) => {
                CredentialError::Failed(msg)
            }
        }
    }
}

fn no_credentials_error(imds_reason: &str) -> String {
    format!(
        "no AWS credentials found (checked environment variables and AWS config; EC2 instance \
         metadata {imds_reason}): attach an EC2 instance profile, set AWS_ACCESS_KEY_ID and \
         AWS_SECRET_ACCESS_KEY, or configure a profile with AWS CLI v2"
    )
}

fn resolve_initial(init: &CacheInit, deadline: Deadline) -> Result<CacheState, String> {
    if let Some(creds) = &init.static_credentials {
        creds.validate()?;
        return Ok(CacheState::Fixed(creds.clone()));
    }
    if let Some(creds) = resolve_env_credentials(&init.env)? {
        return Ok(CacheState::Fixed(creds));
    }
    let trigger = detect_export_trigger(&init.env);
    if !matches!(trigger, ExportTrigger::None) {
        let exported = export_credentials(
            &init.export_program,
            &init.env,
            &init.region,
            deadline,
            deadline,
        );
        match (trigger, exported) {
            (_, Ok(creds)) => {
                return Ok(initial_refreshable(
                    RefreshSource::ExportProcess,
                    creds,
                    init,
                ));
            }
            (
                ExportTrigger::ImplicitConfigOnly,
                Err(ExportFailure::UnstartedNotFound(_) | ExportFailure::NoCredentialsFound(_)),
            ) => {
                // Narrow fall-through: `~/.aws/config` held no credentials (e.g. region only).
            }
            (_, Err(error)) => return Err(error.into_credential_error().to_string()),
        }
    }
    if init
        .env
        .get_non_empty("AWS_EC2_METADATA_DISABLED")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return Err(no_credentials_error(
            "skipped because AWS_EC2_METADATA_DISABLED=true",
        ));
    }
    match Imds::at(&init.imds_base).credentials(deadline, deadline, 1, &init.sleeper) {
        Ok(creds) => Ok(initial_refreshable(RefreshSource::Imds, creds, init)),
        Err(error) => Err(no_credentials_error(&format!("failed: {error}"))),
    }
}

fn initial_refreshable(
    source: RefreshSource,
    current: Credentials,
    init: &CacheInit,
) -> CacheState {
    let now = init.clock.now();
    let allow_uncalibrated_initial = current
        .expiration
        .is_some_and(|exp| exp.duration_since(now) <= MANDATORY_REFRESH_WINDOW);
    CacheState::Refreshable {
        source,
        current,
        generation: 1,
        next_advisory_refresh_at: None,
        refreshing: false,
        allow_uncalibrated_initial,
    }
}

fn resolve_env_credentials(env: &Env) -> Result<Option<Credentials>, String> {
    let key = env_utf8_var(env, "AWS_ACCESS_KEY_ID")?;
    let secret = env_utf8_var(env, "AWS_SECRET_ACCESS_KEY")?;
    let token = env_utf8_var(env, "AWS_SESSION_TOKEN")?;
    match (key, secret, token) {
        (Some(access_key_id), Some(secret_access_key), session_token) => {
            let creds = Credentials {
                access_key_id,
                secret_access_key,
                session_token,
                expiration: None,
            };
            creds.validate()?;
            Ok(Some(creds))
        }
        (None, None, None) => Ok(None),
        _ => Err(
            "incomplete AWS environment credentials: set both AWS_ACCESS_KEY_ID and \
             AWS_SECRET_ACCESS_KEY (and optional AWS_SESSION_TOKEN), or unset all three"
                .to_owned(),
        ),
    }
}

fn env_utf8_var(env: &Env, name: &'static str) -> Result<Option<String>, String> {
    let Some(raw) = env.get_non_empty_os(name) else {
        return Ok(None);
    };
    let text = raw
        .to_str()
        .ok_or_else(|| format!("{name} contains non-UTF-8 bytes"))?;
    Ok(Some(text.to_owned()))
}

fn detect_export_trigger(env: &Env) -> ExportTrigger {
    if EXPLICIT_CREDENTIAL_VARS
        .iter()
        .any(|var| env.get_non_empty_os(var).is_some())
    {
        return ExportTrigger::Strict;
    }
    let Some(home) = env.get_non_empty_os("HOME") else {
        return ExportTrigger::None;
    };
    let home = Path::new(&*home);
    if !home.is_absolute() {
        return ExportTrigger::None;
    }
    let aws_dir = home.join(".aws");
    if aws_dir.join("credentials").exists() {
        return ExportTrigger::Strict;
    }
    if aws_dir.join("config").exists() {
        return ExportTrigger::ImplicitConfigOnly;
    }
    ExportTrigger::None
}

fn export_credentials(
    program: &OsStr,
    env: &Env,
    region: &Region,
    caller_deadline: Deadline,
    attempt_deadline: Deadline,
) -> Result<Credentials, ExportFailure> {
    if caller_deadline.remaining().is_none() {
        return Err(ExportFailure::DeadlineExceeded);
    }
    let mut command = process::command(program, Environment::Only(&[]));
    for &var in EXPORT_ALLOWLIST {
        if let Some(value) = env.get_non_empty_os(var) {
            command.env(var, &*value);
        }
    }
    // Keep `aws` from probing IMDS internally when `~/.aws/config` carries only a region.
    command.env("AWS_EC2_METADATA_DISABLED", "true");
    command.args([
        "configure",
        "export-credentials",
        "--format",
        "process",
        "--no-cli-pager",
        "--region",
        region.as_str(),
    ]);
    let sub_deadline = attempt_deadline.earlier(Deadline::after(EXPORT_CREDENTIALS_TIMEOUT));
    let run = Run::new(process::Bound::By(sub_deadline), Echo::Silent)
        .named("aws configure export-credentials");
    let output = process::run(&mut command, run)
        .map_err(|f| classify_export_failure(&f, caller_deadline))?;
    parse_export_credentials(&output.stdout).map_err(ExportFailure::Failed)
}

fn classify_export_failure(failure: &Failure, caller_deadline: Deadline) -> ExportFailure {
    // Never format `Failure` with `Debug`, because `Failure::Exited` retains raw stdout bytes.
    match failure {
        Failure::Unended { .. } => {
            if caller_deadline.remaining().is_none() {
                ExportFailure::DeadlineExceeded
            } else {
                ExportFailure::Failed(format!(
                    "aws configure export-credentials timed out after \
                     {EXPORT_CREDENTIALS_TIMEOUT:?}: {failure}"
                ))
            }
        }
        Failure::Unstarted { error, .. } if error.kind() == io::ErrorKind::NotFound => {
            ExportFailure::UnstartedNotFound(format!(
                "{}: install AWS CLI v2 on `PATH`",
                failure.unadvised()
            ))
        }
        Failure::Exited { .. }
            if failure
                .reported()
                .contains("Unable to retrieve credentials: no credentials found") =>
        {
            ExportFailure::NoCredentialsFound(failure.to_string())
        }
        Failure::Unstarted { .. } | Failure::Unwatched { .. } | Failure::Exited { .. } => {
            ExportFailure::Failed(failure.to_string())
        }
    }
}

/// Parses `aws configure export-credentials --format process` JSON without echoing secret values.
fn parse_export_credentials(stdout: &[u8]) -> Result<Credentials, String> {
    let value: Value = serde_json::from_slice(stdout).map_err(|err| {
        format!(
            "aws configure export-credentials output is not valid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| "aws configure export-credentials output is not a JSON object".to_owned())?;
    let version = object.get("Version").and_then(Value::as_u64);
    if version != Some(1) {
        return Err(
            "aws configure export-credentials output must have integer `Version` 1".to_owned(),
        );
    }
    let access_key_id = required_export_string(object, "AccessKeyId")?;
    let secret_access_key = required_export_string(object, "SecretAccessKey")?;
    let session_token = optional_export_string(object, "SessionToken")?;
    let expiration = match optional_export_string(object, "Expiration")? {
        Some(raw) => Some(Timestamp::from_str(&raw).map_err(|_| {
            "aws configure export-credentials output has an invalid RFC 3339 `Expiration`"
                .to_owned()
        })?),
        None => None,
    };
    let creds = Credentials {
        access_key_id,
        secret_access_key,
        session_token,
        expiration,
    };
    creds.validate()?;
    Ok(creds)
}

fn required_export_string(
    object: &serde_json::Map<String, Value>,
    key: &'static str,
) -> Result<String, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("aws configure export-credentials output is missing non-empty `{key}`")
        })
}

fn optional_export_string(
    object: &serde_json::Map<String, Value>,
    key: &'static str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(format!(
            "aws configure export-credentials output has invalid `{key}`"
        )),
    }
}
