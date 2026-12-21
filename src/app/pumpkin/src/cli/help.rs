use std::ffi::OsStr;
use std::fmt::Write as _;

pub struct Page {
    pub name: &'static str,
    pub about: &'static str,
    pub docs: &'static str,
    pub fields: &'static [Field],
    pub actions: &'static [Self],
}

pub enum Field {
    Argument(&'static str),
    Choices(&'static str, fn() -> Vec<&'static str>),
    Flag {
        spelling: &'static str,
        meaning: &'static str,
        required: bool,
    },
}

pub struct Program {
    pub top: Page,
    pub hidden: &'static [&'static str],
    pub config_docs: Option<&'static str>,
}

impl Program {
    pub fn names(&self) -> String {
        self.top
            .actions
            .iter()
            .map(|page| format!("`{}`", page.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn render(&self, path: &[&Page]) -> String {
        let page = path.last().copied().unwrap_or(&self.top);
        let mut text = format!("{}\n\nUsage: {}", page.about, self.top.name);
        for part in path {
            let _ = write!(text, " {}", part.name);
        }
        if page.actions.is_empty() {
            page.usage(&mut text);
        } else {
            text.push_str(" <command>\n\nCommands:\n");
            let width = page
                .actions
                .iter()
                .map(|a| a.name.len())
                .max()
                .unwrap_or_default();
            for sub in page.actions {
                let _ = writeln!(text, "  {:width$}  {}", sub.name, sub.about);
            }
            text.push_str("\nOptions:\n");
        }
        if path.is_empty() {
            text.push_str("  -V, --version        Print version\n");
        }
        let _ = writeln!(
            text,
            "  -h, --help           Print help\n\nDocs:\n  {}",
            workspace::docs(page.docs)
        );
        text
    }
}

impl Page {
    fn usage(&self, text: &mut String) {
        let mut args = String::new();
        let mut choices = String::new();
        let mut options = String::new();
        let mut optional = false;
        for field in self.fields {
            match field {
                Field::Argument(arg) => {
                    let _ = write!(args, " {arg}");
                }
                Field::Choices(arg, values) => {
                    let _ = write!(args, " <{arg}>");
                    let _ = write!(choices, "\n\n{arg}: {}", values().join(", "));
                }
                Field::Flag {
                    spelling,
                    meaning,
                    required,
                } => {
                    if *required {
                        let _ = write!(text, " {spelling}");
                    } else {
                        optional = true;
                    }
                    let _ = writeln!(options, "  {spelling:<20} {meaning}");
                }
            }
        }
        if optional {
            text.push_str(" [OPTIONS]");
        }
        let _ = write!(text, "{args}{choices}\n\nOptions:\n{options}");
    }

    pub fn action(&self, name: &OsStr) -> Option<&'static Self> {
        self.actions.iter().find(|page| page.name == name)
    }
}

// xflags 0.3 prints the whole command tree, including private commands.
// Pass each bracketed declaration to xflags and keep its help on the page that owns it.
// Pumpkin checks required operands after parsing so it can explain a missing value.
macro_rules! field {
    ([$arity:ident -- $flag:ident $(- $suffix:ident)* $($value:ident : $ty:ident)?] $meaning:expr) => {
        $crate::cli::help::Field::Flag {
            spelling: concat!("--", stringify!($flag), $("-", stringify!($suffix),)* $(" <", stringify!($value), ">",)?),
            meaning: $meaning,
            required: field!($arity),
        }
    };
    (required) => { true };
    (optional) => { false };
    (repeated) => { false };
    ([optional $name:ident : $ty:ident] required) => {
        $crate::cli::help::Field::Argument(concat!("<", stringify!($name), ">"))
    };
    ([optional $name:ident : $ty:ident] optional) => {
        $crate::cli::help::Field::Argument(concat!("[", stringify!($name), "]"))
    };
    ([repeated $name:ident : $ty:ident] required) => {
        $crate::cli::help::Field::Argument(concat!("<", stringify!($name), ">..."))
    };
    ([repeated $name:ident : $ty:ident] optional) => {
        $crate::cli::help::Field::Argument(concat!("[", stringify!($name), "]..."))
    };
    ([repeated $name:ident : $ty:ident] trailing) => {
        $crate::cli::help::Field::Argument(concat!("-- <", stringify!($name), ">..."))
    };
    ([optional $name:ident : $ty:ident] $choices:ident) => {
        $crate::cli::help::Field::Choices(stringify!($name), || $choices::ALL.iter().map(|item| item.name()).collect())
    };
}

macro_rules! program {
    (src $src:tt
     cmd $root:ident $(- $suffix:ident)* ($about:literal, $docs:literal, $config:expr) {
        $(cmd $name:ident $(- $tail:ident)* ($summary:literal, $page:literal) {
            $( [$($arg:tt)+] $description:tt; )*
            $(cmd $action:ident ($brief:literal) {
                $( [$($item:tt)+] $explain:tt; )*
            })*
            $(hidden $internal:ident $body:tt)*
        })*
        $(hidden $hidden:ident $private:tt)*
    }) => {
        xflags::xflags! {
            src $src
            cmd $root $(- $suffix)* {
                $(cmd $name $(- $tail)* {
                    $($($arg)+)*
                    $(cmd $action { $($($item)+)* })*
                    $(cmd $internal $body)*
                })*
                $(cmd $hidden $private)*
            }
        }
        use $crate::cli::help::{Page, Program};
        pub static PROGRAM: Program = Program {
            top: Page {
                name: concat!(stringify!($root), $("-", stringify!($suffix),)*),
                about: $about, docs: $docs, fields: &[],
                actions: &[$(Page {
                    name: concat!(stringify!($name), $("-", stringify!($tail),)*),
                    about: $summary, docs: $page,
                    fields: &[$(field!([$($arg)+] $description)),*],
                    actions: &[$(Page {
                        name: stringify!($action), about: $brief, docs: $page,
                        fields: &[$(field!([$($item)+] $explain)),*], actions: &[],
                    }),*],
                }),*],
            },
            hidden: &[$(stringify!($hidden)),*],
            config_docs: $config,
        };
    };
}
