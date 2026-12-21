use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use stdx::Context as _;
use workspace::guides::Collection;

pub struct Request {
    collection: Collection,
    name: Option<String>,
    path: bool,
}

impl Request {
    pub fn docs(name: Option<String>, path: bool) -> Self {
        Self {
            collection: Collection::Docs,
            name,
            path,
        }
    }

    pub fn examples(name: Option<String>, path: bool) -> Self {
        Self {
            collection: Collection::Examples,
            name,
            path,
        }
    }

    pub fn render(self) -> Result<String, String> {
        let dir = self.collection.directory()?;
        let command = match self.collection {
            Collection::Docs => "docs",
            Collection::Examples => "examples",
        };
        let Some(name) = self.name else {
            if self.path {
                return shown(&dir);
            }
            let entries = self.collection.entries(&dir)?;
            if entries.is_empty() {
                return Err(format!("{}: no {command} found", dir.display()));
            }
            let width = entries
                .iter()
                .map(|entry| entry.name.len())
                .max()
                .unwrap_or_default();
            let mut list = String::new();
            for entry in entries {
                let _ = writeln!(list, "{:width$}  {}", entry.name, entry.description);
            }
            let _ = writeln!(list, "\nDirectory: {}", dir.display());
            return Ok(list);
        };
        let (key, section) = match self.collection {
            Collection::Docs => name
                .split_once('#')
                .map_or((name.as_str(), None), |(topic, anchor)| {
                    (topic, Some(anchor))
                }),
            Collection::Examples => (name.as_str(), None),
        };
        let path = self
            .collection
            .file(&dir, key)
            .map_err(|error| format!("{error}: run `./pumpkin {command}` to list names"))?;
        if self.path && section.is_none() {
            return shown(&path);
        }
        let text = fs::read_to_string(&path).context(path.display())?;
        let Some(anchor) = section else {
            return Ok(text);
        };
        let part = markdown::section(&text, anchor).ok_or_else(|| {
            format!(
                "{}: no section `#{anchor}`: read `./pumpkin docs {key}` for the headings",
                path.display()
            )
        })?;
        if self.path {
            shown(&path)
        } else {
            Ok(part.to_owned())
        }
    }
}

fn shown(path: &Path) -> Result<String, String> {
    let path = path
        .to_str()
        .filter(|s| !s.contains(['\n', '\r']))
        .ok_or("the path cannot be printed as one UTF-8 line")?;
    Ok(format!("{path}\n"))
}
