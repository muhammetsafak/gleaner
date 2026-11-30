//! Structured output: preparing a request's JSON Schema, pulling a JSON document out of
//! model text, and validating it.
//!
//! Model output is untrusted. A document that does not satisfy the schema is an error, not
//! something to repair.

use jsonschema::Validator;
use serde_json::{Map, Value};

use crate::provider::{AiError, Request};

/// How many candidate start positions `extract_json` tries before giving up.
const MAX_EXTRACT_ATTEMPTS: usize = 64;

/// How many violations are listed in an error message.
const MAX_REPORTED_VIOLATIONS: usize = 3;

/// What an adapter received from its backend.
pub enum Output {
    /// Free text; when a schema is set a JSON document is extracted from it.
    Text(String),
    /// A document the backend already delivered as JSON (for example a tool-use input).
    Json(Value),
}

/// A request that passed the pre-flight checks, with its schema compiled.
pub struct Prepared {
    validator: Option<Validator>,
}

/// Checks `request` before any call is made: non-empty prompt, a token budget, and a schema
/// that compiles. A broken request must not cost a network call or a process spawn.
pub fn prepare(request: &Request) -> Result<Prepared, AiError> {
    if request.prompt.trim().is_empty() {
        return Err(AiError::InvalidRequest("the prompt is empty".into()));
    }
    if request.max_tokens == 0 {
        return Err(AiError::InvalidRequest(
            "max_tokens must be positive".into(),
        ));
    }
    let validator = match &request.schema {
        None => None,
        Some(schema) => Some(
            jsonschema::validator_for(schema)
                .map_err(|error| AiError::InvalidSchema(error.to_string()))?,
        ),
    };
    Ok(Prepared { validator })
}

impl Prepared {
    pub fn has_schema(&self) -> bool {
        self.validator.is_some()
    }

    /// Turns backend output into `(text, json)`. `json` is `Some` exactly when a schema was
    /// requested, and then it has been validated.
    pub fn finish(&self, output: Output) -> Result<(String, Option<Value>), AiError> {
        let Some(validator) = &self.validator else {
            let text = match output {
                Output::Text(text) => text,
                Output::Json(value) => value.to_string(),
            };
            return Ok((text, None));
        };
        let (text, value) = match output {
            Output::Text(text) => {
                let value = extract_json(&text)?;
                (text, value)
            }
            Output::Json(value) => (value.to_string(), value),
        };
        check(validator, &value)?;
        Ok((text, Some(value)))
    }
}

/// Validates `value`, reporting JSON pointers only (never the offending values, which may
/// quote private content).
fn check(validator: &Validator, value: &Value) -> Result<(), AiError> {
    let mut errors = validator.iter_errors(value);
    let mut reported = Vec::new();
    let mut total = 0usize;
    for error in errors.by_ref() {
        total += 1;
        if reported.len() < MAX_REPORTED_VIOLATIONS {
            let at = error.instance_path().as_str().to_owned();
            let at = if at.is_empty() {
                "(root)".to_owned()
            } else {
                at
            };
            reported.push(format!("{at} violates {}", error.schema_path().as_str()));
        }
    }
    if total == 0 {
        return Ok(());
    }
    let more = total - reported.len();
    let mut message = reported.join("; ");
    if more > 0 {
        message.push_str(&format!("; and {more} more"));
    }
    Err(AiError::SchemaViolation(message))
}

/// Finds the JSON object or array in model output.
///
/// Accepts a bare document, a document inside a Markdown code fence, or a document
/// surrounded by prose. Scalars are not accepted: a number in a sentence is not an answer.
pub fn extract_json(text: &str) -> Result<Value, AiError> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && (value.is_object() || value.is_array())
    {
        return Ok(value);
    }

    let mut attempts = 0;
    for (index, ch) in trimmed.char_indices() {
        if ch != '{' && ch != '[' {
            continue;
        }
        attempts += 1;
        if attempts > MAX_EXTRACT_ATTEMPTS {
            break;
        }
        let mut stream = serde_json::Deserializer::from_str(&trimmed[index..]).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next()
            && (value.is_object() || value.is_array())
        {
            return Ok(value);
        }
    }
    Err(AiError::OutputNotJson(
        "no JSON object or array found in the output".into(),
    ))
}

/// Builds a small document that satisfies `schema`, as far as the common keywords go
/// (`enum`, `const`, `type`, `required`, `properties`, `items`, `minimum`, `minItems`,
/// `minLength`, `anyOf`/`oneOf`). `FakeProvider` uses it when no response is scripted.
pub fn sample_value(schema: &Value) -> Value {
    let Some(object) = schema.as_object() else {
        return Value::Null;
    };
    if let Some(constant) = object.get("const") {
        return constant.clone();
    }
    if let Some(first) = object
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|options| options.first())
    {
        return first.clone();
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(first) = object
            .get(key)
            .and_then(Value::as_array)
            .and_then(|options| options.first())
        {
            return sample_value(first);
        }
    }
    let type_name = match object.get("type") {
        Some(Value::String(name)) => Some(name.as_str()),
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .find(|name| *name != "null")
            .or(Some("null")),
        _ => None,
    };
    match type_name {
        Some("object") => sample_object(object),
        Some("array") => {
            let count = object.get("minItems").and_then(Value::as_u64).unwrap_or(0) as usize;
            let item = object.get("items").map(sample_value).unwrap_or(Value::Null);
            Value::Array(vec![item; count])
        }
        Some("string") => {
            let min = object.get("minLength").and_then(Value::as_u64).unwrap_or(0) as usize;
            Value::String(format!("{:x<width$}", "fake", width = min.max(4)))
        }
        Some("integer") => {
            let min = object.get("minimum").and_then(Value::as_i64).unwrap_or(0);
            Value::from(min.max(0))
        }
        Some("number") => {
            let min = object.get("minimum").and_then(Value::as_f64).unwrap_or(0.0);
            serde_json::Number::from_f64(min).map_or(Value::Null, Value::Number)
        }
        Some("boolean") => Value::Bool(false),
        Some("null") => Value::Null,
        _ if object.contains_key("properties") => sample_object(object),
        _ => Value::Null,
    }
}

