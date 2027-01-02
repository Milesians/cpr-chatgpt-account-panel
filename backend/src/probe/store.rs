//! 探测设置、历史与单次记录，存在插件私有状态里
//!
//! - `settings/schedules`：每个账号每种方法的自动探测开关、模型与间隔
//! - `history/<账号>/<方法>`：当前判定、TG 待发队列，和这种方法 30 天的探测历史：最近
//!   [`series::RAW_HOURS`] 小时（至少 [`series::RAW_KEEP`] 条）逐条保存，更早的按小时只记次数
//!   （见 [`crate::probe::series`]）。旧版只有逐条摘要，读的时候照样能用，下次写入时压缩。
//!   超过 [`HISTORY_MAX_BYTES`] 时先去掉旧摘要的理由，再把最旧的逐条摘要并进按小时汇总
//!   （宿主单条私有状态最多 256 KiB）
//! - `runs/<记录 ID>`：单次探测的详情，每个账号每种方法只留最近 [`DETAIL_KEEP`] 条
//!
//! 私有状态只有按键读写，没有列表；摘要里记着哪些详情还在，清理时据此删除。
//! 凭据和票都不进状态。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gateway_plugin_sdk::{ErrorCode, PluginFault, client::HostClient};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::probe::fingerprint::Challenge;
use crate::probe::health::{
    AutoLoginNotice, AutoSignOutNotice, Blocked, Health, HealthView, NoticeKind, Notification,
};
use crate::probe::host;
use crate::probe::modeltrace::{Completion, ModelTraceResult};
use crate::probe::series::{self, Bucket, HOUR_MS};
use crate::probe::turnstate::TurnStateResult;
use crate::probe::verdict::{Level, UpstreamError, Verdict};

const SETTINGS: &str = "settings";
const SCHEDULES: &str = "schedules";
const GROUPS: &str = "groups";
const GROUPS_STATE: &str = "groups_state";
const DEGRADED_SIGNOUT: &str = "degraded_signout";
const DEGRADED_SIGNOUT_STATE: &str = "degraded_signout_state";
const KNOWN_ACCOUNTS: &str = "known_accounts";
const HISTORY: &str = "history";
const RUNS: &str = "runs";

/// 摘要保留的时间
pub const HISTORY_DAYS: i64 = 30;
/// 账号从 CPR 删除后保留私有状态的宽限期（天），避免瞬时波动误删
pub const ORPHAN_RETENTION_MS: i64 = 7 * DAY_MS;
const SWEEP_INTERVAL_MS: i64 = DAY_MS;
const MAX_PURGE_PER_SWEEP: usize = 20;
/// 每个账号每种方法保留详情的条数
pub const DETAIL_KEEP: usize = 50;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// 一个账号一种方法的历史记录编码后最多多少字节。宿主单条上限 256 KiB，留出余量
pub const HISTORY_MAX_BYTES: usize = 240 * 1024;

/// 探测方法
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    Turnstate,
    Modeltrace,
}

impl Method {
    /// 按发起顺序：便宜的在前
    pub const ALL: [Self; 2] = [Self::Turnstate, Self::Modeltrace];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Turnstate => "turnstate",
            Self::Modeltrace => "modeltrace",
        }
    }

    /// 只有测票支持自动探测；ModelTrace 只手动探测（用户 2026-11-02）
    #[must_use]
    pub const fn schedulable(self) -> bool {
        matches!(self, Self::Turnstate)
    }

    #[must_use]
    pub const fn default_model(self) -> &'static str {
        match self {
            Self::Turnstate => "gpt-6-luna",
            Self::Modeltrace => "gpt-6.1-sol",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Turnstate => "测票",
            Self::Modeltrace => "ModelTrace",
        }
    }
}

/// 一种方法的自动探测设置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodSchedule {
    pub enabled: bool,
    pub model: String,
    pub interval_minutes: u32,
}

