use std::fs;
use std::path::Path;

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

impl Collection {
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
                        entries.push(self.entry(dir, topic, &name)?);
                    }
                }
                Self::Examples => {
                    if child.file_type().context(path.display())?.is_dir()
                        && path
                            .join("task.star")
                            .try_exists()
                            .context(path.display())?
                    {
                        entries.push(self.entry(dir, &name, &format!("{name}/task.star"))?);
                    }
                }
            }
        }
        if let Self::Examples = self {
            entries.push(self.entry(dir, "team/codex", "team/codex.star")?);
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn entry(self, dir: &Path, name: &str, file: &str) -> Result<Entry, String> {
        let path = dir.join(file);
        let text = read_entry(dir, &path)?;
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
            file: file.to_owned(),
            description,
        })
    }
}

fn read_entry(dir: &Path, path: &Path) -> Result<String, String> {
    let file = path.canonicalize().context(path.display())?;
    if !file.starts_with(dir) || !file.is_file() {
        return Err(format!(
            "{}: expected a regular file under {}",
            path.display(),
            dir.display()
        ));
    }
    fs::read_to_string(&file).context(file.display())
}
