//! 管理页面与接口（只有 CPR 的管理员能打开，页面在 CPR 的隔离 iframe 里）

use std::collections::{BTreeMap, BTreeSet, HashMap};

use futures::{StreamExt, stream};
use gateway_plugin_sdk::{
    PluginFault,
    call::{
        host::{AuthRuntimeAccount, LogLevel, ProxySummary},
        management::{
            ManagementPage, ManagementRegistration, ManagementRequest, ManagementResource,
        },
    },
    client::{HostClient, TypedCall},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::App;
use crate::admin::{AccountGroupRef, AccountProxyRecord, Admin};
use crate::api::{self, ApiError, Reply, parse_query, required};
use crate::billing::{self, LastPayment};
use crate::chatgpt::{self, Problem, Session};
use crate::clock::now_ms;
use crate::devices;
use crate::host;
use crate::login;
use crate::probe;
use crate::store;
use crate::usage::{self, Summary};

/// 列表同时读几个账号的宿主事实
const LIST_CONCURRENCY: usize = 16;
const MAX_BATCH_ACCOUNTS: usize = 200;
const MAX_BATCH_GROUPS: usize = 50;

pub fn registration() -> ManagementRegistration {
    let mut routes = vec![
        api::route("GET", "api/accounts"),
        api::route("POST", "api/accounts/batch-update"),
        api::route("GET", "api/usage"),
        api::route("GET", "api/subscription"),
        api::route("GET", "api/billing"),
        api::route("GET", "api/devices"),
        api::route("POST", "api/devices/sign-out"),
    ];
    routes.extend(login::routes());
    routes.extend(probe::management::routes());
    ManagementRegistration {
        routes,
        resources: ["web/index.html", "web/app.js", "web/app.css"]
            .into_iter()
            .map(|path| ManagementResource {
                path: path.to_owned(),
                public: false,
            })
            .collect(),
        pages: vec![ManagementPage {
            id: "chatgpt-accounts".to_owned(),
            title: "ChatGPT 账号".to_owned(),
            description: Some("官方用量、订阅账单、登录设备和账号探测".to_owned()),
            entry: "web/index.html".to_owned(),
            icon: None,
        }],
        callbacks: Vec::new(),
    }
}

pub async fn handle(app: &App, call: TypedCall<ManagementRequest>) -> Result<Reply, PluginFault> {
    if call.request.path.starts_with(probe::management::PREFIX) {
        return probe::management::handle(&app.probe, call).await;
    }
    match route(app, &call).await {
        Ok(body) => api::reply(200, &body),
        Err(e) => api::error_reply(&e),
    }
}

async fn route(app: &App, call: &TypedCall<ManagementRequest>) -> Result<Value, ApiError> {
    if call.payload.len() > api::MAX_BODY {
        return Err(ApiError::invalid("请求正文太大"));
    }
    if call.request.path.starts_with(login::PREFIX) {
        let forbidden = app.probe.load_plugin_group_ids(&call.host).await;
        return login::handle(&app.login, &forbidden, call).await;
    }
    let host = &call.host;
    let query = parse_query(&call.request.query);
    match (call.request.method.as_str(), call.request.path.as_str()) {
        ("GET", "api/accounts") => {
            accounts(
                host,
                query.get("include_quota").is_none_or(|v| v != "false"),
            )
            .await
        }
        ("POST", "api/accounts/batch-update") => {
            let forbidden = app.probe.load_plugin_group_ids(host).await;
            batch_update_accounts(host, &forbidden, api::decode(call)?).await
        }
        ("GET", "api/usage") => {
            let days = query
                .get("days")
                .map_or(Ok(7), |v| v.parse::<u32>())
                .map_err(|_| ApiError::invalid("时间范围无效"))?;
            let id = required(&query, "id")?;
            let result = read_usage(host, id, days).await;
            login::record_auth_failure(host, id, result.as_ref().err()).await;
            result
        }
        ("GET", "api/subscription") => {
            let id = required(&query, "id")?;
            let result = read_subscription(host, id).await;
            login::record_auth_failure(host, id, result.as_ref().err()).await;
            result
        }
        ("GET", "api/billing") => {
            let id = required(&query, "id")?;
            let cursor = query.get("cursor").map_or("", String::as_str);
            let result = read_billing(host, id, cursor).await;
            login::record_auth_failure(host, id, result.as_ref().err()).await;
            result
        }
        ("GET", "api/devices") => {
            let id = required(&query, "id")?;
            let result = read_devices(host, id).await;
            login::record_auth_failure(host, id, result.as_ref().err()).await;
            result
        }
        ("POST", "api/devices/sign-out") => {
            let req: SignOut = api::decode(call)?;
            let id = req.id.clone();
            let is_all = req.all;
            let result = sign_out(host, req).await;
            if !is_all {
                login::record_auth_failure(host, &id, result.as_ref().err()).await;
            }
            result
        }
        _ => Err(ApiError::new(404, "not_found", "没有这个接口")),
    }
}

/// 登出请求：`device`（一台）、`others: true`（CPR 会话以外的全部）或 `all: true`（全部，
/// 连 CPR 的会话）三选一；`version` 为可选的 CPR 设备列表版本哈希
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignOut {
    id: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    others: bool,
    #[serde(default)]
    all: bool,
}

async fn read_devices(host: &HostClient, id: &str) -> Result<Value, ApiError> {
    let account = host::account(host, id)
        .await
        .map_err(|e| chatgpt::host_problem(&e))?;
    if let Some(p) = chatgpt::blocker(&account, now_ms()) {
        return Err(p.into());
    }
    Ok(json!({"devices": devices::devices(host, id).await?}))
}

async fn sign_out(host: &HostClient, req: SignOut) -> Result<Value, ApiError> {
    let chosen = usize::from(req.device.is_some()) + usize::from(req.others) + usize::from(req.all);
    if chosen != 1 {
        return Err(ApiError::invalid("device、others、all 只能选一个"));
    }
    let account = host::account(host, &req.id)
        .await
        .map_err(|e| chatgpt::host_problem(&e))?;
    if let Some(p) = chatgpt::blocker(&account, now_ms()) {
        return Err(p.into());
    }
    let partial = |done: usize, p: Problem| {
        let mut e = ApiError::from(p);
        if done > 0 {
            e.message = format!("已登出 {done} 台。{}", e.message);
        }
        e
    };
    if let Some(device) = req.device {
        devices::sign_out(host, &req.id, &device, req.version.as_deref()).await?;
        Ok(json!({"signed_out": 1}))
    } else if req.others {
        let done = devices::sign_out_others(host, &req.id)
            .await
            .map_err(|(n, p)| partial(n, p))?;
        Ok(json!({"signed_out": done}))
    } else {
        let revision = account.credential_revision;
        match devices::sign_out_all(host, &req.id, req.version.as_deref()).await {
            Ok(out) => {
                login::record_sign_out(host, &req.id, revision, "manual").await;
                Ok(json!({
                    "signed_out": out.signed_out,
                    "cpr_voided": out.cpr_voided,
                    "all_requested": out.all_requested,
                }))
            }
            Err((out, p)) => {
                if out.cpr_voided || p.code == "cpr_voided_early" {
                    login::record_sign_out(host, &req.id, revision, "manual").await;
                }
                Err(partial(out.signed_out, p))
            }
        }
    }
}

#[derive(Serialize)]
struct QuotaWindow {
    window_seconds: Option<u64>,
    used_percent: Option<f64>,
    reset_at_ms: Option<i64>,
}

#[derive(Serialize)]
struct Quota {
    observed_at_ms: Option<i64>,
    windows: Vec<QuotaWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AccountProxy {
    /// direct / saved / missing / inline
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
}

fn resolve_account_proxy(
    record: &AccountProxyRecord,
    catalog: Option<&HashMap<&str, &ProxySummary>>,
) -> AccountProxy {
    match (&record.proxy_id, &record.endpoint) {
        (None, None) => AccountProxy {
            kind: "direct",
            id: None,
            name: None,
            endpoint: None,
            enabled: None,
        },
        (None, Some(endpoint)) => AccountProxy {
            kind: "inline",
            id: None,
            name: None,
            endpoint: Some(endpoint.clone()),
            enabled: None,
        },
        (Some(proxy_id), endpoint) => match catalog {
            Some(map) => match map.get(proxy_id.as_str()) {
                Some(summary) => {
                    let name = Some(summary.name.trim().to_owned()).filter(|s| !s.is_empty());
                    AccountProxy {
                        kind: "saved",
                        id: Some(proxy_id.clone()),
                        name,
                        endpoint: endpoint.clone(),
                        enabled: Some(summary.enabled),
                    }
                }
                None => AccountProxy {
                    kind: "missing",
                    id: Some(proxy_id.clone()),
                    name: None,
                    endpoint: endpoint.clone(),
                    enabled: Some(false),
                },
            },
            None => AccountProxy {
                kind: "saved",
                id: Some(proxy_id.clone()),
                name: None,
                endpoint: endpoint.clone(),
                enabled: None,
            },
        },
    }
}

#[derive(Serialize)]
struct Row {
    id: String,
    name: String,
    email: Option<String>,
    plan_type: Option<String>,
    /// personal / team / unknown
    kind: &'static str,
    enabled: bool,
    credential_state: String,
    access_token_expires_at_ms: Option<i64>,
    /// 现在查不了的原因
    blocker: Option<Problem>,
    /// CPR 已记下的额度观测（不访问上游）
    quota: Option<Quota>,
    usage: Option<Summary>,
    payment: Option<LastPayment>,
    /// 当前绑定的代理；管理接口不可用时为 None
    proxy: Option<AccountProxy>,
    /// 账号所属的 CPR 分组；管理接口不可用时为 None
    groups: Option<Vec<AccountGroupRef>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BatchUpdateAccountsRequest {
    account_ids: Vec<String>,
    #[serde(default)]
    outbound_proxy_id: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    add_group_ids: Vec<String>,
    #[serde(default)]
    remove_group_ids: Vec<String>,
}

fn normalize_batch_account_ids(raw: &[String]) -> Result<Vec<String>, ApiError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
            return Err(ApiError::invalid("账号 ID 格式无效"));
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
            if out.len() > MAX_BATCH_ACCOUNTS {
                return Err(ApiError::invalid("每次最多同时调整 200 个账号"));
            }
        }
    }
    if out.is_empty() {
        return Err(ApiError::invalid("请至少选择一个账号"));
    }
    Ok(out)
}

