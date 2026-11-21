//! Cost estimation from provider rate cards (USD per 1M tokens).
//!
//! Models the two things that dominate DeepSeek spend: cache-hit vs cache-miss
//! input tokens (DeepSeek reports the split in `usage`), and the off-peak
//! discount window (16:30–00:30 UTC, ~half price). Mythos uses per-response
//! Anthropic cache buckets only while an SDK result is pending; the SDK's final
//! reported total remains authoritative. All values here are estimates. Unknown
//! models return `None`.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::provider::{ResponseUsage, Usage};

/// Per-1M-token USD rates for one pricing tier.
#[derive(Clone, Copy)]
struct Rates {
    cache_hit_in: f64,
    cache_miss_in: f64,
    output: f64,
}

/// (off-peak, peak) rate cards for a model, or `None` if we don't price it.
/// Source: DeepSeek platform pricing page (V4.1-Flash / V4-Pro).
fn rate_card(model: &str) -> Option<(Rates, Rates)> {
    match model {
        // DeepSeek V4.1-Flash; `deepseek-chat` is a legacy alias routing to it.
        "deepseek-flash" | "deepseek-chat" => Some((
            Rates {
                cache_hit_in: 0.003,
                cache_miss_in: 0.15,
                output: 0.60,
            },
            Rates {
                cache_hit_in: 0.006,
                cache_miss_in: 0.30,
                output: 1.20,
            },
        )),
        "deepseek-v4-pro" => Some((
            Rates {
                cache_hit_in: 0.022,
                cache_miss_in: 0.66,
                output: 1.98,
            },
            Rates {
                cache_hit_in: 0.044,
                cache_miss_in: 1.32,
                output: 3.96,
            },
        )),
        _ => None,
    }
}

/// DeepSeek's off-peak discount window is 16:30–00:30 UTC. Unix time is UTC and
/// day-aligned, so seconds-of-day = `unix_secs % 86400` — no date library.
fn is_off_peak(unix_secs: u64) -> bool {
    let sod = unix_secs % 86_400;
    // Peak is the daytime block [00:30, 16:30) UTC; everything else is off-peak.
    !(1_800..59_400).contains(&sod)
}

/// Estimate the USD cost of one exchange at the current time.
pub fn estimate_usd(model: &str, u: &Usage) -> Option<f64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    estimate_usd_at(model, u, now)
}

/// Estimate one in-flight Mythos/Fable 5.2 response at the list rates bundled
/// with the locally supported Claude Agent SDK CLI.
///
/// Cache creation without an explicit TTL split is priced as the standard
/// five-minute write. A contradictory split is rejected instead of fabricating
/// a number; the footer then retains its honest `+pending` fallback.
pub fn estimate_response_usd(model: &str, u: &ResponseUsage) -> Option<f64> {
    if !matches!(model, "claude-mythos-5-2" | "claude-fable-5-2") {
        return None;
    }
    let classified_creation = u
        .cache_creation_5m_input_tokens
        .checked_add(u.cache_creation_1h_input_tokens)?;
    let unclassified_creation = u
        .cache_creation_input_tokens
        .checked_sub(classified_creation)?;
    let five_minute_creation = u
        .cache_creation_5m_input_tokens
        .checked_add(unclassified_creation)?;

    const MILLION: f64 = 1_000_000.0;
    Some(
        (u.uncached_input_tokens as f64 / MILLION) * 16.0
            + (u.output_tokens as f64 / MILLION) * 80.0
            + (u.cache_read_input_tokens as f64 / MILLION) * 0.40
            + (five_minute_creation as f64 / MILLION) * 20.0
            + (u.cache_creation_1h_input_tokens as f64 / MILLION) * 32.0,
    )
}

