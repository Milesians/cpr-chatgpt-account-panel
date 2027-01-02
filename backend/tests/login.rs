mod support;

use serde_json::{Value, json};
use support::{FakeHost, HttpReply, Peer, TOKEN, ok, status};

use cpr_chatgpt_account_panel::login::sentinel::base64_url_encode;

const TEST_PASSWORD: &str = "MyS3cretP@ssw0rd!";
const TEST_TOTP: &str = "JBSWY3DPEHPK3PXP";
const NEW_ACCESS_TOKEN_SIG: &str = "new-secret-jwt-signature-part";
const NEW_REFRESH_TOKEN: &str = "new-secret-refresh-token-value";

fn test_config() -> Value {
    json!({
        "oauthRedirect": "http://localhost:1455/auth/callback"
    })
}

fn redirect(location: &str) -> HttpReply {
    HttpReply {
        status: 302,
        headers: vec![("Location".into(), location.as_bytes().to_vec())],
        body: Vec::new(),
    }
}

fn assert_no_secret_in_value(val: &Value, extra_secrets: &[&str]) {
    let s = val.to_string();
    assert!(!s.contains(TOKEN), "leaked TOKEN in {s}");
    assert!(!s.contains(TEST_PASSWORD), "leaked password in {s}");
    assert!(!s.contains(TEST_TOTP), "leaked totp in {s}");
    assert!(
        !s.contains(NEW_ACCESS_TOKEN_SIG),
        "leaked new access token in {s}"
    );
    assert!(
        !s.contains(NEW_REFRESH_TOKEN),
        "leaked new refresh token in {s}"
    );
    for &sec in extra_secrets {
        assert!(!s.contains(sec), "leaked {sec} in {s}");
    }
}

#[tokio::test]
async fn saving_credentials_stores_plaintext_in_state_and_treats_legacy_encrypted_as_none() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![
        TEST_PASSWORD.to_owned(),
        TEST_TOTP.to_owned(),
        NEW_ACCESS_TOKEN_SIG.to_owned(),
        NEW_REFRESH_TOKEN.to_owned(),
    ];

    // 1. 库里已有旧加密记录（只有 passwordEnc / totpEnc，无明文 password / totp）时，反序列化自然视为未存过密码
    host.state.insert(
        ("login".to_owned(), "acct_a".to_owned()),
        (
            json!({
                "email": "acct_a@example.com",
                "kind": "personal",
                "passwordEnc": "v1.k1.oldnonce.oldcipher",
                "totpEnc": "v1.k1.oldnonce.oldtotp"
            }),
            1,
        ),
    );

    let mut peer = Peer::start(json!({})).await;
    let (code, status_body) = peer
        .api("GET", "api/login/status", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{status_body}");
    assert_eq!(status_body["account"]["hasPassword"], false);
    assert_eq!(status_body["account"]["hasTotp"], false);

    // 2. 不需要加密密钥即可直接保存明文密码与 2FA，且接口响应绝不回显明文
    let (code, body) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_no_secret_in_value(&body, &[]);
    assert_eq!(body["account"]["hasPassword"], true);
    assert_eq!(body["account"]["hasTotp"], true);

    let saved = host.get("login", "acct_a").expect("saved login record");
    assert_eq!(saved["password"], TEST_PASSWORD);
    assert_eq!(saved["totp"], TEST_TOTP);
    assert!(saved.get("passwordEnc").is_none());
    assert!(saved.get("totpEnc").is_none());
}

#[tokio::test]
async fn relogin_runs_through_the_bound_proxy_and_replaces_cpr_credentials() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![
        TEST_PASSWORD.to_owned(),
        TEST_TOTP.to_owned(),
        NEW_ACCESS_TOKEN_SIG.to_owned(),
        NEW_REFRESH_TOKEN.to_owned(),
    ];

    let mut peer = Peer::start(test_config()).await;

    // 先保存明文凭据
    let (code, _) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);

    // 编排完整 OpenAI OAuth PKCE 状态机应答序列
    let session_cookie_payload = base64_url_encode(
        &serde_json::to_vec(&json!({
            "client_auth_session": {
                "workspaces": [
                    {"id": "chatgpt-acct_a", "name": "Personal"},
                    {"id": "ws-other", "name": "Other"}
                ]
            }
        }))
        .unwrap(),
    );

    host.http.extend([
        // 1. GET /oauth/authorize -> 302 /log-in
        redirect("https://auth.openai.com/log-in"),
        // 2. GET /log-in -> 200 HTML
        HttpReply {
            status: 200,
            headers: vec![
                ("content-type".into(), b"text/html".to_vec()),
                ("set-cookie".into(), b"login_session=sess1; Path=/".to_vec()),
            ],
            body: b"<html>login</html>".to_vec(),
        },
        // 3. POST sentinel/req for authorize_continue
        ok(json!({
            "token": "sent-tok-1",
            "proofofwork": {"required": true, "seed": "seed1", "difficulty": "f"}
        })),
        // 4. POST /api/accounts/authorize/continue -> password page
        ok(json!({
            "page": {"type": "password"},
            "continue_url": "/log-in/password"
        })),
        // 5. POST sentinel/req for password_verify
        ok(json!({
            "token": "sent-tok-2",
            "proofofwork": {"required": true, "seed": "seed2", "difficulty": "f"}
        })),
        // 6. POST /api/accounts/password/verify -> mfa_challenge
        ok(json!({
            "page": {"type": "mfa_challenge"},
            "mfa_factors": [{"id": "factor_totp_1", "factor_type": "totp"}]
        })),
        // 7. POST /api/accounts/mfa/issue_challenge
        ok(json!({"ok": true})),
        // 8. POST /api/accounts/mfa/verify -> consent page + session cookie
        HttpReply {
            status: 200,
            headers: vec![
                ("content-type".into(), b"application/json".to_vec()),
                (
                    "set-cookie".into(),
                    format!("oai-client-auth-session=s:{session_cookie_payload}.sig; Path=/")
                        .into_bytes(),
                ),
            ],
            body: serde_json::to_vec(&json!({
                "page": {"type": "consent"}
            }))
            .unwrap(),
        },
        // 9. POST /api/accounts/workspace/select -> 302 callback with __OAUTH_STATE__
        redirect("http://127.0.0.1:1455/auth/callback?code=oauth_code_xyz&state=__OAUTH_STATE__"),
    ]);

    // 预置失效旧 cookie，验证重登后会经过 CPR oauth/complete 并彻底清掉旧 cookie
    host.saved_credentials.insert(
        "acct_a".into(),
        json!({
            "name": "name-acct_a",
            "authentication_kind": "oauth",
            "material": {
                "schema_version": 1,
                "installation_id": "11111111-1111-4111-8111-111111111111",
                "access_token": TOKEN,
                "refresh_token": "secret-refresh-token",
                "cookies": [{"name": "__Secure-next-auth.session-token", "value": "dead-cookie", "domain": "chatgpt.com", "path": "/", "host_only": false, "secure": true}],
            },
            "email": "acct_a@example.com",
            "upstream_user_id": "user-a",
            "upstream_account_id": "chatgpt-acct_a",
            "plan_type": "plus",
            "has_refresh_token": true,
            "access_token_expires_at_ms": 4_102_444_800_000_i64,
            "next_refresh_at_ms": null,
        }),
    );

    // 免输密码直接用已保存的凭据重新登录
    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_no_secret_in_value(&body, &[]);
    assert_eq!(body["ok"], true);
    assert_eq!(body["account"]["accountId"], "acct_a");
    assert!(body["account"]["lastLoginAtMs"].is_i64());
    assert!(body["account"]["lastError"].is_null());

    // 证明 1：已有账号重登绝不调用 host.http.do；绑着启用的已保存代理时，全部出站请求按代理 ID
    // 经 host.http.proxy 发出，且授权与换码统一走 CPR oauth/start(accountId) + oauth/complete
    assert!(
        !host.calls.iter().any(|c| c.starts_with("host.http.do")),
        "unexpected direct http calls: {:?}",
        host.calls
    );
    assert!(!host.calls.iter().any(|c| c == "host.http.account"));
    assert_eq!(host.seen_http.len(), 9);
    for req in &host.seen_http {
        assert_eq!(req.proxy_id.as_deref(), Some("proxy-acct_a"));
        assert!(req.account_id.is_empty());
    }
    assert_eq!(
        host.cpr_admin_calls,
        vec![
            "POST /api/admin/accounts/oauth/start",
            "GET /api/admin/accounts/detail",
            "POST /api/admin/accounts/oauth/complete",
        ]
    );
    assert_eq!(host.cpr_oauth_starts.len(), 1);
    assert_eq!(host.cpr_oauth_starts[0]["accountId"], "acct_a");
    assert_eq!(host.cpr_oauth_completes.len(), 1);
    // 校验 Sentinel PoW 令牌头和 TOTP 6 位验证码请求体
    assert!(
        host.seen_http[3]
            .header("openai-sentinel-token")
            .unwrap()
            .contains("authorize_continue")
    );
    assert!(
        host.seen_http[5]
            .header("openai-sentinel-token")
            .unwrap()
            .contains("password_verify")
    );
    let mfa_verify_body: Value = serde_json::from_slice(&host.seen_http[7].body).unwrap();
    assert_eq!(mfa_verify_body["id"], "factor_totp_1");
    assert_eq!(mfa_verify_body["code"].as_str().unwrap().len(), 6);

    // 校验自动匹配了该账号原有的 workspace_id "chatgpt-acct_a"
    let ws_select_body: Value = serde_json::from_slice(&host.seen_http[8].body).unwrap();
    assert_eq!(ws_select_body["workspace_id"], "chatgpt-acct_a");

    // 校验 CPR 完成重授权并已清空失效旧 cookies（oauth/complete + clear_stale_cookies）
    assert_eq!(host.accounts[0]["credential_revision"], 9);
    let saved_facts = host.saved_credentials.get("acct_a").unwrap();
    assert_eq!(saved_facts["material"]["cookies"], json!([]));
    assert_eq!(
        saved_facts["material"]["access_token"],
        "cpr-oauth-access-acct_a-8"
    );
    assert_eq!(
        saved_facts["material"]["refresh_token"],
        "cpr-oauth-refresh-acct_a-8"
    );
    assert_eq!(saved_facts["material"]["schema_version"], 1);
}

