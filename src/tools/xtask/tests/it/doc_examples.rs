use crate::write;

mod examples {
    include!("../../src/doc_examples.rs");

    pub fn checkout(root: &Path) -> Repo<'_> {
        let repo = Repo { root };
        repo.git(["init", "--quiet"]).unwrap();
        crate::write(root, super::OUTPUT, "null\n");
        crate::write(
            root,
            super::SOURCE,
            "# section:submit\noriginal()\n# endsection:submit\n",
        );
        crate::write(
            root,
            "examples/table.data",
            "| Guard |\n| --- |\n| Limit |\n",
        );
        crate::write(
            root,
            super::README,
            "<!-- include: examples/output.data -->\n\n```json\nold\n```\n\n<!-- endinclude -->\n",
        );
        crate::write(
            root,
            super::GUIDE,
            &format!(
                "{}\n\n```python\nold\n```\n\n{}\n\n<!-- include: examples/table.data -->\n\n<!-- prettier-ignore -->\n| Header |\n| --- |\n| Old |\n\n<!-- endinclude -->\n",
                super::START,
                super::END
            ),
        );
        repo.git(["add", "--all"]).unwrap();
        write_excerpts(&repo).unwrap();
        repo
    }
}

const SOURCE: &str = "examples/submit.star";
const GUIDE: &str = "docs/language.md";
const README: &str = "README.md";
const OUTPUT: &str = "examples/output.data";
const START: &str = "<!-- include: examples/submit.star#submit -->";
const END: &str = "<!-- endinclude -->";
const PROGRAM: &str = "# Before.\n    # section:submit\n    submit(\n        task,\n    )\n    # endsection:submit\n# After.\n";

fn with_submit(guide: &str, body: &str) -> String {
    let (before, excerpt) = guide.split_once(START).unwrap();
    let (_, after) = excerpt.split_once(END).unwrap();
    format!("{before}{START}\n\n<!-- prettier-ignore -->\n```python\n{body}\n```\n\n{END}{after}")
}

#[test]
fn refreshes_stale_source_and_output_excerpts() {
    const JSON: &str = "[1, 2, 3]\n";
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let guide = repo.read(GUIDE).unwrap();
    let readme = repo.read(README).unwrap();
    let updated_readme = format!(
        "<!-- include: {OUTPUT} -->\n\n<!-- prettier-ignore -->\n```json\n{JSON}```\n\n{END}\n"
    );
    write(repo.root, OUTPUT, JSON);
    write(repo.root, SOURCE, PROGRAM);

    let error = examples::check(&repo).unwrap_err().to_string();
    assert!(error.contains(README) && error.contains(GUIDE), "{error}");
    assert!(error.contains("`cargo xtask update excerpts`"), "{error}");
    assert_eq!(repo.read(GUIDE).unwrap(), guide);
    assert_eq!(repo.read(README).unwrap(), readme);

    let updated_guide = with_submit(&guide, "submit(\n    task,\n)");
    examples::write_excerpts(&repo).unwrap();
    assert_eq!(repo.read(GUIDE).unwrap(), updated_guide);
    assert_eq!(repo.read(README).unwrap(), updated_readme);
    assert_eq!(repo.read(SOURCE).unwrap(), PROGRAM);
    examples::check(&repo).unwrap();
    examples::write_excerpts(&repo).unwrap();
    assert_eq!(repo.read(GUIDE).unwrap(), updated_guide);
    assert_eq!(repo.read(README).unwrap(), updated_readme);
}

#[test]
fn updates_restore_missing_formatting_directives_with_current_payloads() {
    const DIRECTIVE: &str = "<!-- prettier-ignore -->\n";
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let guide = repo.read(GUIDE).unwrap();
    write(repo.root, GUIDE, &guide.replace(DIRECTIVE, ""));
    let error = examples::check(&repo).unwrap_err().to_string();
    assert!(
        error.contains(GUIDE) && error.contains("update excerpts"),
        "{error}"
    );
    examples::write_excerpts(&repo).unwrap();
    assert_eq!(repo.read(GUIDE).unwrap(), guide);
    examples::check(&repo).unwrap();
}

#[test]
fn bad_markers_leave_every_guide_untouched() {
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let stale = with_submit(&repo.read(GUIDE).unwrap(), "stale");
    let readme = repo.read(README).unwrap();
    write(repo.root, OUTPUT, "updated result\n");
    for (source, guide) in [
        (format!("{PROGRAM}# section:submit\n"), stale.clone()),
        (
            PROGRAM.to_owned(),
            stale.replace(END, "Keep this paragraph."),
        ),
        (
            PROGRAM.to_owned(),
            stale.replace(END, &format!("Keep this paragraph.\n\n{END}")),
        ),
    ] {
        write(repo.root, SOURCE, &source);
        write(repo.root, GUIDE, &guide);
        assert!(
            examples::write_excerpts(&repo).is_err(),
            "{source}\n{guide}"
        );
        assert_eq!(repo.read(GUIDE).unwrap(), guide);
        assert_eq!(repo.read(README).unwrap(), readme);
    }
}

