//! What a run's driver used, as its `outcome.json` keeps it, in the words that `wait`'s summary and
//! the page share.

use runtime::{DriverUse, JobUse};
use schema::words::size;

use super::model::seconds;

/// A figure of what a run's driver used: its name, and its value or [`UNREAD`].
type Figure = (String, String);

/// The value of a figure that the driver couldn't read.
const UNREAD: &str = "unread";

/// The driver's CPU time, as its figure says it.
pub fn cpu(used: &DriverUse) -> String {
    value(used.cpu, seconds)
}

/// The figures of `used`: the driver's, then its job's, if it ran as a controller's job.
pub fn figures(used: &DriverUse) -> (Vec<Figure>, Option<Vec<Figure>>) {
    let DriverUse {
        cpu: _,
        children_cpu,
        peak_memory_bytes,
        job,
    } = used;
    let driver = vec![
        ("CPU".to_owned(), cpu(used)),
        ("children's CPU".to_owned(), value(*children_cpu, seconds)),
        ("peak memory".to_owned(), value(*peak_memory_bytes, size)),
    ];
    let job = job.as_ref().map(|job| {
        let JobUse {
            unit: _,
            cpu,
            peak_memory_bytes,
            peak_tasks_count,
        } = job;
        vec![
            ("CPU".to_owned(), value(*cpu, seconds)),
            ("peak memory".to_owned(), value(*peak_memory_bytes, size)),
            (
                "peak tasks".to_owned(),
                value(*peak_tasks_count, |count| count.to_string()),
            ),
        ]
    });
    (driver, job)
}

fn value<T>(figure: Option<T>, shown: impl FnOnce(T) -> String) -> String {
    figure.map_or_else(|| UNREAD.to_owned(), shown)
}
