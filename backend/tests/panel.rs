mod support;

use serde_json::{Value, json};
use support::{FakeHost, Peer, TOKEN, ok, status};

use cpr_chatgpt_account_panel::{PLUGIN_ID, config::Config, manifest, plugin};

#[test]
fn manifest_and_handlers_agree() {
    assert_eq!(manifest().unwrap().plugin_id().unwrap(), PLUGIN_ID);
    plugin(Config::default()).unwrap();
}

fn today() -> String {
    let ms = cpr_chatgpt_account_panel::clock::now_ms();
    cpr_chatgpt_account_panel::clock::date_of(ms)
}

fn limits(account: &str) -> Value {
    json!({"account_id": account, "plan_type": "plus", "rate_limit": {"allowed": true, "limit_reached": false,
        "primary_window": {"used_percent": 12, "limit_window_seconds": 18000, "reset_at": 1_900_000_000},
        "secondary_window": {"used_percent": 93, "limit_window_seconds": 604_800, "reset_at": 1_900_500_000}}})
}

fn profile() -> Value {
    json!({"stats": {"lifetime_tokens": 1000, "daily_usage_buckets": [{"start_date": today(), "tokens": 300}]}})
}

fn breakdown(work: f64) -> Value {
    json!({"units": "relative", "data": [{"date": today(), "attribution": [
        {"surface": "desktop_app", "thread_source": "user", "model": "gpt-5", "value": 3.0},
        {"surface": "work_web", "thread_source": "user", "model": "gpt-5", "value": work},
    ]}]})
}

fn assert_no_secret(body: &Value) {
    let text = body.to_string();
    assert!(
        !text.contains(TOKEN) && !text.contains("secret-refresh-token"),
        "{text}"
    );
}

#[tokio::test]
async fn list_reads_cpr_facts_without_credentials_or_upstream() {
    let mut host = FakeHost::new(&["acct_a", "acct_t"]);
    host.accounts[1]["plan_type"] = json!("team");
    host.accounts.push(json!({"account_id": "acct_k", "provider_id": "openai", "credential_revision": 1,
        "name": "key", "email": null, "upstream_user_id": null, "upstream_account_id": null, "plan_type": null,
        "authentication_kind": "api_key", "enabled": true, "credential_state": "ready", "has_refresh_token": false,
        "access_token_expires_at_ms": null, "next_refresh_at_ms": null}));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer.api("GET", "api/accounts", "", None, &mut host).await;
    assert_eq!(code, 200, "{body}");
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2, "API key accounts are not listed");
    assert_eq!(accounts[0]["kind"], "personal");
    assert_eq!(accounts[1]["kind"], "team");
    assert_eq!(accounts[0]["proxy"]["kind"], "saved");
    assert_eq!(accounts[0]["proxy"]["name"], "代理 acct_a");
    assert_eq!(accounts[0]["proxy"]["enabled"], true);
    assert_eq!(accounts[0]["quota"]["windows"][0]["used_percent"], 42.5);
    assert!(accounts[0]["quota"]["windows"][1]["used_percent"].is_null());
    assert!(accounts[0]["usage"].is_null() && accounts[0]["payment"].is_null());
    assert!(
        !host.calls.iter().any(|c| c == "host.auth.get"),
        "{:?}",
        host.calls
    );
    assert!(host.seen_http.is_empty());

    host.calls.clear();
    let (code, body) = peer
        .api(
            "GET",
            "api/accounts",
            "include_quota=false",
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert!(body["accounts"][0]["quota"].is_null());
    assert!(!host.calls.iter().any(|c| c == "host.data.quota.get"));
}

#[tokio::test]
async fn usage_reads_three_gets_through_the_account_proxy() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.http.extend([
        ok(limits("chatgpt-acct_a")),
        ok(profile()),
        ok(breakdown(2.0)),
    ]);
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/usage", "id=acct_a&days=7", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert_no_secret(&body);
    assert_eq!(host.seen_http.len(), 3);
    for r in &host.seen_http {
        assert_eq!(r.method, "GET");
        assert_eq!(r.account_id, "acct_a");
        assert_eq!(r.revision, 7);
        assert_eq!(r.body_len, 0);
        assert!(
            r.url.starts_with("https://chatgpt.com/backend-api/wham/"),
            "{}",
            r.url
        );
        assert_eq!(
            r.header("authorization").unwrap(),
            format!("Bearer {TOKEN}")
        );
        assert_eq!(r.header("chatgpt-account-id").unwrap(), "chatgpt-acct_a");
        assert_eq!(r.header("originator").unwrap(), "codex_cli_rs");
        assert!(r.header("user-agent").unwrap().starts_with("codex_cli_rs/"));
    }
    assert!(
        host.seen_http[2]
            .path()
            .starts_with("/backend-api/wham/usage/daily-token-usage-breakdown?start_date=")
    );
    let u = &body["usage"];
    assert_eq!(u["limits"]["windows"][0]["window_minutes"], 300);
    assert_eq!(u["limits"]["windows"][1]["window_minutes"], 10080);
    assert_eq!(u["work"]["total"], 2.0);
    assert_eq!(u["work"]["share"], 0.4);
    assert_eq!(u["work"]["last_day"], today());
    assert_eq!(u["tokens"]["daily"].as_array().unwrap().len(), 7);
    // 列表上记下的摘要
    let saved = host.get("usage", "acct_a").unwrap();
    assert_eq!(saved["work"]["total"], 2.0);
    assert_eq!(saved["daily_tokens"].as_array().unwrap().len(), 7);
    assert_eq!(saved["daily_tokens"][6]["tokens"], 300);
    assert_eq!(saved["windows"][1], json!([10080, 93.0]));
    let (_, list) = peer.api("GET", "api/accounts", "", None, &mut host).await;
    assert_eq!(list["accounts"][0]["usage"]["work"]["share"], 0.4);
}

