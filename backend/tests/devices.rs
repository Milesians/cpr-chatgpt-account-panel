mod support;

use serde_json::{Value, json};
use support::{FakeHost, Peer};

fn hash(ch: char) -> String {
    std::iter::repeat_n(ch, 64).collect()
}

fn admin_ok(data: Value) -> (u16, Value) {
    (200, json!({"code": 200, "message": "ok", "data": data}))
}

fn admin_devices(version: &str, rows: &[(char, &str, bool, bool)]) -> (u16, Value) {
    let devices: Vec<Value> = rows
        .iter()
        .map(|(ch, name, current, can_sign_out)| {
            json!({
                "id": hash(*ch),
                "name": name,
                "platform": "macOS",
                "apps": ["Codex"],
                "current": current,
                "credentialSession": current,
                "trusted": false,
                "canSignOut": can_sign_out,
                "location": "Tokyo · JP",
                "signedInAt": "2026-12-31T00:00:00Z",
                "signedInAtDisplay": "2026-12-31 08:00:00",
            })
        })
        .collect();
    admin_ok(json!({
        "version": version,
        "devices": devices,
        "checkedAt": "2027-01-01T00:00:00Z",
        "checkedAtDisplay": "2027-01-01 08:00:00",
    }))
}

fn sign_out_ok(completed: usize, all_requested: bool) -> (u16, Value) {
    admin_ok(json!({
        "completed": completed,
        "allRequested": all_requested,
        "problem": null,
    }))
}

fn sign_out_err(code: &str, message: &str) -> (u16, Value) {
    admin_ok(json!({
        "completed": 0,
        "allRequested": false,
        "problem": {
            "code": code,
            "message": message,
        }
    }))
}

#[tokio::test]
async fn listing_uses_cpr_admin_without_touching_credentials() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    host.cpr_devices_replies.push_back(admin_devices(
        &ver,
        &[
            ('1', "dev-cpr", true, false),
            ('2', "dev-other", false, true),
        ],
    ));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api("GET", "api/devices", "id=acct_a", None, &mut host)
        .await;
    assert_eq!(code, 200, "{body}");
    let d = &body["devices"];
    assert_eq!(d["version"], ver);
    assert_eq!(d["in_use_known"], true);
    assert_eq!(d["devices"][0]["in_use"], true);
    assert_eq!(d["devices"][0]["location"], "Tokyo · JP");
    assert_eq!(d["devices"][1]["apps"], json!(["Codex"]));
    assert_eq!(
        host.cpr_admin_calls,
        vec!["GET /api/admin/accounts/devices"]
    );
    assert!(host.seen_http.is_empty());
    assert!(
        !host.calls.iter().any(|c| c == "host.auth.get"),
        "device listing must not read credentials: {:?}",
        host.calls
    );
}

#[tokio::test]
async fn one_device_with_version_calls_cpr_sign_out_directly() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    let dev_id = hash('2');
    host.cpr_device_sign_out_replies
        .push_back(sign_out_ok(1, false));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "device": dev_id, "version": ver})),
            &mut host,
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["signed_out"], 1);
    assert_eq!(
        host.cpr_admin_calls,
        vec!["POST /api/admin/accounts/devices/sign-out"]
    );
    assert_eq!(
        host.cpr_device_sign_out_calls,
        vec![json!({
            "accountId": "acct_a",
            "version": ver,
            "scope": "one",
            "deviceId": dev_id,
        })]
    );
    assert!(host.seen_http.is_empty());
    assert!(!host.calls.iter().any(|c| c == "host.auth.get"));
}

#[tokio::test]
async fn cprs_own_session_cannot_be_signed_out_alone() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    let cpr_id = hash('1');
    host.cpr_devices_replies.push_back(admin_devices(
        &ver,
        &[
            ('1', "dev-cpr", true, false),
            ('2', "dev-phone", false, true),
        ],
    ));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "device": cpr_id})),
            &mut host,
        )
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "device_in_use");
    assert!(host.cpr_device_sign_out_calls.is_empty());
}

