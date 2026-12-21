//! Count each answer for the run and, when the caller is known, for its role.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use schema::ir::Api;

use super::logged;

/// The model requests of a role, or of the whole run: each has been answered, or is in flight.
#[derive(Clone, Debug, Default)]
pub struct ModelUse {
    /// How many were answered.
    pub requests: u64,
    /// How many answers ended each way. An answer ends with the upstream's status, such as `200`,
    /// or `null` if it gave none. Or it ends as `<status> cut`, `barred`, `refused` or `abandoned`.
    pub answers: BTreeMap<String, u64>,
    /// How many responses stated a failure, by the code they gave, or `None` if they gave none.
    pub failed: BTreeMap<Option<String>, u64>,
    /// How many answers were not a whole response with a 2xx status.
    pub not_2xx: u64,
    /// When the good answer that ended last was answered: a whole response with a 2xx status, whose
    /// stream stated no failure.
    pub last_good: Option<Duration>,
    /// The requests begun and not yet answered, by number, with when each began.
    pub in_flight: BTreeMap<u64, Duration>,
    /// How long each good answer whose start the log records took, from going upstream to its end,
    /// in the order they were answered.
    pub took: Vec<Duration>,
    /// How long each good answer took to its first token of output, if it had one.
    pub first_tokens: Vec<Duration>,
    /// What the responses reported.
    pub tokens: Tokens,
    /// What the answers that name their model reported, by their entry's API and model.
    pub by_model: BTreeMap<(Api, String), Tokens>,
    /// How many responses went with tokens unreported, in whole or in part, keyed as `by_model`.
    /// These are the responses with a 2xx status cut short, whose usage, if any, is only the
    /// stream's so far. They are also those with a 2xx status that came whole and reported none,
    /// and the requests abandoned once handed to the upstream. An error status and the route's own
    /// barred and refused answers are not counted.
    pub unreported: BTreeMap<(Api, String), u64>,
    /// The names of request headers that the route left behind, at most
    /// `route::MAX_DROPPED_HEADERS`.
    pub dropped_headers: BTreeSet<String>,
    /// Whether more names were left behind than `dropped_headers` holds.
    pub more_dropped_headers: bool,
}

/// Tokens summed over the responses that reported them.
///
/// `reported` is how many did, and each `Option` count is `None` if none of those gave it.
/// `cached` and `cache_write` count input tokens read from and written to the provider's cache,
/// which `input` includes.
#[derive(Clone, Debug, Default)]
pub struct Tokens {
    /// How many responses reported their usage.
    pub reported: u64,
    pub input: u64,
    pub output: u64,
    pub cached: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
}

pub struct Answered<'e> {
    pub request: u64,
    pub model: Option<(Api, &'e str)>,
    pub dropped_headers: &'e [String],
    pub first_token: Option<Duration>,
    pub upstream_status: Option<u16>,
    pub answer: &'e logged::Answer,
    pub failed: Option<&'e logged::Failed>,
    pub usage: Option<route::Usage>,
}

impl Answered<'_> {
    pub fn record(&self, at: Duration, totals: &mut ModelUse) {
        let Answered {
            request,
            model,
            dropped_headers,
            first_token,
            upstream_status,
            answer,
            failed,
            usage,
        } = self;
        totals.requests += 1;
        (totals.dropped_headers).extend(dropped_headers.iter().cloned());
        while totals.dropped_headers.len() > route::MAX_DROPPED_HEADERS {
            totals.dropped_headers.pop_last();
            totals.more_dropped_headers = true;
        }
        let started = totals.in_flight.remove(request);
        if let Some(logged::Failed { code }) = failed {
            *totals.failed.entry(code.clone()).or_default() += 1;
        }
        let two_xx = upstream_status.is_some_and(|status| (200..300).contains(&status));
        let whole_2xx = matches!(answer, logged::Answer::Forwarded) && two_xx;
        if !whole_2xx {
            totals.not_2xx += 1;
        } else if failed.is_none() {
            // Log order can differ from completion order.
            totals.last_good = totals.last_good.max(Some(at));
            if let Some(started) = started {
                totals.took.push(at.saturating_sub(started));
                if let Some(first_token) = first_token {
                    totals
                        .first_tokens
                        .push(first_token.saturating_sub(started));
                }
            }
        }
        // A cut or abandoned request can still incur charges. Keep those
        // gaps visible even when the provider returned some token counts.
        let unreported = match answer {
            logged::Answer::Cut => two_xx,
            logged::Answer::Forwarded => two_xx && usage.is_none(),
            logged::Answer::Abandoned => true,
            logged::Answer::Barred | logged::Answer::Refused => false,
        };
        if unreported && let Some((api, model)) = model {
            *totals
                .unreported
                .entry((*api, (*model).into()))
                .or_default() += 1;
        }
        let status = upstream_status.map_or_else(|| "null".to_owned(), |status| status.to_string());
        let answer = match answer {
            logged::Answer::Forwarded => status,
            logged::Answer::Cut => format!("{status} cut"),
            logged::Answer::Barred => "barred".to_owned(),
            logged::Answer::Refused => "refused".to_owned(),
            logged::Answer::Abandoned => "abandoned".to_owned(),
        };
        *totals.answers.entry(answer).or_default() += 1;
        if let Some(usage) = usage {
            totals.tokens.add(usage);
            if let Some((api, model)) = model {
                let key = (*api, (*model).to_owned());
                totals.by_model.entry(key).or_default().add(usage);
            }
        }
    }
}
