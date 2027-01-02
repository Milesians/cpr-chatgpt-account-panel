//! 探测子模块共用的宿主回调入口：公共回调直接复用 `crate::host`，仅保留探测专属封装

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::host::{ModelEventBatch, ModelExecuteRequest, ModelExecuteResult},
    client::{HostClient, SessionError},
};
use serde_json::Value;

pub use crate::host::{account, credential, log, openai_accounts, state_get, state_put};

/// 删除一条私有状态（忽略“键本就不存在”的布尔返回值）
///
/// # Errors
/// 版本冲突或回调失败时返回错误
pub async fn state_delete(
    host: &HostClient,
    namespace: &str,
    key: &str,
    expected_version: u64,
) -> Result<(), PluginFault> {
    crate::host::state_delete(host, namespace, key, expected_version).await?;
    Ok(())
}

/// 读取 CPR 当前使用的 OpenAI 全局客户端身份，不发出上游请求。
///
/// # Errors
/// 宿主服务失败或画像无效时失败，不回退到插件自行拼接的 UA。
pub async fn codex_identity(
    host: &HostClient,
) -> Result<crate::probe::codex::Identity, crate::probe::verdict::UpstreamError> {
    let profile = crate::host::client_profile(host).await.map_err(|_| {
        crate::probe::verdict::UpstreamError::new("host", "读取 CPR 的 Codex 客户端身份失败")
    })?;
    crate::probe::codex::Identity::from_profile(profile)
}

/// 经 CPR 的模型链对指定账号执行一次非流式请求，返回事件批次
///
/// # Errors
/// 准入、上游或回调失败时返回错误
pub async fn model_execute(
    host: &HostClient,
    request: &ModelExecuteRequest,
    body: &Value,
) -> Result<ModelEventBatch, PluginFault> {
    let invalid_reply = || PluginFault::new(ErrorCode::Fault, "宿主回调返回了无效响应");
    let params = serde_json::to_value(request).map_err(|_| invalid_reply())?;
    let body = serde_json::to_vec(body).map_err(|_| invalid_reply())?;
    let reply = host
        .call("host.model.execute", params, body)
        .await
        .map_err(SessionError::into_plugin_fault)?;
    let _: ModelExecuteResult =
        serde_json::from_value(reply.result).map_err(|_| invalid_reply())?;
    ModelEventBatch::decode(&reply.payload).map_err(|_| invalid_reply())
}