impl Default for MethodSchedule {
    fn default() -> Self {
        Self {
            enabled: false,
            model: String::new(),
            interval_minutes: 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSchedule {
    #[serde(default = "turnstate_schedule")]
    pub turnstate: MethodSchedule,
    #[serde(default = "modeltrace_schedule")]
    pub modeltrace: MethodSchedule,
}

fn turnstate_schedule() -> MethodSchedule {
    MethodSchedule {
        model: Method::Turnstate.default_model().into(),
        ..MethodSchedule::default()
    }
}
fn modeltrace_schedule() -> MethodSchedule {
    MethodSchedule {
        model: Method::Modeltrace.default_model().into(),
        ..MethodSchedule::default()
    }
}

impl Default for AccountSchedule {
    fn default() -> Self {
        Self {
            turnstate: turnstate_schedule(),
            modeltrace: modeltrace_schedule(),
        }
    }
}

impl AccountSchedule {
    #[must_use]
    pub const fn get(&self, method: Method) -> &MethodSchedule {
        match method {
            Method::Turnstate => &self.turnstate,
            Method::Modeltrace => &self.modeltrace,
        }
    }

    pub const fn get_mut(&mut self, method: Method) -> &mut MethodSchedule {
        match method {
            Method::Turnstate => &mut self.turnstate,
            Method::Modeltrace => &mut self.modeltrace,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Schedules {
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountSchedule>,
}

/// 批量配置只修改显式提交的字段，未选中的方法和账号保持原值。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulePatch {
    pub enabled: Option<bool>,
    pub model: Option<String>,
    pub interval_minutes: Option<u32>,
}

/// 记录状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Done,
    Failed,
}

/// 历史里的一条摘要
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub model: String,
    /// manual 或 auto
    pub trigger: String,
    pub started_ms: i64,
    #[serde(default)]
    pub finished_ms: i64,
    pub status: Status,
    /// 完成时的判定；失败时为空
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Level>,
    /// 判定理由或失败原因
    #[serde(default)]
    pub reason: String,
    /// 详情还在 `runs` 里
    #[serde(default)]
    pub detail: bool,
}

/// 测票确认变为降智后待执行的自动登出事件
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDegradedSignOut {
    pub run_id: String,
    pub from: Level,
    pub model: String,
    pub at_ms: i64,
}

/// 异常/降智移组前记下的原 CPR 分组与权重快照；恢复正常并还原后清除
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousGroupSnapshot {
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight_rule_id: Option<String>,
}

/// 读取自动分组所需的账号当前状态与快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSnapshot {
    pub level: Level,
    pub grouped_level: Option<Level>,
    pub grouped_plan: Option<String>,
    pub grouped_previous: Option<PreviousGroupSnapshot>,
}

/// 一轮 `reconcile` 并发预读的测票状态轻量投影，供受阻跟踪、降智自动登出、
/// 自动重登、TG 通知派发、自动分组与超时清理共享，避免同一轮反复读整份历史
#[derive(Debug, Clone)]
pub struct TurnstateMeta {
    pub group: GroupSnapshot,
    pub blocked: Option<Blocked>,
    pub has_pending_degraded_signout: bool,
    pub has_notifications: bool,
    pub latest_failed_summary: Option<Summary>,
    pub last_started_ms: Option<i64>,
    pub stale_running_ids: Vec<String>,
}

/// 已追踪账号清单，用于延迟清理从 CPR 删除的孤儿私有状态记录
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownAccounts {
    #[serde(default)]
    pub last_sweep_ms: i64,
    #[serde(default)]
    pub seen: BTreeSet<String>,
    #[serde(default)]
    pub missing_since: BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct History {
    /// 最近的逐条摘要，旧的在前
    #[serde(default)]
    runs: Vec<Summary>,
    /// 更早的按小时汇总，旧的在前；旧版没有
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hours: Vec<Bucket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health: Option<Health>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notifications: Vec<Notification>,
    #[serde(default)]
    notifications_dropped: u32,
    /// 自动分组上次按哪个当前判定调整过；没有表示还没记下起点
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grouped_level: Option<Level>,
    /// 自动分组上次按哪个账号类型调整过；旧版数据为空，读取时按当前类型平滑补记
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grouped_plan: Option<String>,
    /// 异常/降智移组前记录的原 CPR 分组与权重快照
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grouped_previous: Option<PreviousGroupSnapshot>,
    /// 自动测票正因为账号本身的问题受阻（只记在测票的历史里）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blocked: Option<Blocked>,
    /// 测票确认变为降智后待消费的自动登出任务（原子写入、原子取出，防重复执行）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_degraded_signout: Option<PendingDegradedSignOut>,
}

impl History {
    /// 把逐条摘要压到最近 [`series::RAW_HOURS`] 小时（至少留最近 [`series::RAW_KEEP`] 条），
    /// 更早的并进按小时汇总；丢掉 [`HISTORY_DAYS`] 天前的。返回被并掉、该删的详情 ID
    fn compact(&mut self, now: i64) -> Vec<String> {
        let cutoff = now - HISTORY_DAYS * DAY_MS;
        let raw_since = now - series::RAW_HOURS * HOUR_MS;
        let keep_from = self.runs.len().saturating_sub(series::RAW_KEEP);
        let mut expired = Vec::new();
        let mut kept = Vec::with_capacity(self.runs.len());
        for (i, s) in std::mem::take(&mut self.runs).into_iter().enumerate() {
            // 进行中的留给维护任务标成中断
            if s.status == Status::Running
                || s.started_ms >= raw_since
                || (i >= keep_from && s.started_ms >= cutoff)
            {
                kept.push(s);
                continue;
            }
            if s.detail {
                expired.push(s.id.clone());
            }
            if s.started_ms >= cutoff {
                series::fold(&mut self.hours, &s);
            }
        }
        self.runs = kept;
        let first_hour = series::floor(cutoff, HOUR_MS);
        self.hours.retain(|b| b.at >= first_hour);
        expired
    }

    fn health_view(&self) -> HealthView {
        HealthView {
            health: self
                .health
                .clone()
                .unwrap_or_else(|| Health::from_history(&self.runs)),
            notification_pending: self.notifications.len(),
            notification_error: self.notifications.iter().find_map(|n| n.last_error.clone()),
            notifications_dropped: self.notifications_dropped,
        }
    }

    fn observe(&mut self, summary: &Summary, notifications: bool, capture_degraded_signout: bool) {
        let health = self
            .health
            .get_or_insert_with(|| Health::from_history(&self.runs));
        let transition = health.observe(summary);
        if let Some((from, to)) = transition {
            if to == Level::Degraded && capture_degraded_signout {
                self.pending_degraded_signout = Some(PendingDegradedSignOut {
                    run_id: summary.id.clone(),
                    from,
                    model: summary.model.clone(),
                    at_ms: summary.finished_ms,
                });
            } else if to == Level::Ok {
                self.pending_degraded_signout = None;
            }
        }
        if !notifications {
            self.notifications.clear();
            return;
        }
        if let Some((from, to)) = transition {
            // A fresh healthy baseline is not a recovery notification, and
            // 降智 ↔ 疑似 stays abnormal: only crossing normal/abnormal alerts.
            if (from == Level::Unknown && to == Level::Ok) || (from.abnormal() && to.abnormal()) {
                return;
            }
            self.enqueue(Notification {
                id: summary.id.clone(),
                kind: NoticeKind::Verdict,
                from,
                to,
                model: summary.model.clone(),
                at_ms: summary.finished_ms,
                blocked: None,
                auto_login: None,
                auto_sign_out: None,
                attempts: 0,
                retry_at_ms: 0,
                last_error: None,
            });
        }
    }

    /// 放进 TG 待发队列；最多留 32 条，超出丢最旧的
    fn enqueue(&mut self, notification: Notification) {
        if self.notifications.len() == 32 {
            self.notifications.remove(0);
            self.notifications_dropped = self.notifications_dropped.saturating_add(1);
        }
        self.notifications.push(notification);
    }
}

/// 页面分步发起的 ModelTrace 在完成前保存的题目和已收到的回答
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub challenges: Vec<Challenge>,
    pub completions: Vec<Completion>,
}

/// 单次探测的详情
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub account_id: String,
    pub method: Method,
    pub model: String,
    pub trigger: String,
    pub started_ms: i64,
    #[serde(default)]
    pub finished_ms: i64,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<UpstreamError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turnstate: Option<TurnStateResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modeltrace: Option<ModelTraceResult>,
    /// 只在进行中的 ModelTrace 上有，完成后删掉（回答原文不长期保存）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
}

impl Run {
    #[must_use]
    pub fn summary(&self) -> Summary {
        Summary {
            id: self.id.clone(),
            model: self.model.clone(),
            trigger: self.trigger.clone(),
            started_ms: self.started_ms,
            finished_ms: self.finished_ms,
            status: self.status,
            level: self.verdict.as_ref().map(|v| v.level),
            reason: match (&self.verdict, &self.error) {
                (Some(v), _) => v.reason.clone(),
                (None, Some(e)) => e.to_string(),
                (None, None) => String::new(),
            },
            detail: true,
        }
    }
}

fn history_key(account_id: &str, method: Method) -> String {
    format!("{account_id}/{}", method.as_str())
}

fn json_len<T: Serialize>(value: &T) -> Result<usize, PluginFault> {
    serde_json::to_vec(value)
        .map(|v| v.len())
        .map_err(|_| PluginFault::new(ErrorCode::Fault, "记录编码失败"))
}

/// 把历史压到 [`HISTORY_MAX_BYTES`] 以内：先从最旧的开始去掉没有详情的摘要的理由，
/// 还不够就把最旧的逐条摘要按 15 分钟并进汇总（进行中的不动），次数不丢。返回被并掉、该删的详情 ID
fn fit(history: &mut History) -> Result<Vec<String>, PluginFault> {
    let mut expired = Vec::new();
    let mut len = json_len(history)?;
    if len <= HISTORY_MAX_BYTES {
        return Ok(expired);
    }
    for s in &mut history.runs {
        if len <= HISTORY_MAX_BYTES {
            break;
        }
        if !s.detail && !s.reason.is_empty() {
            // 编码后的字符串去掉两侧引号就是省下的字节
            len -= json_len(&s.reason)? - 2;
            s.reason.clear();
        }
    }
    while len > HISTORY_MAX_BYTES {
        let mut dropped = false;
        let mut i = 0;
        while i < history.runs.len() && len > HISTORY_MAX_BYTES {
            if history.runs[i].status == Status::Running {
                i += 1;
                continue;
            }
            let s = history.runs.remove(i);
            // 摘要本身加上分隔它的逗号；并进汇总多出的字节由下面的实际编码核对
            len = len.saturating_sub(json_len(&s)? + 1);
            // 逐条摘要都还在 48 小时内，按 15 分钟汇总，24 小时时间条的格子仍然准确
            series::fold_fine(&mut history.hours, &s);
            if s.detail {
                expired.push(s.id);
            }
            dropped = true;
        }
        // 估算可能有出入，按实际编码再核一次
        len = json_len(history)?;
        if !dropped {
            break;
        }
    }
    Ok(expired)
}

/// 写入历史前压到上限以内；被丢掉的摘要的详情一并删除
async fn put_history(
    host: &HostClient,
    key: &str,
    history: &mut History,
    version: Option<u64>,
    expired: &mut Vec<String>,
) -> Result<(), PluginFault> {
    expired.extend(fit(history)?);
    host::state_put(host, HISTORY, key, encode(&*history)?, version)
        .await
        .map(|_| ())
}

async fn delete_runs(host: &HostClient, ids: Vec<String>) -> Result<(), PluginFault> {
    for id in ids {
        if let Some((_, v)) = run(host, &id).await? {
            let _ = host::state_delete(host, RUNS, &id, v).await;
        }
    }
    Ok(())
}

fn encode<T: Serialize>(value: &T) -> Result<Value, PluginFault> {
    serde_json::to_value(value).map_err(|_| PluginFault::new(ErrorCode::Fault, "记录编码失败"))
}

/// 读全部自动探测设置和它的版本
///
/// # Errors
/// 回调失败时返回错误
pub async fn schedules(host: &HostClient) -> Result<(Schedules, Option<u64>), PluginFault> {
    let (mut schedules, version): (Schedules, _) =
        match host::state_get(host, SETTINGS, SCHEDULES).await? {
            Some(record) => (
                serde_json::from_value(record.value).unwrap_or_default(),
                Some(record.version),
            ),
            None => (Schedules::default(), None),
        };
    for account in schedules.accounts.values_mut() {
        for method in Method::ALL {
            let schedule = account.get_mut(method);
            if schedule.model.is_empty() {
                schedule.model = method.default_model().into();
            }
            // 旧版保存的 ModelTrace 自动探测开关作废
            if !method.schedulable() {
                schedule.enabled = false;
            }
        }
    }
    Ok((schedules, version))
}

/// 读自动分组设置和它的版本
///
/// # Errors
/// 回调失败时返回错误
pub async fn group_config(
    host: &HostClient,
) -> Result<(crate::probe::groups::GroupConfig, Option<u64>), PluginFault> {
    Ok(match host::state_get(host, SETTINGS, GROUPS).await? {
        Some(record) => (
            serde_json::from_value(record.value).unwrap_or_default(),
            Some(record.version),
        ),
        None => (crate::probe::groups::GroupConfig::default(), None),
    })
}

/// 读自动分组运行状态（自建分组 ID、最近状态与变更记录）
///
/// # Errors
/// 回调失败时返回错误
pub async fn group_runtime_state(
    host: &HostClient,
) -> Result<(crate::probe::groups::GroupRuntimeState, Option<u64>), PluginFault> {
    Ok(match host::state_get(host, SETTINGS, GROUPS_STATE).await? {
        Some(record) => (
            serde_json::from_value(record.value).unwrap_or_default(),
            Some(record.version),
        ),
        None => (crate::probe::groups::GroupRuntimeState::default(), None),
    })
}

/// 保存自动分组运行状态，并发冲突时重读合并并重试
///
/// # Errors
/// 回调失败或一直冲突时返回错误
pub async fn save_group_runtime_state(
    host: &HostClient,
    state: &crate::probe::groups::GroupRuntimeState,
) -> Result<(), PluginFault> {
    for _ in 0..5 {
        let (existing, version) = group_runtime_state(host).await?;
        let mut merged = state.clone();
        merged.owned_group_ids.extend(existing.owned_group_ids);
        match host::state_put(host, SETTINGS, GROUPS_STATE, encode(&merged)?, version).await {
            Ok(_) => return Ok(()),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "分组运行状态被同时修改，请重试",
    ))
}

/// 改自动分组设置；`change` 拒绝时不写入，并发修改时重读再改
///
/// # Errors
/// 回调失败或一直冲突时返回错误
pub async fn update_group_config(
    host: &HostClient,
    mut change: impl FnMut(&mut crate::probe::groups::GroupConfig) -> Result<(), String>,
) -> Result<Result<(), String>, PluginFault> {
    for _ in 0..5 {
        let (mut config, version) = group_config(host).await?;
        if let Err(reason) = change(&mut config) {
            return Ok(Err(reason));
        }
        match host::state_put(host, SETTINGS, GROUPS, encode(&config)?, version).await {
            Ok(_) => return Ok(Ok(())),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "设置被同时修改，请重试",
    ))
}

/// 读降智自动登出统一配置和它的版本
///
/// # Errors
/// 回调失败时返回错误
pub async fn degraded_signout_config(
    host: &HostClient,
) -> Result<
    (
        crate::probe::degraded_signout::DegradedSignOutConfig,
        Option<u64>,
    ),
    PluginFault,
> {
    Ok(
        match host::state_get(host, SETTINGS, DEGRADED_SIGNOUT).await? {
            Some(record) => (
                serde_json::from_value(record.value).unwrap_or_default(),
                Some(record.version),
            ),
            None => (
                crate::probe::degraded_signout::DegradedSignOutConfig::default(),
                None,
            ),
        },
    )
}

/// 改降智自动登出统一配置；`change` 拒绝时不写入，并发修改时重读再改
///
/// # Errors
/// 回调失败或一直冲突时返回错误
pub async fn update_degraded_signout_config(
    host: &HostClient,
    mut change: impl FnMut(
        &mut crate::probe::degraded_signout::DegradedSignOutConfig,
    ) -> Result<(), String>,
) -> Result<Result<crate::probe::degraded_signout::DegradedSignOutConfig, String>, PluginFault> {
    for _ in 0..5 {
        let (mut config, version) = degraded_signout_config(host).await?;
        if let Err(reason) = change(&mut config) {
            return Ok(Err(reason));
        }
        match host::state_put(host, SETTINGS, DEGRADED_SIGNOUT, encode(&config)?, version).await {
            Ok(_) => return Ok(Ok(config)),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "设置被同时修改，请重试",
    ))
}

/// 读降智自动登出运行记录和它的版本
///
/// # Errors
/// 回调失败时返回错误
pub async fn degraded_signout_state(
    host: &HostClient,
) -> Result<
    (
        crate::probe::degraded_signout::DegradedSignOutState,
        Option<u64>,
    ),
    PluginFault,
> {
    Ok(
        match host::state_get(host, SETTINGS, DEGRADED_SIGNOUT_STATE).await? {
            Some(record) => (
                serde_json::from_value(record.value).unwrap_or_default(),
                Some(record.version),
            ),
            None => (
                crate::probe::degraded_signout::DegradedSignOutState::default(),
                None,
            ),
        },
    )
}

/// 更新降智自动登出运行记录，并发冲突时重读再改
///
/// # Errors
/// 回调失败或一直冲突时返回错误
pub async fn update_degraded_signout_state(
    host: &HostClient,
    mut change: impl FnMut(&mut crate::probe::degraded_signout::DegradedSignOutState),
) -> Result<(), PluginFault> {
    for _ in 0..5 {
        let (mut state, version) = degraded_signout_state(host).await?;
        change(&mut state);
        match host::state_put(
            host,
            SETTINGS,
            DEGRADED_SIGNOUT_STATE,
            encode(&state)?,
            version,
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "自动登出记录被同时修改，请重试",
    ))
}

/// 改一个账号一种方法的设置；并发修改时重读再改
///
/// # Errors
/// 回调失败时返回错误
pub async fn update_schedule(
    host: &HostClient,
    account_id: &str,
    method: Method,
    schedule: MethodSchedule,
) -> Result<AccountSchedule, PluginFault> {
    for _ in 0..5 {
        let (mut all, version) = schedules(host).await?;
        let account = all.accounts.entry(account_id.to_owned()).or_default();
        *account.get_mut(method) = schedule.clone();
        let updated = account.clone();
        if updated == AccountSchedule::default() {
            all.accounts.remove(account_id);
        }
        match host::state_put(host, SETTINGS, SCHEDULES, encode(&all)?, version).await {
            Ok(_) => return Ok(updated),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "设置被同时修改，请重试",
    ))
}

/// 同一次 CAS 写入所有选中账号，冲突时重读，避免部分账号被修改。
///
/// # Errors
/// 私有状态操作失败或连续版本冲突时返回错误。
pub async fn update_schedules(
    host: &HostClient,
    account_ids: &[String],
    method: Method,
    patch: &SchedulePatch,
) -> Result<(), PluginFault> {
    for _ in 0..5 {
        let (mut all, version) = schedules(host).await?;
        for id in account_ids {
            let account = all.accounts.entry(id.clone()).or_default();
            let schedule = account.get_mut(method);
            if let Some(enabled) = patch.enabled {
                schedule.enabled = enabled;
            }
            if let Some(model) = &patch.model {
                schedule.model.clone_from(model);
            }
            if let Some(interval) = patch.interval_minutes {
                schedule.interval_minutes = interval;
            }
            if *account == AccountSchedule::default() {
                all.accounts.remove(id);
            }
        }
        match host::state_put(host, SETTINGS, SCHEDULES, encode(&all)?, version).await {
            Ok(_) => return Ok(()),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "设置被同时修改，请重试",
    ))
}

/// 一个账号一种方法的摘要，旧的在前
///
/// # Errors
/// 回调失败时返回错误
pub async fn history(
    host: &HostClient,
    account_id: &str,
    method: Method,
) -> Result<Vec<Summary>, PluginFault> {
    Ok(history_record(host, account_id, method).await?.0.runs)
}

/// 展示用的历史：最近的逐条摘要（旧的在前）、更早的按小时汇总，和测票的当前判定
#[derive(Debug, Clone, Default)]
pub struct HistoryView {
    pub runs: Vec<Summary>,
    pub buckets: Vec<Bucket>,
    pub health: Option<HealthView>,
    pub blocked: Option<Blocked>,
}

/// 读一个账号一种方法的历史，按现在压缩（只在内存里，不写回）
///
/// # Errors
/// 回调失败时返回错误
pub async fn history_view(
    host: &HostClient,
    account_id: &str,
    method: Method,
) -> Result<HistoryView, PluginFault> {
    let (mut history, _) = history_record(host, account_id, method).await?;
    let health = (method == Method::Turnstate).then(|| history.health_view());
    history.compact(crate::clock::now_ms());
    Ok(HistoryView {
        runs: history.runs,
        buckets: history.hours,
        health,
        blocked: history.blocked,
    })
}

/// 账号测票现在记着的受阻状态
///
/// # Errors
/// 回调失败时返回错误
pub async fn blocked(host: &HostClient, account_id: &str) -> Result<Option<Blocked>, PluginFault> {
    Ok(history_record(host, account_id, Method::Turnstate)
        .await?
        .0
        .blocked)
}

/// 改受阻状态；`notice` 有值且开着 TG 通知时同一次写入放进待发队列
///
/// # Errors
/// 回调失败或一直冲突时返回错误
pub async fn set_blocked(
    host: &HostClient,
    account_id: &str,
    next: Option<Blocked>,
    notice: Option<NoticeKind>,
    notifications: bool,
) -> Result<(), PluginFault> {
    let key = history_key(account_id, Method::Turnstate);
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        let previous = history.blocked.clone();
        history.blocked.clone_from(&next);
        if let (Some(kind), true) = (notice, notifications) {
            let health = history
                .health
                .clone()
                .unwrap_or_else(|| Health::from_history(&history.runs));
            // 恢复通知带上受阻时的原因和开始时间
            let about = next.clone().or(previous);
            let at_ms = crate::clock::now_ms();
            history.enqueue(Notification {
                id: format!("{}-{at_ms}", kind_name(kind)),
                kind,
                from: health.level,
                to: health.level,
                model: health.model,
                at_ms,
                blocked: about,
                auto_login: None,
                auto_sign_out: None,
                attempts: 0,
                retry_at_ms: 0,
                last_error: None,
            });
        }
        let mut expired = Vec::new();
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => return delete_runs(host, expired).await,
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "探测历史被同时修改，请重试",
    ))
}

