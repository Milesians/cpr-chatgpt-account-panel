//! 自动分组：经真实的 RPC 会话，宿主分组和 CPR 管理接口由 `support::FakeHost` 模拟
//!
//! 只在测票当前判定变化时调整，只动判定变了的账号，手动改动保留（用户 2026-11-02）。

#[allow(dead_code)] // 共用的假宿主，这里只用到一部分
#[path = "probe_support/mod.rs"]
mod support;

use std::collections::BTreeSet;

use serde_json::{Value, json};
use support::{FakeHost, Peer, ticket_reply};

fn enabled() -> Value {
    json!({"probeEnabled": true, "fingerprintSyncHours": 0})
}

/// 直接写一份测票当前判定（保留历史里的其他字段）
fn health(host: &mut FakeHost, account: &str, level: &str) {
    let key = ("history".to_owned(), format!("{account}/turnstate"));
    let entry = host.state.entry(key).or_insert((json!({"runs": []}), 1));
    entry.0["health"] =
        json!({"level":level,"model":"gpt-6-luna","last_run_id":"seed","last_started_ms":1});
}

fn grouped_level(host: &FakeHost, account: &str) -> Value {
    host.get("history", &format!("{account}/turnstate"))
        .map_or(Value::Null, |h| h["grouped_level"].clone())
}

fn members(host: &FakeHost, key: &str) -> BTreeSet<String> {
    host.groups
        .get(key)
        .map(|g| g.1.clone())
        .unwrap_or_default()
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| (*s).to_owned()).collect()
}

async fn save(peer: &mut Peer, host: &mut FakeHost, body: Value) -> (u64, Value) {
    peer.api("POST", "api/probe/groups", "", Some(body), host)
        .await
}

/// 确认判定：异常（suspect / degraded）只需 1 次，恢复正常（ok）需连续 3 次
async fn confirm(peer: &mut Peer, host: &mut FakeHost, account: &str, level: &str) {
    let count = if level == "ok" { 3 } else { 1 };
    for _ in 0..count {
        let tickets: &[&str] = match level {
            "ok" => &["gAAAAAticket-a", "gAAAAAticket-a"],
            "suspect" => &["gAAAAAticket-a", "gAAAAAticket-b", "gAAAAAticket-b"],
            "degraded" => &[
                "gAAAAAticket-a",
                "gAAAAAticket-b",
                "gAAAAAticket-c",
                "gAAAAAticket-d",
            ],
            _ => panic!("unknown fixture"),
        };
        for t in tickets {
            host.http.push_back(ticket_reply(Some(t), None));
        }
        let (status, body) = peer
            .api(
                "POST",
                "api/probe/start",
                "",
                Some(json!({"account_id":account,"method":"turnstate","model":"gpt-6-luna"})),
                host,
            )
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["run"]["verdict"]["level"], level, "{body}");
    }
}

fn two_rules() -> Value {
    json!({"enabled": true, "rules": [
        {"name": "测票正常", "color": "#22c55e", "levels": ["ok"]},
        {"name": "测票异常", "color": "#EF4444FF", "levels": ["suspect", "degraded"]},
    ]})
}