fn sample_object(schema: &Map<String, Value>) -> Value {
    let properties = schema.get("properties").and_then(Value::as_object);
    let mut out = Map::new();
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            let sample = properties
                .and_then(|props| props.get(name))
                .map(sample_value)
                .unwrap_or(Value::Null);
            out.insert(name.to_owned(), sample);
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::task::Task;

    fn request(schema: Value) -> Request {
        Request::new(Task::MailClassify, "classify this").with_schema(schema)
    }

    fn classify_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "priority": {"enum": ["high", "normal", "low"]},
                "score": {"type": "integer", "minimum": 0, "maximum": 10}
            },
            "required": ["priority", "score"],
            "additionalProperties": false
        })
    }

    #[test]
    fn extracts_bare_fenced_and_embedded_documents() {
        let expected = json!({"a": 1});
        for text in [
            r#"{"a": 1}"#,
            "```json\n{\"a\": 1}\n```",
            "Sure! Here is the result: {\"a\": 1} Hope that helps.",
            "Note {braces} first.\n{\"a\": 1}",
        ] {
            assert_eq!(extract_json(text).unwrap(), expected, "{text}");
        }
        assert_eq!(extract_json("[1, 2]").unwrap(), json!([1, 2]));
    }

    #[test]
    fn rejects_text_without_a_document() {
        for text in ["", "no json here", "42", "\"just a string\"", "{ truncated"] {
            assert!(
                matches!(extract_json(text), Err(AiError::OutputNotJson(_))),
                "{text}"
            );
        }
    }

    #[test]
    fn accepts_conforming_output() {
        let prepared = prepare(&request(classify_schema())).unwrap();
        let (text, json) = prepared
            .finish(Output::Text(r#"{"priority":"high","score":7}"#.into()))
            .unwrap();
        assert_eq!(json.unwrap(), json!({"priority": "high", "score": 7}));
        assert!(text.contains("high"));
    }

    #[test]
    fn rejects_non_conforming_output_without_echoing_values() {
        let prepared = prepare(&request(classify_schema())).unwrap();
        let secret = "ultra-secret-mail-content";
        let output = format!(r#"{{"priority":"{secret}","score":70,"extra":true}}"#);
        let error = prepared.finish(Output::Text(output)).unwrap_err();
        assert!(matches!(error, AiError::SchemaViolation(_)));
        let message = error.to_string();
        assert!(!message.contains(secret), "{message}");
        assert!(message.contains("/priority"), "{message}");
    }

    #[test]
    fn missing_required_field_is_reported_at_the_root() {
        let prepared = prepare(&request(classify_schema())).unwrap();
        let error = prepared
            .finish(Output::Json(json!({"priority": "low"})))
            .unwrap_err();
        assert!(error.to_string().contains("(root)"), "{error}");
    }

    #[test]
    fn without_a_schema_text_passes_through() {
        let prepared = prepare(&Request::new(Task::Digest, "summarize")).unwrap();
        assert!(!prepared.has_schema());
        let (text, json) = prepared
            .finish(Output::Text("plain answer".into()))
            .unwrap();
        assert_eq!(text, "plain answer");
        assert!(json.is_none());
    }

    #[test]
    fn invalid_requests_fail_before_any_call() {
        assert!(matches!(
            prepare(&Request::new(Task::Digest, "   ")),
            Err(AiError::InvalidRequest(_))
        ));
        assert!(matches!(
            prepare(&Request::new(Task::Digest, "x").with_max_tokens(0)),
            Err(AiError::InvalidRequest(_))
        ));
        assert!(matches!(
            prepare(&request(json!({"type": "not-a-type"}))),
            Err(AiError::InvalidSchema(_))
        ));
    }

    #[test]
    fn sample_value_satisfies_the_schema() {
        let schemas = [
            classify_schema(),
            json!({"type": "array", "minItems": 2, "items": {"type": "string", "minLength": 6}}),
            json!({"type": "object", "required": ["a"], "properties": {
                "a": {"type": "object", "required": ["b"], "properties": {"b": {"type": "boolean"}}}
            }}),
            json!({"type": "number", "minimum": 2.5}),
            json!({"anyOf": [{"type": "string"}, {"type": "integer"}]}),
        ];
        for schema in schemas {
            let sample = sample_value(&schema);
            let prepared = prepare(&request(schema.clone())).unwrap();
            prepared
                .finish(Output::Json(sample.clone()))
                .unwrap_or_else(|error| panic!("{schema} / {sample}: {error}"));
        }
    }
}
