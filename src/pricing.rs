/// Approximate API-equivalent pricing (USD per 1M tokens) for estimating pool value.
/// Used strictly for local analytics alongside exact raw token counts.
#[derive(Debug, Clone, Copy)]
pub struct ModelPrice {
    pub input_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
    pub output_per_m: f64,
}

pub fn price_for_model(model: &str) -> ModelPrice {
    let m = model.to_lowercase();

    // Antigravity / Gemini 4 family (official list rates, 0.05x cache read)
    if m.contains("gemini-4-neon") || m.contains("orchestrator-neon") {
        return ModelPrice {
            input_per_m: 2.00,
            cache_read_per_m: 0.10,
            cache_write_per_m: 2.00,
            output_per_m: 12.00,
        };
    }
    if m.contains("gemini-4-carbon") || m.contains("orchestrator") {
        return ModelPrice {
            input_per_m: 4.00,
            cache_read_per_m: 0.20,
            cache_write_per_m: 4.00,
            output_per_m: 18.00,
        };
    }
    if m.contains("gemini-4-hydrogen") || m.contains("flash") {
        return ModelPrice {
            input_per_m: 0.50,
            cache_read_per_m: 0.025,
            cache_write_per_m: 0.50,
            output_per_m: 3.00,
        };
    }

    // Claude via Antigravity / 3p bucket
    if m.contains("claude-opus") {
        return ModelPrice {
            input_per_m: 5.00,
            cache_read_per_m: 0.50,
            cache_write_per_m: 6.25,
            output_per_m: 25.00,
        };
    }
    if m.contains("claude-sonnet") {
        return ModelPrice {
            input_per_m: 3.00,
            cache_read_per_m: 0.30,
            cache_write_per_m: 3.75,
            output_per_m: 15.00,
        };
    }

    // Codex / GPT-6 family (approximate API equivalents)
    if m.contains("gpt-6.2-sol") || m.contains("gpt-6.1-sol") || m.contains("gpt-6-sol") {
        return ModelPrice {
            input_per_m: 2.50,
            cache_read_per_m: 0.25,
            cache_write_per_m: 2.50,
            output_per_m: 15.00,
        };
    }
    if m.contains("gpt-6.2-astra") || m.contains("gpt-6-astra") {
        return ModelPrice {
            input_per_m: 5.00,
            cache_read_per_m: 0.50,
            cache_write_per_m: 5.00,
            output_per_m: 25.00,
        };
    }
    if m.contains("gpt-6.1-terra") || m.contains("terra") {
        return ModelPrice {
            input_per_m: 1.50,
            cache_read_per_m: 0.15,
            cache_write_per_m: 1.50,
            output_per_m: 10.00,
        };
    }
    if m.contains("gpt-6-luna") || m.contains("luna") || m.contains("mini") {
        return ModelPrice {
            input_per_m: 0.50,
            cache_read_per_m: 0.05,
            cache_write_per_m: 0.50,
            output_per_m: 3.00,
        };
    }

    // Conservative fallback
    ModelPrice {
        input_per_m: 2.00,
        cache_read_per_m: 0.10,
        cache_write_per_m: 2.00,
        output_per_m: 12.00,
    }
}

pub fn estimate_cost_usd(
    model: &str,
    input_uncached: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
) -> f64 {
    let p = price_for_model(model);
    let m = 1_000_000.0;
    (input_uncached as f64 / m) * p.input_per_m
        + (cache_read as f64 / m) * p.cache_read_per_m
        + (cache_write as f64 / m) * p.cache_write_per_m
        + (output as f64 / m) * p.output_per_m
}
