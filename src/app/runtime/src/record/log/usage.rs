//! What a run used: its sandboxes' time, its model requests and tokens, and what they cost in US
//! dollars where a price is known, totalled from a [`Progress`]; and the `usage` object of
//! `outcome.json`, which keeps the totals once the run has ended. It also lays out the `driver`
//! object of `outcome.json`, what the run's driver used ([`DriverUse`]).
//!
//! A cost counts only what has a price, and says what hasn't ([`Cost`]), so a total never passes
//! for more than it covers.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use decision::Outcome;
use provider::UnixTime;
use schema::ir::{Api, ApiRoute};
use serde::Deserialize;
use serde_json::{Value, json};
use stdx::time::Clock;

use super::call::CallOf;
use super::model_use::{ModelUse, Tokens};
use super::{Log, Place, Progress, Sandbox, logged, nanos};
use crate::{Stopped, TokenPrices, failed_also};

pub struct Report {
    pub outcome: Result<Outcome, Stopped>,
    pub usage: Option<Value>,
}

impl<C: Clock> Log<C> {
    pub fn finish(
        mut self,
        record: &crate::record::Active,
        outcome: Result<Outcome, Stopped>,
    ) -> Report {
        // An interruption is already recorded when the loop observes it.
        let noted = match &outcome {
            Err(failed @ Stopped::Failed(_)) if !self.incomplete() => {
                self.note(&format!("the run {failed}"))
            }
            _ => Ok(()),
        };
        let outcome = failed_also(outcome, noted);
        match super::progress(&record.dir) {
            Ok(readout) => {
                let partial = self.incomplete() || !readout.unread.is_empty();
                let usage = readout.progress.as_ref().map(|p| usage_of(p, partial));
                Report { outcome, usage }
            }
            Err(error) => Report {
                outcome: failed_also(outcome, Err(error.into())),
                usage: None,
            },
        }
    }
}

impl Progress {
    pub fn live_at(&mut self, now: UnixTime) {
        self.last = self.last.max(now.since(self.started));
    }

    pub fn all_deleted(&self) -> bool {
        self.each_sandbox()
            .all(|sandbox| sandbox.deleted != Some(false))
    }

    fn each_sandbox(&self) -> impl Iterator<Item = &Sandbox> {
        let calls = self
            .calls
            .iter()
            .filter(|call| call.shared.is_none())
            .map(|call| &call.sandbox);
        let leases = self.leases.iter().map(|lease| &lease.sandbox);
        self.agents
            .values()
            .map(|agent| &agent.sandbox)
            .chain(
                self.shared
                    .values()
                    .filter(|service| service.sandbox.deleted.is_some())
                    .map(|service| &service.sandbox),
            )
            .chain(calls)
            .chain(leases)
    }

    pub fn sandboxes(&self) -> BTreeMap<Place, PlaceUse> {
        let now = self.end.unwrap_or(self.last);
        let mut sandboxes: BTreeMap<Place, PlaceUse> = BTreeMap::new();
        for sandbox in self.each_sandbox() {
            let Some(place) = &sandbox.place else {
                continue;
            };
            // Its create failed, and its delete found nothing.
            if sandbox.missed && sandbox.start.is_none() && sandbox.started.is_none() {
                continue;
            }
            let used = sandboxes.entry(place.clone()).or_insert_with(|| PlaceUse {
                count: 0,
                lasted: Duration::ZERO,
                charged: None,
                created: 0,
                deleted: 0,
                missed: 0,
                usd_per_hour: self.prices.get(place).copied(),
            });
            used.count += 1;
            used.lasted += sandbox.gone.unwrap_or(now).saturating_sub(sandbox.asked);
            used.created += u64::from(sandbox.deleted.is_some());
            used.deleted += u64::from(sandbox.deleted == Some(true) && !sandbox.missed);
            used.missed += u64::from(sandbox.missed);
        }
        for lease in &self.leases {
            let used = (lease.sandbox.place.as_ref()).and_then(|place| sandboxes.get_mut(place));
            if let Some(used) = used {
                let (charged, busy) = used.charged.get_or_insert_default();
                *charged += lease.charged(now);
                *busy += lease.busy(now);
            }
        }
        sandboxes
    }

