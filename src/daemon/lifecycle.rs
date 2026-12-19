use serde::{Deserialize, Serialize};

use super::{GrantOwner, JobRef, UplinkCapabilities};
use crate::{
    config::{HudAnchor, HudStyle, SkinId, UplinkKind},
    control::{ActionPacing, ControlStatus, ExecutionMode},
    i18n::Locale,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceMetadata {
    pub pid: u32,
    pub nonce: uuid::Uuid,
    pub protocol_version: u32,
}

/// One coherent snapshot for the resident session's watch channel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettings {
    pub revision: u64,
    pub mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub motion_trail: bool,
    pub skin: SkinId,
    pub locale: Locale,
    pub hud_anchor: HudAnchor,
    pub hud_style: HudStyle,
    pub muted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettingsPatch {
    pub mode: Option<ExecutionMode>,
    pub pacing: Option<ActionPacing>,
    pub motion_trail: Option<bool>,
    pub skin: Option<SkinId>,
    pub locale: Option<Locale>,
    pub hud_anchor: Option<HudAnchor>,
    pub hud_style: Option<HudStyle>,
    pub muted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkInfo {
    pub name: String,
    pub kind: UplinkKind,
    pub capabilities: UplinkCapabilities,
    pub active_job: Option<JobRef>,
    pub permission_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub session: ControlStatus,
    pub grant_owner: Option<GrantOwner>,
    #[serde(default)]
    pub settings: RuntimeSettings,
    #[serde(default)]
    pub active_route: Option<String>,
    #[serde(default)]
    pub active_jobs: usize,
    #[serde(default)]
    pub permission_pending: bool,
    #[serde(default)]
    pub capture_regions: bool,
    #[serde(default)]
    pub instance: Option<InstanceMetadata>,
}
