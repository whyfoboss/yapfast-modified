//! Discord guild membership verification (rules screening / application form).
//!
//! Covers `GET /guilds/{guild_id}/member-verification` and
//! `PUT /guilds/{guild_id}/requests/@me`.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

/// A server's membership verification form from
/// `GET /guilds/{guild_id}/member-verification`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Form {
    pub version: String,
    pub description: Option<String>,
    pub fields: Vec<Field>,
}

/// One question or rule block in a [`Form`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub kind: FieldKind,
    /// Original JSON object from Discord so `PUT /guilds/{id}/requests/@me`
    /// preserves every server-defined property when adding `"response"`.
    pub raw_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Terms {
        label: String,
        values: Vec<String>,
        required: bool,
        response: bool,
    },
    TextInput {
        label: String,
        required: bool,
        response: String,
    },
    Paragraph {
        label: String,
        required: bool,
        response: String,
    },
    MultipleChoice {
        label: String,
        choices: Vec<String>,
        required: bool,
        response: Option<usize>,
    },
    Unsupported {
        field_type: String,
        label: String,
    },
}

/// Outcome of `PUT /guilds/{guild_id}/requests/@me`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Accepted immediately; the member is no longer pending.
    Approved,
    /// Submitted for moderator review; the member remains pending until approved.
    Submitted,
}

