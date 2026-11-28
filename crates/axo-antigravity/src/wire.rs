//! The non-secret SKU routing stored with each discovered account model.

use std::collections::BTreeMap;

use axo_ai::{Error, Model, ThinkingLevel};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum WireLevel {
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
}

impl WireLevel {
    pub(crate) fn from_roster(level: u64) -> Option<Self> {
        match level {
            1 => Some(Self::Low),
            2 => Some(Self::Medium),
            3 => Some(Self::High),
            100 => Some(Self::XHigh),
            _ => None,
        }
    }

    pub(crate) fn effort(self) -> ThinkingLevel {
        match self {
            Self::Low => ThinkingLevel::Low,
            Self::Medium => ThinkingLevel::Medium,
            Self::High => ThinkingLevel::High,
            Self::XHigh => ThinkingLevel::XHigh,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WireVariant {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_enum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<WireLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<i64>,
    pub max_output_tokens: u64,
}

impl WireVariant {
    fn is_valid(&self) -> bool {
        !self.id.trim().is_empty()
            && self.max_output_tokens > 0
            && self
                .model_enum
                .as_deref()
                .is_none_or(|value| !value.trim().is_empty())
            && self.thinking_budget.is_none_or(|value| value >= -1)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum WireProfile {
    Single {
        variant: WireVariant,
    },
    Grouped {
        variants: BTreeMap<ThinkingLevel, WireVariant>,
    },
}

impl WireProfile {
    pub(crate) fn from_model(model: &Model) -> Result<Self, Error> {
        let invalid = || {
            Error::Config(
                "Invalid persisted Antigravity model profile; refresh the model list".into(),
            )
        };
        let profile = match &model.provider_options {
            Some(options) => Self::deserialize(options).map_err(|_| invalid())?,
            None => Self::Single {
                variant: WireVariant {
                    id: model.id.clone(),
                    model_enum: None,
                    thinking_level: None,
                    thinking_budget: None,
                    max_output_tokens: model.max_tokens,
                },
            },
        };
        let valid = match &profile {
            Self::Single { variant } => variant.is_valid(),
            Self::Grouped { variants } => {
                !variants.is_empty() && variants.values().all(WireVariant::is_valid)
            }
        };
        (valid && model.max_tokens > 0)
            .then_some(profile)
            .ok_or_else(invalid)
    }

    pub(crate) fn select(&self, level: ThinkingLevel) -> Result<&WireVariant, Error> {
        match self {
            Self::Single { variant } => Ok(variant),
            Self::Grouped { variants } => variants.get(&level).ok_or_else(|| {
                Error::Config(format!(
                    "Antigravity model group has no advertised SKU for thinking level {}; refresh the model list",
                    level.as_str()
                ))
            }),
        }
    }
}