#[tokio::test]
async fn email_otp_page_falls_back_to_password_login() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![
        TEST_PASSWORD.to_owned(),
        NEW_ACCESS_TOKEN_SIG.to_owned(),
        NEW_REFRESH_TOKEN.to_owned(),
    ];

    let mut peer = Peer::start(test_config()).await;

    let session_cookie_payload = base64_url_encode(
        &serde_json::to_vec(&json!({
            "client_auth_session": {
                "workspaces": [
                    {"id": "chatgpt-acct_a", "name": "Personal"}
                ]
            }
        }))
        .unwrap(),
    );

    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        HttpReply {
            status: 200,
            headers: vec![
                ("content-type".into(), b"text/html".to_vec()),
                ("set-cookie".into(), b"login_session=sess1; Path=/".to_vec()),
            ],
            body: b"<html>login</html>".to_vec(),
        },
        ok(json!({
            "token": "sent-tok-1",
            "proofofwork": {"required": true, "seed": "seed1", "difficulty": "f"}
        })),
        // 邮箱提交后先落到 Email OTP 页面
        ok(json!({
            "page": {"type": "email_otp_verification"},
            "continue_url": "/email-verification"
        })),
        // 自动走邮箱验证码页上的“Continue with password”
        HttpReply {
            status: 200,
            headers: vec![("content-type".into(), b"text/html".to_vec())],
            body: b"<html>password</html>".to_vec(),
        },
        ok(json!({
            "token": "sent-tok-2",
            "proofofwork": {"required": true, "seed": "seed2", "difficulty": "f"}
        })),
        HttpReply {
            status: 200,
            headers: vec![
                ("content-type".into(), b"application/json".to_vec()),
                (
                    "set-cookie".into(),
                    format!("oai-client-auth-session=s:{session_cookie_payload}.sig; Path=/")
                        .into_bytes(),
                ),
            ],
            body: serde_json::to_vec(&json!({
                "page": {"type": "consent"}
            }))
            .unwrap(),
        },
        redirect(
            "http://127.0.0.1:1455/auth/callback?code=otp_fallback_code&state=__OAUTH_STATE__",
        ),
    ]);

    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_no_secret_in_value(&body, &[]);
    assert_eq!(body["ok"], true);

    // 第 4 步应带着邮箱验证码页的 Referer 跳到密码页，而不是直接报 email_otp_required
    assert_eq!(host.seen_http.len(), 8);
    assert_eq!(host.seen_http[4].method, "GET");
    assert_eq!(
        host.seen_http[4].url,
        "https://auth.openai.com/log-in/password"
    );
    assert_eq!(
        host.seen_http[4].header("referer").as_deref(),
        Some("https://auth.openai.com/email-verification")
    );
    assert!(
        host.seen_http[6]
            .header("openai-sentinel-token")
            .unwrap()
            .contains("password_verify")
    );
    let password_body: Value = serde_json::from_slice(&host.seen_http[6].body).unwrap();
    assert_eq!(password_body["password"], TEST_PASSWORD);
    let workspace_body: Value = serde_json::from_slice(&host.seen_http[7].body).unwrap();
    assert_eq!(workspace_body["workspace_id"], "chatgpt-acct_a");
}

#[tokio::test]
async fn email_otp_page_reports_passwordless_accounts_without_looping() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![TEST_PASSWORD.to_owned()];

    let mut peer = Peer::start(test_config()).await;

    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        HttpReply {
            status: 200,
            headers: vec![("content-type".into(), b"text/html".to_vec())],
            body: b"<html>login</html>".to_vec(),
        },
        ok(json!({
            "token": "sent-tok-1",
            "proofofwork": {"required": true, "seed": "seed1", "difficulty": "f"}
        })),
        ok(json!({
            "page": {"type": "email_otp_verification"},
            "continue_url": "/email-verification"
        })),
        // 该账号未开放密码登录时，密码页会退回邮箱验证码页
        redirect("https://auth.openai.com/email-verification"),
        HttpReply {
            status: 200,
            headers: vec![("content-type".into(), b"text/html".to_vec())],
            body: b"<html>email verification</html>".to_vec(),
        },
    ]);

    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "email_otp_required");
    assert_eq!(body["error"]["details"]["stage"], "password");
    assert_no_secret_in_value(&body, &[]);
    assert_eq!(host.seen_http.len(), 6);
}

