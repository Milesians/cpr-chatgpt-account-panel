//! 自动分组：按账号的测票当前判定和账号类型，增量或手动全量调整 CPR 分组成员与账号权重
//!
//! 后台自动同步只在 `(判定, 账号类型)` 变化时动（用户 2026-11-02）：每个账号记下上次按哪个
//! `(判定, 账号类型)` 调整过；变化时只对这个账号做最小改动：新条件符合、旧条件不符合的组加进去，
//! 旧条件符合、新条件不符合的组移出去，其余分组保留。命中设置了权重的规则时，按规则列表顺序取第一条
//! 命中的规则写入 CPR 账号调度权重（1–100）；若切换到新的带权重规则则更新权重，离开规则且未命中其他
//! 带权重规则时保持当前权重不变。手动点击“预览并立即同步”时则按当前现状一次性对齐全部账号。
//!
//! 两种目标分组：
//! - 插件新建的分组：插件 SDK 只允许插件改自己建的分组（按 resource_key）。分组名和颜色只在第一次
//!   创建时使用，之后在 CPR 的分组管理里改；管理员删掉分组后下次调整时重建。
//! - CPR 现有分组：SDK 改不了，经 CPR 管理员接口（[`crate::admin`]）读账号现在所在的全部分组，
//!   加上或去掉这条规则的分组后整体写回（CPR 只支持整体替换）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

use futures::{StreamExt, TryStreamExt, stream};
use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host::AuthRuntimeAccount,
        resources::{GroupEnsureRequest, GroupMembersChange},
    },
    client::HostClient,
};
use serde::{Deserialize, Serialize};

use crate::admin::{AccountAdminMeta, AccountGroupRef, Admin};
use crate::clock::now_ms;
use crate::probe::runner::{Runner, supported};
use crate::probe::store::{self, PreviousGroupSnapshot};
use crate::probe::verdict::{Level, one_line};

pub const MAX_RULES: usize = 8;
pub const MIN_WEIGHT: u16 = 1;
pub const MAX_WEIGHT: u16 = 100;
/// 宿主单次增删上限
const CHUNK: usize = 200;
const RULE_PREFIX: &str = "auto-";

