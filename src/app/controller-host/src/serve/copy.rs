//! An ended record can be copied even when this build cannot read it. Its driver's lock is what
//! says that it ended. The copy's last file is the one by which a reader recognizes a record.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use controller_link::record::{self, Entries, Source, Stamp};
use controller_link::stream::refuse;
use controller_protocol::link::copy::{CopyRequest, RECORD_ENTRIES, stamp_of, walk};
use provider::RunTag;
use runtime::Record;
use schema::ir::Mode;
use stdx::Context as _;

pub(super) fn answer(
    output: &mut impl Write,
    home: &Path,
    request: CopyRequest,
    body: &[u8],
) -> io::Result<()> {
    match send(output, home, request, body) {
        Ok(()) => Ok(()),
        Err(message) => refuse(output, message),
    }
}

fn send(
    output: &mut impl Write,
    home: &Path,
    request: CopyRequest,
    body: &[u8],
) -> Result<(), String> {
    let id = RunTag::try_from(request.id)?;
    let root = workspace::runs_below(home).join(id.as_str());
    let Some(sent) = Record::released(&root, || record::send(output, &Disk(&root), body))? else {
        return Err(format!(
            "run {} is still writing its record: wait until it ends and copy it again",
            id.as_str()
        ));
    };
    sent
}

struct Disk<'a>(&'a Path);

impl Source for Disk<'_> {
    type File = File;

    fn root(&self) -> &Path {
        self.0
    }

    fn entries(&self) -> Result<Entries, String> {
        entries(self.0)
    }

    fn readable(&self) -> bool {
        Record::open(self.0).is_ok()
    }

    fn open(&self, name: &Path, stamp: Stamp) -> Result<(File, Mode), String> {
        let path = self.0.join(name);
        let file = open_file(&path).context(path.display())?;
        let meta = file.metadata().context(path.display())?;
        if !meta.is_file() || stamp_of(&meta) != stamp {
            return Err(format!("{} changed while it was copied", path.display()));
        }
        Ok((file, schema::sandbox::tree_mode(meta.mode())))
    }

    fn verify(&self, name: &Path, file: &File, stamp: Stamp) -> Result<(), String> {
        let path = self.0.join(name);
        if stamp_of(&file.metadata().context(path.display())?) != stamp {
            return Err(format!(
                "{} changed while it was copied: copy the record again",
                path.display()
            ));
        }
        Ok(())
    }

    fn writer(&self) -> Option<String> {
        match runtime::writer(self.0) {
            Ok(runtime::Writer::Other(build)) => Some(build),
            Ok(runtime::Writer::This | runtime::Writer::Older) | Err(_) => None,
        }
    }
}

pub(crate) fn open_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn entries(root: &Path) -> Result<Entries, String> {
    let mut found = Entries::default();
    walk(root, |entry| {
        match entry {
            Ok((path, meta)) if meta.is_dir() => found.dirs.push(path),
            Ok((path, meta)) if meta.is_file() => {
                found.files.insert(path, stamp_of(&meta));
            }
            Ok(_) => {}
            Err(error) => {
                found.unread.get_or_insert(error);
            }
        }
        if found.dirs.len() + found.files.len() > RECORD_ENTRIES {
            return Err(format!(
                "{} holds over {RECORD_ENTRIES} files and directories: pack the largest \
                 directories into archives and copy the record again",
                root.display()
            ));
        }
        Ok(())
    })?;
    Ok(found)
}