fn rule_id(view: &Value, name: &str) -> String {
    view["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn owned_groups_change_only_when_the_verdict_changes() {
    let mut host = FakeHost::new(&["acct_ok", "acct_bad", "acct_new", "acct_key"]);
    host.accounts[3]["authentication_kind"] = json!("apikey");
    health(&mut host, "acct_ok", "ok");
    health(&mut host, "acct_bad", "degraded");
    let mut peer = Peer::start(enabled()).await;

    // 默认关闭：维护不建自动分组
    peer.reconcile(&mut host).await;
    assert!(host.groups.keys().all(|k| k == "probe"));

    // 开启：建好分组、记下起点，但不加任何成员
    let (status, view) = save(&mut peer, &mut host, two_rules()).await;
    assert_eq!(status, 200, "{view}");
    let ok = rule_id(&view, "测票正常");
    let bad = rule_id(&view, "测票异常");
    assert!(ok.starts_with("auto-") && ok.len() == 13, "{ok}");
    assert_eq!(view["rules"][0]["color"], "#22C55EFF");
    assert_eq!(view["status"]["rules"][&ok]["group_name"], "测票正常");
    assert!(members(&host, &ok).is_empty() && members(&host, &bad).is_empty());
    assert_eq!(grouped_level(&host, "acct_ok"), "ok");
    assert_eq!(grouped_level(&host, "acct_bad"), "degraded");
    assert_eq!(grouped_level(&host, "acct_new"), "unknown");
    assert_eq!(
        grouped_level(&host, "acct_key"),
        Value::Null,
        "unsupported accounts are ignored"
    );

    // 判定没变：手动加的成员保留，也不补加
    host.groups
        .get_mut(&ok)
        .unwrap()
        .1
        .insert("acct_new".into());
    host.groups
        .get_mut(&bad)
        .unwrap()
        .1
        .insert("acct_key".into());
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &ok), set(&["acct_new"]));
    assert_eq!(members(&host, &bad), set(&["acct_key"]));

    // 降智 → 正常：只动 acct_bad
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    let grouping_only = host.calls.len();
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &ok), set(&["acct_new", "acct_bad"]));
    assert_eq!(members(&host, &bad), set(&["acct_key"]));
    assert_eq!(grouped_level(&host, "acct_bad"), "ok");
    let (_, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    let change = &view["status"]["changes"][0];
    assert_eq!(change["account_id"], "acct_bad");
    assert_eq!(
        (change["from"].as_str(), change["to"].as_str()),
        (Some("degraded"), Some("ok"))
    );
    assert_eq!(change["added"], json!(["测票正常"]));
    assert!(
        !host.calls[grouping_only..]
            .iter()
            .any(|c| c == "host.auth.get" || c == "host.model.execute"),
        "grouping never reads credentials"
    );

    // 再跑一轮、保存设置：都不改成员
    peer.reconcile(&mut host).await;
    save(&mut peer, &mut host, json!({"enabled": true, "rules": [
        {"id": ok, "name": "测票正常", "color": "#22C55EFF", "levels": ["ok", "unknown"]},
        {"id": bad, "name": "测票异常", "color": "#EF4444FF", "levels": ["suspect", "degraded"]},
    ]}))
    .await;
    assert_eq!(members(&host, &ok), set(&["acct_new", "acct_bad"]));

    // 正常 → 降智：从正常组移出、加进异常组，acct_new 和 acct_key 不动
    confirm(&mut peer, &mut host, "acct_bad", "degraded").await;
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &ok), set(&["acct_new"]));
    assert_eq!(members(&host, &bad), set(&["acct_key", "acct_bad"]));

    // 删除规则也不清空成员
    let (_, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"id": ok, "name": "测票正常", "color": "#22C55EFF", "levels": ["ok"]},
        ]}),
    )
    .await;
    assert_eq!(members(&host, &bad), set(&["acct_key", "acct_bad"]));
    assert!(view["status"]["rules"].get(&bad).is_none());

    // 关闭期间的变化不补：重新开启只记新起点
    save(
        &mut peer,
        &mut host,
        json!({"enabled": false, "rules": [
            {"id": ok, "name": "测票正常", "color": "#22C55EFF", "levels": ["ok"]},
        ]}),
    )
    .await;
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"id": ok, "name": "测票正常", "color": "#22C55EFF", "levels": ["ok"]},
        ]}),
    )
    .await;
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &ok), set(&["acct_new"]));
    assert_eq!(grouped_level(&host, "acct_bad"), "ok");
}

#[tokio::test]
async fn a_change_confirmed_before_a_restart_is_applied_once() {
    let mut host = FakeHost::new(&["acct_a", "acct_b"]);
    health(&mut host, "acct_a", "ok");
    health(&mut host, "acct_b", "ok");
    let mut peer = Peer::start(enabled()).await;
    let (_, view) = save(&mut peer, &mut host, two_rules()).await;
    let ok = rule_id(&view, "测票正常");
    let bad = rule_id(&view, "测票异常");
    host.groups.get_mut(&ok).unwrap().1.insert("acct_b".into());
    drop(peer);

    // 插件不在时 acct_a 被确认降智（来不及调整分组）
    health(&mut host, "acct_a", "degraded");
    let mut peer = Peer::start(enabled()).await;
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &bad), set(&["acct_a"]));
    assert_eq!(
        members(&host, &ok),
        set(&["acct_b"]),
        "acct_b did not change"
    );
    assert_eq!(grouped_level(&host, "acct_a"), "degraded");
    // 调整过一次就不再动：手动移出后不会被加回去
    host.groups.get_mut(&bad).unwrap().1.remove("acct_a");
    peer.reconcile(&mut host).await;
    assert!(members(&host, &bad).is_empty(), "applied once");
}

