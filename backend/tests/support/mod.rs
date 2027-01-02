#![allow(dead_code)]
//! 经公开 RPC 会话驱动插件，模拟宿主回调：账号、凭据、私有状态、额度观测和受管账号 HTTP

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;

use cpr_chatgpt_account_panel::{PLUGIN_ID, manifest, serve};
use gateway_plugin_sdk::{
    CallContext, ErrorCode, Frame, Handshake, Message, PROTOCOL_VERSION, PluginFault,
    ResolvedCallBudgets, Stage,
    call::host::{HttpRequest, HttpResponse},
    client::{read_frame, write_frame},
};
use serde_json::{Value, json};
use tokio::{
    io::{DuplexStream, ReadHalf, WriteHalf},
    task::JoinHandle,
};

pub type Reply = Result<(Value, Vec<u8>), PluginFault>;

pub const TOKEN: &str = "secret-access-token";

/// 账号 HTTP 的一次应答
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

pub fn ok(body: Value) -> HttpReply {
    HttpReply {
        status: 200,
        headers: vec![("content-type".into(), b"application/json".to_vec())],
        body: serde_json::to_vec(&body).unwrap(),
    }
}

pub fn status(status: u16, body: Value) -> HttpReply {
    HttpReply {
        status,
        headers: Vec::new(),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

/// 一次 `host.http.account` 或 `host.http.proxy` 收到的请求
#[allow(dead_code)]
pub struct SeenRequest {
    /// `host.http.account` 的账号；`host.http.proxy` 时为空
    pub account_id: String,
    /// `host.http.proxy` 的代理 ID；`host.http.account` 时为 `None`
    pub proxy_id: Option<String>,
    pub revision: u64,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body_len: usize,
    pub body: Vec<u8>,
}

#[allow(dead_code)]
impl SeenRequest {
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| String::from_utf8(v.clone()).unwrap())
    }

    pub fn path(&self) -> &str {
        self.url.trim_start_matches("https://chatgpt.com")
    }
}

#[derive(Default)]
#[allow(dead_code)]
pub struct FakeHost {
    pub state: HashMap<(String, String), (Value, u64)>,
    pub accounts: Vec<Value>,
    pub saved_credentials: HashMap<String, Value>,
    pub forbidden_secrets: Vec<String>,
    pub http: VecDeque<HttpReply>,
    pub seen_http: Vec<SeenRequest>,
    /// 模拟 `host.services.call("accounts.subscription")` 的返回序列（`{"Ok": Option<ProviderSubscription>}` 或 `{"Err": ServiceError}`）
    pub subscriptions: VecDeque<Value>,
    pub seen_subscriptions: Vec<(String, Option<String>)>,
    pub state_gets: Vec<(String, String)>,
    pub calls: Vec<String>,
    pub last_oauth_state: String,
    /// 假的 CPR 管理接口（经 `host.http.dispatch` 调宿主路由）
    pub cpr_account_proxies: HashMap<String, Option<String>>,
    /// 账号绑定的内联/脱敏代理地址（未显式设置且有 `cpr_account_proxies` 时默认为 `http://10.0.0.1:8080`）
    pub cpr_account_proxy_endpoints: HashMap<String, Option<String>>,
    pub cpr_admin_denied: bool,
    pub cpr_proxies_fail: bool,
    pub cpr_groups: Vec<Value>,
    pub cpr_account_groups: HashMap<String, Vec<String>>,
    pub cpr_batch_update_calls: Vec<Value>,
    pub cpr_batch_update_fail: bool,
    /// 代理池：(ID, 名称, 是否启用)
    pub cpr_proxies: Vec<(String, String, bool)>,
    pub cpr_admin_calls: Vec<String>,
    pub cpr_oauth_starts: Vec<Value>,
    pub cpr_oauth_completes: Vec<Value>,
    /// 若为 true，`POST /api/admin/accounts/refresh` 模拟 CPR 用 refresh_token 成功续期；默认 false 返回 400 触发降级重登
    pub cpr_refresh_succeeds: bool,
    pub cpr_refresh_calls: Vec<String>,
    /// 模拟 `GET /api/admin/accounts/devices` 的 `(HTTP 状态码, 信封)` 队列
    pub cpr_devices_replies: VecDeque<(u16, Value)>,
    /// 模拟 `POST /api/admin/accounts/devices/sign-out` 的 `(HTTP 状态码, 信封)` 队列
    pub cpr_device_sign_out_replies: VecDeque<(u16, Value)>,
    /// 记录每次 `POST /api/admin/accounts/devices/sign-out` 的请求正文
    pub cpr_device_sign_out_calls: Vec<Value>,
    pub cpr_next_plan_type: Option<String>,
    /// 若设置了期望的凭据 schema_version（如 CPR 3.65+ 的 2），`oauth/start` 复登会严格校验并在不匹配时返回 400
    pub cpr_expected_credential_schema: Option<u64>,
    /// 下一次 `host.http.proxy` 之前把这个代理停用（模拟核对之后、发请求之前被管理员停用）
    pub disable_proxy_before_http: Option<String>,
    cpr_pending_flows: HashMap<String, (Option<String>, String, Option<String>, String)>,
    streams: HashMap<String, Vec<u8>>,
    next_version: u64,
}

