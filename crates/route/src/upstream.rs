//! The endpoint, credentials and admission rules for a model request.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;
use std::{fmt, fs};

use gateway::ModelRequest;
use http_client::http::header::{AUTHORIZATION, CONTENT_ENCODING};
use http_client::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use schema::ir::{Api, ModelBudget, ModelName, Name};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod stream;

use super::closure::{Closed, Headers, Refusal, Route, Status, parsed, refusal};
use super::usage::{Failure, Usage};

const WRITE_TIMEOUT: Duration = Duration::from_secs(300);

/// How much of a 400's body the upstream reads before its client hears the head, of an API whose
/// 400 may refuse the key.
// A refusal of the key is one short JSON error. A body past this refuses none, and is relayed.
const MAX_KEY_REFUSAL_BYTES: usize = 16 * 1024;

/// How much of an upstream's body a refusal in its place shows, as the provider's reason
/// ([`reason`]).
// A provider's JSON error, whose message is a sentence or two, fits. Envoy's tap keeps as much of
// a body by default, and HAProxy as much of a URI in its logs:
// https://github.com/envoyproxy/envoy/blob/96701cb24611b0f3aac1cc0dd8bf8589fbdf8e9e/api/envoy/config/tap/v3/common.proto#L162-L166
// https://github.com/haproxy/haproxy/blob/6cbbecf09734aeb5fa8bb88f36f06a6f6d35e813/include/haproxy/defaults.h#L82-L84
const MAX_REASON_BYTES: usize = 1024;

/// The model provider's endpoint: an `https` URL that names no user, or an `http` URL to a
/// loopback IP address. A port, if it names one, is a number up to 65535.
#[derive(Clone, Debug)]
pub struct UpstreamUrl(Uri);

/// The API key that the model provider takes, read from its file. It is never shown: it has no
/// `Debug` or `Display`, and goes nowhere but upstream.
#[derive(Clone)]
pub struct Key(HeaderValue);

/// The longest a single upstream read may wait, in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ReadIdle(pub NonZeroU32);

impl Default for ReadIdle {
    fn default() -> Self {
        Self(const { NonZeroU32::new(300).unwrap() })
    }
}

impl ReadIdle {
    fn duration(self) -> Duration {
        Duration::from_secs(self.0.get().into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cut {
    IdleRead { seconds: NonZeroU32 },
    Deadline,
    Cancelled,
    Upstream,
    Downstream,
}

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdleRead { seconds } => write!(f, "the upstream read was idle for {seconds} s"),
            Self::Deadline => f.write_str("the request deadline passed"),
            Self::Cancelled => f.write_str("the route ended"),
            Self::Upstream => f.write_str("the upstream response broke off"),
            Self::Downstream => f.write_str("the response could not reach the sandbox"),
        }
    }
}

/// The immutable configuration for forwarding requests to one endpoint.
pub struct Upstream {
    url: Uri,
    authorization: (HeaderName, HeaderValue),
    read_idle: ReadIdle,
    refuses_key: Option<fn(&[u8]) -> bool>,
}

/// How the route answered a model request: never with what the request or the response held.
///
/// An upstream's response comes with the provider's id for the request, if it gave one, which an
/// operator names to ask the provider about the request, the usage that its body reported, if it
/// did ([`Usage`]), and the failure that it stated, if it did ([`Failure`]). A request that the
/// route closed comes with whether it asked for its answer as a `stream`.
#[derive(Debug)]
pub enum Answer {
    /// The upstream response for `model`. A cut preserves the usage and failure
    /// observed before the response broke off or its recipient stopped taking it.
    Forwarded {
        cut: Option<Cut>,
        model: ModelName,
        stream: bool,
        status: u16,
        request_id: Option<String>,
        usage: Option<Usage>,
        failed: Option<Failure>,
    },
    /// With a refusal of the route's own, with `status` and `message`, before the request
    /// reached the upstream, for the reason `bar`.
    Barred {
        bar: Bar,
        status: u16,
        message: String,
    },
    /// With a refusal of the route's own, with `status` and `message`, in place of the
    /// upstream's response for `model` with the status `upstream_status`, if one came.
    Refused {
        key_refused: bool,
        cut: Option<Cut>,
        model: ModelName,
        stream: bool,
        upstream_status: Option<u16>,
        request_id: Option<String>,
        status: u16,
        message: String,
    },
    /// With the route's end, after the request for `model` was handed to the upstream's
    /// connection, which may have sent it whole, and before the response's head came.
    Abandoned { model: ModelName, stream: bool },
}

