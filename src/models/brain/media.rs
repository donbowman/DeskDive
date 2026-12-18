use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{DynamicImage, RgbaImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::Value;

use crate::{control::ResultMsg, models::ModelError};

#[derive(Clone, Debug)]
pub struct Vision {
    pub vision_max_edge: u32,
    pub image_detail: String,
}

impl Default for Vision {
    fn default() -> Self {
        Self {
            vision_max_edge: 1024,
            image_detail: "auto".into(),
        }
    }
}

impl From<&crate::config::ProviderConfig> for Vision {
    fn from(provider: &crate::config::ProviderConfig) -> Self {
        let defaults = Self::default();
        Self {
            vision_max_edge: provider.vision_max_edge.unwrap_or(defaults.vision_max_edge),
            image_detail: provider
                .vision_detail
                .clone()
                .unwrap_or(defaults.image_detail),
        }
    }
}

impl Vision {
    pub(in crate::models) fn validate(self) -> Result<Self, ModelError> {
        if self.vision_max_edge == 0
            || !matches!(
                self.image_detail.as_str(),
                "auto" | "high" | "low" | "original"
            )
        {
            return Err(ModelError::Config(
                "Invalid brain viewport size or image detail".into(),
            ));
        }
        Ok(self)
    }
}

/// Encode off the async executor, preserving aspect ratio without upscaling.
pub async fn jpeg(frame: Arc<RgbaImage>, limit: u32) -> Result<String, ModelError> {
    encode(frame, limit, usize::MAX).await
}

pub(in crate::models) async fn realtime_jpeg(
    frame: Arc<RgbaImage>,
    limit: u32,
) -> Result<String, ModelError> {
    encode(frame, limit, 256 * 1024).await
}

async fn encode(frame: Arc<RgbaImage>, limit: u32, max_bytes: usize) -> Result<String, ModelError> {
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
        let mut rgb = image.into_rgb8();
        loop {
            let mut bytes = Vec::new();
            JpegEncoder::new_with_quality(&mut bytes, 85)
                .encode_image(&rgb)
                .map_err(|_| ModelError::Protocol("Cannot encode screen capture".into()))?;
            if bytes.len().div_ceil(3) * 4 <= max_bytes {
                return Ok(STANDARD.encode(bytes));
            }
            rgb = image::imageops::resize(
                &rgb,
                (rgb.width() * 3 / 4).max(1),
                (rgb.height() * 3 / 4).max(1),
                FilterType::Triangle,
            );
        }
    })
    .await
    .map_err(|_| ModelError::Unavailable("Image encoder".into()))?
}

pub fn tool_result(result: ResultMsg) -> Value {
    result.wire_payload()
}

pub(in crate::models) fn pcm(encoded: &str) -> Result<crate::models::Pcm, ModelError> {
    use super::transport::invalid_response;
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid_response())?;
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid_response());
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
        .collect())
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
