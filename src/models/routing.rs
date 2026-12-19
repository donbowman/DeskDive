//! Resolve only active profiles. The parsed configuration never owns an API key.
use std::{collections::BTreeMap, env, fmt, fs, path::Path, sync::Arc};

use futures::{FutureExt, future::BoxFuture};
use url::Url;

use super::{
    BrainPlan, Check, Ctx, Decider, DecisionPlan, EnginePresetId, LocalDecider, ModelBundle,
    ModelCapabilities, ModelError, MotorPlan, NoopDecider, SpeechPlan, Verdict, VerificationPlan,
    Verify, WireProtocol, aggregate, brain, decider,
    exchange::usage::{Billing, SessionMeter},
    motor, speech, verify, wire,
};
pub use super::{ProfileConfig, Routes, RoutingConfig};

/// Local observations, direct coordinates and OS checks work without credentials.
impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            routing: Routes {
                speech: "disabled".into(),
                brain: "disabled".into(),
                motor: "direct".into(),
                verify: "os".into(),
            },
            profiles: BTreeMap::new(),
            verify_roi: None,
        }
    }
}

impl RoutingConfig {
    /// Prefer duplex speech for voice sessions and fast chat for typed commands.
    pub fn interactive(text_only: bool) -> Self {
        let mut config = Self::default();
        for (name, adapter) in [("fast", "deepseek-chat"), ("live", "gemini-live")] {
            let profile = ProfileConfig::new(adapter);
            if profile.credential_env().is_some_and(credential_present) {
                config.profiles.insert(name.into(), profile);
            }
        }
        if config.profiles.contains_key("live") && !text_only {
            config.routing.brain = "live".into();
            config.routing.speech = "passthrough".into();
        } else if config.profiles.contains_key("fast") {
            config.routing.brain = "fast".into();
        } else if config.profiles.contains_key("live") {
            config.routing.brain = "live".into();
        }
        config
    }

