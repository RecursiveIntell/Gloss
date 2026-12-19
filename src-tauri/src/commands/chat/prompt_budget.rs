//! Estimate the provider context-window request without mutating prompt content.
use crate::providers::ChatMessage;
const DEFAULT_CONTEXT_WINDOW_TOKENS: u32 = 8_192;
const MAX_CONTEXT_WINDOW_TOKENS: u32 = 32_768;
fn estimate_tokens(text: &str) -> u32 {
    let chars = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
    (chars / 4).max(1)
}

pub(super) fn compute_dynamic_num_ctx(
    system_prompt: &str,
    messages: &[ChatMessage],
    model_context_window: Option<i32>,
    max_tokens: u32,
) -> ContextBudgetResult {
    let prompt_tokens = messages
        .iter()
        .fold(estimate_tokens(system_prompt), |total, message| {
            total.saturating_add(estimate_tokens(&message.content))
        });
    let needed = prompt_tokens
        .saturating_add(max_tokens)
        .saturating_add(1_024);
    let model_limit = model_context_window
        .and_then(|window| u32::try_from(window).ok())
        .filter(|window| *window > 0)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)
        .min(MAX_CONTEXT_WINDOW_TOKENS);

    let num_ctx = needed.clamp(DEFAULT_CONTEXT_WINDOW_TOKENS.min(model_limit), model_limit);
    ContextBudgetResult {
        num_ctx,
        needed,
        prompt_tokens,
        estimated_context_limit_exceeded: needed > model_limit,
    }
}

pub(super) struct ContextBudgetResult {
    pub num_ctx: u32,
    pub needed: u32,
    pub prompt_tokens: u32,
    pub estimated_context_limit_exceeded: bool,
}

/// Character budget for retrieved passages injected into the user turn so the
/// assembled prompt fits the effective model context window. Mirrors
/// `compute_dynamic_num_ctx` limits and reserves room for the system prompt,
/// conversation history, the response budget and the same 1024-token margin.
pub(super) fn context_char_budget(
    model_context_window: Option<i32>,
    max_tokens: u32,
    fixed_prompt_chars: usize,
) -> usize {
    let model_limit = model_context_window
        .and_then(|window| u32::try_from(window).ok())
        .filter(|window| *window > 0)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)
        .min(MAX_CONTEXT_WINDOW_TOKENS);
    let fixed_tokens = if fixed_prompt_chars == 0 {
        0
    } else {
        (u32::try_from(fixed_prompt_chars).unwrap_or(u32::MAX) / 4).max(1)
    };
    let available = model_limit
        .saturating_sub(max_tokens)
        .saturating_sub(fixed_tokens)
        .saturating_sub(1_024);
    usize::try_from(available.saturating_mul(4)).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_char_budget_fits_model_window() {
        // 8192 window minus 2048 response, ~500 fixed prompt and 1024 margin.
        let budget = context_char_budget(Some(8192), 2048, 2000);
        assert_eq!(budget, (8192 - 2048 - 500 - 1024) * 4);
        assert!(
            budget < 32_000,
            "8192-window prompt must be smaller than 32k chars"
        );
        // A missing window uses the same default as prompt budgeting.
        assert_eq!(context_char_budget(None, 2048, 0), (8192 - 2048 - 1024) * 4);
        // Long response budget never underflows.
        assert_eq!(context_char_budget(Some(8192), 65_536, 0), 0);
    }

    #[test]
    fn oversized_prompt_is_disclosed_but_never_claimed_trimmed() {
        for role in ["user", "assistant"] {
            let messages = vec![ChatMessage {
                role: role.into(),
                content: "x".repeat(100_000),
                images: None,
            }];
            let before = messages[0].content.clone();
            let budget = compute_dynamic_num_ctx("custom goal", &messages, Some(8192), 2048);
            assert!(budget.estimated_context_limit_exceeded);
            assert_eq!(budget.num_ctx, 8192);
            assert_eq!(messages[0].content, before);
        }
        let budget = compute_dynamic_num_ctx(&"x".repeat(100_000), &[], Some(8192), 2048);
        assert!(budget.estimated_context_limit_exceeded);
        assert!(
            !compute_dynamic_num_ctx("normal", &[], Some(8192), 2048)
                .estimated_context_limit_exceeded
        );
    }
}
