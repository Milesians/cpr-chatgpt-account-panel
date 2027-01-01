//! 宿主回调的编码：账号、凭据、代理目录、私有状态、额度观测、客户端身份和日志

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        data::{QuotaFacts, QuotaFactsQuery},
        host::{
            AuthCredential, AuthGetRequest, AuthListRequest, AuthListResult, AuthRuntimeAccount,
            AuthSaveRequest, AuthSaveResult, LogLevel, LogRequest, ProxyListRequest,
            ProxyListResult, ProxySummary, StateDeleteRequest, StateDeleteResult, StateGetRequest,
            StateGetResult, StatePutRequest, StatePutResult, StateRecord,
        },
        services::{
            ServiceError,
            accounts::{GetSubscription, ProviderSubscription},
        },
    },
    client::{HostClient, SessionError},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn invalid_reply() -> PluginFault {
    PluginFault::new(ErrorCode::Fault, "宿主回调返回了无效响应")
}

async fn call(
    host: &HostClient,
    method: &str,
    params: Value,
    payload: Vec<u8>,
) -> Result<(Value, Vec<u8>), PluginFault> {
    let reply = host
        .call(method, params, payload)
        .await
        .map_err(SessionError::into_plugin_fault)?;
    Ok((reply.result, reply.payload))
}

/// 请求和结果都在二进制载荷里的回调（账号接口）
async fn payload_call<I: Serialize, O: DeserializeOwned>(
    host: &HostClient,
    method: &str,
    input: &I,
) -> Result<O, PluginFault> {
    let body = serde_json::to_vec(input).map_err(|_| invalid_reply())?;
    let (_, payload) = call(host, method, json!({}), body).await?;
    serde_json::from_slice(&payload).map_err(|_| invalid_reply())
}

/// 控制参数和结果都是 JSON 元数据的回调（私有状态）
async fn metadata_call<I: Serialize, O: DeserializeOwned>(
    host: &HostClient,
    method: &str,
    input: &I,
) -> Result<O, PluginFault> {
    let params = serde_json::to_value(input).map_err(|_| invalid_reply())?;
    let (result, _) = call(host, method, params, Vec::new()).await?;
    serde_json::from_value(result).map_err(|_| invalid_reply())
}

/// CPR 的全部 OpenAI 账号，不含凭据
///
/// # Errors
/// 宿主回调失败时返回错误
pub async fn openai_accounts(host: &HostClient) -> Result<Vec<AuthRuntimeAccount>, PluginFault> {
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page: AuthListResult = payload_call(
            host,
            "host.auth.list",
            &AuthListRequest {
                provider_id: Some("openai".into()),
                cursor,
                limit: 200,
            },
        )
        .await?;
        out.extend(page.accounts);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(out),
        }
    }
}

/// 一个账号的运行投影，不含凭据
///
/// # Errors
/// 账号不存在或回调失败时返回错误
pub async fn account(
    host: &HostClient,
    account_id: &str,
) -> Result<AuthRuntimeAccount, PluginFault> {
    payload_call(
        host,
        "host.auth.get_runtime",
        &AuthGetRequest {
            account_id: account_id.to_owned(),
        },
    )
    .await
}

/// CPR 代理目录里的全部代理（`host.proxies.list`，含停用的；只有 ID、名称、是否启用）
///
/// # Errors
/// 宿主回调失败或代理太多时返回错误
pub async fn proxies(host: &HostClient) -> Result<Vec<ProxySummary>, PluginFault> {
    const PAGE_SIZE: u16 = 200;
    const MAX_PAGES: u32 = 50;
    let mut out = Vec::new();
    for page in 1..=MAX_PAGES {
        let result: ProxyListResult = host
            .list_proxies(ProxyListRequest {
                page,
                page_size: PAGE_SIZE,
                search: String::new(),
            })
            .await?;
        let n = result.items.len();
        out.extend(result.items);
        if n < usize::from(PAGE_SIZE) || out.len() as u64 >= result.total {
            return Ok(out);
        }
    }
    Err(PluginFault::new(
        ErrorCode::Capacity,
        "CPR 里的代理太多，读不完",
    ))
}