    pub fn from_toml_str(source: &str) -> Result<Self, ModelError> {
        if let Ok(doc) = source.parse::<toml_edit::DocumentMut>()
            && crate::config::is_v1(&doc)
        {
            let app = crate::config::AppConfig::from_toml_str(source)?;
            return crate::config::legacy::to_routing_config(&app, None);
        }
        // toml::de::Error includes the offending line, which may contain a literal key.
        let config: Self = toml::from_str(source).map_err(|error: toml::de::Error| {
            let line = error
                .span()
                .map_or(1, |s| source[..s.start].matches('\n').count() + 1);
            ModelError::Config(format!("Routing TOML error near line {line}"))
        })?;
        for profile in config.profiles.values() {
            validate(profile)?;
        }
        if config
            .verify_roi
            .is_some_and(|r| r.width == 0 || r.height == 0)
        {
            return Err(ModelError::Config(
                "Verification region must have positive dimensions".into(),
            ));
        }
        Ok(config)
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ModelError> {
        let source = fs::read_to_string(path)
            .map_err(|e| ModelError::Config(format!("Cannot read routing file ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    fn profile(&self, name: &str) -> Result<ProfileConfig, ModelError> {
        match name {
            "disabled" | "passthrough" | "direct" | "os" => Ok(ProfileConfig::new(name)),
            _ => self
                .profiles
                .get(name)
                .cloned()
                .ok_or_else(|| ModelError::Config(format!("Unknown model profile '{name}'"))),
        }
    }
}

fn validate(profile: &ProfileConfig) -> Result<(), ModelError> {
    if let Some(name) = &profile.api_key_env
        && (name.is_empty()
            || name.starts_with(|c: char| c.is_ascii_digit())
            || !name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric()))
    {
        return Err(ModelError::Config(
            "Expected an environment variable name".into(),
        ));
    }
    if let Some(endpoint) = &profile.endpoint {
        brain::transport::parse_endpoint(endpoint)?;
    }
    Ok(())
}

struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl ProfileConfig {
    fn new(adapter: &str) -> Self {
        Self {
            adapter: adapter.into(),
            model: None,
            endpoint: None,
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
        }
    }

    /// Direct (unversioned) builders don't have a RoutePlan. Use the same
    /// defaults as an equivalent named preset.
    pub(super) fn model_id(&self) -> Option<String> {
        self.model.clone().or_else(|| {
            crate::config::effective_model_id(&crate::config::ProviderConfig {
                kind: self.adapter.clone(),
                ..Default::default()
            })
            .map(str::to_owned)
        })
    }

    /// The same source name is used by the client and by diagnostics.
    pub fn credential_env(&self) -> Option<&str> {
        if let Some(variable) = self.api_key_env.as_deref() {
            return Some(variable);
        }
        if self.adapter != "aggregate"
            && self.endpoint.as_deref().is_some_and(|endpoint| {
                Url::parse(endpoint).is_ok_and(|url| super::catalog::is_local_host(&url))
            })
        {
            return None;
        }
        Some(match self.adapter.as_str() {
            "deepseek-chat" => "DEEPSEEK_API_KEY",
            "gemini-live" | "gemini-http" => "GEMINI_API_KEY",
            "qwen-omni-realtime" => "DASHSCOPE_API_KEY",
            "anthropic" => "ANTHROPIC_API_KEY",
            "cerebras" => "CEREBRAS_API_KEY",
            "aggregate" => "DESKDIVE_ROUTER_KEY",
            // Compatible local servers commonly run without authentication.
            // Never send the default OpenAI key to a custom compatible host.
            "openai-compat"
            | "openai-responses"
            | "openai-realtime"
            | "openai-decisions"
            | "openai-transcription"
            | "openai-transcribe"
            | "openai-stt"
                if self.endpoint.as_deref().is_none_or(|url| {
                    Url::parse(url).is_ok_and(|u| u.host_str() == Some("api.openai.com"))
                }) =>
            {
                "OPENAI_API_KEY"
            }
            _ => return None,
        })
    }

    pub fn endpoint_url(&self) -> Result<&str, ModelError> {
        self.endpoint
            .as_deref()
            .or(match self.adapter.as_str() {
                "deepseek-chat" => Some("https://api.deepseek.com"),
                "qwen-omni-realtime"
                    if !self
                        .model
                        .as_deref()
                        .is_some_and(|m| m.starts_with("qwen3.8")) =>
                {
                    Some("wss://dashscope.aliyuncs.com")
                }
                "gemini-live" => Some("wss://generativelanguage.googleapis.com"),
                "openai-realtime" => Some("wss://api.openai.com/v1/realtime"),
                "gemini-http" => Some("https://generativelanguage.googleapis.com"),
                "openai-compat"
                | "openai-responses"
                | "openai-decisions"
                | "openai-transcription"
                | "openai-transcribe"
                | "openai-stt" => Some("https://api.openai.com/v1"),
                "anthropic" => Some("https://api.anthropic.com/v1"),
                "cerebras" => Some("https://api.cerebras.ai/v1"),
                "sglang-omni" => Some("http://127.0.0.1:30000/v1"),
                "ollama" => Some("http://127.0.0.1:11434"),
                "vla-msgpack" => Some("ws://127.0.0.1:8765/ws"),
                "vlx" | "systemone" | "os_then_vlx" => Some("http://127.0.0.1:8000/v1/systemone"),
                _ => None,
            })
            .ok_or_else(|| ModelError::Config("A model endpoint is required".into()))
    }

    pub fn probe_url(&self) -> Result<Url, ModelError> {
        let raw = self.endpoint_url()?;
        if self.adapter == "gemini-live" {
            brain::gemini_live::endpoint(raw)
        } else if self.adapter == "openai-realtime" {
            wire::realtime::route(self)
        } else if self.adapter == "qwen-omni-realtime" {
            brain::qwen_omni_realtime::route(self)
        } else {
            brain::transport::parse_endpoint(raw)
        }
    }
}

/// A diagnostic uses one upgrade with no reconnect, media, user prefix or tools.
/// Keep credential resolution and the provider's response inside this boundary.
pub async fn authenticate_realtime(
    provider: &crate::config::ProviderConfig,
    store: &dyn crate::config::CredentialsStore,
) -> bool {
    async fn handshake(profile: &ProfileConfig, key: &str) -> Result<(), ModelError> {
        use brain::transport::{Transport, invalid_response, receive, send};
        let mut socket;
        let result = match profile.adapter.as_str() {
            "gemini-live" => {
                let (url, model) = brain::gemini_live::route(profile)?;
                socket = Transport::new(url.as_str(), Some(key), "x-goog-api-key")?
                    .connect("")
                    .await?;
                send(&mut socket,serde_json::json!({"setup":{"model":format!("models/{model}"),"generationConfig":{"responseModalities":["AUDIO"]}}})).await?;
                receive(&mut socket)
                    .await?
                    .filter(|ack| ack["setupComplete"].is_object())
                    .map(|_| ())
                    .ok_or_else(invalid_response)
            }
            "openai-realtime" => {
                socket = Transport::realtime(wire::realtime::route(profile)?, Some(key))?
                    .connect("")
                    .await?;
                wire::realtime::configure(&mut socket, serde_json::json!({})).await
            }
            "qwen-omni-realtime" => {
                socket =
                    Transport::realtime(brain::qwen_omni_realtime::route(profile)?, Some(key))?
                        .connect("")
                        .await?;
                brain::qwen_omni_realtime::configure(&mut socket, serde_json::json!({})).await
            }
            _ => return Err(invalid_response()),
        };
        let _ = socket.close(None).await;
        result
    }
    let Ok((Some(key), _)) = store.resolve(provider) else {
        return false;
    };
    handshake(&provider.profile(), key.expose()).await.is_ok()
}

fn secret(variable: &str) -> Option<Secret> {
    env::var(variable)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let home = env::home_dir()?;
            crate::config::EnvFileStore::new(home.join(".config/deskdive/env"))
                .lookup(variable)
                .ok()
                .flatten()
                .map(|s| s.expose().to_owned())
        })
        .map(Secret)
}

pub fn credential_present(variable: &str) -> bool {
    secret(variable).is_some()
}

/// Test the same network path as the WebSocket transport without sending a request.
pub async fn endpoint_reachable(url: &Url) -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            brain::transport::connect_tcp(url)
        )
        .await,
        Ok(Ok(_))
    )
}