const fn kind_name(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Verdict => "verdict",
        NoticeKind::Blocked => "blocked",
        NoticeKind::Unblocked => "unblocked",
        NoticeKind::AutoLoginSucceeded => "auto-login-succeeded",
        NoticeKind::AutoLoginFailed => "auto-login-failed",
        NoticeKind::AutoSignOutSucceeded => "auto-sign-out-succeeded",
        NoticeKind::AutoSignOutFailed => "auto-sign-out-failed",
    }
}

/// 自动重登结果与测票共用一个持久通知队列；TG 未开启时直接丢弃。
pub(crate) async fn enqueue_auto_login_notice(
    host: &HostClient,
    account_id: &str,
    notice: &AutoLoginNotice,
    notifications: bool,
) -> Result<(), PluginFault> {
    if !notifications {
        return Ok(());
    }
    let key = history_key(account_id, Method::Turnstate);
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        let health = history
            .health
            .clone()
            .unwrap_or_else(|| Health::from_history(&history.runs));
        let at_ms = crate::clock::now_ms();
        history.enqueue(Notification {
            id: format!(
                "auto-login-{}-{at_ms}",
                if notice.success { "ok" } else { "failed" }
            ),
            kind: if notice.success {
                NoticeKind::AutoLoginSucceeded
            } else {
                NoticeKind::AutoLoginFailed
            },
            from: health.level,
            to: health.level,
            model: health.model,
            at_ms,
            blocked: None,
            auto_login: Some(notice.clone()),
            auto_sign_out: None,
            attempts: 0,
            retry_at_ms: 0,
            last_error: None,
        });
        let mut expired = Vec::new();
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => return delete_runs(host, expired).await,
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "自动重登通知被同时修改",
    ))
}

