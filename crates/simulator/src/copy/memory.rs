use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use controller_link::record::{Destination, Stamp};
use schema::ir::Mode;

#[derive(Default)]
pub(super) struct Memory {
    pub(super) files: BTreeMap<PathBuf, Vec<u8>>,
    pub(super) fail_before: Option<&'static str>,
}

impl Destination for Memory {
    type File = Vec<u8>;

    fn held(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (path, data) in &self.files {
            serde_json::to_writer(&mut body, &(path.as_os_str(), stamp(data))).unwrap();
        }
        body
    }

    fn directory(&mut self, _: &Path) -> Result<(), String> {
        Ok(())
    }

    fn create(&mut self) -> Result<Self::File, String> {
        Ok(Vec::new())
    }

    fn place(
        &mut self,
        path: &Path,
        file: Self::File,
        declared: Stamp,
        mode: Mode,
    ) -> Result<Option<Stamp>, String> {
        assert_eq!(mode.bits(), 0o644);
        assert_eq!(declared, stamp(&file));
        if self.fail_before.is_some_and(|name| path == Path::new(name)) {
            return Err(format!("interrupted before replacing {}", path.display()));
        }
        Ok(self
            .files
            .insert(path.to_owned(), file)
            .map(|old| stamp(&old)))
    }

    fn has_record(&self) -> bool {
        self.files.contains_key(Path::new("record.json"))
    }
}

pub(super) fn stamp(bytes: &[u8]) -> Stamp {
    Stamp {
        size_bytes: bytes.len() as u64,
        modified_seconds: 1,
    }
}
