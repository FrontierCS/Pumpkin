//! The values an evaluation makes, each with the span of the code that made it, and the budget
//! that bounds their bytes.
//!
//! Every [`Value`] holds the [`Span`] that made it, and keeps it wherever the value goes, so that
//! a problem with a value is reported where the value was written. Values never change once made,
//! so they are shared, not copied, and the specification's freezing (spec.md, "Freezing a value")
//! can't be observed.
//!
//! A list, tuple, dict or function is made only through a constructor that charges the `Budget`
//! and checks its nesting against `MAX_NESTING`, and a string only through one that charges the
//! `Budget`, but for a literal, whose text the file's size bounds. So no value outgrows the
//! budget, and no walk over a value, its drop included, can overflow the stack.

use alloc::borrow::Cow;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt::Write;
use core::ops::Deref;

use crate::builtins::Universal;
use crate::problem::{Fault, refusal};
use crate::pumpkin::Pumpkin;
use crate::syntax::Def;
use crate::{Bounds, MAX_NESTING};

mod number;

pub use number::{Number, float_of, float_text, floor, modulo, truncated};

/// A file an evaluation reads, by the order in which it read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(pub usize);

impl FileId {
    /// The file that an evaluation reads first: a workflow's entry, or a body's file.
    pub const FIRST: Self = Self(0);
}

/// A range of one file's text, in bytes, each end on a character's boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub file: FileId,
    pub start: usize,
    pub end: usize,
}

impl Span {
    /// The span from the start of `self` to the end of `last`, which is in the same file.
    pub fn to(self, last: Self) -> Self {
        Self {
            end: last.end,
            ..self
        }
    }
}

#[derive(Clone)]
pub struct Value {
    pub kind: Kind,
    pub span: Span,
}

#[derive(Clone)]
pub enum Kind {
    None,
    Bool(bool),
    /// 64 bits, where the specification's ints are unbounded.
    Int(i64),
    Float(f64),
    Str(Text),
    List(Nested<Value>),
    Tuple(Nested<Value>),
    Dict(Dict),
    Function(Rc<Function>),
    Builtin(Builtin),
    Image(ImageId),
    Module(Module),
    Hosted(Hosted<usize, u64>),
}

/// An image that `image()` declares, by its place among its evaluation's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageId(pub usize);

/// The bytes that an evaluation's values may take in all, and its steps. Each value is charged
/// once, when it is made, and nothing is refunded when it is dropped.
pub struct Budget {
    used: Cell<usize>,
    max: usize,
    pub steps: Steps,
}

#[derive(Clone)]
pub struct Steps {
    taken: Cell<u64>,
    max: u64,
}

impl Steps {
    pub fn take(&self) -> Result<(), String> {
        let taken = self.taken.get();
        if taken >= self.max {
            return Err(format!(
                "this evaluation runs past {} steps: compute less, as with fewer `for` clauses \
                 or smaller lists",
                self.max
            ));
        }
        self.taken.set(taken + 1);
        Ok(())
    }

    pub fn start_over(&self) {
        self.taken.set(0);
    }
}

impl Budget {
    pub fn new(bounds: Bounds) -> Self {
        Self {
            used: Cell::new(0),
            max: bounds.bytes,
            steps: Steps {
                taken: Cell::new(0),
                max: bounds.steps,
            },
        }
    }

    pub fn charge(&self, size: Option<usize>, at: Span) -> Result<(), Fault> {
        let bytes = self.fits(size, at)?;
        self.used.set(self.used.get() + bytes);
        Ok(())
    }

