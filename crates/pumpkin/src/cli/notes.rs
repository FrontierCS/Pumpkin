//! What ends each command's help, below its options. [`NOTES`] lists the examples, the exit
//! statuses and a line or two more of each of `pumpkin`'s commands, and [`ADMIN`] those of
//! `pumpkin-admin`'s. [`section`] lays out each list as clap lays out its own, in clap's styles.
//! The module also holds the topics that `pumpkin help` prints.

use std::ffi::OsString;
use std::iter;

use super::{Exit, HEADER, LITERAL, Program};

/// What ends the help of the command that `command` names, the words after the program's name,
/// or of the program itself, if there are none.
pub(super) struct Notes {
    pub(super) command: &'static [&'static str],
    examples: &'static [Example],
    statuses: &'static [Status],
    /// The paragraphs that end the help, as [`paragraphs`] reads them, or nothing.
    more: &'static str,
}

/// A command line that the help shows as a person types it in a shell. The program parses the
/// part that it gets.
pub(super) struct Example {
    /// What the shell runs before the program, such as `cd <dir> && `, or nothing.
    before: &'static str,
    /// The program's name and its arguments. A space or a line break comes between two arguments,
    /// and the help breaks the line at a line break. The line holds no syntax of the shell but a
    /// glob, which is checked as written.
    line: &'static str,
    /// What the shell does with the program's output, such as ` > outcome.json`, or nothing.
    after: &'static str,
    about: &'static str,
}

// An example that is the program's command line alone.
const ALONE: Example = Example {
    before: "",
    line: "",
    after: "",
    about: "",
};

// The characters of the shell's syntax that `line` holds none of, so that shell text can't slip
// into the part that the check parses.
const SHELL: [char; 9] = ['>', '<', '|', '&', ';', '$', '`', '\'', '"'];

/// An exit status of a command, with what it means for that command.
pub(super) struct Status {
    exit: Exit,
    about: &'static str,
}

// The statuses that both programs share, which each program's own help lists. A command's help
// lists the others.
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
               prints a topic. The guide to running workflows is docs/running.md: \
               https://github.com/FrontierCS/Pumpkin/blob/main/docs/running.md",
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
        more: "The lint's rules: \
               https://github.com/FrontierCS/Pumpkin/blob/main/docs/language.md#formatting-and-the-lint",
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
        more: "How a run is placed and how it outlives a logout: \
               https://github.com/FrontierCS/Pumpkin/blob/main/docs/running.md#running",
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
        more: "The phases and states: \
               https://github.com/FrontierCS/Pumpkin/blob/main/docs/running.md#following-and-listing-runs",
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
        more: "`view` serves until a signal stops it, so it never exits 0.\n\n\
               What the page shows: \
               https://github.com/FrontierCS/Pumpkin/blob/main/docs/record.md#the-page",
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
                        failed. What the run left there may remain. The provider's Docker context \
                        may be gone, or the configuration may no longer name the provider.",
            },
        ],
        more: "",
    },
    Notes {
        command: &["controller"],
        examples: &[
            Example {
                before: "cd ~/trees/tasks/20261108-000905-126a21e9 &&\n",
                line: "pumpkin controller job 20261108-000905-126a21e9\n\
                       --tree 5d0c5f0e83a3c40be3e7f2b4d1f9a2b6c8e7d6a5b4c3d2e1f0a9b8c7d6e5f4a3\n\
                       -- run tasks/greet/task.star --arg model=model-a",
                about: "Run a job in its tree, as its unit does",
                ..ALONE
            },
            Example {
                line: "pumpkin controller boot",
                about: "Reap what lost runs left, as the controller's boot does",
                ..ALONE
            },
        ],
        statuses: &[],
        more: "",
    },
];

