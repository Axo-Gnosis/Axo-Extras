//! Normalize Cloud Code's account roster to the chat models this adapter can use.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use axo_ai::{ApiKind, Error, InputKind, Model, ThinkingLevel};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::PROVIDER;
use crate::cloud_code::CLOUD_CODE_ORIGIN;
use crate::wire::{WireLevel, WireProfile, WireVariant};

pub(crate) fn parse_roster(raw: Value) -> Result<Vec<Model>, Error> {
    Roster::parse(raw)?.normalize()
}

struct Roster {
    rows: BTreeMap<String, Value>,
    selected: BTreeSet<String>,
    groups: Option<BTreeMap<String, Group>>,
    image_generation: HashSet<String>,
}

// Untagged struct variants require JSON objects, unlike ordinary serde structs,
// which also accept positional arrays.
#[derive(Deserialize)]
#[serde(untagged)]
enum AgentSort {
    Object {
        #[serde(default, deserialize_with = "null_default")]
        groups: Vec<AgentSortGroup>,
    },
}

#[derive(Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum AgentSortGroup {
    Object {
        #[serde(default, deserialize_with = "null_default")]
        model_ids: Vec<String>,
    },
}

#[derive(Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum Group {
    Object {
        display_name: Option<String>,
        #[serde(default, deserialize_with = "null_default")]
        supported_thinking_levels: Vec<GroupMember>,
        // defaultThinkingSuffix does not override axo's ordinary reasoning default.
    },
}

#[derive(Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum GroupMember {
    Object {
        #[serde(default, deserialize_with = "null_default")]
        thinking_suffix: String,
    },
}

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    display_name: Option<String>,
    #[serde(flatten)]
    caps: Caps,
    #[serde(default)]
    supports_thinking: bool,
    model: Option<String>,
    thinking_level: Option<u64>,
    thinking_budget: Option<i64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Caps {
    max_tokens: u64,
    max_output_tokens: u64,
    #[serde(default)]
    supports_images: bool,
}