    fn usd(&self) -> (Option<f64>, bool) {
        let sandboxes = self.sandboxes();
        let mut usd = None;
        for each in sandboxes.values().filter_map(PlaceUse::usd) {
            *usd.get_or_insert(0.0) += each;
        }
        (
            usd,
            self.unplaced_sandbox || sandboxes.values().any(|used| used.usd_per_hour.is_none()),
        )
    }

    /// What the run cost, as far as it is priced; `None` if nothing is.
    pub fn cost(&self) -> Option<Cost> {
        let TokensCost {
            usd: tokens,
            unpriced: unpriced_models,
            unreported,
        } = self.model.usd(&self.token_prices);
        let (sandboxes, unpriced_classes) = self.usd();
        let priced = match (tokens, sandboxes) {
            (Some(tokens), Some(sandboxes)) => Priced::Both { tokens, sandboxes },
            (Some(tokens), None) => Priced::Tokens(tokens),
            (None, Some(sandboxes)) => Priced::Sandboxes(sandboxes),
            (None, None) => return None,
        };
        Some(Cost {
            priced,
            unpriced_models,
            unpriced_classes,
            unreported,
        })
    }
}

impl ModelUse {
    /// What the tokens that responses reported cost at `prices`, in US dollars, and what that
    /// leaves out.
    pub fn usd(&self, prices: &BTreeMap<String, TokenPrices>) -> TokensCost {
        self.cost(prices, |_| true)
    }

    /// As [`usd`](Self::usd), of the responses through `entry` alone: those for its API and its
    /// models.
    pub fn usd_of(&self, prices: &BTreeMap<String, TokenPrices>, entry: &ApiRoute) -> TokensCost {
        self.cost(prices, |(api, model)| {
            *api == entry.api
                && (entry.models.as_slice().iter()).any(|counted| counted.as_str() == model)
        })
    }

    fn cost(
        &self,
        prices: &BTreeMap<String, TokenPrices>,
        counted: impl Fn(&(Api, String)) -> bool,
    ) -> TokensCost {
        let mut cost = TokensCost {
            usd: None,
            unpriced: Vec::new(),
            unreported: 0,
        };
        let keys = self.by_model.keys().chain(self.unreported.keys());
        let keys: BTreeSet<&(Api, String)> = keys.filter(|key| counted(key)).collect();
        for key in keys {
            let (_, model) = key;
            let unreported = self.unreported.get(key).copied().unwrap_or(0);
            match (prices.get(model), self.by_model.get(key)) {
                (None, _) => cost.unpriced.push(model.clone()),
                (Some(prices), Some(tokens)) => match prices.usd(tokens) {
                    Some(usd) => {
                        *cost.usd.get_or_insert(0.0) += usd;
                        cost.unreported += unreported;
                    }
                    None => cost.unpriced.push(model.clone()),
                },
                // Its responses reported no tokens, whose cost is unknown, never zero.
                (Some(_), None) => cost.unreported += unreported,
            }
        }
        // A model may have answered through entries of two APIs.
        cost.unpriced.sort_unstable();
        cost.unpriced.dedup();
        cost
    }
}

/// What the tokens that responses reported cost, and what that leaves out.
#[derive(Debug)]
pub struct TokensCost {
    /// What the tokens that responses reported cost, in US dollars; `None` if no model that
    /// reported tokens has a price.
    pub usd: Option<f64>,
    /// The models that have no price, or whose tokens their prices can't cost
    /// ([`TokenPrices::usd`]).
    pub unpriced: Vec<String>,
    /// How many responses of the models that have a price went with tokens unreported
    /// ([`ModelUse::unreported`]), whose cost `usd` leaves out in whole or in part.
    pub unreported: u64,
}

