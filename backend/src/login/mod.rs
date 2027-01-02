//! 登录：用登录凭据（邮箱、密码、2FA）换令牌并写回 CPR，以及快速导入新账号
//!
//! - [`routes`]：本模块的管理路由，路径都以 `api/login/` 开头，由 `management` 合进注册
//! - [`handle`]：`api/login/` 开头的请求交给它，返回 JSON 或 [`ApiError`]
//! - [`Login`]：进程内状态，插件启动时用 [`Config`] 建一次

pub mod oauth;
pub mod paste;
pub mod sentinel;
pub mod totp;

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::{StreamExt, TryStreamExt, stream};

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host::{AuthRuntimeAccount, AuthSaveRequest, AuthSaveResult, CredentialFacts, LogLevel},
        management::{ManagementRequest, ManagementRoute},
    },
    client::{HostClient, TypedCall},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::admin::{Admin, AdminError, OAuthStartData};
use crate::api::{self, ApiError};
use crate::chatgpt::supported;
use crate::clock::now_ms;
use crate::config::Config;
use crate::host;

use self::oauth::{
    Choice, Egress, LoginError, LoginInput, authorize_params, login_with_authorize_url,
    login_with_authorize_url_with_progress, normalize_redirect_url, parse_callback_url,
};
use self::paste::{account_kind, is_valid_email, normalize_kind, parse_paste_lines};
use self::sentinel::{Identity, ensure_identity, is_uuid_v4};
use self::totp::validate_totp_secret;

/// 本模块路由的前缀
pub const PREFIX: &str = "api/login/";
/// 私有状态命名空间（在 `plugin.json` 的 `state` 中声明）
pub const STATE_NAMESPACE: &str = "login";
const OAUTH_SESSION_TTL_MS: i64 = 15 * 60 * 1000;
const MAX_BATCH_ACCOUNTS: usize = 200;
const BATCH_AUTO_LOGIN_CONCURRENCY: usize = 8;
const MAX_IMPORT_GROUPS: usize = 50;

/// 登录模块的进程内状态
pub struct Login {
    redirect_url: String,
    pending_oauth: Mutex<HashMap<String, PendingOAuth>>,
    in_flight: Mutex<HashMap<String, InFlightLogin>>,
    next_progress_token: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginProgress {
    pub account_id: String,
    pub stage: String,
    pub label: String,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
struct InFlightLogin {
    token: u64,
    progress: LoginProgress,
}

struct ProgressGuard<'a> {
    login: &'a Login,
    account_id: String,
    token: u64,
}

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        self.login.clear_progress(&self.account_id, self.token);
    }
}

#[derive(Debug, Clone)]
struct PendingOAuth {
    flow_id: String,
    state: String,
    authorize_url: String,
    /// CPR 生成的桌面登录链接里的 `redirect_uri`
    redirect_url: String,
    email: String,
    kind: String,
    group_ids: Vec<String>,
    auto_login_enabled: bool,
    expires_at_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StoredLoginRecord {
    pub email: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totp: Option<String>,
    pub identity: Identity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_login_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<StoredLoginError>,
    #[serde(default)]
    pub auto_login_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_login_last: Option<AutoLoginAttempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_login_signal: Option<AutoLoginSignal>,
    /// 同一份失效凭据只自动尝试一次；重新登录后 CPR 的 credential_revision 会变化
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_login_trigger_key: Option<String>,
    /// 界面手动或降智自动执行“登出所有设备”后的记录；重新登录拿到有效新凭据前取消自动重登
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_login_sign_out: Option<AutoLoginSignOut>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoLoginSignOut {
    pub at_ms: i64,
    pub credential_revision: u64,
    /// `"manual"` 或 `"auto_degraded"`
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoLoginAttempt {
    pub at_ms: i64,
    pub trigger: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoLoginSignal {
    pub at_ms: i64,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredLoginError {
    pub stage: String,
    pub code: String,
    pub message: String,
    pub at_ms: i64,
    /// 多个工作区或组织时的候选，重新打开页面也能直接点选
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Choice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountLoginStatus {
    pub account_id: String,
    pub name: String,
    pub email: String,
    pub kind: String,
    pub enabled: bool,
    pub credential_state: String,
    pub has_password: bool,
    pub has_totp: bool,
    pub identity: Identity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_login_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<StoredLoginError>,
    pub auto_login_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_login_last: Option<AutoLoginAttempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_login_paused_by_sign_out: Option<AutoLoginSignOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_oauth: Option<PendingOAuthView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingOAuthView {
    pub authorize_url: String,
    pub expires_at_ms: i64,
}

impl Login {
    #[must_use]
    pub fn new(config: &Config) -> Self {
        Self {
            redirect_url: normalize_redirect_url(&config.oauth_redirect),
            pending_oauth: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            next_progress_token: AtomicU64::new(1),
        }
    }

    /// 原子抢占指定账号的登录进度槽位，防止手动重登与后台自动重登（或并发点击）对同一账号同时执行
    fn try_begin_progress(
        &self,
        account_id: &str,
        stage: &str,
        label: &str,
    ) -> Result<ProgressGuard<'_>, LoginProgress> {
        let now = now_ms();
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = map.get(account_id) {
            return Err(existing.progress.clone());
        }
        let token = self.next_progress_token.fetch_add(1, Ordering::Relaxed);
        map.insert(
            account_id.to_owned(),
            InFlightLogin {
                token,
                progress: LoginProgress {
                    account_id: account_id.to_owned(),
                    stage: stage.to_owned(),
                    label: label.to_owned(),
                    started_at_ms: now,
                    updated_at_ms: now,
                },
            },
        );
        Ok(ProgressGuard {
            login: self,
            account_id: account_id.to_owned(),
            token,
        })
    }

    fn is_in_flight(&self, account_id: &str) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(account_id)
    }

    fn update_progress(&self, account_id: &str, token: u64, stage: &str, label: &str) {
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = map.get_mut(account_id)
            && entry.token == token
        {
            entry.progress.stage = stage.to_owned();
            entry.progress.label = label.to_owned();
            entry.progress.updated_at_ms = now_ms();
        }
    }

    fn clear_progress(&self, account_id: &str, token: u64) {
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(account_id).is_some_and(|e| e.token == token) {
            map.remove(account_id);
        }
    }

    fn get_progress(&self, account_id: &str) -> Option<LoginProgress> {
        let map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(account_id).map(|e| e.progress.clone())
    }

    fn list_progress(&self) -> Vec<LoginProgress> {
        let map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.values().map(|e| e.progress.clone()).collect()
    }

    fn get_pending_oauth(&self, key: &str, now: i64) -> Option<PendingOAuth> {
        let mut map = self
            .pending_oauth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, v| v.expires_at_ms > now);
        map.get(key).cloned()
    }

    fn set_pending_oauth(&self, key: String, pending: PendingOAuth, now: i64) {
        let mut map = self
            .pending_oauth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, v| v.expires_at_ms > now);
        map.insert(key, pending);
    }

    fn take_pending_oauth(&self, key: &str, now: i64) -> Option<PendingOAuth> {
        let mut map = self
            .pending_oauth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, v| v.expires_at_ms > now);
        map.remove(key)
    }
}

/// 本模块的管理路由（`api::route("POST", "api/login/…")`）
#[must_use]
pub fn routes() -> Vec<ManagementRoute> {
    vec![
        api::route("GET", "api/login/status"),
        api::route("GET", "api/login/progress"),
        api::route("GET", "api/login/proxies"),
        api::route("POST", "api/login/credentials"),
        api::route("POST", "api/login/auto-login"),
        api::route("POST", "api/login/auto-login/batch"),
        api::route("POST", "api/login/run"),
        api::route("POST", "api/login/oauth/start"),
        api::route("POST", "api/login/oauth/complete"),
        api::route("POST", "api/login/paste"),
        api::route("POST", "api/login/import"),
    ]
}

/// 处理 `api/login/` 开头的请求
///
/// # Errors
/// 请求无效或处理失败时返回错误
pub async fn handle(
    login: &Login,
    forbidden_groups: &BTreeSet<String>,
    call: &TypedCall<ManagementRequest>,
) -> Result<Value, ApiError> {
    let host = &call.host;
    let req = &call.request;
    let query = api::parse_query(&req.query);
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "api/login/status") => handle_status(login, host, &query).await,
        ("GET", "api/login/progress") => Ok(handle_progress(login, &query)),
        ("GET", "api/login/proxies") => handle_proxies(host).await,
        ("POST", "api/login/credentials") => {
            let body: CredentialsRequest = api::decode(call)?;
            handle_save_credentials(login, host, body).await
        }
        ("POST", "api/login/auto-login") => {
            let body: AutoLoginConfigRequest = api::decode(call)?;
            handle_auto_login_config(login, host, body).await
        }
        ("POST", "api/login/auto-login/batch") => {
            let body: BatchAutoLoginConfigRequest = api::decode(call)?;
            handle_batch_auto_login_config(host, body).await
        }
        ("POST", "api/login/run") => {
            let body: RunLoginRequest = api::decode(call)?;
            handle_run_login(login, host, body).await
        }
        ("POST", "api/login/oauth/start") => {
            let body: OAuthStartRequest = api::decode(call)?;
            handle_oauth_start(login, host, forbidden_groups, body).await
        }
        ("POST", "api/login/oauth/complete") => {
            let body: OAuthCompleteRequest = api::decode(call)?;
            handle_oauth_complete(login, host, body).await
        }
        ("POST", "api/login/paste") => {
            let body: PasteRequest = api::decode(call)?;
            handle_paste(host, body).await
        }
        ("POST", "api/login/import") => {
            let body: ImportRequest = api::decode(call)?;
            handle_import(login, host, forbidden_groups, body).await
        }
        _ => Err(ApiError::new(404, "not_found", "没有这个接口")),
    }
}

