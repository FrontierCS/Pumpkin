//! The syntax tree of a Rust file, which the syntax-level checks share, so that each file is
//! parsed once.

use proc_macro2::{LineColumn, TokenStream};
use syn::File;

/// `tokens`, a Rust file's, as a syntax tree, or where they stop forming one. `syn` can lag
/// behind `rustc`, so a file that a crate compiles may fail here too.
pub(super) fn parse(tokens: TokenStream) -> Result<File, LineColumn> {
    syn::parse2(tokens).map_err(|error| error.span().start())
}