/// CPR 分组 ID：`grp_` 加 32 位小写十六进制
fn valid_group_id(id: &str) -> bool {
    id.strip_prefix("grp_").is_some_and(|rest| {
        rest.len() == 32
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupConfig {
    pub enabled: bool,
    pub rules: Vec<GroupRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRule {
    /// 插件新建的分组时也是宿主的 resource_key
    pub id: String,
    /// CPR 现有分组的 ID；没有就是插件新建的分组
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// 现有分组时是保存时 CPR 里的名称，只用来显示
    pub name: String,
    /// `#RRGGBBAA`
    pub color: String,
    /// 当前测票判定在其中的账号进这个组；`unknown` 是还没有确认过的判定
    pub levels: Vec<Level>,
    /// 账号类型（CPR 给的套餐，小写，没有套餐是 `unknown`）；空表示不限（用户 2026-11-02）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plans: Vec<String>,
    /// 命中规则时写入 CPR 的账号调度权重（1–100）；为空表示不调整权重
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u16>,
}

impl GroupRule {
    /// 判定和账号类型都符合才进组
    fn admits(&self, level: Option<&Level>, plan: Option<&str>) -> bool {
        level.is_some_and(|l| self.levels.contains(l))
            && (self.plans.is_empty() || plan.is_some_and(|p| self.plans.iter().any(|x| x == p)))
    }
}

/// 按规则列表顺序返回第一条带权重且命中的规则 `(rule_id, weight)`
fn winning_weight_rule<'a>(
    rules: &'a [GroupRule],
    level: &Level,
    plan: &str,
) -> Option<(&'a str, u16)> {
    rules.iter().find_map(|r| {
        r.weight
            .filter(|_| r.admits(Some(level), Some(plan)))
            .map(|w| (r.id.as_str(), w))
    })
}

/// 账号类型：CPR 给的套餐，小写；没有就是 `unknown`
#[must_use]
pub fn plan_of(account: &AuthRuntimeAccount) -> String {
    account
        .plan_type
        .as_deref()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

const MAX_PLANS: usize = 16;

fn valid_plan(plan: &str) -> bool {
    (1..=32).contains(&plan.len())
        && plan
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

/// 页面提交的规则；新规则不带 id
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleInput {
    #[serde(default)]
    pub id: Option<String>,
    /// 选 CPR 现有分组时填；名称和颜色以 CPR 为准
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: String,
    pub levels: Vec<Level>,
    /// 不填或为空表示不限账号类型
    #[serde(default)]
    pub plans: Vec<String>,
    /// 可选的 CPR 账号调度权重（1–100）
    #[serde(default)]
    pub weight: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigInput {
    pub enabled: bool,
    pub rules: Vec<RuleInput>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleStatus {
    /// CPR 里的分组 ID 和当前名称（可能已在 CPR 改名）
    pub group_id: String,
    pub group_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 最近一次自动或手动同步的调整结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub account_id: String,
    pub from: Level,
    pub to: Level,
    pub at_ms: i64,
    /// 加进去和移出去的分组名
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub removed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_plan: Option<String>,
    /// `"auto"` 或 `"manual"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight_from: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight_to: Option<u16>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// 上次调整（或核对起点）的时间
    pub synced_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub rules: BTreeMap<String, RuleStatus>,
    /// 最近的调整，新的在前，最多 20 条
    pub changes: Vec<Change>,
}

/// 持久化到私有状态 `settings/groups_state` 的运行状态
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupRuntimeState {
    pub owned_group_ids: BTreeSet<String>,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncPreviewItem {
    pub account_id: String,
    pub level: Level,
    pub plan: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_from: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_to: Option<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncPreview {
    pub total_accounts: usize,
    pub affected_accounts: usize,
    pub add_count: usize,
    pub remove_count: usize,
    pub weight_change_count: usize,
    pub warnings: Vec<String>,
    pub items: Vec<SyncPreviewItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncResult {
    pub total_accounts: usize,
    pub affected_accounts: usize,
    pub add_count: usize,
    pub remove_count: usize,
    pub weight_change_count: usize,
    pub warnings: Vec<String>,
}

pub struct SyncError {
    pub invalid: bool,
    pub message: String,
}

impl SyncError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            invalid: true,
            message: message.into(),
        }
    }

    fn upstream(message: impl Into<String>) -> Self {
        Self {
            invalid: false,
            message: message.into(),
        }
    }
}

impl From<PluginFault> for SyncError {
    fn from(error: PluginFault) -> Self {
        Self::upstream(host_message(&error))
    }
}

const MAX_CHANGES: usize = 20;

#[derive(Default)]
struct State {
    hydrated: bool,
    /// 插件新建的分组在 CPR 里的 ID，不能再被选作现有分组
    owned_group_ids: BTreeSet<String>,
    /// 启动后核对过所有账号没有（补上插件不在时的判定/套餐变化、给新账号记起点）
    scanned: bool,
    /// 上次调整失败、下一轮再试的账号
    retry: BTreeSet<String>,
    /// 上次看到每个支持探测账号的账号类型，用于感知套餐变化与新加入账号
    last_plans: HashMap<String, String>,
    status: Status,
}

#[derive(Default)]
pub struct Groups {
    state: Mutex<State>,
    /// 同一时间只有一次同步（维护、保存设置、手动同步可能同时触发）
    sync: tokio::sync::Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `#RRGGBB` 补成不透明的 `#RRGGBBFF`；返回大写
fn normalize_color(color: &str) -> Option<String> {
    let color = color.trim();
    let hex = color.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        6 => Some(format!("#{}FF", hex.to_ascii_uppercase())),
        8 => Some(format!("#{}", hex.to_ascii_uppercase())),
        _ => None,
    }
}

fn valid_rule_id(id: &str) -> bool {
    id.strip_prefix(RULE_PREFIX).is_some_and(|rest| {
        rest.len() == 8
            && rest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn new_rule_id() -> Result<String, String> {
    let mut bytes = [0_u8; 4];
    crate::probe::fingerprint::system_random(&mut bytes)
        .map_err(|_| "生成规则 ID 失败".to_owned())?;
    Ok(format!("{RULE_PREFIX}{}", hex::encode(bytes)))
}

/// 页面提交时需要的 CPR 现状
pub struct Existing<'a> {
    /// CPR 里的分组；只有提交里有现有分组规则时才读
    pub groups: Option<&'a [AccountGroupRef]>,
    /// 不能选的分组：插件自己维护成员的那些
    pub forbidden: &'a BTreeSet<String>,
}

/// 校验页面提交的设置，得到新设置
///
/// # Errors
/// 设置不合法时返回给页面看的原因
pub fn apply_input(
    current: &GroupConfig,
    input: ConfigInput,
    existing: &Existing<'_>,
) -> Result<GroupConfig, String> {
    if input.rules.len() > MAX_RULES {
        return Err(format!("最多 {MAX_RULES} 个分组"));
    }
    let mut names = BTreeSet::new();
    let mut targets = BTreeSet::new();
    let mut rules = Vec::with_capacity(input.rules.len());
    for rule in input.rules {
        if rule
            .weight
            .is_some_and(|w| !(MIN_WEIGHT..=MAX_WEIGHT).contains(&w))
        {
            return Err(format!("账号权重必须在 {MIN_WEIGHT} 到 {MAX_WEIGHT} 之间"));
        }
        let mut levels: Vec<Level> = rule.levels;
        levels.sort();
        levels.dedup();
        let mut plans: Vec<String> = rule.plans.iter().map(|p| p.trim().to_lowercase()).collect();
        plans.sort();
        plans.dedup();
        if plans.len() > MAX_PLANS || !plans.iter().all(|p| valid_plan(p)) {
            return Err("账号类型无效".into());
        }
        let previous = match rule.id.as_deref().filter(|id| !id.is_empty()) {
            None => None,
            Some(id) => Some(
                current
                    .rules
                    .iter()
                    .find(|r| r.id == id)
                    .ok_or("规则已不存在，请刷新页面")?,
            ),
        };
        let group_id = rule.group_id.filter(|g| !g.is_empty());
        if let Some(previous) = previous
            && previous.group_id != group_id
        {
            return Err(format!(
                "分组“{}”的目标不能修改，请删掉这条规则再新建",
                previous.name
            ));
        }
        let (name, color) = if let Some(group_id) = &group_id {
            if !valid_group_id(group_id) {
                return Err("CPR 分组 ID 无效，请刷新页面".into());
            }
            if existing.forbidden.contains(group_id) {
                return Err("这个分组由插件自己维护成员，不能再选作现有分组".into());
            }
            if !targets.insert(group_id.clone()) {
                return Err("同一个 CPR 分组只能对应一条规则".into());
            }
            let found = existing
                .groups
                .and_then(|groups| groups.iter().find(|g| &g.id == group_id));
            match (found, previous) {
                (Some(group), _) => (
                    group.name.clone(),
                    normalize_color(&group.color).unwrap_or_else(|| "#6B7280FF".into()),
                ),
                // 已有规则的分组在 CPR 里删掉了：照常保存，同步时在规则下报错
                (None, Some(previous)) => (previous.name.clone(), previous.color.clone()),
                (None, None) => return Err("CPR 里没有这个分组，请刷新后重选".into()),
            }
        } else {
            let name = rule.name.trim().to_owned();
            if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
                return Err("分组名需要 1 到 100 个字符".into());
            }
            if !names.insert(name.to_lowercase()) {
                return Err(format!("分组名“{name}”重复"));
            }
            let color = normalize_color(&rule.color).ok_or("颜色格式应为 #RRGGBB")?;
            // 宿主只在创建时用名称和颜色
            if let Some(previous) = previous
                && (previous.name != name || previous.color != color)
            {
                return Err(format!(
                    "分组“{}”已创建，名称和颜色请在 CPR 的分组管理里修改",
                    previous.name
                ));
            }
            (name, color)
        };
        if levels.is_empty() {
            return Err(format!("分组“{name}”至少要选一种判定"));
        }
        let id = match previous {
            Some(previous) => previous.id.clone(),
            None => new_rule_id()?,
        };
        if !valid_rule_id(&id) {
            return Err("规则 ID 无效，请刷新页面".into());
        }
        rules.push(GroupRule {
            id,
            group_id,
            name,
            color,
            levels,
            plans,
            weight: rule.weight,
        });
    }
    Ok(GroupConfig {
        enabled: input.enabled,
        rules,
    })
}

fn host_message(error: &PluginFault) -> String {
    match error.code {
        // 宿主把同名分组和分组归属变化都报成冲突
        ErrorCode::Conflict => {
            "CPR 里已有同名分组（或插件实例变了），请删掉这条规则后换个名字重建".into()
        }
        ErrorCode::PermissionDenied | ErrorCode::Rejected => {
            "插件没有权限修改这个分组，请检查插件实例".into()
        }
        _ => format!("宿主操作失败：{}", one_line(&error.message, 120)),
    }
}

/// 账号在一次自动分组同步中的处理模式
#[derive(Debug, Clone)]
enum GroupActionMode {
    /// 异常/降智隔离：移出其他全部分组，只保留命中当前异常判定的规则分组，并记录原分组快照
    Isolate,
    /// 从异常恢复到正常：退回不再命中的异常组并还原隔离前记录的 CPR 分组与权重快照
    Restore(PreviousGroupSnapshot),
    /// 普通变化：只按规则增删，保留原有非规则手动分组
    Normal,
}

fn decide_mode(
    rules: &[GroupRule],
    level: Level,
    plan: &str,
    existing_previous: Option<&PreviousGroupSnapshot>,
) -> GroupActionMode {
    if level == Level::Ok {
        if let Some(snap) = existing_previous {
            return GroupActionMode::Restore(snap.clone());
        }
        return GroupActionMode::Normal;
    }
    if level.abnormal() && rules.iter().any(|r| r.admits(Some(&level), Some(plan))) {
        return GroupActionMode::Isolate;
    }
    GroupActionMode::Normal
}

fn needs_snapshot_capture(
    rules: &[GroupRule],
    from: Option<(Level, &str)>,
    to: (Level, &str),
    mode: &GroupActionMode,
    existing_previous: Option<&PreviousGroupSnapshot>,
) -> bool {
    if existing_previous.is_some() {
        return false;
    }
    if matches!(mode, GroupActionMode::Isolate) {
        return true;
    }
    // 从正常进入异常时即便暂未命中异常规则（例如只配了 degraded 规则但先变为 suspect），
    // 若离开正常会导致原正常规则组被移出，也需在改动前先记录快照。
    to.0.abnormal()
        && from.is_some_and(|(fl, fp)| {
            !fl.abnormal() && rules.iter().any(|r| r.admits(Some(&fl), Some(fp)))
        })
}

fn capture_previous_snapshot(
    acct_meta: &AccountAdminMeta,
    rules: &[GroupRule],
    from: Option<(Level, &str)>,
) -> PreviousGroupSnapshot {
    let mut group_ids: Vec<String> = acct_meta.groups.iter().map(|g| g.id.clone()).collect();
    group_ids.sort();
    group_ids.dedup();
    let weight_rule_id = from
        .and_then(|(fl, fp)| winning_weight_rule(rules, &fl, fp))
        .map(|(id, _)| id.to_owned());
    PreviousGroupSnapshot {
        group_ids,
        weight: acct_meta.weight,
        weight_rule_id,
    }
}

fn restore_target_weight(
    rules: &[GroupRule],
    level: Level,
    plan: &str,
    snap: &PreviousGroupSnapshot,
) -> Option<u16> {
    let after_w = winning_weight_rule(rules, &level, plan);
    if after_w.map(|(id, _)| id) == snap.weight_rule_id.as_deref() {
        snap.weight
    } else {
        after_w.map(|(_, w)| w)
    }
}

/// 一个账号的判定或套餐变化
struct Transition {
    account_id: String,
    from: Level,
    to: Level,
    from_plan: String,
    to_plan: String,
    target_weight: Option<(String, u16)>,
    mode: GroupActionMode,
    existing_previous: Option<PreviousGroupSnapshot>,
    captured_previous: Option<PreviousGroupSnapshot>,
    needs_capture: bool,
}

impl Transition {
    /// 这条规则对这个账号要做的：`Some(true)` 加进去，`Some(false)` 移出去，`None` 不动
    fn action(&self, rule: &GroupRule) -> Option<bool> {
        let before = rule.admits(Some(&self.from), Some(&self.from_plan));
        let after = rule.admits(Some(&self.to), Some(&self.to_plan));
        (before != after).then_some(after)
    }

    fn next_previous(&self) -> Option<PreviousGroupSnapshot> {
        match &self.mode {
            GroupActionMode::Isolate => self
                .existing_previous
                .clone()
                .or_else(|| self.captured_previous.clone()),
            GroupActionMode::Restore(_) => None,
            GroupActionMode::Normal => self
                .existing_previous
                .clone()
                .or_else(|| self.captured_previous.clone()),
        }
    }
}

struct SyncAccountPlan {
    account_id: String,
    level: Level,
    plan: String,
    from: Option<(Level, String)>,
    target_weight: Option<(String, u16)>,
    mode: GroupActionMode,
    existing_previous: Option<PreviousGroupSnapshot>,
    captured_previous: Option<PreviousGroupSnapshot>,
    needs_capture: bool,
}

impl SyncAccountPlan {
    fn next_previous(&self) -> Option<PreviousGroupSnapshot> {
        match &self.mode {
            GroupActionMode::Isolate => self
                .existing_previous
                .clone()
                .or_else(|| self.captured_previous.clone()),
            GroupActionMode::Restore(_) => None,
            GroupActionMode::Normal => self
                .existing_previous
                .clone()
                .or_else(|| self.captured_previous.clone()),
        }
    }
}

impl Groups {
    #[must_use]
    pub fn status(&self) -> Status {
        lock(&self.state).status.clone()
    }

    /// 插件新建的分组，不能选作现有分组
    #[must_use]
    pub fn plugin_group_ids(&self) -> BTreeSet<String> {
        lock(&self.state).owned_group_ids.clone()
    }

    async fn hydrate(&self, host: &HostClient) -> Result<(), PluginFault> {
        if lock(&self.state).hydrated {
            return Ok(());
        }
        let (persisted, _) = store::group_runtime_state(host).await?;
        let mut state = lock(&self.state);
        if !state.hydrated {
            state.owned_group_ids.extend(persisted.owned_group_ids);
            if state.status.synced_ms == 0
                && state.status.rules.is_empty()
                && state.status.changes.is_empty()
                && state.status.error.is_none()
            {
                state.status = persisted.status;
            }
            state.hydrated = true;
        }
        Ok(())
    }

    async fn persist_runtime_state(&self, host: &HostClient) {
        let snapshot = {
            let state = lock(&self.state);
            GroupRuntimeState {
                owned_group_ids: state.owned_group_ids.clone(),
                status: state.status.clone(),
            }
        };
        let _ = store::save_group_runtime_state(host, &snapshot).await;
    }

    /// 先尝试从私有状态恢复插件自建分组 ID，再返回
    pub async fn load_plugin_group_ids(&self, host: &HostClient) -> BTreeSet<String> {
        let _ = self.hydrate(host).await;
        self.plugin_group_ids()
    }

    /// 先从私有状态恢复最近同步状态和变更记录，再返回
    pub async fn load_status(&self, host: &HostClient) -> Status {
        let _ = self.hydrate(host).await;
        self.status()
    }

    /// 每轮维护调用：只处理刚测完、套餐刚变或上次失败的账号；启动后第一次核对全部账号
    ///
    /// # Errors
    /// 读设置或历史失败时返回错误；分组操作失败记在状态里
    pub async fn sync(
        &self,
        runner: &Runner,
        host: &HostClient,
        accounts: &[AuthRuntimeAccount],
    ) -> Result<(), PluginFault> {
        self.sync_with_snapshots(runner, host, accounts, &HashMap::new())
            .await
    }

    /// 每轮维护调用（支持传入本轮已预读的分组快照，避免重复读整份 `history`）
    ///
    /// # Errors
    /// 读设置或历史失败时返回错误；分组操作失败记在状态里
    pub async fn sync_with_snapshots(
        &self,
        runner: &Runner,
        host: &HostClient,
        accounts: &[AuthRuntimeAccount],
        preloaded: &HashMap<String, store::GroupSnapshot>,
    ) -> Result<(), PluginFault> {
        let _guard = self.sync.lock().await;
        let (config, _) = store::group_config(host).await?;
        let finished = runner.take_turnstate_finished();
        if !config.enabled {
            return Ok(());
        }
        self.hydrate(host).await?;
        let (scan_all, retry, prev_plans) = {
            let state = lock(&self.state);
            (
                !state.scanned,
                state.retry.clone(),
                state.last_plans.clone(),
            )
        };
        let current_plans: HashMap<String, String> = accounts
            .iter()
            .filter(|a| supported(a))
            .map(|a| (a.account_id.clone(), plan_of(a)))
            .collect();
        let candidates: Vec<&AuthRuntimeAccount> = accounts
            .iter()
            .filter(|a| {
                supported(a)
                    && (scan_all
                        || finished.contains(&a.account_id)
                        || retry.contains(&a.account_id)
                        || prev_plans.get(&a.account_id).map(String::as_str)
                            != current_plans.get(&a.account_id).map(String::as_str))
            })
            .collect();
        let mut transitions = Vec::new();
        for a in candidates {
            let plan = plan_of(a);
            let snap = match preloaded.get(&a.account_id) {
                Some(snap) => snap.clone(),
                None => store::group_snapshot(host, &a.account_id).await?,
            };
            match snap.grouped_level {
                // 起点：不调整
                None => {
                    store::set_grouped_snapshot(
                        host,
                        &a.account_id,
                        snap.level,
                        &plan,
                        snap.grouped_previous,
                    )
                    .await?;
                }
                Some(from_level) => {
                    // 旧版历史未记录 grouped_plan：按当前类型平滑补记，不误触发迁移
                    let (from_plan, missing_plan) = match snap.grouped_plan {
                        Some(p) => (p, false),
                        None => (plan.clone(), true),
                    };
                    if from_level == snap.level && from_plan == plan {
                        if missing_plan {
                            store::set_grouped_snapshot(
                                host,
                                &a.account_id,
                                snap.level,
                                &plan,
                                snap.grouped_previous,
                            )
                            .await?;
                        }
                    } else {
                        let mode = decide_mode(
                            &config.rules,
                            snap.level,
                            &plan,
                            snap.grouped_previous.as_ref(),
                        );
                        let needs_capture = needs_snapshot_capture(
                            &config.rules,
                            Some((from_level, from_plan.as_str())),
                            (snap.level, plan.as_str()),
                            &mode,
                            snap.grouped_previous.as_ref(),
                        );
                        let before_w = winning_weight_rule(&config.rules, &from_level, &from_plan);
                        let after_w = winning_weight_rule(&config.rules, &snap.level, &plan);
                        let target_weight = match after_w {
                            Some((rule_id, w)) if before_w != Some((rule_id, w)) => {
                                Some((rule_id.to_owned(), w))
                            }
                            _ => None,
                        };
                        transitions.push(Transition {
                            account_id: a.account_id.clone(),
                            from: from_level,
                            to: snap.level,
                            from_plan,
                            to_plan: plan,
                            target_weight,
                            mode,
                            existing_previous: snap.grouped_previous,
                            captured_previous: None,
                            needs_capture,
                        });
                    }
                }
            }
        }
        {
            let mut state = lock(&self.state);
            state.scanned = true;
            if transitions.is_empty() {
                state.retry.clear();
                state.last_plans = current_plans;
                return Ok(());
            }
        }
        let now = now_ms();
        let mut changes: Vec<Change> = transitions
            .iter()
            .map(|t| Change {
                account_id: t.account_id.clone(),
                from: t.from,
                to: t.to,
                at_ms: now,
                added: Vec::new(),
                removed: Vec::new(),
                from_plan: (t.from_plan != t.to_plan).then(|| t.from_plan.clone()),
                to_plan: (t.from_plan != t.to_plan).then(|| t.to_plan.clone()),
                source: Some("auto".into()),
                weight_from: None,
                weight_to: None,
            })
            .collect();
        let mut statuses = lock(&self.state).status.rules.clone();
        statuses.retain(|id, _| config.rules.iter().any(|r| &r.id == id));

        let existing_rules: Vec<&GroupRule> = config
            .rules
            .iter()
            .filter(|r| r.group_id.is_some())
            .collect();
        let need_pre_admin = transitions.iter().any(|t| {
            t.needs_capture
                || matches!(
                    t.mode,
                    GroupActionMode::Isolate | GroupActionMode::Restore(_)
                )
                || t.target_weight.is_some()
                || existing_rules.iter().any(|r| t.action(r).is_some())
        });

        let mut failed_accounts = BTreeSet::new();
        let mut cpr_error: Option<String> = None;
        let admin = Admin::new(host);
        let mut pre_cpr_groups: Option<Vec<AccountGroupRef>> = None;
        let mut pre_meta: Option<HashMap<String, AccountAdminMeta>> = None;

        if need_pre_admin {
            match admin.groups().await {
                Ok(groups) => pre_cpr_groups = Some(groups),
                Err(reason) => {
                    cpr_error = Some(reason.clone());
                    for rule in &existing_rules {
                        statuses.entry(rule.id.clone()).or_default().error = Some(reason.clone());
                    }
                    for t in &transitions {
                        if t.needs_capture
                            || matches!(
                                t.mode,
                                GroupActionMode::Isolate | GroupActionMode::Restore(_)
                            )
                            || t.target_weight.is_some()
                            || existing_rules.iter().any(|r| t.action(r).is_some())
                        {
                            failed_accounts.insert(t.account_id.clone());
                        }
                    }
                }
            }
            if pre_cpr_groups.is_some() {
                match admin.openai_account_meta().await {
                    Ok(meta) => {
                        for t in &mut transitions {
                            if t.needs_capture {
                                if let Some(acct_meta) = meta.get(&t.account_id) {
                                    t.captured_previous = Some(capture_previous_snapshot(
                                        acct_meta,
                                        &config.rules,
                                        Some((t.from, t.from_plan.as_str())),
                                    ));
                                } else {
                                    failed_accounts.insert(t.account_id.clone());
                                }
                            }
                        }
                        pre_meta = Some(meta);
                    }
                    Err(reason) => {
                        cpr_error = Some(reason.clone());
                        for rule in &existing_rules {
                            statuses.entry(rule.id.clone()).or_default().error =
                                Some(reason.clone());
                        }
                        for t in &transitions {
                            if t.needs_capture
                                || matches!(
                                    t.mode,
                                    GroupActionMode::Isolate | GroupActionMode::Restore(_)
                                )
                                || t.target_weight.is_some()
                                || existing_rules.iter().any(|r| t.action(r).is_some())
                            {
                                failed_accounts.insert(t.account_id.clone());
                            }
                        }
                    }
                }
            }
        }

        // 先确保需要的插件自建分组和现有分组就绪，再对 Isolate 做至少命中 1 条可用规则的防误删守卫
        let mut live_owned: Vec<(&GroupRule, String, String)> = Vec::new();
        for rule in config.rules.iter().filter(|r| r.group_id.is_none()) {
            let referenced = transitions.iter().any(|t| {
                !failed_accounts.contains(&t.account_id)
                    && (t.action(rule).is_some()
                        || matches!(
                            t.mode,
                            GroupActionMode::Isolate | GroupActionMode::Restore(_)
                        ))
            });
            if !referenced {
                continue;
            }
            let status = statuses.entry(rule.id.clone()).or_default();
            match self.ensure(host, rule).await {
                Ok((id, name)) => {
                    status.group_id = id.clone();
                    status.group_name = name.clone();
                    status.error = None;
                    live_owned.push((rule, id, name));
                }
                Err(error) => {
                    status.error = Some(host_message(&error));
                }
            }
        }

        let mut live_existing: Vec<(&GroupRule, &str, String)> = Vec::new();
        if let Some(groups) = pre_cpr_groups.as_deref() {
            for rule in &existing_rules {
                let status = statuses.entry(rule.id.clone()).or_default();
                describe_existing(rule, Ok(groups), status);
                if status.error.is_none() {
                    live_existing.push((
                        rule,
                        rule.group_id.as_deref().unwrap_or_default(),
                        status.group_name.clone(),
                    ));
                }
            }
        }

        for t in &transitions {
            if matches!(t.mode, GroupActionMode::Isolate)
                && !failed_accounts.contains(&t.account_id)
            {
                let has_live_target = live_owned
                    .iter()
                    .any(|(r, _, _)| r.admits(Some(&t.to), Some(&t.to_plan)))
                    || live_existing
                        .iter()
                        .any(|(r, _, _)| r.admits(Some(&t.to), Some(&t.to_plan)));
                if !has_live_target {
                    failed_accounts.insert(t.account_id.clone());
                }
            }
        }

        let owned_plans: Vec<OwnedPlan<'_>> = transitions
            .iter()
            .map(|t| OwnedPlan {
                account_id: &t.account_id,
                level: t.to,
                plan: &t.to_plan,
                mode: &t.mode,
            })
            .collect();
        let (owned_failed, owned_changed) = apply_owned_members(
            host,
            &live_owned,
            &owned_plans,
            pre_meta.as_ref(),
            &failed_accounts,
            |i, rule| transitions[i].action(rule),
            &mut changes,
            &mut statuses,
        )
        .await;
        failed_accounts.extend(owned_failed);

        if let (Some(cpr_groups), Some(meta_snapshot)) = (pre_cpr_groups.as_deref(), pre_meta) {
            let meta = if owned_changed {
                match admin.openai_account_meta().await {
                    Ok(fresh) => Some(fresh),
                    Err(reason) => {
                        cpr_error = Some(reason.clone());
                        for t in &transitions {
                            if matches!(
                                t.mode,
                                GroupActionMode::Isolate | GroupActionMode::Restore(_)
                            ) || t.target_weight.is_some()
                                || !live_existing.is_empty()
                            {
                                failed_accounts.insert(t.account_id.clone());
                            }
                        }
                        None
                    }
                }
            } else {
                Some(meta_snapshot)
            };
            if let Some(meta) = meta {
                let intents: Vec<CprAccountIntent<'_>> = transitions
                    .iter()
                    .map(|t| CprAccountIntent {
                        account_id: &t.account_id,
                        level: t.to,
                        plan: &t.to_plan,
                        mode: &t.mode,
                        target_weight: t.target_weight.as_ref().map(|(id, w)| (id.as_str(), *w)),
                    })
                    .collect();
                let owned_refs: Vec<(&GroupRule, &str, &str)> = live_owned
                    .iter()
                    .map(|(rule, gid, name)| (*rule, gid.as_str(), name.as_str()))
                    .collect();
                let existing_refs: Vec<(&GroupRule, &str, &str)> = live_existing
                    .iter()
                    .map(|(rule, gid, name)| (*rule, *gid, name.as_str()))
                    .collect();
                let (cpr_failed, err) = execute_cpr_batches(
                    &admin,
                    &config.rules,
                    cpr_groups,
                    &meta,
                    &owned_refs,
                    &existing_refs,
                    &intents,
                    &failed_accounts,
                    |i, rule| transitions[i].action(rule),
                    &mut changes,
                    &mut statuses,
                )
                .await;
                failed_accounts.extend(cpr_failed);
                if cpr_error.is_none() {
                    cpr_error = err;
                }
            }
        }

        let mut succeeded_changes = Vec::new();
        for (i, t) in transitions.iter().enumerate() {
            if failed_accounts.contains(&t.account_id) {
                continue;
            }
            store::set_grouped_snapshot(host, &t.account_id, t.to, &t.to_plan, t.next_previous())
                .await?;
            let c = &changes[i];
            if c.from != c.to
                || !c.added.is_empty()
                || !c.removed.is_empty()
                || c.weight_to.is_some()
            {
                succeeded_changes.push(c.clone());
            }
        }

        let mut next_plans = current_plans;
        for id in &failed_accounts {
            if let Some(prev) = prev_plans.get(id) {
                next_plans.insert(id.clone(), prev.clone());
            } else {
                next_plans.remove(id);
            }
        }

        {
            let mut state = lock(&self.state);
            state.retry = failed_accounts;
            state.last_plans = next_plans;
            state.status.synced_ms = now;
            state.status.rules = statuses;
            state.status.error = cpr_error;
            for change in succeeded_changes.into_iter().rev() {
                state.status.changes.insert(0, change);
            }
            state.status.changes.truncate(MAX_CHANGES);
        }
        self.persist_runtime_state(host).await;
        Ok(())
    }

    /// 保存设置后调用：不改任何成员或权重。从关闭切到开启时，按当前判定与类型重新记起点；
    /// 确认插件新建的分组存在、读现有分组的名称，结果放进状态并持久化
    ///
    /// # Errors
    /// 读设置或历史失败时返回错误
    pub async fn after_save(
        &self,
        runner: &Runner,
        host: &HostClient,
        accounts: &[AuthRuntimeAccount],
        enabling: bool,
    ) -> Result<(), PluginFault> {
        let _guard = self.sync.lock().await;
        self.hydrate(host).await?;
        let (config, _) = store::group_config(host).await?;
        if !config.enabled {
            return Ok(());
        }
        if enabling {
            runner.take_turnstate_finished();
            let mut next_plans = HashMap::new();
            for a in accounts.iter().filter(|a| supported(a)) {
                let plan = plan_of(a);
                let snap = store::group_snapshot(host, &a.account_id).await?;
                let kept_prev = snap.grouped_previous.filter(|_| snap.level.abnormal());
                store::set_grouped_snapshot(host, &a.account_id, snap.level, &plan, kept_prev)
                    .await?;
                next_plans.insert(a.account_id.clone(), plan);
            }
            let mut state = lock(&self.state);
            state.scanned = true;
            state.retry.clear();
            state.last_plans = next_plans;
        }
        let mut statuses = BTreeMap::new();
        for rule in config.rules.iter().filter(|r| r.group_id.is_none()) {
            let status: &mut RuleStatus = statuses.entry(rule.id.clone()).or_default();
            match self.ensure(host, rule).await {
                Ok((id, name)) => {
                    status.group_id = id;
                    status.group_name = name;
                }
                Err(error) => status.error = Some(host_message(&error)),
            }
        }
        if config.rules.iter().any(|r| r.group_id.is_some()) {
            let groups = Admin::new(host).groups().await;
            for rule in config.rules.iter().filter(|r| r.group_id.is_some()) {
                let status: &mut RuleStatus = statuses.entry(rule.id.clone()).or_default();
                describe_existing(rule, groups.as_deref(), status);
            }
        }
        {
            let mut state = lock(&self.state);
            state.status.rules = statuses;
            state.status.synced_ms = now_ms();
            state.status.error = None;
        }
        self.persist_runtime_state(host).await;
        Ok(())
    }

    /// 预览立即同步：只读，按所有支持探测账号当前的 `(判定, 类型)` 对比 CPR 现状算出成员与权重差异
    ///
    /// # Errors
    /// 未开启自动分组、没有规则或调不通 CPR 管理接口时返回错误
    pub async fn preview_sync(
        &self,
        host: &HostClient,
        accounts: &[AuthRuntimeAccount],
    ) -> Result<SyncPreview, SyncError> {
        self.hydrate(host).await?;
        let (config, _) = store::group_config(host).await?;
        if !config.enabled {
            return Err(SyncError::invalid("请先开启并保存自动分组"));
        }
        if config.rules.is_empty() {
            return Err(SyncError::invalid("请先添加并保存至少一条自动分组规则"));
        }
        let admin = Admin::new(host);
        let cpr_groups = admin.groups().await.map_err(SyncError::upstream)?;
        let meta = admin
            .openai_account_meta()
            .await
            .map_err(SyncError::upstream)?;
        let saved_statuses = lock(&self.state).status.rules.clone();

        struct ResolvedRule<'a> {
            rule: &'a GroupRule,
            cpr_gid: Option<String>,
            name: String,
        }

        let mut warnings = Vec::new();
        let mut resolved = Vec::new();
        for rule in &config.rules {
            if let Some(gid) = &rule.group_id {
                match cpr_groups.iter().find(|g| &g.id == gid) {
                    Some(group) => resolved.push(ResolvedRule {
                        rule,
                        cpr_gid: Some(gid.clone()),
                        name: group.name.clone(),
                    }),
                    None => warnings.push(format!(
                        "规则“{}”指向的 CPR 分组已不存在，预览与同步将跳过该分组",
                        rule.name
                    )),
                }
            } else {
                let status = saved_statuses.get(&rule.id);
                let live = status
                    .filter(|s| !s.group_id.is_empty())
                    .and_then(|s| cpr_groups.iter().find(|g| g.id == s.group_id));
                if let Some(group) = live {
                    resolved.push(ResolvedRule {
                        rule,
                        cpr_gid: Some(group.id.clone()),
                        name: group.name.clone(),
                    });
                } else if let Some(err) = status.and_then(|s| s.error.as_deref()) {
                    warnings.push(format!("规则“{}”暂时不可用：{err}", rule.name));
                } else {
                    resolved.push(ResolvedRule {
                        rule,
                        cpr_gid: None,
                        name: rule.name.clone(),
                    });
                }
            }
        }

        let mut live_cpr_names: HashMap<&str, &str> = cpr_groups
            .iter()
            .map(|g| (g.id.as_str(), g.name.as_str()))
            .collect();
        for r in &resolved {
            if let Some(gid) = r.cpr_gid.as_deref() {
                live_cpr_names.entry(gid).or_insert(r.name.as_str());
            }
        }

        let supported_accounts: Vec<&AuthRuntimeAccount> =
            accounts.iter().filter(|a| supported(a)).collect();
        let snapshot_ids: Vec<String> = supported_accounts
            .iter()
            .filter_map(|a| {
                meta.contains_key(&a.account_id)
                    .then_some(a.account_id.clone())
            })
            .collect();
        let snapshots: HashMap<String, store::GroupSnapshot> = stream::iter(snapshot_ids)
            .map(|id| async move {
                let snap = store::group_snapshot(host, &id).await?;
                Ok::<_, PluginFault>((id, snap))
            })
            .buffer_unordered(16)
            .try_collect()
            .await?;
        let mut items = Vec::new();
        let mut add_count = 0_usize;
        let mut remove_count = 0_usize;
        let mut weight_change_count = 0_usize;

        for a in &supported_accounts {
            let Some(acct_meta) = meta.get(&a.account_id) else {
                warnings.push(format!(
                    "在 CPR 管理接口中未找到账号 {}，已跳过",
                    a.account_id
                ));
                continue;
            };
            let snap = match snapshots.get(&a.account_id) {
                Some(snap) => snap.clone(),
                None => store::group_snapshot(host, &a.account_id).await?,
            };
            let level = snap.level;
            let plan = plan_of(a);
            let mode = decide_mode(&config.rules, level, &plan, snap.grouped_previous.as_ref());
            let current_groups: BTreeSet<&str> =
                acct_meta.groups.iter().map(|g| g.id.as_str()).collect();
            let mut added = Vec::new();
            let mut removed = Vec::new();

            match &mode {
                GroupActionMode::Isolate => {
                    let has_live_target = resolved
                        .iter()
                        .any(|r| r.cpr_gid.is_some() && r.rule.admits(Some(&level), Some(&plan)));
                    if has_live_target {
                        let desired: BTreeSet<&str> = resolved
                            .iter()
                            .filter_map(|r| {
                                r.cpr_gid
                                    .as_deref()
                                    .filter(|_| r.rule.admits(Some(&level), Some(&plan)))
                            })
                            .collect();
                        for r in &resolved {
                            if r.cpr_gid.is_none() && r.rule.admits(Some(&level), Some(&plan)) {
                                added.push(r.name.clone());
                            }
                        }
                        for r in &resolved {
                            if let Some(gid) = r.cpr_gid.as_deref()
                                && desired.contains(gid)
                                && !current_groups.contains(gid)
                            {
                                added.push(r.name.clone());
                            }
                        }
                        for g in &acct_meta.groups {
                            if !desired.contains(g.id.as_str()) {
                                removed.push(g.name.clone());
                            }
                        }
                    }
                }
                GroupActionMode::Restore(prev) => {
                    let excluded: BTreeSet<&str> = resolved
                        .iter()
                        .filter_map(|r| {
                            r.cpr_gid
                                .as_deref()
                                .filter(|_| !r.rule.admits(Some(&level), Some(&plan)))
                        })
                        .collect();
                    let mut desired = current_groups.clone();
                    for r in &resolved {
                        let Some(gid) = r.cpr_gid.as_deref() else {
                            if r.rule.admits(Some(&level), Some(&plan)) {
                                added.push(r.name.clone());
                            }
                            continue;
                        };
                        if !r.rule.admits(Some(&level), Some(&plan)) {
                            if desired.remove(gid) {
                                removed.push(r.name.clone());
                            }
                        } else if desired.insert(gid) {
                            added.push(r.name.clone());
                        }
                    }
                    for prev_gid in &prev.group_ids {
                        if !excluded.contains(prev_gid.as_str())
                            && let Some(name) = live_cpr_names.get(prev_gid.as_str())
                            && desired.insert(prev_gid.as_str())
                        {
                            added.push((*name).to_owned());
                        }
                    }
                }
                GroupActionMode::Normal => {
                    for r in &resolved {
                        let should_be_in = r.rule.admits(Some(&level), Some(&plan));
                        let currently_in = r
                            .cpr_gid
                            .as_deref()
                            .is_some_and(|gid| current_groups.contains(gid));
                        if should_be_in && !currently_in {
                            added.push(r.name.clone());
                        } else if !should_be_in && currently_in {
                            removed.push(r.name.clone());
                        }
                    }
                }
            }

            let target_w = match &mode {
                GroupActionMode::Restore(prev) => {
                    restore_target_weight(&config.rules, level, &plan, prev)
                }
                _ => winning_weight_rule(&config.rules, &level, &plan).map(|(_, w)| w),
            };
            let (weight_from, weight_to) = match target_w {
                Some(w) if acct_meta.weight != Some(w) => (acct_meta.weight, Some(w)),
                _ => (None, None),
            };

            if !added.is_empty() || !removed.is_empty() || weight_to.is_some() {
                add_count += added.len();
                remove_count += removed.len();
                weight_change_count += usize::from(weight_to.is_some());
                items.push(SyncPreviewItem {
                    account_id: a.account_id.clone(),
                    level,
                    plan,
                    added,
                    removed,
                    weight_from,
                    weight_to,
                });
            }
        }

        Ok(SyncPreview {
            total_accounts: supported_accounts.len(),
            affected_accounts: items.len(),
            add_count,
            remove_count,
            weight_change_count,
            warnings,
            items,
        })
    }

    /// 立即同步全部支持探测的账号：按当前 `(判定, 类型)` 补齐或移出规则关联分组，并更新规则权重；
    /// 手动分组和离开权重规则时的当前权重保留不动，结束后同步推进快照，避免后台重复触发
    ///
    /// # Errors
    /// 未开启自动分组、没有规则或调不通 CPR 管理接口时返回错误
    pub async fn sync_now(
        &self,
        host: &HostClient,
        accounts: &[AuthRuntimeAccount],
    ) -> Result<SyncResult, SyncError> {
        let _guard = self.sync.lock().await;
        self.hydrate(host).await?;
        let (config, _) = store::group_config(host).await?;
        if !config.enabled {
            return Err(SyncError::invalid("请先开启并保存自动分组"));
        }
        if config.rules.is_empty() {
            return Err(SyncError::invalid("请先添加并保存至少一条自动分组规则"));
        }

        let supported_accounts: Vec<&AuthRuntimeAccount> =
            accounts.iter().filter(|a| supported(a)).collect();
        let snapshot_ids: Vec<String> = supported_accounts
            .iter()
            .map(|a| a.account_id.clone())
            .collect();
        let snapshots: HashMap<String, store::GroupSnapshot> = stream::iter(snapshot_ids)
            .map(|id| async move {
                let snap = store::group_snapshot(host, &id).await?;
                Ok::<_, PluginFault>((id, snap))
            })
            .buffer_unordered(16)
            .try_collect()
            .await?;
        let mut plans = Vec::with_capacity(supported_accounts.len());
        let mut current_plans = HashMap::with_capacity(supported_accounts.len());
        for a in &supported_accounts {
            let snap = match snapshots.get(&a.account_id) {
                Some(snap) => snap.clone(),
                None => store::group_snapshot(host, &a.account_id).await?,
            };
            let level = snap.level;
            let plan = plan_of(a);
            let from = snap.grouped_level.map(|fl| {
                let fp = snap.grouped_plan.unwrap_or_else(|| plan.clone());
                (fl, fp)
            });
            let mode = decide_mode(&config.rules, level, &plan, snap.grouped_previous.as_ref());
            let needs_capture = needs_snapshot_capture(
                &config.rules,
                from.as_ref().map(|(fl, fp)| (*fl, fp.as_str())),
                (level, plan.as_str()),
                &mode,
                snap.grouped_previous.as_ref(),
            );
            let target_weight =
                winning_weight_rule(&config.rules, &level, &plan).map(|(id, w)| (id.to_owned(), w));
            current_plans.insert(a.account_id.clone(), plan.clone());
            plans.push(SyncAccountPlan {
                account_id: a.account_id.clone(),
                level,
                plan,
                from,
                target_weight,
                mode,
                existing_previous: snap.grouped_previous,
                captured_previous: None,
                needs_capture,
            });
        }

        let mut warnings = Vec::new();
        let mut statuses: BTreeMap<String, RuleStatus> = BTreeMap::new();
        let mut live_owned: Vec<(&GroupRule, String, String)> = Vec::new();
        for rule in config.rules.iter().filter(|r| r.group_id.is_none()) {
            let status = statuses.entry(rule.id.clone()).or_default();
            match self.ensure(host, rule).await {
                Ok((id, name)) => {
                    status.group_id = id.clone();
                    status.group_name = name.clone();
                    status.error = None;
                    live_owned.push((rule, id, name));
                }
                Err(error) => {
                    let msg = host_message(&error);
                    status.error = Some(msg.clone());
                    warnings.push(format!("规则“{}”同步跳过：{msg}", rule.name));
                }
            }
        }

        let admin = Admin::new(host);
        let cpr_groups = admin.groups().await.map_err(SyncError::upstream)?;
        let mut meta = admin
            .openai_account_meta()
            .await
            .map_err(SyncError::upstream)?;

        let mut live_existing: Vec<(&GroupRule, &str, String)> = Vec::new();
        for rule in config.rules.iter().filter(|r| r.group_id.is_some()) {
            let status = statuses.entry(rule.id.clone()).or_default();
            describe_existing(rule, Ok(&cpr_groups), status);
            if status.error.is_none() {
                live_existing.push((
                    rule,
                    rule.group_id.as_deref().unwrap_or_default(),
                    status.group_name.clone(),
                ));
            } else if let Some(err) = &status.error {
                warnings.push(format!("规则“{}”同步跳过：{err}", rule.name));
            }
        }

        let now = now_ms();
        let mut changes: Vec<Change> = plans
            .iter()
            .map(|p| Change {
                account_id: p.account_id.clone(),
                from: p.level,
                to: p.level,
                at_ms: now,
                added: Vec::new(),
                removed: Vec::new(),
                from_plan: None,
                to_plan: None,
                source: Some("manual".into()),
                weight_from: None,
                weight_to: None,
            })
            .collect();
        let mut failed_accounts = BTreeSet::new();

        for p in &mut plans {
            if p.needs_capture {
                if let Some(acct_meta) = meta.get(&p.account_id) {
                    p.captured_previous = Some(capture_previous_snapshot(
                        acct_meta,
                        &config.rules,
                        p.from.as_ref().map(|(fl, fp)| (*fl, fp.as_str())),
                    ));
                } else {
                    failed_accounts.insert(p.account_id.clone());
                }
            }
            if matches!(p.mode, GroupActionMode::Isolate)
                && !failed_accounts.contains(&p.account_id)
            {
                let has_live_target = live_owned
                    .iter()
                    .any(|(r, _, _)| r.admits(Some(&p.level), Some(&p.plan)))
                    || live_existing
                        .iter()
                        .any(|(r, _, _)| r.admits(Some(&p.level), Some(&p.plan)));
                if !has_live_target {
                    failed_accounts.insert(p.account_id.clone());
                }
            }
        }

        // 1. 对齐插件自建分组的成员
        let owned_plans: Vec<OwnedPlan<'_>> = plans
            .iter()
            .map(|p| OwnedPlan {
                account_id: &p.account_id,
                level: p.level,
                plan: &p.plan,
                mode: &p.mode,
            })
            .collect();
        let (owned_failed, owned_changed) = apply_owned_members(
            host,
            &live_owned,
            &owned_plans,
            Some(&meta),
            &failed_accounts,
            |i, rule| {
                let acct_meta = meta.get(&plans[i].account_id)?;
                let owned_gid = live_owned
                    .iter()
                    .find(|(r, _, _)| r.id == rule.id)
                    .map(|(_, gid, _)| gid.as_str())?;
                let currently_in = acct_meta.groups.iter().any(|g| g.id == owned_gid);
                let should_be_in = rule.admits(Some(&plans[i].level), Some(&plans[i].plan));
                (currently_in != should_be_in).then_some(should_be_in)
            },
            &mut changes,
            &mut statuses,
        )
        .await;
        for id in &owned_failed {
            failed_accounts.insert(id.clone());
        }
        for (rule, _, owned_name) in &live_owned {
            if let Some(err) = statuses.get(&rule.id).and_then(|s| s.error.as_deref()) {
                warnings.push(format!("分组“{owned_name}”成员更新失败：{err}"));
            }
        }

        // 2. 若插件分组发生过变动且还需要整体写回 CPR 分组，必须先刷新账号元数据，避免覆盖刚改过的自建分组
        let mut cpr_write_error: Option<String> = None;
        let needs_cpr = !live_existing.is_empty()
            || plans.iter().any(|p| {
                p.target_weight.is_some()
                    || matches!(
                        p.mode,
                        GroupActionMode::Isolate | GroupActionMode::Restore(_)
                    )
            });
        if needs_cpr {
            if owned_changed {
                meta = admin
                    .openai_account_meta()
                    .await
                    .map_err(SyncError::upstream)?;
            }
            let intents: Vec<CprAccountIntent<'_>> = plans
                .iter()
                .map(|p| CprAccountIntent {
                    account_id: &p.account_id,
                    level: p.level,
                    plan: &p.plan,
                    mode: &p.mode,
                    target_weight: p.target_weight.as_ref().map(|(id, w)| (id.as_str(), *w)),
                })
                .collect();
            let owned_refs: Vec<(&GroupRule, &str, &str)> = live_owned
                .iter()
                .map(|(rule, gid, name)| (*rule, gid.as_str(), name.as_str()))
                .collect();
            let existing_refs: Vec<(&GroupRule, &str, &str)> = live_existing
                .iter()
                .map(|(rule, gid, name)| (*rule, *gid, name.as_str()))
                .collect();
            let (cpr_failed, err) = execute_cpr_batches(
                &admin,
                &config.rules,
                &cpr_groups,
                &meta,
                &owned_refs,
                &existing_refs,
                &intents,
                &failed_accounts,
                |i, rule| {
                    let acct_meta = meta.get(&plans[i].account_id)?;
                    let gid = rule.group_id.as_deref()?;
                    let currently_in = acct_meta.groups.iter().any(|g| g.id == gid);
                    let should_be_in = rule.admits(Some(&plans[i].level), Some(&plans[i].plan));
                    (currently_in != should_be_in).then_some(should_be_in)
                },
                &mut changes,
                &mut statuses,
            )
            .await;
            failed_accounts.extend(cpr_failed);
            cpr_write_error = err;
        }

        let mut affected_accounts = 0_usize;
        let mut add_count = 0_usize;
        let mut remove_count = 0_usize;
        let mut weight_change_count = 0_usize;
        let mut recorded_changes = Vec::new();

        for (i, p) in plans.iter().enumerate() {
            if failed_accounts.contains(&p.account_id) {
                continue;
            }
            store::set_grouped_snapshot(host, &p.account_id, p.level, &p.plan, p.next_previous())
                .await?;
            let c = &changes[i];
            if !c.added.is_empty() || !c.removed.is_empty() || c.weight_to.is_some() {
                affected_accounts += 1;
                add_count += c.added.len();
                remove_count += c.removed.len();
                weight_change_count += usize::from(c.weight_to.is_some());
                recorded_changes.push(c.clone());
            }
        }

        let mut next_plans = current_plans;
        {
            let mut state = lock(&self.state);
            state.scanned = true;
            state.retry.retain(|id| failed_accounts.contains(id));
            state.retry.extend(failed_accounts.iter().cloned());
            for id in &failed_accounts {
                next_plans.remove(id);
            }
            state.last_plans = next_plans;
            state.status.synced_ms = now;
            state.status.rules = statuses;
            state.status.error.clone_from(&cpr_write_error);
            for change in recorded_changes.into_iter().rev() {
                state.status.changes.insert(0, change);
            }
            state.status.changes.truncate(MAX_CHANGES);
        }
        self.persist_runtime_state(host).await;

        if let Some(reason) = cpr_write_error {
            return Err(SyncError::upstream(reason));
        }

        Ok(SyncResult {
            total_accounts: plans.len(),
            affected_accounts,
            add_count,
            remove_count,
            weight_change_count,
            warnings,
        })
    }

    /// 建（或找到）插件新建的分组，返回 CPR 里的 ID 和当前名称
    async fn ensure(
        &self,
        host: &HostClient,
        rule: &GroupRule,
    ) -> Result<(String, String), PluginFault> {
        let group = host
            .ensure_group(GroupEnsureRequest {
                resource_key: rule.id.clone(),
                name: rule.name.clone(),
                color: rule.color.clone(),
                description: Some("账号探测插件按规则自动同步成员".into()),
            })
            .await?;
        lock(&self.state).owned_group_ids.insert(group.id.clone());
        Ok((group.id, group.name))
    }
}

struct OwnedPlan<'a> {
    account_id: &'a str,
    level: Level,
    plan: &'a str,
    mode: &'a GroupActionMode,
}

#[allow(clippy::too_many_arguments)]
async fn apply_owned_members(
    host: &HostClient,
    live_owned: &[(&GroupRule, String, String)],
    plans: &[OwnedPlan<'_>],
    pre_meta: Option<&HashMap<String, AccountAdminMeta>>,
    skip_accounts: &BTreeSet<String>,
    normal_action: impl Fn(usize, &GroupRule) -> Option<bool>,
    changes: &mut [Change],
    statuses: &mut BTreeMap<String, RuleStatus>,
) -> (BTreeSet<String>, bool) {
    let mut failed_accounts = BTreeSet::new();
    let mut changed = false;
    for (rule, group_id, group_name) in live_owned {
        let actions: Vec<(usize, bool)> = plans
            .iter()
            .enumerate()
            .filter(|(_, p)| !skip_accounts.contains(p.account_id))
            .filter_map(|(i, p)| match p.mode {
                GroupActionMode::Isolate => {
                    let should_be_in = rule.admits(Some(&p.level), Some(p.plan));
                    if let Some(acct_meta) = pre_meta.and_then(|m| m.get(p.account_id)) {
                        let currently_in = acct_meta.groups.iter().any(|g| g.id == *group_id);
                        (currently_in != should_be_in).then_some((i, should_be_in))
                    } else {
                        normal_action(i, rule).map(|a| (i, a))
                    }
                }
                GroupActionMode::Restore(snap) => {
                    let should_be_in = rule.admits(Some(&p.level), Some(p.plan));
                    if let Some(acct_meta) = pre_meta.and_then(|m| m.get(p.account_id)) {
                        let currently_in = acct_meta.groups.iter().any(|g| g.id == *group_id);
                        (currently_in != should_be_in).then_some((i, should_be_in))
                    } else if should_be_in {
                        Some((i, true))
                    } else {
                        let _ = snap;
                        normal_action(i, rule).filter(|add| !*add).map(|a| (i, a))
                    }
                }
                GroupActionMode::Normal => normal_action(i, rule).map(|a| (i, a)),
            })
            .collect();
        if actions.is_empty() {
            continue;
        }
        changed = true;
        let status = statuses.entry(rule.id.clone()).or_default();
        let mut rule_error = None;
        for chunk in actions.chunks(CHUNK) {
            if rule_error.is_some() {
                for &(i, _) in chunk {
                    failed_accounts.insert(plans[i].account_id.to_owned());
                }
                continue;
            }
            let pick = |add: bool| -> Vec<String> {
                chunk
                    .iter()
                    .filter(|(_, a)| *a == add)
                    .map(|(i, _)| plans[*i].account_id.to_owned())
                    .collect()
            };
            if let Err(error) = host
                .change_group_members(GroupMembersChange {
                    resource_key: rule.id.clone(),
                    add: pick(true),
                    remove: pick(false),
                })
                .await
            {
                rule_error = Some(error);
                for &(i, _) in chunk {
                    failed_accounts.insert(plans[i].account_id.to_owned());
                }
            } else {
                for &(i, add) in chunk {
                    let list = if add {
                        &mut changes[i].added
                    } else {
                        &mut changes[i].removed
                    };
                    list.push(group_name.clone());
                }
            }
        }
        if let Some(error) = rule_error {
            status.error = Some(host_message(&error));
        }
    }
    (failed_accounts, changed)
}

fn describe_existing(
    rule: &GroupRule,
    groups: Result<&[AccountGroupRef], &String>,
    status: &mut RuleStatus,
) {
    let gid = rule.group_id.as_deref().unwrap_or_default();
    status.group_id = gid.to_owned();
    status.group_name.clone_from(&rule.name);
    match groups {
        Ok(groups) => match groups.iter().find(|g| g.id == gid) {
            Some(group) => {
                status.group_name.clone_from(&group.name);
                status.error = None;
            }
            None => {
                status.error = Some("CPR 里找不到这个分组（可能已删除），请删掉这条规则".into());
            }
        },
        Err(reason) => status.error = Some(reason.clone()),
    }
}

type CprBatchKey = (Option<Vec<String>>, Option<u16>);

struct CprAccountIntent<'a> {
    account_id: &'a str,
    level: Level,
    plan: &'a str,
    mode: &'a GroupActionMode,
    target_weight: Option<(&'a str, u16)>,
}

#[allow(clippy::too_many_arguments)]
async fn execute_cpr_batches(
    admin: &Admin<'_>,
    rules: &[GroupRule],
    cpr_groups: &[AccountGroupRef],
    meta: &HashMap<String, AccountAdminMeta>,
    live_owned: &[(&GroupRule, &str, &str)],
    live_existing: &[(&GroupRule, &str, &str)],
    intents: &[CprAccountIntent<'_>],
    skip_accounts: &BTreeSet<String>,
    rule_action: impl Fn(usize, &GroupRule) -> Option<bool>,
    changes: &mut [Change],
    statuses: &mut BTreeMap<String, RuleStatus>,
) -> (BTreeSet<String>, Option<String>) {
    let mut live_cpr_names: HashMap<&str, &str> = cpr_groups
        .iter()
        .map(|g| (g.id.as_str(), g.name.as_str()))
        .collect();
    for &(_, gid, name) in live_owned.iter().chain(live_existing.iter()) {
        live_cpr_names.entry(gid).or_insert(name);
    }

    let mut batches: BTreeMap<CprBatchKey, Vec<usize>> = BTreeMap::new();
    let mut planned_groups: Vec<(Vec<String>, Vec<String>)> =
        vec![(Vec::new(), Vec::new()); intents.len()];
    let mut planned_weights: Vec<(Option<u16>, Option<u16>)> = vec![(None, None); intents.len()];

    for (i, intent) in intents.iter().enumerate() {
        if skip_accounts.contains(intent.account_id) {
            continue;
        }
        let Some(acct_meta) = meta.get(intent.account_id) else {
            continue;
        };
        let current: BTreeSet<&str> = acct_meta.groups.iter().map(|g| g.id.as_str()).collect();
        let mut added_names = Vec::new();
        let mut removed_names = Vec::new();
        let (desired, desired_weight): (BTreeSet<&str>, Option<u16>) = match intent.mode {
            GroupActionMode::Isolate => {
                let desired: BTreeSet<&str> = live_owned
                    .iter()
                    .chain(live_existing.iter())
                    .filter(|(rule, _, _)| rule.admits(Some(&intent.level), Some(intent.plan)))
                    .map(|(_, gid, _)| *gid)
                    .collect();
                for g in &acct_meta.groups {
                    if !desired.contains(g.id.as_str()) {
                        removed_names.push(g.name.clone());
                    }
                }
                for &gid in &desired {
                    if !current.contains(gid)
                        && let Some(name) = live_cpr_names.get(gid)
                    {
                        added_names.push((*name).to_owned());
                    }
                }
                let weight = intent
                    .target_weight
                    .and_then(|(_, w)| (acct_meta.weight != Some(w)).then_some(w));
                (desired, weight)
            }
            GroupActionMode::Restore(snap) => {
                let excluded: BTreeSet<&str> = live_owned
                    .iter()
                    .chain(live_existing.iter())
                    .filter(|(rule, _, _)| !rule.admits(Some(&intent.level), Some(intent.plan)))
                    .map(|(_, gid, _)| *gid)
                    .collect();
                let mut desired = current.clone();
                for (rule, gid, name) in live_existing {
                    if !rule.admits(Some(&intent.level), Some(intent.plan)) {
                        if desired.remove(gid) {
                            removed_names.push((*name).to_owned());
                        }
                    } else if desired.insert(gid) {
                        added_names.push((*name).to_owned());
                    }
                }
                for prev_gid in &snap.group_ids {
                    if !excluded.contains(prev_gid.as_str())
                        && let Some(name) = live_cpr_names.get(prev_gid.as_str())
                        && desired.insert(prev_gid.as_str())
                    {
                        added_names.push((*name).to_owned());
                    }
                }
                let weight = restore_target_weight(rules, intent.level, intent.plan, snap)
                    .filter(|w| acct_meta.weight != Some(*w));
                (desired, weight)
            }
            GroupActionMode::Normal => {
                let mut desired = current.clone();
                for (rule, gid, name) in live_existing {
                    match rule_action(i, rule) {
                        Some(true) if desired.insert(gid) => added_names.push((*name).to_owned()),
                        Some(false) if desired.remove(gid) => {
                            removed_names.push((*name).to_owned())
                        }
                        _ => {}
                    }
                }
                let weight = intent
                    .target_weight
                    .and_then(|(_, w)| (acct_meta.weight != Some(w)).then_some(w));
                (desired, weight)
            }
        };

        let desired_groups =
            (desired != current).then(|| desired.into_iter().map(str::to_owned).collect());
        if desired_groups.is_some() || desired_weight.is_some() {
            planned_groups[i] = (added_names, removed_names);
            planned_weights[i] = (acct_meta.weight, desired_weight);
            batches
                .entry((desired_groups, desired_weight))
                .or_default()
                .push(i);
        }
    }

    let mut failed = BTreeSet::new();
    let mut batch_error = None;
    for ((group_ids, weight), indexes) in &batches {
        let ids: Vec<String> = indexes
            .iter()
            .map(|i| intents[*i].account_id.to_owned())
            .collect();
        match admin
            .batch_update_accounts(&ids, None, None, group_ids.as_deref(), *weight)
            .await
        {
            Ok(()) => {
                for &i in indexes {
                    let (added_names, removed_names) = &planned_groups[i];
                    changes[i].added.extend(added_names.iter().cloned());
                    changes[i].removed.extend(removed_names.iter().cloned());
                    if let (wf, Some(wt)) = planned_weights[i] {
                        changes[i].weight_from = wf;
                        changes[i].weight_to = Some(wt);
                    }
                }
            }
            Err(reason) => {
                batch_error = Some(reason.clone());
                for &i in indexes {
                    failed.insert(intents[i].account_id.to_owned());
                    if group_ids.is_some() {
                        for (rule, _, _) in live_existing {
                            if !matches!(intents[i].mode, GroupActionMode::Normal)
                                || rule_action(i, rule).is_some()
                            {
                                statuses.entry(rule.id.clone()).or_default().error =
                                    Some(reason.clone());
                            }
                        }
                    }
                    if let Some((rule_id, _)) = intents[i].target_weight {
                        statuses.entry(rule_id.to_owned()).or_default().error =
                            Some(reason.clone());
                    }
                }
            }
        }
    }

    (failed, batch_error)
}
