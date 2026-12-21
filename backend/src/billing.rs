//! ChatGPT 订阅与账单：管理员点了才查，只发 GET
//!
//! - `/backend-api/subscriptions?account_id=`：套餐、有效状态、到期、自动续费，以及
//!   付款逾期时的 `became_delinquent_timestamp` / `grace_period_end_timestamp`
//! - `/backend-api/payments/transaction-history?account_id=&limit=20[&cursor=]`：账单分页
//!
//! 发票只给 HTTPS 的 `invoice.stripe.com/i/` 链接，令牌不会发给 Stripe 或回到浏览器

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chatgpt::{Problem, Session, encode};
use crate::clock::{now_ms, parse_rfc3339};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub plan_type: String,
    /// active / past_due / inactive / expired / free / unknown
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub will_renew: Option<bool>,
    /// 付款逾期时 ChatGPT 保留套餐到宽限期结束
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delinquent_since_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_ends_at_ms: Option<i64>,
    pub checked_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    pub id: String,
    pub created_at_ms: i64,
    /// 最小货币单位，和上游一致
    pub amount: i64,
    pub currency: String,
    pub status: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct History {
    pub transactions: Vec<Transaction>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub next_cursor: String,
    pub checked_at_ms: i64,
    /// 第一页一并读取的订阅（看宽限期与逾期状态）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription: Option<Subscription>,
    /// 账单接口不可读（如 Team 成员无发票权限）但订阅读到了时的说明
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// 订阅接口未读到时的说明
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_problem: Option<String>,
}

/// 扣款没成功：套餐有风险
pub const FAILED: [&str; 7] = [
    "failed",
    "past_due",
    "unpaid",
    "uncollectible",
    "requires_payment_method",
    "requires_action",
    "incomplete",
];
/// 续费账单已出，还没付
pub const DUE: [&str; 3] = ["due", "open", "pending"];

/// 最近一笔账单的问题：`failed`（扣款失败）、`due`（待续费）或没有
#[must_use]
pub fn issue(status: &str) -> Option<&'static str> {
    let s = status.trim().to_ascii_lowercase();
    if FAILED.contains(&s.as_str()) {
        Some("failed")
    } else if DUE.contains(&s.as_str()) {
        Some("due")
    } else {
        None
    }
}

fn label(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 100
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"_. -".contains(c))
}

fn plan_name(s: &str) -> bool {
    label(s) && s.as_bytes()[0].is_ascii_alphabetic() && s.len() <= 80
}

/// 分页游标只放行简单字符
#[must_use]
pub fn valid_cursor(s: &str) -> bool {
    s.len() <= 1024
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_+/=:.-".contains(&c))
}

/// 只认 Stripe 托管的发票页
#[must_use]
pub fn safe_invoice_url(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("https://invoice.stripe.com/i/") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 2048
        && rest
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-./?=&%~:+".contains(&c))
}

