use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{DynamicImage, RgbaImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::{Value, json};

use crate::{control::ResultMsg, models::ModelError};

/// Default longest-edge limit for screenshots sent to vision models.
pub const DEFAULT_IMAGE_LIMIT: u32 = 1568;
/// Upper bound accepted for a profile's explicit `image_limit`.
pub const MAX_IMAGE_LIMIT: u32 = 4096;

/// Validate a profile's optional screenshot limit and resolve the default.
pub fn resolve_image_limit(configured: Option<u32>) -> Result<u32, ModelError> {
    match configured {
        Some(limit) if (1..=MAX_IMAGE_LIMIT).contains(&limit) => Ok(limit),
        Some(_) => Err(ModelError::Config(format!(
            "image_limit must be between 1 and {MAX_IMAGE_LIMIT} pixels"
        ))),
        None => Ok(DEFAULT_IMAGE_LIMIT),
    }
}

/// Encode off the async executor, preserving aspect ratio without upscaling.
pub async fn jpeg(frame: Arc<RgbaImage>, limit: u32) -> Result<String, ModelError> {
    tokio::task::spawn_blocking(move || {
        if frame.width() == 0 || frame.height() == 0 {
            return Err(ModelError::Protocol("Empty screen capture".into()));
        }
        let image = DynamicImage::ImageRgba8(Arc::unwrap_or_clone(frame));
        let image = if image.width().max(image.height()) > limit {
            image.resize(limit, limit, FilterType::Triangle)
        } else {
            image
        };
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 85)
            .encode_image(&image.into_rgb8())
            .map_err(|_| ModelError::Protocol("Cannot encode screen capture".into()))?;
        Ok(STANDARD.encode(bytes))
    })
    .await
    .map_err(|_| ModelError::Unavailable("Image encoder".into()))?
}

pub fn tool_result(result: ResultMsg) -> Value {
    match result {
        ResultMsg::Executed {
            receipt,
            timings,
            message,
        } => json!({
            "status":"executed", "observation_id":receipt.observation_id,
            "queued_ms":timings.queued.as_millis(), "grounding_ms":timings.grounding.map(|t| t.as_millis()),
            "execution_ms":timings.execution.as_millis(), "message":message
        }),
        ResultMsg::Verified(evidence) => json!({
            "status":"verified", "observation_id":evidence.observation_id,
            "verdict":evidence.verdict, "elapsed_ms":evidence.elapsed.as_millis()
        }),
        ResultMsg::Failed(reason) => json!({"status":"failed", "reason":reason}),
        ResultMsg::Nack {
            reason,
            current_generation,
            current_revision,
        } => json!({
            "status":"nack", "reason":reason, "current_generation":current_generation,
            "current_revision":current_revision
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{ResultMsg, Timings};
    use crate::desktop::Receipt;
    use tokio::time::Instant;

    #[test]
    fn executed_message_is_serialized_in_tool_results() {
        let now = Instant::now();
        let result = ResultMsg::Executed {
            receipt: Receipt {
                observation_id: 7,
                started_at: now,
                completed_at: now,
            },
            timings: Timings {
                queued: std::time::Duration::ZERO,
                grounding: None,
                execution: std::time::Duration::ZERO,
            },
            message: Some("Saved screenshot to /tmp/guide.png".into()),
        };
        let value = tool_result(result);
        assert_eq!(value["message"], "Saved screenshot to /tmp/guide.png");
    }
}
