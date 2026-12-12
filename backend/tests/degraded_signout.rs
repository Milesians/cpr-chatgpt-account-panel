//! 判定降智自动登出所有设备 + 手动/自动登出后取消自动重登：经公开 RPC 会话驱动

mod support;

use serde_json::{Value, json};
use support::{FakeHost, HttpReply, Peer, ok, status};

fn probe_config() -> Value {
    json!({
        "probeMaintenanceEnabled": true,
        "probeEnabled": true,
        "fingerprintSyncHours": 0,
        "telegramEnabled": true,
        "telegramBotToken": "123456:ABCDEF_secret_token",
        "telegramChatId": "-100123456",
    })
}

fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for e in events {
        out.push_str(&format!(
            "event: {}\ndata: {e}\n\n",
            e["type"].as_str().unwrap_or("")
        ));
    }
    out.into_bytes()
}

fn ticket_reply(ticket: &str) -> HttpReply {
    HttpReply {
        status: 200,
        headers: vec![
            ("content-type".into(), b"text/event-stream".to_vec()),
            ("x-codex-turn-state".into(), ticket.as_bytes().to_vec()),
        ],
        body: sse(&[
            json!({"type":"response.output_text.delta","delta":"hello"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]),
    }
}

fn listing(rows: &[(&str, bool)]) -> HttpReply {
    let devices: Vec<Value> = rows
        .iter()
        .map(|(sid, current)| {
            json!({
                "session_id": sid,
                "display_name": format!("dev-{}", sid.trim_start_matches("sess_")),
                "platform": "macOS",
                "is_current_device": current,
                "is_trusted_device": false,
                "app_sessions": [{"client_type": "app", "client_name": "Codex"}]
            })
        })
        .collect();
    ok(json!({"devices": devices}))
}

fn tg_ok() -> HttpReply {
    ok(json!({"ok": true, "result": {"message_id": 1}}))
}

fn push_turnstate_degraded(host: &mut FakeHost) {
    for t in [
        "gAAAAAticket-a",
        "gAAAAAticket-b",
        "gAAAAAticket-c",
        "gAAAAAticket-d",
    ] {
        host.http.push_back(ticket_reply(t));
    }
}

fn push_turnstate_ok(host: &mut FakeHost) {
    for t in ["gAAAAAticket-a", "gAAAAAticket-a"] {
        host.http.push_back(ticket_reply(t));
    }
}

fn push_sign_out_all_two_devices(host: &mut FakeHost) {
    host.http.extend([
        listing(&[("sess_cpr", true), ("sess_other", false)]),
        ok(json!({})),
        listing(&[("sess_cpr", true)]),
        ok(json!({})),
        status(401, json!({"detail": "token_revoked"})),
    ]);
}

async fn start_turnstate(peer: &mut Peer, host: &mut FakeHost, account_id: &str) -> Value {
    let (code, body) = peer
        .api(
            "POST",
            "api/probe/start",
            "",
            Some(json!({
                "account_id": account_id,
                "method": "turnstate",
                "model": "gpt-6-luna"
            })),
            host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    body
}

async fn save_and_enable_auto_login(peer: &mut Peer, host: &mut FakeHost, account_id: &str) {
    let (code, body) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": account_id,
                "password": "TestPassword!123",
            })),
            host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = peer
        .api(
            "POST",
            "api/login/auto-login",
            "",
            Some(json!({
                "accountId": account_id,
                "enabled": true,
            })),
            host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
}

fn revoked_sessions(host: &FakeHost, account_id: &str) -> Vec<String> {
    host.seen_http
        .iter()
        .filter(|r| {
            r.account_id == account_id
                && r.method == "POST"
                && r.path() == "/backend-api/accounts/sessions/revoke"
        })
        .map(|r| {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            body["session_id"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[tokio::test]
async fn config_validation_and_persistence() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(probe_config()).await;

    let (code, view) = peer
        .api("GET", "api/probe/degraded-signout", "", None, &mut host)
        .await;
    assert_eq!(code, 200, "{view}");
    assert_eq!(view["enabled"], false);
    assert_eq!(view["plans"], json!([]));
    assert_eq!(view["allowed_plans"], json!(["prolite", "pro"]));

    // 开启但未选套餐 → 拒绝
    let (code, err) = peer
        .api(
            "POST",
            "api/probe/degraded-signout",
            "",
            Some(json!({"enabled": true, "plans": []})),
            &mut host,
        )
        .await;
    assert_eq!(code, 400, "{err}");

    // 传入不支持的套餐 → 拒绝
    let (code, err) = peer
        .api(
            "POST",
            "api/probe/degraded-signout",
            "",
            Some(json!({"enabled": true, "plans": ["plus"]})),
            &mut host,
        )
        .await;
    assert_eq!(code, 400, "{err}");

    // 正常保存并持久化
    let (code, saved) = peer
        .api(
            "POST",
            "api/probe/degraded-signout",
            "",
            Some(json!({"enabled": true, "plans": ["pro", "prolite"]})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{saved}");
    assert_eq!(saved["enabled"], true);
    assert_eq!(saved["plans"], json!(["prolite", "pro"]));
    assert!(saved["enabled_since_ms"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn prolite_and_pro_degraded_auto_sign_out_and_suppress_auto_relogin() {
    let mut host = FakeHost::new(&["acct_prolite", "acct_plus"]);
    host.accounts[0]["plan_type"] = json!("prolite");
    host.accounts[1]["plan_type"] = json!("plus");
    let mut peer = Peer::start(probe_config()).await;
    save_and_enable_auto_login(&mut peer, &mut host, "acct_prolite").await;

    // 开启统一配置：勾选 ProLite 和 Pro
    let (code, body) = peer
        .api(
            "POST",
            "api/probe/degraded-signout",
            "",
            Some(json!({"enabled": true, "plans": ["prolite", "pro"]})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");

    // 前两次降智测票尚未满 3 次确认：不登出
    for _ in 0..2 {
        push_turnstate_degraded(&mut host);
        let run = start_turnstate(&mut peer, &mut host, "acct_prolite").await;
        assert_eq!(run["run"]["verdict"]["level"], "degraded");
        assert!(revoked_sessions(&host, "acct_prolite").is_empty());
    }

    // 第 3 次测票确认变为降智 → 立刻自动登出所有设备 + 发送两条 TG 通知（判定变化 + 降智自动登出）
    push_turnstate_degraded(&mut host);
    push_sign_out_all_two_devices(&mut host);
    host.http.push_back(tg_ok());
    host.http.push_back(tg_ok());
    let run = start_turnstate(&mut peer, &mut host, "acct_prolite").await;
    assert_eq!(run["run"]["verdict"]["level"], "degraded");

    assert_eq!(
        revoked_sessions(&host, "acct_prolite"),
        vec!["sess_other", "sess_cpr"],
        "must revoke other sessions first and CPR session last"
    );

    // 验证统一配置视图中记录了本次自动登出
    let (code, view) = peer
        .api("GET", "api/probe/degraded-signout", "", None, &mut host)
        .await;
    assert_eq!(code, 200, "{view}");
    let records = view["status"]["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{view}");
    assert_eq!(records[0]["account_id"], "acct_prolite");
    assert_eq!(records[0]["plan"], "prolite");
    assert_eq!(records[0]["success"], true);
    assert_eq!(records[0]["signed_out"], 2);
    assert_eq!(records[0]["cpr_voided"], true);

    // 验证 TG 通知包含降智自动登出完成文案
    let tg_texts: Vec<String> = host
        .seen_http
        .iter()
        .filter(|r| r.url.contains("api.telegram.org"))
        .map(|r| {
            let v: Value = serde_json::from_slice(&r.body).unwrap();
            v["text"].as_str().unwrap().to_owned()
        })
        .collect();
    assert!(
        tg_texts
            .iter()
            .any(|t| t.contains("降智自动登出完成") && t.contains("ProLite")),
        "{tg_texts:?}"
    );

    // 验证登录状态显示已被自动登出暂停自动重登
    let (code, status_res) = peer
        .api(
            "GET",
            "api/login/status",
            "id=acct_prolite",
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{status_res}");
    assert_eq!(
        status_res["account"]["autoLoginPausedBySignOut"]["source"],
        "auto_degraded"
    );

    // 同一降智周期内再连续测 3 次降智：不得重复登出
    let revokes_before = revoked_sessions(&host, "acct_prolite").len();
    for _ in 0..3 {
        push_turnstate_degraded(&mut host);
        start_turnstate(&mut peer, &mut host, "acct_prolite").await;
    }
    assert_eq!(
        revoked_sessions(&host, "acct_prolite").len(),
        revokes_before
    );

    // 紧接着该账号被 CPR 标为 expired，运行 reconcile：自动重登必须被取消，不能发起任何登录请求！
    host.accounts[0]["credential_state"] = json!("expired");
    let http_before = host.seen_http.len();
    peer.reconcile(&mut host).await;
    assert_eq!(
        host.seen_http.len(),
        http_before,
        "auto-relogin must be cancelled after auto degraded sign-out"
    );

    // 非目标套餐（Plus）即使连续 3 次确认降智也不应自动登出
    for i in 0..3 {
        push_turnstate_degraded(&mut host);
        if i == 2 {
            host.http.push_back(tg_ok()); // 判定异常确认 TG 通知
        }
        start_turnstate(&mut peer, &mut host, "acct_plus").await;
    }
    assert!(revoked_sessions(&host, "acct_plus").is_empty());
}

#[tokio::test]
async fn enabling_does_not_retroactively_sign_out_already_degraded_accounts() {
    let mut host = FakeHost::new(&["acct_pro"]);
    host.accounts[0]["plan_type"] = json!("pro");
    let mut peer = Peer::start(probe_config()).await;

    // 关闭状态下先确认降智
    for i in 0..3 {
        push_turnstate_degraded(&mut host);
        if i == 2 {
            host.http.push_back(tg_ok());
        }
        start_turnstate(&mut peer, &mut host, "acct_pro").await;
    }
    assert!(revoked_sessions(&host, "acct_pro").is_empty());

    // 之后才开启开关并跑维护：不回溯踢出历史降智账号
    let (code, body) = peer
        .api(
            "POST",
            "api/probe/degraded-signout",
            "",
            Some(json!({"enabled": true, "plans": ["pro"]})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    peer.reconcile(&mut host).await;
    assert!(revoked_sessions(&host, "acct_pro").is_empty());

    // 先恢复正常，再重新确认降智 → 此时应该触发自动登出
    for i in 0..3 {
        push_turnstate_ok(&mut host);
        if i == 2 {
            host.http.push_back(tg_ok());
        }
        start_turnstate(&mut peer, &mut host, "acct_pro").await;
    }
    for i in 0..3 {
        push_turnstate_degraded(&mut host);
        if i == 2 {
            push_sign_out_all_two_devices(&mut host);
            host.http.push_back(tg_ok());
            host.http.push_back(tg_ok());
        }
        start_turnstate(&mut peer, &mut host, "acct_pro").await;
    }
    assert_eq!(
        revoked_sessions(&host, "acct_pro"),
        vec!["sess_other", "sess_cpr"]
    );
}

#[tokio::test]
async fn manual_sign_out_all_cancels_auto_relogin_until_relogin_restores_credentials() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(probe_config()).await;
    save_and_enable_auto_login(&mut peer, &mut host, "acct_a").await;

    // 1. 登出其他设备（不登出 CPR 会话）不应暂停自动重登
    host.http.extend([
        listing(&[("sess_cpr", true), ("sess_phone", false)]),
        listing(&[("sess_cpr", true), ("sess_phone", false)]),
        ok(json!({})),
        listing(&[("sess_cpr", true)]),
    ]);
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "others": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let (_, status_res) = peer
        .api("GET", "api/login/status", "id=acct_a", None, &mut host)
        .await;
    assert!(
        status_res["account"]
            .get("autoLoginPausedBySignOut")
            .is_none(),
        "{status_res}"
    );

    // 2. 界面手动点击「登出所有设备」→ 写入手动登出抑制标记
    push_sign_out_all_two_devices(&mut host);
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "all": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["cpr_voided"], true);

    let (_, status_res) = peer
        .api("GET", "api/login/status", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(
        status_res["account"]["autoLoginPausedBySignOut"]["source"],
        "manual"
    );

    // 3. 即使随后遇到 401、凭据 expired、甚至 CPR 递增 revision 但状态仍为 expired，均取消自动重登
    host.accounts[0]["credential_state"] = json!("expired");
    let http_before = host.seen_http.len();
    peer.reconcile(&mut host).await;
    assert_eq!(host.seen_http.len(), http_before);

    host.accounts[0]["credential_revision"] = json!(8);
    host.accounts[0]["credential_state"] = json!("expired");
    peer.reconcile(&mut host).await;
    assert_eq!(
        host.seen_http.len(),
        http_before,
        "expired credential with incremented revision must still stay suppressed"
    );

    // 4. 外部人工在 CPR 重新登录恢复为有效新凭据（revision 变更 + ready + 未过期）
    host.accounts[0]["credential_revision"] = json!(9);
    host.accounts[0]["credential_state"] = json!("ready");
    host.accounts[0]["access_token_expires_at_ms"] = json!(4_102_444_800_000_i64);
    peer.reconcile(&mut host).await;

    // 抑制标记已自动解除
    let (_, status_res) = peer
        .api("GET", "api/login/status", "id=acct_a", None, &mut host)
        .await;
    assert!(
        status_res["account"]
            .get("autoLoginPausedBySignOut")
            .is_none(),
        "{status_res}"
    );
    assert!(
        host.get("login", "acct_a")
            .unwrap()
            .get("autoLoginSignOut")
            .is_none()
    );
}