/// Why the route barred a request before it reached the upstream.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Bar {
    /// The route's rules refused it: its endpoint, its model or its body.
    Rules,
    /// The route had ended, or the model provider had refused its key, which ends it.
    Ended,
    /// The model budget of the entry that took it was spent ([`Admission::Spent`]).
    Budget,
}

/// How a run serves a model route's entry for one API: the upstream that its requests reach.
pub struct Serving {
    /// The name that the deployment gives the upstream.
    pub name: Name,
    pub api: Api,
    /// The upstream's endpoint for `api`.
    pub url: UpstreamUrl,
    pub key: Key,
    pub read_idle: ReadIdle,
    /// The name that the upstream takes for each model it serves, by the name that a route
    /// allows.
    pub models: BTreeMap<ModelName, ModelName>,
    /// The headers that the entry passes besides its API's own.
    pub headers: Headers,
}

impl fmt::Debug for Serving {
    // The key shows nothing.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            api,
            url,
            key: _,
            read_idle,
            models,
            headers,
        } = self;
        (f.debug_struct("Serving")
            .field("name", name)
            .field("api", api))
        .field("url", url)
        .field("read_idle", read_idle)
        .field("models", models)
        .field("headers", headers)
        .finish_non_exhaustive()
    }
}

impl TryFrom<String> for UpstreamUrl {
    type Error = String;

    // Plain HTTP beyond the host would show the key, and every request, to the network it
    // crosses; on the loopback it never leaves the host. A user in the URL is a credential,
    // which would go wherever the URL is shown, so it is never repeated here either.
    fn try_from(url: String) -> Result<Self, String> {
        let refused = |what: &str| {
            format!(
                "the upstream's URL {what}: name an https URL without a user, or an http URL to \
                 a loopback IP address such as 127.0.0.1"
            )
        };
        let url =
            Uri::try_from(url).map_err(|error| refused(&format!("is not a URL ({error})")))?;
        let (secure, authority) = match (url.scheme_str(), url.authority()) {
            (Some("https"), Some(authority)) => (true, authority),
            (Some("http"), Some(authority)) => (false, authority),
            _ => return Err(refused("is not an http URL")),
        };
        if authority.as_str().contains('@') {
            return Err(refused("names a user"));
        }
        let host = authority.host();
        // The HTTP client would take a port that doesn't parse as none, and reach the scheme's
        // default port instead.
        if authority.as_str() != host && authority.port_u16().is_none() {
            let message = "the upstream's URL names a port that is not a number up to 65535: \
                           name one, or none for the scheme's default";
            return Err(message.to_owned());
        }
        let ip = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        if !secure && !ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
            return Err(refused("is plain http to a host beyond the loopback"));
        }
        Ok(Self(url))
    }
}

impl Key {
    /// Reads the key in the file at `path`: one line of printable ASCII, without spaces. A file
    /// that holds no such line fails, without showing what it holds.
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = fs::read(path).map_err(|error| {
            format!(
                "the key file {} can't be read ({error}): name a file that holds the model \
                 provider's key",
                path.display()
            )
        })?;
        Self::try_from(text.as_slice())
            .map_err(|why| format!("the key file {} {why}", path.display()))
    }
}

impl TryFrom<&[u8]> for Key {
    type Error = String;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let key = std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|key| !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()));
        let Some(mut key) = key.and_then(|key| HeaderValue::try_from(key).ok()) else {
            return Err("holds no API key: write the key alone, on one line".to_owned());
        };
        // The HTTP client's types show a sensitive value as such, never the value.
        key.set_sensitive(true);
        Ok(Self(key))
    }
}

impl Upstream {
    pub fn new(api: Api, url: &UpstreamUrl, key: &Key, read_idle: ReadIdle) -> Self {
        let (UpstreamUrl(url), Key(key)) = (url, key);
        let mut authorization = match api {
            Api::Responses | Api::Chat => {
                let key = key.to_str().unwrap_or_else(|_| {
                    unreachable!("a key read is printable ASCII, which is a header's value")
                });
                let bearer = HeaderValue::try_from(format!("Bearer {key}")).unwrap_or_else(|_| {
                    unreachable!("printable ASCII after `Bearer ` is a header's value")
                });
                (AUTHORIZATION, bearer)
            }
            Api::Messages => (HeaderName::from_static("x-api-key"), key.clone()),
            Api::GenerateContent => (HeaderName::from_static("x-goog-api-key"), key.clone()),
        };
        authorization.1.set_sensitive(true);
        let refuses_key: Option<fn(&[u8]) -> bool> = match api {
            Api::Responses | Api::Chat | Api::Messages => None,
            Api::GenerateContent => Some(generate_content_refuses_key),
        };
        Self {
            url: url.clone(),
            authorization,
            read_idle,
            refuses_key,
        }
    }