pub fn account(id: &str) -> Value {
    json!({
        "account_id": id, "provider_id": "openai", "credential_revision": 7,
        "name": format!("name-{id}"), "email": format!("{id}@example.com"),
        "upstream_user_id": null, "upstream_account_id": format!("chatgpt-{id}"),
        "plan_type": "plus", "authentication_kind": "oauth", "enabled": true,
        "credential_state": "ready", "has_refresh_token": true,
        "access_token_expires_at_ms": 4_102_444_800_000_i64, "next_refresh_at_ms": null,
    })
}

#[allow(dead_code)]
impl FakeHost {
    pub fn new(accounts: &[&str]) -> Self {
        let mut cpr_account_proxies = HashMap::new();
        let mut cpr_proxies = Vec::new();
        for &id in accounts {
            cpr_account_proxies.insert(id.to_owned(), Some(format!("proxy-{id}")));
            cpr_proxies.push((format!("proxy-{id}"), format!("代理 {id}"), true));
        }
        Self {
            accounts: accounts.iter().map(|id| account(id)).collect(),
            cpr_account_proxies,
            cpr_proxies,
            ..Self::default()
        }
    }

    pub fn get(&self, namespace: &str, key: &str) -> Option<&Value> {
        self.state
            .get(&(namespace.to_owned(), key.to_owned()))
            .map(|(v, _)| v)
    }

    fn check_no_leaks(&self, text: &str, target: &str) {
        assert!(!text.contains(TOKEN), "a credential reached {target}");
        for secret in &self.forbidden_secrets {
            assert!(
                !secret.is_empty() && !text.contains(secret),
                "secret {secret} reached {target}: {text}"
            );
        }
    }