fn handle_progress(login: &Login, query: &HashMap<String, String>) -> Value {
    if let Some(id) = query.get("id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        json!({ "progress": login.get_progress(id) })
    } else {
        json!({ "items": login.list_progress() })
    }
}

async fn handle_status(
    login: &Login,
    host: &HostClient,
    query: &HashMap<String, String>,
) -> Result<Value, ApiError> {
    let now = now_ms();
    if let Some(id) = query.get("id").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let acct = host::account(host, id).await?;
        if !supported(&acct) {
            return Err(ApiError::new(
                409,
                "unsupported_account",
                "只支持 OpenAI OAuth 账号",
            ));
        }
        let (rec, _) = load_record(host, id).await?;
        let status = build_account_status(login, &acct, &rec, now);
        return Ok(json!({
            "oauthRedirect": login.redirect_url,
            "account": status,
        }));
    }

    const STATUS_CONCURRENCY: usize = 16;
    let cpr_accounts = host::openai_accounts(host).await?;
    let accounts: Vec<AccountLoginStatus> =
        stream::iter(cpr_accounts.into_iter().filter(supported))
            .map(|acct| async move {
                let (rec, _) = load_record(host, &acct.account_id).await?;
                Ok::<_, PluginFault>(build_account_status(login, &acct, &rec, now))
            })
            .buffered(STATUS_CONCURRENCY)
            .try_collect()
            .await?;
    Ok(json!({
        "oauthRedirect": login.redirect_url,
        "accounts": accounts,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct CredentialsRequest {
    account_id: String,
    email: Option<String>,
    password: Option<String>,
    totp: Option<String>,
    clear_password: bool,
    clear_totp: bool,
}

async fn handle_save_credentials(
    login: &Login,
    host: &HostClient,
    req: CredentialsRequest,
) -> Result<Value, ApiError> {
    let account_id = req.account_id.trim();
    if account_id.is_empty() {
        return Err(ApiError::invalid("缺少参数 accountId"));
    }
    let acct = host::account(host, account_id).await?;
    if !supported(&acct) {
        return Err(ApiError::new(
            409,
            "unsupported_account",
            "只支持 OpenAI OAuth 账号",
        ));
    }

    let mut rec = load_record(host, account_id).await?.0;
    let new_pw = req.password.as_deref().map(str::trim).unwrap_or_default();
    let new_totp = req.totp.as_deref().map(str::trim).unwrap_or_default();

    if req.clear_password {
        rec.password = None;
        rec.auto_login_enabled = false;
    } else if !new_pw.is_empty() {
        rec.password = Some(new_pw.to_owned());
    }

    if req.clear_totp {
        rec.totp = None;
    } else if !new_totp.is_empty() {
        let normalized = validate_totp_secret(new_totp).map_err(|code| {
            ApiError::new(
                400,
                code,
                "2FA 密钥格式无效（需为 Base32 密钥或 6位/30秒/SHA1 的 otpauth://totp/ 链接）",
            )
        })?;
        rec.totp = Some(normalized);
    }
    if rec.password.as_ref().is_none_or(String::is_empty) {
        rec.auto_login_enabled = false;
    }

    if let Some(email) = req
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !is_valid_email(email) {
            return Err(ApiError::new(400, "invalid_email", "邮箱地址格式无效"));
        }
        rec.email = email.to_ascii_lowercase();
    } else if rec.email.is_empty()
        && let Some(email) = acct.email.as_deref()
    {
        rec.email = email.trim().to_ascii_lowercase();
    }
    if rec.kind.is_empty() {
        rec.kind = account_kind(acct.plan_type.as_deref()).to_owned();
    }
    let (identity, _, _) = ensure_identity(&rec.identity);
    rec.identity = identity;

    save_record(host, account_id, &rec).await?;
    let status = build_account_status(login, &acct, &rec, now_ms());
    Ok(json!({
        "ok": true,
        "account": status,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct AutoLoginConfigRequest {
    account_id: String,
    enabled: bool,
}

async fn handle_auto_login_config(
    login: &Login,
    host: &HostClient,
    req: AutoLoginConfigRequest,
) -> Result<Value, ApiError> {
    let account_id = req.account_id.trim();
    if account_id.is_empty() {
        return Err(ApiError::invalid("缺少参数 accountId"));
    }
    let acct = host::account(host, account_id).await?;
    if !supported(&acct) {
        return Err(ApiError::new(
            409,
            "unsupported_account",
            "只支持 OpenAI OAuth 账号",
        ));
    }
    let rec = update_record(host, account_id, |rec| {
        if req.enabled && rec.password.as_ref().is_none_or(String::is_empty) {
            return Err("请先保存登录密码，再开启自动重登".to_owned());
        }
        if req.enabled && !rec.auto_login_enabled {
            rec.auto_login_signal = None;
            rec.auto_login_trigger_key = None;
        }
        rec.auto_login_enabled = req.enabled;
        Ok(())
    })
    .await?
    .map_err(ApiError::invalid)?;
    let status = build_account_status(login, &acct, &rec, now_ms());
    Ok(json!({ "ok": true, "account": status }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BatchAutoLoginConfigRequest {
    account_ids: Vec<String>,
    enabled: bool,
}

enum BatchAutoLoginOutcome {
    Changed,
    Unchanged,
    SkippedNoPassword,
}

/// 批量修改单个账号的自动重登开关；无须改动或缺少密码时不写盘。
async fn apply_auto_login_setting(
    host: &HostClient,
    account_id: &str,
    enabled: bool,
) -> Result<BatchAutoLoginOutcome, PluginFault> {
    for _ in 0..5 {
        let (mut rec, version) = load_record(host, account_id).await?;
        if enabled {
            if rec.password.as_ref().is_none_or(String::is_empty) {
                return Ok(BatchAutoLoginOutcome::SkippedNoPassword);
            }
            if rec.auto_login_enabled {
                return Ok(BatchAutoLoginOutcome::Unchanged);
            }
            rec.auto_login_enabled = true;
            rec.auto_login_signal = None;
            rec.auto_login_trigger_key = None;
        } else {
            if !rec.auto_login_enabled {
                return Ok(BatchAutoLoginOutcome::Unchanged);
            }
            rec.auto_login_enabled = false;
        }
        let value = serde_json::to_value(&rec)
            .map_err(|_| PluginFault::new(ErrorCode::Fault, "登录记录编码失败"))?;
        match host::state_put(host, STATE_NAMESPACE, account_id, value, version).await {
            Ok(_) => return Ok(BatchAutoLoginOutcome::Changed),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "登录记录被同时修改，请重试",
    ))
}

async fn handle_batch_auto_login_config(
    host: &HostClient,
    req: BatchAutoLoginConfigRequest,
) -> Result<Value, ApiError> {
    if req.account_ids.is_empty() || req.account_ids.len() > MAX_BATCH_ACCOUNTS {
        return Err(ApiError::invalid("每次请选择 1 到 200 个账号"));
    }
    let ids: BTreeSet<&str> = req.account_ids.iter().map(String::as_str).collect();
    if ids.len() != req.account_ids.len()
        || ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 256 || id.trim() != *id)
    {
        return Err(ApiError::invalid("账号列表无效或有重复"));
    }

    let accounts = host::openai_accounts(host).await?;
    if ids.iter().any(|id| {
        !accounts
            .iter()
            .any(|acct| acct.account_id == *id && supported(acct))
    }) {
        return Err(ApiError::invalid(
            "所选账号已不存在或不支持自动重登，请刷新列表",
        ));
    }

    let outcomes: Vec<(String, BatchAutoLoginOutcome)> = stream::iter(req.account_ids)
        .map(|account_id| async move {
            let outcome = apply_auto_login_setting(host, &account_id, req.enabled).await?;
            Ok::<_, PluginFault>((account_id, outcome))
        })
        .buffered(BATCH_AUTO_LOGIN_CONCURRENCY)
        .try_collect()
        .await?;

    let mut changed = 0_usize;
    let mut unchanged = 0_usize;
    let mut skipped_account_ids = Vec::new();
    for (account_id, outcome) in outcomes {
        match outcome {
            BatchAutoLoginOutcome::Changed => changed += 1,
            BatchAutoLoginOutcome::Unchanged => unchanged += 1,
            BatchAutoLoginOutcome::SkippedNoPassword => skipped_account_ids.push(account_id),
        }
    }
    let updated = changed + unchanged;
    let skipped = skipped_account_ids.len();

    host::log(
        host,
        "batch_auto_login_updated",
        LogLevel::Info,
        json!({
            "enabled": req.enabled,
            "updated": updated,
            "changed": changed,
            "unchanged": unchanged,
            "skipped": skipped,
        }),
    )
    .await;

    Ok(json!({
        "ok": true,
        "enabled": req.enabled,
        "updated": updated,
        "changed": changed,
        "unchanged": unchanged,
        "skipped": skipped,
        "skippedNoPassword": skipped,
        "skippedAccountIds": skipped_account_ids,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RunLoginRequest {
    account_id: String,
    email: String,
    password: String,
    totp: String,
    save_credentials: bool,
    auto_login_enabled: Option<bool>,
    workspace_id: String,
    organization_id: String,
}

async fn handle_run_login(
    login: &Login,
    host: &HostClient,
    req: RunLoginRequest,
) -> Result<Value, ApiError> {
    let account_id = req.account_id.trim();
    if account_id.is_empty() {
        return Err(ApiError::invalid("缺少参数 accountId"));
    }
    let acct = host::account(host, account_id).await?;
    if !supported(&acct) {
        return Err(ApiError::new(
            409,
            "unsupported_account",
            "只支持 OpenAI OAuth 账号",
        ));
    }
    if !acct.enabled {
        return Err(ApiError::new(
            409,
            "account_unavailable",
            "账号在 CPR 里已停用，停用的账号不能经它的代理发请求",
        ));
    }

    let mut rec = load_record(host, account_id).await?.0;
    let email = if !req.email.trim().is_empty() {
        req.email.trim().to_ascii_lowercase()
    } else if let Some(e) = acct
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        e.to_ascii_lowercase()
    } else {
        rec.email.trim().to_ascii_lowercase()
    };
    if email.is_empty() {
        return Err(ApiError::new(400, "email_missing", "账号缺少登录邮箱"));
    }
    if !is_valid_email(&email) {
        return Err(ApiError::new(400, "invalid_email", "邮箱地址格式无效"));
    }

    let password = if !req.password.is_empty() {
        req.password.clone()
    } else if let Some(ref pw) = rec.password
        && !pw.is_empty()
    {
        pw.clone()
    } else {
        return Err(ApiError::new(
            400,
            "password_missing",
            "未提供登录密码，且该账号尚未保存密码",
        ));
    };

    let totp_secret = if !req.totp.trim().is_empty() {
        validate_totp_secret(&req.totp).map_err(|code| {
            ApiError::new(
                400,
                code,
                "2FA 密钥格式无效（需为 Base32 密钥或 6位/30秒/SHA1 的 otpauth://totp/ 链接）",
            )
        })?
    } else if let Some(ref saved_totp) = rec.totp
        && !saved_totp.trim().is_empty()
    {
        validate_totp_secret(saved_totp).map_err(|code| {
            ApiError::new(400, code, "已保存的 2FA 密钥格式无效，请重新输入并保存")
        })?
    } else {
        String::new()
    };

    if req.save_credentials {
        if !req.password.is_empty() {
            rec.password = Some(password.clone());
        }
        if !req.totp.trim().is_empty() {
            rec.totp = Some(totp_secret.clone());
        }
    }

    rec.email.clone_from(&email);
    if rec.kind.is_empty() {
        rec.kind = account_kind(acct.plan_type.as_deref()).to_owned();
    }
    let (identity, _, _) = ensure_identity(&rec.identity);
    rec.identity = identity.clone();

    let mut acct = acct;
    let progress_guard = login
        .try_begin_progress(account_id, "prepare", "检查账号凭据")
        .map_err(|_| {
            ApiError::new(
                409,
                "login_in_progress",
                "该账号正在登录中，请等待当前登录完成",
            )
        })?;
    let progress_token = progress_guard.token;

    let admin = Admin::new(host);
    let start_name = if !acct.name.trim().is_empty() {
        acct.name.trim().to_owned()
    } else {
        email.clone()
    };
    let oauth_start =
        prepare_and_start_account_oauth(host, &admin, &mut acct, &identity, &start_name, || {
            login.update_progress(account_id, progress_token, "prepare", "请求 CPR 授权链接");
        })
        .await?;

    login.update_progress(account_id, progress_token, "prepare", "读取账号出口");
    let egress = relogin_egress(host, &acct).await;
    let input = LoginInput {
        email: email.clone(),
        password,
        totp_secret,
        workspace_id: req.workspace_id,
        organization_id: req.organization_id,
        expected_workspace_id: acct.upstream_account_id.clone(),
        identity,
        redirect_url: login.redirect_url.clone(),
    };

    let report = |stage: &'static str, label: &'static str| {
        login.update_progress(account_id, progress_token, stage, label);
    };

    match login_with_authorize_url_with_progress(
        host,
        &egress,
        &input,
        &oauth_start.authorization_url,
        Some(&report),
    )
    .await
    {
        Err(err) => {
            let now = now_ms();
            rec.last_error = Some(StoredLoginError {
                stage: err.stage.to_owned(),
                code: err.code.to_owned(),
                message: err.message.clone(),
                at_ms: now,
                choices: err.choices.clone(),
            });
            let _ = save_record(host, account_id, &rec).await;
            host::log(
                host,
                "login_failed",
                LogLevel::Warn,
                json!({
                    "account_id": account_id,
                    "stage": err.stage,
                    "code": err.code,
                }),
            )
            .await;
            Err(login_error_to_api(&err))
        }
        Ok(out) => {
            login.update_progress(
                account_id,
                progress_token,
                "exchange",
                "提交 CPR 换取并写回凭据",
            );
            let completed = admin
                .oauth_complete(&oauth_start.flow_id, &out.callback_url)
                .await
                .map_err(|err| with_error_stage(admin_error_to_api(err), "exchange"))?;
            if completed.account_id != account_id {
                return Err(with_error_stage(
                    ApiError::new(
                        409,
                        "identity_mismatch",
                        "CPR 完成重授权返回的账号与目标账号不一致",
                    ),
                    "exchange",
                ));
            }
            login.update_progress(account_id, progress_token, "save", "清理旧会话并更新状态");
            clear_stale_cookies(host, &acct)
                .await
                .map_err(|e| with_error_stage(e, "save"))?;

            let refreshed_acct = host::account(host, account_id).await.unwrap_or(acct);
            let plan_type = refreshed_acct
                .plan_type
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let now = now_ms();
            rec.identity = out.identity;
            rec.last_login_at_ms = Some(now);
            rec.last_error = None;
            rec.auto_login_sign_out = None;
            rec.auto_login_signal = None;
            if let Some(enabled) = req.auto_login_enabled {
                if enabled && !rec.auto_login_enabled {
                    rec.auto_login_signal = None;
                    rec.auto_login_trigger_key = None;
                }
                rec.auto_login_enabled = enabled;
            }
            if !plan_type.is_empty() {
                rec.kind = account_kind(Some(&plan_type)).to_owned();
            }
            save_record(host, account_id, &rec).await?;
            let _ = login.take_pending_oauth(account_id, now);
            host::log(
                host,
                "login_succeeded",
                LogLevel::Info,
                json!({
                    "account_id": account_id,
                    "plan_type": plan_type,
                }),
            )
            .await;
            let status = build_account_status(login, &refreshed_acct, &rec, now);
            drop(progress_guard);
            Ok(json!({
                "ok": true,
                "account": status,
                "planType": plan_type,
                "expiresAtMs": refreshed_acct.access_token_expires_at_ms.unwrap_or(0),
            }))
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct OAuthStartRequest {
    account_id: String,
    email: String,
    kind: String,
    proxy_id: Option<String>,
    group_ids: Vec<String>,
    auto_login_enabled: bool,
}

async fn handle_oauth_start(
    login: &Login,
    host: &HostClient,
    forbidden_groups: &BTreeSet<String>,
    req: OAuthStartRequest,
) -> Result<Value, ApiError> {
    let now = now_ms();
    if !req.account_id.trim().is_empty() {
        let account_id = req.account_id.trim();
        let acct = host::account(host, account_id).await?;
        if !supported(&acct) {
            return Err(ApiError::new(
                409,
                "unsupported_account",
                "只支持 OpenAI OAuth 账号",
            ));
        }
        if !acct.enabled {
            return Err(ApiError::new(
                409,
                "account_unavailable",
                "账号在 CPR 里已停用，停用的账号不能经它的代理发请求",
            ));
        }
        let email = if !req.email.trim().is_empty() {
            req.email.trim().to_ascii_lowercase()
        } else {
            acct.email
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        };
        let kind = account_kind(acct.plan_type.as_deref()).to_owned();
        let mut acct = acct;
        let rec = load_record(host, account_id).await?.0;
        let (identity, _, _) = ensure_identity(&rec.identity);
        let start_name = if !acct.name.trim().is_empty() {
            acct.name.trim().to_owned()
        } else if !email.is_empty() {
            email.clone()
        } else {
            "openai-account".to_owned()
        };
        let admin = Admin::new(host);
        let start =
            prepare_and_start_account_oauth(host, &admin, &mut acct, &identity, &start_name, || {})
                .await?;
        let params = authorize_params(&start.authorization_url);
        let state = params.state;
        let redirect_url = params
            .redirect_uri
            .unwrap_or_else(|| login.redirect_url.clone());
        let expires_at_ms = now + OAUTH_SESSION_TTL_MS;

        login.set_pending_oauth(
            account_id.to_owned(),
            PendingOAuth {
                flow_id: start.flow_id,
                state,
                authorize_url: start.authorization_url.clone(),
                redirect_url: redirect_url.clone(),
                email,
                kind,
                group_ids: Vec::new(),
                auto_login_enabled: false,
                expires_at_ms,
            },
            now,
        );

        return Ok(json!({
            "authorizeUrl": start.authorization_url,
            "redirectUrl": redirect_url,
            "expiresAtMs": expires_at_ms,
        }));
    }

    let email = req.email.trim().to_ascii_lowercase();
    if !is_valid_email(&email) {
        return Err(ApiError::new(400, "invalid_email", "邮箱地址格式无效"));
    }
    let kind = normalize_kind(&req.kind)
        .map_err(|code| ApiError::new(400, code, "账号类型无效"))?
        .to_owned();
    let admin = Admin::new(host);
    // 浏览器负责登录，CPR 按所选出口换码。
    let proxy_id = import_proxy(host, req.proxy_id.as_deref()).await?;
    let group_ids = validate_import_groups(&admin, &req.group_ids, forbidden_groups).await?;
    let start = admin
        .oauth_start(&email, proxy_id.as_deref())
        .await
        .map_err(admin_error_to_api)?;

    // CPR 的链接是桌面登录入口，state 和 redirect_uri 在内层 authorize_url 里
    let params = authorize_params(&start.authorization_url);
    let state = params.state;
    let redirect_url = params
        .redirect_uri
        .unwrap_or_else(|| login.redirect_url.clone());
    let expires_at_ms = now + OAUTH_SESSION_TTL_MS;

    login.set_pending_oauth(
        import_session_key(&email, &kind),
        PendingOAuth {
            flow_id: start.flow_id,
            state,
            authorize_url: start.authorization_url.clone(),
            redirect_url: redirect_url.clone(),
            email,
            kind,
            group_ids,
            auto_login_enabled: req.auto_login_enabled,
            expires_at_ms,
        },
        now,
    );

    Ok(json!({
        "authorizeUrl": start.authorization_url,
        "redirectUrl": redirect_url,
        "expiresAtMs": expires_at_ms,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct OAuthCompleteRequest {
    account_id: String,
    email: String,
    kind: String,
    callback_url: String,
    password: String,
    totp: String,
    auto_login_enabled: Option<bool>,
}

async fn handle_oauth_complete(
    login: &Login,
    host: &HostClient,
    req: OAuthCompleteRequest,
) -> Result<Value, ApiError> {
    let now = now_ms();
    let is_existing = !req.account_id.trim().is_empty();
    let session_key = if is_existing {
        req.account_id.trim().to_owned()
    } else {
        let email = req.email.trim().to_ascii_lowercase();
        let kind =
            normalize_kind(&req.kind).map_err(|code| ApiError::new(400, code, "账号类型无效"))?;
        import_session_key(&email, kind)
    };

    let Some(pending) = login.get_pending_oauth(&session_key, now) else {
        return Err(ApiError::new(
            400,
            "oauth_session_expired",
            "未找到进行中的手动 OAuth 授权会话或会话已过期，请重新生成授权链接",
        ));
    };

    let (callback_url, _code) =
        parse_callback_url(&req.callback_url, &pending.redirect_url, &pending.state)
            .map_err(|e| login_error_to_api(&e))?;

    if is_existing {
        let account_id = req.account_id.trim();
        let acct = host::account(host, account_id).await?;
        if !supported(&acct) {
            return Err(ApiError::new(
                409,
                "unsupported_account",
                "只支持 OpenAI OAuth 账号",
            ));
        }
        if !acct.enabled {
            return Err(ApiError::new(
                409,
                "account_unavailable",
                "账号在 CPR 里已停用，停用的账号不能经它的代理发请求",
            ));
        }
        let admin = Admin::new(host);
        let completed = admin
            .oauth_complete(&pending.flow_id, &callback_url)
            .await
            .map_err(admin_error_to_api)?;
        if completed.account_id != account_id {
            return Err(ApiError::new(
                409,
                "identity_mismatch",
                "CPR 完成重授权返回的账号与目标账号不一致",
            ));
        }
        clear_stale_cookies(host, &acct).await?;

        let refreshed = host::account(host, account_id).await.unwrap_or(acct);
        let mut rec = load_record(host, account_id).await?.0;
        let (identity, _, _) = ensure_identity(&rec.identity);
        rec.identity = identity;
        rec.last_login_at_ms = Some(now);
        rec.last_error = None;
        rec.auto_login_sign_out = None;
        rec.auto_login_signal = None;
        if rec.email.is_empty()
            && let Some(ref email) = refreshed.email
            && !email.trim().is_empty()
        {
            rec.email = email.trim().to_ascii_lowercase();
        }
        if let Some(ref plan) = refreshed.plan_type
            && !plan.trim().is_empty()
        {
            rec.kind = account_kind(Some(plan)).to_owned();
        }
        save_record(host, account_id, &rec).await?;
        let _ = login.take_pending_oauth(&session_key, now);
        let status = build_account_status(login, &refreshed, &rec, now);
        return Ok(json!({
            "ok": true,
            "accountId": account_id,
            "account": status,
        }));
    }

    let flow_id = &pending.flow_id;
    let submitted_totp = if req.totp.trim().is_empty() {
        None
    } else {
        Some(validate_totp_secret(&req.totp).map_err(|code| {
            ApiError::new(
                400,
                code,
                "2FA 密钥格式无效（需为 Base32 密钥或 6位/30秒/SHA1 的 otpauth://totp/ 链接）",
            )
        })?)
    };
    let admin = Admin::new(host);
    let completed = admin
        .oauth_complete(flow_id, &callback_url)
        .await
        .map_err(admin_error_to_api)?;

    let created_acct = verify_imported_account(host, &completed.account_id, &pending.email).await?;
    let staged_key = staged_email_key(&pending.email, &pending.kind);
    let (staged_rec, staged_version) = load_record(host, &staged_key).await?;
    let (identity, _, _) = ensure_identity(&staged_rec.identity);

    let actual_kind = if let Some(ref plan) = created_acct.plan_type
        && !plan.trim().is_empty()
    {
        account_kind(Some(plan)).to_owned()
    } else {
        pending.kind.clone()
    };

    let saved_password = if !req.password.is_empty() {
        Some(req.password)
    } else {
        staged_rec.password.filter(|s| !s.is_empty())
    };
    let saved_totp = submitted_totp.or_else(|| staged_rec.totp.filter(|s| !s.trim().is_empty()));
    let want_auto_login = req.auto_login_enabled.unwrap_or(pending.auto_login_enabled);
    let auto_login_enabled = want_auto_login && saved_password.is_some();

    let new_rec = StoredLoginRecord {
        email: pending.email.clone(),
        kind: actual_kind.clone(),
        password: saved_password,
        totp: saved_totp,
        identity,
        last_login_at_ms: Some(now),
        last_error: None,
        auto_login_enabled,
        ..StoredLoginRecord::default()
    };
    save_record(host, &completed.account_id, &new_rec).await?;
    if let Some(ver) = staged_version {
        let _ = host::state_delete(host, STATE_NAMESPACE, &staged_key, ver).await?;
    }
    let _ = login.take_pending_oauth(&session_key, now);
    let (assigned_groups, group_warning) =
        apply_import_groups(host, &admin, &completed.account_id, &pending.group_ids).await;

    let mut res = json!({
        "ok": true,
        "accountId": completed.account_id,
        "email": pending.email,
        "kind": actual_kind,
        "hasPassword": new_rec.password.is_some(),
        "hasTotp": new_rec.totp.is_some(),
        "autoLoginEnabled": new_rec.auto_login_enabled,
        "groupIds": assigned_groups,
    });
    if let Some(warning) = group_warning {
        res["groupWarning"] = Value::String(warning);
    }
    Ok(res)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PasteRequest {
    text: String,
    apply: bool,
}

async fn handle_paste(host: &HostClient, req: PasteRequest) -> Result<Value, ApiError> {
    let cpr_accounts = host::openai_accounts(host).await?;
    let (mut report, rows) = parse_paste_lines(&req.text, &cpr_accounts);
    if !req.apply {
        return serde_json::to_value(report).map_err(|_| ApiError::invalid("序列化预览结果失败"));
    }

    for row in rows {
        let target_key = if let Some(ref existing_id) = row.item.existing_account_id {
            existing_id.clone()
        } else {
            staged_email_key(&row.item.email, &row.item.kind)
        };
        let mut rec = load_record(host, &target_key).await?.0;
        rec.email.clone_from(&row.item.email);
        rec.kind.clone_from(&row.item.kind);
        let (identity, _, _) = ensure_identity(&rec.identity);
        rec.identity = identity;
        rec.password = Some(row.password);
        if !row.totp_secret.is_empty() {
            rec.totp = Some(row.totp_secret);
        } else {
            rec.totp = None;
        }
        save_record(host, &target_key, &rec).await?;
    }
    report.applied = true;
    serde_json::to_value(report).map_err(|_| ApiError::invalid("序列化导入结果失败"))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ImportRequest {
    email: String,
    password: String,
    totp: String,
    kind: String,
    proxy_id: Option<String>,
    group_ids: Vec<String>,
    auto_login_enabled: bool,
    workspace_id: String,
    organization_id: String,
    replace_existing: bool,
    save_credentials: bool,
}

async fn handle_import(
    login: &Login,
    host: &HostClient,
    forbidden_groups: &BTreeSet<String>,
    req: ImportRequest,
) -> Result<Value, ApiError> {
    let email = req.email.trim().to_ascii_lowercase();
    if email.is_empty() {
        return Err(ApiError::new(400, "email_missing", "缺少登录邮箱"));
    }
    if !is_valid_email(&email) {
        return Err(ApiError::new(400, "invalid_email", "邮箱地址格式无效"));
    }
    let kind = normalize_kind(&req.kind)
        .map_err(|code| ApiError::new(400, code, "账号类型必须是 team、personal 或 个人"))?
        .to_owned();

    let cpr_accounts = host::openai_accounts(host).await?;
    let existing = cpr_accounts.iter().find(|a| {
        supported(a)
            && a.email
                .as_deref()
                .is_some_and(|e| e.trim().eq_ignore_ascii_case(&email))
            && account_kind(a.plan_type.as_deref()) == kind
    });

    if let Some(existing_acct) = existing {
        if !req.replace_existing {
            return Err(ApiError::new(
                409,
                "already_in_source",
                "该账号已存在于 CPR 中",
            ));
        }
        return handle_run_login(
            login,
            host,
            RunLoginRequest {
                account_id: existing_acct.account_id.clone(),
                email,
                password: req.password,
                totp: req.totp,
                save_credentials: true,
                auto_login_enabled: req.auto_login_enabled.then_some(true),
                workspace_id: req.workspace_id,
                organization_id: req.organization_id,
            },
        )
        .await;
    }

    let staged_key = staged_email_key(&email, &kind);
    let (staged_rec, staged_version) = load_record(host, &staged_key).await?;

    let password = if !req.password.is_empty() {
        req.password.clone()
    } else if let Some(ref pw) = staged_rec.password
        && !pw.is_empty()
    {
        pw.clone()
    } else {
        return Err(ApiError::new(400, "password_missing", "缺少登录密码"));
    };

    let should_save = req.save_credentials || req.password.is_empty() || staged_version.is_some();
    if req.auto_login_enabled && !should_save {
        return Err(ApiError::new(
            400,
            "password_missing",
            "开启自动重登需要同时保存登录密码",
        ));
    }

    let totp_secret = if !req.totp.trim().is_empty() {
        validate_totp_secret(&req.totp).map_err(|code| {
            ApiError::new(
                400,
                code,
                "2FA 密钥格式无效（需为 Base32 密钥或 6位/30秒/SHA1 的 otpauth://totp/ 链接）",
            )
        })?
    } else if let Some(ref saved_totp) = staged_rec.totp
        && !saved_totp.trim().is_empty()
    {
        validate_totp_secret(saved_totp)
            .map_err(|code| ApiError::new(400, code, "暂存的 2FA 密钥格式无效，请重新输入"))?
    } else {
        String::new()
    };

    let admin = Admin::new(host);
    let outbound_proxy_id = import_proxy(host, req.proxy_id.as_deref()).await?;
    let group_ids = validate_import_groups(&admin, &req.group_ids, forbidden_groups).await?;

    // 登录和 CPR 换码使用同一个显式出口。
    let oauth_start = admin
        .oauth_start(&email, outbound_proxy_id.as_deref())
        .await
        .map_err(admin_error_to_api)?;
    let egress = outbound_proxy_id.map_or(Egress::Direct, |proxy_id| Egress::Proxy { proxy_id });

    let (identity, _, _) = ensure_identity(&staged_rec.identity);
    let input = LoginInput {
        email: email.clone(),
        password: password.clone(),
        totp_secret: totp_secret.clone(),
        workspace_id: req.workspace_id,
        organization_id: req.organization_id,
        expected_workspace_id: None,
        identity,
        redirect_url: login.redirect_url.clone(),
    };

    // 经所选出口跑完登录步骤，截下回调地址交给 POST /api/admin/accounts/oauth/complete
    let out = match login_with_authorize_url(host, &egress, &input, &oauth_start.authorization_url)
        .await
    {
        Ok(out) => out,
        Err(err) => {
            host::log(
                host,
                "import_login_failed",
                LogLevel::Warn,
                json!({
                    "email": email,
                    "kind": kind,
                    "stage": err.stage,
                    "code": err.code,
                }),
            )
            .await;
            return Err(login_error_to_api(&err));
        }
    };

    let completed = admin
        .oauth_complete(&oauth_start.flow_id, &out.callback_url)
        .await
        .map_err(admin_error_to_api)?;

    // 4. 完成后读新账号，核对邮箱，把明文密码/2FA 存到新账号 ID 下，并删掉 email:<邮箱>:<kind> 暂存记录
    let created_acct = verify_imported_account(host, &completed.account_id, &email).await?;
    let now = now_ms();
    let plan_type = created_acct
        .plan_type
        .clone()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let actual_kind = if !plan_type.is_empty() {
        account_kind(Some(&plan_type)).to_owned()
    } else {
        kind.clone()
    };

    let new_rec = StoredLoginRecord {
        email: email.clone(),
        kind: actual_kind.clone(),
        password: if should_save { Some(password) } else { None },
        totp: if should_save && !totp_secret.is_empty() {
            Some(totp_secret)
        } else {
            None
        },
        identity: out.identity,
        last_login_at_ms: Some(now),
        last_error: None,
        auto_login_enabled: req.auto_login_enabled,
        ..StoredLoginRecord::default()
    };

    save_record(host, &completed.account_id, &new_rec).await?;
    if let Some(ver) = staged_version {
        let _ = host::state_delete(host, STATE_NAMESPACE, &staged_key, ver).await?;
    }
    let (assigned_groups, group_warning) =
        apply_import_groups(host, &admin, &completed.account_id, &group_ids).await;

    host::log(
        host,
        "import_succeeded",
        LogLevel::Info,
        json!({
            "account_id": completed.account_id,
            "kind": actual_kind,
            "auto_login_enabled": new_rec.auto_login_enabled,
            "group_count": assigned_groups.len(),
        }),
    )
    .await;

    let mut res = json!({
        "ok": true,
        "accountId": completed.account_id,
        "email": email,
        "kind": actual_kind,
        "planType": plan_type,
        "hasPassword": new_rec.password.is_some(),
        "hasTotp": new_rec.totp.is_some(),
        "autoLoginEnabled": new_rec.auto_login_enabled,
        "groupIds": assigned_groups,
    });
    if let Some(warning) = group_warning {
        res["groupWarning"] = Value::String(warning);
    }
    Ok(res)
}

async fn verify_imported_account(
    host: &HostClient,
    account_id: &str,
    expected_email: &str,
) -> Result<AuthRuntimeAccount, ApiError> {
    let acct = host::account(host, account_id).await?;
    if let Some(ref actual_email) = acct.email
        && !actual_email.trim().is_empty()
        && !actual_email.trim().eq_ignore_ascii_case(expected_email)
    {
        return Err(ApiError::new(
            409,
            "identity_mismatch",
            "新导入账号在 CPR 中的邮箱与目标邮箱不一致",
        ));
    }
    Ok(acct)
}

/// `GET api/login/proxies`：导入时可选的代理（`host.proxies.list`，不含地址和认证）
async fn handle_proxies(host: &HostClient) -> Result<Value, ApiError> {
    let list: Vec<Value> = host::proxies(host)
        .await?
        .into_iter()
        .map(|p| json!({ "id": p.id, "name": p.name, "enabled": p.enabled }))
        .collect();
    Ok(json!({ "proxies": list }))
}

/// 空字符串表示明确选择直连；缺失或无效的代理不能悄悄回退。
async fn import_proxy(
    host: &HostClient,
    proxy_id: Option<&str>,
) -> Result<Option<String>, ApiError> {
    if proxy_id == Some("") {
        return Ok(None);
    }
    let Some(proxy_id) = proxy_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Err(ApiError::new(
            400,
            "proxy_missing",
            "先选择直连或一个可用的出站代理",
        ));
    };
    let proxies = host::proxies(host).await?;
    let Some(proxy) = proxies.iter().find(|p| p.id == proxy_id) else {
        return Err(ApiError::new(
            409,
            "proxy_unavailable",
            "CPR 里没有这个代理，可能刚被删除，请刷新后重选",
        ));
    };
    if !proxy.enabled {
        return Err(ApiError::new(
            409,
            "proxy_unavailable",
            "这个代理在 CPR 里已停用，请换一个",
        ));
    }
    Ok(Some(proxy_id.to_owned()))
}

fn normalize_group_ids(raw: &[String]) -> Result<Vec<String>, ApiError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > 128
            || trimmed
                .bytes()
                .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        {
            return Err(ApiError::new(400, "invalid_group", "分组 ID 格式无效"));
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
            if out.len() > MAX_IMPORT_GROUPS {
                return Err(ApiError::new(
                    400,
                    "invalid_group",
                    "最多只能同时加入 50 个分组",
                ));
            }
        }
    }
    Ok(out)
}

async fn validate_import_groups(
    admin: &Admin<'_>,
    raw: &[String],
    forbidden_groups: &BTreeSet<String>,
) -> Result<Vec<String>, ApiError> {
    let group_ids = normalize_group_ids(raw)?;
    if group_ids.is_empty() {
        return Ok(Vec::new());
    }
    if group_ids.iter().any(|id| forbidden_groups.contains(id)) {
        return Err(ApiError::new(
            409,
            "group_unavailable",
            "不能手动将导入账号加入插件自动维护的分组",
        ));
    }
    let existing = admin.groups_detailed().await.map_err(admin_error_to_api)?;
    if group_ids
        .iter()
        .any(|id| !existing.iter().any(|group| group.id == *id))
    {
        return Err(ApiError::new(
            409,
            "group_unavailable",
            "CPR 里没有所选分组，可能刚被删除，请刷新后重选",
        ));
    }
    Ok(group_ids)
}

async fn apply_import_groups(
    host: &HostClient,
    admin: &Admin<'_>,
    account_id: &str,
    group_ids: &[String],
) -> (Vec<String>, Option<String>) {
    if group_ids.is_empty() {
        return (Vec::new(), None);
    }
    match admin.set_account_groups(account_id, group_ids).await {
        Ok(()) => (group_ids.to_vec(), None),
        Err(reason) => {
            host::log(
                host,
                "import_groups_failed",
                LogLevel::Warn,
                json!({
                    "account_id": account_id,
                    "reason": reason,
                }),
            )
            .await;
            (Vec::new(), Some(reason))
        }
    }
}

/// 已有账号重登的出口
///
/// 绑着启用的已保存代理时按代理 ID 发（`host.http.proxy`），CPR 中途刷新令牌不会打断登录；
/// 否则经账号自己的 `host.http.account`，和 CPR 用这个账号时的出口一样（没绑或代理停用时直连，
/// 内联代理地址照用）。读不到绑定时也退回后者，出口不变，只是又受凭据版本约束
async fn relogin_egress(host: &HostClient, acct: &AuthRuntimeAccount) -> Egress {
    let by_account = || Egress::Account {
        account_id: acct.account_id.clone(),
        credential_revision: acct.credential_revision,
    };
    let proxy_id = match Admin::new(host).account_proxy_id(&acct.account_id).await {
        Ok(Some(id)) => id,
        Ok(None) => return by_account(),
        Err(reason) => {
            host::log(
                host,
                "relogin_binding_unread",
                LogLevel::Warn,
                json!({ "account_id": acct.account_id, "reason": reason }),
            )
            .await;
            return by_account();
        }
    };
    match host::proxies(host).await {
        Ok(list) if list.iter().any(|p| p.id == proxy_id && p.enabled) => {
            Egress::Proxy { proxy_id }
        }
        _ => by_account(),
    }
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

async fn patch_credential_material(
    host: &HostClient,
    acct: &AuthRuntimeAccount,
    mut patch: impl FnMut(&mut serde_json::Map<String, Value>) -> bool,
) -> Result<Option<AuthSaveResult>, ApiError> {
    for attempt in 0..2 {
        let current = host::credential(host, &acct.account_id).await?;
        let mut material = current.facts.material;
        if !patch(&mut material) {
            return Ok(None);
        }
        let name = if !current.facts.name.trim().is_empty() {
            current.facts.name
        } else if !acct.name.trim().is_empty() {
            acct.name.clone()
        } else {
            acct.email
                .clone()
                .unwrap_or_else(|| "openai-account".to_owned())
        };
        let auth_kind = if current.facts.authentication_kind.trim().is_empty() {
            "oauth".to_owned()
        } else {
            current.facts.authentication_kind
        };
        let facts = CredentialFacts {
            name: truncate_name(&name, "openai-account"),
            authentication_kind: auth_kind,
            material,
            email: non_empty_trimmed(current.facts.email)
                .or_else(|| non_empty_trimmed(acct.email.clone())),
            upstream_user_id: non_empty_trimmed(current.facts.upstream_user_id)
                .or_else(|| non_empty_trimmed(acct.upstream_user_id.clone())),
            upstream_account_id: non_empty_trimmed(current.facts.upstream_account_id)
                .or_else(|| non_empty_trimmed(acct.upstream_account_id.clone())),
            plan_type: non_empty_trimmed(current.facts.plan_type)
                .or_else(|| non_empty_trimmed(acct.plan_type.clone())),
            has_refresh_token: current.facts.has_refresh_token,
            access_token_expires_at_ms: current.facts.access_token_expires_at_ms,
            next_refresh_at_ms: current.facts.next_refresh_at_ms,
        };
        match host::auth_save(
            host,
            &AuthSaveRequest::Replace {
                account_id: acct.account_id.clone(),
                credential_revision: current.credential_revision,
                facts,
            },
        )
        .await
        {
            Ok(saved) => return Ok(Some(saved)),
            Err(e) if e.code == ErrorCode::Conflict && attempt == 0 => continue,
            Err(e) => return Err(ApiError::from(e)),
        }
    }
    Err(ApiError::new(
        409,
        "conflict",
        "账号凭据版本冲突，请稍后重试",
    ))
}

fn is_valid_cookie_entry(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let Some(name) = obj.get("name").and_then(Value::as_str) else {
        return false;
    };
    let Some(cookie_value) = obj.get("value").and_then(Value::as_str) else {
        return false;
    };
    if name.is_empty()
        || name.len() > 256
        || cookie_value.is_empty()
        || cookie_value.len() > 16 * 1024
        || name.chars().any(char::is_control)
        || cookie_value.chars().any(char::is_control)
    {
        return false;
    }
    let no_ctrl = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .is_none_or(|s| !s.chars().any(char::is_control))
    };
    no_ctrl("domain") && no_ctrl("path")
}

fn sanitize_cookies_field(material: &mut serde_json::Map<String, Value>) -> bool {
    let Some(existing) = material.get("cookies") else {
        return false;
    };
    let Some(items) = existing.as_array() else {
        material.insert("cookies".into(), json!([]));
        return true;
    };
    let filtered: Vec<Value> = items
        .iter()
        .filter(|entry| is_valid_cookie_entry(entry))
        .take(128)
        .cloned()
        .collect();
    if filtered.len() == items.len() {
        return false;
    }
    material.insert("cookies".into(), Value::Array(filtered));
    true
}

struct CredentialPrepOutcome {
    new_revision: Option<u64>,
    synthesized_schema: bool,
}

async fn ensure_valid_installation_id(
    host: &HostClient,
    acct: &AuthRuntimeAccount,
    identity: &Identity,
) -> Result<CredentialPrepOutcome, ApiError> {
    let mut synthesized_schema = false;
    let saved = patch_credential_material(host, acct, |material| {
        let valid_id = material
            .get("installation_id")
            .and_then(Value::as_str)
            .is_some_and(is_uuid_v4);
        // 保留 CPR 既有的合法 schema_version（如 3.65+ 的 2、旧版的 1），绝不降级
        let valid_schema = material
            .get("schema_version")
            .and_then(Value::as_u64)
            .is_some_and(|v| v >= 1);
        let cleaned_cookies = sanitize_cookies_field(material);
        if valid_id && valid_schema && !cleaned_cookies {
            return false;
        }
        if !valid_schema {
            synthesized_schema = true;
            material.insert("schema_version".into(), json!(2));
        }
        if !valid_id {
            material.insert("installation_id".into(), json!(identity.device_id));
            material.insert("cookies".into(), json!([]));
        }
        true
    })
    .await?;
    let new_revision = saved.map(|s| s.credential_revision);
    Ok(CredentialPrepOutcome {
        new_revision,
        synthesized_schema: new_revision.is_some() && synthesized_schema,
    })
}

async fn set_credential_schema_version(
    host: &HostClient,
    acct: &AuthRuntimeAccount,
    version: u64,
) -> Result<Option<u64>, ApiError> {
    let saved = patch_credential_material(host, acct, |material| {
        if material.get("schema_version").and_then(Value::as_u64) == Some(version) {
            return false;
        }
        material.insert("schema_version".into(), json!(version));
        true
    })
    .await?;
    Ok(saved.map(|s| s.credential_revision))
}

async fn retry_oauth_start_with_schema_probe(
    host: &HostClient,
    admin: &Admin<'_>,
    acct: &mut AuthRuntimeAccount,
    start_name: &str,
    synthesized_schema: bool,
    original_err: AdminError,
) -> Result<OAuthStartData, ApiError> {
    let current_schema = match host::credential(host, &acct.account_id).await {
        Ok(cred) => cred
            .facts
            .material
            .get("schema_version")
            .and_then(Value::as_u64),
        Err(_) => {
            return Err(with_error_stage(
                admin_error_to_api(original_err),
                "oauth_start",
            ));
        }
    };
    let candidate = match current_schema {
        // 旧版插件曾把账号写回 schema_version=1；在 CPR 3.65+ 上尝试升回 2 自愈
        Some(1) => Some((1_u64, 2_u64)),
        // 仅当本次刚为缺字段账号补了 schema_version=2 时，才兼容回退给旧版 CPR (schema_version=1)
        Some(2) if synthesized_schema => Some((2_u64, 1_u64)),
        _ => None,
    };
    let Some((from_ver, to_ver)) = candidate else {
        return Err(with_error_stage(
            admin_error_to_api(original_err),
            "oauth_start",
        ));
    };
    match set_credential_schema_version(host, acct, to_ver).await {
        Ok(Some(new_rev)) => acct.credential_revision = new_rev,
        Ok(None) => {}
        Err(_) => {
            return Err(with_error_stage(
                admin_error_to_api(original_err),
                "oauth_start",
            ));
        }
    }
    match admin
        .oauth_start_for_account(&acct.account_id, start_name)
        .await
    {
        Ok(start) => Ok(start),
        Err(retry_err) => {
            let _ = set_credential_schema_version(host, acct, from_ver).await;
            Err(with_error_stage(
                admin_error_to_api(retry_err),
                "oauth_start",
            ))
        }
    }
}

async fn prepare_and_start_account_oauth(
    host: &HostClient,
    admin: &Admin<'_>,
    acct: &mut AuthRuntimeAccount,
    identity: &Identity,
    start_name: &str,
    on_oauth_start: impl FnOnce(),
) -> Result<OAuthStartData, ApiError> {
    let prep = ensure_valid_installation_id(host, acct, identity)
        .await
        .map_err(|e| with_error_stage(e, "prepare_credential"))?;
    if let Some(new_rev) = prep.new_revision {
        acct.credential_revision = new_rev;
    }
    on_oauth_start();
    match admin
        .oauth_start_for_account(&acct.account_id, start_name)
        .await
    {
        Ok(start) => Ok(start),
        Err(err) if err.status == Some(400) => {
            retry_oauth_start_with_schema_probe(
                host,
                admin,
                acct,
                start_name,
                prep.synthesized_schema,
                err,
            )
            .await
        }
        Err(err) => Err(with_error_stage(admin_error_to_api(err), "oauth_start")),
    }
}

async fn clear_stale_cookies(host: &HostClient, acct: &AuthRuntimeAccount) -> Result<(), ApiError> {
    patch_credential_material(host, acct, |material| {
        let has_cookies = material
            .get("cookies")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty));
        if !has_cookies {
            return false;
        }
        material.insert("cookies".into(), json!([]));
        true
    })
    .await?;
    Ok(())
}

fn truncate_name(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    let s = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    s.chars().take(200).collect()
}

fn build_account_status(
    login: &Login,
    acct: &AuthRuntimeAccount,
    rec: &StoredLoginRecord,
    now: i64,
) -> AccountLoginStatus {
    let email = if let Some(ref e) = acct.email
        && !e.trim().is_empty()
    {
        e.trim().to_owned()
    } else {
        rec.email.clone()
    };
    let kind = account_kind(acct.plan_type.as_deref()).to_owned();
    let pending_oauth = login
        .get_pending_oauth(&acct.account_id, now)
        .map(|p| PendingOAuthView {
            authorize_url: p.authorize_url,
            expires_at_ms: p.expires_at_ms,
        });
    AccountLoginStatus {
        account_id: acct.account_id.clone(),
        name: acct.name.clone(),
        email,
        kind,
        enabled: acct.enabled,
        credential_state: acct.credential_state.clone(),
        has_password: rec.password.as_ref().is_some_and(|s| !s.is_empty()),
        has_totp: rec.totp.as_ref().is_some_and(|s| !s.trim().is_empty()),
        identity: rec.identity.clone(),
        last_login_at_ms: rec.last_login_at_ms,
        last_error: rec.last_error.clone(),
        auto_login_enabled: rec.auto_login_enabled,
        auto_login_last: rec.auto_login_last.clone(),
        auto_login_paused_by_sign_out: rec
            .auto_login_sign_out
            .as_ref()
            .filter(|s| is_suppressed_by_sign_out(acct, s, now))
            .cloned(),
        pending_oauth,
    }
}

async fn load_record(
    host: &HostClient,
    key: &str,
) -> Result<(StoredLoginRecord, Option<u64>), PluginFault> {
    let Some(record) = host::state_get(host, STATE_NAMESPACE, key).await? else {
        return Ok((StoredLoginRecord::default(), None));
    };
    let parsed = serde_json::from_value::<StoredLoginRecord>(record.value).unwrap_or_default();
    Ok((parsed, Some(record.version)))
}

async fn save_record(
    host: &HostClient,
    key: &str,
    rec: &StoredLoginRecord,
) -> Result<(), PluginFault> {
    let value = serde_json::to_value(rec)
        .map_err(|_| PluginFault::new(ErrorCode::Fault, "登录记录编码失败"))?;
    for attempt in 0..2 {
        let (_, ver) = load_record(host, key).await?;
        match host::state_put(host, STATE_NAMESPACE, key, value.clone(), ver).await {
            Ok(_) => return Ok(()),
            Err(e) if e.code == ErrorCode::Conflict && attempt == 0 => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

async fn update_record(
    host: &HostClient,
    key: &str,
    mut change: impl FnMut(&mut StoredLoginRecord) -> Result<(), String>,
) -> Result<Result<StoredLoginRecord, String>, PluginFault> {
    for _ in 0..5 {
        let (mut rec, version) = load_record(host, key).await?;
        if let Err(reason) = change(&mut rec) {
            return Ok(Err(reason));
        }
        let value = serde_json::to_value(&rec)
            .map_err(|_| PluginFault::new(ErrorCode::Fault, "登录记录编码失败"))?;
        match host::state_put(host, STATE_NAMESPACE, key, value, version).await {
            Ok(_) => return Ok(Ok(rec)),
            Err(error) if error.code == ErrorCode::Conflict => {}
            Err(error) => return Err(error),
        }
    }
    Err(PluginFault::new(
        ErrorCode::Conflict,
        "登录记录被同时修改，请重试",
    ))
}

const MAX_AUTO_RELOGINS_PER_RECONCILE: usize = 2;

struct AutoLoginTrigger {
    key: String,
    reason: String,
    /// 是否由访问令牌过期触发（此时优先尝试 CPR 官方 `refresh`，失败再降级密码+2FA 重登）
    prefer_cpr_refresh: bool,
}

/// 账号是否处于手动/自动“登出所有设备”后的自动重登取消状态：
/// 只有在凭据版本发生变化且 CPR 凭据处于有效未过期状态时，才视为已重新登录恢复。
fn is_suppressed_by_sign_out(
    acct: &AuthRuntimeAccount,
    sign_out: &AutoLoginSignOut,
    now: i64,
) -> bool {
    let cred_recovered = acct.credential_revision != sign_out.credential_revision
        && acct.credential_state == "ready"
        && !acct
            .access_token_expires_at_ms
            .is_some_and(|expires| expires <= now + 30_000);
    !cred_recovered
}

async fn auto_login_trigger(
    host: &HostClient,
    acct: &AuthRuntimeAccount,
    rec: &StoredLoginRecord,
    preloaded_turnstate_failed: Option<Option<&crate::probe::store::Summary>>,
) -> Result<Option<AutoLoginTrigger>, PluginFault> {
    let now = now_ms();
    if let Some(sign_out) = &rec.auto_login_sign_out
        && is_suppressed_by_sign_out(acct, sign_out, now)
    {
        return Ok(None);
    }
    let revision = acct.credential_revision;
    if matches!(acct.credential_state.as_str(), "expired" | "invalid") {
        return Ok(Some(AutoLoginTrigger {
            key: format!("credential_state:{revision}:{}", acct.credential_state),
            reason: format!("CPR 标记账号凭据为 {}", acct.credential_state),
            prefer_cpr_refresh: false,
        }));
    }
    if acct
        .access_token_expires_at_ms
        .is_some_and(|expires| expires <= now + 30_000)
    {
        return Ok(Some(AutoLoginTrigger {
            key: format!("token_expired:{revision}"),
            reason: "访问令牌已过期或即将过期".to_owned(),
            prefer_cpr_refresh: acct.has_refresh_token,
        }));
    }
    if let Some(signal) = &rec.auto_login_signal
        && rec
            .last_login_at_ms
            .is_none_or(|last_login| signal.at_ms > last_login)
    {
        return Ok(Some(AutoLoginTrigger {
            key: format!("api_unauthorized:{revision}"),
            reason: format!(
                "ChatGPT 查询返回 401（{}）",
                crate::probe::verdict::one_line(&signal.message, 160)
            ),
            prefer_cpr_refresh: false,
        }));
    }
    if let Some((started_ms, message)) =
        latest_unauthorized_probe(host, &acct.account_id, preloaded_turnstate_failed).await?
        && rec
            .last_login_at_ms
            .is_none_or(|last_login| started_ms > last_login)
    {
        return Ok(Some(AutoLoginTrigger {
            key: format!("unauthorized:{revision}"),
            reason: format!(
                "探测请求返回 401（{}，记录开始于 {}）",
                crate::probe::verdict::one_line(&message, 160),
                crate::probe::telegram::beijing_time(started_ms)
            ),
            prefer_cpr_refresh: false,
        }));
    }
    Ok(None)
}

async fn latest_unauthorized_probe(
    host: &HostClient,
    account_id: &str,
    preloaded_turnstate_failed: Option<Option<&crate::probe::store::Summary>>,
) -> Result<Option<(i64, String)>, PluginFault> {
    use crate::probe::store::{Method, Status};

    let mut latest: Option<(i64, String)> = None;
    for method in Method::ALL {
        let summary = if method == Method::Turnstate
            && let Some(preloaded) = preloaded_turnstate_failed
        {
            preloaded.cloned()
        } else {
            crate::probe::store::history(host, account_id, method)
                .await?
                .into_iter()
                .next_back()
                .filter(|s| s.status == Status::Failed && s.detail)
        };
        let Some(summary) = summary else {
            continue;
        };
        let Some((run, _)) = crate::probe::store::run(host, &summary.id).await? else {
            continue;
        };
        let Some(error) = run
            .error
            .filter(|error| error.status == Some(401) || error.kind == "unauthorized")
        else {
            continue;
        };
        if latest
            .as_ref()
            .is_none_or(|(started_ms, _)| summary.started_ms > *started_ms)
        {
            latest = Some((summary.started_ms, error.message));
        }
    }
    Ok(latest)
}

/// 令牌过期触发自动恢复时，先尝试经 CPR 官方 `POST /api/admin/accounts/refresh` 使用现有刷新令牌续期；
/// 只有当 CPR 确认恢复为 `ready` 且访问令牌不再临期时返回 `Ok(true)`，其余情况降级走密码+2FA 重登
async fn try_cpr_token_refresh(
    login: &Login,
    host: &HostClient,
    account_id: &str,
) -> Result<bool, ApiError> {
    let _guard = login
        .try_begin_progress(account_id, "refresh", "尝试经 CPR 刷新访问令牌")
        .map_err(|_| ApiError::new(409, "login_in_progress", "该账号正在登录中，跳过自动刷新"))?;
    if Admin::new(host).refresh_account(account_id).await.is_err() {
        return Ok(false);
    }
    let Ok(refreshed) = host::account(host, account_id).await else {
        return Ok(false);
    };
    let now = now_ms();
    let healthy = refreshed.credential_state == "ready"
        && refreshed
            .access_token_expires_at_ms
            .is_none_or(|expires| expires > now + 30_000);
    Ok(healthy)
}

/// 维护任务调用：给开了账号级自动重登的账号检查一次失效信号。
/// 返回本轮入队了 TG 通知的账号 ID（供本轮维护立刻派发）
pub(crate) async fn run_auto_relogins(
    login: &Login,
    host: &HostClient,
    accounts: &[AuthRuntimeAccount],
    telegram_enabled: bool,
    turnstate_failed: &HashMap<String, Option<crate::probe::store::Summary>>,
) -> Vec<String> {
    const RECORD_CONCURRENCY: usize = 16;
    let eligible: Vec<&AuthRuntimeAccount> = accounts
        .iter()
        .filter(|acct| acct.enabled && supported(acct))
        .collect();
    let eligible_ids: Vec<String> = eligible.iter().map(|a| a.account_id.clone()).collect();
    let loaded_records: Vec<Result<StoredLoginRecord, PluginFault>> = stream::iter(eligible_ids)
        .map(|id| async move { load_record(host, &id).await.map(|(rec, _)| rec) })
        .buffered(RECORD_CONCURRENCY)
        .collect()
        .await;
    let loaded = eligible.into_iter().zip(loaded_records);

    let mut attempted = 0usize;
    let mut notified = Vec::new();
    for (acct, rec_res) in loaded {
        if attempted >= MAX_AUTO_RELOGINS_PER_RECONCILE
            || host
                .remaining_budget()
                .is_some_and(|budget| budget < std::time::Duration::from_secs(8))
        {
            break;
        }
        let mut rec = match rec_res {
            Ok(rec) => rec,
            Err(error) => {
                host::log(
                    host,
                    "auto_login_record_failed",
                    LogLevel::Warn,
                    json!({"account_id": acct.account_id, "code": format!("{:?}", error.code)}),
                )
                .await;
                continue;
            }
        };
        if let Some(sign_out) = rec.auto_login_sign_out.clone() {
            if is_suppressed_by_sign_out(acct, &sign_out, now_ms()) {
                continue;
            }
            // 外部已手动重登并写入有效新凭据：清除登出抑制标记，恢复后续自动重登
            if let Ok(Ok(updated)) = update_record(host, &acct.account_id, |r| {
                if r.auto_login_sign_out.as_ref() == Some(&sign_out) {
                    r.auto_login_sign_out = None;
                }
                Ok(())
            })
            .await
            {
                rec = updated;
            } else {
                rec.auto_login_sign_out = None;
            }
        }
        if !rec.auto_login_enabled || rec.password.as_ref().is_none_or(String::is_empty) {
            continue;
        }
        if login.is_in_flight(&acct.account_id) {
            continue;
        }
        let preloaded_failed = turnstate_failed.get(&acct.account_id).map(Option::as_ref);
        let trigger = match auto_login_trigger(host, acct, &rec, preloaded_failed).await {
            Ok(Some(trigger)) => trigger,
            Ok(None) => continue,
            Err(error) => {
                host::log(
                    host,
                    "auto_login_check_failed",
                    LogLevel::Warn,
                    json!({"account_id": acct.account_id, "code": format!("{:?}", error.code)}),
                )
                .await;
                continue;
            }
        };
        if rec.auto_login_trigger_key.as_deref() == Some(trigger.key.as_str()) {
            continue;
        }

        let mut trigger_reason = trigger.reason.clone();
        let mut refreshed_via_cpr = false;
        if trigger.prefer_cpr_refresh {
            match try_cpr_token_refresh(login, host, &acct.account_id).await {
                Ok(true) => {
                    refreshed_via_cpr = true;
                    trigger_reason = format!("{trigger_reason}（已通过 CPR 刷新令牌恢复）");
                }
                Ok(false) => {}
                Err(err) if err.code == "login_in_progress" => continue,
                Err(_) => {}
            }
        }

        let (success, error) = if refreshed_via_cpr {
            attempted += 1;
            (true, None)
        } else {
            let result = handle_run_login(
                login,
                host,
                RunLoginRequest {
                    account_id: acct.account_id.clone(),
                    save_credentials: false,
                    ..RunLoginRequest::default()
                },
            )
            .await;
            match result {
                Ok(_) => {
                    attempted += 1;
                    (true, None)
                }
                Err(error) if error.code == "login_in_progress" => continue,
                Err(error) => {
                    attempted += 1;
                    (
                        false,
                        Some(format!(
                            "{}（{}）",
                            crate::probe::verdict::one_line(&error.message, 240),
                            error.code
                        )),
                    )
                }
            }
        };
        let at_ms = now_ms();
        let attempt = AutoLoginAttempt {
            at_ms,
            trigger: trigger_reason.clone(),
            success,
            error: error.clone(),
        };
        if let Err(error) = update_record(host, &acct.account_id, |rec| {
            rec.auto_login_trigger_key = Some(trigger.key.clone());
            rec.auto_login_last = Some(attempt.clone());
            rec.auto_login_signal = None;
            if refreshed_via_cpr {
                rec.last_login_at_ms = Some(at_ms);
                rec.last_error = None;
            }
            Ok(())
        })
        .await
        {
            host::log(
                host,
                "auto_login_record_save_failed",
                LogLevel::Warn,
                json!({"account_id": acct.account_id, "code": format!("{:?}", error.code)}),
            )
            .await;
        }
        let notice = crate::probe::health::AutoLoginNotice {
            trigger: trigger_reason,
            success,
            error,
        };
        if let Err(error) = crate::probe::store::enqueue_auto_login_notice(
            host,
            &acct.account_id,
            &notice,
            telegram_enabled,
        )
        .await
        {
            host::log(
                host,
                "auto_login_notice_failed",
                LogLevel::Warn,
                json!({"account_id": acct.account_id, "code": format!("{:?}", error.code)}),
            )
            .await;
        } else if telegram_enabled {
            notified.push(acct.account_id.clone());
        }
        host::log(
            host,
            if success {
                "auto_login_succeeded"
            } else {
                "auto_login_failed"
            },
            if success {
                LogLevel::Info
            } else {
                LogLevel::Warn
            },
            json!({
                "account_id": acct.account_id,
                "via": if refreshed_via_cpr { "cpr_refresh" } else { "oauth_relogin" },
            }),
        )
        .await;
    }
    notified
}

/// 普通查询先把 401 持久化，下一轮维护会按账号开关尝试自动重登。
pub(crate) async fn record_auth_failure(
    host: &HostClient,
    account_id: &str,
    error: Option<&ApiError>,
) {
    let Some(error) = error else {
        return;
    };
    if account_id.is_empty()
        || (error.status != 401
            && !matches!(
                error.code.as_str(),
                "token_revoked" | "oauth_unauthorized" | "cpr_voided_early"
            ))
    {
        return;
    }
    match update_record(host, account_id, |rec| {
        if rec.auto_login_sign_out.is_none()
            && rec.auto_login_enabled
            && rec.password.as_ref().is_some_and(|s| !s.is_empty())
        {
            rec.auto_login_signal = Some(AutoLoginSignal {
                at_ms: now_ms(),
                code: error.code.clone(),
                message: error.message.clone(),
            });
        }
        Ok(())
    })
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => {}
        Err(error) => {
            host::log(
                host,
                "auto_login_signal_failed",
                LogLevel::Warn,
                json!({"account_id": account_id, "code": format!("{:?}", error.code)}),
            )
            .await;
        }
    }
}

/// 记录界面手动或降智自动执行“登出所有设备”，在重新登录恢复有效凭据前取消后台自动重登。
pub(crate) async fn record_sign_out(
    host: &HostClient,
    account_id: &str,
    credential_revision: u64,
    source: &str,
) {
    if account_id.is_empty() {
        return;
    }
    let sign_out = AutoLoginSignOut {
        at_ms: now_ms(),
        credential_revision,
        source: source.to_owned(),
    };
    match update_record(host, account_id, |rec| {
        rec.auto_login_sign_out = Some(sign_out.clone());
        rec.auto_login_signal = None;
        Ok(())
    })
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => {}
        Err(error) => {
            host::log(
                host,
                "auto_login_signout_record_failed",
                LogLevel::Warn,
                json!({"account_id": account_id, "code": format!("{:?}", error.code)}),
            )
            .await;
        }
    }
}

fn staged_email_key(email: &str, kind: &str) -> String {
    format!(
        "email:{}:{}",
        email.trim().to_ascii_lowercase(),
        kind.trim().to_ascii_lowercase()
    )
}

fn import_session_key(email: &str, kind: &str) -> String {
    format!(
        "import:{}:{}",
        email.trim().to_ascii_lowercase(),
        kind.trim().to_ascii_lowercase()
    )
}

fn with_error_stage(mut err: ApiError, stage: &'static str) -> ApiError {
    let details = err.details.get_or_insert_with(|| json!({}));
    if let Some(obj) = details.as_object_mut() {
        obj.entry("stage").or_insert_with(|| json!(stage));
    }
    err
}

fn admin_error_to_api(err: AdminError) -> ApiError {
    ApiError::new(err.plugin_status(), "admin_error", err.message)
}

fn login_error_to_api(err: &LoginError) -> ApiError {
    let status = match err.code {
        "email_missing"
        | "password_missing"
        | "totp_secret_missing"
        | "totp_invalid"
        | "invalid_callback"
        | "invalid_redirect" => 400,
        "password_rejected" | "totp_rejected" | "login_rejected" => 401,
        "login_forbidden" | "browser_challenge" => 403,
        "already_in_source"
        | "workspace_ambiguous"
        | "workspace_unavailable"
        | "email_otp_required"
        | "unsupported_challenge"
        | "unsupported_mfa"
        | "identity_mismatch"
        | "account_unavailable"
        | "proxy_unavailable"
        | "credential_changed" => 409,
        "rate_limited" => 429,
        // 避免返回 502/504 被反代或 Cloudflare 边缘替换为通用错误页而吞掉结构化报错
        "mfa_issue_failed" | "network_timeout" => 424,
        _ => 424,
    };
    let api = ApiError::new(status, err.code, err.message.clone());
    let mut details = json!({ "stage": err.stage });
    if !err.choices.is_empty() {
        details["choices"] = json!(err.choices);
    }
    api.with_details(details)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_tracks_stages_and_clears_on_drop() {
        let login = Login::new(&Config::default());
        assert_eq!(
            handle_progress(&login, &HashMap::from([("id".into(), "acct_1".into())])),
            json!({ "progress": Value::Null })
        );
        assert_eq!(
            handle_progress(&login, &HashMap::new()),
            json!({ "items": [] })
        );

        {
            let guard = login
                .try_begin_progress("acct_1", "prepare", "读取账号出口")
                .expect("first acquire succeeds");
            assert!(
                login
                    .try_begin_progress("acct_1", "prepare", "并发重复登录")
                    .is_err(),
                "concurrent login for the same account must be rejected"
            );
            let token = guard.token;

            let one = handle_progress(&login, &HashMap::from([("id".into(), "acct_1".into())]));
            assert_eq!(one["progress"]["accountId"], "acct_1");
            assert_eq!(one["progress"]["stage"], "prepare");
            assert_eq!(one["progress"]["label"], "读取账号出口");

            login.update_progress("acct_1", token, "password", "验证登录密码");
            let list = handle_progress(&login, &HashMap::new());
            assert_eq!(list["items"].as_array().unwrap().len(), 1);
            assert_eq!(list["items"][0]["stage"], "password");
            assert_eq!(list["items"][0]["label"], "验证登录密码");

            // 旧 token 不能误更新或误清掉新任务
            login.update_progress("acct_1", token + 99, "save", "旧任务");
            login.clear_progress("acct_1", token + 99);
            let still = handle_progress(&login, &HashMap::from([("id".into(), "acct_1".into())]));
            assert_eq!(still["progress"]["stage"], "password");
        }

        assert_eq!(
            handle_progress(&login, &HashMap::from([("id".into(), "acct_1".into())])),
            json!({ "progress": Value::Null })
        );
    }

    #[test]
    fn normalize_group_ids_trims_dedups_and_rejects_invalid() {
        assert_eq!(
            normalize_group_ids(&[
                "  ".into(),
                " grp_a ".into(),
                "grp-b_1".into(),
                "grp_a".into(),
            ])
            .unwrap(),
            vec!["grp_a", "grp-b_1"]
        );

        let err = normalize_group_ids(&["grp/bad".into()]).unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "invalid_group");

        let too_many: Vec<String> = (0..=MAX_IMPORT_GROUPS).map(|i| format!("g_{i}")).collect();
        let err = normalize_group_ids(&too_many).unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "invalid_group");
    }
}
