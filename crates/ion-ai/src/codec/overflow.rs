pub(crate) fn throttled(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    [
        "rate limit",
        "rate_limit",
        "too many requests",
        "throttling error",
        "throttlingexception",
        "service unavailable",
    ]
    .iter()
    .any(|p| s.contains(p))
}

pub fn image_unsupported(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    let trimmed = msg.trim_end_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '.' | '!'));
    [
        "image input is not supported",
        "does not support images",
        "does not support image input",
        "does not support image_url",
        "images are not supported",
        "image is not supported",
        "vision is not supported",
        "does not support vision",
        "multimodal is not supported",
        "cannot process images",
        "image_url is not supported",
        "provide the mmproj",
        "mmproj is required",
        "missing mmproj",
    ]
    .iter()
    .any(|p| msg.contains(p))
        || trimmed.ends_with("does not support image")
        || trimmed.ends_with("cannot process image")
        || (msg.contains("invalid image input")
            && (msg.contains("text-only") || msg.contains("text only")))
}

pub(crate) fn context_overflow(s: &str) -> bool {
    if throttled(s) {
        return false;
    }
    let s = s.to_ascii_lowercase();
    [
        "prompt is too long",
        "prompt too long",
        "prompt exceeds max length",
        "input is too long",
        "exceeds the context window",
        "context window exceeded",
        "maximum prompt length",
        "reduce the length of the messages",
        "maximum context length is",
        "maximum allowed input length",
        "longer than the model's context length",
        "longer than the models context length",
        "exceeds the available context size",
        "greater than the context length",
        "context window exceeds limit",
        "exceeded model token limit",
        "configured context size",
        "model_context_window_exceeded",
        "range of input length should be",
        "context_length_exceeded",
        "context length exceeded",
        "context_length exceeded",
        "context length_exceeded",
        "context_window_exceeded",
        "too many tokens",
        "token limit exceeded",
    ]
    .iter()
    .any(|p| s.contains(p))
        || s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == "request_too_large")
        || s.split_once("exceeds the limit of")
            .is_some_and(|(subject, _)| {
                [
                    "prompt",
                    "input token",
                    "input_tokens",
                    "context length",
                    "context_length",
                ]
                .iter()
                .any(|p| subject.contains(p))
            })
        || s.split_once("input token count").is_some_and(|(_, tail)| {
            tail.contains("exceeds the maximum") || tail.contains("exceeds maximum")
        })
        || s.split("exceeds ").skip(1).any(|tail| {
            let tail = tail.strip_prefix("the ").unwrap_or(tail);
            let tail = tail
                .strip_prefix("model's ")
                .or_else(|| tail.strip_prefix("models "))
                .unwrap_or(tail);
            tail.starts_with("maximum context length")
        })
        || s.split_once("decoded body exceeds ")
            .is_some_and(|(_, tail)| tail.split_once(" bytes").is_some_and(|(n, _)| decimal(n)))
        || s.split_once("too large for model with ")
            .is_some_and(|(_, tail)| {
                tail.split_once(" maximum context length")
                    .is_some_and(|(n, _)| decimal(n))
            })
}

fn decimal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_image_capability_errors() {
        for msg in [
            "Image input is not supported - hint: you may need to provide the mmproj",
            "MODEL DOES NOT SUPPORT IMAGE",
            "Images are not supported by this model",
            "vision is not supported",
            "image_url is not supported",
            "Invalid image input for a text-only model",
            "Missing mmproj for this model",
        ] {
            assert!(image_unsupported(msg), "{msg}");
        }
        for msg in [
            "could not read mmproj metadata",
            "invalid image input: malformed base64",
            "image format is not supported",
            "model does not support image generation",
            "cannot process image: invalid PNG data",
            "context window exceeded while processing an image",
        ] {
            assert!(!image_unsupported(msg), "{msg}");
        }
    }

    #[test]
    fn recognizes_provider_overflow_patterns() {
        for msg in [
            "PROMPT IS TOO LONG",
            "Prompt too long",
            "Prompt exceeds max length",
            r#"{"type":"request_too_large","message":"Request exceeds the maximum size"}"#,
            "input is too long for requested model",
            "Your input exceeds the context window of this model",
            "input exceeds the model's maximum context length",
            "input exceeds models maximum context length",
            "input exceeds maximum context length",
            "input token count (1196265) exceeds the maximum number of tokens allowed",
            "maximum prompt length is 131072",
            "Please reduce the length of the messages or completion",
            "maximum context length is 100 tokens",
            "exceeds the maximum allowed input length of 100 tokens",
            "longer than the model's context length",
            "prompt token count of X exceeds the limit of 100",
            "the request exceeds the available context size",
            "tokens to keep from the initial prompt is greater than the context length",
            "context window exceeds limit",
            "context window exceeded for given call",
            "request exceeded model token limit",
            "configured context size is 100 tokens",
            "model_context_window_exceeded",
            "Range of input length should be [1, 100]",
            "context_length_exceeded",
            "context length exceeded",
            "too many tokens",
            "token limit exceeded",
            "upstream decoded body exceeds 50331648 bytes",
            "too large for model with 100 maximum context length",
        ] {
            assert!(context_overflow(msg), "{msg}");
        }
    }

    #[test]
    fn excludes_throttling_and_unrelated_body_size_errors() {
        for msg in [
            "rate limit: too many tokens",
            "too many requests: token limit exceeded",
            "Throttling error: Too many tokens",
            "Service unavailable: Token limit exceeded",
            "bearer credentials: body too large",
            "some_request_too_large_unrelated",
        ] {
            assert!(!context_overflow(msg), "{msg}");
        }
    }
}