const INSTALL: Example = Example {
    before: "sudo ./pumpkin/bin/",
    line: "pumpkin-admin install ec2 --settings\n\
           arn:aws:ssm:us-west-1:123456789012:parameter/pumpkin-alice/settings",
    after: "",
    about: "Install this release on the controller's EC2 instance, as root",
};
const INSTALL_DOCKER: Example = Example {
    line: "pumpkin-admin install docker --settings /etc/pumpkin/conf/settings.toml",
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
    },
    Notes {
        command: &["install"],
        examples: &[INSTALL, INSTALL_DOCKER],
        statuses: &[],
        more: "The settings name the members' list in their `[deployment] members`: an SSM \
               parameter's ARN, or a file's absolute path. The list holds a line \
               `<member> <key>` for each key. A member's name is 1 to 32 of a-z, 0-9 and `-`, \
               and starts with a letter. The key is the line of the member's \
               ~/.config/pumpkin/ssh/key.pub. A list with any other line, or a key twice, is \
               refused whole.",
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
    },
];

impl Notes {
    /// The text that ends the command's help, its sections apart by a blank line.
    pub(super) fn render(&self) -> String {
        let Self {
            command: _,
            examples,
            statuses,
            more,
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
        ];
        let sections: Vec<String> = (sections.into_iter())
            .filter(|section| !section.is_empty())
            .collect();
        sections.join("\n\n")
    }
}

/// The section of `statuses`, or nothing without one.
fn statuses_section(statuses: &[Status]) -> String {
    let codes: Vec<String> = (statuses.iter())
        .map(|Status { exit, about: _ }| exit.code().to_string())
        .collect();
    let rows: Vec<(&str, &str)> = (codes.iter().zip(statuses))
        .map(|(code, Status { exit: _, about })| (code.as_str(), *about))
        .collect();
    section("Exit status", &rows, Layout::Columns)
}

/// Asserts that each program's `parse` takes each of its examples' lines, and that a help lists
/// each exit status.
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

/// Why `example`, of the entry `notes` of `program`, can't be shown, or nothing if it can.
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

/// How a section lays out its rows. `Columns` lays them out as clap lays out its commands. Each
/// row's text is in a column after the longest literal. `NextLine` lays them out as clap's long
/// help lays out its arguments. Each row's text is on the line below its literal, and a blank line
/// comes between two rows.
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
                // A line that goes on below ends in ` \`, as in a shell, and the next is indented
                // further.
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

/// The row of `literal` at `indent`, as [`Layout::Columns`] lays it out. `about` starts a tab past
/// the end of a literal `longest` columns wide.
fn aligned(indent: &str, literal: &str, longest: usize, about: &str) -> String {
    // The padding is unstyled, as in clap's list.
    let pad = " ".repeat(longest - width(literal));
    let column = " ".repeat(indent.len() + longest + TAB.len());
    let about = wrapped(about, WIDTH - column.len()).join(&format!("\n{column}"));
    format!("{indent}{LITERAL}{literal}{LITERAL:#}{pad}{TAB}{about}")
}

/// The paragraphs of `text`, apart by a blank line. Blank lines separate them in `text`. A
/// paragraph whose every line starts with four spaces is literal, such as code. It keeps its lines,
/// and each starts with a tab in place of the four spaces. Any other paragraph is wrapped to 80
/// columns, but for a word that is longer.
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

/// The words of `text` in lines of at most `width` columns, each longer word on a line of its own.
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

/// A part of a topic: the paragraphs of `text`, then the `rows` that its last paragraph introduces.
pub(super) struct Part {
    text: &'static str,
    rows: &'static [Row],
}

struct Row {
    literal: &'static str,
    about: &'static str,
    keys: &'static [(&'static str, &'static str)],
}

/// The text of the topic that `parts` make. Each row is laid out as a row of [`Layout::Columns`],
/// and its keys a tab further in. Each row's text starts a tab past the end of the topic's longest
/// literal, counted from where the row's own literal starts.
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