    /// Checks the size before allocating, without charging it. Overflow in the size
    /// calculation (`None`) exceeds any budget, including on a 32-bit worker.
    pub fn fits(&self, size: Option<usize>, at: Span) -> Result<usize, Fault> {
        if let Some(bytes) = size
            && bytes <= self.max - self.used.get()
        {
            return Ok(bytes);
        }
        let message = format!(
            "this evaluation's strings, lists, tuples and dicts take more than {} bytes: make \
             smaller values, as with fewer `+` of long ones",
            self.max
        );
        Err(Fault::new(at, message))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Text(Rc<str>);

impl Text {
    pub fn new(text: &str, at: Span, budget: &Budget) -> Result<Self, Fault> {
        budget.charge(Some(text.len()), at)?;
        Ok(Self(text.into()))
    }

    pub fn concat(&self, other: &Self, at: Span, budget: &Budget) -> Result<Self, Fault> {
        budget.charge(self.len().checked_add(other.len()), at)?;
        Ok(Self([&**self, &**other].concat().into()))
    }

    /// Shares the text of a literal in the syntax tree, which the file's size already bounds, so
    /// it charges nothing.
    pub fn literal(text: &Rc<str>) -> Self {
        Self(Rc::clone(text))
    }
}

// Repeated fields and shared values can expand to much more text than they occupy.
// Only the finished string is charged, so check each piece before writing it.
pub fn push_text(text: &mut String, piece: &str, at: Span, budget: &Budget) -> Result<(), Fault> {
    budget.fits(text.len().checked_add(piece.len()), at)?;
    text.push_str(piece);
    Ok(())
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// The elements of a list, tuple or dict, shared between clones, which charge nothing. `depth`
/// is one more than the deepest element's.
#[derive(Clone)]
pub struct Nested<T> {
    elements: Rc<[T]>,
    depth: usize,
}

pub trait Element {
    /// What one element costs the budget: an estimate of its bytes on the heap, at least what
    /// the assertions below count.
    const BYTES: usize;

    fn depth(&self) -> usize;
}

impl<T: Element> Nested<T> {
    pub fn new(elements: Vec<T>, at: Span, budget: &Budget) -> Result<Self, Fault> {
        budget.charge(elements.len().checked_mul(T::BYTES), at)?;
        let depth = deeper(elements.iter().map(Element::depth), at)?;
        let elements = elements.into();
        Ok(Self { elements, depth })
    }
}

fn deeper(depths: impl Iterator<Item = usize>, at: Span) -> Result<usize, Fault> {
    let depth = 1 + depths.max().unwrap_or(0);
    if depth <= MAX_NESTING {
        return Ok(depth);
    }
    let message = format!(
        "this makes a value nested {depth} deep: nest lists, tuples, dicts and functions' \
         defaults at most {MAX_NESTING} deep"
    );
    Err(Fault::new(at, message))
}

impl<T: Clone + Element> Nested<T> {
    pub fn concat(&self, other: &Self, at: Span, budget: &Budget) -> Result<Self, Fault> {
        let count = self.len().checked_add(other.len());
        budget.charge(count.and_then(|n| n.checked_mul(T::BYTES)), at)?;
        let elements = self.iter().chain(other.iter()).cloned().collect();
        let depth = self.depth.max(other.depth);
        Ok(Self { elements, depth })
    }
}

impl<T> Deref for Nested<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.elements
    }
}

impl Element for Value {
    const BYTES: usize = 80;

    fn depth(&self) -> usize {
        match &self.kind {
            Kind::None
            | Kind::Bool(_)
            | Kind::Int(_)
            | Kind::Float(_)
            | Kind::Str(_)
            | Kind::Builtin(_)
            | Kind::Image(_)
            | Kind::Module(_)
            | Kind::Hosted(_) => 0,
            Kind::List(elements) | Kind::Tuple(elements) => elements.depth,
            Kind::Dict(dict) => dict.entries.depth,
            Kind::Function(function) => function.depth,
        }
    }
}

impl Element for Entry {
    const BYTES: usize = 160;

    fn depth(&self) -> usize {
        self.value.depth()
    }
}

// What the assertions count of an element: its own bytes, its `Rc`'s strong and weak counts and,
// for a dict entry, its key and place in the index. An entry's `BYTES` also covers its share of
// the index tree's nodes, which no assertion can count.
const RC_COUNTS_BYTES: usize = 2 * size_of::<usize>();

const _: () = assert!(size_of::<Value>() + RC_COUNTS_BYTES <= <Value as Element>::BYTES);
const _: () = assert!(
    size_of::<Entry>() + RC_COUNTS_BYTES + size_of::<(Key, usize)>() <= <Entry as Element>::BYTES
);

/// A dict in insertion order. `index` gives each key's place in `entries`.
#[derive(Clone)]
pub struct Dict {
    entries: Nested<Entry>,
    index: Rc<BTreeMap<Key, usize>>,
}

impl Dict {
    /// A key that repeats keeps its first form and place, and its last value.
    pub fn new(entries: Vec<Entry>, at: Span, budget: &Budget) -> Result<Self, Fault> {
        Self::merged(entries.len(), entries, at, budget)
    }