#[tokio::test]
async fn a_team_login_reads_its_part_of_the_workspace_report() {
    let mut host = FakeHost::new(&["acct_t"]);
    host.accounts[0]["plan_type"] = json!("team");
    let mut l = limits("chatgpt-acct_t");
    l["plan_type"] = json!("team");
    host.http.extend([
        ok(l),
        ok(profile()),
        ok(json!({"units": "credits", "data": []})),
    ]);
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/usage", "id=acct_t&days=14", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert!(
        host.seen_http[2]
            .path()
            .starts_with("/backend-api/wham/usage/daily-workspace-user-token-usage-breakdown?")
    );
    assert_eq!(body["usage"]["breakdown"]["unit"], "credits");
    assert_eq!(body["usage"]["work"]["total"], 0.0);
}

#[tokio::test]
async fn a_revoked_token_stops_the_query_and_is_remembered() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.http
        .push_back(status(401, json!({"detail": "token_revoked"})));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/usage", "id=acct_a&days=7", None, &mut host)
        .await;
    assert_eq!(code, 502, "{body}");
    assert_eq!(body["error"]["code"], "token_revoked");
    assert_eq!(host.seen_http.len(), 1, "nothing is sent after a refusal");
    assert_eq!(
        host.get("usage", "acct_a").unwrap()["error"]["code"],
        "token_revoked"
    );
}

#[tokio::test]
async fn a_missing_part_leaves_the_others() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.http.extend([
        ok(limits("chatgpt-acct_a")),
        status(404, json!({})),
        ok(breakdown(0.0)),
    ]);
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/usage", "id=acct_a&days=7", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert!(body["usage"]["tokens"].is_null());
    assert!(body["usage"]["problems"]["tokens"].is_string());
    assert!(
        host.get("usage", "acct_a")
            .unwrap()
            .get("daily_tokens")
            .is_none()
    );
    assert_eq!(body["usage"]["work"]["total"], 0.0);
}

#[tokio::test]
async fn another_accounts_answer_is_refused() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.http.push_back(ok(limits("someone-else")));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/usage", "id=acct_a&days=7", None, &mut host)
        .await;
    assert_eq!(code, 502);
    assert_eq!(body["error"]["code"], "account_mismatch");
    assert_eq!(host.seen_http.len(), 1);
}

#[tokio::test]
async fn an_expiring_token_is_not_read_or_used() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.accounts[0]["access_token_expires_at_ms"] = json!(1);
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "token_expired");
    assert!(!host.calls.iter().any(|c| c == "host.auth.get"));
    assert!(host.seen_http.is_empty());
}

fn history(status: &str, cursor: &str) -> Value {
    json!({"transactions": [
        {"id": "in_old", "created_at": "2026-09-01T00:00:00Z", "amount": 2000, "currency": "usd", "status": "paid",
         "type": "invoice", "invoice_url": "https://invoice.stripe.com/i/acct_1/old", "product": {"plan": "plus"}},
        {"id": "in_new", "created_at": "2026-10-01T00:00:00Z", "amount": 2000, "currency": "usd", "status": status,
         "type": "invoice", "invoice_url": "https://example.com/i/x", "product": {"plan": "plus"}},
    ], "next_cursor": cursor})
}

fn sub_ok(mut fields: Value) -> Value {
    let map = fields.as_object_mut().expect("subscription object");
    let upstream = Value::Object(map.clone());
    let plan_type = map.get("plan_type").cloned().unwrap_or(Value::Null);
    let is_active = map.get("is_active").cloned().unwrap_or(Value::Null);
    let is_delinquent = map.get("is_delinquent").cloned().unwrap_or(Value::Null);
    let starts_at = map.get("starts_at").cloned().unwrap_or(Value::Null);
    let expires_at = map
        .get("expires_at")
        .or_else(|| map.get("active_until"))
        .cloned()
        .unwrap_or(Value::Null);
    let delinquent_since = map.get("delinquent_since").cloned().unwrap_or(Value::Null);
    let grace_ends_at = map.get("grace_ends_at").cloned().unwrap_or(Value::Null);
    let will_renew = map.get("will_renew").cloned().unwrap_or(Value::Null);
    let observed_at = map
        .get("observed_at")
        .cloned()
        .unwrap_or_else(|| json!("2027-01-01T00:00:00Z"));
    json!({
        "Ok": {
            "upstream": upstream,
            "starts_at": starts_at,
            "expires_at": expires_at,
            "plan_type": plan_type,
            "is_active": is_active,
            "is_delinquent": is_delinquent,
            "delinquent_since": delinquent_since,
            "grace_ends_at": grace_ends_at,
            "will_renew": will_renew,
            "billing_period": null,
            "billing_currency": null,
            "observed_at": observed_at,
        }
    })
}