fn normalize_batch_group_ids(raw: &[String]) -> Result<Vec<String>, ApiError> {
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
            if out.len() > MAX_BATCH_GROUPS {
                return Err(ApiError::new(
                    400,
                    "invalid_group",
                    "单次最多选择 50 个分组",
                ));
            }
        }
    }
    Ok(out)
}

async fn validate_batch_proxy(
    host: &HostClient,
    raw: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(Some(String::new()));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.len() > 128
        || trimmed
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    {
        return Err(ApiError::invalid("代理 ID 格式无效"));
    }
    let proxies = host::proxies(host).await?;
    let Some(proxy) = proxies.iter().find(|p| p.id == trimmed) else {
        return Err(ApiError::new(
            400,
            "proxy_not_found",
            "CPR 里没有所选代理，可能刚被删除，请刷新后重选",
        ));
    };
    if !proxy.enabled {
        return Err(ApiError::new(
            409,
            "proxy_disabled",
            "所选代理在 CPR 里已停用，请先启用或改选其他代理",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

async fn batch_update_accounts(
    host: &HostClient,
    plugin_group_ids: &BTreeSet<String>,
    req: BatchUpdateAccountsRequest,
) -> Result<Value, ApiError> {
    let account_ids = normalize_batch_account_ids(&req.account_ids)?;
    let add_group_ids = normalize_batch_group_ids(&req.add_group_ids)?;
    let remove_group_ids = normalize_batch_group_ids(&req.remove_group_ids)?;

    let remove_set: BTreeSet<&str> = remove_group_ids.iter().map(String::as_str).collect();
    if add_group_ids
        .iter()
        .any(|id| remove_set.contains(id.as_str()))
    {
        return Err(ApiError::invalid("同一个分组不能同时加入和移出"));
    }

    let has_group_changes = !add_group_ids.is_empty() || !remove_group_ids.is_empty();
    let has_proxy_or_enabled = req.outbound_proxy_id.is_some() || req.enabled.is_some();
    if !has_proxy_or_enabled && !has_group_changes {
        return Err(ApiError::invalid("请至少选择一项要修改的内容"));
    }

    let all_accounts = host::openai_accounts(host).await?;
    for id in &account_ids {
        let Some(acct) = all_accounts.iter().find(|a| &a.account_id == id) else {
            return Err(ApiError::new(
                404,
                "not_found",
                format!("账号 {id} 不存在，请刷新列表"),
            ));
        };
        if !chatgpt::supported(acct) {
            return Err(ApiError::invalid("所选账号不支持此批量操作，请刷新列表"));
        }
    }

    let outbound_proxy_id = validate_batch_proxy(host, req.outbound_proxy_id.as_deref()).await?;
    let proxy_changed = outbound_proxy_id.is_some();
    let admin = Admin::new(host);

    let (updated, groups_changed) = if has_group_changes {
        if add_group_ids
            .iter()
            .chain(&remove_group_ids)
            .any(|id| plugin_group_ids.contains(id))
        {
            return Err(ApiError::new(
                400,
                "plugin_group_forbidden",
                "自动分组由插件维护，不能手动批量调整",
            ));
        }

        let existing_groups = admin
            .groups()
            .await
            .map_err(|msg| ApiError::new(502, "admin_failed", msg))?;
        if add_group_ids
            .iter()
            .chain(&remove_group_ids)
            .any(|id| !existing_groups.iter().any(|g| &g.id == id))
        {
            return Err(ApiError::new(
                400,
                "group_not_found",
                "CPR 里没有所选分组，可能刚被删除，请刷新后重试",
            ));
        }

        let meta = admin
            .openai_account_meta()
            .await
            .map_err(|msg| ApiError::new(502, "admin_failed", msg))?;

        let mut buckets: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
        let mut unchanged_ids = Vec::new();
        let mut groups_changed = 0_usize;

        for id in &account_ids {
            let acct_meta = meta.get(id).ok_or_else(|| {
                ApiError::new(404, "not_found", format!("账号 {id} 不存在，请刷新列表"))
            })?;
            let before_set: BTreeSet<&str> =
                acct_meta.groups.iter().map(|g| g.id.as_str()).collect();
            let mut next_set: BTreeSet<String> = before_set
                .iter()
                .copied()
                .filter(|gid| !remove_set.contains(gid))
                .map(str::to_owned)
                .collect();
            for gid in &add_group_ids {
                next_set.insert(gid.clone());
            }
            let changed = next_set.len() != before_set.len()
                || !next_set.iter().all(|gid| before_set.contains(gid.as_str()));
            if changed {
                groups_changed += 1;
                let key: Vec<String> = next_set.into_iter().collect();
                buckets.entry(key).or_default().push(id.clone());
            } else {
                unchanged_ids.push(id.clone());
            }
        }

        if !unchanged_ids.is_empty() && has_proxy_or_enabled {
            admin
                .batch_update_accounts(
                    &unchanged_ids,
                    outbound_proxy_id.as_deref(),
                    req.enabled,
                    None,
                    None,
                )
                .await
                .map_err(|msg| ApiError::new(502, "admin_failed", msg))?;
        }
        for (target_groups, bucket_ids) in &buckets {
            admin
                .batch_update_accounts(
                    bucket_ids,
                    outbound_proxy_id.as_deref(),
                    req.enabled,
                    Some(target_groups),
                    None,
                )
                .await
                .map_err(|msg| ApiError::new(502, "admin_failed", msg))?;
        }

        let updated = if has_proxy_or_enabled {
            account_ids.len()
        } else {
            groups_changed
        };
        (updated, groups_changed)
    } else {
        admin
            .batch_update_accounts(
                &account_ids,
                outbound_proxy_id.as_deref(),
                req.enabled,
                None,
                None,
            )
            .await
            .map_err(|msg| ApiError::new(502, "admin_failed", msg))?;
        (account_ids.len(), 0)
    };

    host::log(
        host,
        "accounts_batch_updated",
        LogLevel::Info,
        json!({
            "updated": updated,
            "proxy_changed": proxy_changed,
            "enabled": req.enabled,
            "groups_changed": groups_changed,
        }),
    )
    .await;

    let mut res = json!({
        "ok": true,
        "updated": updated,
        "proxyChanged": proxy_changed,
        "groupsChanged": groups_changed,
    });
    if let Some(enabled) = req.enabled {
        res["enabled"] = json!(enabled);
    }
    Ok(res)
}

async fn accounts(host: &HostClient, include_quota: bool) -> Result<Value, ApiError> {
    let now = now_ms();
    let admin = Admin::new(host);
    let (accounts_res, meta_res, proxies_res) = futures::join!(
        host::openai_accounts(host),
        admin.openai_account_meta(),
        host::proxies(host),
    );
    let list: Vec<AuthRuntimeAccount> = accounts_res?
        .into_iter()
        .filter(chatgpt::supported)
        .collect();
    let meta = match meta_res {
        Ok(map) => Some(map),
        Err(reason) => {
            host::log(
                host,
                "account_meta_unread",
                LogLevel::Warn,
                json!({ "reason": reason }),
            )
            .await;
            None
        }
    };
    let proxies = proxies_res.ok();
    let proxy_map: Option<HashMap<&str, &ProxySummary>> = proxies
        .as_ref()
        .map(|items| items.iter().map(|p| (p.id.as_str(), p)).collect());

    let rows: Vec<Row> = stream::iter(list)
        .map(|a| {
            let entry = meta.as_ref().and_then(|map| map.get(&a.account_id));
            let proxy = entry.map(|m| resolve_account_proxy(&m.proxy, proxy_map.as_ref()));
            let groups = entry.map(|m| m.groups.clone());
            async move {
                let (quota, usage, payment) = futures::join!(
                    async {
                        if include_quota {
                            host::quota(host, &a.account_id).await.ok()
                        } else {
                            None
                        }
                    },
                    store::usage(host, &a.account_id),
                    store::payment(host, &a.account_id),
                );
                Row {
                    kind: match chatgpt::is_team(a.plan_type.as_deref()) {
                        Some(true) => "team",
                        Some(false) => "personal",
                        None => "unknown",
                    },
                    blocker: chatgpt::blocker(&a, now),
                    quota: quota.map(|q| Quota {
                        observed_at_ms: q.observed_at_ms,
                        windows: q
                            .windows
                            .into_iter()
                            .map(|w| QuotaWindow {
                                window_seconds: w.window_seconds,
                                used_percent: w.used_percent.filter(|v| v.is_finite()),
                                reset_at_ms: w.reset_at_ms,
                            })
                            .collect(),
                    }),
                    usage: usage.ok().flatten(),
                    payment: payment.ok().flatten(),
                    proxy,
                    groups,
                    id: a.account_id,
                    name: a.name,
                    email: a.email,
                    plan_type: a.plan_type,
                    enabled: a.enabled,
                    credential_state: a.credential_state,
                    access_token_expires_at_ms: a.access_token_expires_at_ms,
                }
            }
        })
        .buffered(LIST_CONCURRENCY)
        .collect()
        .await;
    Ok(json!({"accounts": rows, "checked_at_ms": now}))
}

async fn read_usage(host: &HostClient, id: &str, days: u32) -> Result<Value, ApiError> {
    if !usage::RANGES.contains(&days) {
        return Err(ApiError::invalid("只能查询最近 7、14 或 30 天"));
    }
    let result = match Session::open(host, id).await {
        Ok(session) => usage::read(&session, days).await,
        Err(p) => Err(p),
    };
    let summary = match &result {
        Ok(u) => Summary::of(u),
        // 账号不存在或请求本身无效时不留记录
        Err(p) if matches!(p.code, "not_found" | "invalid_range") => {
            return Err(p.clone().into());
        }
        Err(p) => Summary::failed(days, p),
    };
    // 摘要写不进去不影响这次结果
    let _ = store::save_usage(host, id, &summary).await;
    match result {
        Ok(u) => Ok(json!({"usage": usage::to_value(&u), "summary": summary})),
        Err(p) => Err(p.into()),
    }
}

async fn read_subscription(host: &HostClient, id: &str) -> Result<Value, ApiError> {
    let account = host::account(host, id)
        .await
        .map_err(|e| chatgpt::host_problem(&e))?;
    if let Some(p) = chatgpt::blocker(&account, now_ms()) {
        return Err(p.into());
    }
    let mut sub = billing::subscription(host, id).await?;
    let existing = store::payment(host, id).await.ok().flatten();
    let payment = if existing
        .as_ref()
        .is_some_and(|p| p.needs_billing_sync(&sub))
    {
        match Session::open(host, id).await {
            Ok(session) => match billing::history_page(&session, "").await {
                Ok(mut hist) => {
                    billing::clear_stale_grace_if_paid(&mut sub, &hist.transactions);
                    hist.subscription = Some(sub.clone());
                    LastPayment::of(&hist).unwrap_or_else(|| LastPayment::from_subscription(&sub))
                }
                Err(_) => LastPayment::with_subscription(existing, &sub),
            },
            Err(_) => LastPayment::with_subscription(existing, &sub),
        }
    } else {
        LastPayment::with_subscription(existing, &sub)
    };
    let _ = store::save_payment(host, id, &payment).await;
    Ok(json!({"subscription": sub, "payment": payment}))
}

async fn read_billing(host: &HostClient, id: &str, cursor: &str) -> Result<Value, ApiError> {
    let session = Session::open(host, id).await?;
    let history = billing::history(&session, cursor).await?;
    let mut payment = None;
    if cursor.is_empty() {
        payment = LastPayment::of(&history);
        if history.problem.is_some() {
            if let Some(sub) = &history.subscription {
                let previous = store::payment(host, id).await.ok().flatten();
                payment = Some(LastPayment::with_subscription(previous, sub));
            }
        } else if history.subscription.is_none() {
            let previous = store::payment(host, id).await.ok().flatten();
            payment = match (payment, previous) {
                (Some(mut current), Some(previous)) => {
                    current.retain_subscription_from(previous);
                    Some(current)
                }
                (current, previous) => current.or(previous),
            };
        }
        if let Some(p) = &payment {
            let _ = store::save_payment(host, id, p).await;
        }
    }
    Ok(json!({"history": history, "payment": payment}))
}
