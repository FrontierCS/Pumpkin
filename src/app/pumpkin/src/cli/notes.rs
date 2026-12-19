use std::ffi::OsString;
use std::iter;

mod config;

pub(super) use config::CONFIG;
use voice::Exit;

use super::{HEADER, LITERAL, Program};

pub(super) struct Notes {
    pub(super) command: &'static [&'static str],
    examples: &'static [Example],
    statuses: &'static [Status],
    more: &'static str,
    guide: Option<Guide>,
}

struct Guide {
    about: &'static str,
    page: &'static str,
}

pub(super) struct Example {
    before: &'static str,
    line: &'static str,
    after: &'static str,
    about: &'static str,
}

const ALONE: Example = Example {
    before: "",
    line: "",
    after: "",
    about: "",
};

const SHELL: [char; 9] = ['>', '<', '|', '&', ';', '$', '`', '\'', '"'];

pub(super) struct Status {
    exit: Exit,
    about: &'static str,
}

const SUCCESS: Status = Status {
    exit: Exit::Success,
    about: "Success.",
};
const FAILURE: Status = Status {
    exit: Exit::Failure,
    about: "An error. A `pumpkin:` line on the standard error says why.",
};
const USAGE: Status = Status {
    exit: Exit::Usage,
    about: "A usage error.",
};

