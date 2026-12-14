use std::fs;
use std::path::Path;

mod cloud;
mod price;
mod reap;
mod shared_inventory;

fn begin_record(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    ownership::initialize(fs::File::create_new(dir.join(ownership::FILE))?)?;
    fs::File::create_new(dir.join(ownership::REDO))?;
    fs::write(
        dir.join("record.json"),
        r#"{"record_version":"pumpkin.record/v2","pumpkin":{"version":"test"},"args":[]}"#,
    )
}
