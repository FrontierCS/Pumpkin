//! The check that a constructor that can fail is named `try_new`, as Google's Rust guide names it.

use proc_macro2::LineColumn;
use syn::visit::{self, Visit};
use syn::{File, ImplItem, ItemImpl, ReturnType, Signature, Type};

/// Each inherent `fn new` without a receiver in `file` that returns a `Result`, by its name.
pub(super) fn check(file: &File) -> Vec<(LineColumn, String)> {
    let mut constructors = Constructors::default();
    constructors.visit_file(file);
    constructors.problems
}

#[derive(Default)]
struct Constructors {
    problems: Vec<(LineColumn, String)>,
}

impl<'ast> Visit<'ast> for Constructors {
    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        if item.trait_.is_none() {
            for member in &item.items {
                if let ImplItem::Fn(method) = member
                    && fallible_new(&method.sig)
                {
                    self.problems.push((
                        method.sig.ident.span().start(),
                        "`fn new` returns a `Result`: name it `try_new`, which tells a caller \
                         that the constructor can fail"
                            .to_owned(),
                    ));
                }
            }
        }
        visit::visit_item_impl(self, item);
    }
}

/// Whether `signature` is that of a `new` without a receiver whose type is a path to a `Result`,
/// such as `io::Result`, which is how a constructor that can fail is spelled.
fn fallible_new(signature: &Signature) -> bool {
    let ReturnType::Type(_, output) = &signature.output else {
        return false;
    };
    let Type::Path(output) = output.as_ref() else {
        return false;
    };
    let last = output.path.segments.last();
    signature.ident == "new"
        && signature.receiver().is_none()
        && output.qself.is_none()
        && last.is_some_and(|segment| segment.ident == "Result")
}
