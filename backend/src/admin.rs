//! CPR 管理接口：读账号绑定的代理，调 `oauth/start` 和 `oauth/complete` 导入新账号
//!
//! 插件 SDK 的 `host.auth.save` 不能给新建账号绑定出站代理，新账号要经 CPR 管理接口的
//! `oauth/start`（带 `outboundProxyId`）+ `oauth/complete` 让 CPR 自己用那个代理换码建号。
//!
//! 管理接口经 `host.http.dispatch` 发给宿主自己的路由：只传相对路径，宿主给子请求注入插件身份，
//! 不需要管理 API Key，也不出本机网络。

use std::{collections::HashMap, fmt};

use gateway_plugin_sdk::{
    call::middleware::{MiddlewareHeader, http::Version},
    client::{HostClient, HttpBody, HttpFrame, HttpRequest},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::chatgpt::encode;

const MAX_BODY: usize = 8 * 1024 * 1024;
const TIMEOUT_MS: u64 = 20_000;
const PAGE_SIZE: u32 = 200;
const MAX_PAGES: u32 = 100;
/// 宿主 batch-update 单次上限是 1000，留余量
const BATCH_UPDATE_CHUNK: usize = 500;

const ACCOUNTS: &str = "/api/admin/accounts";
const ACCOUNT_DETAIL: &str = "/api/admin/accounts/detail";
const ACCOUNT_REFRESH: &str = "/api/admin/accounts/refresh";
const ACCOUNT_DEVICES: &str = "/api/admin/accounts/devices";
const ACCOUNT_DEVICES_SIGN_OUT: &str = "/api/admin/accounts/devices/sign-out";
const GROUPS: &str = "/api/admin/account-groups/options";
const BATCH_UPDATE: &str = "/api/admin/accounts/batch-update";
const OAUTH_START: &str = "/api/admin/accounts/oauth/start";
const OAUTH_COMPLETE: &str = "/api/admin/accounts/oauth/complete";

/// 账号所属的 CPR 分组引用（来自管理接口）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountGroupRef {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

const fn default_true() -> bool {
    true
}

/// 账号绑定的代理事实（来自 CPR 管理接口）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountProxyRecord {
    pub proxy_id: Option<String>,
    pub endpoint: Option<String>,
}