#[tokio::test]
async fn cloudflare_challenge_triggers_browser_challenge_and_manual_oauth_completes() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![
        TEST_PASSWORD.to_owned(),
        NEW_ACCESS_TOKEN_SIG.to_owned(),
        NEW_REFRESH_TOKEN.to_owned(),
    ];

    let mut peer = Peer::start(test_config()).await;

    // 模拟上游返回 Cloudflare 403 challenge
    host.http.push_back(HttpReply {
        status: 403,
        headers: vec![("cf-mitigated".into(), b"challenge".to_vec())],
        body: b"<html>challenges.cloudflare.com</html>".to_vec(),
    });

    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 403, "{body}");
    assert_eq!(body["error"]["code"], "browser_challenge");
    assert_no_secret_in_value(&body, &[]);

    // 走手动 OAuth 授权链接兜底
    let (code, start_body) = peer
        .api(
            "POST",
            "api/login/oauth/start",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{start_body}");
    let auth_url = start_body["authorizeUrl"].as_str().unwrap();
    let state = cpr_chatgpt_account_panel::login::oauth::authorize_params(auth_url).state;
    assert!(!state.is_empty());

    let callback_url =
        format!("http://127.0.0.1:1455/auth/callback?code=manual_code_777&state={state}");
    let (code, complete_body) = peer
        .api(
            "POST",
            "api/login/oauth/complete",
            "",
            Some(json!({
                "accountId": "acct_a",
                "callbackUrl": callback_url,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{complete_body}");
    assert_no_secret_in_value(&complete_body, &[]);
    assert_eq!(complete_body["ok"], true);
    assert_eq!(host.accounts[0]["credential_revision"], 8);
    assert!(
        !host.calls.iter().any(|c| c.starts_with("host.http.do")),
        "unexpected direct http calls: {:?}",
        host.calls
    );
}

#[tokio::test]
async fn import_sends_through_the_chosen_proxy_and_deletes_staged_email_record() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![
        TEST_PASSWORD.to_owned(),
        TEST_TOTP.to_owned(),
        "test-admin-key".to_owned(),
    ];

    let mut peer = Peer::start(test_config()).await;

    let paste_text = format!(
        "team_new@example.com----{TEST_PASSWORD}----{TEST_TOTP}----team\n\
         acct_a@example.com----{TEST_PASSWORD}--------个人\n\
         team_new@example.com----{TEST_PASSWORD}----{TEST_TOTP}----team\n"
    );

    // 1. 先预览（apply = false），不写状态、不发请求
    let (code, preview) = peer
        .api(
            "POST",
            "api/login/paste",
            "",
            Some(json!({
                "text": paste_text,
                "apply": false,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{preview}");
    assert_no_secret_in_value(&preview, &["test-admin-key"]);
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["lines"], 3);
    assert_eq!(preview["created"], 1);
    assert_eq!(preview["updated"], 1);
    assert_eq!(preview["skipped"], 1);
    assert!(host.state.is_empty());
    assert!(host.seen_http.is_empty());

    // 2. apply = true 暂存到 email:<邮箱>:<kind>
    let (code, applied) = peer
        .api(
            "POST",
            "api/login/paste",
            "",
            Some(json!({
                "text": paste_text,
                "apply": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{applied}");
    assert_eq!(applied["applied"], true);
    let staged = host
        .get("login", "email:team_new@example.com:team")
        .expect("staged email record should exist before import");
    assert_eq!(staged["password"], TEST_PASSWORD);
    assert_eq!(staged["totp"], TEST_TOTP);

    // 3. 逐个导入新账号到 CPR：
    //    - 选了代理 proxy-acct_a：经 host.proxies.list 核对它启用
    //    - 再经管理接口 POST /api/admin/accounts/oauth/start（带 outboundProxyId，不带 accountId，name 为邮箱）
    //    - 经 host.http.proxy 按代理 ID 跑完登录步骤截获回调 URL（插件自己不调 /oauth/token）
    //    - 交给管理接口 POST /api/admin/accounts/oauth/complete 由 CPR 用该代理换码建号
    //    - 完成后把明文密码/2FA 存到新账号 ID 下，并用 host.state.delete 删掉 email:team_new@example.com:team 暂存记录
    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        status(200, json!({})),
        ok(json!({"token": "t1", "proofofwork": {"required": false}})),
        ok(json!({"page": {"type": "password"}})),
        ok(json!({"token": "t2", "proofofwork": {"required": false}})),
        redirect("http://127.0.0.1:1455/auth/callback?code=import_code_1&state=__OAUTH_STATE__"),
    ]);

    let (code, imported) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "team_new@example.com",
                "kind": "team",
                "proxyId": "proxy-acct_a",
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{imported}");
    assert_no_secret_in_value(&imported, &["test-admin-key"]);
    assert_eq!(imported["ok"], true);
    let new_id = imported["accountId"].as_str().unwrap();
    assert_eq!(new_id, "acct_created_2");
    assert_eq!(imported["kind"], "team");
    assert_eq!(imported["hasPassword"], true);
    assert_eq!(imported["hasTotp"], true);

    // 证明 1：管理接口只经宿主内部调用（假宿主断言了相对路径、不带 Key），且只调了这几条
    assert_eq!(
        host.cpr_admin_calls,
        vec![
            "POST /api/admin/accounts/oauth/start",
            "POST /api/admin/accounts/oauth/complete",
        ]
    );
    assert_eq!(host.cpr_oauth_starts.len(), 1);
    assert_eq!(
        host.cpr_oauth_starts[0],
        json!({
            "provider": "openai",
            "name": "team_new@example.com",
            "outboundProxyId": "proxy-acct_a",
        })
    );
    assert!(host.cpr_oauth_starts[0].get("accountId").is_none());
    // 登录请求全部按所选代理的 ID 发出，不借任何账号
    assert!(!host.seen_http.is_empty());
    assert!(
        host.seen_http
            .iter()
            .all(|r| r.proxy_id.as_deref() == Some("proxy-acct_a") && r.account_id.is_empty())
    );
    assert!(!host.calls.iter().any(|c| c == "host.http.account"));
    assert_eq!(host.cpr_oauth_completes.len(), 1);
    assert_eq!(host.cpr_oauth_completes[0]["provider"], "openai");
    assert_eq!(host.cpr_oauth_completes[0]["flowId"], "flow_1");
    assert!(
        host.cpr_oauth_completes[0]["callbackUrl"]
            .as_str()
            .unwrap()
            .contains("code=import_code_1")
    );

    // 证明 2：没有调用 host.auth.save Create
    assert!(
        !host.calls.iter().any(|c| c == "host.auth.save"),
        "import must not call host.auth.save: {:?}",
        host.calls
    );

    // 证明 3：确认明文凭据已关联保存到新账号 ID 下，且暂存的 email:<邮箱>:<kind> 键已被 host.state.delete 删除
    let saved = host
        .get("login", new_id)
        .expect("saved new account login record");
    assert_eq!(saved["password"], TEST_PASSWORD);
    assert_eq!(saved["totp"], TEST_TOTP);
    assert!(
        host.get("login", "email:team_new@example.com:team")
            .is_none(),
        "staged email: key must be deleted after import"
    );
    assert!(
        host.calls.iter().any(|c| c == "host.state.delete"),
        "expected host.state.delete call"
    );

    // 再次导入同一邮箱 + 类型时返回 already_in_source
    let (code, dup) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "team_new@example.com",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
                "kind": "team",
                "proxyId": "proxy-acct_a",
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 409, "{dup}");
    assert_eq!(dup["error"]["code"], "already_in_source");
}

async fn import(peer: &mut Peer, host: &mut FakeHost, proxy_id: &str) -> (u64, Value) {
    peer.api(
        "POST",
        "api/login/import",
        "",
        Some(json!({
            "email": "fresh@example.com",
            "password": TEST_PASSWORD,
            "kind": "personal",
            "proxyId": proxy_id,
        })),
        host,
    )
    .await
}

fn assert_nothing_sent(host: &FakeHost) {
    assert!(host.cpr_oauth_starts.is_empty());
    assert!(host.cpr_oauth_completes.is_empty());
    assert!(host.seen_http.is_empty());
    assert!(!host.calls.iter().any(|c| c == "host.auth.save"));
}

#[tokio::test]
async fn import_refuses_a_missing_or_disabled_proxy() {
    let mut host = FakeHost::new(&["acct_a", "acct_b"]);
    host.cpr_proxies[1].2 = false;
    let mut peer = Peer::start(test_config()).await;

    let (code, body) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({"email":"fresh@example.com", "kind":"personal", "password":TEST_PASSWORD})),
            &mut host,
        )
        .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body["error"]["code"], "proxy_missing");

    let (code, body) = import(&mut peer, &mut host, " ").await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body["error"]["code"], "proxy_missing");

    let (code, body) = import(&mut peer, &mut host, "proxy-acct_b").await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "proxy_unavailable");

    let (code, body) = import(&mut peer, &mut host, "proxy-gone").await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "proxy_unavailable");

    assert_nothing_sent(&host);
}

#[tokio::test]
async fn import_uses_explicit_direct_or_unbound_proxy_without_borrowing_an_account() {
    for proxy_id in ["", "proxy-new"] {
        let mut host = FakeHost::new(&[]);
        if !proxy_id.is_empty() {
            host.cpr_proxies
                .push((proxy_id.into(), "新代理".into(), true));
        }
        host.http.extend([
            redirect("https://auth.openai.com/log-in"),
            status(200, json!({})),
            ok(json!({"token": "t1", "proofofwork": {"required": false}})),
            ok(json!({"page": {"type": "password"}})),
            ok(json!({"token": "t2", "proofofwork": {"required": false}})),
            redirect("http://127.0.0.1:1455/auth/callback?code=new_code&state=__OAUTH_STATE__"),
        ]);
        let mut peer = Peer::start(test_config()).await;
        let (code, body) = import(&mut peer, &mut host, proxy_id).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(host.cpr_oauth_starts[0]["outboundProxyId"], proxy_id);
        assert_eq!(host.seen_http.len(), 6);
        let proxy = (!proxy_id.is_empty()).then_some(proxy_id);
        assert!(
            host.seen_http
                .iter()
                .all(|r| r.proxy_id.as_deref() == proxy && r.account_id.is_empty())
        );
        assert_eq!(
            host.calls
                .iter()
                .filter(|c| *c == "host.http.do_stream")
                .count(),
            if proxy.is_none() { 6 } else { 0 }
        );
        if proxy.is_none() {
            assert!(!host.calls.iter().any(|c| c == "host.proxies.list"));
        }
        assert_eq!(
            host.cpr_account_proxies[body["accountId"].as_str().unwrap()].as_deref(),
            proxy
        );
    }
}

#[tokio::test]
async fn import_reports_a_proxy_disabled_mid_login() {
    // 核对时还启用，发请求时宿主说已停用：不回退直连，报 proxy_unavailable
    let mut host = FakeHost::new(&["acct_a"]);
    host.cpr_proxies
        .push(("proxy-flaky".into(), "会停用的代理".into(), true));
    let mut peer = Peer::start(test_config()).await;
    // oauth/start 之后、第一条登录请求之前停用
    host.disable_proxy_before_http = Some("proxy-flaky".into());
    let (code, body) = import(&mut peer, &mut host, "proxy-flaky").await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "proxy_unavailable");
    assert!(host.seen_http.is_empty());
    assert!(host.cpr_oauth_completes.is_empty());
}

