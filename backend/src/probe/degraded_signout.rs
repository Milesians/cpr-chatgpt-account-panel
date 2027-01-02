//! 判定降智自动登出所有设备：统一配置、条件匹配与执行记录
//!
//! 当账号的测票当前判定（连续 3 次确认）变为 `Level::Degraded`（降智），且账号启用并命中
//! 配置的账号类型（ProLite / Pro）时，自动执行 `devices::sign_out_all`（连同 CPR 当前会话
//! 一起登出），并标记该账号已主动/自动登出以取消后续后台自动重登。

use std::collections::BTreeSet;
use std::time::Duration;

use gateway_plugin_sdk::{
    PluginFault,
    call::host::{AuthRuntimeAccount, LogLevel},
    client::HostClient,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::chatgpt;
use crate::clock::now_ms;
use crate::devices;
use crate::probe::config::Config;
use crate::probe::health::AutoSignOutNotice;
use crate::probe::host;
use crate::probe::runner::supported;
use crate::probe::store::{self, PendingDegradedSignOut};
use crate::probe::verdict::Level;

pub const ALLOWED_PLANS: [&str; 2] = ["prolite", "pro"];
const MAX_RECORDS: usize = 20;
const MAX_PER_RECONCILE: usize = 4;
const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_BUDGET: Duration = Duration::from_secs(12);

/// 统一配置：判定降智时自动登出所有设备
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DegradedSignOutConfig {
    pub enabled: bool,
    /// 命中的账号类型（仅支持 `"prolite"`、`"pro"`）
    #[serde(default)]
    pub plans: Vec<String>,
    /// 最近一次开启（或保持开启更新）时的基线时间；早于此时间的待处理事件不回溯执行
    #[serde(default)]
    pub enabled_since_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigInput {
    pub enabled: bool,
    #[serde(default)]
    pub plans: Vec<String>,
}

/// 单次降智自动登出执行记录
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegradedSignOutRecord {
    pub account_id: String,
    pub plan: String,
    pub from: Level,
    pub model: String,
    pub at_ms: i64,
    pub success: bool,
    pub signed_out: usize,
    pub cpr_voided: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DegradedSignOutState {
    pub updated_ms: i64,
    /// 最近的执行记录，新的在前，最多 [`MAX_RECORDS`] 条
    pub records: Vec<DegradedSignOutRecord>,
}

/// 归一化套餐类型：只识别本功能支持的 ProLite 与 Pro
#[must_use]
pub fn canonical_plan(plan: Option<&str>) -> Option<&'static str> {
    let normalized = plan?.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "prolite" | "pro_lite" | "pro-lite" => Some("prolite"),
        "pro" => Some("pro"),
        _ => None,
    }
}

/// 套餐显示名称
#[must_use]
pub fn plan_label(plan: &str) -> &'static str {
    match canonical_plan(Some(plan)) {
        Some("prolite") => "ProLite",
        Some("pro") => "Pro",
        _ => "未知",
    }
}

/// 账号是否命中已勾选的账号类型条件
#[must_use]
pub fn matches_plan(account: &AuthRuntimeAccount, plans: &[String]) -> bool {
    let Some(plan) = canonical_plan(account.plan_type.as_deref()) else {
        return false;
    };
    plans.iter().any(|p| canonical_plan(Some(p)) == Some(plan))
}

/// 校验并生成新配置
///
/// # Errors
/// 套餐选项无效，或开启开关但未选择任何账号类型时返回原因
pub fn apply_input(
    current: &DegradedSignOutConfig,
    input: ConfigInput,
    now: i64,
) -> Result<DegradedSignOutConfig, String> {
    let mut normalized = BTreeSet::new();
    for raw in input.plans {
        let Some(plan) = canonical_plan(Some(&raw)) else {
            return Err("账号类型条件仅支持 ProLite 和 Pro".into());
        };
        normalized.insert(plan.to_owned());
    }
    let plans: Vec<String> = ALLOWED_PLANS
        .iter()
        .filter(|p| normalized.contains(**p))
        .map(|p| (*p).to_owned())
        .collect();
    if input.enabled && plans.is_empty() {
        return Err("开启前请至少选择一种账号类型（ProLite 或 Pro）".into());
    }
    let enabled_since_ms = if !input.enabled {
        0
    } else if !current.enabled || current.enabled_since_ms <= 0 {
        now
    } else {
        current.enabled_since_ms
    };
    Ok(DegradedSignOutConfig {
        enabled: input.enabled,
        plans,
        enabled_since_ms,
    })
}

enum SignOutOutcome {
    Done {
        revision: u64,
        signed_out: usize,
        cpr_voided: bool,
    },
    Failed {
        revision: Option<u64>,
        signed_out: usize,
        cpr_voided: bool,
        cpr_voided_early: bool,
        message: String,
    },
}