impl Form {
    /// Parses a `GET /guilds/{guild_id}/member-verification` JSON payload.
    pub fn of(value: &Value) -> Result<Self> {
        let version = value["version"]
            .as_str()
            .filter(|v| !v.is_empty())
            .context("Discord returned a verification form without a version.")?
            .to_owned();
        let description = value["description"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let fields = value["form_fields"]
            .as_array()
            .into_iter()
            .flatten()
            .map(Field::of)
            .collect();
        Ok(Self {
            version,
            description,
            fields,
        })
    }

    /// Whether any field uses a Discord `field_type` that Yapfast does not
    /// render natively.
    pub fn has_unsupported(&self) -> bool {
        self.fields
            .iter()
            .any(|field| matches!(field.kind, FieldKind::Unsupported { .. }))
    }

    /// Whether every required field has a valid answer and every field is supported.
    pub fn can_submit(&self) -> bool {
        !self.fields.is_empty()
            && !self.has_unsupported()
            && self.fields.iter().all(Field::is_complete)
    }

    /// Builds the `PUT /guilds/{guild_id}/requests/@me` JSON body, preserving
    /// original field definitions and attaching each field's `"response"`.
    pub fn submit_body(&self) -> Value {
        let fields: Vec<Value> = self.fields.iter().map(Field::to_submit_value).collect();
        json!({
            "version": self.version,
            "form_fields": fields,
        })
    }
}

impl Field {
    fn of(value: &Value) -> Self {
        let field_type = value["field_type"].as_str().unwrap_or_default();
        let label = value["label"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let string_list = |key: &str| {
            value[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let kind = match field_type {
            "TERMS" => FieldKind::Terms {
                label,
                values: string_list("values"),
                required: value["required"].as_bool().unwrap_or(true),
                response: value["response"].as_bool().unwrap_or(false),
            },
            "TEXT_INPUT" => FieldKind::TextInput {
                label,
                required: value["required"].as_bool().unwrap_or(false),
                response: value["response"].as_str().unwrap_or_default().to_owned(),
            },
            "PARAGRAPH" => FieldKind::Paragraph {
                label,
                required: value["required"].as_bool().unwrap_or(false),
                response: value["response"].as_str().unwrap_or_default().to_owned(),
            },
            "MULTIPLE_CHOICE" => {
                let choices = if value["choices"].is_array() {
                    string_list("choices")
                } else {
                    string_list("values")
                };
                let response = value["response"]
                    .as_u64()
                    .and_then(|idx| usize::try_from(idx).ok())
                    .filter(|&idx| idx < choices.len());
                FieldKind::MultipleChoice {
                    label,
                    choices,
                    required: value["required"].as_bool().unwrap_or(false),
                    response,
                }
            }
            other => FieldKind::Unsupported {
                field_type: other.to_owned(),
                label,
            },
        };
        Self {
            kind,
            raw_json: value.to_string(),
        }
    }

    pub fn is_complete(&self) -> bool {
        match &self.kind {
            FieldKind::Terms {
                required, response, ..
            } => !required || *response,
            FieldKind::TextInput {
                required, response, ..
            }
            | FieldKind::Paragraph {
                required, response, ..
            } => !required || !response.trim().is_empty(),
            FieldKind::MultipleChoice {
                required,
                choices,
                response,
                ..
            } => !required || response.is_some_and(|idx| idx < choices.len()),
            FieldKind::Unsupported { .. } => false,
        }
    }

    fn to_submit_value(&self) -> Value {
        let mut obj = serde_json::from_str::<Value>(&self.raw_json)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_else(|| self.fallback_object());
        match &self.kind {
            FieldKind::Terms { response, .. } => {
                obj.insert("response".into(), Value::Bool(*response));
            }
            FieldKind::TextInput { response, .. } | FieldKind::Paragraph { response, .. } => {
                obj.insert("response".into(), Value::String(response.clone()));
            }
            FieldKind::MultipleChoice {
                response: Some(idx),
                ..
            } => {
                obj.insert("response".into(), Value::from(*idx));
            }
            FieldKind::MultipleChoice { response: None, .. } => {
                obj.remove("response");
            }
            FieldKind::Unsupported { .. } => {}
        }
        Value::Object(obj)
    }

    fn fallback_object(&self) -> Map<String, Value> {
        let mut map = Map::new();
        match &self.kind {
            FieldKind::Terms {
                label,
                values,
                required,
                ..
            } => {
                map.insert("field_type".into(), json!("TERMS"));
                map.insert("label".into(), json!(label));
                map.insert("values".into(), json!(values));
                map.insert("required".into(), json!(required));
            }
            FieldKind::TextInput {
                label, required, ..
            } => {
                map.insert("field_type".into(), json!("TEXT_INPUT"));
                map.insert("label".into(), json!(label));
                map.insert("required".into(), json!(required));
            }
            FieldKind::Paragraph {
                label, required, ..
            } => {
                map.insert("field_type".into(), json!("PARAGRAPH"));
                map.insert("label".into(), json!(label));
                map.insert("required".into(), json!(required));
            }
            FieldKind::MultipleChoice {
                label,
                choices,
                required,
                ..
            } => {
                map.insert("field_type".into(), json!("MULTIPLE_CHOICE"));
                map.insert("label".into(), json!(label));
                map.insert("choices".into(), json!(choices));
                map.insert("required".into(), json!(required));
            }
            FieldKind::Unsupported { field_type, label } => {
                map.insert("field_type".into(), json!(field_type));
                map.insert("label".into(), json!(label));
            }
        }
        map
    }
}

impl Status {
    pub fn of(value: &Value) -> Self {
        match value["application_status"].as_str() {
            Some("SUBMITTED" | "STARTED") => Self::Submitted,
            _ => Self::Approved,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_supported_fields_validates_and_preserves_keys_on_submit() {
        let payload = json!({
            "version": "2025-05-01T00:00:00.000000+00:00",
            "description": "Welcome to Builders!",
            "form_fields": [
                {
                    "field_type": "TERMS",
                    "label": "Read and agree to the server rules",
                    "values": ["Be kind", "No spam"],
                    "required": true,
                    "automations": null
                },
                {
                    "field_type": "TEXT_INPUT",
                    "label": "Your nickname",
                    "required": true
                },
                {
                    "field_type": "PARAGRAPH",
                    "label": "About yourself",
                    "required": false
                },
                {
                    "field_type": "MULTIPLE_CHOICE",
                    "label": "How did you find us?",
                    "choices": ["Friend", "Search"],
                    "required": true
                }
            ]
        });

        let mut form = Form::of(&payload).unwrap();
        assert_eq!(form.version, "2025-05-01T00:00:00.000000+00:00");
        assert_eq!(form.description.as_deref(), Some("Welcome to Builders!"));
        assert_eq!(form.fields.len(), 4);
        assert!(!form.has_unsupported());
        assert!(!form.can_submit(), "required fields are not yet answered");

        if let FieldKind::Terms { response, .. } = &mut form.fields[0].kind {
            *response = true;
        }
        assert!(!form.can_submit(), "text input & choice still missing");

        if let FieldKind::TextInput { response, .. } = &mut form.fields[1].kind {
            *response = "Alice".into();
        }
        if let FieldKind::Paragraph { response, .. } = &mut form.fields[2].kind {
            *response = "Hello everyone".into();
        }
        if let FieldKind::MultipleChoice { response, .. } = &mut form.fields[3].kind {
            *response = Some(1);
        }
        assert!(form.can_submit());

        let body = form.submit_body();
        assert_eq!(body["version"], "2025-05-01T00:00:00.000000+00:00");
        assert_eq!(body["form_fields"][0]["response"], true);
        assert_eq!(
            body["form_fields"][0]["values"],
            json!(["Be kind", "No spam"])
        );
        assert!(body["form_fields"][0].get("automations").is_some());
        assert_eq!(body["form_fields"][1]["response"], "Alice");
        assert_eq!(body["form_fields"][2]["response"], "Hello everyone");
        assert_eq!(body["form_fields"][3]["response"], 1);
        assert_eq!(
            body["form_fields"][3]["choices"],
            json!(["Friend", "Search"])
        );
    }

    #[test]
    fn flags_unknown_field_types_as_unsupported_and_blocks_submit() {
        let payload = json!({
            "version": "2025-05-01T00:00:00+00:00",
            "form_fields": [
                {
                    "field_type": "VERIFICATION",
                    "label": "Phone verification",
                    "required": true
                }
            ]
        });
        let form = Form::of(&payload).unwrap();
        assert!(form.has_unsupported());
        assert!(!form.can_submit());
        assert!(matches!(
            &form.fields[0].kind,
            FieldKind::Unsupported { field_type, .. } if field_type == "VERIFICATION"
        ));
    }

    #[test]
    fn parses_application_status_approved_and_submitted() {
        assert_eq!(
            Status::of(&json!({"application_status": "APPROVED"})),
            Status::Approved
        );
        assert_eq!(
            Status::of(&json!({"application_status": "SUBMITTED"})),
            Status::Submitted
        );
    }
}