fn resolve_key(name: &str, profile: &ProfileConfig) -> Result<Option<Secret>, ModelError> {
    let Some(variable) = profile.credential_env() else {
        return Ok(None);
    };
    secret(variable)
        .map(Some)
        .ok_or_else(|| ModelError::MissingEnv {
            variable: variable.into(),
            profile: name.into(),
        })
}

struct DisabledVerify;

impl Verify for DisabledVerify {
    fn assess(&self, _ctx: Ctx, _check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        async {
            Ok(Verdict::Uncertain {
                reason: "Verification disabled".into(),
            })
        }
        .boxed()
    }
}

struct Selected {
    profile: ProfileConfig,
    key: Option<Secret>,
    gateway: Option<Arc<aggregate::Gateway>>,
    billing: Billing,
    vision: brain::Vision,
}

impl Selected {
    fn builtin(name: &str) -> Self {
        Self {
            profile: ProfileConfig::new(name),
            key: None,
            gateway: None,
            billing: Billing::default(),
            vision: brain::Vision::default(),
        }
    }

    // Resolve credentials and endpoint using the original preset before adapting
    // a shared compatible provider to each role's wire protocol.
    fn for_role(&self, adapter: &str) -> Result<std::borrow::Cow<'_, ProfileConfig>, ModelError> {
        if !matches!(
            self.profile.adapter.as_str(),
            "openai-compat" | "sglang-omni"
        ) {
            return Ok(std::borrow::Cow::Borrowed(&self.profile));
        }
        let mut profile = self.profile.clone();
        profile.endpoint = Some(profile.endpoint_url()?.to_owned());
        profile.api_key_env = profile.credential_env().map(str::to_owned);
        profile.adapter = adapter.into();
        Ok(std::borrow::Cow::Owned(profile))
    }

    fn key(&self) -> Option<&str> {
        self.key.as_ref().map(|key| key.0.as_str())
    }
}