    fn cpr_admin(&mut self, params: &Value, payload: &[u8]) -> (u16, Value) {
        let method = params["method"].as_str().unwrap().to_owned();
        let url = params["uri"].as_str().unwrap();
        assert!(
            url.starts_with("/api/admin/"),
            "admin dispatch must use a relative host path: {url}"
        );
        let path = url.split('?').next().unwrap().to_owned();
        self.cpr_admin_calls.push(format!("{method} {path}"));
        for h in params["headers"].as_array().unwrap() {
            let name = h["name"].as_str().unwrap();
            assert!(
                !name.eq_ignore_ascii_case("x-api-key")
                    && !name.eq_ignore_ascii_case("authorization"),
                "dispatch must not carry credentials: {name}"
            );
        }
        if self.cpr_admin_denied {
            return (
                403,
                json!({"code": 403, "message": "forbidden", "data": null}),
            );
        }
        let ok = |data: Value| (200, json!({"code": 200, "message": "ok", "data": data}));
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/admin/accounts") => {
                assert!(url.contains("provider=openai"));
                let q = url
                    .split_once('?')
                    .map(|(_, q)| cpr_chatgpt_account_panel::api::parse_query(q))
                    .unwrap_or_default();
                let page = q
                    .get("page")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .max(1);
                let page_size = q
                    .get("pageSize")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(200)
                    .max(1);
                let openai: Vec<&Value> = self
                    .accounts
                    .iter()
                    .filter(|a| a["provider_id"] == "openai")
                    .collect();
                let total_pages = openai.len().div_ceil(page_size);
                let start = (page - 1).saturating_mul(page_size);
                let items: Vec<Value> = openai
                    .into_iter()
                    .skip(start)
                    .take(page_size)
                    .map(|a| {
                        let id = a["account_id"].as_str().unwrap().to_owned();
                        let proxy = self.cpr_account_proxies.get(&id).cloned().unwrap_or(None);
                        let endpoint = match self.cpr_account_proxy_endpoints.get(&id) {
                            Some(ep) => ep.clone(),
                            None => proxy.as_ref().map(|_| "http://10.0.0.1:8080".to_owned()),
                        };
                        let groups: Vec<Value> = self
                            .cpr_account_groups
                            .get(&id)
                            .into_iter()
                            .flatten()
                            .map(|gid| {
                                self.cpr_groups
                                    .iter()
                                    .find(|g| g["id"] == gid.as_str())
                                    .cloned()
                                    .unwrap_or_else(|| {
                                        json!({
                                            "id": gid,
                                            "name": gid,
                                            "color": "#6B7280FF",
                                            "enabled": true,
                                        })
                                    })
                            })
                            .collect();
                        json!({
                            "id": id,
                            "name": a["name"],
                            "provider": "openai",
                            "outboundProxyId": proxy,
                            "outboundProxyEndpoint": endpoint,
                            "groups": groups,
                        })
                    })
                    .collect();
                ok(json!({"items": items, "page": {"totalPages": total_pages}}))
            }
            ("GET", "/api/admin/accounts/detail") => {
                let (_, q) = url.split_once('?').expect("detail needs accountId");
                let id = cpr_chatgpt_account_panel::api::parse_query(q)
                    .remove("accountId")
                    .expect("detail needs accountId");
                if !self.accounts.iter().any(|a| a["account_id"] == id.as_str()) {
                    return (
                        404,
                        json!({"code": 404, "message": "账号不存在", "data": null}),
                    );
                }
                let proxy = self.cpr_account_proxies.get(&id).cloned().unwrap_or(None);
                ok(json!({
                    "account": {
                        "id": id, "provider": "openai",
                        "outboundProxyId": proxy,
                        "outboundProxyEndpoint": proxy.as_ref().map(|_| "http://10.0.0.1:8080"),
                    },
                    "credentialConfiguration": null,
                }))
            }
            ("POST", "/api/admin/accounts/refresh") => {
                let body: Value = serde_json::from_slice(payload).unwrap();
                let id = body["accountId"]
                    .as_str()
                    .expect("refresh needs accountId")
                    .to_owned();
                self.cpr_refresh_calls.push(id.clone());
                if !self.cpr_refresh_succeeds {
                    return (
                        400,
                        json!({"code": 400, "message": "刷新令牌已过期，请重新授权", "data": null}),
                    );
                }
                let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a["account_id"] == id.as_str())
                else {
                    return (
                        404,
                        json!({"code": 404, "message": "账号不存在", "data": null}),
                    );
                };
                let next_rev = acct["credential_revision"].as_u64().unwrap_or(1) + 1;
                acct["credential_revision"] = json!(next_rev);
                acct["credential_state"] = json!("ready");
                acct["access_token_expires_at_ms"] = json!(4_102_444_800_000_i64);
                ok(json!({"accountId": id, "refreshed": true}))
            }
            ("POST", "/api/admin/accounts/oauth/start") => {
                let body: Value = serde_json::from_slice(payload).unwrap();
                self.cpr_oauth_starts.push(body.clone());
                assert_eq!(body["provider"], "openai");
                let name = body["name"].as_str().unwrap().to_owned();
                assert!(
                    !name.trim().is_empty(),
                    "oauth/start name must not be empty: {body}"
                );
                let target_account_id = body
                    .get("accountId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let proxy_id = if let Some(ref acct_id) = target_account_id {
                    if !self
                        .accounts
                        .iter()
                        .any(|a| a["account_id"] == acct_id.as_str())
                    {
                        return (
                            404,
                            json!({"code": 404, "message": "账号不存在", "data": null}),
                        );
                    }
                    if let Some(expected) = self.cpr_expected_credential_schema {
                        let actual = self
                            .saved_credentials
                            .get(acct_id)
                            .and_then(|v| v["material"]["schema_version"].as_u64())
                            .unwrap_or(1);
                        if actual != expected {
                            return (
                                400,
                                json!({"code": 400, "message": "授权返回的凭据无效", "data": null}),
                            );
                        }
                    }
                    self.cpr_account_proxies
                        .get(acct_id)
                        .cloned()
                        .unwrap_or(None)
                } else {
                    let proxy_id = body["outboundProxyId"]
                        .as_str()
                        .expect("explicit import egress");
                    (!proxy_id.is_empty()).then(|| proxy_id.to_owned())
                };
                let idx = self.cpr_oauth_starts.len();
                let flow_id = format!("flow_{idx}");
                let state = format!("cpr_oauth_state_{idx}");
                self.last_oauth_state.clone_from(&state);
                let inner = format!(
                    "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&code_challenge=ch_{idx}&code_challenge_method=S256&state={state}&scope=openid+profile+email+offline_access+api.connectors.read+api.connectors.invoke&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=Codex+Desktop"
                );
                let auth_url = format!(
                    "https://chatgpt.com/codex/desktop-auth?authorize_url={}&codex_streamlined_login=true&no_universal_links=1",
                    url_encode(&inner)
                );
                self.cpr_pending_flows
                    .insert(flow_id.clone(), (target_account_id, name, proxy_id, state));
                ok(json!({
                    "flowId": flow_id,
                    "authorizationUrl": auth_url,
                    "expiresAt": "2026-11-07T12:00:00Z",
                }))
            }
            ("POST", "/api/admin/accounts/oauth/complete") => {
                let body: Value = serde_json::from_slice(payload).unwrap();
                self.cpr_oauth_completes.push(body.clone());
                assert_eq!(body["provider"], "openai");
                let flow_id = body["flowId"].as_str().unwrap();
                let callback_url = body["callbackUrl"].as_str().unwrap();
                let (target_account_id, email, proxy_id, expected_state) = self
                    .cpr_pending_flows
                    .remove(flow_id)
                    .expect("unknown or already completed flowId");
                assert!(
                    callback_url.contains(&format!("state={expected_state}")),
                    "callbackUrl {callback_url} did not contain expected state {expected_state}"
                );
                assert!(
                    callback_url.contains("code="),
                    "callbackUrl {callback_url} did not contain code"
                );
                if let Some(id) = target_account_id {
                    let plan_type = self.cpr_next_plan_type.clone();
                    let acct = self
                        .accounts
                        .iter_mut()
                        .find(|a| a["account_id"] == id.as_str())
                        .expect("reauthorized account missing");
                    let next_rev = acct["credential_revision"].as_u64().unwrap() + 1;
                    acct["credential_revision"] = json!(next_rev);
                    acct["credential_state"] = json!("ready");
                    acct["has_refresh_token"] = json!(true);
                    acct["access_token_expires_at_ms"] = json!(4_102_444_800_000_i64);
                    if let Some(ref p) = plan_type {
                        acct["plan_type"] = json!(p);
                    }
                    let acct_snap = acct.clone();
                    let existing_creds = self.saved_credentials.get(&id).cloned().unwrap_or_else(|| {
                        json!({
                            "name": acct_snap["name"],
                            "authentication_kind": "oauth",
                            "material": {
                                "schema_version": 1,
                                "installation_id": "11111111-1111-4111-8111-111111111111",
                                "access_token": TOKEN,
                                "refresh_token": "secret-refresh-token",
                            },
                            "email": acct_snap["email"],
                            "upstream_user_id": acct_snap["upstream_user_id"],
                            "upstream_account_id": acct_snap["upstream_account_id"],
                            "plan_type": acct_snap["plan_type"],
                            "has_refresh_token": true,
                            "access_token_expires_at_ms": acct_snap["access_token_expires_at_ms"],
                            "next_refresh_at_ms": null,
                        })
                    });
                    let mut updated = existing_creds;
                    updated["material"]["schema_version"] =
                        json!(self.cpr_expected_credential_schema.unwrap_or(1));
                    updated["material"]["access_token"] =
                        json!(format!("cpr-oauth-access-{id}-{next_rev}"));
                    updated["material"]["refresh_token"] =
                        json!(format!("cpr-oauth-refresh-{id}-{next_rev}"));
                    updated["material"]["id_token"] =
                        json!(format!("cpr-oauth-id-{id}-{next_rev}"));
                    updated["material"]["oauth_scope"] = json!(
                        "openid profile email offline_access api.connectors.read api.connectors.invoke"
                    );
                    updated["material"]["oauth_client_id"] = json!("app_EMoamEEZ73f0CkXaXp7hrann");
                    updated["has_refresh_token"] = json!(true);
                    updated["access_token_expires_at_ms"] = json!(4_102_444_800_000_i64);
                    self.saved_credentials.insert(id.clone(), updated);
                    return ok(json!({ "accountId": id }));
                }
                let id = format!("acct_created_{}", self.accounts.len() + 1);
                let plan_type = self
                    .cpr_next_plan_type
                    .clone()
                    .unwrap_or_else(|| "team".to_owned());
                self.accounts.push(json!({
                    "account_id": id,
                    "provider_id": "openai",
                    "credential_revision": 1,
                    "name": email,
                    "email": email,
                    "upstream_user_id": "user-imported",
                    "upstream_account_id": format!("chatgpt-{id}"),
                    "plan_type": plan_type,
                    "authentication_kind": "oauth",
                    "enabled": true,
                    "credential_state": "ready",
                    "has_refresh_token": true,
                    "access_token_expires_at_ms": 4_102_444_800_000_i64,
                    "next_refresh_at_ms": null,
                }));
                self.cpr_account_proxies.insert(id.clone(), proxy_id);
                ok(json!({ "accountId": id }))
            }
            ("GET", "/api/admin/account-groups/options") => {
                ok(json!({"items": self.cpr_groups, "page": {"totalPages": 1}}))
            }
            ("GET", "/api/admin/accounts/devices") => {
                let (_, q) = url.split_once('?').expect("devices needs accountId");
                let id = cpr_chatgpt_account_panel::api::parse_query(q)
                    .remove("accountId")
                    .expect("devices needs accountId");
                assert!(!id.is_empty(), "devices accountId must not be empty");
                self.cpr_devices_replies
                    .pop_front()
                    .expect("unscripted GET /api/admin/accounts/devices")
            }
            ("POST", "/api/admin/accounts/devices/sign-out") => {
                let body: Value = serde_json::from_slice(payload).unwrap();
                self.cpr_device_sign_out_calls.push(body);
                self.cpr_device_sign_out_replies
                    .pop_front()
                    .expect("unscripted POST /api/admin/accounts/devices/sign-out")
            }
            ("POST", "/api/admin/accounts/batch-update") => {
                let body: Value = serde_json::from_slice(payload).unwrap();
                let keys: std::collections::BTreeSet<&str> = body
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                let allowed = std::collections::BTreeSet::from([
                    "accountIds",
                    "outboundProxyId",
                    "enabled",
                    "groupIds",
                ]);
                assert!(
                    keys.is_subset(&allowed) && keys.contains("accountIds") && keys.len() >= 2,
                    "unexpected batch-update keys: {body}"
                );
                self.cpr_batch_update_calls.push(body.clone());
                if self.cpr_batch_update_fail {
                    return (
                        500,
                        json!({"code": 500, "message": "batch update failed", "data": null}),
                    );
                }
                let account_ids: Vec<String> = body["accountIds"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| id.as_str().unwrap().to_owned())
                    .collect();
                if let Some(groups_val) = body.get("groupIds") {
                    let groups: Vec<String> = groups_val
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|g| g.as_str().unwrap().to_owned())
                        .collect();
                    if groups
                        .iter()
                        .any(|g| !self.cpr_groups.iter().any(|item| item["id"] == g.as_str()))
                    {
                        return (
                            404,
                            json!({"code": 404, "message": "account group not found", "data": null}),
                        );
                    }
                    for id in &account_ids {
                        self.cpr_account_groups.insert(id.clone(), groups.clone());
                    }
                }
                if let Some(proxy_val) = body.get("outboundProxyId") {
                    let raw = proxy_val.as_str().unwrap();
                    let next_proxy = if raw.is_empty() {
                        None
                    } else {
                        if !self.cpr_proxies.iter().any(|(pid, _, _)| pid == raw) {
                            return (
                                404,
                                json!({"code": 404, "message": "proxy not found", "data": null}),
                            );
                        }
                        Some(raw.to_owned())
                    };
                    for id in &account_ids {
                        self.cpr_account_proxies
                            .insert(id.clone(), next_proxy.clone());
                        if next_proxy.is_none() {
                            self.cpr_account_proxy_endpoints.insert(id.clone(), None);
                        } else {
                            self.cpr_account_proxy_endpoints.remove(id);
                        }
                    }
                }
                if let Some(enabled_val) = body.get("enabled") {
                    let enabled = enabled_val.as_bool().unwrap();
                    for id in &account_ids {
                        if let Some(acct) = self
                            .accounts
                            .iter_mut()
                            .find(|a| a["account_id"] == id.as_str())
                        {
                            acct["enabled"] = json!(enabled);
                        }
                    }
                }
                ok(json!({"accountIds": body["accountIds"], "configRevision": 2}))
            }
            _ => panic!("plugin called an unexpected CPR admin route: {method} {path}"),
        }
    }

    fn find(&self, payload: &[u8]) -> Result<Value, PluginFault> {
        let id = serde_json::from_slice::<Value>(payload).unwrap()["account_id"]
            .as_str()
            .unwrap()
            .to_owned();
        self.accounts
            .iter()
            .find(|a| a["account_id"] == id.as_str())
            .cloned()
            .ok_or_else(|| PluginFault::new(ErrorCode::Rejected, "not found"))
    }

    fn serve_http(
        &mut self,
        params: &Value,
        payload: &[u8],
        account_id: String,
        revision: u64,
        proxy_id: Option<String>,
    ) -> Reply {
        let mut reply = self
            .http
            .pop_front()
            .expect("unscripted account HTTP request");
        let url = params["request"]["url"].as_str().unwrap().to_owned();
        if let Some((_, q)) = url.split_once('?') {
            let parsed = cpr_chatgpt_account_panel::api::parse_query(q);
            if let Some(st) = parsed.get("state") {
                self.last_oauth_state.clone_from(st);
            }
        }
        if !self.last_oauth_state.is_empty() {
            for (_, v) in &mut reply.headers {
                if let Ok(s) = std::str::from_utf8(v)
                    && s.contains("__OAUTH_STATE__")
                {
                    *v = s
                        .replace("__OAUTH_STATE__", &self.last_oauth_state)
                        .into_bytes();
                }
            }
            if let Ok(s) = std::str::from_utf8(&reply.body)
                && s.contains("__OAUTH_STATE__")
            {
                reply.body = s
                    .replace("__OAUTH_STATE__", &self.last_oauth_state)
                    .into_bytes();
            }
        }
        let request: HttpRequest = serde_json::from_value(params["request"].clone()).unwrap();
        self.seen_http.push(SeenRequest {
            account_id,
            proxy_id,
            revision,
            method: request.method,
            url: request.url,
            headers: request.headers,
            body_len: payload.len(),
            body: payload.to_vec(),
        });
        let id = format!("stream-{}", self.seen_http.len());
        self.streams.insert(id.clone(), reply.body);
        Ok((
            serde_json::to_value(HttpResponse {
                status: reply.status,
                http_version: "HTTP/2.0".into(),
                headers: reply.headers,
                stream: Some(id),
                trailers: Vec::new(),
            })
            .unwrap(),
            Vec::new(),
        ))
    }

    pub fn handle(&mut self, method: &str, params: &Value, payload: &[u8]) -> Reply {
        self.calls.push(method.to_owned());
        match method {
            "host.auth.list" => {
                let req: Value = serde_json::from_slice(payload).unwrap();
                assert_eq!(req["provider_id"], "openai");
                let body = json!({"accounts": self.accounts, "next_cursor": null});
                Ok((json!({}), serde_json::to_vec(&body).unwrap()))
            }
            "host.auth.get_runtime" => {
                let a = self.find(payload)?;
                Ok((json!({}), serde_json::to_vec(&a).unwrap()))
            }
            "host.auth.get" => {
                let a = self.find(payload)?;
                let id = a["account_id"].as_str().unwrap();
                let facts = self.saved_credentials.get(id).cloned().unwrap_or_else(|| {
                    json!({
                        "name": a["name"], "authentication_kind": "oauth",
                        "material": {
                            "schema_version": 1,
                            "installation_id": "11111111-1111-4111-8111-111111111111",
                            "access_token": TOKEN,
                            "refresh_token": "secret-refresh-token"
                        },
                        "email": a["email"], "upstream_user_id": null, "upstream_account_id": a["upstream_account_id"],
                        "plan_type": a["plan_type"], "has_refresh_token": true,
                        "access_token_expires_at_ms": a["access_token_expires_at_ms"], "next_refresh_at_ms": null,
                    })
                });
                let body = json!({
                    "account_id": a["account_id"], "provider_id": "openai", "credential_revision": a["credential_revision"],
                    "facts": facts,
                });
                Ok((json!({}), serde_json::to_vec(&body).unwrap()))
            }
            "host.auth.save" => {
                use gateway_plugin_sdk::call::host::AuthSaveRequest;
                let req: AuthSaveRequest = serde_json::from_slice(payload).unwrap();
                match req {
                    AuthSaveRequest::Replace {
                        account_id: id,
                        credential_revision: expected_rev,
                        facts,
                    } => {
                        let facts_val = serde_json::to_value(&facts).unwrap();
                        let acct = self
                            .accounts
                            .iter_mut()
                            .find(|a| a["account_id"] == id.as_str())
                            .ok_or_else(|| PluginFault::new(ErrorCode::Rejected, "not found"))?;
                        if acct["credential_revision"].as_u64().unwrap() != expected_rev {
                            return Err(PluginFault::new(ErrorCode::Conflict, "revision conflict"));
                        }
                        let new_rev = expected_rev + 1;
                        acct["credential_revision"] = json!(new_rev);
                        acct["name"] = facts_val["name"].clone();
                        acct["email"] = facts_val["email"].clone();
                        acct["upstream_user_id"] = facts_val["upstream_user_id"].clone();
                        acct["upstream_account_id"] = facts_val["upstream_account_id"].clone();
                        acct["plan_type"] = facts_val["plan_type"].clone();
                        acct["has_refresh_token"] = facts_val["has_refresh_token"].clone();
                        acct["access_token_expires_at_ms"] =
                            facts_val["access_token_expires_at_ms"].clone();
                        acct["credential_state"] = json!("ready");
                        self.saved_credentials.insert(id.clone(), facts_val);
                        let out = json!({"account_id": id, "credential_revision": new_rev});
                        Ok((json!({}), serde_json::to_vec(&out).unwrap()))
                    }
                    AuthSaveRequest::Create { .. } => {
                        panic!(
                            "host.auth.save Create should not be called; use CPR Admin oauth/start + oauth/complete instead"
                        );
                    }
                }
            }
            "host.data.quota.get" => {
                let a = self.find(payload)?;
                let body = json!({
                    "schema_version": 1, "account_id": a["account_id"], "observed_at_ms": 1_800_000_000_000_i64,
                    "windows": [
                        {"key": "weekly", "window_seconds": 604_800, "used_percent": 42.5, "reset_at_ms": 1_800_100_000_000_i64},
                        {"key": "five_hour", "window_seconds": 18_000, "used_percent": null, "reset_at_ms": null},
                    ],
                });
                Ok((json!({}), serde_json::to_vec(&body).unwrap()))
            }
            "host.state.get" => {
                let key = (
                    params["namespace"].as_str().unwrap().to_owned(),
                    params["key"].as_str().unwrap().to_owned(),
                );
                self.state_gets.push(key.clone());
                let record = self
                    .state
                    .get(&key)
                    .map(|(v, ver)| json!({"value": v, "version": ver, "schema_version": 1}));
                Ok((json!({"record": record}), Vec::new()))
            }
            "host.state.put" => {
                let key = (
                    params["namespace"].as_str().unwrap().to_owned(),
                    params["key"].as_str().unwrap().to_owned(),
                );
                let manifest = manifest().unwrap();
                let declared = manifest
                    .state
                    .iter()
                    .find(|s| s.namespace == key.0)
                    .unwrap_or_else(|| panic!("undeclared namespace {}", key.0));
                let expected = params["expected_version"].as_u64();
                let current = self.state.get(&key).map(|(_, v)| *v);
                if current != expected {
                    return Err(PluginFault::new(ErrorCode::Conflict, "version"));
                }
                let text = serde_json::to_string(&params["value"]).unwrap();
                assert!(
                    text.len() <= declared.maximum_value_bytes as usize,
                    "{} {} is {} bytes",
                    key.0,
                    key.1,
                    text.len()
                );
                // 对 usage、payments 两个命名空间保留“访问令牌不能进来”的断言；
                // 对 login 命名空间放开登录凭据（但仍不允许访问令牌进入）
                assert!(!text.contains(TOKEN), "a credential reached private state");
                if key.0 != "login" {
                    self.check_no_leaks(&text, "private state");
                }
                self.next_version += 1;
                self.state
                    .insert(key, (params["value"].clone(), self.next_version));
                Ok((json!({"version": self.next_version}), Vec::new()))
            }
            "host.state.delete" => {
                let key = (
                    params["namespace"].as_str().unwrap().to_owned(),
                    params["key"].as_str().unwrap().to_owned(),
                );
                let expected = params["expected_version"].as_u64().unwrap();
                match self.state.get(&key) {
                    Some((_, ver)) if *ver != expected => {
                        return Err(PluginFault::new(ErrorCode::Conflict, "version"));
                    }
                    None => return Ok((json!({"deleted": false}), Vec::new())),
                    _ => {}
                }
                let deleted = self.state.remove(&key).is_some();
                Ok((json!({"deleted": deleted}), Vec::new()))
            }
            "host.services.call" => match params["operation"].as_str().unwrap_or_default() {
                "settings.preview_client_profile" => {
                    assert_eq!(
                        params,
                        &json!({"operation":"settings.preview_client_profile","input":["openai",null]})
                    );
                    let profile = json!({
                        "userAgent":"codex_cli_rs/0.156.1 (Ubuntu 24.4.0; x86_64) xterm-256color",
                        "originator":"codex_cli_rs", "codexVersion":"0.156.1", "source":"global"
                    });
                    Ok((json!({"Ok":profile}), Vec::new()))
                }
                "accounts.subscription" => {
                    let input = params["input"]
                        .as_array()
                        .expect("subscription tuple input");
                    assert_eq!(input.len(), 2, "unexpected subscription input: {params}");
                    let account_id = input[0].as_str().expect("account_id string").to_owned();
                    let expected_proxy_id = input[1].as_str().map(str::to_owned);
                    self.seen_subscriptions
                        .push((account_id, expected_proxy_id));
                    let reply = self
                        .subscriptions
                        .pop_front()
                        .expect("unscripted accounts.subscription service call");
                    Ok((reply, Vec::new()))
                }
                other => panic!("unexpected host.services.call operation: {other} ({params})"),
            },
            "host.http.dispatch" => {
                let body = match params["body"]["kind"].as_str().unwrap() {
                    "bytes" => payload.to_vec(),
                    "empty" => Vec::new(),
                    other => panic!("unexpected dispatch body kind {other}"),
                };
                let (status, reply) = self.cpr_admin(params, &body);
                let id = format!("cpr-body-{}", self.cpr_admin_calls.len());
                self.streams
                    .insert(id.clone(), serde_json::to_vec(&reply).unwrap());
                Ok((
                    json!({
                        "status": status, "version": "HTTP/1.1", "headers": [],
                        "body": {"kind": "handle", "handle": id},
                        "response": null, "session": false,
                    }),
                    Vec::new(),
                ))
            }
            "host.http.body_read" => {
                let id = params["handle"].as_str().unwrap();
                let buf = self.streams.get_mut(id).expect("unknown body handle");
                if buf.is_empty() {
                    self.streams.remove(id);
                    return Ok((json!({"eof": true, "trailers": null}), Vec::new()));
                }
                let n = buf.len().min(40);
                let chunk: Vec<u8> = buf.drain(..n).collect();
                Ok((json!({"eof": false, "trailers": null}), chunk))
            }
            "host.http.body_close" => {
                self.streams.remove(params["handle"].as_str().unwrap());
                Ok((json!({}), Vec::new()))
            }
            "host.proxies.list" => {
                assert_eq!(params, &json!({}));
                if self.cpr_proxies_fail {
                    return Err(PluginFault::new(ErrorCode::Upstream, "proxies unavailable"));
                }
                let req: Value = serde_json::from_slice(payload).unwrap();
                assert!(req["page"].as_u64().unwrap() >= 1);
                let size = req["page_size"].as_u64().unwrap();
                assert!((1..=200).contains(&size));
                let items: Vec<Value> = self
                    .cpr_proxies
                    .iter()
                    .map(|(id, name, enabled)| json!({"id": id, "name": name, "enabled": enabled}))
                    .collect();
                let body = json!({
                    "items": items, "total": self.cpr_proxies.len(),
                    "page": req["page"], "page_size": size,
                });
                Ok((json!({}), serde_json::to_vec(&body).unwrap()))
            }
            "host.http.proxy" => {
                let proxy_id = params["proxy_id"].as_str().unwrap().to_owned();
                if let Some(id) = self.disable_proxy_before_http.take()
                    && let Some(p) = self.cpr_proxies.iter_mut().find(|p| p.0 == id)
                {
                    p.2 = false;
                }
                // 和宿主一样：不存在是 Rejected，停用是 InvalidInput，都不发出请求
                match self.cpr_proxies.iter().find(|(id, _, _)| *id == proxy_id) {
                    None => return Err(PluginFault::new(ErrorCode::Rejected, "代理不存在")),
                    Some((_, _, false)) => {
                        return Err(PluginFault::new(ErrorCode::InvalidInput, "代理已禁用"));
                    }
                    Some(_) => {}
                }
                self.serve_http(params, payload, String::new(), 0, Some(proxy_id))
            }
            "host.http.do_stream" => {
                self.serve_http(&json!({"request": params}), payload, String::new(), 0, None)
            }
            "host.http.account" => {
                let account_id = params["account_id"].as_str().unwrap().to_owned();
                let revision = params["credential_revision"].as_u64().unwrap();
                self.serve_http(params, payload, account_id, revision, None)
            }
            "host.http.stream_read" => {
                let id = params["stream"].as_str().unwrap();
                let max = usize::try_from(params["maximum_bytes"].as_u64().unwrap()).unwrap();
                let buf = self.streams.get_mut(id).expect("unknown stream");
                if buf.is_empty() {
                    return Ok((json!({"eof": true}), Vec::new()));
                }
                // 小块交付，确认跨块拼接
                let n = buf.len().min(max).min(40);
                let chunk: Vec<u8> = buf.drain(..n).collect();
                Ok((json!({"eof": false}), chunk))
            }
            "host.http.stream_close" => {
                self.streams.remove(params["stream"].as_str().unwrap());
                Ok((json!({}), Vec::new()))
            }
            "host.groups.ensure" => {
                let req: Value = serde_json::from_slice(payload).unwrap();
                let key = req["resource_key"].as_str().unwrap().to_owned();
                let name = req["name"].as_str().unwrap().to_owned();
                let color = req["color"].as_str().unwrap().to_owned();
                let hex: String = key.bytes().map(|b| format!("{b:02x}")).collect();
                let gid = format!("grp_{hex:0<32}");
                let gid = gid[..36].to_owned();
                if !self.cpr_groups.iter().any(|g| g["id"] == gid) {
                    self.cpr_groups.push(json!({
                        "id": gid,
                        "name": name,
                        "color": color,
                        "enabled": true,
                    }));
                }
                Ok((
                    json!({}),
                    serde_json::to_vec(&json!({"id": gid, "name": name, "enabled": true})).unwrap(),
                ))
            }
            "host.log" => {
                self.check_no_leaks(&params.to_string(), "log");
                Ok((json!({"recorded": true}), Vec::new()))
            }
            _ => panic!("unexpected host callback {method}"),
        }
    }
}