#[tokio::test]
async fn invalid_group_settings_change_nothing() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(enabled()).await;
    let (_, view) = save(&mut peer, &mut host, two_rules()).await;
    let ok = rule_id(&view, "测票正常");
    let saved = host.get("settings", "groups").unwrap().clone();
    let rule = |name: &str| json!({"name": name, "color": "#22C55E", "levels": ["ok"]});
    for body in [
        json!({"enabled": true, "rules": [rule("a"), rule("A")]}),
        json!({"enabled": true, "rules": [{"name": " ", "color": "#22C55E", "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"name": "x", "color": "green", "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"name": "x", "color": "#22C55E", "levels": []}]}),
        json!({"enabled": true, "rules": [{"name": "x", "color": "#22C55E", "levels": ["great"]}]}),
        json!({"enabled": true, "rules": (0..9).map(|i| rule(&format!("g{i}"))).collect::<Vec<_>>()}),
        json!({"enabled": true, "rules": [{"id": ok, "name": "改名", "color": "#22C55EFF", "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"id": "auto-00000000", "name": "x", "color": "#22C55E", "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [], "extra": 1}),
        json!({"enabled": true, "rules": [{"name": "x", "color": "#22C55E", "levels": ["ok"], "plans": ["bad plan"]}]}),
        json!({"enabled": true, "rules": [{"name": "x", "color": "#22C55E", "levels": ["ok"], "plans": ["x".repeat(33)]}]}),
        json!({"enabled": true, "rules": [{"name": "x", "color": "#22C55E", "levels": ["ok"], "plans": (0..17).map(|i| format!("p{i}")).collect::<Vec<_>>()}]}),
    ] {
        let (status, body) = save(&mut peer, &mut host, body.clone()).await;
        assert_eq!(status, 400, "{body}");
    }
    assert_eq!(host.get("settings", "groups").unwrap(), &saved);
}

#[tokio::test]
async fn a_name_taken_in_cpr_is_reported_per_rule() {
    let mut host = FakeHost::new(&["acct_a"]);
    host.taken_group_names.push("测票正常".into());
    health(&mut host, "acct_a", "ok");
    let mut peer = Peer::start(enabled()).await;
    let (status, view) = save(&mut peer, &mut host, two_rules()).await;
    assert_eq!(status, 200, "{view}");
    let ok = rule_id(&view, "测票正常");
    let bad = rule_id(&view, "测票异常");
    assert!(
        view["status"]["rules"][&ok]["error"]
            .as_str()
            .unwrap()
            .contains("同名分组")
    );
    assert!(!host.groups.contains_key(&ok));

    // 判定变化时，重名的规则跳过，其他规则照常，也不会一直重试
    confirm(&mut peer, &mut host, "acct_a", "degraded").await;
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &bad), set(&["acct_a"]));
    assert_eq!(grouped_level(&host, "acct_a"), "degraded");
}

const MAIN: &str = "grp_00000000000000000000000000000001";
const BAD: &str = "grp_00000000000000000000000000000002";
const OTHER: &str = "grp_00000000000000000000000000000003";

fn admin_config() -> Value {
    json!({"probeEnabled": true, "fingerprintSyncHours": 0})
}

fn cpr_host() -> FakeHost {
    let mut host = FakeHost::new(&["acct_ok", "acct_bad", "acct_new", "acct_key"]);
    host.accounts[3]["authentication_kind"] = json!("apikey");
    host.cpr_groups = vec![
        json!({"id": MAIN, "name": "主力", "color": "#22C55EFF", "enabled": true}),
        json!({"id": BAD, "name": "隔离", "color": "#EF4444FF", "enabled": true}),
        json!({"id": OTHER, "name": "手动", "color": "#6B7280FF", "enabled": true}),
    ];
    host.cpr_account_groups
        .insert("acct_ok".into(), set(&[OTHER]));
    host.cpr_account_groups
        .insert("acct_bad".into(), set(&[BAD, OTHER]));
    host.cpr_account_groups
        .insert("acct_key".into(), set(&[MAIN]));
    health(&mut host, "acct_ok", "ok");
    health(&mut host, "acct_bad", "degraded");
    host
}

fn cpr(host: &FakeHost, account: &str) -> BTreeSet<String> {
    host.cpr_account_groups
        .get(account)
        .cloned()
        .unwrap_or_default()
}

fn existing_rules() -> Value {
    json!({"enabled": true, "rules": [
        {"group_id": MAIN, "levels": ["ok"]},
        {"group_id": BAD, "levels": ["suspect", "degraded"]},
    ]})
}

#[tokio::test]
async fn existing_cpr_groups_change_only_for_accounts_whose_verdict_changed() {
    let mut host = cpr_host();
    let mut peer = Peer::start(admin_config()).await;

    let (status, body) = peer
        .api("GET", "api/probe/groups/cpr", "", None, &mut host)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["groups"].as_array().unwrap().len(), 3);

    // 保存：只读分组名，不写任何账号
    let (status, view) = save(&mut peer, &mut host, existing_rules()).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["rules"][0]["name"], "主力", "names come from CPR");
    let main = rule_id(&view, "主力");
    assert_eq!(view["status"]["rules"][&main]["group_name"], "主力");
    peer.reconcile(&mut host).await;
    assert!(host.cpr_writes.is_empty(), "{:?}", host.cpr_writes);
    assert_eq!(
        cpr(&host, "acct_ok"),
        set(&[OTHER]),
        "not added without a change"
    );
    assert_eq!(
        cpr(&host, "acct_key"),
        set(&[MAIN]),
        "manual membership kept"
    );

    // acct_bad 降智 → 正常：换掉这两个分组，保留它的其他分组；只写它自己
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_bad"), set(&[MAIN, OTHER]));
    assert_eq!(
        host.cpr_writes,
        vec![json!({"accountIds":["acct_bad"],"groupIds":[MAIN, OTHER]})]
    );
    assert_eq!(cpr(&host, "acct_ok"), set(&[OTHER]));
    assert_eq!(cpr(&host, "acct_key"), set(&[MAIN]));
    let (_, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    assert_eq!(view["status"]["changes"][0]["added"], json!(["主力"]));
    assert_eq!(view["status"]["changes"][0]["removed"], json!(["隔离"]));

    // 只调用这三个管理路由
    assert!(
        host.cpr_admin_calls
            .iter()
            .all(|c| c == "GET /api/admin/account-groups/options"
                || c == "GET /api/admin/accounts"
                || c == "POST /api/admin/accounts/batch-update"),
        "{:?}",
        host.cpr_admin_calls
    );
}

