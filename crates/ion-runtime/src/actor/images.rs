use ion_wire::{ContentPart, ImageData, ModelId, Request};

pub(super) fn present(req: &Request) -> bool {
    req.messages.iter().flat_map(|msg| &msg.parts).any(|part| {
        matches!(part, ContentPart::Image(_))
            || matches!(part, ContentPart::ToolResult { images, .. } if !images.is_empty())
    })
}

pub(super) fn omit(req: &mut Request) -> bool {
    let model = &req.model.model;
    let mut omitted = false;
    for part in req.messages.iter_mut().flat_map(|msg| &mut msg.parts) {
        match part {
            ContentPart::Image(img) => {
                *part = ContentPart::Text(notice(model, img));
                omitted = true;
            }
            ContentPart::ToolResult { text, images, .. } => {
                // Keep the notice inside the result so provider codecs preserve the tool pairing.
                for img in images.drain(..) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&notice(model, &img));
                    omitted = true;
                }
            }
            _ => {}
        }
    }
    omitted
}

fn notice(model: &ModelId, img: &ImageData) -> String {
    let n = img.data_b64.trim_end_matches('=').len();
    let bytes = n / 4 * 3 + n % 4 * 3 / 4;
    format!(
        "[image omitted: model {} does not support image input ({}, {} bytes); inspect the file with shell or script tools instead]",
        model.0, img.media_type, bytes
    )
}
