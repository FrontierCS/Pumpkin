use std::fs;
use std::path::{Path, PathBuf};

use stdx::Context as _;

#[derive(Clone, Copy)]
pub enum Collection {
    Docs,
    Examples,
}

pub struct Entry {
    pub name: String,
    pub file: String,
    pub description: String,
}

// Additional entry points that share a directory with a task.star.
const VARIANTS: &[(&str, &str)] = &[("team/codex", "team/codex.star")];

impl Collection {
    pub fn directory(self) -> Result<PathBuf, String> {
        let docs = super::docs_dir()?
            .ok_or("no guides beside this executable: run the repository's `./pumpkin` launcher")?;
        match self {
            Self::Docs => Ok(docs),
            Self::Examples => super::directory(&docs.join("examples")),
        }
    }

    pub fn file(self, dir: &Path, name: &str) -> Result<PathBuf, String> {
        let file = self.filename(name)?;
        super::regular(dir, &dir.join(file))
    }

    fn filename(self, name: &str) -> Result<String, String> {
        let word = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        };
        match self {
            Self::Docs => {
                let stem = name.strip_suffix(".md").unwrap_or(name);
                if word(stem) {
                    return Ok(format!("{stem}.md"));
                }
            }
            Self::Examples => {
                if word(name) {
                    return Ok(format!("{name}/task.star"));
                }
                if name == "containerd.toml" {
                    return Ok(name.to_owned());
                }
                if let Some((_, file)) = VARIANTS.iter().find(|(key, _)| *key == name) {
                    return Ok((*file).to_owned());
                }
            }
        }
        Err(format!("invalid name `{name}`"))
    }

    pub fn entries(self, dir: &Path) -> Result<Vec<Entry>, String> {
        let root = dir.canonicalize().context(dir.display())?;
        let dir = root.as_path();
        let mut entries = Vec::new();
        for child in fs::read_dir(dir).context(dir.display())? {
            let child = child.context(dir.display())?;
            let path = child.path();
            let Some(name) = child.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            match self {
                Self::Docs => {
                    if let Some(topic) = name.strip_suffix(".md") {
                        entries.push(self.entry(dir, topic)?);
                    }
                }
                Self::Examples => {
                    if child.file_type().context(path.display())?.is_dir()
                        && path
                            .join("task.star")
                            .try_exists()
                            .context(path.display())?
                    {
                        entries.push(self.entry(dir, &name)?);
                    }
                }
            }
        }
        if let Self::Examples = self {
            for &(name, _) in VARIANTS {
                entries.push(self.entry(dir, name)?);
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn entry(self, dir: &Path, name: &str) -> Result<Entry, String> {
        let file = self.filename(name)?;
        let path = dir.join(&file);
        let file_path = super::regular(dir, &path)?;
        let text = fs::read_to_string(&file_path).context(file_path.display())?;
        let body = match self {
            Self::Docs => text
                .strip_prefix("# ")
                .and_then(|s| s.split_once("\n\n"))
                .map(|(_, body)| body),
            Self::Examples => text
                .strip_prefix("\"\"\"")
                .and_then(|s| s.split_once("\"\"\""))
                .map(|(body, _)| body),
        };
        let description = body
            .and_then(|s| s.split("\n\n").next())
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if description.is_empty() {
            return Err(format!(
                "{}: missing introductory paragraph",
                path.display()
            ));
        }
        Ok(Entry {
            name: name.to_owned(),
            file,
            description,
        })
    }
}
