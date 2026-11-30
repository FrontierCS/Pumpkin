use std::path::Path;

const GITHUB: &str = "https://github.com/";

/// Reports GitHub code links whose revision is a branch, tag or short commit ID.
pub(crate) fn in_text(path: &str, text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, line) in text.lines().enumerate() {
        for (at, _) in line.match_indices(GITHUB) {
            let url = &line[at + GITHUB.len()..];
            let end = url.find(|c: char| c.is_whitespace() || "()<>[]\"'`".contains(c));
            let parts: Vec<&str> = url[..end.unwrap_or(url.len())].splitn(5, '/').collect();
            let [_, _, "blob" | "tree", revision, file] = parts[..] else {
                continue;
            };
            let file = &file[..file.find(['#', '?']).unwrap_or(file.len())];
            let sha = revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit());
            let document = Path::new(file).extension() == Some("md".as_ref());
            if !sha && !file.is_empty() && !document {
                let (line, column) = (index + 1, line[..at].chars().count() + 1);
                problems.push(format!(
                    "{path}:{line}:{column}: a link to code at `{revision}`, which can move: \
                     link it at the full SHA of the commit that was read"
                ));
            }
        }
    }
    problems
}