fn sub_none() -> Value {
    json!({ "Ok": null })
}

fn sub_err(kind: &str, message: &str) -> Value {
    json!({ "Err": { "kind": kind, "message": message } })
}

#[tokio::test]
async fn first_billing_page_records_the_newest_payment_and_grace_period() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.http.push_back(ok(history("failed", "c2")));
    host.subscriptions.push_back(sub_ok(json!({
        "plan_type": "plus",
        "is_active": true,
        "is_delinquent": true,
        "expires_at": "2026-11-01T00:00:00Z",
        "grace_ends_at": "2030-03-17T17:46:40Z"
    })));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert_no_secret(&body);
    assert_eq!(host.seen_http.len(), 1);
    assert_eq!(
        host.seen_http[0].path(),
        "/backend-api/payments/transaction-history?account_id=chatgpt-acct_a&limit=20"
    );
    assert_eq!(host.seen_subscriptions, vec![("acct_a".into(), None)]);
    let rows = body["history"]["transactions"].as_array().unwrap();
    assert_eq!(
        rows[0]["document_url"],
        "https://invoice.stripe.com/i/acct_1/old"
    );
    assert!(
        rows[1].get("document_url").is_none(),
        "only Stripe-hosted invoices are linked"
    );
    assert_eq!(body["history"]["subscription"]["status"], "past_due");
    let saved = host.get("payments", "acct_a").unwrap();
    assert_eq!(saved["status"], "failed");
    assert_eq!(saved["subscription_expires_at_ms"], 1_793_491_200_000_i64);
    assert_eq!(
        saved["subscription_checked_at_ms"],
        body["history"]["subscription"]["checked_at_ms"]
    );
    assert_eq!(saved["grace_ends_at_ms"], 1_900_000_000_000_i64);
    assert!(saved.get("document_url").is_none());

    // 后面的页不改记下的最近支付，也不再查订阅
    host.http
        .push_back(ok(json!({"transactions": [], "next_cursor": ""})));
    let (code, _) = peer
        .api("GET", "api/billing", "id=acct_a&cursor=c2", None, &mut host)
        .await;
    assert_eq!(code, 200);
    assert_eq!(host.seen_http.len(), 2);
    assert!(host.seen_http[1].path().ends_with("&cursor=c2"));
    assert_eq!(host.seen_subscriptions.len(), 1);
    assert_eq!(host.get("payments", "acct_a").unwrap()["status"], "failed");

    // 能读到新账单但官方订阅返回 None（上游失败/超时）时，不抹去上一次查到的到期日和宽限期。
    host.http.push_back(ok(history("paid", "")));
    host.subscriptions.push_back(sub_none());
    let (code, body) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert!(body["history"]["subscription_problem"].is_string());
    let payment = &body["payment"];
    assert_eq!(payment["status"], "paid");
    assert_eq!(payment["subscription_status"], "past_due");
    assert_eq!(payment["subscription_expires_at_ms"], 1_793_491_200_000_i64);
    assert_eq!(payment["grace_ends_at_ms"], 1_900_000_000_000_i64);
}

#[tokio::test]
async fn first_billing_page_checks_subscription_even_when_bill_is_paid_or_forbidden() {
    let mut host = FakeHost::new(&["acct_a", "acct_member"]);
    host.http.extend([
        ok(history("paid", "")),
        status(403, json!({"detail": "forbidden"})),
    ]);
    host.subscriptions.extend([
        sub_ok(json!({
            "plan_type": "plus",
            "is_active": true,
            "is_delinquent": true,
            "expires_at": "2026-11-01T00:00:00Z",
            "became_delinquent_timestamp": 1_899_900_000_i64,
            "grace_ends_at": "2030-03-17T17:46:40Z"
        })),
        sub_ok(json!({
            "plan_type": "team",
            "is_active": true,
            "is_delinquent": true,
            "grace_period_end_timestamp": 1_900_200_000_i64
        })),
    ]);
    let mut peer = Peer::start(json!({})).await;

    let (code, body) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(host.seen_http.len(), 1);
    assert_eq!(host.seen_subscriptions, vec![("acct_a".into(), None)]);
    assert_eq!(body["payment"]["status"], "paid");
    assert_eq!(body["payment"]["subscription_status"], "past_due");
    assert_eq!(body["payment"]["grace_ends_at_ms"], 1_900_000_000_000_i64);

    let (code, member) = peer
        .api("GET", "api/billing", "id=acct_member", None, &mut host)
        .await;
    assert_eq!(code, 200, "{member}");
    assert!(member["history"]["problem"].is_string());
    assert_eq!(member["payment"]["status"], "past_due");
    assert_eq!(member["payment"]["grace_ends_at_ms"], 1_900_200_000_000_i64);

    let (_, list) = peer.api("GET", "api/accounts", "", None, &mut host).await;
    assert_eq!(
        list["accounts"][0]["payment"]["grace_ends_at_ms"],
        1_900_000_000_000_i64
    );
    assert_eq!(
        list["accounts"][1]["payment"]["grace_ends_at_ms"],
        1_900_200_000_000_i64
    );
}

