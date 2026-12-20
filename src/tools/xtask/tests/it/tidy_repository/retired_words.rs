use std::collections::BTreeSet;

use crate::tidy::retired::{RULES_PATH, Retired, in_repository, in_texts};

/// A retired word outside its exceptions, or an exception for a word that's gone.
pub fn check(retired: &[Retired], files: &[(String, String)]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    for rule in retired {
        if rule.word.is_empty() || !rule.word.bytes().all(|b| b.is_ascii_lowercase()) {
            return vec![format!(
                "{RULES_PATH}: `{}` is not a single lowercase ASCII word",
                rule.word
            )];
        }
        if !seen.insert(rule.word) {
            return vec![format!(
                "{RULES_PATH}: duplicate retired word `{}`: list each word once",
                rule.word
            )];
        }
    }
    let (words, used) = in_repository(retired, files);
    let mut problems: Vec<String> = (words.into_iter())
        .map(|problem| {
            format!(
                "{problem}, or list the file as an exception in {RULES_PATH} where the word is \
                 another project's"
            )
        })
        .collect();
    for (at, retired) in retired.iter().enumerate() {
        for (index, exception) in retired.exceptions.iter().enumerate() {
            if !used.contains(&(at, index)) {
                problems.push(format!(
                    "{RULES_PATH}: `{exception}`, an exception for `{}`, holds no such word: take \
                     it off the list",
                    retired.word
                ));
            }
        }
    }
    problems
}

#[test]
fn rejects_malformed_word_names() {
    for word in ["", "Gizmo", "two words", "niño"] {
        let rule = Retired {
            word,
            replacement: "widget",
            exceptions: &[],
        };
        assert_eq!(
            check(&[rule], &[]),
            [format!(
                "{RULES_PATH}: `{word}` is not a single lowercase ASCII word"
            )]
        );
    }
}

#[test]
fn duplicate_words_are_invalid_even_when_every_use_has_an_exception() {
    let rule = || Retired {
        word: "gizmo",
        replacement: "widget",
        exceptions: &["src/"],
    };
    let reports = check(&[rule(), rule()], &[("src/main.rs".into(), "gizmo".into())]);
    assert_eq!(
        reports,
        [format!(
            "{RULES_PATH}: duplicate retired word `gizmo`: list each word once"
        )]
    );
}

#[test]
fn a_stem_in_an_identifier_keeps_its_original_name_and_column() {
    let rule = Retired {
        word: "listed",
        replacement: "named",
        exceptions: &[],
    };
    let files = [(
        "doc.md".into(),
        "é LISTParser https://example.org/list countsLists".into(),
    )];
    let problems = in_texts(&[rule], &files);
    assert_eq!(
        problems,
        [
            "doc.md:1:3: `LISTParser` holds the retired word `listed`: write `named`, as docs/glossary.md does",
            "doc.md:1:39: `countsLists` holds the retired word `listed`: write `named`, as docs/glossary.md does",
        ]
    );
}