/// Resolve credentials and construct each selected gateway once. A caller
/// can build a replacement bundle before dropping the currently active one.
pub fn build_models(config: &RoutingConfig) -> Result<ModelBundle, ModelError> {
    let routes = &config.routing;
    let mut active = BTreeMap::new();
    for name in [&routes.speech, &routes.brain, &routes.motor, &routes.verify] {
        if active.contains_key(name) {
            continue;
        }
        let profile = config.profile(name)?;
        validate(&profile)?;
        let key = resolve_key(name, &profile)?;
        let gateway = if profile.adapter == "aggregate" {
            Some(aggregate::Gateway::new(
                &profile,
                key.as_ref().map(|k| k.0.as_str()),
                Billing::default(),
                None,
            )?)
        } else {
            None
        };
        active.insert(
            name,
            Selected {
                profile,
                key,
                gateway,
                billing: Billing::default(),
                vision: brain::Vision::default(),
            },
        );
    }
    let selected = &active[&routes.verify];
    let profile = selected.for_role("cloud-verify")?;
    let verifier: Arc<dyn Verify> = match &selected.gateway {
        Some(g) => g.with_verify_roi(config.verify_roi),
        None if profile.adapter == "disabled" => {
            if config.verify_roi.is_some() {
                return Err(ModelError::Config(
                    "A verification region requires a local verification policy".into(),
                ));
            }
            Arc::new(DisabledVerify)
        }
        None => verify::policy(&profile, selected.key(), config.verify_roi)?,
    };
    assemble_bundle(
        &active[&routes.speech],
        &active[&routes.brain],
        &active[&routes.motor],
        Arc::new(NoopDecider),
        verifier,
        !matches!(profile.adapter.as_str(), "disabled" | "os"),
        false,
    )
}

pub fn build_models_for_app(
    app: &crate::config::AppConfig,
    store: &dyn crate::config::CredentialsStore,
) -> Result<ModelBundle, ModelError> {
    super::RoutePlan::resolve(app, &super::Catalog::builtin())?.bind(app, store, None)
}

impl super::RoutePlan {
    pub fn bind(
        &self,
        app: &crate::config::AppConfig,
        store: &dyn crate::config::CredentialsStore,
        meter: Option<SessionMeter>,
    ) -> Result<ModelBundle, ModelError> {
        app.validate()?;
        let meter = meter.unwrap_or_else(|| SessionMeter::new(app.control.max_session_micro_usd));
        let pending = Arc::default();
        let mut gateways: BTreeMap<(String, Option<String>), Arc<aggregate::Gateway>> =
            BTreeMap::new();
        let mut select = |route: &super::ResolvedRoute| -> Result<Selected, ModelError> {
            let mut provider = app
                .providers
                .get(&route.provider_name)
                .ok_or_else(|| ModelError::Config("Unknown route provider".into()))?
                .clone();
            provider.model = route.model.clone();
            provider.endpoint = Some(route.endpoint.0.clone());
            if let super::CredentialRef::EnvVar(var)
            | super::CredentialRef::Stored {
                env_override: Some(var),
                ..
            } = &route.credential
            {
                provider.api_key_env = Some(var.clone());
            }
            let vision = brain::Vision::from(&provider);
            let aggregate_image_limit = provider.vision_max_edge.map(|_| vision.vision_max_edge);
            let mut profile = provider.profile();
            profile.adapter = match (route.protocol, route.engine) {
                (WireProtocol::OpenAiChat, EnginePresetId::DeepSeek) => "deepseek-chat",
                (protocol, _) => protocol.profile_adapter(),
            }
            .into();
            validate(&profile)?;
            let key = store
                .resolve(&provider)?
                .0
                .map(|s| Secret(s.expose().to_owned()));
            let billing = Billing::new(route, &meter, &pending);
            let gateway = if route.protocol == WireProtocol::Aggregate {
                let slot = (route.provider_name.clone(), route.model.clone());
                Some(match gateways.entry(slot) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry
                        .insert(aggregate::Gateway::new(
                            &profile,
                            key.as_ref().map(|s| s.0.as_str()),
                            billing.clone(),
                            aggregate_image_limit,
                        )?)
                        .clone(),
                })
            } else {
                None
            };
            Ok(Selected {
                profile,
                key,
                gateway,
                billing,
                vision,
            })
        };