async fn run_sign_out_all(host: &HostClient, account_id: &str) -> SignOutOutcome {
    let account = match host::account(host, account_id).await {
        Ok(account) => account,
        Err(error) => {
            return SignOutOutcome::Failed {
                revision: None,
                signed_out: 0,
                cpr_voided: false,
                cpr_voided_early: false,
                message: chatgpt::host_problem(&error).message,
            };
        }
    };
    if let Some(problem) = chatgpt::blocker(&account, now_ms()) {
        return SignOutOutcome::Failed {
            revision: None,
            signed_out: 0,
            cpr_voided: false,
            cpr_voided_early: false,
            message: problem.message,
        };
    }
    let revision = account.credential_revision;
    match devices::sign_out_all(host, account_id, None).await {
        Ok(out) => SignOutOutcome::Done {
            revision,
            signed_out: out.signed_out,
            cpr_voided: out.cpr_voided,
        },
        Err((out, problem)) => {
            let message = if out.signed_out > 0 {
                format!("已登出 {} 台。{}", out.signed_out, problem.message)
            } else {
                problem.message
            };
            SignOutOutcome::Failed {
                revision: Some(revision),
                signed_out: out.signed_out,
                cpr_voided: out.cpr_voided,
                cpr_voided_early: problem.code == "cpr_voided_early",
                message,
            }
        }
    }
}

/// 若该账号存在待执行的降智自动登出事件，按最新统一配置执行一次。返回是否实际执行了登出尝试
pub async fn execute_for_account(
    host: &HostClient,
    probe_config: &Config,
    account: &AuthRuntimeAccount,
) -> bool {
    if host.remaining_budget().is_some_and(|b| b < MIN_BUDGET) {
        return false;
    }
    let pending = match store::claim_pending_degraded_signout(host, &account.account_id).await {
        Ok(Some(pending)) => pending,
        Ok(None) => return false,
        Err(error) => {
            host::log(
                host,
                "degraded_signout_claim_failed",
                LogLevel::Warn,
                json!({"account_id": account.account_id, "code": format!("{:?}", error.code)}),
            )
            .await;
            return false;
        }
    };
    let config = match store::degraded_signout_config(host).await {
        Ok((cfg, _)) => cfg,
        Err(error) => {
            host::log(
                host,
                "degraded_signout_config_failed",
                LogLevel::Warn,
                json!({"account_id": account.account_id, "code": format!("{:?}", error.code)}),
            )
            .await;
            return false;
        }
    };
    if !eligible(&config, account, &pending) {
        return false;
    }
    let plan = canonical_plan(account.plan_type.as_deref())
        .unwrap_or("unknown")
        .to_owned();
    let budget = host
        .remaining_budget()
        .unwrap_or(Duration::from_secs(120))
        .saturating_sub(Duration::from_secs(5))
        .min(SIGN_OUT_TIMEOUT);
    let outcome = tokio::time::timeout(budget, run_sign_out_all(host, &account.account_id))
        .await
        .unwrap_or_else(|_| SignOutOutcome::Failed {
            revision: None,
            signed_out: 0,
            cpr_voided: false,
            cpr_voided_early: false,
            message: "登出所有设备超时".into(),
        });

    let (success, signed_out, cpr_voided, error) = match outcome {
        SignOutOutcome::Done {
            revision,
            signed_out,
            cpr_voided,
        } => {
            crate::login::record_sign_out(host, &account.account_id, revision, "auto_degraded")
                .await;
            (true, signed_out, cpr_voided, None)
        }
        SignOutOutcome::Failed {
            revision,
            signed_out,
            cpr_voided,
            cpr_voided_early,
            message,
        } => {
            if let Some(rev) = revision
                && (cpr_voided || cpr_voided_early)
            {
                crate::login::record_sign_out(host, &account.account_id, rev, "auto_degraded")
                    .await;
            }
            (false, signed_out, cpr_voided, Some(message))
        }
    };

    let at_ms = now_ms();
    let record = DegradedSignOutRecord {
        account_id: account.account_id.clone(),
        plan: plan.clone(),
        from: pending.from,
        model: pending.model.clone(),
        at_ms,
        success,
        signed_out,
        cpr_voided,
        error: error.clone(),
    };
    if let Err(err) = append_record(host, record).await {
        host::log(
            host,
            "degraded_signout_state_save_failed",
            LogLevel::Warn,
            json!({"account_id": account.account_id, "code": format!("{:?}", err.code)}),
        )
        .await;
    }

    let notice = AutoSignOutNotice {
        plan,
        signed_out,
        cpr_voided,
        success,
        error,
    };
    if let Err(err) = store::enqueue_auto_sign_out_notice(
        host,
        &account.account_id,
        pending.from,
        &pending.model,
        &notice,
        probe_config.telegram_enabled,
    )
    .await
    {
        host::log(
            host,
            "degraded_signout_notice_failed",
            LogLevel::Warn,
            json!({"account_id": account.account_id, "code": format!("{:?}", err.code)}),
        )
        .await;
    }

    host::log(
        host,
        if success {
            "degraded_signout_succeeded"
        } else {
            "degraded_signout_failed"
        },
        if success {
            LogLevel::Info
        } else {
            LogLevel::Warn
        },
        json!({
            "account_id": account.account_id,
            "signed_out": signed_out,
            "cpr_voided": cpr_voided,
        }),
    )
    .await;
    true
}