impl Caps {
    fn common(self, other: Self) -> Self {
        Self {
            max_tokens: self.max_tokens.min(other.max_tokens),
            max_output_tokens: self.max_output_tokens.min(other.max_output_tokens),
            supports_images: self.supports_images && other.supports_images,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Visibility {
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    is_internal: bool,
    api_provider: Option<ApiProvider>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ApiProvider {
    Number(u64),
    Name(String),
}

#[derive(Default)]
struct Skipped {
    malformed: usize,
    unknown_effort: usize,
    first_malformed: Option<&'static str>,
}

impl Roster {
    fn parse(raw: Value) -> Result<Self, Error> {
        let Value::Object(mut raw) = raw else {
            return Err(malformed("expected an object"));
        };
        let sorts: Vec<AgentSort> = field(&mut raw, "agentModelSorts")?
            .ok_or_else(|| malformed("missing agentModelSorts"))?;
        let selected: BTreeSet<_> = sorts
            .into_iter()
            .flat_map(|AgentSort::Object { groups }| groups)
            .flat_map(|AgentSortGroup::Object { model_ids }| model_ids)
            .collect();
        if selected.iter().any(|id| id.trim().is_empty()) {
            return Err(malformed("invalid agentModelSorts model ID"));
        }
        Ok(Self {
            rows: field(&mut raw, "models")?.ok_or_else(|| malformed("missing models"))?,
            selected,
            groups: field::<Option<_>>(&mut raw, "groupedModels")?.flatten(),
            image_generation: field::<Option<_>>(&mut raw, "imageGenerationModelIds")?
                .flatten()
                .unwrap_or_default(),
        })
    }

    fn normalize(self) -> Result<Vec<Model>, Error> {
        let has_group_metadata = self.groups.is_some();
        let empty = BTreeMap::new();
        let groups = self.groups.as_ref().unwrap_or(&empty);
        let mut claimed = HashSet::new();
        let mut models = Vec::new();
        let mut skipped = Skipped::default();
        for (
            key,
            Group::Object {
                display_name,
                supported_thinking_levels,
            },
        ) in groups
        {
            let compatible = self.chat_route(key);
            let expand = self.selected.contains(key);
            let mut variants = BTreeMap::new();
            let mut caps: Option<Caps> = None;
            if key.trim().is_empty() {
                return Err(malformed("invalid groupedModels key"));
            }
            for GroupMember::Object { thinking_suffix } in supported_thinking_levels {
                // The native join includes the hyphen even for the empty default suffix.
                let id = format!("{key}-{thinking_suffix}");
                // A declared member can't fall back to a standalone SKU, even with unknown effort.
                if !claimed.insert(id.clone()) {
                    return Err(malformed("duplicate groupedModels member"));
                }
                if !compatible || !(expand || self.selected.contains(&id)) {
                    continue;
                }
                let Some(row) = self.row(&id, &mut skipped) else {
                    continue;
                };
                let wire = row.variant(id);
                let Some(level) = thinking_suffix
                    .parse::<ThinkingLevel>()
                    .ok()
                    .or_else(|| wire.thinking_level.map(WireLevel::effort))
                else {
                    skipped.unknown_effort += 1;
                    continue;
                };
                if variants.insert(level, wire).is_some() {
                    return Err(malformed("ambiguous reasoning level in groupedModels"));
                }
                caps = Some(caps.map_or(row.caps, |common| common.common(row.caps)));
            }
            if let Some(caps) = caps {
                let levels = level_map(|level| variants.contains_key(&level));
                models.push(model(
                    key.clone(),
                    display_name.clone(),
                    caps,
                    true,
                    Some(levels),
                    WireProfile::Grouped { variants },
                )?);
            }
        }
        let grouped = models.len();
        for id in &self.selected {
            if !groups.contains_key(id)
                && !claimed.contains(id)
                && let Some(row) = self.row(id, &mut skipped)
            {
                models.push(row.standalone(id.clone())?);
            }
        }
        if models.is_empty() && (skipped.malformed > 0 || skipped.unknown_effort > 0) {
            let reason = skipped
                .first_malformed
                .unwrap_or("unknown grouped reasoning level");
            return Err(malformed(format_args!(
                "no usable chat models; {reason} (invalid rows={}, unrecognized group efforts={})",
                skipped.malformed, skipped.unknown_effort,
            )));
        }
        models.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        tracing::debug!(
            raw_rows = self.rows.len(),
            curated_ids = self.selected.len(),
            has_group_metadata,
            native_groups = groups.len(),
            grouped,
            chat_models = models.len(),
            invalid_rows = skipped.malformed,
            unrecognized_group_efforts = skipped.unknown_effort,
            "Antigravity chat catalog normalized"
        );
        Ok(models)
    }

    fn chat_route(&self, id: &str) -> bool {
        // These native task routes aren't chat, even when the server lists them in agentModelSorts
        // without internal flags. Match wire namespaces, not translated display names.
        !self.image_generation.contains(id)
            && !id.starts_with("tab_")
            && !["gemini-pro-orchestrator", "gemini-flash-worker-agy"]
                .into_iter()
                .any(|base| {
                    id == base
                        || id
                            .strip_prefix(base)
                            .is_some_and(|tail| tail.starts_with('-'))
                })
    }

    fn row(&self, id: &str, skipped: &mut Skipped) -> Option<Row> {
        if !self.chat_route(id) {
            return None;
        }
        match Row::chat(self.rows.get(id)?) {
            Ok(row) => row,
            Err(reason) => {
                skipped.malformed += 1;
                skipped.first_malformed.get_or_insert(reason);
                None
            }
        }
    }
}

fn field<T: DeserializeOwned>(
    raw: &mut Map<String, Value>,
    name: &'static str,
) -> Result<Option<T>, Error> {
    raw.remove(name)
        .map(|value| T::deserialize(value).map_err(|_| malformed(format_args!("invalid {name}"))))
        .transpose()
}

fn malformed(detail: impl std::fmt::Display) -> Error {
    // Only fixed field labels, reasons and counts belong in diagnostics, not serde errors or values.
    Error::Config(format!(
        "Antigravity returned a malformed model list ({detail})"
    ))
}

impl Row {
    fn chat(raw: &Value) -> Result<Option<Self>, &'static str> {
        if !raw.is_object() {
            return Err("invalid model row");
        }
        let visibility = Visibility::deserialize(raw).map_err(|_| "invalid model visibility")?;
        let api_internal = match visibility.api_provider {
            Some(ApiProvider::Number(1)) => true,
            Some(ApiProvider::Name(name)) => name == "API_PROVIDER_INTERNAL",
            _ => false,
        };
        if visibility.disabled || visibility.is_internal || api_internal {
            return Ok(None);
        }
        let row = Self::deserialize(raw).map_err(|_| "invalid model row")?;
        if row.caps.max_tokens == 0 || row.caps.max_output_tokens == 0 {
            return Err("zero model token limit");
        }
        if row.thinking_budget.is_some_and(|value| value < -1) {
            return Err("invalid model thinking budget");
        }
        Ok(Some(row))
    }

    fn variant(&self, id: String) -> WireVariant {
        WireVariant {
            id,
            model_enum: self.model.clone().filter(|value| !value.trim().is_empty()),
            thinking_level: self.thinking_level.and_then(WireLevel::from_roster),
            thinking_budget: self.thinking_budget,
            max_output_tokens: self.caps.max_output_tokens,
        }
    }

    fn standalone(self, id: String) -> Result<Model, Error> {
        let variant = self.variant(id.clone());
        let fixed_effort = variant.thinking_level.map(WireLevel::effort).or_else(|| {
            // A fixed positive budget (or -1 for the server default) is an on/off switch.
            variant
                .thinking_budget
                .filter(|&budget| budget != 0)
                .map(|_| ThinkingLevel::Medium)
        });
        let reasoning = fixed_effort.is_some()
            || (self.thinking_level.is_none()
                && variant.thinking_budget != Some(0)
                && self.supports_thinking);
        let levels = fixed_effort
            .map(|effort| level_map(|level| level == effort || level == ThinkingLevel::Off));
        model(
            id,
            self.display_name,
            self.caps,
            reasoning,
            levels,
            WireProfile::Single { variant },
        )
    }
}

fn level_map(supports: impl Fn(ThinkingLevel) -> bool) -> BTreeMap<ThinkingLevel, Option<String>> {
    ThinkingLevel::ALL
        .into_iter()
        .filter_map(|level| match (level, supports(level)) {
            // An absent Off key keeps it selectable and makes Google emit thinkingBudget: 0.
            (ThinkingLevel::Off, true) => None,
            (_, true) => Some((level, Some(level.as_str().to_owned()))),
            (_, false) => Some((level, None)),
        })
        .collect()
}

fn model(
    id: String,
    name: Option<String>,
    caps: Caps,
    reasoning: bool,
    thinking_level_map: Option<BTreeMap<ThinkingLevel, Option<String>>>,
    profile: WireProfile,
) -> Result<Model, Error> {
    let mut input = vec![InputKind::Text];
    if caps.supports_images {
        input.push(InputKind::Image);
    }
    Ok(Model {
        name: name
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| id.clone()),
        id,
        api: ApiKind::GoogleGenerativeAi,
        provider: PROVIDER.to_owned(),
        base_url: CLOUD_CODE_ORIGIN.to_owned(),
        cost: None,
        reasoning,
        thinking_level_map,
        input,
        service_tiers: BTreeMap::new(),
        context_window: caps.max_tokens,
        max_tokens: caps.max_output_tokens,
        provider_options: Some(serde_json::to_value(profile)?),
        compat: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use axo_ai::thinking::{clamp_level, supported_levels};
    use serde_json::json;

    use super::*;

    #[test]
    fn agent_curation_filters_incompatible_routes_not_task_membership_or_labels() {
        let menu = [
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-argon",
            "gemini-pro-orchestrator-neon",
            "gemini-flash-worker-agy",
            "gemini-flash-worker-agy-next",
            "tab_flash_lite_preview",
            "tab_jump_flash_lite_preview",
            "image",
            "internal-number",
            "internal-name",
            "internal-flag",
            "disabled",
            "agent-command-search",
        ];
        let chat = json!({"displayName": "Orchestrator (Neon)", "maxTokens": 20_000,
            "maxOutputTokens": 2_000, "supportsImages": true, "disabled": false,
            "isInternal": false, "apiProvider": 0});
        let mut rows: Map<_, _> = menu
            .into_iter()
            .map(|id| (id.into(), chat.clone()))
            .collect();
        rows.insert("task-only".into(), chat.clone());
        rows.insert("uncurated".into(), chat);
        rows["internal-number"]["apiProvider"] = json!(1);
        rows["internal-name"]["apiProvider"] = json!("API_PROVIDER_INTERNAL");
        rows["internal-flag"]["isInternal"] = json!(true);
        rows["disabled"]["disabled"] = json!(true);
        let models = parse_roster(json!({
            "models": rows,
            "agentModelSorts": [{"groups": [{"modelIds": &menu[..7]}]},
                                {"groups": [{"modelIds": &menu[7..]}]}],
            "imageGenerationModelIds": ["image"],
            "commandModelIds": ["agent-command-search", "task-only"],
            "webSearchModelIds": ["agent-command-search"],
        }))
        .unwrap();
        let [chat] = models.as_slice() else {
            panic!("expected one chat model")
        };
        assert_eq!(chat.id, "agent-command-search");
        assert_eq!(chat.name, "Orchestrator (Neon)");
        assert_eq!(chat.input, [InputKind::Text, InputKind::Image]);
        assert_eq!((chat.context_window, chat.max_tokens), (20_000, 2_000));
    }

    #[test]
    fn native_groups_route_only_to_declared_curated_actual_rows() {
        let models = parse_roster(json!({
            "models": {
                "family": {"maxTokens": 1000, "maxOutputTokens": 100},
                "family-low": {"maxTokens": 8000, "maxOutputTokens": 200, "supportsImages": true,
                    "thinkingLevel": 3},
                "family-xhigh": {"maxTokens": 9000, "maxOutputTokens": 400, "supportsImages": true,
                    "model": "MODEL_NATIVE", "thinkingLevel": 100, "thinkingBudget": -1},
                "family-route": {"maxTokens": 7000, "maxOutputTokens": 300, "thinkingLevel": 2},
                "family-odd": {"maxTokens": 1000, "maxOutputTokens": 100},
                "familyhigh": {"maxTokens": 1000, "maxOutputTokens": 100},
                "family-image": {"maxTokens": 1000, "maxOutputTokens": 100, "thinkingLevel": 3},
                "partial-low": {"maxTokens": 1000, "maxOutputTokens": 100},
                "partial-off": {"maxTokens": 9000, "maxOutputTokens": 400, "thinkingBudget": 0},
            },
            "agentModelSorts": [{"groups": [{"modelIds": ["family", "family-odd", "partial-off", "partial-high"]}]}],
            "imageGenerationModelIds": ["family-image"],
            "groupedModels": {
                "family": {"displayName": "Family", "defaultThinkingSuffix": "xhigh", "supportedThinkingLevels": [
                    {"thinkingSuffix": "low", "thinkingDisplayName": "Low"},
                    {"thinkingSuffix": "xhigh", "thinkingDisplayName": "native label"},
                    {"thinkingSuffix": "high", "thinkingDisplayName": "High"},
                    {"thinkingSuffix": "route", "thinkingDisplayName": "High"},
                    {"thinkingSuffix": "odd", "thinkingDisplayName": "High"},
                    {"thinkingSuffix": "image"},
                ]},
                "partial": {"supportedThinkingLevels": [
                    {"thinkingSuffix": "off"}, {"thinkingSuffix": "low"}, {"thinkingSuffix": "high"},
                ]},
            },
        }))
        .unwrap();
        let [family, partial] = models.as_slice() else {
            panic!("expected two grouped models")
        };
        assert_eq!((&*family.id, &*family.name), ("family", "Family"));
        assert_eq!(family.input, [InputKind::Text]);
        assert_eq!((family.context_window, family.max_tokens), (7000, 200));
        assert_eq!(
            family.thinking_level_map.as_ref().unwrap()[&ThinkingLevel::Off],
            None
        );
        assert_eq!(
            supported_levels(family),
            [
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::XHigh
            ]
        );
        assert_eq!(clamp_level(family, ThinkingLevel::Off), ThinkingLevel::Low);
        let WireProfile::Grouped { variants } =
            WireProfile::deserialize(family.provider_options.as_ref().unwrap()).unwrap()
        else {
            panic!("expected grouped wire profile")
        };
        assert_eq!(variants[&ThinkingLevel::Low].id, "family-low");
        assert!(matches!(
            variants[&ThinkingLevel::Low].thinking_level,
            Some(WireLevel::High)
        ));
        assert_eq!(variants[&ThinkingLevel::Medium].id, "family-route");
        let xhigh = &variants[&ThinkingLevel::XHigh];
        assert_eq!(xhigh.id, "family-xhigh");
        assert_eq!(xhigh.model_enum.as_deref(), Some("MODEL_NATIVE"));
        assert!(matches!(xhigh.thinking_level, Some(WireLevel::XHigh)));
        assert_eq!(
            (xhigh.thinking_budget, xhigh.max_output_tokens),
            (Some(-1), 400)
        );
        assert_eq!((&*partial.id, &*partial.name), ("partial", "partial"));
        assert_eq!(supported_levels(partial), [ThinkingLevel::Off]);
        assert!(
            !partial
                .thinking_level_map
                .as_ref()
                .unwrap()
                .contains_key(&ThinkingLevel::Off)
        );
        assert_eq!((partial.context_window, partial.max_tokens), (9000, 400));
    }

    #[test]
    fn missing_group_metadata_keeps_only_curated_standalone_rows() {
        let chat = json!({"maxTokens": 1000, "maxOutputTokens": 100, "thinkingLevel": 1});
        let raw = json!({
            "models": {"family-low": chat, "family-high": chat},
            "agentModelSorts": [{"groups": [{"modelIds": ["family", "family-low"]}]}],
        });
        let mut null = raw.clone();
        null["groupedModels"] = Value::Null;
        null["imageGenerationModelIds"] = Value::Null;
        for input in [raw, null] {
            let models = parse_roster(input).unwrap();
            let [low] = models.as_slice() else {
                panic!("expected one standalone model")
            };
            assert_eq!(low.id, "family-low");
            assert_eq!(
                supported_levels(low),
                [ThinkingLevel::Off, ThinkingLevel::Low]
            );
            assert!(matches!(
                WireProfile::deserialize(low.provider_options.as_ref().unwrap()).unwrap(),
                WireProfile::Single { variant } if variant.id == "family-low"
            ));
        }
    }

    #[test]
    fn protojson_defaults_still_require_an_exact_row_and_known_effort() {
        let low = json!({"maxTokens": 1000, "maxOutputTokens": 100, "thinkingLevel": 1});
        let unknown = json!({"maxTokens": 1000, "maxOutputTokens": 100});
        let models = parse_roster(json!({
            "models": {"with-missing-": low, "with-null-": low, "with-empty-": low, "unknown-": unknown},
            "agentModelSorts": [{}, {"groups": null}, {"groups": [{}, {"modelIds": null},
                {"modelIds": ["with-missing", "with-null", "with-empty", "no-row", "unknown-", "no-levels", "null-levels"]}]}],
            "groupedModels": {
                "with-missing": {"supportedThinkingLevels": [{}]},
                "with-null": {"supportedThinkingLevels": [{"thinkingSuffix": null}]},
                "with-empty": {"supportedThinkingLevels": [{"thinkingSuffix": ""}]},
                "no-row": {"supportedThinkingLevels": [{}]},
                "unknown": {"supportedThinkingLevels": [{}]},
                "no-levels": {},
                "null-levels": {"supportedThinkingLevels": null},
            },
        }))
        .unwrap();
        assert_eq!(models.len(), 3);
        for (model, group) in models
            .iter()
            .zip(["with-empty", "with-missing", "with-null"])
        {
            assert_eq!(model.id, group);
            let profile = WireProfile::from_model(model).unwrap();
            assert_eq!(
                profile.select(ThinkingLevel::Low).unwrap().id,
                format!("{group}-")
            );
        }
    }

    #[test]
    fn malformed_catalog_is_not_an_empty_menu_and_does_not_reflect_payload_values() {
        let sorts = json!([{"groups": [{"modelIds": ["CANARY_GROUP", "CANARY_ROW"]}]}]);
        let row = json!({"maxTokens": 1000, "maxOutputTokens": 100, "thinkingLevel": 1});
        for (raw, reason) in [
            (json!({"models": {}}), "missing agentModelSorts"),
            (
                json!({"models": {}, "agentModelSorts": null}),
                "invalid agentModelSorts",
            ),
            (
                json!({"models": {}, "agentModelSorts": [[]]}),
                "invalid agentModelSorts",
            ),
            (
                json!({"models": {}, "agentModelSorts": [{"groups": [[]]}]}),
                "invalid agentModelSorts",
            ),
            (
                json!({"models": {}, "agentModelSorts": [{"groups": [{"modelIds": ["CANARY_ID", null]}]}]}),
                "invalid agentModelSorts",
            ),
            (
                json!({"models": ["CANARY_ID"], "agentModelSorts": sorts}),
                "invalid models",
            ),
            (
                json!({"models": {}, "agentModelSorts": sorts,
                "groupedModels": {"CANARY_GROUP": {"supportedThinkingLevels": "CANARY_LEVELS"}}}),
                "invalid groupedModels",
            ),
            (
                json!({"models": {}, "agentModelSorts": sorts,
                "groupedModels": {"CANARY_GROUP": []}}),
                "invalid groupedModels",
            ),
            (
                json!({"models": {}, "agentModelSorts": sorts,
                "groupedModels": {"CANARY_GROUP": {"supportedThinkingLevels": [[]]}}}),
                "invalid groupedModels",
            ),
            (
                json!({"models": {"CANARY_GROUP-low": row, "CANARY_GROUP-route": row}, "agentModelSorts": sorts,
                "groupedModels": {"CANARY_GROUP": {"supportedThinkingLevels": [
                    {"thinkingSuffix": "low"}, {"thinkingSuffix": "route"},
                ]}}}),
                "ambiguous reasoning level in groupedModels",
            ),
            (
                json!({"models": {"CANARY_ROW": {"thinkingLevel": "CANARY_LEVEL"}}, "agentModelSorts": sorts}),
                "invalid model row (invalid rows=1",
            ),
        ] {
            let error = parse_roster(raw).unwrap_err().to_string();
            assert!(
                error.contains(reason) && !error.contains("CANARY_"),
                "{error}"
            );
        }
        assert!(
            parse_roster(json!({"models": {"unselected": null}, "agentModelSorts": []}))
                .unwrap()
                .is_empty()
        );
        assert!(
            parse_roster(
                json!({"models": {"CANARY_ROW": {"disabled": true}}, "agentModelSorts": sorts})
            )
            .unwrap()
            .is_empty()
        );
    }
}