#[tokio::test]
async fn a_failed_admin_write_is_retried_next_round() {
    let mut host = cpr_host();
    let mut peer = Peer::start(admin_config()).await;
    save(&mut peer, &mut host, existing_rules()).await;
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    host.cpr_admin_denied = true;
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_bad"), set(&[BAD, OTHER]));
    assert_eq!(
        grouped_level(&host, "acct_bad"),
        "degraded",
        "not marked as applied"
    );
    let (_, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    assert!(
        view["status"]["rules"].to_string().contains("没有权限"),
        "{view}"
    );
    host.cpr_admin_denied = false;
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_bad"), set(&[MAIN, OTHER]));
    assert_eq!(grouped_level(&host, "acct_bad"), "ok");
}

#[tokio::test]
async fn existing_group_rules_need_the_host_to_allow_admin_calls() {
    // 不用任何设置就能读 CPR 分组
    let mut host = cpr_host();
    let mut peer = Peer::start(enabled()).await;
    let (status, body) = peer
        .api("GET", "api/probe/groups/cpr", "", None, &mut host)
        .await;
    assert_eq!(status, 200, "{body}");

    // 宿主拒绝插件调用管理接口：读分组和保存都报出来
    host.cpr_admin_denied = true;
    let (status, body) = peer
        .api("GET", "api/probe/groups/cpr", "", None, &mut host)
        .await;
    assert_eq!(status, 502, "{body}");
    assert!(body.to_string().contains("没有权限"), "{body}");
    let (status, body) = save(&mut peer, &mut host, existing_rules()).await;
    assert_eq!(status, 502, "{body}");
}

#[tokio::test]
async fn existing_group_rules_are_validated_and_a_deleted_group_is_reported() {
    let mut host = cpr_host();
    let mut peer = Peer::start(admin_config()).await;
    // 插件自己新建的分组不能再选作现有分组
    let (_, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "测票正常", "color": "#22C55E", "levels": ["ok"]},
        ]}),
    )
    .await;
    let owned = rule_id(&view, "测票正常");
    let owned_group = support::plugin_group_id(&owned);
    let (_, view) = save(&mut peer, &mut host, existing_rules()).await;
    let main = rule_id(&view, "主力");
    let bad = rule_id(&view, "隔离");
    for body in [
        json!({"enabled": true, "rules": [{"group_id": owned_group, "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"group_id": MAIN, "levels": ["ok"]}, {"group_id": MAIN, "levels": ["suspect"]}]}),
        json!({"enabled": true, "rules": [{"group_id": "grp_ffffffffffffffffffffffffffffffff", "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"group_id": "not-a-group", "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"id": main, "group_id": BAD, "levels": ["ok"]}]}),
        json!({"enabled": true, "rules": [{"id": main, "name": "主力", "color": "#22C55E", "levels": ["ok"]}]}),
    ] {
        let (status, body) = save(&mut peer, &mut host, body.clone()).await;
        assert_eq!(status, 400, "{body}");
    }

    // 现有分组在 CPR 里被删掉：仍能保存，那条规则报错；判定变化时其他规则照常
    host.cpr_groups.retain(|g| g["id"] != BAD);
    host.cpr_account_groups
        .insert("acct_bad".into(), set(&[OTHER]));
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"id": main, "group_id": MAIN, "levels": ["ok"]},
            {"id": bad, "group_id": BAD, "levels": ["suspect", "degraded"]},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    assert!(
        view["status"]["rules"][&bad]["error"]
            .as_str()
            .unwrap()
            .contains("找不到")
    );
    assert!(view["status"]["rules"][&main].get("error").is_none());
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_bad"), set(&[MAIN, OTHER]));
    assert!(host.cpr_account_groups.values().all(|g| !g.contains(BAD)));
}

#[tokio::test]
async fn rules_can_filter_by_account_type() {
    let mut host = cpr_host();
    host.accounts[0]["plan_type"] = json!("Team");
    host.accounts[1]["plan_type"] = json!("pro");
    host.accounts[2]["plan_type"] = json!(null);
    for a in ["acct_ok", "acct_bad", "acct_new"] {
        health(&mut host, a, "suspect");
    }
    let mut peer = Peer::start(admin_config()).await;
    let (_, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    assert_eq!(
        view["plans"],
        json!(["pro", "team", "unknown"]),
        "only accounts that can be probed"
    );

    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "Team 正常", "color": "#22C55E", "levels": ["ok"], "plans": ["team"]},
            {"group_id": MAIN, "levels": ["ok"], "plans": ["PRO", "unknown", "pro"]},
            {"name": "全部正常", "color": "#3B82F6", "levels": ["ok"]},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(
        view["rules"][1]["plans"],
        json!(["pro", "unknown"]),
        "normalized"
    );
    assert!(
        view["rules"][2].get("plans").is_none(),
        "no filter means every type"
    );
    let team = rule_id(&view, "Team 正常");
    let all = rule_id(&view, "全部正常");

    // 三个账号都变成正常（插件不在时确认的），重启后调整
    for a in ["acct_ok", "acct_bad", "acct_new"] {
        health(&mut host, a, "ok");
    }
    drop(peer);
    let mut peer = Peer::start(admin_config()).await;
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &team), set(&["acct_ok"]));
    assert_eq!(
        members(&host, &all),
        set(&["acct_ok", "acct_bad", "acct_new"])
    );
    assert_eq!(
        cpr(&host, "acct_ok"),
        set(&[OTHER]),
        "team is not pro/unknown"
    );
    assert_eq!(
        cpr(&host, "acct_bad"),
        set(&[BAD, MAIN, OTHER]),
        "BAD has no rule here"
    );
    assert_eq!(cpr(&host, "acct_new"), set(&[MAIN]));
}