    fn merged(
        capacity: usize,
        entries: impl IntoIterator<Item = Entry>,
        at: Span,
        budget: &Budget,
    ) -> Result<Self, Fault> {
        let mut index: BTreeMap<Key, usize> = BTreeMap::new();
        let mut merged: Vec<Entry> = Vec::with_capacity(capacity);
        for entry in entries {
            if let Some(&place) = index.get(&entry.key) {
                merged[place].value = entry.value;
            } else {
                index.insert(entry.key.clone(), merged.len());
                merged.push(entry);
            }
        }
        let entries = Nested::new(merged, at, budget)?;
        let index = Rc::new(index);
        Ok(Self { entries, index })
    }

    pub fn get(&self, key: &Key) -> Option<&Entry> {
        self.index.get(key).map(|&place| &self.entries[place])
    }

    /// The entries of `self`, then those of `other`, where a key in both keeps its place in
    /// `self` and its value in `other`.
    pub fn union(&self, other: &Self, at: Span, budget: &Budget) -> Result<Self, Fault> {
        let added = other
            .index
            .keys()
            .filter(|key| !self.index.contains_key(*key))
            .count();
        let count = self.len() + added;
        budget.fits(count.checked_mul(Entry::BYTES), at)?;
        let entries = self.iter().chain(other.iter()).cloned();
        Self::merged(count, entries, at, budget)
    }
}

impl Deref for Dict {
    type Target = [Entry];

    fn deref(&self) -> &[Entry] {
        &self.entries
    }
}

#[derive(Clone)]
pub struct Entry {
    pub key: Key,
    pub key_span: Span,
    pub value: Value,
}

impl Entry {
    pub fn key_value(&self) -> Value {
        let kind = match &self.key {
            Key::Number(number) => number.kind(),
            Key::Str(text) => Kind::Str(text.clone()),
        };
        Value {
            kind,
            span: self.key_span,
        }
    }
}

/// A dict's key, which the subset holds to a string or a number, where the specification takes
/// any hashable value (spec.md, "Dictionaries"). Equal numbers are one key, so `1` finds `1.0`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Number(Number),
    Str(Text),
}

