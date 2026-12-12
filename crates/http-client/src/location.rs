use std::io::{self, ErrorKind};

use crate::http::Uri;

/// Resolves a Location reference against an absolute request URI. The caller
/// decides whether the new scheme and host are allowed.
pub fn redirect(base: &Uri, location: &str) -> io::Result<Uri> {
    let scheme = base.scheme_str().ok_or(ErrorKind::InvalidInput)?;
    let host = base.authority().ok_or(ErrorKind::InvalidInput)?;
    let location = location.split_once('#').map_or(location, |(url, _)| url);
    let first = location.split(['/', '?']).next().unwrap_or_default();
    let absolute = if first.contains(':') {
        location.to_owned()
    } else if location.starts_with("//") {
        format!("{scheme}:{location}")
    } else {
        let prefix = if location.is_empty() {
            base.path_and_query().map_or("/", |part| part.as_str())
        } else if location.starts_with('?') {
            base.path()
        } else if location.starts_with('/') {
            ""
        } else {
            let path = base.path();
            path.rfind('/').map_or("/", |at| &path[..=at])
        };
        format!("{scheme}://{host}{prefix}{location}")
    };
    let uri: Uri = absolute.parse().map_err(|_| ErrorKind::InvalidData)?;
    if uri.scheme().is_none()
        || uri
            .authority()
            .is_none_or(|a| a.host().is_empty() || a.as_str().contains('@'))
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let path = uri.path();
    if !path.split('/').any(|part| matches!(part, "." | "..")) {
        return Ok(uri);
    }
    // Only literal path segments can navigate. Leave escaped bytes and the query intact.
    let mut parts = Vec::new();
    for part in path.split('/').skip(1) {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    if path.ends_with("/.") || path.ends_with("/..") {
        parts.push("");
    }
    let mut path = format!("/{}", parts.join("/"));
    if let Some(query) = uri.query() {
        path.push('?');
        path.push_str(query);
    }
    let mut parts = uri.into_parts();
    parts.path_and_query = Some(path.parse().map_err(|_| ErrorKind::InvalidData)?);
    Uri::from_parts(parts).map_err(|_| ErrorKind::InvalidData.into())
}