/// 一个账号当前的凭据。只在发请求前读，不保存
///
/// # Errors
/// 账号不存在或回调失败时返回错误
pub async fn credential(
    host: &HostClient,
    account_id: &str,
) -> Result<AuthCredential, PluginFault> {
    payload_call(
        host,
        "host.auth.get",
        &AuthGetRequest {
            account_id: account_id.to_owned(),
        },
    )
    .await
}

/// 创建新账号或替换已有账号的凭据
///
/// # Errors
/// 版本冲突（`Conflict`）、校验拒绝（`Rejected`）或宿主回调失败时返回错误
pub async fn auth_save(
    host: &HostClient,
    request: &AuthSaveRequest,
) -> Result<AuthSaveResult, PluginFault> {
    payload_call(host, "host.auth.save", request).await
}

/// CPR 已记下的额度观测，不访问上游
///
/// # Errors
/// 账号不存在或回调失败时返回错误
pub async fn quota(host: &HostClient, account_id: &str) -> Result<QuotaFacts, PluginFault> {
    host.quota_facts(QuotaFactsQuery {
        account_id: account_id.to_owned(),
    })
    .await
}

/// 读一条私有状态
///
/// # Errors
/// 回调失败时返回错误
pub async fn state_get(
    host: &HostClient,
    namespace: &str,
    key: &str,
) -> Result<Option<StateRecord>, PluginFault> {
    let result: StateGetResult = metadata_call(
        host,
        "host.state.get",
        &StateGetRequest {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        },
    )
    .await?;
    Ok(result.record)
}

/// 写一条私有状态；`expected_version` 为空表示只在不存在时创建
///
/// # Errors
/// 版本冲突（`Conflict`）、超出配额或回调失败时返回错误
pub async fn state_put(
    host: &HostClient,
    namespace: &str,
    key: &str,
    value: Value,
    expected_version: Option<u64>,
) -> Result<u64, PluginFault> {
    let result: StatePutResult = metadata_call(
        host,
        "host.state.put",
        &StatePutRequest {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value,
            expected_version,
        },
    )
    .await?;
    Ok(result.version)
}

/// 删一条私有状态（带版本号 `expected_version`）
///
/// # Errors
/// 版本冲突（`Conflict`）或回调失败时返回错误
pub async fn state_delete(
    host: &HostClient,
    namespace: &str,
    key: &str,
    expected_version: u64,
) -> Result<bool, PluginFault> {
    let result: StateDeleteResult = metadata_call(
        host,
        "host.state.delete",
        &StateDeleteRequest {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            expected_version,
        },
    )
    .await?;
    Ok(result.deleted)
}

/// 读取 CPR 当前使用的 OpenAI 全局客户端身份（UA、originator），不发出上游请求
///
/// # Errors
/// 宿主服务失败时返回错误，不回退到插件自己拼的 UA
pub async fn client_profile(
    host: &HostClient,
) -> Result<serde_json::Map<String, Value>, PluginFault> {
    host.service::<gateway_plugin_sdk::call::services::settings::PreviewClientProfile>((
        "openai".into(),
        None,
    ))
    .await
    .map_err(|_| PluginFault::new(ErrorCode::Upstream, "读取 CPR 的客户端身份失败"))
}

/// 经 CPR 官方插件 SDK 服务（`accounts.subscription`）查询账号订阅与付款逾期状态，
/// 不读取账号凭据、不触碰额度快照；返回 `Ok(None)` 表示上游查询失败、无可用订阅对象或查询期间账号身份/凭据版本变化
///
/// # Errors
/// 宿主公开服务拒绝或不可用时返回 `ServiceError`
pub async fn subscription(
    host: &HostClient,
    account_id: &str,
) -> Result<Option<ProviderSubscription>, ServiceError> {
    host.service::<GetSubscription>((account_id.to_owned(), None))
        .await
}

/// 写一条宿主日志；字段由宿主脱敏，不能放凭据。日志失败不影响业务
pub async fn log(host: &HostClient, event: &str, level: LogLevel, fields: Value) {
    let fields = match fields {
        Value::Object(map) => map.into_iter().collect(),
        _ => std::collections::BTreeMap::new(),
    };
    let request = LogRequest {
        event: event.to_owned(),
        level,
        fields,
    };
    let _: Result<Value, _> = metadata_call(host, "host.log", &request).await;
}
