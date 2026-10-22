//! Rough cost estimation. List-price approximations (USD per 1M tokens) for a
//! couple of DeepSeek models — for at-a-glance feel, NOT billing. Verify real
//! spend on the provider dashboard. Unknown models return `None` (tokens only).

use crate::provider::Usage;

pub fn estimate_usd(model: &str, u: &Usage) -> Option<f64> {
    let (input_per_mtok, output_per_mtok) = match model {
        "deepseek-chat" => (0.27, 1.10),
        "deepseek-reasoner" => (0.55, 2.19),
        _ => return None,
    };
    let cost = (u.prompt_tokens as f64 / 1_000_000.0) * input_per_mtok
        + (u.completion_tokens as f64 / 1_000_000.0) * output_per_mtok;
    Some(cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_model_estimates() {
        let u = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 0,
            total_tokens: 1_000_000,
        };
        assert!((estimate_usd("deepseek-chat", &u).unwrap() - 0.27).abs() < 1e-9);
    }

    #[test]
    fn unknown_model_is_none() {
        assert!(estimate_usd("some-other-model", &Usage::default()).is_none());
    }
}