/// 原子取出账号待执行的降智自动登出事件；同一事件最多只会被一个执行者取走。
pub(crate) async fn claim_pending_degraded_signout(
    host: &HostClient,
    account_id: &str,
) -> Result<Option<PendingDegradedSignOut>, PluginFault> {
    let key = history_key(account_id, Method::Turnstate);
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        let Some(pending) = history.pending_degraded_signout.take() else {
            return Ok(None);
        };
        let mut expired = Vec::new();
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => {
                delete_runs(host, expired).await?;
                return Ok(Some(pending));
            }
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "自动登出状态被同时修改",
    ))
}

/// 降智自动登出结果进入与测票共用的持久 TG 通知队列；TG 未开启时直接丢弃。
pub(crate) async fn enqueue_auto_sign_out_notice(
    host: &HostClient,
    account_id: &str,
    from: Level,
    model: &str,
    notice: &AutoSignOutNotice,
    notifications: bool,
) -> Result<(), PluginFault> {
    if !notifications {
        return Ok(());
    }
    let key = history_key(account_id, Method::Turnstate);
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        let at_ms = crate::clock::now_ms();
        history.enqueue(Notification {
            id: format!(
                "auto-sign-out-{}-{at_ms}",
                if notice.success { "ok" } else { "failed" }
            ),
            kind: if notice.success {
                NoticeKind::AutoSignOutSucceeded
            } else {
                NoticeKind::AutoSignOutFailed
            },
            from,
            to: Level::Degraded,
            model: model.to_owned(),
            at_ms,
            blocked: None,
            auto_login: None,
            auto_sign_out: Some(notice.clone()),
            attempts: 0,
            retry_at_ms: 0,
            last_error: None,
        });
        let mut expired = Vec::new();
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => return delete_runs(host, expired).await,
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "自动登出通知被同时修改",
    ))
}

