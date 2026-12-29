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

// A provider whose sandboxes dial and whose class holds companions is refused before any image is
// built, and no run on it is prepared.
#[test]
fn companions_where_sandboxes_dial() {
    let sim = Sim::new().offering_companions();
    expect![[r#"
        fits: provider `simulated`'s class `sim` holds companions, and its sandboxes can't meet the gateway with any: expected only a provider whose sandboxes can to offer companions
        prepared: the same; records: []"#]]
    .assert_eq(&unprepared(&sim, companions_workflow()));
}

#[test]
fn refuses_a_provider_that_could_never_hold_the_roles_at_once() {
    let sim = Sim::new().with_cpus(1);
    let ir = serde_json::from_value(test_support::unrouted()).unwrap();
    let placed = placed(&ir, sim.ready()).unwrap();
    let fits = runtime::fits(&placed, &providers_of(&placed, &sim)).unwrap();
    assert!(
        fits.unwrap_err()
            .to_string()
            .contains("16 simulated CPUs, and it has 1")
    );
}