// One table for each program that the help is made from and that the check of its examples reads,
// as ripgrep's `FLAGS` is the one list that its parser and its help read:
// https://github.com/BurntSushi/ripgrep/blob/91f5d22ef48bde459d90a8c7dbeab416e97d0f2b/crates/core/flags/defs.rs#L39-L44
// https://github.com/BurntSushi/ripgrep/blob/91f5d22ef48bde459d90a8c7dbeab416e97d0f2b/crates/core/flags/doc/help.rs#L111-L113
pub(super) const NOTES: &[Notes] = &[
    Notes {
        command: &[],
        examples: &[],
        statuses: &[
            SUCCESS,
            FAILURE,
            USAGE,
            Status {
                exit: Exit::Partial,
                about: "An outcome short of success, which the command's help says.",
            },
        ],
        more: "`pumpkin help <command>` prints a command's help, and `pumpkin help <topic>` \
               prints a topic.",
        guide: Some(Guide {
            about: "The guide to running workflows",
            page: "running.md",
        }),
    },
    Notes {
        command: &["check"],
        examples: &[
            Example {
                line: "pumpkin check tasks/greet/task.star --arg model=model-a",
                about: "Check a task with its arg `model` set to `model-a`",
                ..ALONE
            },
            Example {
                line: "pumpkin check tasks/*/task.star --arg model=model-a",
                about: "Check every task in `tasks`, each with the same arg",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "",
        guide: Some(Guide {
            about: "The lint's rules",
            page: "language.md#formatting-and-the-lint",
        }),
    },
    Notes {
        command: &["fmt"],
        examples: &[
            Example {
                line: "pumpkin fmt",
                about: "Format every `.star` file below the working directory",
                ..ALONE
            },
            Example {
                line: "pumpkin fmt --check lib tasks/greet/task.star",
                about: "Check that `lib` and a task's entry are formatted, and change nothing",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "",
        guide: None,
    },
    Notes {
        command: &["run"],
        examples: &[
            Example {
                line: "pumpkin run tasks/greet/task.star --arg model=model-a",
                about: "Start a run of a task, and print its id",
                ..ALONE
            },
            Example {
                line: "pumpkin run tasks/greet/task.star --arg model=model-a --wait --outcome",
                after: "\n> outcome.json",
                about: "Start a run, follow it to its end, and save its outcome.json",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "",
        guide: Some(Guide {
            about: "How a run is placed and how it outlives a logout",
            page: "running.md#running",
        }),
    },
    Notes {
        command: &["wait"],
        examples: &[
            Example {
                line: "pumpkin wait 20261108-000905-126a21e9",
                about: "Wait for the run with this id",
                ..ALONE
            },
            Example {
                line: "pumpkin wait 126a",
                about: "Wait for the one run whose id's last 8 digits start with `126a`",
                ..ALONE
            },
            Example {
                line: "pumpkin wait runs/20261108-000905-126a21e9",
                about: "Wait for the run that this record holds",
                ..ALONE
            },
            Example {
                line: "pumpkin wait --outcome 126a",
                after: " > outcome.json",
                about: "Wait for a run, and save its outcome.json once it ends",
                ..ALONE
            },
        ],
        statuses: &[
            Status {
                exit: Exit::Success,
                about: "The run finished with a result.",
            },
            Status {
                exit: Exit::Failure,
                about: "The run failed, was interrupted or was lost, or `wait` failed.",
            },
            Status {
                exit: Exit::Partial,
                about: "The run finished without a result.",
            },
        ],
        more: "",
        guide: None,
    },
    Notes {
        command: &["ls"],
        examples: &[
            Example {
                line: "pumpkin ls",
                about: "List the runs that are live or ended within the last day",
                ..ALONE
            },
            Example {
                line: "pumpkin ls 20261110-1",
                about: "List the runs whose ids start with `20261110-1`",
                ..ALONE
            },
            Example {
                line: "pumpkin ls --runs runs",
                about: "List the runs recorded in `runs`",
                ..ALONE
            },
            Example {
                line: "pumpkin ls --all",
                about: "List every run, however long ago it ended",
                ..ALONE
            },
            Example {
                line: "pumpkin ls --json",
                after: " | jq '.runs[] | {id, state, result}'",
                about: "Give each run of the last day's state and whole result",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "",
        guide: Some(Guide {
            about: "The phases and states",
            page: "running.md#following-and-listing-runs",
        }),
    },
    Notes {
        command: &["cancel"],
        examples: &[Example {
            line: "pumpkin cancel 126a",
            about: "Stop the one run whose id's last 8 digits start with `126a`",
            ..ALONE
        }],
        statuses: &[
            Status {
                exit: Exit::Success,
                about: "The run has ended, and nothing that it left remains.",
            },
            Status {
                exit: Exit::Partial,
                about: "The run has ended, but one of its providers can't be reached. What the \
                        run left there may remain.",
            },
        ],
        more: "",
        guide: None,
    },
    Notes {
        command: &["view"],
        examples: &[
            Example {
                line: "pumpkin view",
                about: "Serve the runs in the repository's `.pumpkin`, or the configured \
                        controller's",
                ..ALONE
            },
            Example {
                line: "pumpkin view --runs runs --port 8080",
                about: "Serve the runs recorded in `runs` at port 8080",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "`view` serves until a signal stops it, so it never exits 0.",
        guide: Some(Guide {
            about: "What the page shows",
            page: "record.md#the-page",
        }),
    },
    Notes {
        command: &["help"],
        examples: &[
            Example {
                line: "pumpkin help run",
                about: "Print the help of `run`",
                ..ALONE
            },
            Example {
                line: "pumpkin help config",
                about: "Print the topic `config`, which describes pumpkin.toml",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "",
        guide: None,
    },
    Notes {
        command: &["reap"],
        examples: &[
            Example {
                line: "pumpkin reap",
                about: "Remove what the ended runs in the repository's `.pumpkin`, or the \
                        configured controller's, left",
                ..ALONE
            },
            Example {
                line: "pumpkin reap --runs runs",
                about: "Remove what the ended runs recorded in `runs` left",
                ..ALONE
            },
        ],
        statuses: &[
            Status {
                exit: Exit::Success,
                about: "Nothing that the runs left remains.",
            },
            Status {
                exit: Exit::Partial,
                about: "`reap` can't reach a provider of a run, which it names, and nothing else \
                        failed. What the run left there may remain. The containerd daemon may be \
                        unreachable, or the configuration may no longer name the provider.",
            },
        ],
        more: "",
        guide: None,
    },
    Notes {
        command: &["controller"],
        examples: &[Example {
            before: "cd ~/trees/tasks/20261108-000905-126a21e9 &&\n",
            line: "pumpkin controller job 20261108-000905-126a21e9\n\
                       --tree 5d0c5f0e83a3c40be3e7f2b4d1f9a2b6c8e7d6a5b4c3d2e1f0a9b8c7d6e5f4a3\n\
                       -- run tasks/greet/task.star --arg model=model-a",
            about: "Run a job in its tree, as its unit does",
            ..ALONE
        }],
        statuses: &[],
        more: "",
        guide: None,
    },
];

const INSTALL: Example = Example {
    before: "sudo ./pumpkin/bin/",
    line: "pumpkin-admin install ec2 --settings\n\
           arn:aws:ssm:us-west-1:123456789012:parameter/pumpkin-alice/settings",
    after: "",
    about: "Install this release on the controller's EC2 instance, as root",
};
const INSTALL_CONTAINERD: Example = Example {
    line: "pumpkin-admin install containerd --settings\n\
           /etc/pumpkin/conf/settings.toml",
    about: "Install it in the controller's container, as its image does at every start",
    ..ALONE
};
const CHECK: Example = Example {
    line: "pumpkin-admin check --settings\n\
           arn:aws:ssm:us-west-1:123456789012:parameter/pumpkin-alice/settings",
    about: "Check the deployment whose settings the ARN names",
    ..ALONE
};

pub(super) const ADMIN: &[Notes] = &[
    Notes {
        command: &[],
        examples: &[
            INSTALL,
            CHECK,
            Example {
                line: "pumpkin-admin policy controller",
                about: "Print the IAM policy of the controller's role",
                ..ALONE
            },
        ],
        statuses: &[SUCCESS, FAILURE, USAGE],
        more: "`pumpkin-admin <command> --help` prints a command's help.",
        guide: None,
    },
    Notes {
        command: &["install"],
        examples: &[INSTALL, INSTALL_CONTAINERD],
        statuses: &[],
        more: "The settings name the members' list in their `[deployment] members`: an SSM \
               parameter's ARN, or a file's absolute path. The list holds a line \
               `<member> <key>` for each key. A member's name is 1 to 32 of a-z, 0-9 and `-`, \
               and starts with a letter. The key is the line of the member's \
               ~/.config/pumpkin/ssh/key.pub. A list with any other line, or a key twice, is \
               refused whole.",
        guide: None,
    },
    Notes {
        command: &["check"],
        examples: &[CHECK],
        statuses: &[
            Status {
                exit: Exit::Success,
                about: "`check` found no problem.",
            },
            Status {
                exit: Exit::Failure,
                about: "`check` found a problem, or failed.",
            },
        ],
        more: "",
        guide: None,
    },
    Notes {
        command: &["active"],
        examples: &[
            Example {
                before: "sudo ",
                line: "pumpkin-admin active",
                after: "",
                about: "List active jobs on the controller",
            },
            Example {
                before: "sudo ",
                line: "pumpkin-admin active --wait",
                after: "",
                about: "Wait until no active jobs remain",
            },
        ],
        statuses: &[],
        more: "",
        guide: None,
    },
    Notes {
        command: &["check-members"],
        examples: &[Example {
            line: "pumpkin-admin check-members members",
            about: "Check the key files of the members in the directory `members`",
            ..ALONE
        }],
        statuses: &[],
        more: "",
        guide: None,
    },
];

impl Notes {
    pub(super) fn render(&self) -> String {
        let Self {
            command: _,
            examples,
            statuses,
            more,
            guide,
        } = self;
        let typed: Vec<String> = (examples.iter())
            .map(|example| {
                let Example {
                    before,
                    line,
                    after,
                    about: _,
                } = example;
                format!("{before}{line}{after}")
            })
            .collect();
        let examples: Vec<(&str, &str)> = (typed.iter().zip(*examples))
            .map(|(typed, example)| (typed.as_str(), example.about))
            .collect();
        let sections = [
            section("Examples", &examples, Layout::NextLine),
            statuses_section(statuses),
            paragraphs(more),
            guide.as_ref().map_or_else(String::new, Guide::paragraph),
        ];
        let sections: Vec<String> = (sections.into_iter())
            .filter(|section| !section.is_empty())
            .collect();
        sections.join("\n\n")
    }
}

impl Guide {
    fn paragraph(&self) -> String {
        let Self { about, page } = self;
        let revision = runtime::BUILD.commit_hash().unwrap_or("main");
        let repository = install::REPOSITORY_URL;
        paragraphs(&format!(
            "{about}: {repository}/blob/{revision}/docs/{page}"
        ))
    }
}

pub(super) fn docs(docs: &str) -> String {
    let lead = paragraphs("This release's docs are also in this directory:");
    format!("\n{lead}\n{TAB}{docs}\n")
}

fn statuses_section(statuses: &[Status]) -> String {
    let codes: Vec<String> = (statuses.iter())
        .map(|Status { exit, about: _ }| exit.code().to_string())
        .collect();
    let rows: Vec<(&str, &str)> = (codes.iter().zip(statuses))
        .map(|(code, Status { exit: _, about })| (code.as_str(), *about))
        .collect();
    section("Exit status", &rows, Layout::Columns)
}

pub(super) fn check() {
    for program in Program::ALL {
        for notes in program.notes() {
            for example in notes.examples {
                let refused = refused(program, notes, example);
                assert!(
                    refused.is_none(),
                    "the example `{}` is refused: {}",
                    example.line,
                    refused.unwrap_or_default()
                );
            }
        }
    }
    for exit in Exit::ALL {
        let mut listed = (Program::ALL.into_iter())
            .flat_map(Program::notes)
            .flat_map(|notes| notes.statuses);
        assert!(
            listed.any(|status| status.exit == *exit),
            "no help lists the exit status {}",
            exit.code()
        );
    }
}

fn refused(program: Program, notes: &Notes, example: &Example) -> Option<String> {
    let Example {
        before,
        line,
        after,
        about,
    } = example;
    let prefix = format!("{} ", program.name());
    let Some(args) = line.strip_prefix(&prefix) else {
        return Some(format!("it doesn't start with `{prefix}`"));
    };
    let args: Vec<&str> = args.split_whitespace().collect();
    let around = [before, after].map(|text| text.split_whitespace());
    if line.contains(SHELL) {
        Some("it holds the shell's syntax".to_owned())
    } else if !args.starts_with(notes.command) {
        Some("it isn't a line of the command that its entry names".to_owned())
    } else if around
        .into_iter()
        .flatten()
        .any(|word| word.starts_with('-'))
    {
        Some("its `before` or `after` holds an option, which nothing parses".to_owned())
    } else if about.is_empty() {
        Some("it has no description".to_owned())
    } else {
        (program.parse(args.into_iter().map(OsString::from)).err())
            .map(|refusal| refusal.error.render().to_string())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Columns,
    NextLine,
}

// clap's indent of a row, and its further indent of a long help's text below its argument.
// https://github.com/clap-rs/clap/blob/13f2db5072d600c11d8d6298e4e9ba53ffc6c1ab/clap_builder/src/output/mod.rs#L21
// https://github.com/clap-rs/clap/blob/13f2db5072d600c11d8d6298e4e9ba53ffc6c1ab/clap_builder/src/output/help_template.rs#L1088
const TAB: &str = "  ";
const NEXT_LINE_INDENT: &str = "        ";

// clap wraps the text after a help again, at the terminal's width, and a line that it wraps loses
// its indent. So each line fits 80 columns, a terminal's common width.
// https://github.com/clap-rs/clap/blob/13f2db5072d600c11d8d6298e4e9ba53ffc6c1ab/clap_builder/src/output/help_template.rs#L360-L365
const WIDTH: usize = 80;

// A row's literal has the literal style, as rustup styles its exit statuses:
// https://github.com/rust-lang/rustup/blob/08f60b0a9f445bf25153692139700a2cbc1a869b/src/cli/help.rs#L219-L226
/// The `rows` under `heading`, each a literal, such as a command, and what it means, or nothing
/// without a row. Each row's text is wrapped to 80 columns, at the indent of its first line.
pub(super) fn section(heading: &str, rows: &[(&str, &str)], layout: Layout) -> String {
    let Some(longest) = rows.iter().map(|(literal, _)| width(literal)).max() else {
        return String::new();
    };
    let rows: Vec<String> = (rows.iter())
        .map(|(literal, about)| match layout {
            Layout::Columns => aligned(TAB, literal, longest, about),
            Layout::NextLine => {
                let lines: Vec<String> = (literal.lines())
                    .map(|line| {
                        assert_fits(line, WIDTH - TAB.len() * 2 - " \\".len());
                        format!("{LITERAL}{line}{LITERAL:#}")
                    })
                    .collect();
                let literal = lines.join(&format!(" \\\n{TAB}{TAB}"));
                let indent = format!("{TAB}{NEXT_LINE_INDENT}");
                let about = wrapped(about, WIDTH - indent.len()).join(&format!("\n{indent}"));
                format!("{TAB}{literal}\n{indent}{about}")
            }
        })
        .collect();
    let between = match layout {
        Layout::Columns => "\n",
        Layout::NextLine => "\n\n",
    };
    format!("{HEADER}{heading}:{HEADER:#}\n{}", rows.join(between))
}

fn aligned(indent: &str, literal: &str, longest: usize, about: &str) -> String {
    let pad = " ".repeat(longest - width(literal));
    let column = " ".repeat(indent.len() + longest + TAB.len());
    let about = wrapped(about, WIDTH - column.len()).join(&format!("\n{column}"));
    format!("{indent}{LITERAL}{literal}{LITERAL:#}{pad}{TAB}{about}")
}

fn paragraphs(text: &str) -> String {
    // As ripgrep lays out a flag's long help:
    // https://github.com/BurntSushi/ripgrep/blob/91f5d22ef48bde459d90a8c7dbeab416e97d0f2b/crates/core/flags/doc/help.rs#L186-L207
    let lines: Vec<&str> = text.lines().collect();
    let paragraphs: Vec<String> = (lines.split(|line| line.trim().is_empty()))
        .filter(|paragraph| !paragraph.is_empty())
        .map(|paragraph| {
            let literal: Option<Vec<&str>> = (paragraph.iter())
                .map(|line| line.strip_prefix("    "))
                .collect();
            let lines = match literal {
                Some(lines) => (lines.into_iter())
                    .map(|line| {
                        assert_fits(line, WIDTH - TAB.len());
                        format!("{TAB}{line}")
                    })
                    .collect(),
                None => wrapped(&paragraph.join("\n"), WIDTH),
            };
            lines.join("\n")
        })
        .collect();
    paragraphs.join("\n\n")
}

fn assert_fits(line: &str, room: usize) {
    assert!(
        width(line) <= room,
        "the line `{line}` is over {room} columns"
    );
}

fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if self::width(line) + 1 + self::width(word) <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_owned()),
        }
    }
    lines
}

fn width(text: &str) -> usize {
    text.chars().count()
}

pub(super) struct Part {
    text: &'static str,
    rows: &'static [Row],
}

struct Row {
    literal: &'static str,
    about: &'static str,
    keys: &'static [(&'static str, &'static str)],
}

pub(super) fn topic(parts: &[Part]) -> String {
    let literals = (parts.iter().flat_map(|part| part.rows)).flat_map(|row| {
        let keys = row.keys.iter().map(|(key, _)| key);
        iter::once(&row.literal).chain(keys)
    });
    let longest = literals.map(|literal| width(literal)).max().unwrap_or(0);
    let further = format!("{TAB}{TAB}");
    let parts: Vec<String> = (parts.iter())
        .map(|Part { text, rows }| {
            let mut lines = vec![paragraphs(text)];
            for Row {
                literal,
                about,
                keys,
            } in *rows
            {
                lines.push(aligned(TAB, literal, longest, about));
                let keys = keys.iter();
                lines.extend(keys.map(|(key, about)| aligned(&further, key, longest, about)));
            }
            lines.join("\n")
        })
        .collect();
    format!("{}\n", parts.join("\n\n"))
}