#[tokio::test]
async fn browser_login_completes_on_the_selected_egress() {
    for proxy_id in ["", "proxy-new"] {
        let mut host = FakeHost::new(&[]);
        if !proxy_id.is_empty() {
            host.cpr_proxies
                .push((proxy_id.into(), "新代理".into(), true));
        }
        let mut peer = Peer::start(test_config()).await;
        let (code, body) = peer
            .api(
                "POST",
                "api/login/oauth/start",
                "",
                Some(
                    json!({"email": "fresh@example.com", "kind": "personal", "proxyId": proxy_id}),
                ),
                &mut host,
            )
            .await;
        assert_eq!(code, 200, "{body}");
        // CPR 给的是桌面登录入口；回调地址要用它内层的 redirect_uri，而不是插件配置的 localhost
        assert!(
            body["authorizeUrl"]
                .as_str()
                .unwrap()
                .starts_with("https://chatgpt.com/codex/desktop-auth?authorize_url=")
        );
        assert_eq!(body["redirectUrl"], "http://127.0.0.1:1455/auth/callback");
        assert_eq!(host.cpr_oauth_starts[0]["outboundProxyId"], proxy_id);
        assert!(
            host.seen_http.is_empty(),
            "browser login sends nothing itself"
        );

        // 浏览器里登录完，把 127.0.0.1 的回调链接贴回来；state 取自内层链接
        let state = host.last_oauth_state.clone();
        let (code, done) = peer
        .api(
            "POST",
            "api/login/oauth/complete",
            "",
            Some(json!({
                "email": "fresh@example.com",
                "kind": "personal",
                "callbackUrl": format!("http://127.0.0.1:1455/auth/callback?code=browser_code&state={state}"),
            })),
            &mut host,
        )
        .await;
        assert_eq!(code, 200, "{done}");
        assert_eq!(host.cpr_oauth_completes.len(), 1);
        assert_eq!(
            host.cpr_account_proxies[done["accountId"].as_str().unwrap()].as_deref(),
            (!proxy_id.is_empty()).then_some(proxy_id),
        );
        assert!(
            host.seen_http.is_empty(),
            "browser login sends nothing itself"
        );
    }
}

#[tokio::test]
async fn proxy_list_comes_from_the_host_directory_without_addresses() {
    let mut host = FakeHost::new(&["acct_a", "acct_b"]);
    host.cpr_proxies[1].2 = false;
    host.cpr_proxies
        .push(("proxy-new".into(), "新代理".into(), true));
    let mut peer = Peer::start(test_config()).await;
    let (code, body) = peer
        .api("GET", "api/login/proxies", "", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body["proxies"],
        json!([
            {"id": "proxy-acct_a", "name": "代理 acct_a", "enabled": true},
            {"id": "proxy-acct_b", "name": "代理 acct_b", "enabled": false},
            {"id": "proxy-new", "name": "新代理", "enabled": true},
        ])
    );
    assert!(host.calls.iter().any(|c| c == "host.proxies.list"));
    assert!(
        host.cpr_admin_calls.is_empty(),
        "{:?}",
        host.cpr_admin_calls
    );
}

#[tokio::test]
async fn relogin_uses_the_account_egress_when_no_enabled_saved_proxy() {
    // acct_a 没绑代理（CPR 直连）；acct_b 绑的代理停用了（CPR 也改直连）：都经账号自己的 host.http.account
    let mut host = FakeHost::new(&["acct_a", "acct_b"]);
    host.cpr_account_proxies.insert("acct_a".into(), None);
    host.cpr_proxies[1].2 = false;
    let mut peer = Peer::start(test_config()).await;
    for id in ["acct_a", "acct_b"] {
        host.http.push_back(HttpReply {
            status: 403,
            headers: vec![("cf-mitigated".into(), b"challenge".to_vec())],
            body: b"<html>challenges.cloudflare.com</html>".to_vec(),
        });
        let (code, body) = peer
            .api(
                "POST",
                "api/login/run",
                "",
                Some(json!({"accountId": id, "password": TEST_PASSWORD})),
                &mut host,
            )
            .await;
        assert_eq!(code, 403, "{body}");
        let req = host.seen_http.last().unwrap();
        assert_eq!(req.account_id, id);
        assert_eq!(req.revision, 7);
        assert!(req.proxy_id.is_none());
    }
    assert!(!host.calls.iter().any(|c| c == "host.http.proxy"));
}

fn telegram_auto_login_config() -> Value {
    json!({
        "oauthRedirect": "http://localhost:1455/auth/callback",
        "probeMaintenanceEnabled": true,
        "fingerprintSyncHours": 0,
        "telegramEnabled": true,
        "telegramBotToken": "123456:abcdefghijklmnopqrstuvwxyz",
        "telegramChatId": "-10012345",
        "telegramThreadId": 42
    })
}

async fn save_and_enable_auto_login(peer: &mut Peer, host: &mut FakeHost) {
    let (code, body) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["account"]["autoLoginEnabled"], false);

    let (code, body) = peer
        .api(
            "POST",
            "api/login/auto-login",
            "",
            Some(json!({"accountId": "acct_a", "enabled": true})),
            host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["account"]["autoLoginEnabled"], true);
}

fn successful_oauth_replies(host: &mut FakeHost, account_id: &str) {
    let session_cookie_payload = base64_url_encode(
        &serde_json::to_vec(&json!({
            "client_auth_session": {
                "workspaces": [
                    {"id": format!("chatgpt-{account_id}"), "name": "Personal"}
                ]
            }
        }))
        .unwrap(),
    );
    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        HttpReply {
            status: 200,
            headers: vec![
                ("content-type".into(), b"text/html".to_vec()),
                ("set-cookie".into(), b"login_session=sess1; Path=/".to_vec()),
            ],
            body: b"<html>login</html>".to_vec(),
        },
        ok(json!({
            "token": "sentinel-1",
            "proofofwork": {"required": true, "seed": "seed1", "difficulty": "f"}
        })),
        ok(json!({
            "page": {"type": "password"},
            "continue_url": "/log-in/password"
        })),
        ok(json!({
            "token": "sentinel-2",
            "proofofwork": {"required": true, "seed": "seed2", "difficulty": "f"}
        })),
        ok(json!({
            "page": {"type": "mfa_challenge"},
            "mfa_factors": [{"id": "factor_totp_1", "factor_type": "totp"}]
        })),
        ok(json!({"ok": true})),
        HttpReply {
            status: 200,
            headers: vec![
                ("content-type".into(), b"application/json".to_vec()),
                (
                    "set-cookie".into(),
                    format!("oai-client-auth-session=s:{session_cookie_payload}.sig; Path=/")
                        .into_bytes(),
                ),
            ],
            body: serde_json::to_vec(&json!({
                "page": {"type": "consent"}
            }))
            .unwrap(),
        },
        redirect("http://127.0.0.1:1455/auth/callback?code=auto_code&state=__OAUTH_STATE__"),
    ]);
}