/// 维护任务兜底消费未完成的降智自动登出事件（例如测票刚完成时预算不足或进程重启）
///
/// 仅对预读快照中存在待处理事件的账号发起认领与登出；返回实际执行过登出的账号 ID（用于本轮即时派发 TG 通知）
pub async fn reconcile_pending(
    host: &HostClient,
    probe_config: &Config,
    accounts: &[AuthRuntimeAccount],
    metas: &std::collections::HashMap<String, store::TurnstateMeta>,
) -> Vec<String> {
    let config = match store::degraded_signout_config(host).await {
        Ok((cfg, _)) => cfg,
        Err(error) => {
            host::log(
                host,
                "degraded_signout_config_failed",
                LogLevel::Warn,
                json!({"code": format!("{:?}", error.code)}),
            )
            .await;
            return Vec::new();
        }
    };
    if !config.enabled || config.plans.is_empty() {
        return Vec::new();
    }
    let mut executed = Vec::new();
    for account in accounts.iter().filter(|a| {
        a.enabled
            && supported(a)
            && matches_plan(a, &config.plans)
            && metas
                .get(&a.account_id)
                .is_none_or(|m| m.has_pending_degraded_signout)
    }) {
        if executed.len() >= MAX_PER_RECONCILE
            || host.remaining_budget().is_some_and(|b| b < MIN_BUDGET)
        {
            break;
        }
        if execute_for_account(host, probe_config, account).await {
            executed.push(account.account_id.clone());
        }
    }
    executed
}

fn eligible(
    config: &DegradedSignOutConfig,
    account: &AuthRuntimeAccount,
    pending: &PendingDegradedSignOut,
) -> bool {
    config.enabled
        && account.enabled
        && supported(account)
        && matches_plan(account, &config.plans)
        && (config.enabled_since_ms <= 0 || pending.at_ms >= config.enabled_since_ms)
}

async fn append_record(
    host: &HostClient,
    record: DegradedSignOutRecord,
) -> Result<(), PluginFault> {
    store::update_degraded_signout_state(host, |state| {
        state.updated_ms = record.at_ms;
        state.records.insert(0, record.clone());
        state.records.truncate(MAX_RECORDS);
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_only_prolite_and_pro() {
        assert_eq!(canonical_plan(Some("prolite")), Some("prolite"));
        assert_eq!(canonical_plan(Some(" ProLite ")), Some("prolite"));
        assert_eq!(canonical_plan(Some("pro_lite")), Some("prolite"));
        assert_eq!(canonical_plan(Some("pro-lite")), Some("prolite"));
        assert_eq!(canonical_plan(Some("PRO")), Some("pro"));
        assert_eq!(canonical_plan(Some("plus")), None);
        assert_eq!(canonical_plan(Some("team")), None);
        assert_eq!(canonical_plan(None), None);
    }

    #[test]
    fn validates_and_preserves_enabled_since() {
        let initial = DegradedSignOutConfig::default();
        assert!(
            apply_input(
                &initial,
                ConfigInput {
                    enabled: true,
                    plans: vec![],
                },
                1000,
            )
            .is_err()
        );
        assert!(
            apply_input(
                &initial,
                ConfigInput {
                    enabled: true,
                    plans: vec!["plus".into()],
                },
                1000,
            )
            .is_err()
        );

        let enabled = apply_input(
            &initial,
            ConfigInput {
                enabled: true,
                plans: vec!["PRO".into(), "prolite".into(), "pro_lite".into()],
            },
            1000,
        )
        .unwrap();
        assert!(enabled.enabled);
        assert_eq!(enabled.plans, vec!["prolite", "pro"]);
        assert_eq!(enabled.enabled_since_ms, 1000);

        // 保持开启并修改条件时不重置 enabled_since_ms
        let updated = apply_input(
            &enabled,
            ConfigInput {
                enabled: true,
                plans: vec!["pro".into()],
            },
            2000,
        )
        .unwrap();
        assert_eq!(updated.plans, vec!["pro"]);
        assert_eq!(updated.enabled_since_ms, 1000);

        // 关闭时清空 enabled_since_ms，允许保留所选套餐或清空
        let disabled = apply_input(
            &updated,
            ConfigInput {
                enabled: false,
                plans: vec![],
            },
            3000,
        )
        .unwrap();
        assert!(!disabled.enabled);
        assert_eq!(disabled.enabled_since_ms, 0);
    }
}
