use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::Read as _;
use std::process::ChildStderr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use stdx::{Context as _, Deadline, unpoisoned};

const KEPT_BYTES: usize = 4096;

/// A sandbox's machine may have written some of it, so nothing may stay that changes a terminal.
pub fn plain(text: &str) -> String {
    let plain = text.chars().filter(|c| !c.is_control() || *c == '\n');
    let plain: String = plain.take(KEPT_BYTES).collect();
    let mut lines: Vec<&str> = plain.trim().lines().collect();
    lines.dedup();
    lines.join("\n")
}

pub fn end(written: &[u8]) -> String {
    let past = written.len().saturating_sub(KEPT_BYTES);
    plain(&String::from_utf8_lossy(&written[past..]))
}

pub fn last_words(said: &str) -> String {
    if said.is_empty() {
        return "and said nothing".to_owned();
    }
    format!("and said last: {said}")
}

const TELLS_EVERY: Duration = Duration::from_secs(30);

pub struct Telling<'a> {
    tell: &'a dyn Fn(&str),
    quiet: Cell<Deadline>,
    told: RefCell<String>,
}

impl<'a> Telling<'a> {
    pub fn to(tell: &'a dyn Fn(&str)) -> Self {
        Self {
            tell,
            quiet: Cell::new(Deadline::after(TELLS_EVERY)),
            told: RefCell::default(),
        }
    }

    pub fn look(&self, said: impl FnOnce() -> String) {
        if self.quiet.get().remaining().is_some() {
            return;
        }
        let said = said();
        let Some(last) = said.lines().last() else {
            return;
        };
        self.quiet.set(Deadline::after(TELLS_EVERY));
        if *self.told.borrow() != last {
            (self.tell)(last);
            self.told.replace(last.to_owned());
        }
    }
}

#[derive(Clone)]
pub struct Said {
    end: Arc<Mutex<VecDeque<u8>>>,
    reader: Arc<thread::JoinHandle<()>>,
}

impl Said {
    pub fn by(mut stderr: ChildStderr) -> Result<Self, String> {
        let end = Arc::new(Mutex::new(VecDeque::new()));
        let kept = Arc::clone(&end);
        let read = move || {
            let mut buffer = [0; KEPT_BYTES];
            while let Ok(read @ 1..) = stderr.read(&mut buffer) {
                let mut kept = unpoisoned(kept.lock());
                kept.extend(&buffer[..read]);
                let past = kept.len().saturating_sub(KEPT_BYTES);
                kept.drain(..past);
            }
        };
        let thread = thread::Builder::new().name("said".to_owned());
        let reader = thread.spawn(read).context("starting a program's reader")?;
        let reader = Arc::new(reader);
        Ok(Self { end, reader })
    }

    pub fn text(&self) -> String {
        end(unpoisoned(self.end.lock()).make_contiguous())
    }

    pub fn ended(&self) -> bool {
        self.reader.is_finished()
    }

    /// A process that the program left behind may hold its standard error open.
    pub fn whole(&self) -> String {
        let by = Deadline::after(Duration::from_secs(1));
        while !self.ended() && by.remaining().is_some() {
            thread::sleep(Duration::from_millis(1));
        }
        self.text()
    }
}