/// Pure core (time injected) so pricing is unit-testable.
fn estimate_usd_at(model: &str, u: &Usage, unix_secs: u64) -> Option<f64> {
    let (off_peak, peak) = rate_card(model)?;
    let r = if is_off_peak(unix_secs) {
        off_peak
    } else {
        peak
    };

    // Prefer the provider-reported cache split; otherwise treat all prompt
    // tokens as cache-miss (the conservative, higher estimate).
    let (hit, miss) = if u.prompt_cache_hit_tokens + u.prompt_cache_miss_tokens > 0 {
        (u.prompt_cache_hit_tokens, u.prompt_cache_miss_tokens)
    } else {
        (0, u.prompt_tokens)
    };

    let cost = (hit as f64 / 1_000_000.0) * r.cache_hit_in
        + (miss as f64 / 1_000_000.0) * r.cache_miss_in
        + (u.completion_tokens as f64 / 1_000_000.0) * r.output;
    Some(cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOON_UTC: u64 = 12 * 3600; // peak
    const EVENING_UTC: u64 = 18 * 3600; // inside 16:30–00:30 → off-peak

    #[test]
    fn off_peak_window_boundaries() {
        assert!(is_off_peak(59_400)); // 16:30:00 UTC
        assert!(is_off_peak(0)); // 00:00 UTC
        assert!(is_off_peak(1_799)); // 00:29:59 UTC
        assert!(!is_off_peak(1_800)); // 00:30:00 UTC
        assert!(!is_off_peak(NOON_UTC));
    }

    #[test]
    fn peak_all_cache_miss() {
        let u = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            ..Default::default()
        };
        let c = estimate_usd_at("deepseek-flash", &u, NOON_UTC).unwrap();
        assert!((c - (0.30 + 1.20)).abs() < 1e-9); // peak miss-in + out
    }

    #[test]
    fn off_peak_is_cheaper() {
        let u = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            ..Default::default()
        };
        let peak = estimate_usd_at("deepseek-flash", &u, NOON_UTC).unwrap();
        let off = estimate_usd_at("deepseek-flash", &u, EVENING_UTC).unwrap();
        assert!(off < peak);
        assert!((off - (0.15 + 0.60)).abs() < 1e-9);
    }

    #[test]
    fn cache_hit_split_is_used() {
        let u = Usage {
            prompt_tokens: 1_000_000,
            prompt_cache_hit_tokens: 900_000,
            prompt_cache_miss_tokens: 100_000,
            completion_tokens: 0,
            total_tokens: 1_000_000,
        };
        // peak: 0.9M*0.006 + 0.1M*0.30 = 0.0054 + 0.030
        let c = estimate_usd_at("deepseek-flash", &u, NOON_UTC).unwrap();
        assert!((c - 0.0354).abs() < 1e-9);
    }

    #[test]
    fn unknown_model_is_none() {
        assert!(estimate_usd_at("some-other-model", &Usage::default(), NOON_UTC).is_none());
    }

    #[test]
    fn mythos_response_uses_each_cache_tier() {
        let usage = ResponseUsage {
            uncached_input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_input_tokens: 1_000_000,
            cache_creation_input_tokens: 2_000_000,
            cache_creation_5m_input_tokens: 1_000_000,
            cache_creation_1h_input_tokens: 1_000_000,
        };
        let cost = estimate_response_usd("claude-mythos-5-2", &usage).unwrap();
        assert!((cost - 148.4).abs() < 1e-9);
    }

    #[test]
    fn mythos_unclassified_cache_creation_uses_five_minute_rate() {
        let usage = ResponseUsage {
            cache_creation_input_tokens: 1_000_000,
            ..Default::default()
        };
        assert_eq!(
            estimate_response_usd("claude-mythos-5-2", &usage),
            Some(20.0)
        );
    }

    #[test]
    fn mythos_response_rejects_unknown_model_or_impossible_split() {
        let impossible = ResponseUsage {
            cache_creation_input_tokens: 1,
            cache_creation_1h_input_tokens: 2,
            ..Default::default()
        };
        assert!(estimate_response_usd("claude-mythos-5-2", &impossible).is_none());
        assert!(estimate_response_usd("managed-mythos", &ResponseUsage::default()).is_none());
    }
}
