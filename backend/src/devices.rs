//! 登录设备管理：经 CPR 官方管理接口读取与登出账号登录设备
//!
//! - 列表：`GET /api/admin/accounts/devices?accountId=...`
//! - 登出：`POST /api/admin/accounts/devices/sign-out`（`scope: "one"` 单台、`scope: "all"` 经官方
//!   `logout_all` 全部登出）
//! - 登出其他设备：基于官方列表与单台登出，逐台执行前复核 `version`、CPR 当前会话与设备集合未变化
//!
//! 插件不再读取 `access_token` 或拆解 JWT `session_id`，设备哈希与 Desktop WebView 请求头均由 CPR 统一维护

use std::collections::BTreeSet;

use gateway_plugin_sdk::client::HostClient;
use serde::Serialize;

use crate::admin::{
    AccountDeviceData, AccountDevicesData, Admin, AdminError, DeviceSignOutProblemData,
};
use crate::chatgpt::Problem;
use crate::clock::{now_ms, parse_rfc3339};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Device {
    /// 登出时用来指认设备（CPR 签发的 64 位 SHA-256 哈希，不含上游会话 ID）
    pub id: String,
    pub name: String,
    pub platform: String,
    /// 在这台设备上登录的客户端（ChatGPT、Codex…）
    pub apps: Vec<String>,
    /// ChatGPT 说令牌的会话在这台设备上
    pub current: bool,
    /// CPR 令牌所在的会话：不能单独登出
    pub in_use: bool,
    /// 受信任的设备免二次验证
    pub trusted: bool,
    /// 已登出或不可单独登出的历史记录
    pub signed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_signed_in_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub location: String,
    pub city: String,
    pub region: String,
    pub country: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Devices {
    /// CPR 列表版本号（64 位 SHA-256 哈希，用于登出时的凭据版本一致性校验）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    pub devices: Vec<Device>,
    /// 恰好一台是 CPR 的会话：只有这时才能一起登出其他设备
    pub in_use_known: bool,
    pub checked_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AllSignedOut {
    pub signed_out: usize,
    /// CPR 自己的会话也登出了：它的令牌不能用了，要重新登录写回 CPR
    pub cpr_voided: bool,
    /// 已由 CPR 经官方 `logout_all` 请求全局登出（由上游异步传播）
    #[serde(default)]
    pub all_requested: bool,
}

/// CPR 设备 ID 与列表版本均为 64 位十六进制 SHA-256 摘要
#[must_use]
pub fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn device_in_use(d: &AccountDeviceData) -> bool {
    d.current || d.credential_session
}

/// 将 CPR 管理接口返回的设备列表转换为面板模型
#[must_use]
pub fn from_admin(data: AccountDevicesData, fallback_now: i64) -> Devices {
    let checked_at_ms = data
        .checked_at
        .as_deref()
        .and_then(|s| parse_rfc3339(s.trim()))
        .unwrap_or(fallback_now);
    let mut in_use_count = 0usize;
    let devices = data
        .devices
        .into_iter()
        .map(|d| {
            let in_use = device_in_use(&d);
            if in_use {
                in_use_count += 1;
            }
            let signed_out = !d.can_sign_out && !in_use;
            Device {
                id: d.id,
                name: d.name,
                platform: d.platform,
                apps: d.apps,
                current: d.current,
                in_use,
                trusted: d.trusted,
                signed_out,
                last_signed_in_ms: d
                    .signed_in_at
                    .as_deref()
                    .and_then(|s| parse_rfc3339(s.trim())),
                location: d.location,
                city: String::new(),
                region: String::new(),
                country: String::new(),
            }
        })
        .collect();
    Devices {
        version: data.version,
        devices,
        in_use_known: in_use_count == 1,
        checked_at_ms,
    }
}

fn strip_admin_prefix(raw: &str) -> &str {
    if let Some((_, rest)) = raw.split_once("）：")
        && !rest.trim().is_empty()
    {
        return rest.trim();
    }
    raw.trim()
}

/// 将 CPR 管理接口的 HTTP 失败映射为面板 [`Problem`]
#[must_use]
pub fn admin_error_problem(error: &AdminError) -> Problem {
    let msg = strip_admin_prefix(&error.message);
    let or_default = |fallback: &str| {
        if msg.is_empty() {
            fallback.to_owned()
        } else {
            msg.to_owned()
        }
    };
    match error.status {
        Some(404) => Problem::new("not_found", or_default("CPR 里没有这个账号")),
        Some(400) if msg.contains("不支持") => Problem::new(
            "unsupported_account",
            or_default("该账号不支持登录设备管理"),
        ),
        Some(400) => Problem::new("invalid_request", or_default("设备操作参数无效")),
        Some(401 | 403) => Problem::new(
            "account_unavailable",
            or_default("CPR 拒绝了登录设备管理请求（没有权限）"),
        ),
        Some(409) => Problem::new(
            "devices_changed",
            or_default("账号凭据已变化，请重新打开登录设备"),
        ),
        Some(429) => Problem::new("rate_limited", "ChatGPT 限制了查询频率，请稍后重试"),
        Some(503) if msg.contains("凭据已失效") => Problem::new(
            "oauth_unauthorized",
            or_default("账号凭据已失效，请重新授权"),
        ),
        Some(503) if msg.contains("刷新凭据") || msg.contains("已过期") => Problem::new(
            "token_expired",
            or_default("账号凭据已过期，请刷新凭据或重新授权"),
        ),
        _ => Problem::new(
            "upstream_unavailable",
            or_default("读取或操作登录设备失败，请稍后重试"),
        ),
    }
}

/// 将 CPR `POST /api/admin/accounts/devices/sign-out` 返回的 `problem` 映射为面板 [`Problem`]
#[must_use]
pub fn sign_out_problem(problem: &DeviceSignOutProblemData) -> Problem {
    let message = problem.message.trim();
    let msg = |fallback: &str| {
        if message.is_empty() {
            fallback.to_owned()
        } else {
            message.to_owned()
        }
    };
    match problem.code.as_str() {
        "device_missing" => Problem::new("device_not_found", msg("设备列表已变化，请刷新后重试")),
        "current_protected" => Problem::new(
            "device_in_use",
            msg("这是 CPR 正在使用的登录，不能单独登出"),
        ),
        "account_changed" => {
            Problem::new("devices_changed", msg("账号凭据已变化，请重新打开登录设备"))
        }
        "cpr_voided_early" => Problem::new(
            "cpr_voided_early",
            msg("账号凭据已失效，操作已停止，请重新授权"),
        ),
        "sign_out_unconfirmed" | "request_unconfirmed" => Problem::new(
            "revoke_unconfirmed",
            msg("尚未确认设备登出结果，请刷新列表核对"),
        ),
        "sessions_unavailable" => {
            Problem::new("unsupported_account", msg("该账号暂不支持登录设备管理"))
        }
        "invalid_response" => {
            Problem::new("invalid_response", msg("ChatGPT 返回了无法识别的设备列表"))
        }
        _ => Problem::new(
            "upstream_unavailable",
            msg("ChatGPT 未接受设备请求，操作已停止"),
        ),
    }
}

async fn fetch_devices(host: &HostClient, account_id: &str) -> Result<AccountDevicesData, Problem> {
    let data = Admin::new(host)
        .account_devices(account_id)
        .await
        .map_err(|e| admin_error_problem(&e))?;
    if !valid_hash(&data.version) {
        return Err(Problem::new(
            "invalid_response",
            "CPR 返回的设备列表版本号无效，请确认 CPR 版本为 3.71.0 或更高",
        ));
    }
    Ok(data)
}

/// 列出设备（经 CPR 官方 `GET /api/admin/accounts/devices`）
///
/// # Errors
/// 账号不能查、CPR 拒绝或上游回答无法识别时返回错误
pub async fn devices(host: &HostClient, account_id: &str) -> Result<Devices, Problem> {
    let data = fetch_devices(host, account_id).await?;
    Ok(from_admin(data, now_ms()))
}

/// 登出一台设备（按 CPR 返回的设备哈希 ID）
///
/// 若调用方未提供列表 `version`，会先向 CPR 重新读取一次列表并校验目标设备。
///
/// # Errors
/// 设备不在列表里、是 CPR 的会话、已经登出、版本变化或上游未确认时返回错误
pub async fn sign_out(
    host: &HostClient,
    account_id: &str,
    device: &str,
    version: Option<&str>,
) -> Result<(), Problem> {
    if !valid_hash(device) {
        return Err(Problem::new(
            "device_not_found",
            "设备列表已变化，请刷新后重试",
        ));
    }
    let resolved_version = match version.filter(|v| valid_hash(v)) {
        Some(v) => v.to_owned(),
        None => {
            let listed = fetch_devices(host, account_id).await?;
            let Some(target) = listed.devices.iter().find(|d| d.id == device) else {
                return Err(Problem::new(
                    "device_not_found",
                    "设备列表已变化，请刷新后重试",
                ));
            };
            if device_in_use(target) {
                return Err(Problem::new(
                    "device_in_use",
                    "这是 CPR 正在使用的登录，不能单独登出",
                ));
            }
            if !target.can_sign_out {
                return Err(Problem::new("device_signed_out", "这台设备已经登出"));
            }
            listed.version
        }
    };
    let result = Admin::new(host)
        .sign_out_device_one(account_id, &resolved_version, device)
        .await
        .map_err(|e| admin_error_problem(&e))?;
    if let Some(problem) = &result.problem {
        return Err(sign_out_problem(problem));
    }
    if result.completed == 0 {
        return Err(Problem::new(
            "revoke_unconfirmed",
            "尚未确认该设备登出，请稍后刷新列表核对",
        ));
    }
    Ok(())
}

/// 登出 CPR 会话以外的全部设备；CPR 的会话必须能唯一确定。返回登出了几台
///
/// 底层全部经 CPR 官方 `GET /api/admin/accounts/devices` 与 `scope: "one"` 执行，
/// 每登出一台前复核 `version`、CPR 会话仍在且未出现新登录设备。
///
/// # Errors
/// 认不出 CPR 的会话、中途列表变化或上游拒绝时返回错误（附已登出的台数）
pub async fn sign_out_others(
    host: &HostClient,
    account_id: &str,
) -> Result<usize, (usize, Problem)> {
    let unknown = || {
        Problem::new(
            "in_use_unknown",
            "无法确定 CPR 正在使用哪个登录，请逐台登出",
        )
    };
    let initial = fetch_devices(host, account_id).await.map_err(|p| (0, p))?;
    let version = initial.version.clone();
    let mut keep = None;
    let mut others = BTreeSet::new();
    for d in &initial.devices {
        if device_in_use(d) {
            if keep.is_some() {
                return Err((0, unknown()));
            }
            keep = Some(d.id.clone());
        } else if d.can_sign_out {
            others.insert(d.id.clone());
        }
    }
    let keep = keep.ok_or_else(|| (0, unknown()))?;
    if others.is_empty() {
        return Ok(0);
    }

    let admin = Admin::new(host);
    let mut done = 0usize;
    for target in &others {
        let now = fetch_devices(host, account_id).await.map_err(|_| {
            (
                done,
                Problem::new("revoke_unconfirmed", "登出中途无法读取设备列表，请刷新核对"),
            )
        })?;
        if now.version != version || changed(&now.devices, &keep, &others) {
            return Err((
                done,
                Problem::new(
                    "devices_changed",
                    "设备列表在登出过程中变化，已停止，请刷新核对",
                ),
            ));
        }
        if !now
            .devices
            .iter()
            .any(|d| &d.id == target && d.can_sign_out)
        {
            continue;
        }
        let result = admin
            .sign_out_device_one(account_id, &version, target)
            .await
            .map_err(|e| (done, admin_error_problem(&e)))?;
        if let Some(problem) = &result.problem {
            return Err((done, sign_out_problem(problem)));
        }
        if result.completed == 0 {
            return Err((
                done,
                Problem::new(
                    "revoke_unconfirmed",
                    "尚未确认该设备登出，请稍后刷新列表核对",
                ),
            ));
        }
        done += result.completed;
    }

    let after = fetch_devices(host, account_id).await.map_err(|_| {
        (
            done,
            Problem::new(
                "revoke_unconfirmed",
                "已发出登出请求，但未能确认结果，请刷新设备列表核对",
            ),
        )
    })?;
    if after.devices.iter().any(|d| d.can_sign_out && d.id != keep) {
        return Err((
            done,
            Problem::new(
                "revoke_unconfirmed",
                "ChatGPT 仍列出其他设备，请刷新设备列表核对",
            ),
        ));
    }
    Ok(done)
}

fn changed(now: &[AccountDeviceData], keep: &str, allowed: &BTreeSet<String>) -> bool {
    let mut kept = false;
    for d in now {
        if d.id == keep {
            kept = device_in_use(d);
        } else if (d.can_sign_out && !allowed.contains(&d.id)) || device_in_use(d) {
            return true;
        }
    }
    !kept
}

/// 登出全部设备（连同 CPR 当前会话）：经 CPR 官方 `scope: "all"` 调用 `POST /backend-api/accounts/logout_all`
///
/// 若调用方未提供 `version`，会先读取一次设备列表获取当前 `version`。
///
/// # Errors
/// CPR 拒绝、版本变化、凭据提前失效或上游未确认时返回错误（附已完成状态）
pub async fn sign_out_all(
    host: &HostClient,
    account_id: &str,
    version: Option<&str>,
) -> Result<AllSignedOut, (AllSignedOut, Problem)> {
    let resolved_version = match version.filter(|v| valid_hash(v)) {
        Some(v) => v.to_owned(),
        None => {
            fetch_devices(host, account_id)
                .await
                .map_err(|p| (AllSignedOut::default(), p))?
                .version
        }
    };
    let result = Admin::new(host)
        .sign_out_all_devices(account_id, &resolved_version)
        .await
        .map_err(|e| (AllSignedOut::default(), admin_error_problem(&e)))?;
    if let Some(problem) = &result.problem {
        let out = AllSignedOut {
            signed_out: result.completed,
            cpr_voided: problem.code == "cpr_voided_early",
            all_requested: result.all_requested,
        };
        return Err((out, sign_out_problem(problem)));
    }
    if !result.all_requested {
        return Err((
            AllSignedOut {
                signed_out: result.completed,
                cpr_voided: false,
                all_requested: false,
            },
            Problem::new(
                "revoke_unconfirmed",
                "ChatGPT 未确认登出所有设备，请刷新设备列表核对",
            ),
        ));
    }
    Ok(AllSignedOut {
        signed_out: result.completed,
        cpr_voided: true,
        all_requested: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(ch: char) -> String {
        std::iter::repeat_n(ch, 64).collect()
    }

    #[test]
    fn projects_admin_devices_and_in_use_flags() {
        let data = AccountDevicesData {
            version: hash('a'),
            checked_at: Some("2027-01-01T00:00:00Z".into()),
            devices: vec![
                AccountDeviceData {
                    id: hash('1'),
                    name: "MacBook".into(),
                    platform: "macOS".into(),
                    apps: vec!["Codex".into()],
                    current: true,
                    credential_session: false,
                    trusted: true,
                    can_sign_out: false,
                    location: "Tokyo · JP".into(),
                    signed_in_at: Some("2026-12-31T00:00:00Z".into()),
                },
                AccountDeviceData {
                    id: hash('2'),
                    name: "iPhone".into(),
                    platform: "iOS".into(),
                    apps: vec!["ChatGPT".into()],
                    current: false,
                    credential_session: false,
                    trusted: false,
                    can_sign_out: true,
                    location: "Singapore".into(),
                    signed_in_at: None,
                },
            ],
        };
        let view = from_admin(data, 1_800_000_000_000);
        assert_eq!(view.version, hash('a'));
        assert!(view.in_use_known);
        assert_eq!(view.devices.len(), 2);
        assert!(view.devices[0].in_use && !view.devices[0].signed_out);
        assert_eq!(view.devices[0].location, "Tokyo · JP");
        assert!(view.devices[0].last_signed_in_ms.is_some());
        assert!(!view.devices[1].in_use && !view.devices[1].signed_out);
    }

    #[test]
    fn maps_admin_and_sign_out_problems() {
        assert_eq!(
            sign_out_problem(&DeviceSignOutProblemData {
                code: "device_missing".into(),
                message: "gone".into(),
            })
            .code,
            "device_not_found"
        );
        assert_eq!(
            sign_out_problem(&DeviceSignOutProblemData {
                code: "current_protected".into(),
                message: "protected".into(),
            })
            .code,
            "device_in_use"
        );
        assert_eq!(
            sign_out_problem(&DeviceSignOutProblemData {
                code: "account_changed".into(),
                message: "changed".into(),
            })
            .code,
            "devices_changed"
        );
        assert_eq!(
            sign_out_problem(&DeviceSignOutProblemData {
                code: "cpr_voided_early".into(),
                message: "401".into(),
            })
            .code,
            "cpr_voided_early"
        );
        assert_eq!(
            admin_error_problem(&AdminError::new(
                Some(503),
                "CPR 管理接口拒绝了请求（HTTP 503）：账号凭据已过期，请刷新凭据或重新授权".into()
            ))
            .code,
            "token_expired"
        );
        assert_eq!(
            admin_error_problem(&AdminError::new(
                Some(503),
                "CPR 管理接口拒绝了请求（HTTP 503）：账号凭据已失效，操作已停止，请重新授权".into()
            ))
            .code,
            "oauth_unauthorized"
        );
    }
}