#[tokio::test]
async fn querying_subscription_or_billing_after_paying_updates_status_dates_and_grace() {
    let mut host = FakeHost::new(&["acct_a"]);
    // 1. 支付前：账单待支付、处于宽限期
    host.http.push_back(ok(json!({
        "transactions": [{
            "id": "in_due",
            "created_at": "2026-11-01T00:00:00Z",
            "amount": 2000,
            "currency": "usd",
            "status": "open",
            "type": "invoice"
        }],
        "next_cursor": ""
    })));
    host.subscriptions.push_back(sub_ok(json!({
        "plan_type": "plus",
        "is_active": true,
        "is_delinquent": true,
        "expires_at": "2026-11-01T00:00:00Z",
        "will_renew": true,
        "became_delinquent_timestamp": 1_899_900_000_i64,
        "grace_ends_at": "2030-03-17T17:46:40Z"
    })));
    let mut peer = Peer::start(json!({})).await;
    let (code, before) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{before}");
    assert_eq!(before["payment"]["status"], "open");
    assert_eq!(before["payment"]["subscription_status"], "past_due");
    assert_eq!(before["payment"]["grace_ends_at_ms"], 1_900_000_000_000_i64);

    // 2. 支付后通过「查订阅」刷新：经 CPR SDK 返回 active + is_delinquent=false（即便仍带未来宽限期时间戳），
    //    且账号原先处于待支付/宽限期，应自动顺带同步最新账单并清掉宽限期，同时更新账单日与续费日
    host.subscriptions.push_back(sub_ok(json!({
        "plan_type": "plus",
        "is_active": true,
        "is_delinquent": false,
        "expires_at": "2026-12-01T00:00:00Z",
        "will_renew": true,
        "grace_ends_at": "2030-03-17T17:46:40Z"
    })));
    host.http.push_back(ok(json!({
        "transactions": [
            {
                "id": "in_paid",
                "created_at": "2026-11-02T00:00:00Z",
                "amount": 2000,
                "currency": "usd",
                "status": "paid",
                "type": "invoice"
            },
            {
                "id": "in_due",
                "created_at": "2026-11-01T00:00:00Z",
                "amount": 2000,
                "currency": "usd",
                "status": "open",
                "type": "invoice"
            }
        ],
        "next_cursor": ""
    })));
    let (code, after_sub) = peer
        .api("GET", "api/subscription", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{after_sub}");
    assert_eq!(after_sub["payment"]["status"], "paid");
    assert_eq!(after_sub["payment"]["created_at_ms"], 1_793_577_600_000_i64);
    assert_eq!(after_sub["payment"]["subscription_status"], "active");
    assert_eq!(
        after_sub["payment"]["subscription_expires_at_ms"],
        1_796_083_200_000_i64
    );
    assert!(after_sub["payment"].get("grace_ends_at_ms").is_none());
    let saved = host.get("payments", "acct_a").unwrap();
    assert_eq!(saved["status"], "paid");
    assert!(saved.get("grace_ends_at_ms").is_none());
    assert_eq!(saved["created_at_ms"], 1_793_577_600_000_i64);

    // 3. 当账单已付、无宽限期且到期日未变化时，再次「查订阅」只调用 CPR SDK，不读凭据也不发账号 HTTP 请求
    host.subscriptions.push_back(sub_ok(json!({
        "plan_type": "plus",
        "is_active": true,
        "is_delinquent": false,
        "expires_at": "2026-12-01T00:00:00Z",
        "will_renew": true
    })));
    let prev_http = host.seen_http.len();
    host.calls.clear();
    let (code, steady) = peer
        .api("GET", "api/subscription", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{steady}");
    assert_eq!(host.seen_http.len(), prev_http);
    assert!(
        !host.calls.iter().any(|c| c == "host.auth.get"),
        "steady subscription query must not touch credentials: {:?}",
        host.calls
    );
    assert_eq!(host.seen_subscriptions.len(), 3);
    assert_eq!(steady["payment"]["status"], "paid");
}

#[tokio::test]
async fn subscription_service_failures_and_bad_input_are_reported() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.subscriptions.extend([
        sub_none(),
        sub_err("conflict", "账号代理绑定已变化或不可用"),
        sub_err("unavailable", "请先刷新令牌"),
        sub_err("not_found", "公开服务不存在：accounts.subscription"),
    ]);
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/subscription", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 502, "{body}");
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert!(host.get("payments", "acct_a").is_none());

    let (code, body) = peer
        .api("GET", "api/subscription", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 502, "{body}");
    assert_eq!(body["error"]["code"], "credential_changed");

    let (code, body) = peer
        .api("GET", "api/subscription", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "token_expired");

    let (code, body) = peer
        .api("GET", "api/subscription", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 502, "{body}");
    assert_eq!(body["error"]["code"], "host_callback");

    // 账单接口仍直接访问 ChatGPT，遇到 Cloudflare 挑战页时应返回 upstream_challenge 且不再查订阅
    host.http.push_back(support::HttpReply {
        status: 403,
        headers: vec![("cf-mitigated".into(), b"challenge".to_vec())],
        body: b"<html>".to_vec(),
    });
    let (code, body) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 502, "{body}");
    assert_eq!(body["error"]["code"], "upstream_challenge");

    let (code, _) = peer
        .api(
            "GET",
            "api/billing",
            "id=acct_a&cursor=%3Cx%3E",
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 400);
    let (code, _) = peer
        .api("GET", "api/usage", "id=acct_a&days=3", None, &mut host)
        .await;
    assert_eq!(code, 400);
    let (code, _) = peer
        .api("GET", "api/usage", "id=nobody&days=7", None, &mut host)
        .await;
    assert_eq!(code, 404);
    let (code, _) = peer
        .api("POST", "api/login/anything", "", Some(json!({})), &mut host)
        .await;
    assert_eq!(code, 404);
    assert_eq!(host.seen_http.len(), 1);
}

