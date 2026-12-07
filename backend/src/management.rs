//! 管理页面与接口（只有 CPR 的管理员能打开，页面在 CPR 的隔离 iframe 里）

use std::collections::HashMap;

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
use crate::admin::{AccountProxyRecord, Admin};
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

pub fn registration() -> ManagementRegistration {
    let mut routes = vec![
        api::route("GET", "api/accounts"),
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
        return login::handle(&app.login, call).await;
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
            let result: Result<Value, ApiError> = async {
                let session = Session::open(host, id).await?;
                Ok(json!({"devices": devices::devices(&session).await?}))
            }
            .await;
            login::record_auth_failure(host, id, result.as_ref().err()).await;
            result
        }
        ("POST", "api/devices/sign-out") => {
            let req: SignOut = api::decode(call)?;
            let id = req.id.clone();
            let result = sign_out(host, req).await;
            login::record_auth_failure(host, &id, result.as_ref().err()).await;
            result
        }
        _ => Err(ApiError::new(404, "not_found", "没有这个接口")),
    }
}

/// 登出请求：`device`（一台）、`others: true`（CPR 会话以外的全部）或 `all: true`（全部，
/// 连 CPR 的会话）三选一
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignOut {
    id: String,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    others: bool,
    #[serde(default)]
    all: bool,
}

async fn sign_out(host: &HostClient, req: SignOut) -> Result<Value, ApiError> {
    let chosen = usize::from(req.device.is_some()) + usize::from(req.others) + usize::from(req.all);
    if chosen != 1 {
        return Err(ApiError::invalid("device、others、all 只能选一个"));
    }
    let session = Session::open(host, &req.id).await?;
    let partial = |done: usize, p: Problem| {
        let mut e = ApiError::from(p);
        if done > 0 {
            e.message = format!("已登出 {done} 台。{}", e.message);
        }
        e
    };
    if let Some(device) = req.device {
        devices::sign_out(&session, &device).await?;
        Ok(json!({"signed_out": 1}))
    } else if req.others {
        let done = devices::sign_out_others(&session)
            .await
            .map_err(|(n, p)| partial(n, p))?;
        Ok(json!({"signed_out": done}))
    } else {
        let out = devices::sign_out_all(&session)
            .await
            .map_err(|(o, p)| partial(o.signed_out, p))?;
        Ok(json!({"signed_out": out.signed_out, "cpr_voided": out.cpr_voided}))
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
}

async fn accounts(host: &HostClient, include_quota: bool) -> Result<Value, ApiError> {
    let now = now_ms();
    let admin = Admin::new(host);
    let (accounts_res, bindings_res, proxies_res) = futures::join!(
        host::openai_accounts(host),
        admin.openai_account_proxies(),
        host::proxies(host),
    );
    let list: Vec<AuthRuntimeAccount> = accounts_res?
        .into_iter()
        .filter(chatgpt::supported)
        .collect();
    let bindings = match bindings_res {
        Ok(map) => Some(map),
        Err(reason) => {
            host::log(
                host,
                "account_proxies_unread",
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
            let proxy = bindings
                .as_ref()
                .and_then(|map| map.get(&a.account_id))
                .map(|rec| resolve_account_proxy(rec, proxy_map.as_ref()));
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
    let session = Session::open(host, id).await?;
    let sub = billing::subscription(&session).await?;
    let existing = store::payment(host, id).await.ok().flatten();
    let payment = LastPayment::with_subscription(existing, &sub);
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