        let speech = match &self.speech {
            SpeechPlan::Disabled => Selected::builtin("disabled"),
            SpeechPlan::Passthrough => Selected::builtin("passthrough"),
            SpeechPlan::Remote(r) => select(r)?,
        };
        let brain = match &self.brain {
            BrainPlan::Disabled => Selected::builtin("disabled"),
            BrainPlan::Remote(r) => select(r)?,
        };
        let motor = match &self.motor {
            MotorPlan::Direct => Selected::builtin("direct"),
            MotorPlan::Remote(r) => select(r)?,
        };
        let local = LocalDecider {
            wake_words: if app.control.wake_enabled {
                app.control.wake_words.clone()
            } else {
                Vec::new()
            },
        };
        let mut remote = None;
        let decider: Arc<dyn Decider> = match &self.decide {
            DecisionPlan::Disabled => Arc::new(NoopDecider),
            DecisionPlan::Local => Arc::new(local),
            DecisionPlan::Composite {
                remote: route,
                local_first,
            } => {
                let adapter = select(route)?;
                let client =
                    decider::bind(&adapter.profile, adapter.key(), adapter.billing.clone())?;
                remote = Some((route, client.clone()));
                if *local_first {
                    Arc::new(decider::CompositeDecider::new(local, Some(client)))
                } else {
                    client
                }
            }
        };

        let roi = app.control.verify_roi;
        let verifier: Arc<dyn Verify> = match &self.verify {
            VerificationPlan::Disabled => Arc::new(DisabledVerify),
            VerificationPlan::OsOnly => Arc::new(verify::Os(roi)),
            VerificationPlan::Remote(route) | VerificationPlan::OsThenRemote(route) => {
                if !route.capabilities.decision_vision {
                    return Err(ModelError::Config(
                        "Verification requires a visual decision route".into(),
                    ));
                }
                if route.protocol == WireProtocol::Aggregate {
                    select(route)?.gateway.unwrap().with_verify_roi(roi)
                } else {
                    // Share the actual wire client. The verifier has already checked
                    // local evidence, including the distinction between explicit and automatic ROIs.
                    let client = if let Some((_, shared)) = remote.filter(|(r, _)| *r == route) {
                        shared
                    } else {
                        let adapter = select(route)?;
                        decider::bind(&adapter.profile, adapter.key(), adapter.billing.clone())?
                    };
                    Arc::new(verify::Visual {
                        decider: client,
                        os_first: matches!(self.verify, VerificationPlan::OsThenRemote(_)),
                        roi,
                    })
                }
            }
        };
        assemble_bundle(
            &speech,
            &brain,
            &motor,
            decider,
            verifier,
            !matches!(
                self.verify,
                VerificationPlan::Disabled | VerificationPlan::OsOnly
            ),
            app.control.action_block_enabled,
        )
    }
}