    fn refusal(status: u16, key_refused: bool, headers: &HeaderMap) -> Option<fn(&str) -> Refusal> {
        // Passed on, either would be a status that a harness tries again until its deadline. A
        // refusal of the key refuses the deployment's key, which every later request carries; a
        // 403 may turn on what the request asked for, which the agent chose, so it ends no route.
        if status == 401 || key_refused {
            // Its reason may repeat part of the key, which no sandbox may reach.
            Some(|_| Refusal::key_refused())
        } else if status == 403 {
            Some(Refusal::forbidden)
        } else if coded(headers) {
            // The request accepts no coding, and the harness decodes none: a coded body would
            // reach it as bytes it can't read, whether `content-encoding` stayed behind or not.
            Some(|_| {
                let message = "the model provider coded its answer, though the request asked for \
                               it uncoded: try again";
                refusal(Status::BadGateway, message.to_owned())
            })
        } else {
            None
        }
    }

    /// The URL that `closed` goes to: the endpoint's, with the path and the query that `closed`
    /// gives it.
    fn url(&self, closed: &Closed<'_>) -> Result<Uri, Refusal> {
        let (path, query) = (closed.path(), closed.query());
        if path.is_none() && query.is_none() {
            return Ok(self.url.clone());
        }
        let path = path.unwrap_or_default();
        let query = query.map(|query| format!("?{query}")).unwrap_or_default();
        // A `?` or a `#` in the path, which holds the model's name as the upstream takes it,
        // would end the path early.
        let url = (!path.contains(['?', '#']))
            .then(|| format!("{}{path}{query}", self.url))
            .ok_or_else(|| "the model's name holds `?` or `#`".to_owned())
            .and_then(|url| Uri::try_from(url).map_err(|error| error.to_string()));
        url.map_err(|error| {
            let message = format!(
                "the upstream's URL for the request is invalid ({error}): check the configured \
                 upstream URL and the model's name"
            );
            refusal(Status::BadGateway, message)
        })
    }
}

/// Whether the caller still takes a role's model requests through an entry of its route.
#[derive(Clone, Copy, Debug)]
pub enum Admission<'b> {
    Open,
    KeyRefused,
    /// The caller has stopped taking them: the route's end.
    Ended,
    /// The entry's `budget` is spent ([`ModelBudget`]).
    Spent {
        budget: &'b ModelBudget,
    },
}

struct Selected<'a> {
    index: usize,
    upstream: &'a Upstream,
    closed: Closed<'a>,
}

struct Blocked {
    index: Option<usize>,
    api: Api,
    bar: Bar,
    refusal: Refusal,
}

impl Blocked {
    fn rules(api: Api, refusal: Refusal) -> Self {
        Self {
            index: None,
            api,
            bar: Bar::Rules,
            refusal,
        }
    }
}

fn select<'a, 'b>(
    entries: &'a [(Route, Upstream)],
    request: &mut ModelRequest,
    admission: impl FnOnce(usize) -> Admission<'b>,
) -> Result<Selected<'a>, Blocked> {
    let taking = || (entries.iter().enumerate()).filter(|(_, (route, _))| route.takes(request));
    let Some((first, _)) = taking().next() else {
        let routes = || entries.iter().map(|(route, _)| route);
        let refusal = Refusal::unserved(&request.path, routes());
        // In the form of the entries' API, if they are of one, so that a client of that API
        // alone, which may try its other endpoints, reads it.
        let api = match entries.split_first() {
            Some(((first, _), rest))
                if rest.iter().all(|(route, _)| route.api() == first.api()) =>
            {
                first.api()
            }
            Some(_) | None => Api::Responses,
        };
        return Err(Blocked::rules(api, refusal));
    };
    let (index, body) = if taking().nth(1).is_none() {
        (first, None)
    } else {
        let body = parsed(&request.body);
        let named = entries[first].0.named(request, body.as_ref().ok());
        let allows = |route: &Route| named.is_some_and(|named| route.allows(named).is_some());
        let Some((index, _)) = taking().find(|(_, (route, _))| allows(route)) else {
            let allowed = taking().flat_map(|(_, (route, _))| route.models());
            // A target that names no method, or a body that is no JSON object, names no model:
            // say what is wrong with it instead.
            let refusal = match entries[first].0.addressed(&request.path) {
                Err(refusal) => refusal,
                Ok(_) => match body {
                    Err(refusal) => refusal,
                    Ok(_) => Refusal::unallowed(named, allowed),
                },
            };
            let api = entries[first].0.api();
            return Err(Blocked::rules(api, refusal));
        };
        (index, Some(body))
    };
    let (route, upstream) = &entries[index];
    let closed = match admission(index) {
        Admission::Ended => Err((Bar::Ended, Refusal::ended())),
        Admission::KeyRefused => Err((Bar::Ended, Refusal::key_refused())),
        Admission::Spent { budget } => Err((Bar::Budget, Refusal::spent(budget, route))),
        Admission::Open => {
            let body = body.unwrap_or_else(|| parsed(&request.body));
            route.close(request, body).map_err(|why| (Bar::Rules, why))
        }
    }
    .map_err(|(bar, refusal)| Blocked {
        index: Some(index),
        api: route.api(),
        bar,
        refusal,
    })?;
    Ok(Selected {
        index,
        upstream,
        closed,
    })
}