#[tokio::test]
async fn others_keeps_cpr_session_and_rechecks_before_each_sign_out() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    let all = [
        ('1', "dev-cpr", true, false),
        ('2', "dev-a", false, true),
        ('3', "dev-b", false, true),
    ];
    host.cpr_devices_replies.extend([
        admin_devices(&ver, &all),
        admin_devices(&ver, &all),
        admin_devices(
            &ver,
            &[('1', "dev-cpr", true, false), ('3', "dev-b", false, true)],
        ),
        admin_devices(&ver, &[('1', "dev-cpr", true, false)]),
    ]);
    host.cpr_device_sign_out_replies
        .extend([sign_out_ok(1, false), sign_out_ok(1, false)]);
    let mut peer = Peer::start(json!({})).await;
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
    assert_eq!(body["signed_out"], 2);
    assert_eq!(
        host.cpr_device_sign_out_calls,
        vec![
            json!({
                "accountId": "acct_a",
                "version": ver,
                "scope": "one",
                "deviceId": hash('2'),
            }),
            json!({
                "accountId": "acct_a",
                "version": ver,
                "scope": "one",
                "deviceId": hash('3'),
            }),
        ]
    );
    assert!(host.seen_http.is_empty());
}

#[tokio::test]
async fn others_stops_when_a_new_device_signs_in() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    host.cpr_devices_replies.extend([
        admin_devices(
            &ver,
            &[('1', "dev-cpr", true, false), ('2', "dev-a", false, true)],
        ),
        admin_devices(
            &ver,
            &[
                ('1', "dev-cpr", true, false),
                ('2', "dev-a", false, true),
                ('9', "dev-new", false, true),
            ],
        ),
    ]);
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "others": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "devices_changed");
    assert!(host.cpr_device_sign_out_calls.is_empty());
}

#[tokio::test]
async fn others_needs_to_know_cprs_session() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    host.cpr_devices_replies.push_back(admin_devices(
        &ver,
        &[('2', "dev-a", false, true), ('3', "dev-b", false, true)],
    ));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "others": true})),
            &mut host,
        )
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "in_use_unknown");
}

#[tokio::test]
async fn all_uses_cpr_official_logout_all() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    host.cpr_devices_replies.push_back(admin_devices(
        &ver,
        &[('1', "dev-cpr", true, false), ('2', "dev-a", false, true)],
    ));
    host.cpr_device_sign_out_replies
        .push_back(sign_out_ok(0, true));
    let mut peer = Peer::start(json!({})).await;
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
    assert_eq!(body["signed_out"], 0);
    assert_eq!(body["cpr_voided"], true);
    assert_eq!(body["all_requested"], true);
    assert_eq!(
        host.cpr_device_sign_out_calls,
        vec![json!({
            "accountId": "acct_a",
            "version": ver,
            "scope": "all",
            "confirmed": true,
        })]
    );
    assert!(host.seen_http.is_empty());
    assert!(!host.calls.iter().any(|c| c == "host.auth.get"));
}

#[tokio::test]
async fn all_reports_cpr_voided_early_from_cpr_problem() {
    let mut host = FakeHost::new(&["acct_a"]);
    let ver = hash('a');
    host.cpr_device_sign_out_replies.push_back(sign_out_err(
        "cpr_voided_early",
        "账号凭据已失效，操作已停止，请重新授权",
    ));
    let mut peer = Peer::start(json!({})).await;
    let (code, body) = peer
        .api(
            "POST",
            "api/devices/sign-out",
            "",
            Some(json!({"id": "acct_a", "all": true, "version": ver})),
            &mut host,
        )
        .await;
    assert_eq!(code, 502, "{body}");
    assert_eq!(body["error"]["code"], "cpr_voided_early");
}

#[tokio::test]
async fn a_sign_out_names_exactly_one_target() {
    let mut host = FakeHost::new(&["acct_a"]);
    let mut peer = Peer::start(json!({})).await;
    for body in [
        json!({"id": "acct_a"}),
        json!({"id": "acct_a", "device": "x", "all": true}),
        json!({"id": "acct_a", "others": true, "all": true}),
        json!({"id": "acct_a", "all": true, "extra": 1}),
    ] {
        let (code, _) = peer
            .api("POST", "api/devices/sign-out", "", Some(body), &mut host)
            .await;
        assert_eq!(code, 400);
    }
    assert!(host.seen_http.is_empty());
    assert!(host.cpr_device_sign_out_calls.is_empty());
}