/// RFC 3339 或 Unix 秒 / 毫秒；别的格式丢掉，不让整次查询失败
fn moment(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::String(s) => parse_rfc3339(s),
        Value::Number(n) => {
            let x = n.as_f64()?;
            #[allow(clippy::cast_possible_truncation)]
            if (1e9..1e11).contains(&x) {
                Some((x * 1000.0) as i64)
            } else if (1e12..1e14).contains(&x) {
                Some(x as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `subscriptions` 的回答
///
/// # Errors
/// 不是预期的 JSON、账号对不上或套餐、到期时间无法识别时返回错误
pub fn parse_subscription(body: &[u8], workspace: &str, now: i64) -> Result<Subscription, Problem> {
    let bad = |m: &str| Problem::new("invalid_response", m);
    let v: Value = serde_json::from_slice(body).map_err(|_| bad("ChatGPT 返回了无法识别的数据"))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default();
    let b = |k: &str| v.get(k).and_then(Value::as_bool);
    if !s("account_id").is_empty() && s("account_id") != workspace {
        return Err(Problem::new(
            "account_mismatch",
            "订阅响应与当前账号不一致，已拒绝使用",
        ));
    }
    let plan = s("plan_type");
    if !plan_name(plan) {
        return Err(bad("上游未返回可识别的套餐信息"));
    }
    let expires = match v.get("active_until") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if t.is_empty() => None,
        Some(Value::String(t)) => {
            Some(parse_rfc3339(t).ok_or_else(|| bad("上游返回的订阅到期时间无法识别"))?)
        }
        Some(_) => return Err(bad("上游返回的订阅到期时间无法识别")),
    };
    let active = b("is_active");
    let delinquent = b("is_delinquent");
    let status = if plan == "free" {
        "free"
    } else if delinquent == Some(true) {
        "past_due"
    } else if active == Some(true) {
        "active"
    } else if active.is_some() {
        if expires.is_some_and(|e| e <= now) {
            "expired"
        } else {
            "inactive"
        }
    } else {
        match expires {
            Some(e) if e > now => "active",
            Some(_) => "expired",
            None => "unknown",
        }
    };
    let raw_grace = moment(v.get("grace_period_end_timestamp"))
        .or_else(|| moment(v.get("grace_period_ends_at")));
    // 仅当仍在逾期，或上游未明确给出 is_delinquent=false 且宽限期在未来时保留；
    // 只要明确 is_delinquent=false，即使保留了旧宽限期时间戳也视为已恢复
    let grace_ends_at_ms = raw_grace
        .filter(|&g| status == "past_due" || (delinquent.is_none() && status != "free" && g > now));
    let delinquent_since_ms = moment(v.get("became_delinquent_timestamp"))
        .or_else(|| moment(v.get("delinquent_since")))
        .filter(|_| status == "past_due" || grace_ends_at_ms.is_some());
    Ok(Subscription {
        plan_type: plan.to_owned(),
        status: status.to_owned(),
        expires_at_ms: expires,
        will_renew: b("will_renew"),
        delinquent_since_ms,
        grace_ends_at_ms,
        checked_at_ms: now,
    })
}

/// `transaction-history` 的一页
///
/// # Errors
/// 不是预期的 JSON、字段无法识别或游标不对时返回错误
pub fn parse_history(body: &[u8], cursor: &str, now: i64) -> Result<History, Problem> {
    #[derive(Deserialize)]
    struct Product {
        #[serde(default)]
        plan: String,
    }
    #[derive(Deserialize)]
    struct Row {
        #[serde(default)]
        id: String,
        #[serde(default)]
        created_at: String,
        amount: Value,
        #[serde(default)]
        currency: String,
        #[serde(default)]
        status: String,
        #[serde(default, rename = "type")]
        kind: String,
        #[serde(default)]
        invoice_url: String,
        product: Option<Product>,
    }
    #[derive(Deserialize)]
    struct Wire {
        transactions: Option<Vec<Row>>,
        #[serde(default)]
        next_cursor: Option<String>,
    }
    let bad = |m: &str| Problem::new("invalid_response", m);
    let w: Wire =
        serde_json::from_slice(body).map_err(|_| bad("ChatGPT 返回的账单数据无法识别"))?;
    let next = w.next_cursor.unwrap_or_default();
    let Some(rows) = w.transactions else {
        return Err(bad("ChatGPT 返回的账单数据无法识别"));
    };
    if rows.len() > 100 || !valid_cursor(&next) || (!next.is_empty() && next == cursor) {
        return Err(bad("ChatGPT 返回的账单数据无法识别"));
    }
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let amount = match &r.amount {
            Value::Number(n) => n
                .as_i64()
                .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
            _ => None,
        }
        .filter(|a| a.unsigned_abs() <= 1_000_000_000_000);
        let plan = r.product.map(|p| p.plan).unwrap_or_default();
        let (Some(created), Some(amount)) = (parse_rfc3339(&r.created_at), amount) else {
            return Err(bad("ChatGPT 返回的账单字段无法识别"));
        };
        if r.currency.len() != 3
            || !r.currency.bytes().all(|c| c.is_ascii_alphabetic())
            || !label(&r.id)
            || !label(&r.status)
            || !(r.kind.is_empty() || label(&r.kind))
            || !(plan.is_empty() || label(&plan))
        {
            return Err(bad("ChatGPT 返回的账单字段无法识别"));
        }
        out.push(Transaction {
            id: r.id,
            created_at_ms: created,
            amount,
            currency: r.currency.to_ascii_uppercase(),
            status: r.status,
            kind: r.kind,
            plan,
            document_url: safe_invoice_url(&r.invoice_url).then_some(r.invoice_url),
        });
    }
    Ok(History {
        transactions: out,
        next_cursor: next,
        checked_at_ms: now,
        subscription: None,
        problem: None,
        subscription_problem: None,
    })
}

/// 查订阅
///
/// # Errors
/// 账号不能查、上游拒绝或回答无法识别时返回错误
pub async fn subscription(session: &Session<'_>) -> Result<Subscription, Problem> {
    let body = session
        .get(&format!(
            "/backend-api/subscriptions?account_id={}",
            encode(&session.workspace)
        ))
        .await?;
    let sub = parse_subscription(&body, &session.workspace, now_ms())?;
    if session.leaks(&sub.plan_type) {
        return Err(Problem::new(
            "invalid_response",
            "上游未返回可识别的套餐信息",
        ));
    }
    Ok(sub)
}

/// 查第一页账单记录（不顺带查订阅）
///
/// # Errors
/// 游标或账号无效、上游拒绝或账单字段无法识别时返回错误
pub async fn history_page(session: &Session<'_>, cursor: &str) -> Result<History, Problem> {
    let mut path = format!(
        "/backend-api/payments/transaction-history?account_id={}&limit=20",
        encode(&session.workspace)
    );
    if !cursor.is_empty() {
        path.push_str("&cursor=");
        path.push_str(&encode(cursor));
    }
    let body = session.get(&path).await?;
    let h = parse_history(&body, cursor, now_ms())?;
    let raw = serde_json::to_string(&h.transactions).unwrap_or_default();
    if session.leaks(&raw) || session.leaks(&h.next_cursor) {
        return Err(Problem::new(
            "invalid_response",
            "ChatGPT 返回的账单字段无法识别",
        ));
    }
    Ok(h)
}

/// 查一页账单；第一页同时查订阅，确保无论账单行状态如何（含上月已付、待支付或 Team 成员无发票权限）都能读到宽限期
///
/// # Errors
/// 游标无效、账号不能查、上游拒绝或账单与订阅均无法识别时返回错误
pub async fn history(session: &Session<'_>, cursor: &str) -> Result<History, Problem> {
    if !valid_cursor(cursor) {
        return Err(Problem::new(
            "invalid_cursor",
            "账单分页参数无效，请重新查询",
        ));
    }
    if !cursor.is_empty() {
        return history_page(session, cursor).await;
    }

    let hist = match history_page(session, "").await {
        Ok(h) => Ok(h),
        Err(p) if p.stops_query() || p.code == "account_mismatch" => return Err(p),
        Err(p) => Err(p),
    };
    let sub = match subscription(session).await {
        Ok(s) => Ok(s),
        Err(p) if p.code == "account_mismatch" => return Err(p),
        Err(p) if p.stops_query() && hist.is_err() => return Err(p),
        Err(p) => Err(p),
    };

    match (hist, sub) {
        (Ok(mut h), Ok(mut s)) => {
            clear_stale_grace_if_paid(&mut s, &h.transactions);
            h.subscription = Some(s);
            Ok(h)
        }
        (Ok(mut h), Err(sub_err)) => {
            h.subscription_problem = Some(sub_err.message);
            Ok(h)
        }
        (Err(hist_err), Ok(s)) => Ok(History {
            transactions: Vec::new(),
            next_cursor: String::new(),
            checked_at_ms: s.checked_at_ms,
            subscription: Some(s),
            problem: Some(hist_err.message),
            subscription_problem: None,
        }),
        (Err(hist_err), Err(_)) => Err(hist_err),
    }
}

/// 若订阅已为 `active` 且最新账单已结清，去掉未下发 `is_delinquent=false` 时残留的宽限期标记
pub fn clear_stale_grace_if_paid(sub: &mut Subscription, rows: &[Transaction]) {
    if sub.status == "active" && newest(rows).is_some_and(|t| issue(&t.status).is_none()) {
        sub.grace_ends_at_ms = None;
        sub.delinquent_since_ms = None;
    }
}

/// 一页里最新的一笔；同一时间戳优先已结清账单，再取列表更靠前者
#[must_use]
pub fn newest(rows: &[Transaction]) -> Option<&Transaction> {
    rows.iter()
        .enumerate()
        .max_by_key(|(idx, t)| {
            (
                t.created_at_ms,
                issue(&t.status).is_none(),
                std::cmp::Reverse(*idx),
            )
        })
        .map(|(_, t)| t)
}

/// 列表上记下的最近一笔支付与订阅宽限期（不含发票链接和凭据）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastPayment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub currency: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
    pub checked_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_will_renew: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_checked_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delinquent_since_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_ends_at_ms: Option<i64>,
}

impl LastPayment {
    #[must_use]
    pub fn of(h: &History) -> Option<Self> {
        let sub = h.subscription.as_ref();
        if let Some(t) = newest(&h.transactions) {
            return Some(Self {
                created_at_ms: Some(t.created_at_ms),
                amount: Some(t.amount),
                currency: t.currency.clone(),
                status: t.status.clone(),
                plan: if t.plan.is_empty() {
                    sub.map(|s| s.plan_type.clone()).unwrap_or_default()
                } else {
                    t.plan.clone()
                },
                checked_at_ms: h.checked_at_ms,
                subscription_status: sub.map(|s| s.status.clone()),
                subscription_expires_at_ms: sub.and_then(|s| s.expires_at_ms),
                subscription_will_renew: sub.and_then(|s| s.will_renew),
                subscription_checked_at_ms: sub.map(|s| s.checked_at_ms),
                delinquent_since_ms: sub.and_then(|s| s.delinquent_since_ms),
                grace_ends_at_ms: sub.and_then(|s| s.grace_ends_at_ms),
            });
        }
        let s = sub?;
        Some(Self::from_subscription(s))
    }

    #[must_use]
    pub fn from_subscription(s: &Subscription) -> Self {
        Self {
            created_at_ms: None,
            amount: None,
            currency: String::new(),
            status: s.status.clone(),
            plan: s.plan_type.clone(),
            checked_at_ms: s.checked_at_ms,
            subscription_status: Some(s.status.clone()),
            subscription_expires_at_ms: s.expires_at_ms,
            subscription_will_renew: s.will_renew,
            subscription_checked_at_ms: Some(s.checked_at_ms),
            delinquent_since_ms: s.delinquent_since_ms,
            grace_ends_at_ms: s.grace_ends_at_ms,
        }
    }

    #[must_use]
    pub fn with_subscription(existing: Option<Self>, s: &Subscription) -> Self {
        match existing {
            Some(mut p) => {
                let recovered_without_bill = s.status == "active"
                    && s.grace_ends_at_ms.is_none()
                    && issue(&p.status).is_some()
                    && (p.subscription_status.as_deref() == Some("past_due")
                        || p.grace_ends_at_ms.is_some()
                        || p.subscription_expires_at_ms != s.expires_at_ms);
                if p.plan.is_empty() {
                    p.plan.clone_from(&s.plan_type);
                }
                if p.created_at_ms.is_none() {
                    p.status.clone_from(&s.status);
                } else if recovered_without_bill {
                    p.created_at_ms = None;
                    p.amount = None;
                    p.currency.clear();
                    p.status.clone_from(&s.status);
                }
                p.checked_at_ms = s.checked_at_ms;
                p.subscription_status = Some(s.status.clone());
                p.subscription_expires_at_ms = s.expires_at_ms;
                p.subscription_will_renew = s.will_renew;
                p.subscription_checked_at_ms = Some(s.checked_at_ms);
                p.delinquent_since_ms = s.delinquent_since_ms;
                p.grace_ends_at_ms = s.grace_ends_at_ms;
                p
            }
            None => Self::from_subscription(s),
        }
    }

    /// 仅查订阅后是否需要顺带同步最新账单（如先前待支付/扣款失败、宽限期恢复，或到期日发生变化）
    #[must_use]
    pub fn needs_billing_sync(&self, sub: &Subscription) -> bool {
        issue(&self.status).is_some()
            || self.grace_ends_at_ms.is_some()
            || self.subscription_status.as_deref() == Some("past_due")
            || (self.created_at_ms.is_some()
                && self.subscription_expires_at_ms != sub.expires_at_ms)
    }

    /// 查询账单成功但订阅读不到时，保留最近一次可用的订阅信息。
    pub fn retain_subscription_from(&mut self, previous: Self) {
        self.subscription_checked_at_ms = previous.subscription_checked_at_ms.or_else(|| {
            (previous.subscription_status.is_some() || previous.grace_ends_at_ms.is_some())
                .then_some(previous.checked_at_ms)
        });
        self.subscription_status = previous.subscription_status;
        self.subscription_expires_at_ms = previous.subscription_expires_at_ms;
        self.subscription_will_renew = previous.subscription_will_renew;
        self.delinquent_since_ms = previous.delinquent_since_ms;
        self.grace_ends_at_ms = previous.grace_ends_at_ms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn subscription_states() {
        let p = |b: &str| parse_subscription(b.as_bytes(), "ws", NOW).unwrap();
        assert_eq!(p(r#"{"plan_type":"free"}"#).status, "free");
        let s = p(
            r#"{"account_id":"ws","plan_type":"plus","is_active":true,"is_delinquent":true,
            "active_until":"2027-01-01T00:00:00Z","became_delinquent_timestamp":1799000000,
            "grace_period_end_timestamp":"2027-01-08T00:00:00Z"}"#,
        );
        assert_eq!(s.status, "past_due");
        assert_eq!(s.delinquent_since_ms, Some(1_799_000_000_000));
        assert!(s.grace_ends_at_ms.is_some());
        assert_eq!(
            p(r#"{"plan_type":"plus","is_active":false,"active_until":"2020-01-01T00:00:00Z"}"#)
                .status,
            "expired"
        );
        assert_eq!(
            p(r#"{"plan_type":"plus","active_until":"2099-01-01T00:00:00Z"}"#).status,
            "active"
        );
        assert_eq!(p(r#"{"plan_type":"plus"}"#).status, "unknown");
        // 认不出的时间格式只丢掉那一项
        assert_eq!(
            p(r#"{"plan_type":"plus","grace_period_end_timestamp":"soon"}"#).grace_ends_at_ms,
            None
        );
        // 明确 is_delinquent=false 时，即使保留了旧宽限期时间戳也视为已恢复；未给出 is_delinquent 且在未来时仍保留
        assert_eq!(
            p(r#"{"plan_type":"plus","is_active":true,"is_delinquent":false,"grace_period_end_timestamp":1700000000}"#)
                .grace_ends_at_ms,
            None
        );
        assert_eq!(
            p(r#"{"plan_type":"plus","is_active":true,"is_delinquent":false,"grace_period_end_timestamp":1900000000000}"#)
                .grace_ends_at_ms,
            None
        );
        assert_eq!(
            p(r#"{"plan_type":"plus","is_active":true,"grace_period_end_timestamp":1900000000000}"#)
                .grace_ends_at_ms,
            Some(1_900_000_000_000)
        );
    }

    #[test]
    fn subscription_rejects_other_account_and_odd_plan() {
        assert_eq!(
            parse_subscription(br#"{"account_id":"x","plan_type":"plus"}"#, "ws", NOW)
                .unwrap_err()
                .code,
            "account_mismatch"
        );
        assert!(parse_subscription(br#"{"plan_type":"<b>"}"#, "ws", NOW).is_err());
        assert!(
            parse_subscription(br#"{"plan_type":"plus","active_until":5}"#, "ws", NOW).is_err()
        );
    }

    #[test]
    fn history_page() {
        let body = br#"{"transactions":[
            {"id":"in_1","created_at":"2026-10-01T00:00:00Z","amount":2000,"currency":"usd","status":"paid","type":"invoice",
             "invoice_url":"https://invoice.stripe.com/i/acct_1/test_abc?s=ap","product":{"plan":"plus"}},
            {"id":"in_2","created_at":"2026-11-01T00:00:00Z","amount":2000.0,"currency":"usd","status":"failed",
             "invoice_url":"https://evil.example/i/x"}],"next_cursor":"c2"}"#;
        let h = parse_history(body, "", NOW).unwrap();
        assert_eq!(h.transactions.len(), 2);
        assert_eq!(h.transactions[0].currency, "USD");
        assert!(h.transactions[0].document_url.is_some());
        assert!(h.transactions[1].document_url.is_none());
        assert_eq!(newest(&h.transactions).unwrap().id, "in_2");
        let last = LastPayment::of(&h).unwrap();
        assert_eq!(last.status, "failed");
        assert_eq!(issue(&last.status), Some("failed"));
    }

    #[test]
    fn history_rejects_bad_pages() {
        assert!(parse_history(br#"{}"#, "", NOW).is_err());
        assert!(parse_history(br#"{"transactions":[],"next_cursor":"c"}"#, "c", NOW).is_err());
        assert!(
            parse_history(
                br#"{"transactions":[{"id":"x","created_at":"2026-10-01T00:00:00Z","amount":1.5,"currency":"usd","status":"paid"}]}"#,
                "",
                NOW
            )
            .is_err()
        );
        assert!(
            parse_history(
                br#"{"transactions":[{"id":"x","created_at":"2026-10-01T00:00:00Z","amount":1,"currency":"us","status":"paid"}]}"#,
                "",
                NOW
            )
            .is_err()
        );
    }

    #[test]
    fn invoice_urls() {
        assert!(safe_invoice_url("https://invoice.stripe.com/i/acct_1/abc"));
        assert!(!safe_invoice_url("http://invoice.stripe.com/i/acct_1/abc"));
        assert!(!safe_invoice_url("https://invoice.stripe.com.evil/i/x"));
        assert!(!safe_invoice_url("https://invoice.stripe.com/i/"));
        assert!(!safe_invoice_url("https://invoice.stripe.com/i/x#frag"));
        assert!(!safe_invoice_url(
            "https://invoice.stripe.com/i/x\"><script>"
        ));
    }

    #[test]
    fn issues() {
        assert_eq!(issue("Past_Due"), Some("failed"));
        assert_eq!(issue("open"), Some("due"));
        assert_eq!(issue("paid"), None);
    }

    #[test]
    fn last_payment_keeps_subscription_grace_even_without_transactions() {
        let sub = parse_subscription(
            br#"{"plan_type":"team","is_active":true,"is_delinquent":true,"became_delinquent_timestamp":1799000000,"grace_period_end_timestamp":1801000000}"#,
            "ws",
            NOW,
        )
        .unwrap();
        let mut h = parse_history(br#"{"transactions":[],"next_cursor":""}"#, "", NOW).unwrap();
        h.subscription = Some(sub.clone());
        let last = LastPayment::of(&h).unwrap();
        assert_eq!(last.created_at_ms, None);
        assert_eq!(last.status, "past_due");
        assert_eq!(last.subscription_status.as_deref(), Some("past_due"));
        assert_eq!(last.grace_ends_at_ms, Some(1_801_000_000_000));

        // 旧版状态记录反序列化兼容，且订阅恢复后清掉旧宽限期
        let legacy: LastPayment = serde_json::from_str(
            r#"{"created_at_ms":1790000000000,"amount":2000,"currency":"USD","status":"paid","plan":"plus","checked_at_ms":1790000000000,"grace_ends_at_ms":1791000000000}"#,
        )
        .unwrap();
        assert_eq!(legacy.created_at_ms, Some(1_790_000_000_000));
        let recovered = parse_subscription(
            br#"{"plan_type":"plus","is_active":true,"is_delinquent":false}"#,
            "ws",
            NOW,
        )
        .unwrap();
        let merged = LastPayment::with_subscription(Some(legacy), &recovered);
        assert_eq!(merged.status, "paid");
        assert_eq!(merged.subscription_status.as_deref(), Some("active"));
        assert_eq!(merged.grace_ends_at_ms, None);
    }

    #[test]
    fn newest_prefers_settled_on_same_timestamp_and_clears_stale_issue_on_recovery() {
        let h = parse_history(
            br#"{"transactions":[
                {"id":"in_paid","created_at":"2026-12-20T00:00:00Z","amount":2000,"currency":"usd","status":"paid"},
                {"id":"in_open","created_at":"2026-12-20T00:00:00Z","amount":2000,"currency":"usd","status":"open"}
            ],"next_cursor":""}"#,
            "",
            NOW,
        )
        .unwrap();
        assert_eq!(newest(&h.transactions).unwrap().id, "in_paid");

        // 之前账单待支付且在宽限期，订阅恢复有效且无宽限期但又查不到新账单时，不能一直残留待支付标签
        let unpaid = LastPayment {
            created_at_ms: Some(1_790_000_000_000),
            amount: Some(2000),
            currency: "USD".to_owned(),
            status: "open".to_owned(),
            plan: "plus".to_owned(),
            checked_at_ms: NOW - 10_000,
            subscription_status: Some("past_due".to_owned()),
            subscription_expires_at_ms: Some(1_793_491_200_000),
            subscription_will_renew: Some(true),
            subscription_checked_at_ms: Some(NOW - 10_000),
            delinquent_since_ms: Some(1_790_000_000_000),
            grace_ends_at_ms: Some(1_900_000_000_000),
        };
        let recovered = parse_subscription(
            br#"{"plan_type":"plus","is_active":true,"is_delinquent":false,"active_until":"2027-01-20T00:00:00Z","will_renew":true,"grace_period_end_timestamp":1900000000}"#,
            "ws",
            NOW,
        )
        .unwrap();
        assert!(unpaid.needs_billing_sync(&recovered));
        let merged = LastPayment::with_subscription(Some(unpaid), &recovered);
        assert_eq!(merged.status, "active");
        assert_eq!(merged.created_at_ms, None);
        assert_eq!(merged.grace_ends_at_ms, None);
    }
}