/// A run's cost in US dollars, and what the total leaves out.
#[derive(Debug)]
pub struct Cost {
    /// What the total covers.
    pub priced: Priced,
    /// The models whose tokens went unpriced.
    pub unpriced_models: Vec<String>,
    /// Whether some sandbox time went unpriced because its class or its price is unknown.
    pub unpriced_classes: bool,
    /// How many responses of the models that have a price went with tokens unreported
    /// ([`ModelUse::unreported`]).
    pub unreported: u64,
}

/// Which of a run's costs have a price, and what each comes to in US dollars.
#[derive(Debug)]
pub enum Priced {
    Both { tokens: f64, sandboxes: f64 },
    Tokens(f64),
    Sandboxes(f64),
}

impl Cost {
    /// The total of what is priced.
    pub fn usd(&self) -> f64 {
        match self.priced {
            Priced::Both { tokens, sandboxes } => tokens + sandboxes,
            Priced::Tokens(usd) | Priced::Sandboxes(usd) => usd,
        }
    }

    /// Whether the total leaves something out: it is then a lower bound.
    pub fn partial(&self) -> bool {
        !self.unpriced_models.is_empty() || self.unpriced_classes || self.unreported > 0
    }
}

/// The sandboxes of one place.
#[derive(Debug)]
pub struct PlaceUse {
    /// How many of the run.
    pub count: u64,
    /// The time from each one's being asked for to its end, or to now, summed.
    pub lasted: Duration,
    /// For the leases among them, how long their runners were ready, and how much of that a
    /// command or a transfer ran, each summed (`LeaseSpan::charged` and `LeaseSpan::busy`);
    /// `None` if none is a lease's.
    pub charged: Option<(Duration, Duration)>,
    /// How many have a `sandbox.json`, so were created.
    pub created: u64,
    pub deleted: u64,
    pub missed: u64,
    /// The class's price an hour, if it has one.
    pub usd_per_hour: Option<f64>,
}

impl PlaceUse {
    /// What `lasted` costs at the price; `None` if the class has none.
    pub fn usd(&self) -> Option<f64> {
        Some(self.usd_per_hour? * self.lasted.as_secs_f64() / 3600.0)
    }
}

/// The `usage` of `outcome.json`, which [`used`] reads back: `ran_ns`, when the log last wrote;
/// `model_requests`; `tokens`, with `responses`, `input`, `output` and, if some response reported
/// them, `cached`, `cache_write` and `reasoning`; `sandboxes`, one object a place, with `provider`,
/// `class`, `count`, `lasted_ns`, `charged_ns` and `busy_ns` if a lease ran there, `undeleted` if
/// some weren't deleted, and `usd_per_hour` and `usd` if its class is priced; `calls`, if a call
/// made model requests, each with its `job`, `grant`, `model_requests` and `tokens`; and `usd`
/// with `unpriced_models` and `unreported_responses` ([`Cost`]), unless nothing is priced.
fn usage_of(progress: &Progress, incomplete_log: bool) -> Value {
    let sandboxes = progress.sandboxes().into_iter().map(|(place, used)| {
        let mut sandboxes = json!({
            "provider": place.provider,
            "class": place.class,
            "count": used.count,
            "lasted_ns": nanos(used.lasted),
        });
        if let Some((charged, busy)) = used.charged {
            sandboxes["charged_ns"] = json!(nanos(charged));
            sandboxes["busy_ns"] = json!(nanos(busy));
        }
        if used.deleted < used.created {
            sandboxes["undeleted"] = json!(used.created - used.deleted);
        }
        if let (Some(price), Some(usd)) = (used.usd_per_hour, used.usd()) {
            sandboxes["usd_per_hour"] = json!(price);
            sandboxes["usd"] = json!(usd);
        }
        sandboxes
    });
    let mut usage = json!({
        "ran_ns": nanos(progress.last),
        "model_requests": progress.model.requests,
        "tokens": tokens_json(&progress.model.tokens),
        "sandboxes": sandboxes.collect::<Vec<Value>>(),
    });
    let calls = progress.calls.iter().filter(|call| call.model.requests > 0);
    let calls: Vec<Value> = calls
        .map(|call| {
            let grant = match &call.of {
                CallOf::Function(function) => Some(function),
                CallOf::Final => None,
            };
            json!({
                "job": call.job,
                "grant": grant,
                "model_requests": call.model.requests,
                "tokens": tokens_json(&call.model.tokens),
            })
        })
        .collect();
    if incomplete_log {
        usage["incomplete_log"] = json!(true);
    }
    if progress.unplaced_sandbox {
        usage["unplaced_sandbox"] = json!(true);
    }
    if !calls.is_empty() {
        usage["calls"] = json!(calls);
    }
    if let Some(cost) = progress.cost() {
        usage["usd"] = json!(cost.usd());
        if !cost.unpriced_models.is_empty() {
            usage["unpriced_models"] = json!(cost.unpriced_models);
        }
        if cost.unreported > 0 {
            usage["unreported_responses"] = json!(cost.unreported);
        }
    }
    usage
}