/// 一次读取账号测票历史并提取本轮维护所需的全部轻量投影
///
/// # Errors
/// 回调失败时返回错误
pub async fn turnstate_meta(
    host: &HostClient,
    account_id: &str,
    stale_before_ms: i64,
) -> Result<TurnstateMeta, PluginFault> {
    let (history, _) = history_record(host, account_id, Method::Turnstate).await?;
    let level = history.health_view().health.level;
    let latest_failed_summary = history
        .runs
        .last()
        .filter(|s| s.status == Status::Failed && s.detail)
        .cloned();
    let last_started_ms = history.runs.last().map(|s| s.started_ms);
    let stale_running_ids = history
        .runs
        .iter()
        .filter(|s| s.status == Status::Running && s.started_ms < stale_before_ms)
        .map(|s| s.id.clone())
        .collect();
    Ok(TurnstateMeta {
        group: GroupSnapshot {
            level,
            grouped_level: history.grouped_level,
            grouped_plan: history.grouped_plan,
            grouped_previous: history.grouped_previous,
        },
        blocked: history.blocked,
        has_pending_degraded_signout: history.pending_degraded_signout.is_some(),
        has_notifications: !history.notifications.is_empty(),
        latest_failed_summary,
        last_started_ms,
        stale_running_ids,
    })
}

