//! D-1162: keep the images of one request within the endpoint's size limit.
//!
//! Images a turn has looked at are sent again on every call of that turn (D-1060), so a turn that
//! looks at many large images can outgrow what the endpoint accepts. Before sending, the oldest
//! images are dropped until the rest fit; each dropped image becomes a short text note. The
//! images of the newest message that has any are always kept.

use opencrab_llm_types::{ContentPart, Message, MessageContent};

/// The note that takes the place of a dropped image.
pub const DROPPED_IMAGE_NOTE: &str = "[画像（送信サイズの上限のため、この呼び出しでは外しました）]";

/// Drops the oldest images of `messages` until the image data left is at most `cap_bytes`
/// (`0`: no limit). Returns how many images were dropped.
pub fn cap_request_images(messages: &mut [Message], cap_bytes: usize) -> usize {
    if cap_bytes == 0 {
        return 0;
    }
    let mut total = 0usize;
    let mut newest_seen = false;
    let mut over = false;
    let mut dropped = 0;
    for message in messages.iter_mut().rev() {
        let Some(MessageContent::Multi(parts)) = message.content.as_mut() else {
            continue;
        };
        let has_images = parts
            .iter()
            .any(|p| matches!(p, ContentPart::ImageUrl { .. }));
        if !has_images {
            continue;
        }
        let keep_all = !newest_seen;
        newest_seen = true;
        for part in parts.iter_mut().rev() {
            let ContentPart::ImageUrl { image_url } = part else {
                continue;
            };
            let size = image_url.url.len();
            if keep_all || (!over && total + size <= cap_bytes) {
                total += size;
                continue;
            }
            over = true;
            *part = ContentPart::Text {
                text: DROPPED_IMAGE_NOTE.to_string(),
            };
            dropped += 1;
        }
    }
    dropped
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencrab_llm_types::{ImageUrl, Role};

    fn image(n: usize) -> ContentPart {
        ContentPart::ImageUrl {
            image_url: ImageUrl {
                url: "x".repeat(n),
                detail: None,
            },
        }
    }

    fn message(parts: Vec<ContentPart>) -> Message {
        Message {
            role: Role::User,
            content: Some(MessageContent::Multi(parts)),
            name: None,
            function_call: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    fn kinds(messages: &[Message]) -> Vec<Vec<&'static str>> {
        messages
            .iter()
            .map(|m| match m.content.as_ref() {
                Some(MessageContent::Multi(parts)) => parts
                    .iter()
                    .map(|p| match p {
                        ContentPart::ImageUrl { .. } => "img",
                        ContentPart::Text { text } if text == DROPPED_IMAGE_NOTE => "dropped",
                        ContentPart::Text { .. } => "text",
                    })
                    .collect(),
                _ => vec![],
            })
            .collect()
    }

    #[test]
    fn oldest_images_are_dropped_first() {
        let mut messages = vec![
            message(vec![image(10), image(10)]),
            message(vec![image(10)]),
            message(vec![image(10), image(10)]),
        ];
        assert_eq!(cap_request_images(&mut messages, 35), 2);
        assert_eq!(
            kinds(&messages),
            vec![vec!["dropped", "dropped"], vec!["img"], vec!["img", "img"]]
        );
    }

    #[test]
    fn the_newest_message_keeps_all_its_images() {
        let mut messages = vec![
            message(vec![image(10)]),
            message(vec![image(30), image(30)]),
        ];
        assert_eq!(cap_request_images(&mut messages, 20), 1);
        assert_eq!(kinds(&messages), vec![vec!["dropped"], vec!["img", "img"]]);
    }

    #[test]
    fn zero_is_no_limit_and_a_fitting_request_is_unchanged() {
        let mut messages = vec![message(vec![image(10)]), message(vec![image(10)])];
        assert_eq!(cap_request_images(&mut messages, 0), 0);
        assert_eq!(cap_request_images(&mut messages, 20), 0);
        assert_eq!(kinds(&messages), vec![vec!["img"], vec!["img"]]);
    }
}