pub(super) const CONFIG: &[Part] = &[
    Part {
        text: "\
The default configuration file is $HOME/.config/pumpkin/pumpkin.toml. Use
--config to select another file for `pumpkin check` or `pumpkin run`.
The tables below list the accepted keys. For local runs,
use [docker] and [providers.<name>.<kind>], with [gateway] when needed.
For controller runs, use [controllers.<name>]. Both accept [upstreams.<name>].

Example, of a machine whose runs go to EC2 and Modal:

    [docker]
    context = \"default\"

    [registries.aws]
    address = \"123456789012.dkr.ecr.us-west-1.amazonaws.com\"
    credential_helper = \"ecr-login\"

    [providers.aws.ec2]
    region = \"us-west-1\"

    [providers.aws.ec2.images]
    registry = \"aws\"
    roles = \"pumpkin/roles\"
    sandboxd = \"pumpkin/sandboxd\"

    [providers.aws.ec2.timer]
    group = \"pumpkin\"
    role_arn = \"arn:aws:iam::123456789012:role/pumpkin-timer\"

    [providers.aws.ec2.classes.cpu]
    template = \"lt-0123456789abcdef0\"
    version = 1
    vcpus = 8
    memory_mib = 16384
    cpu_features = [\"avx2\"]

    [providers.gpus.modal]
    profile = \"pumpkin\"
    dials_from = \"203.0.113.7\"

    [providers.gpus.modal.images]
    registry = \"aws\"
    repository = \"pumpkin/roles\"
    secret = \"pumpkin-registry\"

    [providers.gpus.modal.classes.a100]
    gpu = \"A100-80GB\"
    gpu_model = \"NVIDIA A100-SXM4-80GB\"
    cpu_millis = 8000
    memory_bytes = 68719476736
    startup_seconds = 1800

    [gateway]
    private = \"172.31.0.10:7433\"

    [upstreams.gateway]
    url = \"https://gateway.example/v1\"
    key_file = \"gateway-key\"

    [[upstreams.gateway.models]]
    name = \"model-a\"
    upstream_name = \"provider/model-a\"
    usd_per_mtok = { input = 1.25, cached = 0.125, output = 10 }

Example, of a machine whose runs go to the person's controllers, one with Modal:

    [controllers.alice]
    region = \"us-west-1\"

    [controllers.alice.modal]
    profile = \"pumpkin\"

    [controllers.alice.modal.classes.a100]
    gpu = \"A100-80GB\"
    gpu_model = \"NVIDIA A100-SXM4-80GB\"
    cpu_millis = 8000
    memory_bytes = 68719476736
    startup_seconds = 1800

    [controllers.lab]
    address = \"lab.example.org:2222\"

[docker] is the machine's Docker engine:",
        rows: &[Row {
            literal: "context",
            about: "The context that reaches it, as `docker context ls` lists it.",
            keys: &[],
        }],
    },
    Part {
        text: "[registries.<name>] is an OCI registry that providers publish and pull images from:",
        rows: &[
            Row {
                literal: "address",
                about: "Registry host or host:port without a scheme, such as `ghcr.io` or an ECR \
                        endpoint.",
                keys: &[],
            },
            Row {
                literal: "credential_helper",
                about: "Optional suffix of `docker-credential-<name>` on PATH, such as `ecr-login`.",
                keys: &[],
            },
            Row {
                literal: "cache",
                about: "Optional controller-only repository for build cache.",
                keys: &[],
            },
        ],
    },
    Part {
        text: "[providers.<name>.<kind>] is a provider that the machine's runs may place roles \
               on. <name> names it, and <kind> is its kind. A leased runner has its class's startup \
               to be frozen and collected once its lease ends. The provider's table holds the \
               kind's settings:",
        rows: &[
            Row {
                literal: "docker",
                about: "Sandboxes on the engine of [docker]. This kind takes no settings. A \
                        docker provider must be the configuration's only provider: a machine \
                        runs its roles either on its own engine or on providers of kind ec2 and \
                        modal. Its one class, `container`, offers the machine's online CPUs and \
                        its memory. It offers the CPU flags that /proc/cpuinfo lists for every \
                        CPU, no CPU model and no GPU.",
                keys: &[],
            },
            Row {
                literal: "ec2",
                about: "Sandboxes on EC2 instances of their own, in the envelope that its \
                        settings name. The instances pull their images from the envelope, which \
                        the engine of [docker] pushes them to. They dial the private address of \
                        [gateway]. The provider runs AWS CLI v2 as `aws` from PATH. It uses the \
                        credentials that `aws` finds, such as the instance's role. Its settings:",
                keys: &[
                    (
                        "region",
                        "The envelope's AWS region, which every call names.",
                    ),
                    (
                        "classes",
                        "Sandbox classes, by name. `template` and `version` select the launch \
                         template and version used by the class's instances. `vcpus` and \
                         `memory_mib` give the instance's CPU count and memory in MiB. The class \
                         offers all its CPUs and reserves some memory for the instance. \
                         `cpu_features` are its CPU's flags, and `cpu_model` is its CPU's model, \
                         as /proc/cpuinfo names them. Without `cpu_features`, the class states no \
                         flag. Without `cpu_model`, it states no model. A class that states a \
                         model is offered only to roles that need it. `usd_per_hour` is what an \
                         instance costs an hour. With it, `ls` and a run's summary price the \
                         class's sandboxes. `startup_seconds` is the most seconds that an \
                         instance's start may take, its images' pulls included. Without it, the \
                         start may take 1740 seconds.",
                    ),
                    (
                        "images",
                        "Where the envelope's images live: `registry` names `[registries.<name>]`, \
                         `roles` holds role images, and `sandboxd` holds sandboxd images.",
                    ),
                    (
                        "timer",
                        "The sandboxes' timer, which terminates each instance at its run's hard \
                         end. `group` is its EventBridge Scheduler schedule group. `role_arn` is \
                         the ARN of the role that its schedules terminate instances with.",
                    ),
                ],
            },
            Row {
                literal: "modal",
                about: "Sandboxes in a Modal workspace. Modal imports images from an OCI registry \
                        that the engine of [docker] pushes to. Each sandbox listens behind Modal's \
                        TLS tunnel. The provider runs pumpkin-modal.py with `uv` from PATH:",
                keys: &[
                    (
                        "profile",
                        "The profile of Modal's configuration whose token reaches the workspace.",
                    ),
                    (
                        "config",
                        "The absolute path of Modal's configuration file that holds the profile. \
                         Without it, the file is ~/.modal.toml.",
                    ),
                    (
                        "dials_from",
                        "This machine's public IPv4 address. The sandboxes' tunnels take \
                         connections from it alone.",
                    ),
                    (
                        "images",
                        "Where Modal imports images from: `registry` names `[registries.<name>]`, \
                         `repository` is the repository there, and optional `secret` names a \
                         Modal secret for private registries.",
                    ),
                    (
                        "classes",
                        "Sandbox classes, by name. `cpu_millis` and `memory_bytes` are upper limits \
                         for each role. `startup_seconds` bounds sandbox startup time. A class \
                         with a GPU has `gpu`, as Modal names one, such as \"H100!\", or \
                         \"A100-80GB:2\" for two. It then has `gpu_model`, the model as nvidia-smi \
                         names it, such as \"NVIDIA H100 80GB HBM3\". A class with a GPU is \
                         offered only to roles that need its GPUs. A runner's CPU and memory \
                         limits determine how many companions it can have. With `usd_per_hour`, \
                         `ls` and the run summary show the cost of the class's sandboxes.",
                    ),
                ],
            },
        ],
    },
    Part {
        text: "[gateway] is where the gateway meets the sandboxes that dial it over a network:",
        rows: &[Row {
            literal: "private",
            about: "Required when a role is placed on EC2. Give ip:port using this machine's \
                    address on the envelope's network and a port its security group allows. If \
                    the group allows ephemeral ports, port 0 lets the kernel choose a free one.",
            keys: &[],
        }],
    },
    Part {
        text: "[upstreams.<name>] is an upstream that a workflow's model route may reach:",
        rows: &[
            Row {
                literal: "url",
                about: "The base URL of its API: the URL of the API's endpoint without the \
                        endpoint's own path, such as https://api.anthropic.com/v1 for Anthropic's \
                        Messages API. It is https, or http to a loopback IP address, such as \
                        127.0.0.1 but not localhost.",
                keys: &[],
            },
            Row {
                literal: "key_file",
                about: "The file that holds its key, below this file's directory unless the path \
                        is absolute. The route sends the key in the header that its API takes for \
                        it.",
                keys: &[],
            },
            Row {
                literal: "models",
                about: "The models it serves. Each has the `name` that a route allows and the \
                        `upstream_name` that the upstream takes for it. `usd_per_mtok` is \
                        optional. It says what the model's tokens cost in US dollars a million: \
                        `input` and `output`, and `cached` and `cache_write`, the input that the \
                        upstream read from its cache and wrote to it. Reasoning counts as output. \
                        A model without `usd_per_mtok` has no cost. Neither has a model whose \
                        responses report a kind of token that its prices lack. No model is \
                        listed twice, under one upstream or two.",
                keys: &[],
            },
        ],
    },
    Part {
        text: "\
Each entry of a workflow's model route reaches the one upstream that serves
every model it allows.

On a controller, each job reads its configuration from the controller's
settings, which deploy/aws writes, or the admin of a controller on Docker. The
job sets [gateway] itself. The client sends [upstreams] and the controller's
modal.
The settings name `envelope`, the version of the envelope that wrote them.
deploy/aws's README says which versions a job takes. The admin sets
`draining = true` for a cutover. Each job is then refused as it starts, and the
jobs that run go on to their ends.

[controllers.<name>] is a controller of the person's, which deploy/aws or
deploy/docker makes. <name> is its name, as its settings' [deployment] name it.
`run`, `wait`, `ls`, `cancel`, `view` and `reap` go to the one that
--controller names, as each one's help says. Without --controller, they go to
the configuration's one controller, and refuse if it names several. Copies of
a controller's runs' records are in <name> in the runs directory.
Each run is sent the [upstreams.<name>] tables, their keys, the controller's
modal and Modal's configuration file. They go into a directory of the run's own
in the controller's tmpfs, which the run's end removes. The job runs the
client's install with the controller's settings and modal.
The client uses ssh, ssh-keygen and git from PATH, and AWS CLI v2 for `region`.
It sends the task's files and starts its job over SSH. It uses up to four
connections for large task uploads. The first command creates a key. The
controller admits the key once its admin lists it under the person's name in
the controller's members' list. Until then, each command is refused with the
line to send the admin. The client keeps that key and the pinned host key in
$HOME/.config/pumpkin/ssh/.",
        rows: &[
            Row {
                literal: "region",
                about: "The region that deploy/aws was applied in, for a controller that \
                        deploy/aws made. The client finds it there by its tag, starts it if it \
                        is stopped, and reaches it at the address that `ssh_interface` names.",
                keys: &[],
            },
            Row {
                literal: "ssh_interface",
                about: "Which address of a controller that deploy/aws made the client reaches \
                        its sshd at, as each command reads it from EC2. `private_ip`, the \
                        default, is its private address, which a machine in the controller's VPC \
                        reaches, or one behind a VPN that translates its addresses into the \
                        VPC's. `public_ip` is the public IPv4 address that EC2 gives it at each \
                        start, which a machine reaches from an address that deploy/aws's \
                        `ssh_from` lists. A configuration that names `address` names no \
                        `ssh_interface`.",
                keys: &[],
            },
            Row {
                literal: "address",
                about: "The host and port, host:port, of a controller's sshd at a fixed \
                        address, such as the port that deploy/docker publishes. The client \
                        never starts it. A configuration names `region` or `address`, not both.",
                keys: &[],
            },
        ],
    },
    Part {
        text: "[controllers.<name>.modal] is the Modal provider that the controller's runs may \
               place roles on, if any, on a controller that deploy/aws made. It takes the \
               settings of a provider of kind modal, but `images`, which the module's settings \
               give, and `dials_from`, which each run sets:",
        rows: &[
            Row {
                literal: "profile",
                about: "As modal's. The profile is in Modal's configuration file, ~/.modal.toml. \
                        Each run is sent that file if it is there. Its workspace is one that \
                        deploy/aws's `modal_workspaces` lists.",
                keys: &[],
            },
            Row {
                literal: "classes",
                about: "As modal's.",
                keys: &[],
            },
        ],
    },
];