/// `opening`, the opening of an upstream's body, as the text of a reason that a refusal shows.
/// Each run of whitespace becomes one space, with none at either end. Each other control
/// character, and each byte that is no UTF-8, is escaped as Rust escapes it. The text ends with
/// `…` if the body went on (`cut`).
// A provider's JSON error may be spread over lines. A body may hold bytes that are no text, such
// as a terminal's escape sequence. nginx's and HAProxy's logs escape such bytes too. They escape
// all but printable ASCII, though: here a message in another script stays as written.
// https://github.com/nginx/nginx/blob/656597b6e248868d56ed25559846ab5c58f8f3ac/src/http/modules/ngx_http_log_module.c#L991-L1048
// https://github.com/haproxy/haproxy/blob/6cbbecf09734aeb5fa8bb88f36f06a6f6d35e813/src/log.c#L2067-L2081
fn reason(opening: &[u8], cut: bool) -> String {
    let mut text = String::new();
    for chunk in opening.utf8_chunks() {
        for character in chunk.valid().chars() {
            if character.is_control() && !character.is_whitespace() {
                text.extend(character.escape_default());
            } else {
                text.push(character);
            }
        }
        text.extend(chunk.invalid().escape_ascii().map(char::from));
    }
    let mut reason = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cut {
        reason.push('…');
    }
    reason
}

/// Whether `body`, a response's with a 400 from the Gemini API, refuses the key.
// The Gemini API answers a key that it doesn't take with a 400, as
// https://ai.google.dev/gemini-api/docs/troubleshooting has it, rather than with a 401. It names
// why in an `ErrorInfo`, whose reason and domain identify the error: https://google.aip.dev/193
fn generate_content_refuses_key(body: &[u8]) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let details = body.pointer("/error/details").and_then(Value::as_array);
    details.into_iter().flatten().any(|detail| {
        let field = |name: &str| detail.get(name).and_then(Value::as_str);
        field("@type") == Some("type.googleapis.com/google.rpc.ErrorInfo")
            && field("reason") == Some("API_KEY_INVALID")
            && field("domain") == Some("googleapis.com")
    })
}

/// The provider's id for the request that `headers` answer, if it gave one: `x-request-id`, as
/// OpenAI's APIs give it, `request-id`, as the Messages API does, or else `x-oai-request-id`, as
/// Codex keeps them for an error and Inspect for a model call.
fn request_id(headers: &HeaderMap) -> Option<String> {
    ["x-request-id", "request-id", "x-oai-request-id"]
        .into_iter()
        .find_map(|name| headers.get(name)?.to_str().ok())
        .map(str::to_owned)
}

// The client hears that the provider gave no answer, but not why: the reason describes the
// host's network, which is not the agent's to know.
fn unanswered(timed_out: bool) -> Refusal {
    if timed_out {
        let message = "the model provider gave no answer in time: try again";
        refusal(Status::GatewayTimeout, message.to_owned())
    } else {
        let message = "the model provider gave no answer: try again";
        refusal(Status::BadGateway, message.to_owned())
    }
}

/// Whether `headers` name a content coding of the body other than `identity`.
fn coded(headers: &HeaderMap) -> bool {
    headers.get_all(CONTENT_ENCODING).iter().any(|value| {
        value.as_bytes().split(|&byte| byte == b',').any(|coding| {
            let coding = coding.trim_ascii();
            !coding.is_empty() && !coding.eq_ignore_ascii_case(b"identity")
        })
    })
}

/// The response headers that reach the client, those that it reads whose values are text, with
/// the model that answered named as `closed`'s client named it ([`Closed::named`]).
fn returned(headers: &HeaderMap, closed: &Closed<'_>) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| closed.route().returns(name.as_str()))
        .filter_map(|(name, value)| {
            let value = value.to_str().ok()?;
            let value = if name == "openai-model" {
                closed.named(value)
            } else {
                value
            };
            Some((name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}