#[tokio::test]
async fn auto_relogin_runs_once_when_the_token_expires_and_pushes_the_result() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![
        TEST_PASSWORD.to_owned(),
        TEST_TOTP.to_owned(),
        NEW_ACCESS_TOKEN_SIG.to_owned(),
        NEW_REFRESH_TOKEN.to_owned(),
    ];
    let mut peer = Peer::start(telegram_auto_login_config()).await;
    save_and_enable_auto_login(&mut peer, &mut host).await;

    let now = cpr_chatgpt_account_panel::clock::now_ms();
    host.state.insert(
        ("history".into(), "acct_a/turnstate".into()),
        (
            json!({"runs":[{
                "id":"old-401","model":"gpt-6-astra","trigger":"auto",
                "started_ms":now-10000,"finished_ms":now-9000,
                "status":"failed","reason":"上游 unauthorized（HTTP 401）","detail":true
            }]}),
            1,
        ),
    );
    host.state.insert(
        ("runs".into(), "old-401".into()),
        (
            json!({
                "id":"old-401","account_id":"acct_a","method":"turnstate",
                "model":"gpt-6-astra","trigger":"auto",
                "started_ms":now-10000,"finished_ms":now-9000,"status":"failed",
                "error":{"status":401,"kind":"unauthorized","message":"access token expired"}
            }),
            1,
        ),
    );
    host.accounts[0]["access_token_expires_at_ms"] =
        json!(cpr_chatgpt_account_panel::clock::now_ms() - 1);
    host.saved_credentials.insert(
        "acct_a".into(),
        json!({
            "name": "name-acct_a",
            "authentication_kind": "oauth",
            "material": {
                "schema_version": 1,
                "installation_id": "11111111-1111-4111-8111-111111111111",
                "access_token": TOKEN,
                "refresh_token": "secret-refresh-token",
                "cookies": [{"name": "__Secure-next-auth.session-token", "value": "expired-session", "domain": "chatgpt.com", "path": "/", "host_only": false, "secure": true}],
            },
            "email": "acct_a@example.com",
            "upstream_user_id": "user-a",
            "upstream_account_id": "chatgpt-acct_a",
            "plan_type": "plus",
            "has_refresh_token": true,
            "access_token_expires_at_ms": cpr_chatgpt_account_panel::clock::now_ms() - 1,
            "next_refresh_at_ms": null,
        }),
    );
    successful_oauth_replies(&mut host, "acct_a");
    host.http
        .push_back(ok(json!({"ok": true, "result": {"message_id": 1}})));

    peer.reconcile(&mut host).await;

    assert_eq!(host.accounts[0]["credential_revision"], 9);
    assert_eq!(host.accounts[0]["credential_state"], "ready");
    assert_eq!(host.cpr_oauth_starts.len(), 1);
    assert_eq!(host.cpr_oauth_starts[0]["accountId"], "acct_a");
    assert_eq!(host.cpr_oauth_completes.len(), 1);
    assert_eq!(
        host.saved_credentials["acct_a"]["material"]["cookies"],
        json!([])
    );
    let login_record = host.get("login", "acct_a").unwrap();
    assert_eq!(login_record["autoLoginEnabled"], true);
    assert_eq!(login_record["autoLoginLast"]["success"], true);
    assert!(
        login_record["autoLoginLast"]["trigger"]
            .as_str()
            .unwrap()
            .contains("访问令牌已过期")
    );
    let telegram = host
        .seen_http
        .iter()
        .find(|request| request.url.contains("api.telegram.org"))
        .expect("auto-login result notification");
    let sent: Value = serde_json::from_slice(&telegram.body).unwrap();
    let text = sent["text"].as_str().unwrap();
    assert!(text.contains("自动重登成功"), "{text}");
    assert!(text.contains("访问令牌已过期"), "{text}");
    assert_no_secret_in_value(&sent, &[]);
    assert!(
        host.get("history", "acct_a/turnstate")
            .unwrap()
            .get("notifications")
            .is_none()
    );

    let seen_before = host.seen_http.len();
    peer.reconcile(&mut host).await;
    assert_eq!(
        host.seen_http.len(),
        seen_before,
        "a completed auto-login must not repeat for the same credential"
    );
}

#[tokio::test]
async fn auto_relogin_failure_is_latched_and_pushed_to_telegram() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![TEST_PASSWORD.to_owned(), TEST_TOTP.to_owned()];
    let mut peer = Peer::start(telegram_auto_login_config()).await;
    save_and_enable_auto_login(&mut peer, &mut host).await;

    host.accounts[0]["credential_state"] = json!("expired");
    host.http
        .push_back(status(401, json!({"detail": "login rejected"})));
    host.http
        .push_back(ok(json!({"ok": true, "result": {"message_id": 2}})));

    peer.reconcile(&mut host).await;

    let login_record = host.get("login", "acct_a").unwrap();
    assert_eq!(login_record["autoLoginEnabled"], true);
    assert_eq!(login_record["autoLoginLast"]["success"], false);
    assert!(
        login_record["autoLoginLast"]["error"]
            .as_str()
            .unwrap()
            .contains("login_rejected")
    );
    let telegram = host
        .seen_http
        .iter()
        .find(|request| request.url.contains("api.telegram.org"))
        .expect("auto-login failure notification");
    let sent: Value = serde_json::from_slice(&telegram.body).unwrap();
    let text = sent["text"].as_str().unwrap();
    assert!(text.contains("自动重登失败"), "{text}");
    assert!(text.contains("本次失效周期不会再次自动尝试"), "{text}");
    assert_no_secret_in_value(&sent, &[]);

    let seen_before = host.seen_http.len();
    peer.reconcile(&mut host).await;
    assert_eq!(
        host.seen_http.len(),
        seen_before,
        "a failed credential cycle must not retry every maintenance round"
    );
}

#[tokio::test]
async fn a_recent_probe_401_triggers_one_auto_relogin_attempt() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(telegram_auto_login_config()).await;
    save_and_enable_auto_login(&mut peer, &mut host).await;

    let now = cpr_chatgpt_account_panel::clock::now_ms();
    host.state.insert(
        ("history".into(), "acct_a/turnstate".into()),
        (
            json!({"runs":[{
                "id":"probe-401","model":"gpt-6-astra","trigger":"auto",
                "started_ms":now-10000,"finished_ms":now-9000,
                "status":"failed","reason":"上游 unauthorized（HTTP 401）","detail":true
            }]}),
            1,
        ),
    );
    host.state.insert(
        ("runs".into(), "probe-401".into()),
        (
            json!({
                "id":"probe-401","account_id":"acct_a","method":"turnstate",
                "model":"gpt-6-astra","trigger":"auto",
                "started_ms":now-10000,"finished_ms":now-9000,"status":"failed",
                "error":{"status":401,"kind":"unauthorized","message":"access token expired"}
            }),
            1,
        ),
    );
    host.http
        .push_back(status(401, json!({"detail": "login rejected"})));
    host.http
        .push_back(ok(json!({"ok": true, "result": {"message_id": 3}})));

    peer.reconcile(&mut host).await;

    let login_record = host.get("login", "acct_a").unwrap();
    assert_eq!(
        login_record["autoLoginTriggerKey"], "unauthorized:7",
        "{login_record}"
    );
    assert!(
        login_record["autoLoginLast"]["trigger"]
            .as_str()
            .unwrap()
            .contains("探测请求返回 401")
    );
    let telegram = host
        .seen_http
        .iter()
        .find(|request| request.url.contains("api.telegram.org"))
        .expect("401 auto-login notification");
    let sent: Value = serde_json::from_slice(&telegram.body).unwrap();
    assert!(sent["text"].as_str().unwrap().contains("探测请求返回 401"));
}

#[tokio::test]
async fn an_api_401_is_remembered_and_triggers_on_the_next_maintenance_round() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(telegram_auto_login_config()).await;
    save_and_enable_auto_login(&mut peer, &mut host).await;

    host.http
        .push_back(status(401, json!({"detail": "token revoked"})));
    let (code, body) = peer
        .api("GET", "api/usage", "id=acct_a&days=7", None, &mut host)
        .await;
    assert_eq!(code, 502, "{body}");
    let signal = &host.get("login", "acct_a").unwrap()["autoLoginSignal"];
    assert_eq!(signal["code"], "oauth_unauthorized", "{signal}");
    assert_eq!(
        signal["message"],
        "ChatGPT 拒绝了当前 OAuth 凭据，请检查 CPR 里的账号授权"
    );

    host.http
        .push_back(status(401, json!({"detail": "login rejected"})));
    host.http
        .push_back(ok(json!({"ok": true, "result": {"message_id": 4}})));
    peer.reconcile(&mut host).await;

    let login_record = host.get("login", "acct_a").unwrap();
    assert!(login_record.get("autoLoginSignal").is_none());
    assert_eq!(login_record["autoLoginTriggerKey"], "api_unauthorized:7");
    assert!(
        login_record["autoLoginLast"]["trigger"]
            .as_str()
            .unwrap()
            .contains("ChatGPT 查询返回 401")
    );
}

