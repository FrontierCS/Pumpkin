//! How Pumpkin's programs word a size and a count, so that every message says them alike.

use std::fmt;

const UNITS: [(u64, &str); 3] = [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")];

/// `bytes` in the largest binary unit that holds at least one of it, to a tenth, as "16.0 MiB".
/// Below a KiB, it counts the bytes. Every size that Pumpkin says is said so.
pub fn size(bytes: u64) -> String {
    let unit = UNITS.into_iter().find(|&(unit, _)| bytes >= unit);
    unit.map_or_else(|| counted(bytes, "byte"), |unit| in_tenths(bytes, unit))
}

/// Like [`size`], but in a smaller unit when a tenth of the larger one would round `bytes`.
pub fn exact_size(bytes: u64) -> String {
    let exact = |unit| (u128::from(bytes) * 10).is_multiple_of(u128::from(unit));
    let unit = UNITS
        .into_iter()
        .find(|&(unit, _)| bytes >= unit && exact(unit));
    unit.map_or_else(|| counted(bytes, "byte"), |unit| in_tenths(bytes, unit))
}

fn in_tenths(bytes: u64, (unit, name): (u64, &str)) -> String {
    let tenths = tenths(bytes, unit);
    format!("{}.{} {name}", tenths / 10, tenths % 10)
}

/// In `u128`, where ten times any `u64` fits.
fn tenths(bytes: u64, unit: u64) -> u128 {
    u128::from(bytes) * 10 / u128::from(unit)
}

/// `count` and `noun`, plural unless `count` is 1, as "1 problem", "2 problems", "2 entries" or
/// "2 sandboxes". Every count of a thing that Pumpkin says is said so.
pub fn counted<C: Copy + fmt::Display + PartialEq + From<u8>>(count: C, noun: &str) -> String {
    if count == C::from(1) {
        return format!("{count} {noun}");
    }
    let consonant_y = noun
        .strip_suffix('y')
        .filter(|stem| !stem.ends_with(['a', 'e', 'o', 'u']));
    match consonant_y {
        Some(stem) => format!("{count} {stem}ies"),
        None if noun.ends_with(['s', 'x']) || noun.ends_with("sh") || noun.ends_with("ch") => {
            format!("{count} {noun}es")
        }
        None => format!("{count} {noun}s"),
    }
}
