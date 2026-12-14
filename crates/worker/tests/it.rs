use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use lang::{Args, Label};
use schema::ir::{ArgumentValue, Name};
use schema::sandbox::RESULT_MAX_DEPTH;
use serde_json::{Value, json};
use worker::{Answer, BODY_FUEL, Body, Context, Invocation, Program, Request, Step};

fn invocation(context: Context<'static>) -> Result<Invocation<'static>, String> {
    Ok(Invocation {
        args: Cow::Owned(Args::parse([]).map_err(|errors| errors.join("\n"))?),
        file: Label::parse("//work.star")?,
        function: Name::from_static("work"),
        keywords: Cow::Owned(serde_json::Map::new()),
        context,
    })
}

fn job() -> Result<Invocation<'static>, String> {
    invocation(Context::Job {
        caller: "agent".to_owned(),
        arguments: Cow::Owned(BTreeMap::new()),
    })
}

fn advance(mut body: Body<'_>) -> Result<Step<'_>, String> {
    loop {
        match body.step()? {
            Step::Compute(next) => body = next,
            step => return Ok(step),
        }
    }
}

#[test]
fn target_replies_resume_only_their_own_job() -> Result<(), String> {
    let source = r#"def work(target: Target, payload: Payload, factor: int):
    first = int(target.get("/first"))
    last = int(target.capture(["score", target.caller()], stdin = payload))
    return {"score": first * factor + last}
"#;
    let call = invocation(Context::Job {
        caller: "agent".to_owned(),
        arguments: Cow::Owned(BTreeMap::from([(
            Name::from_static("factor"),
            ArgumentValue::Int(10),
        )])),
    })?;
    let sources = BTreeMap::from([(call.file.clone(), source.to_owned())]);
    let program = Program::load(&sources)?;
    let start = || {
        let body = program.start(&call, BODY_FUEL).unwrap();
        let Step::Ask(Request::Get { path }, first) = advance(body).unwrap() else {
            panic!("the first read did not suspend");
        };
        assert_eq!(path.as_str(), "/first");
        first
    };
    let left = start();
    let right = start();
    let body = left.resume(&Ok(Answer::Text("4".into())))?;
    let Step::Ask(Request::Capture { argv, stdin }, last) = advance(body)? else {
        panic!("the second request did not suspend");
    };
    assert_eq!(argv.program(), "score");
    assert_eq!(argv.args(), ["agent"]);
    assert_eq!(stdin, Some(0));
    drop(right);
    let Step::Finished(values) = advance(last.resume(&Ok(Answer::Text("2".into())))?)? else {
        panic!("the job did not finish after both answers");
    };
    assert_eq!(values, [(Name::from_static("score"), json!(42))]);
    Ok(())
}

#[test]
fn a_bad_reply_fails_the_waiting_body() -> Result<(), String> {
    let call = job()?;
    let source = "def work(target, payload):\n    return {\"content\": target.get(\"/input\")}\n";
    let sources = BTreeMap::from([(call.file.clone(), source.to_owned())]);
    let program = Program::load(&sources)?;
    for (answer, diagnostic) in [
        (Err("read failed".to_owned()), "read failed"),
        (Ok(Answer::Done), "expected text from the target"),
    ] {
        let Step::Ask(Request::Get { .. }, waiting) = advance(program.start(&call, BODY_FUEL)?)?
        else {
            panic!("expected a read");
        };
        let Err(error) = waiting.resume(&answer).and_then(advance) else {
            panic!("a failed read returned a value");
        };
        assert!(error.contains(diagnostic), "{error}");
        assert!(error.contains("work.star:2"), "{error}");
    }
    Ok(())
}

#[test]
fn final_call_round_trips_deep_json_and_ordered_fields() -> Result<(), String> {
    let source = r#"def work(target, submissions):
    target.put("/answer", submissions["solver"])
    return {"value": json.decode(target.get("/result")), "absent": submissions["peer"]}
"#;
    let call = invocation(Context::Final {
        submissions: Cow::Owned(vec![
            (Name::from_static("peer"), None),
            (Name::from_static("solver"), Some(3)),
        ]),
    })?;
    let sources = BTreeMap::from([(call.file.clone(), source.to_owned())]);
    let program = Program::load(&sources)?;
    let Step::Ask(Request::Put { path, input_slot }, put) =
        advance(program.start(&call, BODY_FUEL)?)?
    else {
        panic!("expected the selected submission");
    };
    assert_eq!(path.as_str(), "/answer");
    assert_eq!(input_slot, 3);
    let Step::Ask(Request::Get { path }, get) = advance(put.resume(&Ok(Answer::Done))?)? else {
        panic!("expected the judge's result");
    };
    assert_eq!(path.as_str(), "/result");
    let mut value = json!(["é\\\"\n\u{1}\u{7f}", i64::MAX, -0.0, 22.830_584_316_865_718]);
    for _ in 2..RESULT_MAX_DEPTH {
        value = Value::Array(vec![value]);
    }
    let text = value.to_string();
    let Step::Finished(values) = advance(get.resume(&Ok(Answer::Text(text.clone())))?)? else {
        panic!("expected the final result");
    };
    let [(first, result), (second, Value::Null)] = &values[..] else {
        panic!("expected a result and an absent submission");
    };
    assert_eq!(first.as_str(), "value");
    assert_eq!(result.to_string(), text);
    assert_eq!(second.as_str(), "absent");
    Ok(())
}

#[test]
fn only_requested_sources_are_loaded() -> Result<(), String> {
    let call = job()?;
    let source = r#"load("//value.star", "VALUE")
def work(target, payload):
    return {"score": VALUE}
"#;
    let mut sources = BTreeMap::from([
        (call.file.clone(), source.to_owned()),
        (Label::parse("@pumpkin//value.star")?, "VALUE = 0".into()),
    ]);
    let program = Program::load(&sources)?;
    let Err(why) = advance(program.start(&call, BODY_FUEL)?) else {
        panic!("a library file supplied a missing task source");
    };
    assert!(why.contains("value.star"), "{why}");
    assert!(why.contains("outside the checked workflow"), "{why}");
    sources.insert(Label::parse("//value.star")?, "VALUE = 9".into());
    // Encoding all the sources together would exceed the worker's message limit.
    sources.insert(Label::parse("//unused.star")?, "\u{1}".repeat(11 << 20));
    let program = Program::load(&sources)?;
    let Step::Finished(values) = advance(program.start(&call, BODY_FUEL)?)? else {
        panic!("a constant job requested a target");
    };
    assert_eq!(values, [(Name::from_static("score"), json!(9))]);
    Ok(())
}

#[test]
fn expansion_past_the_wasm_address_space_is_a_language_error() -> Result<(), String> {
    let call = job()?;
    let source = r#"def work(target, payload):
    a = "aaaaaaaaaaaaaaaa"
    b = a.replace("a", a)
    x = b.replace("a", b)
    return {"result": x.replace("a", x)}
"#;
    let sources = BTreeMap::from([(call.file.clone(), source.to_owned())]);
    let program = Program::load(&sources)?;
    let Err(why) = advance(program.start(&call, BODY_FUEL)?) else {
        panic!("the evaluator accepted a four GiB string");
    };
    assert!(why.contains("take more than 268435456 bytes"), "{why}");
    Ok(())
}

#[test]
fn a_shared_return_is_refused_before_expansion() -> Result<(), String> {
    let source = r#"def work(target, payload, *, items, text):
    row = [text for _ in items]
    return {"data": [row for _ in items]}
"#;
    let mut call = job()?;
    let keywords = call.keywords.to_mut();
    keywords.insert("text".into(), "x".repeat(4096).into());
    keywords.insert("items".into(), json!(vec![0; 1024]));
    let sources = BTreeMap::from([(call.file.clone(), source.to_owned())]);
    let program = Program::load(&sources)?;
    let Err(why) = advance(program.start(&call, BODY_FUEL)?) else {
        panic!("the worker expanded a four GiB return");
    };
    assert!(why.contains("over the limit of 1048576"), "{why}");
    Ok(())
}

#[test]
fn a_runaway_job_can_be_cancelled_or_exhaust_its_fuel() -> Result<(), String> {
    let call = job()?;
    let mut source = String::from(
        "def work(target, payload):\n    choice = target.get(\"/choice\")\n    x0 = 0\n",
    );
    // Each shared list doubles the work of the comparison without doubling the source.
    for n in 0..38 {
        writeln!(source, "    x{} = [x{n}, x{n}]", n + 1).unwrap();
    }
    source.push_str("    return {\"equal\": choice == \"slow\" and x38 == x38}\n");
    let sources = BTreeMap::from([(call.file.clone(), source)]);
    let program = Program::load(&sources)?;
    let start = |choice: &str| {
        let Step::Ask(Request::Get { .. }, waiting) =
            advance(program.start(&call, 8_000_000).unwrap()).unwrap()
        else {
            panic!("expected a choice before computing");
        };
        waiting
            .resume(&Ok(Answer::Text(choice.to_owned())))
            .unwrap()
    };
    let mut cancelled = start("slow");
    for _ in 0..128 {
        let Step::Compute(next) = cancelled.step()? else {
            panic!("the comparison failed to yield");
        };
        cancelled = next;
    }
    let peer = start("fast");
    drop(cancelled);
    let Err(why) = advance(start("slow")) else {
        panic!("the comparison escaped its budget");
    };
    assert!(why.contains("fuel"), "{why}");
    let Step::Finished(values) = advance(peer)? else {
        panic!("the healthy peer did not finish");
    };
    assert_eq!(values, [(Name::from_static("equal"), json!(false))]);
    Ok(())
}

#[test]
fn cold_and_warm_calls_spend_the_same_fuel_across_replies() -> Result<(), String> {
    let mut call = job()?;
    let source = r#"def work(target, payload, *, items):
    return {"count": len([target.get("/x") for _ in items])}
"#;
    let sources = BTreeMap::from([(call.file.clone(), source.to_owned())]);
    let program = Program::load(&sources)?;
    call.keywords
        .to_mut()
        .insert("items".into(), json!(vec![0; 128]));
    let run = || -> Result<Vec<usize>, String> {
        let mut body = program.start(&call, 4_000_000)?;
        let mut reads = Vec::new();
        let mut step = 0;
        loop {
            step += 1;
            match body.step() {
                Ok(Step::Compute(next)) => body = next,
                Ok(Step::Ask(Request::Get { .. }, waiting)) => {
                    reads.push(step);
                    assert!(reads.len() < 128, "all 128 reads fit in the budget");
                    body = waiting.resume(&Ok(Answer::Text("x".repeat(128))))?;
                }
                Ok(_) => panic!("expected a read or exhaustion"),
                Err(why) => {
                    assert!(why.contains("fuel"), "{why}");
                    assert!(reads.len() >= 2, "{reads:?}");
                    reads.push(step);
                    return Ok(reads);
                }
            }
        }
    };
    let cold = run()?;
    assert_eq!(run()?, cold);
    Ok(())
}

#[test]
fn the_deepest_language_fixture_reaches_its_type_error() -> Result<(), String> {
    let call = job()?;
    let sources = BTreeMap::from([
        (
            call.file.clone(),
            include_str!("../../lang/tests/fixtures/bad/stack/lib.star").to_owned(),
        ),
        (
            Label::parse("//lib/deep.star")?,
            include_str!("../../lang/tests/fixtures/lib/deep.star").to_owned(),
        ),
    ]);
    let program = Program::load(&sources)?;
    let Err(why) = advance(program.start(&call, BODY_FUEL)?) else {
        panic!("the fixture must fail before it reaches the body");
    };
    assert!(why.contains("`+` can't take an int and a bool"), "{why}");
    Ok(())
}