#[tokio::test]
async fn login_progress_endpoint_and_error_stages_are_reported() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.forbidden_secrets = vec![TEST_PASSWORD.to_owned()];
    let mut peer = Peer::start(test_config()).await;

    let (code, idle_one) = peer
        .api("GET", "api/login/progress", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{idle_one}");
    assert_eq!(idle_one, json!({ "progress": Value::Null }));

    let (code, idle_all) = peer
        .api("GET", "api/login/progress", "", None, &mut host)
        .await;
    assert_eq!(code, 200, "{idle_all}");
    assert_eq!(idle_all, json!({ "items": [] }));

    // 密码阶段被拒绝时应返回 details.stage == "password"，并清理进行中进度
    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        HttpReply {
            status: 200,
            headers: vec![("content-type".into(), b"text/html".to_vec())],
            body: b"<html>login</html>".to_vec(),
        },
        ok(json!({ "token": "t1", "proofofwork": { "required": false } })),
        ok(json!({ "page": { "type": "password" } })),
        ok(json!({ "token": "t2", "proofofwork": { "required": false } })),
        ok(json!({ "page": { "type": "password" } })),
    ]);

    let (code, err_body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 401, "{err_body}");
    assert_eq!(err_body["error"]["code"], "password_rejected");
    assert_eq!(err_body["error"]["details"]["stage"], "password");
    assert_no_secret_in_value(&err_body, &[]);

    let (code, after_err) = peer
        .api("GET", "api/login/progress", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{after_err}");
    assert_eq!(after_err, json!({ "progress": Value::Null }));
}

