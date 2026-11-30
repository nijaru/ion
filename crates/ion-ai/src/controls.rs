//! Per-request generation controls.
//!
//! `None` and [`Reasoning::ProviderDefault`] omit their optional wire fields.
//! The provider then applies its current defaults, which can change between
//! calls.
//!
//! Provider-neutral values are validated here. Adapters validate combinations
//! and model-specific constraints before encoding, because they differ by route.

use serde::{Deserialize, Serialize};

use crate::{ProviderError, ProviderErrorKind};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerationControls {
    /// Positive output cap for local planning. Encoders omit it on routes
    /// that do not support a provider-side cap.
    pub max_output_tokens: u32,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub reasoning: Reasoning,
    pub tool_choice: ToolChoice,
    pub parallel_tool_calls: bool,
}

impl GenerationControls {
    /// Reject controls that cannot be encoded unambiguously.
    ///
    /// Deliberately not `Unsupported`: these values are invalid for every
    /// provider, whereas an unsupported *combination* is a profile decision.
    pub fn validate(&self) -> Result<(), ProviderError> {
        if self.max_output_tokens == 0 {
            return Err(invalid("max_output_tokens must be positive"));
        }
        if let Some(temperature) = self.temperature
            && (!temperature.is_finite() || temperature < 0.0)
        {
            return Err(invalid("temperature must be a finite number >= 0"));
        }
        if let Some(top_p) = self.top_p
            && (!top_p.is_finite() || top_p <= 0.0 || top_p > 1.0)
        {
            return Err(invalid("top_p must be a finite number in (0, 1]"));
        }
        self.reasoning.validate()?;
        if let ToolChoice::Named(name) = &self.tool_choice
            && name.is_empty()
        {
            return Err(invalid("a named tool choice needs a tool name"));
        }
        Ok(())
    }

    /// Check the complete provider response against this call's tool controls.
    /// Adapters must not be trusted to honor tool_choice or parallel limits.
    pub fn permits_tool_calls<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> bool {
        let mut count = 0u8;
        for name in names {
            count = count.saturating_add(1);
            if matches!(self.tool_choice, ToolChoice::None)
                || (!self.parallel_tool_calls && count > 1)
                || matches!(&self.tool_choice, ToolChoice::Named(expected) if expected != name)
            {
                return false;
            }
        }
        match self.tool_choice {
            ToolChoice::None | ToolChoice::Auto => true,
            ToolChoice::Required | ToolChoice::Named(_) => count > 0,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reasoning {
    /// Omit the reasoning field entirely.
    #[default]
    ProviderDefault,
    /// Explicitly disable reasoning, or fail as unsupported.
    Off,
    Low,
    Medium,
    High,
    /// Extended effort, when the selected route supports it.
    XHigh,
    /// The highest explicit effort, when the selected route supports it.
    Max,
    /// A concrete token budget, when the target profile supports one.
    BudgetTokens(u32),
}

impl Reasoning {
    /// Named levels in ascending order, excluding provider default and numeric budgets.
    pub const NAMED_LEVELS: [Self; 6] = [
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub fn validate(self) -> Result<(), ProviderError> {
        if self == Self::BudgetTokens(0) {
            return Err(invalid("a reasoning token budget must be positive"));
        }
        Ok(())
    }

    /// Whether the provider must encode this as a disabled reasoning field.
    #[must_use]
    pub const fn is_off(&self) -> bool {
        matches!(self, Self::Off)
    }
}

impl std::fmt::Display for Reasoning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ProviderDefault => "default",
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::BudgetTokens(tokens) => return write!(f, "budget:{tokens}"),
        })
    }
}