fn weight_of(host: &FakeHost, account: &str) -> u16 {
    host.cpr_account_weights.get(account).copied().unwrap_or(1)
}

#[tokio::test]
async fn rule_weights_validate_and_follow_rule_order_precedence() {
    let mut host = cpr_host();
    host.accounts[0]["plan_type"] = json!("team");
    host.accounts[1]["plan_type"] = json!("team");
    health(&mut host, "acct_ok", "ok");
    health(&mut host, "acct_bad", "degraded");
    let mut peer = Peer::start(admin_config()).await;

    for bad_weight in [0_u64, 101_u64] {
        let (status, body) = save(
            &mut peer,
            &mut host,
            json!({"enabled": true, "rules": [
                {"name": "权重越界", "color": "#22C55EFF", "levels": ["ok"], "weight": bad_weight},
            ]}),
        )
        .await;
        assert_eq!(status, 400, "{body}");
    }

    // 规则 0（高优）针对 team 正常设权重 90；规则 1（低优）针对全部正常设权重 50；规则 2 为无权重的异常兜底组
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "Team 主力", "color": "#22C55EFF", "levels": ["ok"], "plans": ["team"], "weight": 90},
            {"group_id": MAIN, "levels": ["ok"], "weight": 50},
            {"group_id": BAD, "levels": ["suspect", "degraded"]},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let team_id = rule_id(&view, "Team 主力");
    let main_id = rule_id(&view, "主力");
    let bad_id = rule_id(&view, "隔离");

    // 1. acct_bad（team）从 degraded -> ok：同时命中规则 0 和规则 1，按顺序赢家为规则 0（权重 90）
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    assert_eq!(weight_of(&host, "acct_bad"), 90);
    assert_eq!(cpr(&host, "acct_bad"), set(&[MAIN, OTHER]));
    let (_, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    let change = &view["status"]["changes"][0];
    assert_eq!(change["weight_from"], 1);
    assert_eq!(change["weight_to"], 90);

    // 2. acct_bad 离开带权重规则进入无权重的异常组（degraded）：保持当前权重 90 不变，且移出其他分组只保留异常组并记录快照
    confirm(&mut peer, &mut host, "acct_bad", "degraded").await;
    peer.reconcile(&mut host).await;
    assert_eq!(weight_of(&host, "acct_bad"), 90);
    assert_eq!(cpr(&host, "acct_bad"), set(&[BAD]));

    // 3. 把规则 1（权重 50）调到规则 0 前面；随后切换到另一个同样命中多规则的场景，验证顺序改变后新顺序生效
    let (status, _) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"id": main_id, "group_id": MAIN, "levels": ["ok"], "weight": 50},
            {"id": team_id, "name": "Team 主力", "color": "#22C55EFF", "levels": ["ok"], "plans": ["team"], "weight": 90},
            {"id": bad_id, "group_id": BAD, "levels": ["suspect", "degraded"]},
        ]}),
    )
    .await;
    assert_eq!(status, 200);
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    assert_eq!(weight_of(&host, "acct_bad"), 50);

    // 4. 在同一条获胜带权重规则内部状态变化（如 suspect -> degraded），不覆盖管理员在 CPR 里手动调高的权重
    let (status, _) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"id": bad_id, "group_id": BAD, "levels": ["suspect", "degraded"], "weight": 20},
        ]}),
    )
    .await;
    assert_eq!(status, 200);
    health(&mut host, "acct_ok", "suspect");
    drop(peer);
    let mut peer = Peer::start(admin_config()).await;
    peer.reconcile(&mut host).await;
    assert_eq!(weight_of(&host, "acct_ok"), 20);
    host.cpr_account_weights.insert("acct_ok".into(), 65);
    confirm(&mut peer, &mut host, "acct_ok", "degraded").await;
    peer.reconcile(&mut host).await;
    assert_eq!(
        weight_of(&host, "acct_ok"),
        65,
        "staying in the same winning rule must not overwrite manual CPR weight edits"
    );
}

