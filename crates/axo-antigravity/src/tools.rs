//! Convert Gemini's JSON Schema declarations to the Cloud Code `parameters` shape.
//! Do not copy OMP's lossy schema fallback: a failed encoding names the tool instead.

use axo_ai::Error;
use serde_json::{Map, Value, json};

pub(crate) fn prepare(body: &mut Map<String, Value>) -> Result<(), Error> {
    if body
        .get("toolConfig")
        .and_then(|config| config.pointer("/functionCallingConfig/mode"))
        .and_then(Value::as_str)
        == Some("NONE")
    {
        body.remove("tools");
        return Ok(());
    }
    let Some(tools) = body.get_mut("tools") else {
        return Ok(());
    };
    let invalid = || Error::Config("Invalid Google adapter tool list for Antigravity".into());
    let mut declared = false;
    for tool in tools.as_array_mut().ok_or_else(invalid)? {
        let declarations = tool
            .get_mut("functionDeclarations")
            .and_then(Value::as_array_mut)
            .ok_or_else(invalid)?;
        for declaration in declarations {
            let declaration = declaration.as_object_mut().ok_or_else(invalid)?;
            let parameters = declaration
                .remove("parametersJsonSchema")
                .ok_or_else(|| "missing parametersJsonSchema".to_owned())
                .and_then(normalize)
                .map_err(|reason| {
                    let name = declaration
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("<unnamed>");
                    Error::Config(format!("Antigravity cannot encode tool {name}: {reason}"))
                })?;
            declaration.insert("parameters".into(), parameters);
            declared = true;
        }
    }
    if declared {
        let config = body
            .entry("toolConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        let calling = config
            .entry("functionCallingConfig")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        calling.entry("mode").or_insert_with(|| json!("VALIDATED"));
    }
    Ok(())
}

/// The Google adapter has matched and ordered parallel tool results already. Drop
/// only the IDs, leaving each signature on its original part.
pub(crate) fn strip_call_ids(contents: &mut [Value]) -> Result<(), Error> {
    for turn in contents {
        let parts = turn
            .get_mut("parts")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                Error::Config("Invalid Google adapter request for Antigravity".into())
            })?;
        for part in parts {
            for key in ["functionCall", "functionResponse"] {
                if let Some(call) = part.get_mut(key).and_then(Value::as_object_mut) {
                    call.remove("id");
                }
            }
        }
    }
    Ok(())
}

/// Cloud Code uses the Google `Schema` shape under `parameters`. Keep union branches
/// and validation keywords that have direct equivalents; never replace a union with
/// just its first branch. The undocumented Cloud Code routes may support less than
/// the published Schema type; actual acceptance is not implied by successful encoding.
fn normalize(schema: Value) -> Result<Value, String> {
    let mut fields = match schema {
        Value::Object(fields) => fields,
        // `true` is the unconstrained schema. There is no faithful way to encode `false`.
        Value::Bool(true) => return Ok(json!({})),
        _ => return Err("expected a supported schema object".into()),
    };
    // Dialect and annotations are not validation rules. Never erase a schema ID,
    // a reference or a constraint from an unsupported vocabulary.
    for annotation in [
        "$schema",
        "$comment",
        "examples",
        "deprecated",
        "readOnly",
        "writeOnly",
    ] {
        fields.remove(annotation);
    }
    if let Some(Value::Array(types)) = fields.get("type") {
        let [first, second] = types.as_slice() else {
            return Err("only nullable two-type arrays are supported".into());
        };
        let (kind, optional) = if first == "null" {
            (second, first)
        } else {
            (first, second)
        };
        if optional != "null"
            || kind == "null"
            || fields.contains_key("nullable")
            || fields.contains_key("enum")
        {
            return Err("type union cannot be represented as nullable".into());
        }
        let kind = kind.clone();
        fields.insert("type".into(), kind);
        fields.insert("nullable".into(), json!(true));
    }
    for (key, value) in &mut fields {
        let invalid = || format!("unsupported or invalid schema keyword {key}");
        match key.as_str() {
            "properties" => {
                for property in value.as_object_mut().ok_or_else(invalid)?.values_mut() {
                    *property = normalize(property.take())?;
                }
            }
            "items" => *value = normalize(value.take())?,
            // additionalProperties is a protobuf Value carrying the JSON Schema,
            // not a nested Google Schema proto. Validate the supported subset but
            // preserve its original JSON Schema spelling and booleans.
            "additionalProperties" => {
                if !value.is_boolean() {
                    normalize(value.clone())?;
                }
            }
            "anyOf" => {
                for variant in value
                    .as_array_mut()
                    .filter(|a| !a.is_empty())
                    .ok_or_else(invalid)?
                {
                    *variant = normalize(variant.take())?;
                }
            }
            "type"
                if value.as_str().is_some_and(|kind| {
                    matches!(
                        kind,
                        "object" | "array" | "string" | "integer" | "number" | "boolean" | "null"
                    )
                }) => {}
            "title" | "description" | "format" | "pattern" if value.is_string() => {}
            "enum" | "required" | "propertyOrdering"
                if value
                    .as_array()
                    .is_some_and(|values| values.iter().all(Value::is_string)) => {}
            "nullable" if value.is_boolean() => {}
            "minItems" | "maxItems" | "minLength" | "maxLength" | "minProperties"
            | "maxProperties"
                if value.as_u64().is_some() => {}
            "minimum" | "maximum" if value.is_number() => {}
            "default" | "example" => {}
            _ => return Err(invalid()),
        }
    }
    if fields.get("type") == Some(&json!("object")) {
        fields.entry("properties").or_insert_with(|| json!({}));
    }
    Ok(Value::Object(fields))
}