pub struct Peer {
    reader: ReadHalf<DuplexStream>,
    writer: WriteHalf<DuplexStream>,
    task: JoinHandle<()>,
    next_id: u64,
    budgets: ResolvedCallBudgets,
    callbacks: BTreeMap<u64, u64>,
}

impl Peer {
    pub async fn start(configuration: Value) -> Self {
        let (host, transport) = tokio::io::duplex(4 * 1024 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let task = tokio::spawn(async move {
            serve(reader, writer).await.unwrap();
        });
        let (reader, writer) = tokio::io::split(host);
        let mut peer = Self {
            reader,
            writer,
            task,
            next_id: 0,
            budgets: ResolvedCallBudgets::resolve(&Default::default()).unwrap(),
            callbacks: BTreeMap::new(),
        };
        peer.send(Frame::control(Message::Hello {
            handshake: Handshake {
                protocol_version: PROTOCOL_VERSION,
                artifact_sha256: "a".repeat(64),
                plugin_id: PLUGIN_ID.to_owned(),
                instance_id: "test-instance".to_owned(),
                generation: 1,
                incarnation: "test-session".to_owned(),
                configuration,
                contributes: manifest().unwrap().contributes,
            },
        }))
        .await;
        let Message::Ready { call_budgets, .. } = peer.receive().await.message else {
            panic!("handshake did not complete");
        };
        peer.budgets = ResolvedCallBudgets::resolve(&call_budgets).unwrap();
        peer
    }

    pub async fn call(
        &mut self,
        method: &str,
        stage: Stage,
        params: Value,
        payload: Vec<u8>,
        host: &mut FakeHost,
    ) -> Frame {
        self.next_id += 1;
        let id = self.next_id * 2 - 1;
        let budget = self.budgets.budget(stage);
        assert!(
            budget <= Duration::from_secs(120),
            "CPR HTTP rejects request limits above 120s: {budget:?}"
        );
        self.send(Frame {
            message: Message::Call {
                id,
                method: method.to_owned(),
                context: CallContext {
                    request: None,
                    call_id: id,
                    instance_id: "test-instance".to_owned(),
                    generation: 1,
                    incarnation: "test-session".to_owned(),
                    stage,
                    timeout_ms: u64::try_from(self.budgets.budget(stage).as_millis()).unwrap(),
                    resource_stream: false,
                    resource_scope_id: "test-scope".to_owned(),
                    request_id: None,
                    attempt_id: None,
                    account_id: None,
                    credential_revision: None,
                },
                params,
            },
            payload,
        })
        .await;
        loop {
            let frame = self.receive().await;
            match frame.message {
                Message::Callback {
                    id: callback_id,
                    parent_id,
                    method,
                    params,
                } => {
                    assert_eq!(parent_id, id);
                    let response = match host.handle(&method, &params, &frame.payload) {
                        Ok((result, payload)) => Frame {
                            message: Message::Result {
                                id: callback_id,
                                result,
                            },
                            payload,
                        },
                        Err(error) => Frame::control(Message::Error {
                            id: callback_id,
                            error,
                        }),
                    };
                    self.send(response).await;
                }
                Message::Result { id: reply_id, .. } | Message::Error { id: reply_id, .. } => {
                    assert_eq!(reply_id, id);
                    return frame;
                }
                _ => panic!("unexpected plugin message: {frame:?}"),
            }
        }
    }

    /// 管理接口；返回状态码和 JSON 正文
    pub async fn api(
        &mut self,
        method: &str,
        path: &str,
        query: &str,
        data: Option<Value>,
        host: &mut FakeHost,
    ) -> (u64, Value) {
        let params = json!({
            "method": method, "path": path, "query": query,
            "content_type": data.as_ref().map(|_| "application/json"),
        });
        let payload = data.map_or_else(Vec::new, |v| serde_json::to_vec(&v).unwrap());
        let frame = self
            .call(
                "management.handle",
                Stage::Management,
                params,
                payload,
                host,
            )
            .await;
        let Message::Result { result, .. } = &frame.message else {
            panic!("management call failed: {frame:?}");
        };
        (
            result["status"].as_u64().unwrap(),
            serde_json::from_slice(&frame.payload).unwrap(),
        )
    }

    pub async fn reconcile(&mut self, host: &mut FakeHost) -> Frame {
        self.call(
            "plugin.reconcile",
            Stage::Maintenance,
            json!({}),
            Vec::new(),
            host,
        )
        .await
    }

    async fn send(&mut self, frame: Frame) {
        write_frame(&mut self.writer, &frame).await.unwrap();
    }

    async fn receive(&mut self) -> Frame {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut self.reader))
                .await
                .expect("plugin timed out")
                .unwrap();
            match frame.message {
                Message::Suspend { .. } => {}
                Message::Resume { id, epoch } => {
                    self.send(Frame::control(Message::Resumed { id, epoch }))
                        .await;
                }
                Message::CallbackConsumed { id, parent_id } => {
                    assert_eq!(self.callbacks.remove(&id), Some(parent_id));
                }
                Message::Callback { id, parent_id, .. } => {
                    assert!(self.callbacks.insert(id, parent_id).is_none());
                    return frame;
                }
                _ => return frame,
            }
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
