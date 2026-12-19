//! DashScope workspace routing, semantic VAD and audio-before-image ordering.
use futures::future::BoxFuture;
use serde_json::{Value, json};
use url::Url;

use super::{
    Arc, Brain, ModelError, MotorMode, ProfileConfig, Vision, openai_compat,
    transport::{Socket, Transport},
};
use crate::{
    config::{EpochSnapshot, ProviderCacheConfig, ProviderConfig, QwenRegion},
    models::{
        exchange::interactive::{AudioPolicy, Event, Frames, InteractiveWire, Live, Outbound},
        wire::realtime,
    },
};

pub(crate) fn endpoint(provider: &ProviderConfig) -> Option<String> {
    if let Some(endpoint) = &provider.endpoint {
        return Some(endpoint.clone());
    }
    let (region, legacy) = match provider.region.unwrap_or_default() {
        QwenRegion::Beijing => ("cn-beijing", "dashscope.aliyuncs.com"),
        QwenRegion::Singapore => ("ap-southeast-1", "dashscope-intl.aliyuncs.com"),
    };
    if let Some(id) = &provider.workspace_id {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        return Some(format!("wss://{id}.{region}.maas.aliyuncs.com"));
    }
    if provider
        .model
        .as_deref()
        .is_some_and(|model| model.starts_with("qwen3.8"))
    {
        return None;
    }
    Some(format!("wss://{legacy}"))
}
pub(in crate::models) fn route(profile: &ProfileConfig) -> Result<Url, ModelError> {
    let mut url = super::transport::parse_endpoint(profile.endpoint_url()?)?;
    if !matches!(url.scheme(), "wss" | "ws") {
        return Err(ModelError::Config(
            "Qwen Realtime requires a WebSocket endpoint".into(),
        ));
    }
    const PATH: &str = "/api-ws/v1/realtime";
    let path = url.path().trim_end_matches('/');
    let prefix = path.strip_suffix(PATH).unwrap_or(path);
    url.set_path(&format!("{prefix}{PATH}"));
    let model = profile
        .model
        .as_deref()
        .unwrap_or("qwen3.8-omni-flash-realtime");
    url.query_pairs_mut().append_pair("model", model);
    Ok(url)
}

pub(super) fn build(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    motor: MotorMode,
    vision: Vision,
) -> Result<Arc<dyn Brain>, ModelError> {
    Ok(Arc::new(
        DashScopeRealtime::client(profile, api_key, motor)?.with_vision(vision),
    ))
}

#[derive(Clone)]
pub(in crate::models) struct DashScopeRealtime {
    cache: ProviderCacheConfig,
    custom: bool,
}

impl DashScopeRealtime {
    pub(in crate::models) fn client(
        profile: &ProfileConfig,
        key: Option<&str>,
        motor: MotorMode,
    ) -> Result<Live, ModelError> {
        let url = route(profile)?;
        let host = url.host_str().unwrap_or_default();
        let wire = Self {
            cache: profile.cache.clone().unwrap_or_default(),
            custom: !matches!(
                host,
                "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com"
            ) && !host.ends_with(".maas.aliyuncs.com"),
        };
        Ok(Live::with_wire(
            Transport::realtime(url, key)?,
            wire,
            motor,
            true,
        ))
    }
}

impl InteractiveWire for DashScopeRealtime {
    fn setup<'a>(
        &'a self,
        socket: &'a mut Socket,
        prefix: &'a EpochSnapshot,
        tools: Option<Vec<Value>>,
    ) -> BoxFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            // Keep the stable reference prefix ahead of the rolling summary.
            // Only compatible gateways accept explicit local KV slot hints.
            let stable = self
                .cache
                .cache_prompt
                .unwrap_or(self.cache.prompt_cache_key.is_some() || self.cache.id_slot.is_some());
            let mut session = realtime::instructions(tools.unwrap_or_default(), prefix, stable);
            session["input_audio_format"] = json!("pcm16");
            session["output_audio_format"] = json!("pcm16");
            if self.custom {
                openai_compat::cache(&mut session, &self.cache);
            }
            configure(socket, session).await
        })
    }

    fn audio_policy(&self) -> AudioPolicy {
        AudioPolicy::AudioBeforeImage
    }

    fn encode(&mut self, message: Outbound<'_>) -> Frames {
        match message {
            Outbound::Image(data) => {
                json!({"type":"input_image_buffer.append","image":data}).into()
            }
            other => realtime::encode(other, true),
        }
    }

    fn decode(
        &mut self,
        value: Value,
        stale: &dyn Fn(Option<&str>) -> bool,
    ) -> Result<Vec<Event>, ModelError> {
        realtime::decode(value, stale)
    }
}

pub(in crate::models) async fn configure(
    socket: &mut Socket,
    mut session: Value,
) -> Result<(), ModelError> {
    let detection =
        json!({"type":"semantic_vad","create_response":false,"interrupt_response":true});
    session["modalities"] = json!(["text", "audio"]);
    session["turn_detection"] = detection.clone();
    let ack = realtime::update_session(socket, session).await?;
    if detection
        .as_object()
        .unwrap()
        .iter()
        .any(|(key, expected)| ack["turn_detection"][key] != *expected)
    {
        return Err(ModelError::Protocol(
            "Expected Qwen session.updated with semantic_vad and manual response creation".into(),
        ));
    }
    Ok(())
}