/// 账号在 CPR 管理接口中的代理绑定、分组与权重元数据
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountAdminMeta {
    pub proxy: AccountProxyRecord,
    pub groups: Vec<AccountGroupRef>,
    pub weight: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountListItem {
    id: String,
    #[serde(default)]
    outbound_proxy_id: Option<String>,
    #[serde(default)]
    outbound_proxy_endpoint: Option<String>,
    #[serde(default)]
    groups: Vec<AccountGroupRef>,
    #[serde(default)]
    weight: Option<u16>,
}

impl AccountListItem {
    fn into_meta(self) -> AccountAdminMeta {
        let proxy_id = self
            .outbound_proxy_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let endpoint = self
            .outbound_proxy_endpoint
            .as_deref()
            .and_then(sanitize_endpoint);
        let mut seen_groups = std::collections::BTreeSet::new();
        let groups = self
            .groups
            .into_iter()
            .filter_map(|g| {
                let id = g.id.trim().to_owned();
                if id.is_empty() || !seen_groups.insert(id.clone()) {
                    return None;
                }
                Some(AccountGroupRef {
                    id,
                    name: g.name.trim().to_owned(),
                    color: g.color.trim().to_owned(),
                    enabled: g.enabled,
                })
            })
            .collect();
        AccountAdminMeta {
            proxy: AccountProxyRecord { proxy_id, endpoint },
            groups,
            weight: self.weight,
        }
    }
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    items: Vec<T>,
    #[serde(default)]
    page: PageMeta,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PageMeta {
    #[serde(default)]
    total_pages: u32,
}

fn sanitize_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(scheme_pos) = trimmed.find("://") {
        let scheme_end = scheme_pos + 3;
        let after_scheme = &trimmed[scheme_end..];
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .map_or(trimmed.len(), |i| scheme_end + i);
        let authority = &trimmed[scheme_end..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            let host_part = &authority[at_pos + 1..];
            if host_part.is_empty() {
                return None;
            }
            let rest = &trimmed[authority_end..];
            return Some(format!("{}{}{}", &trimmed[..scheme_end], host_part, rest));
        }
    }
    Some(trimmed.to_owned())
}

/// 账号绑定的已保存代理（`outboundProxyId`）；代理停用时仍保留 ID，没绑或用的是内联代理地址时为空
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountBinding {
    #[serde(default)]
    outbound_proxy_id: Option<String>,
}

impl AccountBinding {
    fn proxy_id(self) -> Option<String> {
        self.outbound_proxy_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
}

#[derive(Deserialize)]
struct AccountDetail {
    account: AccountBinding,
}

/// `POST /api/admin/accounts/oauth/start` 的响应数据
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthStartData {
    pub flow_id: String,
    pub authorization_url: String,
}

/// `POST /api/admin/accounts/oauth/complete` 的响应数据
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthCompleteData {
    pub account_id: String,
}

/// `GET /api/admin/accounts/devices` 中的单台设备
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDeviceData {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub current: bool,
    #[serde(default)]
    pub credential_session: bool,
    #[serde(default)]
    pub trusted: bool,
    #[serde(default)]
    pub can_sign_out: bool,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub signed_in_at: Option<String>,
}

/// `GET /api/admin/accounts/devices` 的响应数据
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDevicesData {
    pub version: String,
    #[serde(default)]
    pub devices: Vec<AccountDeviceData>,
    #[serde(default)]
    pub checked_at: Option<String>,
}

/// `POST /api/admin/accounts/devices/sign-out` 的问题详情
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceSignOutProblemData {
    pub code: String,
    pub message: String,
}

/// `POST /api/admin/accounts/devices/sign-out` 的响应数据
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSignOutData {
    #[serde(default)]
    pub completed: usize,
    #[serde(default)]
    pub all_requested: bool,
    #[serde(default)]
    pub problem: Option<DeviceSignOutProblemData>,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    code: Value,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Value,
}

fn one_line(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

/// CPR 管理接口调用失败，保留宿主返回的 HTTP 状态码以便区分 4xx 与网关故障
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminError {
    pub status: Option<u16>,
    pub message: String,
}

impl AdminError {
    #[must_use]
    pub const fn new(status: Option<u16>, message: String) -> Self {
        Self { status, message }
    }

    /// 映射到可安全透传过反代/Cloudflare 的 HTTP 状态码，避免把业务拒绝或管理失败包成 502
    #[must_use]
    pub const fn plugin_status(&self) -> u16 {
        match self.status {
            Some(s @ (400 | 404 | 409 | 422 | 429)) => s,
            _ => 424,
        }
    }
}

impl fmt::Display for AdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub struct Admin<'a> {
    host: &'a HostClient,
}

impl<'a> Admin<'a> {
    #[must_use]
    pub const fn new(host: &'a HostClient) -> Self {
        Self { host }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: Option<Value>,
    ) -> Result<T, String> {
        self.call_detailed(method, path, query, body)
            .await
            .map_err(|e| e.message)
    }

    async fn call_detailed<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: Option<Value>,
    ) -> Result<T, AdminError> {
        let mut headers = vec![MiddlewareHeader {
            name: "accept".to_owned(),
            value: b"application/json".to_vec(),
        }];
        let body = match body {
            Some(body) => {
                headers.push(MiddlewareHeader {
                    name: "content-type".to_owned(),
                    value: b"application/json".to_vec(),
                });
                HttpBody::from_bytes(
                    serde_json::to_vec(&body)
                        .map_err(|_| AdminError::new(None, "请求编码失败".to_owned()))?,
                )
            }
            None => HttpBody::empty(),
        };
        let uri = if query.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{query}")
        };
        let mut response = self
            .host
            .dispatch_http(HttpRequest {
                settings: Value::Null,
                method: method.to_owned(),
                uri,
                version: Version::Http11,
                headers,
                timeout_ms: Some(TIMEOUT_MS),
                body,
            })
            .await
            .map_err(|_| {
                AdminError::new(
                    None,
                    "调不通 CPR 管理接口，请确认 CPR 版本支持插件调用管理接口".to_owned(),
                )
            })?;
        let status = response.status;
        let mut bytes = Vec::new();
        loop {
            match response.body.read().await {
                Ok(Some(HttpFrame::Data(chunk))) => {
                    if bytes.len() + chunk.len() > MAX_BODY {
                        let _ = response.body.close().await;
                        return Err(AdminError::new(
                            Some(status),
                            "CPR 管理接口的响应太大".into(),
                        ));
                    }
                    bytes.extend(chunk);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    return Err(AdminError::new(
                        Some(status),
                        "读取 CPR 管理接口的响应失败".into(),
                    ));
                }
            }
        }
        if matches!(status, 401 | 403) {
            return Err(AdminError::new(
                Some(status),
                "CPR 拒绝了插件调用管理接口（没有权限）".into(),
            ));
        }
        let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| {
            AdminError::new(
                Some(status),
                format!("CPR 管理接口返回了无效响应（HTTP {status}）"),
            )
        })?;
        // 成功时业务码是 200（创建时 HTTP 201）
        if !(200..300).contains(&status) || envelope.code.as_u64() != Some(200) {
            return Err(AdminError::new(
                Some(status),
                format!(
                    "CPR 管理接口拒绝了请求（HTTP {status}）：{}",
                    one_line(&envelope.message, 200)
                ),
            ));
        }
        serde_json::from_value(envelope.data).map_err(|_| {
            AdminError::new(
                Some(status),
                "CPR 管理接口的响应格式和预期不同，可能是 CPR 版本不兼容".to_owned(),
            )
        })
    }

    /// 账号绑定的已保存代理 ID（`GET /api/admin/accounts/detail`，只读本地记录）
    ///
    /// # Errors
    /// 管理接口失败时返回原因
    pub async fn account_proxy_id(&self, account_id: &str) -> Result<Option<String>, String> {
        let query = format!("accountId={}", encode(account_id));
        let detail: AccountDetail = self.call("GET", ACCOUNT_DETAIL, &query, None).await?;
        Ok(detail.account.proxy_id())
    }

    /// 经 CPR 官方接口使用现有刷新令牌刷新 OAuth 凭据（`POST /api/admin/accounts/refresh`），不刷新额度
    ///
    /// # Errors
    /// 管理接口拒绝、刷新令牌失效或宿主不可用时返回状态码与原因
    pub async fn refresh_account(&self, account_id: &str) -> Result<(), AdminError> {
        let _: Value = self
            .call_detailed(
                "POST",
                ACCOUNT_REFRESH,
                "",
                Some(json!({ "accountId": account_id })),
            )
            .await?;
        Ok(())
    }

    /// 批量读取 OpenAI 账号的代理绑定与分组元数据（`GET /api/admin/accounts?provider=openai`）
    ///
    /// # Errors
    /// 管理接口失败或账号太多时返回原因
    pub async fn openai_account_meta(&self) -> Result<HashMap<String, AccountAdminMeta>, String> {
        let mut out = HashMap::new();
        for page in 1..=MAX_PAGES {
            let query = format!("provider=openai&page={page}&pageSize={PAGE_SIZE}");
            let p: Page<AccountListItem> = self.call("GET", ACCOUNTS, &query, None).await?;
            let n = p.items.len();
            for item in p.items {
                let id = item.id.trim().to_owned();
                if id.is_empty() {
                    continue;
                }
                out.insert(id, item.into_meta());
            }
            if n < PAGE_SIZE as usize || page >= p.page.total_pages {
                return Ok(out);
            }
        }
        Err("CPR 里的账号太多，读不完".into())
    }

    /// CPR 里的全部账号分组（`GET /api/admin/account-groups/options`）
    ///
    /// # Errors
    /// 管理接口失败或分组太多时返回原因
    pub async fn groups(&self) -> Result<Vec<AccountGroupRef>, String> {
        self.groups_detailed().await.map_err(|e| e.message)
    }

    /// CPR 里的全部账号分组（保留宿主 HTTP 状态码）
    ///
    /// # Errors
    /// 管理接口失败或分组太多时返回状态码与原因
    pub async fn groups_detailed(&self) -> Result<Vec<AccountGroupRef>, AdminError> {
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let query = format!("page={page}&pageSize={PAGE_SIZE}");
            let p: Page<AccountGroupRef> = self.call_detailed("GET", GROUPS, &query, None).await?;
            let n = p.items.len();
            out.extend(p.items);
            if n < PAGE_SIZE as usize || page >= p.page.total_pages {
                return Ok(out);
            }
        }
        Err(AdminError::new(None, "CPR 里的分组太多，读不完".into()))
    }

    /// 批量更新账号的代理绑定、启停状态、分组成员和（或）调度权重（`POST /api/admin/accounts/batch-update`）
    ///
    /// # Errors
    /// 管理接口失败时返回原因
    pub async fn batch_update_accounts(
        &self,
        account_ids: &[String],
        outbound_proxy_id: Option<&str>,
        enabled: Option<bool>,
        group_ids: Option<&[String]>,
        weight: Option<u16>,
    ) -> Result<(), String> {
        if account_ids.is_empty() {
            return Ok(());
        }
        for chunk in account_ids.chunks(BATCH_UPDATE_CHUNK) {
            let mut body = serde_json::Map::new();
            body.insert("accountIds".to_owned(), json!(chunk));
            if let Some(proxy_id) = outbound_proxy_id {
                body.insert("outboundProxyId".to_owned(), json!(proxy_id));
            }
            if let Some(enabled) = enabled {
                body.insert("enabled".to_owned(), json!(enabled));
            }
            if let Some(group_ids) = group_ids {
                body.insert("groupIds".to_owned(), json!(group_ids));
            }
            if let Some(weight) = weight {
                body.insert("weight".to_owned(), json!(weight));
            }
            let _: Value = self
                .call("POST", BATCH_UPDATE, "", Some(Value::Object(body)))
                .await?;
        }
        Ok(())
    }

    /// 把指定账号设置为 `group_ids`（`POST /api/admin/accounts/batch-update`）
    ///
    /// # Errors
    /// 管理接口失败时返回原因
    pub async fn set_account_groups(
        &self,
        account_id: &str,
        group_ids: &[String],
    ) -> Result<(), String> {
        self.batch_update_accounts(&[account_id.to_owned()], None, None, Some(group_ids), None)
            .await
    }

    /// 发起新建 OpenAI OAuth 账号流程（不带 `accountId`，`name` 为邮箱）。
    /// CPR 将空 `outboundProxyId` 解析为明确直连。
    ///
    /// # Errors
    /// 管理接口失败时返回状态码与原因
    pub async fn oauth_start(
        &self,
        email: &str,
        outbound_proxy_id: Option<&str>,
    ) -> Result<OAuthStartData, AdminError> {
        self.call_detailed(
            "POST",
            OAUTH_START,
            "",
            Some(json!({
                "provider": "openai",
                "name": email,
                "outboundProxyId": outbound_proxy_id.unwrap_or_default(),
            })),
        )
        .await
    }

    /// 针对已有 OpenAI 账号发起 CPR 重新授权，由 CPR 构造官方 Codex OAuth 授权地址
    ///
    /// # Errors
    /// 管理接口失败时返回状态码与原因
    pub async fn oauth_start_for_account(
        &self,
        account_id: &str,
        name: &str,
    ) -> Result<OAuthStartData, AdminError> {
        self.call_detailed(
            "POST",
            OAUTH_START,
            "",
            Some(json!({
                "provider": "openai",
                "name": name,
                "accountId": account_id,
            })),
        )
        .await
    }

    /// 提交回调链接，由 CPR 自己用已绑定的代理完成换码并建好账号
    ///
    /// # Errors
    /// 管理接口失败时返回状态码与原因
    pub async fn oauth_complete(
        &self,
        flow_id: &str,
        callback_url: &str,
    ) -> Result<OAuthCompleteData, AdminError> {
        self.call_detailed(
            "POST",
            OAUTH_COMPLETE,
            "",
            Some(json!({
                "provider": "openai",
                "flowId": flow_id,
                "callbackUrl": callback_url,
            })),
        )
        .await
    }

    /// 读取账号登录设备列表（`GET /api/admin/accounts/devices`）
    ///
    /// # Errors
    /// 管理接口失败时返回状态码与原因
    pub async fn account_devices(
        &self,
        account_id: &str,
    ) -> Result<AccountDevicesData, AdminError> {
        let query = format!("accountId={}", encode(account_id));
        self.call_detailed("GET", ACCOUNT_DEVICES, &query, None)
            .await
    }

    /// 登出单台登录设备（`POST /api/admin/accounts/devices/sign-out`，`scope: "one"`）
    ///
    /// # Errors
    /// 管理接口失败时返回状态码与原因
    pub async fn sign_out_device_one(
        &self,
        account_id: &str,
        version: &str,
        device_id: &str,
    ) -> Result<DeviceSignOutData, AdminError> {
        self.call_detailed(
            "POST",
            ACCOUNT_DEVICES_SIGN_OUT,
            "",
            Some(json!({
                "accountId": account_id,
                "version": version,
                "scope": "one",
                "deviceId": device_id,
            })),
        )
        .await
    }

    /// 登出全部登录设备（`POST /api/admin/accounts/devices/sign-out`，`scope: "all"`，调用官方 `logout_all`）
    ///
    /// # Errors
    /// 管理接口失败时返回状态码与原因
    pub async fn sign_out_all_devices(
        &self,
        account_id: &str,
        version: &str,
    ) -> Result<DeviceSignOutData, AdminError> {
        self.call_detailed(
            "POST",
            ACCOUNT_DEVICES_SIGN_OUT,
            "",
            Some(json!({
                "accountId": account_id,
                "version": version,
                "scope": "all",
                "confirmed": true,
            })),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(v: Value) -> Option<String> {
        serde_json::from_value::<AccountDetail>(v)
            .unwrap()
            .account
            .proxy_id()
    }

    #[test]
    fn detail_reads_bound_proxy_id() {
        assert_eq!(
            bound(json!({"account": {"id": "a", "outboundProxyId": " p1 "}})),
            Some("p1".into())
        );
        assert_eq!(bound(json!({"account": {"outboundProxyId": "  "}})), None);
        assert_eq!(bound(json!({"account": {"outboundProxyId": null}})), None);
        assert_eq!(
            bound(json!({"account": {"outboundProxyEndpoint": "http://1.2.3.4:8080"}})),
            None
        );
    }

    #[test]
    fn sanitize_endpoint_strips_userinfo_and_blanks() {
        assert_eq!(
            sanitize_endpoint("  http://10.0.0.1:8080  "),
            Some("http://10.0.0.1:8080".into())
        );
        assert_eq!(
            sanitize_endpoint("socks5h://user:secret@proxy.example.com:1080/"),
            Some("socks5h://proxy.example.com:1080/".into())
        );
        assert_eq!(
            sanitize_endpoint("http://user:p@ss:word@1.2.3.4:8080"),
            Some("http://1.2.3.4:8080".into())
        );
        assert_eq!(sanitize_endpoint("   "), None);
    }

    #[test]
    fn account_list_item_parses_proxy_and_groups() {
        let saved: AccountListItem = serde_json::from_value(json!({
            "id": "a1",
            "outboundProxyId": " p1 ",
            "outboundProxyEndpoint": "socks5h://u:p@127.0.0.1:1080",
            "weight": 80,
            "groups": [
                { "id": " grp_1 ", "name": " 主力池 ", "color": " #22C55EFF ", "enabled": true },
                { "id": "grp_1", "name": "重复项", "color": "#000000", "enabled": false },
                { "id": "  ", "name": "空ID" },
                { "id": "grp_2", "name": "备用组", "color": "#3B82F6FF", "enabled": false }
            ]
        }))
        .unwrap();
        assert_eq!(
            saved.into_meta(),
            AccountAdminMeta {
                proxy: AccountProxyRecord {
                    proxy_id: Some("p1".into()),
                    endpoint: Some("socks5h://127.0.0.1:1080".into()),
                },
                groups: vec![
                    AccountGroupRef {
                        id: "grp_1".into(),
                        name: "主力池".into(),
                        color: "#22C55EFF".into(),
                        enabled: true,
                    },
                    AccountGroupRef {
                        id: "grp_2".into(),
                        name: "备用组".into(),
                        color: "#3B82F6FF".into(),
                        enabled: false,
                    },
                ],
                weight: Some(80),
            }
        );

        let blank_id: AccountListItem = serde_json::from_value(json!({
            "id": "a2",
            "outboundProxyId": "  ",
            "outboundProxyEndpoint": " http://192.0.2.1:7890 "
        }))
        .unwrap();
        assert_eq!(
            blank_id.into_meta(),
            AccountAdminMeta {
                proxy: AccountProxyRecord {
                    proxy_id: None,
                    endpoint: Some("http://192.0.2.1:7890".into()),
                },
                groups: Vec::new(),
                weight: None,
            }
        );

        let direct: AccountListItem = serde_json::from_value(json!({
            "id": "a3",
            "outboundProxyId": null,
            "outboundProxyEndpoint": null
        }))
        .unwrap();
        assert_eq!(
            direct.into_meta(),
            AccountAdminMeta {
                proxy: AccountProxyRecord {
                    proxy_id: None,
                    endpoint: None,
                },
                groups: Vec::new(),
                weight: None,
            }
        );
    }
}