#[tokio::test]
async fn billing_error_keeps_previous_billing_date_when_subscription_succeeds() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.http
        .extend([ok(history("paid", "")), status(500, json!({}))]);
    host.subscriptions.extend([
        sub_ok(json!({
            "plan_type": "plus",
            "is_active": true,
            "expires_at": "2026-11-01T00:00:00Z",
            "will_renew": true
        })),
        sub_ok(json!({
            "plan_type": "plus",
            "is_active": true,
            "expires_at": "2026-12-01T00:00:00Z",
            "will_renew": true
        })),
    ]);
    let mut peer = Peer::start(json!({})).await;
    let (code, first) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{first}");
    let expected_created = first["payment"]["created_at_ms"].as_i64().unwrap();

    let (code, second) = peer
        .api("GET", "api/billing", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{second}");
    assert!(second["history"]["problem"].is_string());
    assert_eq!(
        second["payment"]["created_at_ms"].as_i64(),
        Some(expected_created)
    );
    assert_eq!(
        second["payment"]["subscription_expires_at_ms"].as_i64(),
        Some(1_796_083_200_000_i64)
    );
}

#[tokio::test]
async fn list_resolves_bound_proxies_and_degrades_gracefully() {
    let mut host = FakeHost::new(&[
        "acct_saved_on",
        "acct_saved_off",
        "acct_missing",
        "acct_inline",
        "acct_direct",
    ]);
    host.cpr_proxies = vec![
        ("p_on".into(), "美国住宅-LAX".into(), true),
        ("p_off".into(), "日本节点-TYO".into(), false),
    ];
    host.cpr_account_proxies.clear();
    host.cpr_account_proxies
        .insert("acct_saved_on".into(), Some("p_on".into()));
    host.cpr_account_proxy_endpoints.insert(
        "acct_saved_on".into(),
        Some("socks5h://u:secret@198.51.100.12:1080".into()),
    );
    host.cpr_account_proxies
        .insert("acct_saved_off".into(), Some("p_off".into()));
    host.cpr_account_proxy_endpoints.insert(
        "acct_saved_off".into(),
        Some("http://203.0.113.8:8080".into()),
    );
    host.cpr_account_proxies
        .insert("acct_missing".into(), Some("p_deleted".into()));
    host.cpr_account_proxy_endpoints.insert(
        "acct_missing".into(),
        Some("http://198.51.100.99:8888".into()),
    );
    host.cpr_account_proxies.insert("acct_inline".into(), None);
    host.cpr_account_proxy_endpoints
        .insert("acct_inline".into(), Some("http://192.0.2.44:7890".into()));
    host.cpr_account_proxies.insert("acct_direct".into(), None);
    host.cpr_account_proxy_endpoints
        .insert("acct_direct".into(), None);

    host.cpr_groups = vec![
        json!({"id": "grp_prod", "name": "主力池", "color": "#22C55EFF", "enabled": true}),
        json!({"id": "grp_bak", "name": "备用组", "color": "#3B82F6FF", "enabled": false}),
    ];
    host.cpr_account_groups.insert(
        "acct_saved_on".into(),
        vec!["grp_prod".into(), "grp_bak".into()],
    );
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api(
            "GET",
            "api/accounts",
            "include_quota=false",
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let accounts = body["accounts"].as_array().unwrap();
    let by_id = |id: &str| accounts.iter().find(|a| a["id"] == id).unwrap()["proxy"].clone();
    let groups_by_id =
        |id: &str| accounts.iter().find(|a| a["id"] == id).unwrap()["groups"].clone();

    assert_eq!(
        groups_by_id("acct_saved_on"),
        json!([
            { "id": "grp_prod", "name": "主力池", "color": "#22C55EFF", "enabled": true },
            { "id": "grp_bak", "name": "备用组", "color": "#3B82F6FF", "enabled": false },
        ])
    );
    assert_eq!(groups_by_id("acct_direct"), json!([]));

    assert_eq!(
        by_id("acct_saved_on"),
        json!({
            "kind": "saved",
            "id": "p_on",
            "name": "美国住宅-LAX",
            "endpoint": "socks5h://198.51.100.12:1080",
            "enabled": true,
        })
    );
    assert_eq!(
        by_id("acct_saved_off"),
        json!({
            "kind": "saved",
            "id": "p_off",
            "name": "日本节点-TYO",
            "endpoint": "http://203.0.113.8:8080",
            "enabled": false,
        })
    );
    assert_eq!(
        by_id("acct_missing"),
        json!({
            "kind": "missing",
            "id": "p_deleted",
            "endpoint": "http://198.51.100.99:8888",
            "enabled": false,
        })
    );
    assert_eq!(
        by_id("acct_inline"),
        json!({
            "kind": "inline",
            "endpoint": "http://192.0.2.44:7890",
        })
    );
    assert_eq!(by_id("acct_direct"), json!({ "kind": "direct" }));

    // host.proxies.list 失败时，已保存代理降级为保留 id 和 endpoint，省略 name/enabled
    host.cpr_proxies_fail = true;
    let (code, body) = peer
        .api(
            "GET",
            "api/accounts",
            "include_quota=false",
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let saved_on = body["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "acct_saved_on")
        .unwrap()["proxy"]
        .clone();
    assert_eq!(
        saved_on,
        json!({
            "kind": "saved",
            "id": "p_on",
            "endpoint": "socks5h://198.51.100.12:1080",
        })
    );

    // 管理接口无权限或旧版本不支持时，list 仍成功且 proxy 与 groups 为 null
    host.cpr_proxies_fail = false;
    host.cpr_admin_denied = true;
    let (code, body) = peer
        .api(
            "GET",
            "api/accounts",
            "include_quota=false",
            None,
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    for acct in body["accounts"].as_array().unwrap() {
        assert!(acct["proxy"].is_null(), "{acct}");
        assert!(acct["groups"].is_null(), "{acct}");
    }
}

#[tokio::test]
async fn batch_update_accounts_updates_proxies_status_and_incremental_groups() {
    let mut host = FakeHost::new(&["acct_1", "acct_2", "acct_3"]);
    host.cpr_proxies.extend([
        ("proxy-next".into(), "新加坡节点".into(), true),
        ("proxy-off".into(), "停用代理".into(), false),
    ]);
    host.cpr_groups = vec![
        json!({"id": "grp_keep", "name": "保留组", "color": "#22C55EFF", "enabled": true}),
        json!({"id": "grp_add", "name": "新增组", "color": "#3B82F6FF", "enabled": true}),
        json!({"id": "grp_drop", "name": "移除组", "color": "#EF4444FF", "enabled": true}),
    ];
    let mut peer = Peer::start(json!({})).await;

    // 先保存一条插件新建自动分组规则，确保 plugin_group_ids() 中记录该分组 ID
    let (code, grp_res) = peer
        .api(
            "POST",
            "api/probe/groups",
            "",
            Some(json!({
                "enabled": true,
                "rules": [{ "name": "测票正常", "color": "#22C55EFF", "levels": ["ok"] }],
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{grp_res}");
    let plugin_grp_id = grp_res["status"]["rules"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()["group_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 三个账号初始分组各不相同，acct_1 还包含插件自动分组与原有保留组
    host.cpr_account_groups.insert(
        "acct_1".into(),
        vec![plugin_grp_id.clone(), "grp_keep".into(), "grp_drop".into()],
    );
    host.cpr_account_groups
        .insert("acct_2".into(), vec!["grp_add".into()]);
    host.cpr_account_groups
        .insert("acct_3".into(), vec!["grp_drop".into()]);

    // 1. 同时切代理 + 停用 + 增量调整分组：
    // acct_2 的分组未实际变化，仅保留更新 proxy/enabled；acct_1 与 acct_3 分别分桶保存新分组，且不丢插件自动分组
    let (code, body) = peer
        .api(
            "POST",
            "api/accounts/batch-update",
            "",
            Some(json!({
                "accountIds": ["acct_1", "acct_2", "acct_3"],
                "outboundProxyId": "proxy-next",
                "enabled": false,
                "addGroupIds": ["grp_add"],
                "removeGroupIds": ["grp_drop"],
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "updated": 3,
            "proxyChanged": true,
            "enabled": false,
            "groupsChanged": 2,
        })
    );
    for id in ["acct_1", "acct_2", "acct_3"] {
        assert_eq!(
            host.cpr_account_proxies.get(id).cloned().flatten(),
            Some("proxy-next".to_owned())
        );
        assert_eq!(
            host.accounts
                .iter()
                .find(|a| a["account_id"] == id)
                .unwrap()["enabled"],
            false
        );
    }
    let acct1_groups = host.cpr_account_groups.get("acct_1").unwrap();
    assert!(acct1_groups.contains(&plugin_grp_id), "{acct1_groups:?}");
    assert!(
        acct1_groups.contains(&"grp_keep".to_owned()),
        "{acct1_groups:?}"
    );
    assert!(
        acct1_groups.contains(&"grp_add".to_owned()),
        "{acct1_groups:?}"
    );
    assert!(
        !acct1_groups.contains(&"grp_drop".to_owned()),
        "{acct1_groups:?}"
    );
    assert_eq!(
        host.cpr_account_groups.get("acct_2"),
        Some(&vec!["grp_add".to_owned()])
    );
    assert_eq!(
        host.cpr_account_groups.get("acct_3"),
        Some(&vec!["grp_add".to_owned()])
    );

    // 2. 仅切直连 + 重新启用
    let (code, body) = peer
        .api(
            "POST",
            "api/accounts/batch-update",
            "",
            Some(json!({
                "accountIds": ["acct_1", "acct_2"],
                "outboundProxyId": "",
                "enabled": true,
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "updated": 2,
            "proxyChanged": true,
            "enabled": true,
            "groupsChanged": 0,
        })
    );
    assert_eq!(host.cpr_account_proxies.get("acct_1"), Some(&None));
    assert_eq!(host.cpr_account_proxies.get("acct_2"), Some(&None));

    // 3. 仅改分组但目标账号已经与结果一致时跳过落盘
    let calls_before = host.cpr_batch_update_calls.len();
    let (code, body) = peer
        .api(
            "POST",
            "api/accounts/batch-update",
            "",
            Some(json!({
                "accountIds": ["acct_2"],
                "addGroupIds": ["grp_add"],
            })),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["updated"], 0);
    assert_eq!(body["groupsChanged"], 0);
    assert_eq!(host.cpr_batch_update_calls.len(), calls_before);

    // 4. 校验各类非法请求
    let bad_cases = [
        (
            400,
            json!({"accountIds": [], "enabled": true}),
            "invalid_request",
        ),
        (400, json!({"accountIds": ["acct_1"]}), "invalid_request"),
        (
            400,
            json!({"accountIds": ["acct_1"], "addGroupIds": ["grp_add"], "removeGroupIds": ["grp_add"]}),
            "invalid_request",
        ),
        (
            400,
            json!({"accountIds": ["acct_1"], "addGroupIds": [plugin_grp_id.clone()]}),
            "plugin_group_forbidden",
        ),
        (
            400,
            json!({"accountIds": ["acct_1"], "removeGroupIds": [plugin_grp_id]}),
            "plugin_group_forbidden",
        ),
        (
            400,
            json!({"accountIds": ["acct_1"], "addGroupIds": ["grp_nonexistent"]}),
            "group_not_found",
        ),
        (
            400,
            json!({"accountIds": ["acct_1"], "outboundProxyId": "proxy_nonexistent"}),
            "proxy_not_found",
        ),
        (
            409,
            json!({"accountIds": ["acct_1"], "outboundProxyId": "proxy-off"}),
            "proxy_disabled",
        ),
        (
            404,
            json!({"accountIds": ["acct_1", "acct_missing"], "enabled": true}),
            "not_found",
        ),
    ];
    for (expected_status, req, expected_code) in bad_cases {
        let (code, body) = peer
            .api(
                "POST",
                "api/accounts/batch-update",
                "",
                Some(req.clone()),
                &mut host,
            )
            .await;
        assert_eq!(code, expected_status, "{req}: {body}");
        assert_eq!(body["error"]["code"], expected_code, "{req}: {body}");
    }
}

#[tokio::test]
async fn reconcile_preloads_turnstate_once_and_sweeps_removed_accounts_after_retention() {
    let mut host = FakeHost::new(&["acct_keep", "acct_gone"]);
    let now = cpr_chatgpt_account_panel::clock::now_ms();
    // 给两个账号准备完整私有状态：usage、payments、login、history(turnstate+modeltrace)、runs、schedules
    for id in ["acct_keep", "acct_gone"] {
        host.state.insert(
            ("usage".into(), id.into()),
            (json!({"checked_at_ms": now, "days": 7, "surfaces": [], "windows": [], "problems": []}), 1),
        );
        host.state.insert(
            ("payments".into(), id.into()),
            (json!({"status": "paid", "checked_at_ms": now}), 1),
        );
        host.state.insert(
            ("login".into(), id.into()),
            (
                json!({"email": format!("{id}@example.com"), "autoLoginEnabled": false}),
                1,
            ),
        );
        let run_id = format!("run-{id}");
        host.state.insert(
            ("runs".into(), run_id.clone()),
            (json!({"id": run_id, "account_id": id, "method": "turnstate", "model": "gpt-6-luna", "trigger": "manual", "started_ms": now - 10_000, "finished_ms": now - 9_000, "status": "done"}), 1),
        );
        host.state.insert(
            ("history".into(), format!("{id}/turnstate")),
            (
                json!({
                    "runs": [{
                        "id": run_id,
                        "model": "gpt-6-luna",
                        "trigger": "manual",
                        "started_ms": now - 10_000,
                        "finished_ms": now - 9_000,
                        "status": "done",
                        "level": "ok",
                        "detail": true
                    }]
                }),
                1,
            ),
        );
        host.state.insert(
            ("history".into(), format!("{id}/modeltrace")),
            (json!({"runs": []}), 1),
        );
    }
    host.state.insert(
        ("settings".into(), "schedules".into()),
        (
            json!({
                "accounts": {
                    "acct_keep": { "turnstate": { "enabled": false, "model": "gpt-6-luna", "interval_minutes": 60 } },
                    "acct_gone": { "turnstate": { "enabled": false, "model": "gpt-6-luna", "interval_minutes": 60 } }
                }
            }),
            1,
        ),
    );

    let mut peer = Peer::start(json!({
        "probeMaintenanceEnabled": true,
        "fingerprintSyncHours": 0,
    }))
    .await;

    // 1. 首轮维护记录存活账号并初始化 recover 时间戳
    peer.reconcile(&mut host).await;

    // 2. 稳态维护轮：每个账号的 history/<id>/turnstate 最多只读 1 次（预读共享），绝不重复读 4~5 遍
    host.state_gets.clear();
    peer.reconcile(&mut host).await;
    for id in ["acct_keep", "acct_gone"] {
        let reads = host
            .state_gets
            .iter()
            .filter(|(ns, k)| ns == "history" && k == &format!("{id}/turnstate"))
            .count();
        assert_eq!(
            reads, 1,
            "steady reconcile must read turnstate history at most once per account: {:?}",
            host.state_gets
        );
    }

    // 3. 从 CPR 删除 acct_gone，并将 known_accounts 的 missing_since 设为 6 天前（未满 7 天）→ 不得误删
    host.accounts.retain(|a| a["account_id"] != "acct_gone");
    let six_days = 6 * 24 * 60 * 60 * 1000_i64;
    let eight_days = 8 * 24 * 60 * 60 * 1000_i64;
    host.state.insert(
        ("settings".into(), "known_accounts".into()),
        (
            json!({
                "last_sweep_ms": now - 2 * 24 * 60 * 60 * 1000_i64,
                "seen": ["acct_keep", "acct_gone"],
                "missing_since": { "acct_gone": now - six_days }
            }),
            10,
        ),
    );
    peer.reconcile(&mut host).await;
    assert!(host.get("usage", "acct_gone").is_some());
    assert!(host.get("payments", "acct_gone").is_some());
    assert!(host.get("login", "acct_gone").is_some());

    // 4. 推进至连续消失满 8 天且超过 24h 巡检间隔 → 自动清理 acct_gone 的全部孤儿状态，保留 acct_keep
    host.state.insert(
        ("settings".into(), "known_accounts".into()),
        (
            json!({
                "last_sweep_ms": now - 2 * 24 * 60 * 60 * 1000_i64,
                "seen": ["acct_keep", "acct_gone"],
                "missing_since": { "acct_gone": now - eight_days }
            }),
            11,
        ),
    );
    peer.reconcile(&mut host).await;
    assert!(host.get("usage", "acct_gone").is_none());
    assert!(host.get("payments", "acct_gone").is_none());
    assert!(host.get("login", "acct_gone").is_none());
    assert!(host.get("history", "acct_gone/turnstate").is_none());
    assert!(host.get("history", "acct_gone/modeltrace").is_none());
    assert!(host.get("runs", "run-acct_gone").is_none());
    let schedules = host.get("settings", "schedules").unwrap();
    assert!(schedules["accounts"].get("acct_gone").is_none());
    assert!(schedules["accounts"].get("acct_keep").is_some());
    // 存活账号状态完好无损
    assert!(host.get("usage", "acct_keep").is_some());
    assert!(host.get("payments", "acct_keep").is_some());
    assert!(host.get("login", "acct_keep").is_some());
    assert!(host.get("history", "acct_keep/turnstate").is_some());
    assert!(host.get("runs", "run-acct_keep").is_some());
}