#[test]
fn a_marker_inside_an_excerpt_leaves_the_guide_untouched() {
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let guide = repo.read(GUIDE).unwrap();
    let nested = PROGRAM.replace(
        "        task,\n",
        "        # section:task\n        task,\n        # endsection:task\n",
    );
    write(repo.root, SOURCE, &nested);
    let error = examples::write_excerpts(&repo).unwrap_err().to_string();
    assert_eq!(
        error,
        "docs/language.md: examples/submit.star: excerpt submit holds the marker \
         `# section:task`: move that section out of submit, or remove the marker"
    );
    assert_eq!(repo.read(GUIDE).unwrap(), guide);
}

#[test]
fn a_generated_table_keeps_prose_outside_its_markers() {
    const TABLE: &str = "examples/table.data";
    const NEW: &str = "| Guard | Limit |\n| --- | --- |\n| Points | 4 |\n";
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let guide = repo.read(GUIDE).unwrap();
    let table = repo.read(TABLE).unwrap();
    let expected = guide.replace(&table, NEW);
    assert_ne!(expected, guide);
    write(repo.root, TABLE, NEW);
    assert!(examples::check(&repo).is_err());
    examples::write_excerpts(&repo).unwrap();
    assert_eq!(repo.read(GUIDE).unwrap(), expected);
    examples::check(&repo).unwrap();

    for (source, marked) in [
        ("A paragraph instead of a table.", expected.clone()),
        (
            NEW,
            expected.replace(NEW, &format!("{NEW}\nKeep this paragraph.\n")),
        ),
    ] {
        write(repo.root, TABLE, source);
        write(repo.root, GUIDE, &marked);
        assert!(examples::write_excerpts(&repo).is_err());
        assert_eq!(repo.read(GUIDE).unwrap(), marked);
    }
}

#[test]
fn a_newly_tracked_guide_can_include_the_same_file_twice() {
    const GUIDE: &str = "notes/guide.md";
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let block = format!("<!-- include: {OUTPUT} -->\n\n```text\nold output\n```\n\n{END}\n");
    let literal = format!("    ```\n\n````markdown\n{block}````\n");
    let guide = format!("{literal}\n{block}\nKeep this paragraph.\n\n{block}");
    write(repo.root, GUIDE, &guide);
    examples::check(&repo).unwrap();
    repo.git(["add", "--", GUIDE]).unwrap();
    assert!(
        examples::check(&repo)
            .unwrap_err()
            .to_string()
            .contains(GUIDE)
    );
    examples::write_excerpts(&repo).unwrap();
    let output = repo.read(OUTPUT).unwrap();
    let refreshed = block
        .replace("```text", "<!-- prettier-ignore -->\n```text")
        .replace("old output\n", &output);
    assert_eq!(
        repo.read(GUIDE).unwrap(),
        format!("{literal}\n{refreshed}\nKeep this paragraph.\n\n{refreshed}")
    );
    examples::check(&repo).unwrap();
}

#[test]
fn an_include_requires_a_tracked_regular_file() {
    let scratch = test_support::TestDir::new();
    let repo = examples::checkout(scratch.path());
    let guide = repo.read(README).unwrap().replace(OUTPUT, "private.txt");
    write(repo.root, README, &guide);
    write(repo.root, "private.txt", "local output\n");
    let error = examples::write_excerpts(&repo).unwrap_err().to_string();
    assert!(
        error.contains("private.txt") && error.contains("tracked regular file"),
        "{error}"
    );
    assert_eq!(repo.read(README).unwrap(), guide);
    repo.git(["add", "--", "private.txt"]).unwrap();
    std::fs::rename(repo.root.join("private.txt"), repo.root.join("other.txt")).unwrap();
    std::os::unix::fs::symlink("other.txt", repo.root.join("private.txt")).unwrap();
    assert!(examples::write_excerpts(&repo).is_err());
    assert_eq!(repo.read(README).unwrap(), guide);
}

#[test]
fn provider_run_tags() {
    use std::fmt::Write as _;

    let rust_key = |source, name: &str| {
        let file = syn::parse_file(source).unwrap();
        for item in file.items {
            if let syn::Item::Const(item) = item
                && item.ident == name
                && let syn::Expr::Lit(expr) = *item.expr
                && let syn::Lit::Str(key) = expr.lit
            {
                return key.value();
            }
        }
        panic!("expected a string constant named {name}")
    };
    let local = include_str!("../../../../providers/containerd-provider/src/lib.rs");
    let ec2 = include_str!("../../../../providers/ec2/src/launch.rs");
    let modal = include_str!("../../../../providers/modal/helper/pumpkin-modal.py");
    let modal_key = modal
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim_end() == "RUN_TAG")
                .then(|| serde_json::from_str::<String>(value.trim()).unwrap())
        })
        .unwrap();
    let mut table = String::from("| Provider | Resource | Run tag |\n| --- | --- | --- |\n");
    for (provider, resource, key) in [
        (
            "Containerd",
            "Container label",
            rust_key(local, "RUN_LABEL"),
        ),
        ("EC2", "Instance tag", rust_key(ec2, "RUN_TAG")),
        ("Modal", "Sandbox tag", modal_key),
    ] {
        writeln!(table, "| {provider} | {resource} | `{key}=<id>` |").unwrap();
    }
    guide::assert_snapshot("docs/running.md", "run-tags", &table);
}