fn assemble_bundle(
    speech_route: &Selected,
    brain_route: &Selected,
    motor_route: &Selected,
    decider: Arc<dyn Decider>,
    verify: Arc<dyn Verify>,
    visual_verification: bool,
    blocks: bool,
) -> Result<ModelBundle, ModelError> {
    let speech_profile = speech_route.for_role("openai-transcribe")?;
    let brain_profile = brain_route.for_role("openai-compat")?;
    let motor_profile = motor_route.for_role("openai-grounding")?;
    let motor_mode = match motor_profile.adapter.as_str() {
        "direct" => brain::MotorMode::Direct,
        "openai-grounding" | "vla-msgpack" => brain::MotorMode::Grounded,
        _ => brain::MotorMode::Unspecified,
    };
    let speech: Arc<dyn super::Speech> = match &speech_route.gateway {
        Some(g) => g.clone(),
        None if speech_profile.adapter == brain_profile.adapter
            && matches!(
                speech_profile.adapter.as_str(),
                "gemini-live" | "openai-realtime"
            ) =>
        {
            let same_route = if speech_profile.adapter == "gemini-live" {
                brain::gemini_live::route(&speech_profile)?
                    == brain::gemini_live::route(&brain_profile)?
            } else {
                wire::realtime::route(&speech_profile)? == wire::realtime::route(&brain_profile)?
            };
            if !same_route {
                return Err(ModelError::Config("Gemini Live or Realtime speech and brain must use the same endpoint and model. Select passthrough for microphone input.".into()));
            }
            Arc::new(speech::Passthrough)
        }
        None => speech::bind(
            &speech_profile,
            speech_route.key(),
            speech_route.billing.clone(),
        )?,
    };

    let key = brain_route.key();
    let billing = brain_route.billing.clone();
    let vision = brain_route.vision.clone();
    let protocol = brain_route
        .billing
        .route()
        .map(|r| r.protocol)
        .or_else(|| WireProtocol::from_name(&brain_profile.adapter));
    let live = matches!(
        protocol,
        Some(
            WireProtocol::GeminiLive
                | WireProtocol::DashScopeRealtime
                | WireProtocol::OpenAiRealtime
                | WireProtocol::Aggregate
        )
    );
    let brain: Arc<dyn super::Brain> = match protocol {
        Some(WireProtocol::Aggregate) => brain_route
            .gateway
            .as_ref()
            .unwrap()
            .brain(motor_mode, blocks),
        Some(WireProtocol::OpenAiRealtime) => Arc::new(
            wire::realtime::OpenAiRealtime::client(&brain_profile, key, motor_mode, false)?
                .with_vision(vision)
                .routed(billing, blocks),
        ),
        Some(WireProtocol::DashScopeRealtime) => Arc::new(
            brain::qwen_omni_realtime::DashScopeRealtime::client(&brain_profile, key, motor_mode)?
                .with_vision(vision)
                .routed(billing, blocks),
        ),
        Some(WireProtocol::GeminiLive) => Arc::new(
            brain::gemini_live::Live::with_motor(&brain_profile, key, motor_mode)?
                .with_vision(vision)
                .routed(billing, blocks),
        ),
        Some(WireProtocol::GeminiHttp) => Arc::new(
            brain::gemini_http::GeminiHttp::new(&brain_profile, key, motor_mode, vision)?
                .routed(billing, blocks),
        ),
        Some(WireProtocol::OpenAiResponses) => Arc::new(
            brain::responses::Responses::new(&brain_profile, key, motor_mode, vision)?
                .routed(billing, blocks),
        ),
        _ if brain_profile.adapter == "disabled" => brain::build(&brain_profile, None)?,
        _ => Arc::new(
            brain::chat::Chat::new_with_motor(&brain_profile, key, motor_mode, vision)?
                .routed(billing, blocks),
        ),
    };
    Ok(ModelBundle {
        speech,
        brain,
        decider,
        verify,
        motor: match &motor_route.gateway {
            Some(g) => g.clone(),
            None => motor::bind(
                &motor_profile,
                motor_route.key(),
                motor_route.billing.clone(),
            )?,
        },
        capabilities: ModelCapabilities {
            speech_input: speech_profile.adapter != "disabled",
            brain_audio_input: live,
            brain_audio_output: live,
            brain_video: live,
            continuous_motor: matches!(motor_profile.adapter.as_str(), "vla-msgpack" | "aggregate"),
            visual_verification,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_credentials_are_redacted() {
        assert_eq!(format!("{:?}", Secret("hidden".into())), "[REDACTED]");
    }
}