/// 账号测票的当前判定，以及自动分组上次按哪个（判定, 账号类型）调整过和隔离前原分组快照
///
/// # Errors
/// 回调失败时返回错误
pub async fn group_snapshot(
    host: &HostClient,
    account_id: &str,
) -> Result<GroupSnapshot, PluginFault> {
    let (history, _) = history_record(host, account_id, Method::Turnstate).await?;
    Ok(GroupSnapshot {
        level: history.health_view().health.level,
        grouped_level: history.grouped_level,
        grouped_plan: history.grouped_plan,
        grouped_previous: history.grouped_previous,
    })
}

async fn known_accounts(host: &HostClient) -> Result<(KnownAccounts, Option<u64>), PluginFault> {
    Ok(
        match host::state_get(host, SETTINGS, KNOWN_ACCOUNTS).await? {
            Some(record) => (
                serde_json::from_value(record.value).unwrap_or_default(),
                Some(record.version),
            ),
            None => (KnownAccounts::default(), None),
        },
    )
}

async fn delete_state_key(
    host: &HostClient,
    namespace: &str,
    key: &str,
) -> Result<(), PluginFault> {
    if let Some(record) = host::state_get(host, namespace, key).await? {
        match host::state_delete(host, namespace, key, record.version).await {
            Ok(()) => {}
            Err(e) if e.code == ErrorCode::Conflict => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn remove_schedules(host: &HostClient, ids: &[String]) -> Result<(), PluginFault> {
    if ids.is_empty() {
        return Ok(());
    }
    let remove: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    for _ in 0..5 {
        let (mut all, version) = schedules(host).await?;
        let before = all.accounts.len();
        all.accounts.retain(|id, _| !remove.contains(id.as_str()));
        if all.accounts.len() == before {
            return Ok(());
        }
        match host::state_put(host, SETTINGS, SCHEDULES, encode(&all)?, version).await {
            Ok(_) => return Ok(()),
            Err(e) if e.code == ErrorCode::Conflict => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn purge_account_state(host: &HostClient, account_id: &str) -> Result<(), PluginFault> {
    delete_state_key(host, crate::store::USAGE, account_id).await?;
    delete_state_key(host, crate::store::PAYMENTS, account_id).await?;
    delete_state_key(host, crate::login::STATE_NAMESPACE, account_id).await?;
    for method in Method::ALL {
        let key = history_key(account_id, method);
        if let Some(record) = host::state_get(host, HISTORY, &key).await? {
            let hist: History = serde_json::from_value(record.value).unwrap_or_default();
            let run_ids: Vec<String> = hist
                .runs
                .into_iter()
                .filter(|s| s.detail)
                .map(|s| s.id)
                .collect();
            delete_runs(host, run_ids).await?;
            match host::state_delete(host, HISTORY, &key, record.version).await {
                Ok(()) => {}
                Err(e) if e.code == ErrorCode::Conflict => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// 定期（每 24 小时）追踪并清理已从 CPR 删除超过 7 天的孤儿账号私有状态，防止触达命名空间记录上限
///
/// # Errors
/// 宿主状态读写失败时返回错误
pub async fn sweep_removed_accounts(
    host: &HostClient,
    live_account_ids: &BTreeSet<String>,
    now: i64,
) -> Result<usize, PluginFault> {
    let (mut known, version) = known_accounts(host).await?;
    if known.last_sweep_ms > 0 && now.saturating_sub(known.last_sweep_ms) < SWEEP_INTERVAL_MS {
        return Ok(0);
    }
    // 防御：CPR 短暂返回空列表时绝不标记或清理历史账号
    if live_account_ids.is_empty() && !known.seen.is_empty() {
        return Ok(0);
    }
    if let Ok((sched, _)) = schedules(host).await {
        for id in sched.accounts.keys() {
            known.seen.insert(id.clone());
        }
    }
    for id in live_account_ids {
        known.seen.insert(id.clone());
        known.missing_since.remove(id);
    }
    for id in &known.seen {
        if !live_account_ids.contains(id) {
            known.missing_since.entry(id.clone()).or_insert(now);
        }
    }
    let due: Vec<String> = known
        .missing_since
        .iter()
        .filter(|(_, since)| now.saturating_sub(**since) >= ORPHAN_RETENTION_MS)
        .take(MAX_PURGE_PER_SWEEP)
        .map(|(id, _)| id.clone())
        .collect();
    let mut purged = Vec::new();
    for id in due {
        if host
            .remaining_budget()
            .is_some_and(|b| b < Duration::from_secs(12))
        {
            break;
        }
        if purge_account_state(host, &id).await.is_ok() {
            known.seen.remove(&id);
            known.missing_since.remove(&id);
            purged.push(id);
        }
    }
    let _ = remove_schedules(host, &purged).await;
    known.last_sweep_ms = now;
    let _ = host::state_put(host, SETTINGS, KNOWN_ACCOUNTS, encode(&known)?, version).await;
    Ok(purged.len())
}

/// 记下自动分组已按 `(level, plan)` 调整过（或以它为起点），并更新隔离前原分组快照
///
/// # Errors
/// 回调失败或一直冲突时返回错误
pub async fn set_grouped_snapshot(
    host: &HostClient,
    account_id: &str,
    level: Level,
    plan: &str,
    grouped_previous: Option<PreviousGroupSnapshot>,
) -> Result<(), PluginFault> {
    let key = history_key(account_id, Method::Turnstate);
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        if history.grouped_level == Some(level)
            && history.grouped_plan.as_deref() == Some(plan)
            && history.grouped_previous == grouped_previous
        {
            return Ok(());
        }
        history.grouped_level = Some(level);
        history.grouped_plan = Some(plan.to_owned());
        history.grouped_previous.clone_from(&grouped_previous);
        let mut expired = Vec::new();
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => return delete_runs(host, expired).await,
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "探测历史被同时修改，请重试",
    ))
}

async fn history_record(
    host: &HostClient,
    account_id: &str,
    method: Method,
) -> Result<(History, Option<u64>), PluginFault> {
    Ok(
        match host::state_get(host, HISTORY, &history_key(account_id, method)).await? {
            Some(record) => (
                serde_json::from_value(record.value).unwrap_or_default(),
                Some(record.version),
            ),
            None => (History::default(), None),
        },
    )
}

/// 读一条详情
///
/// # Errors
/// 回调失败时返回错误
pub async fn run(host: &HostClient, id: &str) -> Result<Option<(Run, u64)>, PluginFault> {
    Ok(match host::state_get(host, RUNS, id).await? {
        Some(record) => serde_json::from_value(record.value)
            .ok()
            .map(|run| (run, record.version)),
        None => None,
    })
}

/// 保存详情并更新摘要。`version` 为空表示新记录
///
/// # Errors
/// 回调失败时返回错误
pub async fn save(host: &HostClient, run: &Run, version: Option<u64>) -> Result<u64, PluginFault> {
    save_with_notifications(host, run, version, false).await
}

/// Save health and its notification outbox in the same history CAS write.
///
/// # Errors
/// Returns state storage or version conflict errors.
pub async fn save_with_notifications(
    host: &HostClient,
    run: &Run,
    version: Option<u64>,
    notifications: bool,
) -> Result<u64, PluginFault> {
    save_with_options(host, run, version, notifications, false).await
}

/// Save health, notifications, and optional pending degraded sign-out in the same history CAS write.
///
/// # Errors
/// Returns state storage or version conflict errors.
pub async fn save_with_options(
    host: &HostClient,
    run: &Run,
    version: Option<u64>,
    notifications: bool,
    capture_degraded_signout: bool,
) -> Result<u64, PluginFault> {
    let version = host::state_put(host, RUNS, &run.id, encode(run)?, version).await?;
    let expired = upsert_summary(
        host,
        run.summary(),
        &run.account_id,
        run.method,
        notifications,
        capture_degraded_signout,
    )
    .await?;
    delete_runs(host, expired).await?;
    Ok(version)
}

/// 写入一条摘要并压缩历史；返回该删的详情 ID
async fn upsert_summary(
    host: &HostClient,
    summary: Summary,
    account_id: &str,
    method: Method,
    notifications: bool,
    capture_degraded_signout: bool,
) -> Result<Vec<String>, PluginFault> {
    let key = history_key(account_id, method);
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, method).await?;
        let completed = history
            .runs
            .iter()
            .any(|s| s.id == summary.id && s.status != Status::Running);
        if method == Method::Turnstate && !completed {
            history.observe(&summary, notifications, capture_degraded_signout);
        }
        match history.runs.iter_mut().find(|s| s.id == summary.id) {
            Some(existing) => *existing = summary.clone(),
            None => history.runs.push(summary.clone()),
        }
        history.runs.sort_by_key(|s| s.started_ms);
        let mut expired = history.compact(summary.started_ms.max(crate::clock::now_ms()));
        let with_detail = history.runs.iter().filter(|s| s.detail).count();
        let mut drop = with_detail.saturating_sub(DETAIL_KEEP);
        for s in &mut history.runs {
            if drop == 0 {
                break;
            }
            if s.detail && s.status != Status::Running {
                s.detail = false;
                expired.push(s.id.clone());
                drop -= 1;
            }
        }
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => return Ok(expired),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "探测历史被同时修改，请重试",
    ))
}

/// Claim the oldest queued notification for one minute across concurrent callers.
pub(crate) async fn claim_notification(
    host: &HostClient,
    account_id: &str,
    enabled: bool,
) -> Result<Option<Notification>, PluginFault> {
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        if history.notifications.is_empty() {
            return Ok(None);
        }
        let claimed = if enabled {
            let first = &mut history.notifications[0];
            if first.retry_at_ms > crate::clock::now_ms() {
                return Ok(None);
            }
            first.attempts = first.attempts.saturating_add(1);
            first.retry_at_ms = crate::clock::now_ms() + 60_000;
            Some(first.clone())
        } else {
            history.notifications.clear();
            None
        };
        let mut expired = Vec::new();
        let key = history_key(account_id, Method::Turnstate);
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => {
                delete_runs(host, expired).await?;
                return Ok(claimed);
            }
            Err(e) if e.code == ErrorCode::Conflict => {}
            Err(e) => return Err(e),
        }
    }
    Err(PluginFault::new(ErrorCode::Conflict, "通知队列被同时修改"))
}

pub(crate) async fn finish_notification(
    host: &HostClient,
    account_id: &str,
    claimed: &Notification,
    error: Option<String>,
    retry_after_ms: Option<i64>,
) -> Result<(), PluginFault> {
    for _ in 0..5 {
        let (mut history, version) = history_record(host, account_id, Method::Turnstate).await?;
        let Some(index) = history
            .notifications
            .iter()
            .position(|n| n.id == claimed.id && n.attempts == claimed.attempts)
        else {
            return Ok(());
        };
        if let Some(error) = &error {
            let n = &mut history.notifications[index];
            n.last_error = Some(error.clone());
            let delay = 60_000_i64 * (1_i64 << n.attempts.saturating_sub(1).min(6));
            n.retry_at_ms =
                crate::clock::now_ms() + delay.min(3_600_000).max(retry_after_ms.unwrap_or(0));
        } else {
            history.notifications.remove(index);
        }
        let mut expired = Vec::new();
        let key = history_key(account_id, Method::Turnstate);
        match put_history(host, &key, &mut history, version, &mut expired).await {
            Ok(()) => return delete_runs(host, expired).await,
            Err(e) if e.code == ErrorCode::Conflict => {}
            Err(e) => return Err(e),
        }
    }
    Err(PluginFault::new(ErrorCode::Conflict, "通知队列被同时修改"))
}