/// What a finished run used, as the `usage` of its `outcome.json` says.
#[derive(Debug)]
pub struct Used {
    /// When its log last wrote, since the run started.
    pub ran: Duration,
    pub model_requests: u64,
    pub tokens: Tokens,
    /// What it cost, its tokens and its sandboxes, in dollars; `None` if nothing is priced.
    pub usd: Option<f64>,
    /// Whether `usd` leaves something out, as [`Cost::partial`] says it of a total.
    pub partial: bool,
    /// The log may end on a whole line even after a write failed.
    pub incomplete_log: bool,
}

/// The [`Used`] that a `usage` says, or why it isn't one.
pub fn used(usage: &Value) -> Result<Used, String> {
    #[derive(Deserialize)]
    struct Usage {
        #[serde(deserialize_with = "logged::nanos")]
        ran_ns: Duration,
        model_requests: u64,
        tokens: Counted,
        sandboxes: Vec<Placed>,
        usd: Option<f64>,
        #[serde(default)]
        unpriced_models: Vec<String>,
        #[serde(default)]
        unreported_responses: u64,
        #[serde(default)]
        unplaced_sandbox: bool,
        #[serde(default)]
        incomplete_log: bool,
    }
    #[derive(Deserialize)]
    struct Counted {
        responses: u64,
        input: u64,
        output: u64,
        cached: Option<u64>,
        cache_write: Option<u64>,
        reasoning: Option<u64>,
    }
    #[derive(Deserialize)]
    struct Placed {
        usd_per_hour: Option<f64>,
    }
    let Usage {
        ran_ns,
        model_requests,
        tokens,
        sandboxes,
        usd,
        unpriced_models,
        unreported_responses,
        unplaced_sandbox,
        incomplete_log,
    } = Usage::deserialize(usage).map_err(|error| error.to_string())?;
    let Counted {
        responses,
        input,
        output,
        cached,
        cache_write,
        reasoning,
    } = tokens;
    Ok(Used {
        ran: ran_ns,
        model_requests,
        tokens: Tokens {
            reported: responses,
            input,
            output,
            cached,
            cache_write,
            reasoning,
        },
        usd,
        incomplete_log,
        partial: incomplete_log
            || unplaced_sandbox
            || !unpriced_models.is_empty()
            || unreported_responses > 0
            || sandboxes.iter().any(|placed| placed.usd_per_hour.is_none()),
    })
}