fn hashable(value: &Value, steps: &Steps) -> Result<bool, String> {
    steps.take()?;
    match &value.kind {
        Kind::Tuple(items) => {
            for item in items.iter() {
                if !hashable(item, steps)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Kind::List(_) | Kind::Dict(_) | Kind::Image(_) | Kind::Module(_) | Kind::Hosted(_) => {
            Ok(false)
        }
        Kind::None
        | Kind::Bool(_)
        | Kind::Int(_)
        | Kind::Float(_)
        | Kind::Str(_)
        | Kind::Function(_)
        | Kind::Builtin(_) => Ok(true),
    }
}

impl Key {
    pub fn of(value: &Value, steps: &Steps) -> Result<Self, String> {
        let what = value.kind.describe();
        let instead = "key a dict with strings or numbers";
        match &value.kind {
            Kind::Int(int) => Ok(Self::Number(Number::Int(*int))),
            Kind::Float(float) => Ok(Self::Number(Number::Float(*float))),
            Kind::Str(text) => Ok(Self::Str(text.clone())),
            Kind::Tuple(_) if !hashable(value, steps)? => Err(format!(
                "a tuple that holds an unhashable value can't be a dict's key: {instead}"
            )),
            Kind::None | Kind::Bool(_) | Kind::Tuple(_) | Kind::Function(_) | Kind::Builtin(_) => {
                Err(refusal(format_args!("{what} as a dict's key"), instead))
            }
            Kind::List(_) | Kind::Dict(_) | Kind::Image(_) | Kind::Module(_) | Kind::Hosted(_) => {
                Err(format!("{what} can't be a dict's key: {instead}"))
            }
        }
    }

    pub fn literal(&self) -> String {
        match self {
            Self::Number(number) => number.literal(),
            Self::Str(text) => quote(text),
        }
    }
}

/// A function made by a `def`, with the module whose globals it reads and the values of its
/// parameters' defaults, `None` for a parameter without one.
pub struct Function {
    pub def: Rc<Def>,
    pub module: FileId,
    pub defaults: Vec<Option<Value>>,
    depth: usize,
}

impl Function {
    pub fn new(
        def: Rc<Def>,
        module: FileId,
        defaults: Vec<Option<Value>>,
        budget: &Budget,
    ) -> Result<Self, Fault> {
        budget.charge(defaults.len().checked_mul(Value::BYTES), def.name.span)?;
        let depths = defaults.iter().flatten().map(Element::depth);
        let depth = deeper(depths, def.name.span)?;
        Ok(Self {
            def,
            module,
            defaults,
            depth,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    Universal(Universal),
    Pumpkin(Pumpkin),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Module {
    Json,
}

/// A value that a call of a body makes for its host, and no name gives: the body's handle, or
/// a payload. Each payload carries its slot in the call's inputs.
#[derive(Clone, Copy, PartialEq)]
pub enum Hosted<P = (), R = ()> {
    Target,
    /// A callback's handle on one lease.
    Runner(R),
    /// The call's payload, which only the host holds, so that a body passes it on but can't read
    /// it.
    Payload(P),
}

impl Hosted {
    // Each type a body writes for a value the host makes, named as Buck2 names its context's type,
    // `ctx: AnalysisContext`:
    // https://github.com/facebook/buck2/blob/e3dc98f84acf5f70c40b857819556baa7ec9c929/app/buck2_build_api/src/interpreter/rule_defs/context.rs#L396-L398
    pub const TYPES: [(&'static str, Self); 3] = [
        ("Target", Self::Target),
        ("Runner", Self::Runner(())),
        ("Payload", Self::Payload(())),
    ];
}

impl<P, R> Hosted<P, R> {
    pub fn ty(&self) -> Hosted {
        match self {
            Self::Target => Hosted::Target,
            Self::Runner(_) => Hosted::Runner(()),
            Self::Payload(_) => Hosted::Payload(()),
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Target => "a `Target`",
            Self::Runner(_) => "a `Runner`",
            Self::Payload(_) => "the payload",
        }
    }
}

impl Value {
    pub fn truth(&self) -> bool {
        match &self.kind {
            Kind::None => false,
            Kind::Bool(bool) => *bool,
            Kind::Int(int) => *int != 0,
            Kind::Float(float) => *float != 0.0,
            Kind::Str(text) => !text.is_empty(),
            Kind::List(items) | Kind::Tuple(items) => !items.is_empty(),
            Kind::Dict(dict) => !dict.is_empty(),
            Kind::Function(_)
            | Kind::Builtin(_)
            | Kind::Image(_)
            | Kind::Module(_)
            | Kind::Hosted(_) => true,
        }
    }

    pub fn equals(&self, other: &Self, steps: &Steps) -> Result<bool, String> {
        steps.take()?;
        if let (Some(left), Some(right)) = (Number::of(&self.kind), Number::of(&other.kind)) {
            return Ok(left == right);
        }
        Ok(match (&self.kind, &other.kind) {
            (Kind::None, Kind::None) => true,
            (Kind::Bool(left), Kind::Bool(right)) => left == right,
            (Kind::Str(left), Kind::Str(right)) => left == right,
            (Kind::List(left), Kind::List(right)) | (Kind::Tuple(left), Kind::Tuple(right)) => {
                if left.len() != right.len() {
                    return Ok(false);
                }
                for (left, right) in left.iter().zip(right.iter()) {
                    if !left.equals(right, steps)? {
                        return Ok(false);
                    }
                }
                true
            }
            (Kind::Dict(left), Kind::Dict(right)) => {
                if left.len() != right.len() {
                    return Ok(false);
                }
                for entry in left.iter() {
                    let Some(other) = right.get(&entry.key) else {
                        return Ok(false);
                    };
                    if !other.value.equals(&entry.value, steps)? {
                        return Ok(false);
                    }
                }
                true
            }
            // A `def` runs once, and so makes one function, which equals only itself.
            (Kind::Function(left), Kind::Function(right)) => Rc::ptr_eq(&left.def, &right.def),
            (Kind::Builtin(left), Kind::Builtin(right)) => left == right,
            (Kind::Image(left), Kind::Image(right)) => left == right,
            (Kind::Module(left), Kind::Module(right)) => left == right,
            (Kind::Hosted(left), Kind::Hosted(right)) => left == right,
            (
                Kind::None
                | Kind::Bool(_)
                | Kind::Int(_)
                | Kind::Float(_)
                | Kind::Str(_)
                | Kind::List(_)
                | Kind::Tuple(_)
                | Kind::Dict(_)
                | Kind::Function(_)
                | Kind::Builtin(_)
                | Kind::Image(_)
                | Kind::Module(_)
                | Kind::Hosted(_),
                _,
            ) => false,
        })
    }

    pub fn shown(&self) -> String {
        self.kind.shown()
    }
}

impl Kind {
    /// How a message names this value: `None`, a bool, a number or a string by its literal, any
    /// other by its type.
    pub fn shown(&self) -> String {
        match self {
            Self::None => String::from("`None`"),
            Self::Bool(true) => String::from("`True`"),
            Self::Bool(false) => String::from("`False`"),
            Self::Int(int) => format!("`{int}`"),
            Self::Float(float) => format!("`{}`", float_text(*float)),
            Self::Str(text) => format!("`{}`", quote(text)),
            Self::List(_)
            | Self::Tuple(_)
            | Self::Dict(_)
            | Self::Function(_)
            | Self::Builtin(_)
            | Self::Image(_)
            | Self::Module(_)
            | Self::Hosted(_) => String::from(self.describe()),
        }
    }

    pub fn describe(&self) -> &'static str {
        match self {
            Self::None => "`None`",
            Self::Bool(_) => "a bool",
            Self::Int(_) => "an int",
            Self::Float(_) => "a float",
            Self::Str(_) => "a string",
            Self::List(_) => "a list",
            Self::Tuple(_) => "a tuple",
            Self::Dict(_) => "a dict",
            Self::Function(_) | Self::Builtin(_) => "a function",
            Self::Image(_) => "an image",
            Self::Module(Module::Json) => "the module `json`",
            Self::Hosted(hosted) => hosted.describe(),
        }
    }
}

// So that a long string can't bury the rest of a message.
const SHOWN: usize = 60;

fn cut(text: &str) -> Cow<'_, str> {
    match text.char_indices().nth(SHOWN) {
        Some((end, _)) => Cow::Owned(format!("{}…", &text[..end])),
        None => Cow::Borrowed(text),
    }
}

/// Makes `text` safe to put in a message: cut to `SHOWN` characters, with quotes, backslashes,
/// control characters, line and paragraph separators and bidirectional controls written as the
/// language's escape in a double-quoted string, or as `<U+XXXX>` where it has none.
pub fn escape(text: &str) -> String {
    let mut escaped = String::new();
    for char in cut(text).chars() {
        match char {
            '"' | '\\' => {
                escaped.push('\\');
                escaped.push(char);
            }
            '\n' => escaped.push_str("\\n"),
            '\t' => escaped.push_str("\\t"),
            '\r' => escaped.push_str("\\r"),
            // A renderer may break a line of a message at U+2028 or U+2029, as at a newline, and a
            // bidirectional control reorders the text around it. The language has an escape for
            // an ASCII character alone, in octal.
            char if char.is_control()
                || matches!(
                    char,
                    '\u{061c}'
                        | '\u{200e}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                ) =>
            {
                // Writing to a `String` can't fail.
                let _ = if char.is_ascii() {
                    write!(escaped, "\\{:03o}", u32::from(char))
                } else {
                    write!(escaped, "<U+{:04X}>", u32::from(char))
                };
            }
            char => escaped.push(char),
        }
    }
    escaped
}

pub fn quote(text: &str) -> String {
    format!("\"{}\"", escape(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflow_guide_calls_each_method_of_a_handle() {
        let guide = include_str!("../../../../docs/workflows.md");
        for (handle, hosted) in Hosted::TYPES {
            for (method, _) in hosted.methods().unwrap_or_default() {
                let call = format!("| `{}.{method}(", handle.to_lowercase());
                assert!(guide.contains(&call), "docs/workflows.md has no row {call}");
            }
        }
    }
}
