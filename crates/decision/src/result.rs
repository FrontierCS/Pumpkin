use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZeroU64;

use schema::ir::Name;
use schema::sandbox::op::{JobState, Returned};
use schema::workflow::body::check_return;
use serde_json::Value;

/// What a call's body returned: each name with its value, in the body's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallResult {
    values: Vec<(Name, Value)>,
}

impl CallResult {
    /// A body's return: each name with its value, in the body's order.
    ///
    /// # Errors
    ///
    /// Each name must appear once. The returned dict must fit both
    /// [`schema::sandbox::RESULT_MAX_DEPTH`] and [`schema::sandbox::RESULT_MAX_BYTES`].
    pub fn returned_by(values: Vec<(Name, Value)>) -> Result<Self, String> {
        let mut dict = BTreeMap::new();
        let mut deepest = 0;
        for (name, value) in &values {
            if dict.insert(name.as_str(), value).is_some() {
                return Err(format!(
                    "the body's return repeats `{name}`: use each name once"
                ));
            }
            deepest = deepest.max(depth(value));
        }
        check_return(&dict, 1 + deepest)?;
        Ok(Self { values })
    }

    /// Each name with its value, in the order the body returned them.
    pub fn values(&self) -> &[(Name, Value)] {
        &self.values
    }

    /// The fields the caller's reply returns, by name.
    pub(crate) fn returned(&self) -> Returned {
        let fields = self.values.iter();
        let fields = fields.map(|(name, value)| (name.as_str().to_owned(), value.clone()));
        fields.collect()
    }

    pub(super) fn job_state(&self, model_requests_over_budget: Option<NonZeroU64>) -> JobState {
        JobState::Completed {
            returned: self.returned(),
            model_requests_over_budget,
        }
    }
}

/// How deep `value` nests arrays and objects, itself included: 0 for a scalar.
fn depth(value: &Value) -> usize {
    let deepest = |values: &mut dyn Iterator<Item = &Value>| values.map(depth).max().unwrap_or(0);
    match value {
        Value::Array(items) => 1 + deepest(&mut items.iter()),
        Value::Object(fields) => 1 + deepest(&mut fields.values()),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => 0,
    }
}
