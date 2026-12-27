//! Prices are in US dollars per million tokens. A budget needs every rate,
//! but a partial price list can still price a request that used only the
//! kinds of tokens it covers.

use serde::{Deserialize, Serialize};

use crate::Tokens;

const MAX_USD_PER_MTOK: f64 = 1e6;

/// Each kind's price, in US dollars a million tokens.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(try_from = "Stated")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TokenPrices {
    input: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write: Option<f64>,
    output: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct Stated {
    /// The input that the upstream neither read from its cache nor wrote to it.
    input: f64,
    /// The input that the upstream read from its cache.
    cached: Option<f64>,
    /// The input that the upstream wrote to its cache.
    cache_write: Option<f64>,
    /// The output, reasoning included.
    output: f64,
}

impl TryFrom<Stated> for TokenPrices {
    type Error = String;

    fn try_from(stated: Stated) -> Result<Self, Self::Error> {
        let Stated {
            input,
            cached,
            cache_write,
            output,
        } = stated;
        let price = |kind: &str, usd: f64| {
            // Refuses NaN, too, which no range contains.
            if (0.0..=MAX_USD_PER_MTOK).contains(&usd) {
                Ok(usd)
            } else {
                Err(format!(
                    "`{kind}` is {usd}, not a price in US dollars a million tokens: give one from \
                     0 to {MAX_USD_PER_MTOK}, such as 1.25"
                ))
            }
        };
        Ok(Self {
            input: price("input", input)?,
            cached: cached.map(|usd| price("cached", usd)).transpose()?,
            cache_write: cache_write
                .map(|usd| price("cache_write", usd))
                .transpose()?,
            output: price("output", output)?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AllPrices {
    input: f64,
    cached: f64,
    cache_write: f64,
    output: f64,
}

impl TryFrom<&TokenPrices> for AllPrices {
    type Error = &'static str;

    fn try_from(prices: &TokenPrices) -> Result<Self, Self::Error> {
        let TokenPrices {
            input,
            cached,
            cache_write,
            output,
        } = *prices;
        match (cached, cache_write) {
            (Some(cached), Some(cache_write)) => Ok(Self {
                input,
                cached,
                cache_write,
                output,
            }),
            (None, Some(_)) => Err("`cached`"),
            (Some(_), None) => Err("`cache_write`"),
            (None, None) => Err("`cached` or `cache_write`"),
        }
    }
}

impl AllPrices {
    /// As [`TokenPrices::usd`].
    pub fn usd(self, tokens: &Tokens) -> Option<f64> {
        let Self {
            input,
            cached,
            cache_write,
            output,
        } = self;
        let prices = TokenPrices {
            input,
            cached: Some(cached),
            cache_write: Some(cache_write),
            output,
        };
        prices.usd(tokens)
    }
}

impl TokenPrices {
    /// Returns no total if a used token kind has no price or if cache reads
    /// and writes together exceed the input token count.
    pub fn usd(&self, tokens: &Tokens) -> Option<f64> {
        let Tokens {
            reported: _,
            input,
            output,
            cached,
            cache_write,
            reasoning: _,
        } = *tokens;
        let (cached, cache_write) = (cached.unwrap_or(0), cache_write.unwrap_or(0));
        let uncached = input.checked_sub(cached)?.checked_sub(cache_write)?;
        // A kind without a price costs nothing only if none of its tokens were used.
        let cost = |count: u64, price: Option<f64>| match (count, price) {
            (0, _) => Some(0.0),
            (_, None) => None,
            #[expect(
                clippy::cast_precision_loss,
                reason = "exact below 2^53 tokens, past what any run uses"
            )]
            (count, Some(price)) => Some(count as f64 * price),
        };
        let usd = cost(uncached, Some(self.input))?
            + cost(cached, self.cached)?
            + cost(cache_write, self.cache_write)?
            + cost(output, Some(self.output))?;
        Some(usd / 1e6)
    }
}