/// What a run's driver used, as it read itself as the run ended. A figure that the driver couldn't
/// read is `None`, and why it couldn't is not kept.
#[derive(Debug, PartialEq)]
pub struct DriverUse {
    /// The CPU time of the driver's own threads.
    pub cpu: Option<Duration>,
    /// The CPU time of the children that the driver waited for, such as the clients it ran. It
    /// holds that of their own children that they waited for.
    pub children_cpu: Option<Duration>,
    /// The most memory that the driver held resident at once.
    pub peak_memory_bytes: Option<u64>,
    /// What the run's job used, if the driver ran as a controller's job and found itself in the
    /// cgroup of the job's unit.
    pub job: Option<JobUse>,
}

/// What a controller's job used, as the cgroup of its systemd unit counts it. That counts every
/// process of the job, and the page cache that they filled.
#[derive(Debug, PartialEq)]
pub struct JobUse {
    /// The unit's name, such as `pumpkin-job-<id>.service`.
    pub unit: String,
    /// The CPU time of the job's processes.
    pub cpu: Option<Duration>,
    /// The most memory that the job's processes and their page cache held at once.
    pub peak_memory_bytes: Option<u64>,
    /// The most processes and threads that the job held at once.
    pub peak_tasks_count: Option<u64>,
}

/// The `driver` object of `outcome.json`: each figure of `used`, `null` where it wasn't read, and
/// `job` only if `used` has it.
pub fn driver_json(used: &DriverUse) -> Value {
    let DriverUse {
        cpu,
        children_cpu,
        peak_memory_bytes,
        job,
    } = used;
    let mut driver = json!({
        "cpu_ns": cpu.map(nanos),
        "children_cpu_ns": children_cpu.map(nanos),
        "peak_memory_bytes": peak_memory_bytes,
    });
    if let Some(JobUse {
        unit,
        cpu,
        peak_memory_bytes,
        peak_tasks_count,
    }) = job
    {
        driver["job"] = json!({
            "unit": unit,
            "cpu_ns": cpu.map(nanos),
            "peak_memory_bytes": peak_memory_bytes,
            "peak_tasks_count": peak_tasks_count,
        });
    }
    driver
}

/// The [`DriverUse`] that a `driver` says, or why it isn't one.
pub fn driver_use(driver: &Value) -> Result<DriverUse, String> {
    #[derive(Deserialize)]
    struct Driver {
        #[serde(deserialize_with = "logged::optional_nanos")]
        cpu_ns: Option<Duration>,
        #[serde(deserialize_with = "logged::optional_nanos")]
        children_cpu_ns: Option<Duration>,
        peak_memory_bytes: Option<u64>,
        #[serde(default)]
        job: Option<Job>,
    }
    #[derive(Deserialize)]
    struct Job {
        unit: String,
        #[serde(deserialize_with = "logged::optional_nanos")]
        cpu_ns: Option<Duration>,
        peak_memory_bytes: Option<u64>,
        peak_tasks_count: Option<u64>,
    }
    let Driver {
        cpu_ns,
        children_cpu_ns,
        peak_memory_bytes,
        job,
    } = Driver::deserialize(driver).map_err(|error| error.to_string())?;
    let job = job.map(|job| {
        let Job {
            unit,
            cpu_ns,
            peak_memory_bytes,
            peak_tasks_count,
        } = job;
        JobUse {
            unit,
            cpu: cpu_ns,
            peak_memory_bytes,
            peak_tasks_count,
        }
    });
    Ok(DriverUse {
        cpu: cpu_ns,
        children_cpu: children_cpu_ns,
        peak_memory_bytes,
        job,
    })
}

fn tokens_json(tokens: &Tokens) -> Value {
    let Tokens {
        reported,
        input,
        output,
        cached,
        cache_write,
        reasoning,
    } = tokens;
    let mut json = json!({ "responses": reported, "input": input, "output": output });
    if let Some(cached) = cached {
        json["cached"] = json!(cached);
    }
    if let Some(written) = cache_write {
        json["cache_write"] = json!(written);
    }
    if let Some(reasoning) = reasoning {
        json["reasoning"] = json!(reasoning);
    }
    json
}
