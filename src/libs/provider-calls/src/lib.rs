//! `docs/provider-programs.md` describes these to whoever writes a program in another language. The
//! guides' tests write its table and its JSON Schema from them.

use std::ffi::OsString;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Raise it with each change that a program has to know of.
pub const VERSION: u32 = 1;

#[derive(Debug)]
pub enum Call<S> {
    // As a CNI plugin's `STATUS` says whether it could do an `ADD`:
    // https://github.com/containernetworking/cni/blob/42e11794c073c4a7f3db324a33d266bdd0344e58/SPEC.md#L337-L340
    Check(Create<S>),
    Create(Create<S>),
    Session(Session<S>),
    Delete(Delete<S>),
}

/// The request of `check`, and of `create`.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(rename = "Create"))]
pub struct Create<S> {
    /// The `settings` of the provider's table and of the class's. Of a name in both, the class's.
    pub settings: S,
    /// The sandbox's, which no other ever has: at most 63 lowercase letters, digits, `.` and `-`.
    pub id: String,
    /// One is `main`. The others are its companions.
    pub containers: Vec<Container>,
    /// The most CPU that the sandbox may use, or each container, where the platform can't limit
    /// them together.
    pub cpu_millis: u64,
    /// The most memory, likewise. A container finds its limit in `/sys/fs/cgroup/memory.max`.
    pub memory_bytes: u64,
    /// The sandbox's hard end, at which its containers exit. If the platform can, have it end the
    /// sandbox then, whatever they do.
    pub until_unix_seconds: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Container {
    /// A DNS label.
    pub name: String,
    /// For Linux on x86-64, with zstd layers. The platform pulls it by a right of its own. Its
    /// environment and working directory apply.
    pub image: String,
    /// Run it as this user, whom the image names too.
    pub user: User,
    /// The container's first process, in place of the image's entrypoint and command. It needs no
    /// capability.
    pub command: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct User {
    /// The user's number.
    pub uid: u32,
    /// The group's number.
    pub gid: u32,
}

/// The request of `session`.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(rename = "Session"))]
pub struct Session<S> {
    /// The `settings` of the provider's table.
    pub settings: S,
    /// The sandbox's.
    pub id: String,
    /// The name of the container that executes `command`.
    pub container: String,
    pub command: Vec<String>,
}

/// The request of `delete`.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(rename = "Delete"))]
pub struct Delete<S> {
    /// The `settings` of the provider's table, as they were when the run began.
    pub settings: S,
    /// The sandbox's.
    pub id: String,
}

/// What a `check` prints if the create could be done.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Checked {
    /// The version of the calls that the program was written for.
    pub version: u32,
}

/// What a `delete` prints.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Deleted {
    /// What was there of the sandbox, for a person to read, or `null` if nothing was.
    // Else serde would take an answer without it for none.
    #[serde(deserialize_with = "Option::deserialize")]
    pub found: Option<String>,
}

pub fn held(sha256: &str) -> Result<PathBuf, String> {
    Ok(stdx::env::cache("programs")?.join(sha256))
}

const CHECK: &str = "check";
const CREATE: &str = "create";
const SESSION: &str = "session";
const DELETE: &str = "delete";

impl<S: Serialize> Call<S> {
    pub fn args(&self) -> serde_json::Result<[String; 2]> {
        let (call, request) = match self {
            Self::Check(create) => (CHECK, serde_json::to_string(create)),
            Self::Create(create) => (CREATE, serde_json::to_string(create)),
            Self::Session(session) => (SESSION, serde_json::to_string(session)),
            Self::Delete(delete) => (DELETE, serde_json::to_string(delete)),
        };
        Ok([call.to_owned(), request?])
    }
}

impl<S: DeserializeOwned> Call<S> {
    pub fn asked(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let args: Vec<_> = (args.into_iter().skip(1))
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let [call, request] = args.as_slice() else {
            return Err("expected a call and its request, as Pumpkin gives them".to_owned());
        };
        let read = match call.as_str() {
            CHECK => serde_json::from_str(request).map(Self::Check),
            CREATE => serde_json::from_str(request).map(Self::Create),
            SESSION => serde_json::from_str(request).map(Self::Session),
            DELETE => serde_json::from_str(request).map(Self::Delete),
            _ => return Err(format!("this version knows no call `{call}`")),
        };
        read.map_err(|error| format!("the request of `{call}` can't be read: {error}"))
    }
}
