//! What [`runtime::fits`] and [`Run::prepare`] refuse of a provider before any image is built.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::SystemTime;

use expect_test::expect;
use provider::Provider as _;
use runtime::{ModelRoutes, Recorded, Run, System, new_id};
use schema::ir;
use serde_json::{Value, json};
use test_support::asset::B;
use test_support::workflows::{accompanied, companion};
use test_support::{TestDir, files};

use crate::run::{placed, providers_of};
use crate::sim::Sim;

/// A workflow whose runner holds two companions, and whose agent routes no model, as `prepare`
/// checks model routes before capabilities.
fn companions_workflow() -> Value {
    let mut ir = accompanied(json!([
        companion("scheduler", '5'),
        companion("swe-0", '6')
    ]));
    ir["roles"][0]["runtime"]["agent"]
        .as_object_mut()
        .unwrap()
        .remove("egress");
    ir
}

/// What `fits` and `prepare` say of `ir` on `sim`, which each must refuse, and the records that
/// the refused prepare left.
fn unprepared(sim: &Sim, ir: Value) -> String {
    let ir = serde_json::from_value(ir).unwrap();
    let placed = placed(&ir, sim.ready()).unwrap();
    let on = providers_of(&placed, sim);
    let fits = runtime::fits(&placed, &on).unwrap_err();
    let runs = TestDir::new();
    let servings = placed
        .workflow()
        .by_role(|_| Ok::<_, Infallible>(Vec::new()));
    let Ok(servings) = servings;
    let unpriced = BTreeMap::new();
    let budgets = runtime::budgets(placed.workflow(), &unpriced).unwrap();
    let models = ModelRoutes {
        servings: &servings,
        budgets,
    };
    let sources = BTreeMap::<ir::Label, String>::new();
    let recorded = Recorded {
        operator_args: None,
        args: &[],
        prices: &unpriced,
        sources: &sources,
    };
    let id = new_id(SystemTime::now()).unwrap();
    let prepared = Run::prepare(&System, placed, on, runs.path(), id, models, recorded);
    let Err(prepared) = prepared else {
        panic!("a run that `fits` refuses is prepared")
    };
    let records = files(runs.path());
    let prepared = if prepared == fits {
        "the same"
    } else {
        &prepared
    };
    format!("fits: {fits}\nprepared: {prepared}; records: {records:?}")
}

fn asset_file(base: &str, file: (&str, &[u8], &str)) -> Value {
    let (path, bytes, sha256) = file;
    let (url, sha256) = (format!("{base}/{path}"), format!("sha256:{sha256}"));
    json!({ "path": path, "url": url, "size": bytes.len(), "sha256": sha256 })
}

// A provider whose sandboxes dial and whose class holds companions is refused before any image is
// built, and no run on it is prepared.
#[test]
fn companions_where_sandboxes_dial() {
    let sim = Sim::new().offering_companions();
    expect![[r#"
        fits: provider `simulated`'s class `sim` holds companions, and its sandboxes don't listen: expected only a provider whose sandboxes listen to offer companions
        prepared: the same; records: []"#]]
    .assert_eq(&unprepared(&sim, companions_workflow()));
}

// A provider whose class holds assets where it publishes none is refused before any image is
// built, and no run on it is prepared.
#[test]
fn assets_where_none_are_published() {
    let sim = Sim::new().offering_assets();
    let mut ir = test_support::unrouted();
    let b = json!([asset_file("https://example.com", B)]);
    ir["roles"][1]["assets"] = json!([{ "path": "/opt/b", "files": b }]);
    expect![[r#"
        fits: provider `simulated`'s class `sim` holds assets, and the provider publishes none: expected only a provider that publishes assets to offer a class that holds them
        prepared: the same; records: []"#]]
    .assert_eq(&unprepared(&sim, ir));
}

// Each asset at a path where its provider holds none is refused at that path in the IR. A provider
// that could never hold the roles at once is refused beside them.
#[test]
fn refuses_each_unheld_asset_and_unfit_provider() {
    let sim = Sim::new().holding_no_asset_at("/tmp").with_cpus(1);
    let mut ir = test_support::unrouted();
    let b = json!([asset_file("https://example.com", B)]);
    let held = |path: &str| json!({ "path": path, "files": b.clone() });
    ir["roles"][1]["assets"] = json!([held("/opt/b"), held("/tmp")]);
    ir["roles"][2]["assets"] = json!([held("/tmp")]);
    let ir = serde_json::from_value(ir).unwrap();
    let placed = placed(&ir, sim.ready()).unwrap();
    let on = providers_of(&placed, &sim);
    let fits = runtime::fits(&placed, &on).unwrap().unwrap_err();
    expect![[r#"
        error: role `trainer` holds an asset at `/tmp`, where provider `simulated` holds none: its sandboxes hold none at `/tmp`: hold it elsewhere
          --> roles[1].assets[1].path
        error: role `final_judge` holds an asset at `/tmp`, where provider `simulated` holds none: its sandboxes hold none at `/tmp`: hold it elsewhere
          --> roles[2].assets[0].path
        error: provider `simulated`: the run needs 16 simulated CPUs, and it has 1: need fewer
          --> roles"#]].assert_eq(&fits.to_string());
}
