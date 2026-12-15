use std::path::Path;

pub(crate) const OUTCOME: &str = "outcome.json";

pub(crate) enum Step<'a> {
    Write(&'a Path, &'a [u8]),
    CreateNew(&'a Path, &'a [u8]),
    Link(&'a Path, &'a Path),
    Remove(&'a Path),
    SyncFile(&'a Path),
    Rename(&'a Path, &'a Path),
    SyncDir(&'a Path),
}

pub(crate) fn replace(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    mut apply: impl FnMut(Step<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let temporary = dir.join(format!(".{name}.partial"));
    apply(Step::Write(&temporary, bytes))?;
    apply(Step::SyncFile(&temporary))?;
    apply(Step::Rename(&temporary, &dir.join(name)))?;
    apply(Step::SyncDir(dir))
}

// A crash can leave both names pointing at the same inode. Never truncate
// the temporary file, or reuse it to replace the final cleanup report.
pub(crate) enum Publication {
    File(Vec<u8>),
    Directory(Result<(), String>),
}

impl Publication {
    pub(crate) fn advance(
        self,
        dir: &Path,
        mut apply: impl FnMut(Step<'_>) -> Result<(), String>,
    ) -> Result<Option<Self>, String> {
        match self {
            Self::File(bytes) => {
                let temporary = dir.join(".verdict.partial");
                apply(Step::CreateNew(&temporary, &bytes))?;
                apply(Step::SyncFile(&temporary))?;
                apply(Step::Link(&temporary, &dir.join(OUTCOME)))?;
                Ok(Some(Self::Directory(apply(Step::Remove(&temporary)))))
            }
            Self::Directory(removed) => {
                crate::failed_also(apply(Step::SyncDir(dir)), removed)?;
                Ok(None)
            }
        }
    }
}