#[tokio::test]
async fn existing_group_and_weight_write_in_single_batch_update_and_owned_writes_weight_only() {
    // 场景 A：现有分组 + 权重必须在同一次 batch-update 写入
    let mut host = cpr_host();
    let mut peer = Peer::start(admin_config()).await;
    let (status, _) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"group_id": MAIN, "levels": ["ok"], "weight": 85},
            {"group_id": BAD, "levels": ["suspect", "degraded"], "weight": 10},
        ]}),
    )
    .await;
    assert_eq!(status, 200);
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    assert_eq!(
        host.cpr_writes,
        vec![json!({"accountIds": ["acct_bad"], "groupIds": [MAIN, OTHER], "weight": 85})]
    );

    // 场景 B：纯插件自建分组 + 权重时，batch-update 只传 weight，不传 groupIds
    let mut host = cpr_host();
    let mut peer = Peer::start(admin_config()).await;
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "纯自建权重组", "color": "#22C55EFF", "levels": ["ok"], "weight": 75},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let owned_id = rule_id(&view, "纯自建权重组");
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    assert_eq!(members(&host, &owned_id), set(&["acct_bad"]));
    assert_eq!(
        host.cpr_writes,
        vec![json!({"accountIds": ["acct_bad"], "weight": 75})]
    );
}

#[tokio::test]
async fn plan_change_triggers_rule_and_weight_migration_without_verdict_change() {
    let mut host = cpr_host();
    host.accounts[0]["plan_type"] = json!("plus");
    health(&mut host, "acct_ok", "ok");
    let mut peer = Peer::start(admin_config()).await;
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "Plus 组", "color": "#22C55EFF", "levels": ["ok"], "plans": ["plus"], "weight": 30},
            {"group_id": MAIN, "levels": ["ok"], "plans": ["team"], "weight": 95},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let plus_id = rule_id(&view, "Plus 组");
    peer.reconcile(&mut host).await;
    assert!(members(&host, &plus_id).is_empty());

    // acct_ok 判定保持 ok 不变，仅套餐由 plus 升为 team
    host.accounts[0]["plan_type"] = json!("team");
    host.groups
        .get_mut(&plus_id)
        .unwrap()
        .1
        .insert("acct_ok".into());
    peer.reconcile(&mut host).await;

    assert!(
        !members(&host, &plus_id).contains("acct_ok"),
        "leaving plus rule"
    );
    assert_eq!(cpr(&host, "acct_ok"), set(&[MAIN, OTHER]));
    assert_eq!(weight_of(&host, "acct_ok"), 95);
    let (_, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    let change = &view["status"]["changes"][0];
    assert_eq!(change["account_id"], "acct_ok");
    assert_eq!(change["from_plan"], "plus");
    assert_eq!(change["to_plan"], "team");
    assert_eq!(change["weight_to"], 95);
}

