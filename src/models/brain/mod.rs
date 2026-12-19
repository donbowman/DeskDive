//! Provider clients speak the same streaming event contract to control.
pub(crate) mod anthropic;
pub(crate) mod chat;
pub(crate) mod deepseek;
pub(crate) mod echo;
pub(crate) mod gemini_http;
pub(super) mod gemini_live;
pub mod history;
pub(super) mod media;
pub(crate) mod ollama;
pub(crate) mod openai_compat;
pub(crate) mod qwen_omni_realtime;
pub(crate) mod responses;
pub(super) mod tools;
pub(super) mod transport;

use std::sync::Arc;

use super::{Brain, BrainEvent, BrainInput, Ctx, Input, ModelError, Output, ProfileConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptEpoch {
    pub connection_id: super::ConnectionId,
    pub prompt_epoch: history::EpochId,
}

/// Names the retiring socket and prefix. Neither is a turn or generation ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpochRotation {
    pub connection_id: super::ConnectionId,
    pub prompt_epoch: history::EpochId,
    pub reason: history::EpochRotationReason,
}

impl EpochRotation {
    pub fn epoch(self) -> PromptEpoch {
        PromptEpoch {
            connection_id: self.connection_id,
            prompt_epoch: self.prompt_epoch,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MotorMode {
    Direct,
    Grounded,
    #[default]
    Unspecified,
}

struct Disabled;

impl Brain for Disabled {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        Box::pin(futures::stream::once(async {
            Err(ModelError::Unavailable(
                "No brain selected. Choose a profile with --config.".into(),
            ))
        }))
    }
}

pub fn build(profile: &ProfileConfig, api_key: Option<&str>) -> Result<Arc<dyn Brain>, ModelError> {
    build_with_motor(profile, api_key, MotorMode::Unspecified)
}

pub(crate) fn build_with_motor(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    motor: MotorMode,
) -> Result<Arc<dyn Brain>, ModelError> {
    build_with_vision(profile, api_key, motor, Vision::default())
}

pub use media::{DEFAULT_VISION_MAX_EDGE, MAX_VISION_MAX_EDGE, Vision};

pub(crate) fn gemini_http_operational() -> bool {
    gemini_http::OPERATIONAL
}

/// Apply the selected brain role's viewport independently of motor and verify.
pub fn build_with_vision(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    motor: MotorMode,
    vision: Vision,
) -> Result<Arc<dyn Brain>, ModelError> {
    let vision = vision.validate()?;
    if profile.adapter == "disabled" {
        return Ok(Arc::new(Disabled));
    }
    if profile.adapter == "qwen-omni-realtime" {
        return qwen_omni_realtime::build(profile, api_key, motor, vision);
    }
    if profile.adapter == "gemini-live" {
        return Ok(Arc::new(
            gemini_live::Live::with_motor(profile, api_key, motor)?.with_vision(vision),
        ));
    }
    if profile.adapter == "gemini-http" {
        return Ok(Arc::new(gemini_http::GeminiHttp::new(
            profile, api_key, motor, vision,
        )?));
    }
    if profile.adapter == "openai-responses" {
        return Ok(Arc::new(responses::Responses::new(
            profile, api_key, motor, vision,
        )?));
    }
    Ok(Arc::new(chat::Chat::new_with_motor(
        profile, api_key, motor, vision,
    )?))
}

/// Totals include unclassified tokens when a provider omits modality details.
/// Cached counts are subsets of input, never additional billable tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Usage {
    pub input_tokens: u64,
    pub text_input_tokens: u64,
    pub image_input_tokens: u64,
    pub audio_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cached_text_input_tokens: u64,
    pub cached_image_input_tokens: u64,
    pub cached_audio_input_tokens: u64,
    pub output_tokens: u64,
    pub text_output_tokens: u64,
    pub audio_output_tokens: u64,
    pub retries: u64,
    pub images_sent: u64,
    pub frames_skipped: u64,
    pub rotations: u64,
}

impl Usage {
    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens.saturating_sub(self.cached_input_tokens)
    }
}

#[derive(Clone, Default)]
pub(super) struct UsageMeter(Arc<std::sync::Mutex<Usage>>);

impl UsageMeter {
    pub(super) fn record_image(&self) {
        self.0.lock().unwrap().images_sent += 1;
    }

    pub(super) fn record_retry(&self) {
        let mut total = self.0.lock().unwrap();
        total.retries = total.retries.saturating_add(1);
    }

    pub(super) fn snapshot(&self) -> Usage {
        *self.0.lock().unwrap()
    }

    pub(super) fn record(&self, usage: &serde_json::Value) {
        let count = |paths: &[&str]| {
            paths
                .iter()
                .find_map(|p| usage.pointer(p)?.as_u64())
                .unwrap_or_default()
        };
        let mut total = self.0.lock().unwrap();
        total.input_tokens = total
            .input_tokens
            .saturating_add(count(&["/input_tokens", "/prompt_tokens"]));
        total.cached_input_tokens = total.cached_input_tokens.saturating_add(count(&[
            "/input_tokens_details/cached_tokens",
            "/prompt_tokens_details/cached_tokens",
            "/cached_input_tokens",
            "/prompt_cache_hit_tokens",
        ]));
        total.output_tokens = total
            .output_tokens
            .saturating_add(count(&["/output_tokens", "/completion_tokens"]));
        let input = usage
            .get("input_tokens_details")
            .or_else(|| usage.get("prompt_tokens_details"));
        let output = usage
            .get("output_tokens_details")
            .or_else(|| usage.get("completion_tokens_details"));
        let cached = input.and_then(|details| details.get("cached_tokens_details"));
        let add = |counter: &mut u64, details: Option<&serde_json::Value>, key: &str| {
            if let Some(n) = details.and_then(|d| d.get(key)?.as_u64()) {
                *counter = counter.saturating_add(n);
            }
        };
        add(&mut total.text_input_tokens, input, "text_tokens");
        add(&mut total.image_input_tokens, input, "image_tokens");
        add(&mut total.audio_input_tokens, input, "audio_tokens");
        add(&mut total.cached_text_input_tokens, cached, "text_tokens");
        add(&mut total.cached_image_input_tokens, cached, "image_tokens");
        add(&mut total.cached_audio_input_tokens, cached, "audio_tokens");
        add(&mut total.text_output_tokens, output, "text_tokens");
        add(&mut total.audio_output_tokens, output, "audio_tokens");
    }
}

const MAX_RETRIES: usize = 2;
