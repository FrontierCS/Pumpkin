use serde::Deserialize;
use stdx::Context as _;

#[derive(Deserialize)]
struct Run {
    verdict: String,
    summary: Option<String>,
    other_build: Option<String>,
    member: Option<String>,
    cancel: Option<Cancel>,
    again: Option<Again>,
}

#[derive(Deserialize)]
struct Cancel {
    name: String,
    command: String,
}

#[derive(Deserialize)]
struct Again {
    command: String,
}

pub fn run(reply: &[u8]) -> Result<String, String> {
    let Run {
        verdict,
        summary,
        other_build,
        member,
        cancel,
        again,
    } = serde_json::from_slice(reply).context("reading the view's reply for a run failed")?;
    // Indented, as an agent wrote part of these: only a line of ours starts in the first column.
    let said = [Some(verdict), summary].into_iter().flatten();
    let said = said.map(|said| said.trim_end().replace('\n', "\n  "));
    let ours = [
        member.map(|member| format!("Member: {member}")),
        other_build.map(|build| format!("Made by: pumpkin {build}")),
        cancel.map(|Cancel { name, command }| format!("{name}: {command}")),
        again.map(|Again { command }| format!("Run again: {command}")),
    ];
    let lines = said.chain(ours.into_iter().flatten());
    Ok(lines.map(|line| line + "\n").collect())
}