impl std::str::FromStr for Reasoning {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "default" => Ok(Self::ProviderDefault),
            "off" => Ok(Self::Off),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            _ if value.starts_with("budget:") => value[7..]
                .parse::<u32>()
                .ok()
                .filter(|tokens| *tokens > 0)
                .map(Self::BudgetTokens)
                .ok_or_else(|| "reasoning budget must be a positive u32".into()),
            _ => Err(
                "reasoning must be default, off, low, medium, high, xhigh, max or budget:TOKENS"
                    .into(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolChoice {
    None,
    Auto,
    Required,
    Named(String),
}

impl ToolChoice {
    /// Whether this choice refers to tools at all.
    ///
    /// A profile omits the choice and parallel-tool fields when no tools are
    /// offered, because the constraint is vacuous there rather than unsupported.
    #[must_use]
    pub const fn uses_tools(&self) -> bool {
        !matches!(self, Self::None)
    }
}

fn invalid(message: &str) -> ProviderError {
    ProviderError {
        kind: ProviderErrorKind::InvalidRequest,
        message: message.to_owned(),
        retry_after_ms: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controls() -> GenerationControls {
        GenerationControls {
            max_output_tokens: 4096,
            temperature: None,
            top_p: None,
            reasoning: Reasoning::ProviderDefault,
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: false,
        }
    }

    #[test]
    fn omitted_sampling_is_not_a_default_value() {
        let controls = controls();
        assert!(controls.validate().is_ok());
        assert_eq!(
            serde_json::to_value(&controls).expect("serialize"),
            serde_json::json!({
                "max_output_tokens": 4096,
                "temperature": null,
                "top_p": null,
                "reasoning": "ProviderDefault",
                "tool_choice": "Auto",
                "parallel_tool_calls": false,
            })
        );
    }

    #[test]
    fn malformed_controls_are_invalid_not_unsupported() {
        let cases: Vec<GenerationControls> = vec![
            GenerationControls {
                max_output_tokens: 0,
                ..controls()
            },
            GenerationControls {
                temperature: Some(-0.1),
                ..controls()
            },
            GenerationControls {
                temperature: Some(f64::NAN),
                ..controls()
            },
            GenerationControls {
                top_p: Some(0.0),
                ..controls()
            },
            GenerationControls {
                top_p: Some(1.5),
                ..controls()
            },
            GenerationControls {
                reasoning: Reasoning::BudgetTokens(0),
                ..controls()
            },
            GenerationControls {
                tool_choice: ToolChoice::Named(String::new()),
                ..controls()
            },
        ];
        for case in cases {
            let error = case.validate().expect_err("must be rejected");
            assert_eq!(
                error.kind,
                ProviderErrorKind::InvalidRequest,
                "{case:?} must be an invalid request, not unsupported"
            );
        }
    }

    #[test]
    fn boundary_values_are_accepted() {
        let controls = GenerationControls {
            temperature: Some(0.0),
            top_p: Some(1.0),
            reasoning: Reasoning::BudgetTokens(1),
            tool_choice: ToolChoice::Named("read".to_owned()),
            ..controls()
        };
        assert!(controls.validate().is_ok());
    }

    #[test]
    fn tool_choice_rejects_unrequested_and_parallel_calls() {
        let mut controls = controls();
        controls.tool_choice = ToolChoice::None;
        assert!(controls.permits_tool_calls([]));
        assert!(!controls.permits_tool_calls(["read"]));
        controls.tool_choice = ToolChoice::Required;
        assert!(!controls.permits_tool_calls([]));
        assert!(controls.permits_tool_calls(["read"]));
        controls.tool_choice = ToolChoice::Named("read".into());
        assert!(!controls.permits_tool_calls([]));
        assert!(!controls.permits_tool_calls(["edit"]));
        assert!(controls.permits_tool_calls(["read"]));
        assert!(!controls.permits_tool_calls(["read", "read"]));
        controls.parallel_tool_calls = true;
        assert!(controls.permits_tool_calls(["read", "read"]));
        assert!(!controls.permits_tool_calls(["read", "edit"]));
    }

    #[test]
    fn vacuous_and_disabled_choices_are_distinguishable() {
        assert!(!ToolChoice::None.uses_tools());
        assert!(ToolChoice::Required.uses_tools());
        assert!(Reasoning::Off.is_off());
        assert!(!Reasoning::ProviderDefault.is_off());
    }
}
