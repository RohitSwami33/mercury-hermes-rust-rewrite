//! Optional paid optimizations. The host supplies numbers only. This plugin
//! never receives a prompt, a provider identifier or a credential.

/// Return the cost and net savings in dollars, and the proposed action.
/// The host separately decides whether a paid request is authorized.
pub fn refresh(
    [cached, ordinary]: [u64; 2],
    [input, output, read, write]: [f64; 4],
    remaining_ms: i64,
    lifetime_ms: i64,
) -> (f64, f64, &'static str) {
    let cost = (cached as f64 * read + ordinary as f64 * input + output) / 1e6;
    let savings = cached as f64 * (write - read) / 1e6 - cost;
    let state = if savings <= 0.0 {
        "not_economical"
    } else if remaining_ms > lifetime_ms / 10 {
        "warm"
    } else {
        "eligible"
    };
    (cost, savings, state)
}

/// Prepare a summary only after the conversation fills four fifths of its window.
pub fn prepare_summary(used: u64, budget: u64) -> bool {
    used >= budget.saturating_mul(4) / 5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_begins_at_the_window_threshold() {
        assert!(!prepare_summary(2399, 3000));
        assert!(prepare_summary(2400, 3000));
        assert!(prepare_summary(2401, 3000));
    }

    #[test]
    fn pricing_includes_the_uncached_input_and_one_output_token() {
        let rate = [2.0, 4.0, 1.0, 5.0];
        let offer = |time| refresh([100, 8], rate, time, 300_000);
        let (cost, savings, action) = offer(30_000);
        assert!((cost - 0.000120).abs() < 1e-12);
        assert!((savings - 0.000280).abs() < 1e-12);
        assert_eq!(action, "eligible");
        assert_eq!(offer(30_001).2, "warm");
        assert_eq!(offer(29_999).2, "eligible");
        assert_eq!(refresh([2, 1], rate, 1, 300_000).2, "not_economical");
        assert_eq!(refresh([1, 1], rate, 1, 300_000).2, "not_economical");
    }
}