#[tokio::test]
async fn owned_group_ids_and_status_persist_across_restart() {
    let mut host = cpr_host();
    let mut peer = Peer::start(admin_config()).await;
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "测票正常", "color": "#22C55EFF", "levels": ["ok"]},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let owned_id = rule_id(&view, "测票正常");
    let owned_cpr_gid = support::plugin_group_id(&owned_id);
    confirm(&mut peer, &mut host, "acct_bad", "ok").await;
    peer.reconcile(&mut host).await;
    drop(peer);

    // 重启后不跑 reconcile，直接读取状态、CPR 分组列表与保存校验
    let mut peer = Peer::start(admin_config()).await;
    let (status, view) = peer
        .api("GET", "api/probe/groups", "", None, &mut host)
        .await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["status"]["changes"][0]["account_id"], "acct_bad");
    assert_eq!(
        view["status"]["rules"][&owned_id]["group_id"],
        owned_cpr_gid
    );

    let (status, cpr_list) = peer
        .api("GET", "api/probe/groups/cpr", "", None, &mut host)
        .await;
    assert_eq!(status, 200, "{cpr_list}");
    let owned_entry = cpr_list["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == owned_cpr_gid)
        .expect("owned group appears in CPR groups");
    assert_eq!(owned_entry["plugin"], true);

    let (status, err_body) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"group_id": owned_cpr_gid, "levels": ["ok"]},
        ]}),
    )
    .await;
    assert_eq!(
        status, 400,
        "owned group forbidden even right after restart: {err_body}"
    );
}

#[tokio::test]
async fn preview_and_manual_sync_align_all_accounts_and_are_idempotent() {
    let mut host = cpr_host();
    host.accounts[0]["plan_type"] = json!("team");
    host.accounts[1]["plan_type"] = json!("plus");
    host.accounts[2]["plan_type"] = json!("plus");
    // acct_bad 当前已在隔离组 BAD 与手动组 OTHER，权重被手动设为 42
    host.cpr_account_weights.insert("acct_bad".into(), 42);
    host.cpr_account_groups
        .insert("acct_ok".into(), set(&[BAD, OTHER]));
    let mut peer = Peer::start(admin_config()).await;

    // 未开启时预览和同步返回 400
    let (status, _) = peer
        .api(
            "POST",
            "api/probe/groups/preview",
            "",
            Some(json!({})),
            &mut host,
        )
        .await;
    assert_eq!(status, 400);

    // 规则：
    // 0) 自建分组 "Team 正常" (ok + team, weight 90)
    // 1) 现有分组 MAIN (ok, weight 60)
    // 2) 现有分组 BAD (suspect/degraded, 无权重：离开或命中不改权重)
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"name": "Team 正常", "color": "#22C55EFF", "levels": ["ok"], "plans": ["team"], "weight": 90},
            {"group_id": MAIN, "levels": ["ok"], "weight": 60},
            {"group_id": BAD, "levels": ["suspect", "degraded"]},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let team_id = rule_id(&view, "Team 正常");

    // 预览只读，不产生任何成员或权重写入
    let (status, preview) = peer
        .api(
            "POST",
            "api/probe/groups/preview",
            "",
            Some(json!({})),
            &mut host,
        )
        .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["total_accounts"], 3);
    assert_eq!(preview["affected_accounts"], 2);
    assert_eq!(preview["add_count"], 2); // acct_ok 加入 Team 正常 + MAIN
    assert_eq!(preview["remove_count"], 2); // acct_ok 移出 BAD，acct_bad 隔离移出 OTHER
    assert_eq!(preview["weight_change_count"], 1); // acct_ok 权重 1 -> 90
    assert!(members(&host, &team_id).is_empty());
    assert!(host.cpr_writes.is_empty());

    // 立即同步：acct_ok 对齐正常分组与权重 90，acct_bad 隔离只保留 BAD 并记录快照、保持权重 42，acct_key 不动
    let (status, synced) = peer
        .api(
            "POST",
            "api/probe/groups/sync",
            "",
            Some(json!({})),
            &mut host,
        )
        .await;
    assert_eq!(status, 200, "{synced}");
    assert_eq!(synced["affected_accounts"], 2);
    assert_eq!(members(&host, &team_id), set(&["acct_ok"]));
    assert_eq!(cpr(&host, "acct_ok"), set(&[MAIN, OTHER]));
    assert_eq!(weight_of(&host, "acct_ok"), 90);
    assert_eq!(cpr(&host, "acct_bad"), set(&[BAD]));
    assert_eq!(
        weight_of(&host, "acct_bad"),
        42,
        "unweighted rule keeps current CPR weight"
    );
    assert_eq!(
        cpr(&host, "acct_key"),
        set(&[MAIN]),
        "unsupported account untouched"
    );
    assert_eq!(synced["view"]["status"]["changes"][0]["source"], "manual");
    assert!(
        synced["view"]["status"]["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["account_id"] == "acct_ok" && c["weight_to"] == 90)
    );

    // 幂等验证：立即再次预览应无任何待变更项；随后跑后台 reconcile 也不重复写入
    let (status, preview2) = peer
        .api(
            "POST",
            "api/probe/groups/preview",
            "",
            Some(json!({})),
            &mut host,
        )
        .await;
    assert_eq!(status, 200, "{preview2}");
    assert_eq!(preview2["affected_accounts"], 0);
    let writes_before = host.cpr_writes.len();
    peer.reconcile(&mut host).await;
    assert_eq!(host.cpr_writes.len(), writes_before);
}

