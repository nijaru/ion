use jsonschema::error::{TypeKind, ValidationError, ValidationErrorKind};
use serde_json::Value;

use crate::ToolError;

pub(super) fn invalid_args(schema: &Value, err: ValidationError<'_>) -> ToolError {
    let path = err.instance_path().to_string();
    let want = match err.kind() {
        ValidationErrorKind::Type {
            kind: TypeKind::Single(kind),
        } => format!("expected {kind}"),
        ValidationErrorKind::Type {
            kind: TypeKind::Multiple(kinds),
        } => {
            let kinds: Vec<_> = kinds.iter().map(|kind| kind.to_string()).collect();
            format!("expected {}", kinds.join(" or "))
        }
        ValidationErrorKind::Required { .. } | ValidationErrorKind::AdditionalProperties { .. } => {
            field_error(schema, &err)
        }
        ValidationErrorKind::MinItems { limit } => format!("minimum item count: {limit}"),
        ValidationErrorKind::MaxItems { limit } => format!("maximum item count: {limit}"),
        ValidationErrorKind::ExclusiveMinimum { limit } => {
            format!("must be greater than {limit}")
        }
        ValidationErrorKind::ExclusiveMaximum { limit } => {
            format!("must be less than {limit}")
        }
        ValidationErrorKind::Minimum { limit } => format!("must be at least {limit}"),
        ValidationErrorKind::Maximum { limit } => format!("must be at most {limit}"),
        ValidationErrorKind::MinLength { limit } => format!("minimum length: {limit}"),
        ValidationErrorKind::MaxLength { limit } => format!("maximum length: {limit}"),
        kind => format!("failed validation ({})", kind.keyword()),
    };
    ToolError::InvalidArgs(if path.is_empty() {
        format!("{want:.160}")
    } else {
        format!("{path:.160}: {want:.160}")
    })
}

// Report sibling mistakes only at the failing object. Collecting all validator
// errors would walk every element in a potentially large batch of edits.
fn field_error(schema: &Value, err: &ValidationError<'_>) -> String {
    let local = err
        .schema_path()
        .as_str()
        .rsplit_once('/')
        .and_then(|(parent, _)| schema.pointer(parent))
        .unwrap_or(&Value::Null);
    let object = err.instance();
    let missing = local["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|key| object.get(*key).is_none());
    let missing = field_names(missing);

    // Don't infer unknown fields in open or pattern-based extension schemas.
    let closed = local["additionalProperties"] == false && local.get("patternProperties").is_none();
    let props = &local["properties"];
    let extra = match err.kind() {
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            field_names(unexpected.iter().map(String::as_str))
        }
        _ if closed => field_names(
            object
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys())
                .map(String::as_str)
                .filter(|key| props.get(*key).is_none()),
        ),
        _ => None,
    };
    match (missing, extra) {
        (Some(required), Some(unknown)) => {
            format!("Missing required: {required}. Unknown: {unknown}")
        }
        (Some(required), None) => format!("Missing required: {required}"),
        (None, Some(unknown)) => {
            let mut msg = format!("Unknown argument {unknown}");
            if closed
                && let Some(props) = props.as_object().filter(|p| p.len() <= 8)
                && let Some(names) = field_names(props.keys().map(String::as_str))
            {
                msg.push_str(&format!(". Accepted: {names}"));
            }
            msg
        }
        // A referenced schema may not be addressable in the original document.
        (None, None) => match err.kind() {
            ValidationErrorKind::Required { property } => format!("missing property {property}"),
            _ => "Unknown argument".into(),
        },
    }
}

fn field_names<'a>(mut keys: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut names = Vec::new();
    for key in keys.by_ref().take(8) {
        let end = key.floor_char_boundary(40);
        names.push(if end == key.len() {
            format!("{key:?}")
        } else {
            format!("{:?}…", &key[..end])
        });
    }
    if keys.next().is_some() {
        names.push("…".into());
    }
    (!names.is_empty()).then(|| names.join(", "))
}

#[test]
fn field_hints_use_the_failing_schema_and_never_echo_values() {
    use super::ToolCatalog;
    use crate::Tool;
    use ion_ai::ToolSpec;
    use serde_json::json;
    use std::sync::Arc;
    let spec = ToolSpec {
        name: "batch".into(),
        description: String::new(),
        schema: json!({
            "type":"object", "required":["a/b"],
            "patternProperties":{"^extra_":{"type":"string"}},
            "properties":{"a/b":{"type":"array","minItems":1,"items":{
                "type":"object","properties":{"name":{"type":"string"},"count":{"type":"integer","exclusiveMinimum":0}},
                "required":["name"],"additionalProperties":false
            }}},
            "additionalProperties":false
        }),
    };
    let tool = crate::fn_tool(spec, |_: Value, _| async {
        Ok(crate::ToolOutput::default())
    });
    let tools = ToolCatalog::new([Arc::new(tool) as Arc<dyn Tool>]).unwrap();
    let error = |value: Value| {
        let Err(ToolError::InvalidArgs(msg)) = tools.validate("batch", &value) else {
            panic!("expected invalid arguments")
        };
        assert!(!msg.contains("private-value"));
        msg
    };
    assert_eq!(
        error(json!({"extra_tag":"private-value"})),
        r#"Missing required: "a/b""#
    );
    assert_eq!(
        error(json!({"a/b":[{"name":"ok","size":"private-value"}]})),
        r#"/a~1b/0: Unknown argument "size". Accepted: "count", "name""#
    );
    assert_eq!(error(json!({"a/b":[]})), "/a~1b: minimum item count: 1");
    assert_eq!(
        error(json!({"a/b":[{"name":"ok","count":0}]})),
        "/a~1b/0/count: must be greater than 0"
    );
    let key = "界".repeat(1000);
    let msg = error(json!({"a/b":[{key:"private-value"}]}));
    assert!(msg.contains("…") && msg.chars().count() < 160, "{msg}");
}
