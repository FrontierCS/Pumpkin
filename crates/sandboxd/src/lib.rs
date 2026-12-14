//! Session state shared by the supervisor and the simulated sandbox.

use std::collections::{BTreeMap, btree_map};
use std::io;
use std::path::Path;

use schema::ir::AbsolutePath;
use schema::sandbox::tree::{Destination, Limits, Modes, Receiver};
use schema::sandbox::{Entry, FromSandbox, Root};

/// A failed transfer has already received its reply. Keep its stream
/// occupied until End so remaining frames cannot start a new transfer.
struct Puts<D: Destination>(BTreeMap<u32, Option<Receiver<D>>>);

impl<D: Destination> Default for Puts<D> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<D: Destination> Puts<D> {
    fn begin(
        &mut self,
        stream: u32,
        dir: &AbsolutePath,
        root: Root,
        open: impl FnOnce(&Path, Root) -> io::Result<D>,
    ) -> io::Result<Option<FromSandbox>> {
        let btree_map::Entry::Vacant(slot) = self.0.entry(stream) else {
            return Err(protocol_error(stream, "is already putting a tree"));
        };
        match open(Path::new(dir.as_str()), root) {
            Ok(destination) => {
                slot.insert(Some(Receiver::new(destination, Limits::NONE, Modes::Exact)));
                Ok(None)
            }
            Err(error) => {
                slot.insert(None);
                Ok(Some(FromSandbox::Failed {
                    stream,
                    message: format!("{dir}: {error}"),
                }))
            }
        }
    }

    fn entry(&mut self, stream: u32, entry: &Entry) -> io::Result<Option<FromSandbox>> {
        self.write(stream, |tree| tree.entry(entry))
    }

    fn data(&mut self, stream: u32, bytes: &[u8]) -> io::Result<Option<FromSandbox>> {
        self.write(stream, |tree| tree.data(bytes))
    }

    fn write(
        &mut self,
        stream: u32,
        part: impl FnOnce(&mut Receiver<D>) -> io::Result<()>,
    ) -> io::Result<Option<FromSandbox>> {
        let Some(slot) = self.0.get_mut(&stream) else {
            return Err(protocol_error(stream, "is putting no tree"));
        };
        if let Some(tree) = slot
            && let Err(error) = part(tree)
        {
            *slot = None;
            return Ok(Some(FromSandbox::Failed {
                stream,
                message: error.to_string(),
            }));
        }
        Ok(None)
    }

    fn end(&mut self, stream: u32) -> io::Result<Option<FromSandbox>> {
        let Some(tree) = self.0.remove(&stream) else {
            return Err(protocol_error(stream, "is putting no tree"));
        };
        Ok(tree.map(|tree| match tree.finish() {
            Ok(()) => FromSandbox::Done { stream },
            Err(error) => FromSandbox::Failed {
                stream,
                message: error.to_string(),
            },
        }))
    }
}

fn protocol_error(stream: u32, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the gateway broke the protocol: stream {stream} {what}"),
    )
}

pub mod control;
pub mod driver;
mod http;
mod process;

#[test]
fn failed_put_drains_its_stream_before_reuse() -> io::Result<()> {
    let mut puts = Puts::default();
    let dir = AbsolutePath::root();
    let open = |path: &Path, _| Ok(path.to_path_buf());
    assert_eq!(puts.begin(3, &dir, Root::Kept, open)?, None);
    assert!(matches!(
        puts.data(3, b"no entry")?,
        Some(FromSandbox::Failed { stream: 3, .. })
    ));
    assert!(
        puts.begin(3, &dir, Root::New, |_, _| unreachable!(
            "a duplicate stream cannot reopen its destination"
        ))
        .is_err()
    );
    assert_eq!(puts.data(3, b"discard")?, None);
    assert_eq!(puts.end(3)?, None);
    assert_eq!(puts.begin(3, &dir, Root::Kept, open)?, None);
    assert_eq!(puts.end(3)?, Some(FromSandbox::Done { stream: 3 }));
    Ok(())
}