#[tokio::test]
async fn batch_auto_login_skips_accounts_without_password_and_preserves_latches() {
    let mut host = FakeHost::new(&["acct_a", "acct_b", "acct_c", "acct_d"]);
    host.forbidden_secrets = vec![TEST_PASSWORD.to_owned(), TEST_TOTP.to_owned()];
    let mut peer = Peer::start(test_config()).await;

    for (id, totp) in [
        ("acct_a", Some(TEST_TOTP)),
        ("acct_b", None),
        ("acct_d", None),
    ] {
        let mut payload = json!({
            "accountId": id,
            "password": TEST_PASSWORD,
        });
        if let Some(secret) = totp {
            payload["totp"] = json!(secret);
        }
        let (code, body) = peer
            .api(
                "POST",
                "api/login/credentials",
                "",
                Some(payload),
                &mut host,
            )
            .await;
        assert_eq!(code, 200, "{body}");
    }

    let (code, body) = peer
        .api(
            "POST",
            "api/login/auto-login",
            "",
            Some(json!({"accountId": "acct_b", "enabled": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");

    // acct_a 关闭状态但带有遗留信号；acct_b 已开启且带有当前凭据周期的锁定键
    {
        let (rec_a, _) = host
            .state
            .get_mut(&("login".to_owned(), "acct_a".to_owned()))
            .unwrap();
        rec_a["autoLoginTriggerKey"] = json!("credential_state:7:expired");
        rec_a["autoLoginSignal"] =
            json!({"atMs": 123, "code": "token_revoked", "message": "expired"});

        let (rec_b, _) = host
            .state
            .get_mut(&("login".to_owned(), "acct_b".to_owned()))
            .unwrap();
        rec_b["autoLoginTriggerKey"] = json!("unauthorized:7");
        rec_b["autoLoginSignal"] = json!({"atMs": 456, "code": "unauthorized", "message": "401"});
    }

    // 1. 批量开启 ["acct_a", "acct_b", "acct_c"]
    let puts_before = host
        .calls
        .iter()
        .filter(|c| c.as_str() == "host.state.put")
        .count();
    let calls_before = host.calls.len();
    let (code, body) = peer
        .api(
            "POST",
            "api/login/auto-login/batch",
            "",
            Some(json!({"accountIds": ["acct_a", "acct_b", "acct_c"], "enabled": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "enabled": true,
            "updated": 2,
            "changed": 1,
            "unchanged": 1,
            "skipped": 1,
            "skippedNoPassword": 1,
            "skippedAccountIds": ["acct_c"],
        })
    );
    assert_no_secret_in_value(&body, &[]);

    let rec_a = host.get("login", "acct_a").unwrap();
    assert_eq!(rec_a["autoLoginEnabled"], true);
    assert!(rec_a.get("autoLoginTriggerKey").is_none(), "{rec_a}");
    assert!(rec_a.get("autoLoginSignal").is_none(), "{rec_a}");

    let rec_b = host.get("login", "acct_b").unwrap();
    assert_eq!(rec_b["autoLoginEnabled"], true);
    assert_eq!(rec_b["autoLoginTriggerKey"], "unauthorized:7");
    assert_eq!(rec_b["autoLoginSignal"]["code"], "unauthorized");

    assert!(host.get("login", "acct_c").is_none());
    assert_eq!(
        host.get("login", "acct_d").unwrap()["autoLoginEnabled"],
        false
    );

    let puts_after = host
        .calls
        .iter()
        .filter(|c| c.as_str() == "host.state.put")
        .count();
    assert_eq!(puts_after - puts_before, 1);
    assert!(
        !host.calls[calls_before..]
            .iter()
            .any(|c| c == "host.auth.get" || c.starts_with("host.http."))
    );

    // 2. 批量关闭 ["acct_a", "acct_b", "acct_c"]
    let puts_before = host
        .calls
        .iter()
        .filter(|c| c.as_str() == "host.state.put")
        .count();
    let (code, body) = peer
        .api(
            "POST",
            "api/login/auto-login/batch",
            "",
            Some(json!({"accountIds": ["acct_a", "acct_b", "acct_c"], "enabled": false})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "enabled": false,
            "updated": 3,
            "changed": 2,
            "unchanged": 1,
            "skipped": 0,
            "skippedNoPassword": 0,
            "skippedAccountIds": [],
        })
    );
    assert_eq!(
        host.get("login", "acct_a").unwrap()["autoLoginEnabled"],
        false
    );
    assert_eq!(
        host.get("login", "acct_b").unwrap()["autoLoginEnabled"],
        false
    );
    assert!(host.get("login", "acct_c").is_none());
    let puts_after = host
        .calls
        .iter()
        .filter(|c| c.as_str() == "host.state.put")
        .count();
    assert_eq!(puts_after - puts_before, 2);

    let (code, status_a) = peer
        .api("GET", "api/login/status", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{status_a}");
    assert_eq!(status_a["account"]["hasPassword"], true);
    assert_eq!(status_a["account"]["hasTotp"], true);
    assert_eq!(status_a["account"]["autoLoginEnabled"], false);

    let (code, status_b) = peer
        .api("GET", "api/login/status", "id=acct_b", None, &mut host)
        .await;
    assert_eq!(code, 200, "{status_b}");
    assert_eq!(status_b["account"]["hasPassword"], true);
    assert_eq!(status_b["account"]["autoLoginEnabled"], false);

    // 3. 全部未存密码时开启不写盘
    let puts_before = host
        .calls
        .iter()
        .filter(|c| c.as_str() == "host.state.put")
        .count();
    let (code, body) = peer
        .api(
            "POST",
            "api/login/auto-login/batch",
            "",
            Some(json!({"accountIds": ["acct_c"], "enabled": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "enabled": true,
            "updated": 0,
            "changed": 0,
            "unchanged": 0,
            "skipped": 1,
            "skippedNoPassword": 1,
            "skippedAccountIds": ["acct_c"],
        })
    );
    let puts_after = host
        .calls
        .iter()
        .filter(|c| c.as_str() == "host.state.put")
        .count();
    assert_eq!(puts_after - puts_before, 0);
}

#[tokio::test]
async fn invalid_batch_auto_login_changes_nothing() {
    let mut host = FakeHost::new(&["acct_a", "acct_b"]);
    host.accounts[1]["authentication_kind"] = json!("apikey");
    let mut peer = Peer::start(test_config()).await;

    for request in [
        json!({"accountIds": [], "enabled": true}),
        json!({"accountIds": vec!["acct_a"; 201], "enabled": true}),
        json!({"accountIds": ["acct_a", "acct_a"], "enabled": true}),
        json!({"accountIds": [""], "enabled": true}),
        json!({"accountIds": [" acct_a "], "enabled": true}),
        json!({"accountIds": ["acct_a"]}),
        json!({"accountIds": ["acct_a"], "enabled": true, "extra": true}),
        json!({"accountIds": ["acct_a", "missing"], "enabled": true}),
        json!({"accountIds": ["acct_a", "acct_b"], "enabled": true}),
    ] {
        let (code, body) = peer
            .api(
                "POST",
                "api/login/auto-login/batch",
                "",
                Some(request.clone()),
                &mut host,
            )
            .await;
        assert_eq!(code, 400, "{request}: {body}");
    }
    assert!(!host.calls.iter().any(|c| c == "host.state.put"));
}

fn push_password_login_flow(host: &mut FakeHost) {
    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        status(200, json!({})),
        ok(json!({"token": "t1", "proofofwork": {"required": false}})),
        ok(json!({"page": {"type": "password"}})),
        ok(json!({"token": "t2", "proofofwork": {"required": false}})),
        redirect("http://127.0.0.1:1455/auth/callback?code=new_code&state=__OAUTH_STATE__"),
    ]);
}

#[tokio::test]
async fn import_assigns_selected_groups_and_enables_auto_login() {
    let mut host = FakeHost::new(&[]);
    host.cpr_proxies
        .push(("proxy-new".into(), "新代理".into(), true));
    host.cpr_groups = vec![
        json!({"id": "grp_prod", "name": "主力池", "color": "#22C55EFF", "enabled": true}),
        json!({"id": "grp_bak", "name": "备用组", "color": "#3B82F6FF", "enabled": false}),
    ];
    push_password_login_flow(&mut host);

    let mut peer = Peer::start(test_config()).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "fresh-grouped@example.com",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
                "kind": "personal",
                "proxyId": "proxy-new",
                "groupIds": ["grp_prod", "grp_bak", "grp_prod"],
                "autoLoginEnabled": true,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let account_id = body["accountId"].as_str().unwrap().to_owned();
    assert_eq!(body["autoLoginEnabled"], true);
    assert_eq!(body["groupIds"], json!(["grp_prod", "grp_bak"]));
    assert!(body.get("groupWarning").is_none());
    assert_eq!(
        host.cpr_account_groups.get(&account_id),
        Some(&vec!["grp_prod".to_owned(), "grp_bak".to_owned()])
    );
    assert_eq!(host.cpr_batch_update_calls.len(), 1);
    assert_eq!(
        host.get("login", &account_id).unwrap()["autoLoginEnabled"],
        true
    );

    let (code, status_res) = peer
        .api(
            "GET",
            "api/login/status",
            &format!("id={account_id}"),
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{status_res}");
    assert_eq!(status_res["account"]["hasPassword"], true);
    assert_eq!(status_res["account"]["hasTotp"], true);
    assert_eq!(status_res["account"]["autoLoginEnabled"], true);
}

#[tokio::test]
async fn import_rejects_missing_group_before_login_and_warns_when_batch_update_fails() {
    // 1. 分组不存在时在发起上游登录前直接返回 409
    let mut host = FakeHost::new(&[]);
    host.cpr_groups =
        vec![json!({"id": "grp_prod", "name": "主力池", "color": "#22C55EFF", "enabled": true})];
    let mut peer = Peer::start(test_config()).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "fresh@example.com",
                "password": TEST_PASSWORD,
                "kind": "personal",
                "proxyId": "",
                "groupIds": ["grp_missing"],
                "autoLoginEnabled": true,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "group_unavailable");
    assert_nothing_sent(&host);
    assert!(host.cpr_oauth_starts.is_empty());

    // 2. 建号成功后 batch-update 失败不回滚已保存账号，返回 groupWarning
    host.cpr_batch_update_fail = true;
    push_password_login_flow(&mut host);
    let (code, body) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "fresh-warn@example.com",
                "password": TEST_PASSWORD,
                "kind": "personal",
                "proxyId": "",
                "groupIds": ["grp_prod"],
                "autoLoginEnabled": true,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let account_id = body["accountId"].as_str().unwrap();
    assert_eq!(body["autoLoginEnabled"], true);
    assert_eq!(body["groupIds"], json!([]));
    assert!(body["groupWarning"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(
        host.get("login", account_id).unwrap()["autoLoginEnabled"],
        true
    );
}

#[tokio::test]
async fn import_replace_existing_preserves_groups_and_existing_auto_login() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.accounts[0]["plan_type"] = json!("plus");
    host.cpr_account_proxies.insert("acct_a".into(), None);
    host.cpr_groups =
        vec![json!({"id": "grp_prod", "name": "主力池", "color": "#22C55EFF", "enabled": true})];
    host.cpr_account_groups
        .insert("acct_a".into(), vec!["grp_keep".into()]);
    let mut peer = Peer::start(test_config()).await;

    // 先手动打开 acct_a 原有的自动重登
    save_and_enable_auto_login(&mut peer, &mut host).await;
    assert_eq!(
        host.get("login", "acct_a").unwrap()["autoLoginEnabled"],
        true
    );

    // 1. 覆盖重登时未传/未勾选 autoLoginEnabled，不得关闭原有自动重登，且不调用 batch-update
    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        status(200, json!({})),
        ok(json!({"token": "t1", "proofofwork": {"required": false}})),
        ok(json!({"page": {"type": "password"}})),
        ok(json!({"token": "t2", "proofofwork": {"required": false}})),
        redirect("http://127.0.0.1:1455/auth/callback?code=c1&state=__OAUTH_STATE__"),
    ]);
    let (code, body) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "acct_a@example.com",
                "password": TEST_PASSWORD,
                "kind": "personal",
                "groupIds": ["grp_prod"],
                "autoLoginEnabled": false,
                "replaceExisting": true,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["account"]["autoLoginEnabled"], true);
    assert!(host.cpr_batch_update_calls.is_empty());
    assert_eq!(
        host.cpr_account_groups.get("acct_a"),
        Some(&vec!["grp_keep".to_owned()])
    );

    // 2. 把 acct_a 的自动重登关闭后，覆盖重登勾选 autoLoginEnabled: true 会重新开启它（仍不改分组）
    let (code, _) = peer
        .api(
            "POST",
            "api/login/auto-login",
            "",
            Some(json!({"accountId": "acct_a", "enabled": false})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);
    host.http.extend([
        redirect("https://auth.openai.com/log-in"),
        status(200, json!({})),
        ok(json!({"token": "t1", "proofofwork": {"required": false}})),
        ok(json!({"page": {"type": "password"}})),
        ok(json!({"token": "t2", "proofofwork": {"required": false}})),
        redirect("http://127.0.0.1:1455/auth/callback?code=c2&state=__OAUTH_STATE__"),
    ]);
    let (code, body) = peer
        .api(
            "POST",
            "api/login/import",
            "",
            Some(json!({
                "email": "acct_a@example.com",
                "password": TEST_PASSWORD,
                "kind": "personal",
                "groupIds": ["grp_prod"],
                "autoLoginEnabled": true,
                "replaceExisting": true,
                "saveCredentials": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["account"]["autoLoginEnabled"], true);
    assert_eq!(
        host.get("login", "acct_a").unwrap()["autoLoginEnabled"],
        true
    );
    assert!(host.cpr_batch_update_calls.is_empty());
}

#[tokio::test]
async fn browser_login_saves_groups_credentials_and_auto_login() {
    let mut host = FakeHost::new(&[]);
    host.cpr_proxies
        .push(("proxy-new".into(), "新代理".into(), true));
    host.cpr_groups =
        vec![json!({"id": "grp_prod", "name": "主力池", "color": "#22C55EFF", "enabled": true})];
    let mut peer = Peer::start(test_config()).await;

    let (code, start) = peer
        .api(
            "POST",
            "api/login/oauth/start",
            "",
            Some(json!({
                "email": "manual-grouped@example.com",
                "kind": "personal",
                "proxyId": "proxy-new",
                "groupIds": ["grp_prod"],
                "autoLoginEnabled": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{start}");

    let state = host.last_oauth_state.clone();
    let (code, done) = peer
        .api(
            "POST",
            "api/login/oauth/complete",
            "",
            Some(json!({
                "email": "manual-grouped@example.com",
                "kind": "personal",
                "callbackUrl": format!("http://127.0.0.1:1455/auth/callback?code=browser_code&state={state}"),
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
                "autoLoginEnabled": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{done}");
    let account_id = done["accountId"].as_str().unwrap();
    assert_eq!(done["hasPassword"], true);
    assert_eq!(done["hasTotp"], true);
    assert_eq!(done["autoLoginEnabled"], true);
    assert_eq!(done["groupIds"], json!(["grp_prod"]));
    assert_eq!(
        host.cpr_account_groups.get(account_id),
        Some(&vec!["grp_prod".to_owned()])
    );
    let stored = host.get("login", account_id).unwrap();
    assert_eq!(stored["password"], TEST_PASSWORD);
    assert_eq!(stored["totp"], TEST_TOTP);
    assert_eq!(stored["autoLoginEnabled"], true);
}

#[tokio::test]
async fn relogin_on_errored_direct_account_refreshes_revision_after_credential_repair() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.cpr_expected_credential_schema = Some(2);
    // 模拟之前出错的直连账号：凭据处于 expired、没有绑代理、缺少 schema_version/installation_id、
    // 带着无效 cookie 且可选字段是空字符串（旧版本曾写入），且本地记录里残留 lastError
    host.cpr_account_proxies.insert("acct_a".into(), None);
    host.accounts[0]["credential_state"] = json!("expired");
    host.saved_credentials.insert(
        "acct_a".into(),
        json!({
            "name": "name-acct_a",
            "authentication_kind": "oauth",
            "material": {
                "access_token": TOKEN,
                "refresh_token": "secret-refresh-token",
                "cookies": [
                    {"name": "", "value": "broken"},
                    {"name": "valid_cookie", "value": "v1", "domain": "chatgpt.com", "path": "/", "host_only": false, "secure": true}
                ]
            },
            "email": "  ",
            "upstream_user_id": "",
            "upstream_account_id": "",
            "plan_type": "",
            "has_refresh_token": true,
            "access_token_expires_at_ms": 4_102_444_800_000_i64,
            "next_refresh_at_ms": null,
        }),
    );

    let mut peer = Peer::start(test_config()).await;
    let (code, _) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);

    // 写入历史登录错误，确保不影响后续重登并在成功后清空
    let mut rec = host.get("login", "acct_a").unwrap().clone();
    rec["lastError"] = json!({
        "stage": "connect",
        "code": "network",
        "message": "previous failure",
        "atMs": 1_700_000_000_000_i64
    });
    host.state
        .insert(("login".into(), "acct_a".into()), (rec, 2));

    successful_oauth_replies(&mut host, "acct_a");

    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "relogin failed: {body}");
    assert_eq!(body["ok"], true);
    assert!(body["account"]["lastError"].is_null());

    // 关键回归断言：ensure_valid_installation_id 会使凭据版本 7 -> 8，
    // 直连账号后续通过 host.http.account 发登录请求时必须使用新版本 8，而不是陈旧的版本 7
    assert!(!host.seen_http.is_empty());
    for req in &host.seen_http {
        assert_eq!(req.account_id, "acct_a");
        assert_eq!(req.revision, 8);
    }

    // 写回 CPR 的元数据中，空字符串已规范化为 None，且残留 cookie 已在登录后清零
    let saved = host.saved_credentials.get("acct_a").unwrap();
    assert_eq!(saved["material"]["schema_version"], 2);
    assert_eq!(saved["material"]["cookies"], json!([]));
    assert!(saved["upstream_user_id"].is_null());
}

#[tokio::test]
async fn relogin_reports_oauth_start_stage_when_cpr_admin_denies_request() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(test_config()).await;
    let (code, _) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);

    host.cpr_admin_denied = true;
    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host,
        )
        .await;
    assert_eq!(code, 424, "{body}");
    assert_eq!(body["error"]["code"], "admin_error");
    assert_eq!(body["error"]["details"]["stage"], "oauth_start");
}

#[tokio::test]
async fn relogin_preserves_schema_version_2_on_cpr_3_65_and_auto_recovers_poisoned_v1() {
    // 场景 A：已带 schema_version=2 的账号重登前绝不能被降级成 1
    let mut host = FakeHost::new(&["acct_a"]);
    host.cpr_expected_credential_schema = Some(2);
    host.accounts[0]["credential_state"] = json!("expired");
    host.saved_credentials.insert(
        "acct_a".into(),
        json!({
            "name": "name-acct_a",
            "authentication_kind": "oauth",
            "material": {
                "schema_version": 2,
                "installation_id": "invalid-id-needs-repair",
                "access_token": TOKEN,
                "refresh_token": "secret-refresh-token",
            },
            "email": "acct_a@example.com",
            "upstream_user_id": null,
            "upstream_account_id": "chatgpt-acct_a",
            "plan_type": "plus",
            "has_refresh_token": true,
            "access_token_expires_at_ms": 4_102_444_800_000_i64,
            "next_refresh_at_ms": null,
        }),
    );

    let mut peer = Peer::start(test_config()).await;
    let (code, _) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);

    successful_oauth_replies(&mut host, "acct_a");
    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "relogin on schema_version=2 failed: {body}");
    assert_eq!(
        host.saved_credentials["acct_a"]["material"]["schema_version"],
        2
    );

    // 场景 B：模拟已被旧版插件写坏成 schema_version=1 的账号，在 CPR 3.65+ 下自动自愈升级到 2 并完成重登
    let mut host_v1 = FakeHost::new(&["acct_a"]);
    host_v1.cpr_expected_credential_schema = Some(2);
    host_v1.cpr_account_proxies.insert("acct_a".into(), None);
    host_v1.accounts[0]["credential_state"] = json!("expired");
    let mut peer_v1 = Peer::start(test_config()).await;
    let (code, _) = peer_v1
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host_v1,
        )
        .await;
    assert_eq!(code, 200);
    successful_oauth_replies(&mut host_v1, "acct_a");

    let (code, body) = peer_v1
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host_v1,
        )
        .await;
    assert_eq!(code, 200, "poisoned v1 recovery failed: {body}");
    assert_eq!(
        host_v1.cpr_oauth_starts.len(),
        2,
        "should retry oauth/start once after upgrading schema_version 1 -> 2"
    );
    assert_eq!(
        host_v1.saved_credentials["acct_a"]["material"]["schema_version"],
        2
    );
    // 升级 schema_version 使 revision 7 -> 8，直连后续请求使用新版本 8
    assert!(!host_v1.seen_http.is_empty());
    for req in &host_v1.seen_http {
        assert_eq!(req.revision, 8);
    }
}

#[tokio::test]
async fn relogin_forwards_cpr_400_instead_of_502_when_oauth_start_rejects() {
    let mut host = FakeHost::new(&["acct_a"]);
    // 模拟不可通过 1<->2 恢复的凭据拒绝（例如 CPR 期望 99）
    host.cpr_expected_credential_schema = Some(99);
    let mut peer = Peer::start(test_config()).await;
    let (code, _) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);

    let (code, body) = peer
        .api(
            "POST",
            "api/login/run",
            "",
            Some(json!({"accountId": "acct_a"})),
            &mut host,
        )
        .await;
    assert_eq!(code, 400, "must preserve 400 instead of 502: {body}");
    assert_eq!(body["error"]["code"], "admin_error");
    assert_eq!(body["error"]["details"]["stage"], "oauth_start");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("授权返回的凭据无效"),
        "{body}"
    );
    // 重试失败后应还原回原 schema_version=1
    assert_eq!(
        host.saved_credentials["acct_a"]["material"]["schema_version"],
        1
    );
}

#[tokio::test]
async fn auto_relogin_prefers_cpr_refresh_on_token_expired_before_password_login() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.cpr_refresh_succeeds = true;
    host.accounts[0]["access_token_expires_at_ms"] = json!(1_i64);
    host.accounts[0]["has_refresh_token"] = json!(true);
    let mut peer = Peer::start(json!({
        "probeMaintenanceEnabled": true,
        "fingerprintSyncHours": 0,
        "telegramEnabled": true,
        "telegramBotToken": "123456:ABCDEF_secret_token",
        "telegramChatId": "-100123456",
    }))
    .await;

    let (code, _) = peer
        .api(
            "POST",
            "api/login/credentials",
            "",
            Some(json!({
                "accountId": "acct_a",
                "password": TEST_PASSWORD,
                "totp": TEST_TOTP,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);
    let (code, _) = peer
        .api(
            "POST",
            "api/login/auto-login",
            "",
            Some(json!({
                "accountId": "acct_a",
                "enabled": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200);

    // 预期只发一次 Telegram 通知，不发起任何 auth.openai.com 登录请求
    host.http
        .push_back(ok(json!({"ok": true, "result": {"message_id": 1}})));
    peer.reconcile(&mut host).await;

    assert_eq!(host.cpr_refresh_calls, vec!["acct_a"]);
    assert!(
        host.cpr_oauth_starts.is_empty(),
        "successful CPR refresh must skip full OAuth relogin"
    );
    assert!(
        host.seen_http
            .iter()
            .all(|r| r.url.contains("api.telegram.org")),
        "no OpenAI auth HTTP calls should occur when CPR refresh succeeds"
    );
    let tg_text = serde_json::from_slice::<Value>(&host.seen_http[0].body).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        tg_text.contains("自动重登成功") && tg_text.contains("已通过 CPR 刷新令牌恢复"),
        "{tg_text}"
    );

    let (code, status) = peer
        .api("GET", "api/login/status", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{status}");
    assert_eq!(status["account"]["autoLoginLast"]["success"], true);
    assert!(
        status["account"]["autoLoginLast"]["trigger"]
            .as_str()
            .unwrap()
            .contains("已通过 CPR 刷新令牌恢复")
    );

    // 下一轮维护不应重复刷新
    peer.reconcile(&mut host).await;
    assert_eq!(host.cpr_refresh_calls.len(), 1);
}
