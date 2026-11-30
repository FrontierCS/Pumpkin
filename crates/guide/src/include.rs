//! Include blocks, which show an excerpt of a source file.

use std::error::Error;

use crate::markdown::{self, Kind};

/// `text`, a guide, with the body of each include block replaced by what `source` gives for the
/// block's target, ending in one newline. The result equals `text` when every block is current.
pub fn refresh_includes(
    text: &str,
    mut source: impl FnMut(&str) -> Result<String, Box<dyn Error>>,
) -> Result<String, Box<dyn Error>> {
    let mut output = text.to_owned();
    for block in markdown::blocks(text)?.into_iter().rev() {
        if block.kind == Kind::Include {
            let excerpt = source(block.name)?;
            let body = format!("{}\n", excerpt.trim_end_matches('\n'));
            if body.trim().is_empty() {
                return Err(format!("{}: empty source excerpt", block.name).into());
            }
            block.region.replace(&mut output, &body);
        }
    }
    // The included source must still fit inside the guide's fence or table.
    if output != text {
        markdown::blocks(&output)?;
    }
    Ok(output)
}
