use std::fs;
use std::path::{Path, PathBuf};

use schema::ir::Sha256Digest;
use serde_json::{Map, Value};
use stdx::Context as _;

use super::{file_name, sha256};

pub(crate) fn rebuilt_request(record: &Path, number: u64) -> Result<Vec<u8>, String> {
    let kept = crate::log::kept_request(record, number)?;
    let body = rebuilt_body(record, number, &kept)?;
    if let Some(sent) = kept.get("body_sha256") {
        let rebuilt = sha256(&body);
        if sent.as_str() != Some(rebuilt.hex()) {
            let sent = sent
                .as_str()
                .map_or_else(|| sent.to_string(), str::to_owned);
            return Err(format!(
                "model request {number}: the record's items don't give back the body it sent: \
                 the rebuilt body's SHA-256 is {}, where the run log names {sent}",
                rebuilt.hex()
            ));
        }
    }
    Ok(body)
}

fn rebuilt_body(record: &Path, number: u64, kept: &Map<String, Value>) -> Result<Vec<u8>, String> {
    let Some(parts) = kept_parts(record, number, kept)? else {
        let path = kept_file(record, number, "request")?;
        return fs::read(&path).context(path.display());
    };
    let resolved = |part: KeptPart| match part {
        KeptPart::Sent(value) => Ok(value),
        KeptPart::Kept(digest) => {
            let text = kept_item(record, &digest)?;
            let path = record.join("model/items").join(digest.hex());
            serde_json::from_slice(&text).map_err(|error| format!("{}: {error}", path.display()))
        }
    };
    let KeptRequest {
        conversation,
        fields,
    } = parts;
    let mut body = Map::new();
    if let Some((field, items)) = conversation {
        let items = items.into_iter().map(resolved).collect::<Result<_, _>>()?;
        body.insert(field, Value::Array(items));
    }
    for (field, part) in fields {
        body.insert(field, resolved(part)?);
    }
    Ok(Value::Object(body).to_string().into_bytes())
}

/// A request body kept with its parts apart, as the record has it.
#[derive(Debug, Clone, PartialEq)]
pub struct KeptRequest {
    /// The field that holds the conversation, and its items in order; `None` if the body was kept
    /// without splitting it.
    pub conversation: Option<(String, Vec<KeptPart>)>,
    /// The other fields, in the order they are kept.
    pub fields: Vec<(String, KeptPart)>,
}

/// A part of a kept request.
#[derive(Debug, Clone, PartialEq)]
pub enum KeptPart {
    /// Held in `model/items` under this digest.
    Kept(Sha256Digest),
    /// Kept in the request file as it was sent.
    Sent(Value),
}

pub(crate) fn kept_file(record: &Path, number: u64, part: &str) -> Result<PathBuf, String> {
    linked(record.join("model").join(file_name(number, part)))
}

fn linked(path: PathBuf) -> Result<PathBuf, String> {
    // A link could lead a reader out of the record.
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "`{}` is a symbolic link: expected a file of the record's own",
            path.display()
        ));
    }
    Ok(path)
}

pub(crate) fn kept_response(record: &Path, number: u64) -> Result<Vec<u8>, String> {
    let path = kept_file(record, number, "response")?;
    fs::read(&path).context(path.display())
}

/// Request `number`'s kept parts, as the log's `kept.request`, `kept`, says them; `None` if it says
/// the body was kept whole.
pub(crate) fn kept_parts(
    record: &Path,
    number: u64,
    kept: &Map<String, Value>,
) -> Result<Option<KeptRequest>, String> {
    // A record names the fields it kept apart, so a field that a client sent as a digest's text
    // stays as it was sent.
    let items = kept.get("items").and_then(|items| items["field"].as_str());
    let whole = kept.get("whole").and_then(Value::as_array);
    let whole: Vec<&str> = (whole.into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    if items.is_none() && whole.is_empty() {
        return Ok(None);
    }
    let path = kept_file(record, number, "request")?;
    let bytes = fs::read(&path).context(path.display())?;
    let unkept = |what: &str| {
        format!(
            "{}: {what}: expected a body kept with its parts apart",
            path.display()
        )
    };
    let Ok(Value::Object(fields)) = serde_json::from_slice(&bytes) else {
        return Err(unkept("not a JSON object"));
    };
    let digest = |value: Value| match value {
        Value::String(digest) => Sha256Digest::try_from(digest).ok(),
        _ => None,
    };
    let mut request = KeptRequest {
        conversation: None,
        fields: Vec::new(),
    };
    for (field, value) in fields {
        if items == Some(field.as_str()) {
            let Value::Array(values) = value else {
                return Err(unkept(&format!("no array `{field}`")));
            };
            let parts = (values.into_iter())
                .map(|value| digest(value).map(KeptPart::Kept))
                .collect::<Option<_>>()
                .ok_or_else(|| unkept("an item that is no digest"))?;
            request.conversation = Some((field, parts));
        } else if whole.contains(&field.as_str()) {
            let part = digest(value).ok_or_else(|| unkept(&format!("`{field}` is no digest")))?;
            request.fields.push((field, KeptPart::Kept(part)));
        } else {
            request.fields.push((field, KeptPart::Sent(value)));
        }
    }
    if let Some(field) = items
        && request.conversation.is_none()
    {
        return Err(unkept(&format!("no array `{field}`")));
    }
    if let Some(field) =
        (whole.iter()).find(|&&field| !request.fields.iter().any(|(name, _)| name == field))
    {
        return Err(unkept(&format!("no field `{field}`")));
    }
    Ok(Some(request))
}

pub(crate) fn kept_item(record: &Path, digest: &Sha256Digest) -> Result<Vec<u8>, String> {
    let path = record.join("model/items").join(digest.hex());
    fs::read(&path).context(path.display())
}