#[tokio::test]
async fn single_abnormal_isolates_with_snapshot_and_three_ok_restores_previous_groups() {
    let mut host = cpr_host();
    // acct_ok 原本在手动组 [MAIN, OTHER]，权重手动为 65
    host.cpr_account_groups
        .insert("acct_ok".into(), set(&[MAIN, OTHER]));
    host.cpr_account_weights.insert("acct_ok".into(), 65);
    let mut peer = Peer::start(admin_config()).await;

    // 只配了一条异常规则（含权重 10），没有配置 ok 规则
    let (status, view) = save(
        &mut peer,
        &mut host,
        json!({"enabled": true, "rules": [
            {"group_id": BAD, "levels": ["suspect", "degraded"], "weight": 10},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{view}");

    // 1 次疑似立刻触发隔离：清空原有手动分组并只留在 BAD，权重改成 10，同时保存原先的 [MAIN, OTHER] + 权重 65
    confirm(&mut peer, &mut host, "acct_ok", "suspect").await;
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_ok"), set(&[BAD]));
    assert_eq!(weight_of(&host, "acct_ok"), 10);
    assert_eq!(grouped_level(&host, "acct_ok"), "suspect");
    let prev = &host.get("history", "acct_ok/turnstate").unwrap()["grouped_previous"];
    assert_eq!(prev["group_ids"], json!([MAIN, OTHER]));
    assert_eq!(prev["weight"], 65);

    // 继续升级成降智：仍保持之前记录的 [MAIN, OTHER] 快照，不被 BAD 覆盖
    confirm(&mut peer, &mut host, "acct_ok", "degraded").await;
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_ok"), set(&[BAD]));
    assert_eq!(
        host.get("history", "acct_ok/turnstate").unwrap()["grouped_previous"]["group_ids"],
        json!([MAIN, OTHER])
    );

    // 恢复过程中：前两次 ok 不还原，第三次 ok 自动退出 BAD 并还原原先的 [MAIN, OTHER] 与权重 65，随后清除快照
    for _ in 0..2 {
        for t in ["gAAAAAticket-a", "gAAAAAticket-a"] {
            host.http.push_back(ticket_reply(Some(t), None));
        }
        let (s, _) = peer
            .api(
                "POST",
                "api/probe/start",
                "",
                Some(json!({"account_id":"acct_ok","method":"turnstate","model":"gpt-6-luna"})),
                &mut host,
            )
            .await;
        assert_eq!(s, 200);
        peer.reconcile(&mut host).await;
        assert_eq!(cpr(&host, "acct_ok"), set(&[BAD]));
    }

    // 第三次 ok（模拟期间 OTHER 在 CPR 被删除，剩余 MAIN 仍应顺利恢复而不因 404 卡住）
    host.cpr_groups.retain(|g| g["id"] != OTHER);
    for t in ["gAAAAAticket-a", "gAAAAAticket-a"] {
        host.http.push_back(ticket_reply(Some(t), None));
    }
    let (s, _) = peer
        .api(
            "POST",
            "api/probe/start",
            "",
            Some(json!({"account_id":"acct_ok","method":"turnstate","model":"gpt-6-luna"})),
            &mut host,
        )
        .await;
    assert_eq!(s, 200);
    peer.reconcile(&mut host).await;
    assert_eq!(cpr(&host, "acct_ok"), set(&[MAIN]));
    assert_eq!(weight_of(&host, "acct_ok"), 65);
    assert_eq!(grouped_level(&host, "acct_ok"), "ok");
    assert!(
        host.get("history", "acct_ok/turnstate")
            .unwrap()
            .get("grouped_previous")
            .is_none_or(Value::is_null)
    );
}
