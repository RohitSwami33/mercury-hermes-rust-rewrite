//! Read-only `billing.state` / `subscription.state` (pinned `BillingStateResult` /
//! `SubscriptionStateResult`): structured Portal reads via the engine, fail-open
//! like upstream — a logged-out, free-tier, or unreachable Portal answers a valid
//! empty view with `ok: true`, never a JSON-RPC error. No charge or plan mutations
//! and no step-up flow live here. Money stays decimal strings end-to-end (the
//! Portal emits strings; display forms are formatted here exactly as upstream's
//! `format_money`). The shared two-bar dollar `usage` model and window-plan
//! `plan_usage` have no Mercury account snapshot source, so they stay fail-open
//! (`{available: false}` / null) rather than substituting local session counts.
use super::*;
use mercury_engine::portal::{PortalStateFetch, has_free_tier_account};

impl Shared {
    pub(super) async fn billing_state(&self, params: &Value) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        Ok(billing_state_value().await)
    }

    pub(super) async fn subscription_state(&self, params: &Value) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        Ok(subscription_state_value().await)
    }
}

// The Portal account is install-wide (portal-oauth.json, the disconnect
// marker, and the free tier all live under `Session::default_dir()`), so
// billing resolves that directory — via the engine's no-arg reads — rather
// than this profile's library root, which differs for a named profile.
async fn billing_state_value() -> Value {
    let fetch = mercury_engine::portal::billing_state().await;
    // The Nous free tier has no account to bill: answered locally, without a
    // Portal round-trip. A real account above always wins over a stale guest.
    let free_tier = matches!(fetch, PortalStateFetch::LoggedOut) && has_free_tier_account();
    serialize_billing_state(&fetch, free_tier)
}

async fn subscription_state_value() -> Value {
    let fetch = mercury_engine::portal::subscription_state().await;
    serialize_subscription_state(&fetch)
}

fn opt_string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// Validate a Portal money value and normalize it to its wire string form
/// (Decimal-style: no leading zeros on the integer part, fraction preserved).
/// Strings and JSON numbers are accepted; anything else is `None`.
fn money_wire(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    normalize_money(&text)
}

fn normalize_money(text: &str) -> Option<String> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (whole, fraction) = match digits.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (digits, None),
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if fraction.is_some_and(|fraction| fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit())) {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let mut out = String::new();
    if negative && !(whole == "0" && fraction.is_none_or(|fraction| fraction.bytes().all(|byte| byte == b'0'))) {
        out.push('-');
    }
    out.push_str(whole);
    if let Some(fraction) = fraction {
        out.push('.');
        out.push_str(fraction);
    }
    Some(out)
}

/// Upstream `format_money`: `$X` for whole dollars, `$X.YY` (exactly 2dp,
/// half-even) otherwise, `—` for a missing amount.
fn format_money(wire: Option<&str>) -> String {
    let Some(wire) = wire else { return "—".into() };
    let (negative, digits) = match wire.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, wire),
    };
    let (whole, fraction) = match digits.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (digits, ""),
    };
    let sign = if negative { "-" } else { "" };
    if fraction.is_empty() || fraction.bytes().all(|byte| byte == b'0') {
        return format!("${sign}{whole}");
    }
    // Round half-even to 2dp on the exact decimal digits.
    let mut cents: Vec<u8> = fraction.bytes().take(2).collect();
    while cents.len() < 2 { cents.push(b'0'); }
    let rest: Vec<u8> = fraction.bytes().skip(2).collect();
    let round_up = match rest.first() {
        None => false,
        Some(&digit) if digit > b'5' => true,
        Some(&digit) if digit < b'5' => false,
        Some(_) if rest[1..].iter().any(|&digit| digit != b'0') => true,
        // Exactly half: round to even (odd last kept digit rounds up).
        Some(_) => cents[1] % 2 == 1,
    };
    let (whole, cents) = if round_up {
        let total = (cents[0] - b'0') as u32 * 10 + (cents[1] - b'0') as u32 + 1;
        if total == 100 {
            (increment_whole(whole), vec![b'0', b'0'])
        } else {
            (whole.to_owned(), vec![b'0' + (total / 10) as u8, b'0' + (total % 10) as u8])
        }
    } else {
        (whole.to_owned(), cents)
    };
    if cents == [b'0', b'0'] {
        return format!("${sign}{whole}");
    }
    format!("${sign}{whole}.{}", std::str::from_utf8(&cents).unwrap_or("00"))
}

fn increment_whole(whole: &str) -> String {
    let mut digits: Vec<u8> = whole.bytes().collect();
    let mut carry = 1u8;
    for digit in digits.iter_mut().rev() {
        let next = *digit - b'0' + carry;
        carry = next / 10;
        *digit = b'0' + next % 10;
        if carry == 0 { break; }
    }
    let mut out = String::new();
    if carry > 0 { out.push('1'); }
    out.push_str(std::str::from_utf8(&digits).unwrap_or(whole));
    out
}

/// Upstream `format_renews`: ISO date/timestamp -> `Jul 24, 2026`; empty is
/// `None`, unparseable input passes through unchanged.
fn format_renews(value: Option<&str>) -> Option<String> {
    use chrono::Datelike;
    let text = value?.trim();
    if text.is_empty() { return None; }
    let iso = text.strip_suffix('Z').map_or(text.to_owned(), |head| format!("{head}+00:00"));
    let parsed = chrono::DateTime::parse_from_rfc3339(&iso)
        .map(|dt| (dt.year(), dt.month(), dt.day()))
        .or_else(|_| {
            // First 10 chars, never a byte slice: a multi-byte char straddling
            // byte 10 must fall through to passthrough, not panic.
            let head: String = text.chars().take(10).collect();
            chrono::NaiveDate::parse_from_str(&head, "%Y-%m-%d")
                .map(|date| (date.year(), date.month(), date.day()))
        });
    match parsed {
        Ok((year, month, day)) => {
            let month_names = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
            let name = month_names.get((month - 1) as usize).copied().unwrap_or("Jan");
            Some(format!("{name} {day}, {year}"))
        }
        Err(_) => Some(text.to_owned()),
    }
}

fn org_fields(payload: &Value) -> (Value, Option<bool>) {
    let org = match payload.get("org") {
        Some(value @ Value::Object(_)) => value.clone(),
        _ => Value::Object(Default::default()),
    };
    (org, payload.get("canChangePlan").and_then(Value::as_bool))
}

fn role_capabilities(role: Option<&str>, can_change_plan_raw: Option<bool>) -> (bool, bool) {
    let is_admin = role.is_some_and(|role| matches!(role.to_ascii_uppercase().as_str(), "OWNER" | "ADMIN"));
    (is_admin, can_change_plan_raw.unwrap_or(is_admin))
}

fn usage_fail_open(logged_in: bool) -> Value {
    if logged_in {
        json!({"ok": true, "available": false})
    } else {
        json!({"available": false})
    }
}

/// A card's last4 is only echoed when it is exactly 4 ASCII digits (the
/// `billing_overview` guard in the engine); anything else omits the card
/// fields rather than passing unvalidated Portal text to the client.
fn valid_last4(value: &str) -> bool {
    value.len() == 4 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn serialize_card(raw: &Value) -> Value {
    let brand = opt_string(&raw["brand"]).unwrap_or_default();
    let last4 = opt_string(&raw["last4"]).filter(|value| valid_last4(value)).unwrap_or_default();
    let masked = if last4.is_empty() { brand.clone() } else { format!("{brand} ····{last4}") };
    let provenance = match opt_string(&raw["resolvedVia"]).as_deref() {
        Some("subPin") => Some("the card on your subscription"),
        Some("customerDefault") => Some("your default card saved on the portal"),
        Some("autoRefill") => Some("your auto-reload card"),
        _ => None,
    };
    let display = provenance.map_or_else(|| masked.clone(), |label| format!("{masked} — {label}"));
    json!({
        "brand": brand,
        "last4": last4,
        "masked": masked,
        "display": display,
        "resolved_via": opt_string(&raw["resolvedVia"]),
    })
}

fn serialize_payment_method(raw: &Value) -> Value {
    let kind = raw["kind"].as_str().unwrap_or_default();
    let resolved_via = opt_string(&raw["resolvedVia"]);
    if kind == "card"
        && opt_string(&raw["brand"]).is_some_and(|brand| !brand.is_empty())
        && opt_string(&raw["last4"]).is_some_and(|last4| valid_last4(&last4))
    {
        json!({
            "kind": "card",
            "brand": opt_string(&raw["brand"]),
            "last4": opt_string(&raw["last4"]),
            "wallet": opt_string(&raw["wallet"]),
            "resolved_via": resolved_via,
        })
    } else if kind == "link" {
        json!({
            "kind": "link",
            "email": raw["email"].as_str().filter(|email| !email.is_empty()),
            "resolved_via": resolved_via,
        })
    } else {
        json!({
            "kind": "unknown",
            "raw_kind": raw["kind"].as_str(),
            "resolved_via": resolved_via,
        })
    }
}

fn serialize_monthly_cap(raw: &Value) -> Value {
    let limit = money_wire(&raw["limitUsd"]);
    let spent = money_wire(&raw["spentThisMonthUsd"]);
    json!({
        "limit_usd": limit,
        "limit_display": format_money(limit.as_deref()),
        "spent_this_month_usd": spent,
        "spent_display": format_money(spent.as_deref()),
        "is_default_ceiling": raw["isDefaultCeiling"].as_bool().unwrap_or(false),
    })
}

fn serialize_auto_reload(raw: &Value) -> Value {
    let threshold = money_wire(&raw["thresholdUsd"]);
    let reload_to = money_wire(&raw["reloadToUsd"]);
    let card = match raw.get("card") {
        Some(card @ Value::Object(_)) => match card["kind"].as_str() {
            Some(kind @ ("canonical" | "none")) => json!({"kind": kind}),
            Some("distinct") if opt_string(&card["last4"]).is_some_and(|last4| valid_last4(&last4)) => json!({
                "kind": "distinct",
                "payment_method_id": opt_string(&card["paymentMethodId"]),
                "brand": opt_string(&card["brand"]),
                "last4": opt_string(&card["last4"]),
            }),
            Some("distinct") => Value::Null,
            _ => Value::Null,
        },
        _ => Value::Null,
    };
    json!({
        "enabled": raw["enabled"].as_bool().unwrap_or(false),
        "threshold_usd": threshold,
        "threshold_display": format_money(threshold.as_deref()),
        "reload_to_usd": reload_to,
        "reload_to_display": format_money(reload_to.as_deref()),
        "card": card,
    })
}

fn serialize_billing_state(fetch: &PortalStateFetch, free_tier_account: bool) -> Value {
    let empty = Value::Object(Default::default());
    let (payload, portal_url, logged_in, error) = match fetch {
        PortalStateFetch::Ready { payload, portal_url } => (payload, portal_url.clone(), true, None),
        PortalStateFetch::LoggedOut => (&empty, None, false, None),
        PortalStateFetch::Failed(message) => (&empty, None, false, Some(message.clone())),
    };
    let (org, can_change_plan_raw) = org_fields(payload);
    let role = opt_string(&org["role"]);
    let (is_admin, can_change_plan) = role_capabilities(role.as_deref(), can_change_plan_raw);
    let cli_billing_enabled = payload["cliBillingEnabled"].as_bool().unwrap_or(false);
    let bounds = match payload.get("bounds") {
        Some(value @ Value::Object(_)) => value.clone(),
        _ => empty.clone(),
    };
    let balance = money_wire(&payload["balanceUsd"]);
    let presets: Vec<String> = payload.get("chargePresets").and_then(Value::as_array)
        .into_iter().flatten().filter_map(money_wire).collect();
    let presets_display: Vec<String> = presets.iter().map(|preset| format_money(Some(preset))).collect();
    let card = match payload.get("card") {
        Some(card @ Value::Object(_))
            if card["brand"].as_str().is_some()
                && card["last4"].as_str().is_some_and(valid_last4) =>
            serialize_card(card),
        _ => Value::Null,
    };
    let payment_method = match payload.get("paymentMethod") {
        Some(method @ Value::Object(_)) if method["kind"].is_string() => serialize_payment_method(method),
        _ => Value::Null,
    };
    let monthly_cap = match payload.get("monthlyCap") {
        Some(cap @ Value::Object(_)) => serialize_monthly_cap(cap),
        _ => Value::Null,
    };
    let auto_reload = match payload.get("autoReload") {
        Some(cap @ Value::Object(_)) => serialize_auto_reload(cap),
        _ => Value::Null,
    };
    let min_usd = money_wire(&bounds["minUsd"]);
    let max_usd = money_wire(&bounds["maxUsd"]);
    json!({
        "ok": true,
        "logged_in": logged_in,
        "free_tier_account": free_tier_account && !logged_in,
        "free_tier_model": (free_tier_account && !logged_in).then_some(mercury_engine::free_tier::MODEL),
        "org_name": opt_string(&org["name"]),
        "org_slug": opt_string(&org["slug"]),
        "role": role,
        "is_admin": is_admin,
        "can_change_plan": can_change_plan,
        "can_charge": can_change_plan && cli_billing_enabled,
        "balance_usd": balance,
        "balance_display": format_money(balance.as_deref()),
        "cli_billing_enabled": cli_billing_enabled,
        "charge_presets": presets,
        "charge_presets_display": presets_display,
        "min_usd": min_usd,
        "max_usd": max_usd,
        "card": card,
        "payment_method": payment_method,
        "monthly_cap": monthly_cap,
        "auto_reload": auto_reload,
        "keep_going_on_credits": payload.pointer("/keepGoingOnCredits/enabled").and_then(Value::as_bool),
        "portal_url": portal_url,
        "error": error,
        "usage": usage_fail_open(logged_in),
        "plan_usage": Value::Null,
    })
}

fn tier_id(raw: &Value) -> Option<String> {
    if !raw.is_object() { return None; }
    ["tierId", "id"].into_iter()
        .filter_map(|key| raw.get(key).and_then(Value::as_str))
        .find(|id| !id.is_empty())
        .map(str::to_owned)
}

fn serialize_current(raw: &Value) -> Value {
    let monthly = money_wire(&raw["monthlyCredits"]);
    let remaining = money_wire(&raw["creditsRemaining"]);
    let cycle_ends = opt_string(&raw["cycleEndsAt"]);
    let pending_at = opt_string(&raw["pendingDowngradeAt"]);
    let cancellation_at = opt_string(&raw["cancellationEffectiveAt"]).filter(|value| !value.is_empty());
    json!({
        "tier_id": tier_id(raw),
        "tier_name": raw["tierName"].as_str().filter(|name| !name.is_empty()).or_else(|| raw["name"].as_str().filter(|name| !name.is_empty())),
        "monthly_credits": monthly,
        "credits_remaining": remaining,
        "cycle_ends_at": cycle_ends,
        "pending_downgrade_tier_name": opt_string(&raw["pendingDowngradeTierName"]),
        "pending_downgrade_at": pending_at,
        "pending_downgrade_display": format_renews(pending_at.as_deref()),
        "cancel_at_period_end": raw["cancelAtPeriodEnd"].as_bool().unwrap_or(false),
        "cancellation_effective_at": cancellation_at,
        "cancellation_effective_display": format_renews(cancellation_at.as_deref()),
    })
}

fn serialize_tier(raw: &Value) -> Value {
    let dollars = money_wire(&raw["dollarsPerMonthDisplay"]);
    let tier_order = raw["tierOrder"].as_i64()
        .or_else(|| raw["tierOrder"].as_str().and_then(|text| text.trim().parse::<i64>().ok()))
        .unwrap_or(0);
    json!({
        "tier_id": tier_id(raw),
        "name": opt_string(&raw["name"]).unwrap_or_default(),
        "tier_order": tier_order,
        "dollars_per_month_display": format_money(dollars.as_deref()),
        "monthly_credits": money_wire(&raw["monthlyCredits"]),
        "is_current": raw["isCurrent"].as_bool().unwrap_or(false),
        "is_enabled": raw["isEnabled"].as_bool().unwrap_or(true),
    })
}

fn serialize_subscription_state(fetch: &PortalStateFetch) -> Value {
    let empty = Value::Object(Default::default());
    let (payload, portal_url, logged_in, error) = match fetch {
        PortalStateFetch::Ready { payload, portal_url } => (payload, portal_url.clone(), true, None),
        PortalStateFetch::LoggedOut => (&empty, None, false, None),
        PortalStateFetch::Failed(message) => (&empty, None, false, Some(message.clone())),
    };
    let (org, can_change_plan_raw) = org_fields(payload);
    let role = opt_string(&org["role"]);
    let (is_admin, can_change_plan) = role_capabilities(role.as_deref(), can_change_plan_raw);
    let context = match payload["context"].as_str() {
        Some(value @ ("personal" | "team")) => value,
        _ => "personal",
    };
    let current = match payload.get("current") {
        Some(raw @ Value::Object(_)) if tier_id(raw).is_some() => serialize_current(raw),
        _ => Value::Null,
    };
    let tiers: Vec<Value> = payload.get("tiers").and_then(Value::as_array)
        .into_iter().flatten()
        .filter(|raw| tier_id(raw).is_some())
        .map(serialize_tier)
        .collect();
    json!({
        "ok": true,
        "logged_in": logged_in,
        "is_admin": is_admin,
        "can_change_plan": can_change_plan,
        "org_name": opt_string(&org["name"]),
        "org_id": opt_string(&org["id"]).filter(|id| !id.is_empty()),
        "role": role,
        "context": context,
        "current": current,
        "tiers": tiers,
        "portal_url": portal_url,
        "error": error,
        "usage": usage_fail_open(logged_in),
        "plan_usage": Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pinned contract key sets (additionalProperties: false).
    const BILLING_KEYS: &[&str] = &[
        "ok", "logged_in", "free_tier_account", "free_tier_model", "org_name", "org_slug", "role",
        "is_admin", "can_change_plan", "can_charge", "balance_usd", "balance_display",
        "cli_billing_enabled", "charge_presets", "charge_presets_display", "min_usd", "max_usd",
        "card", "payment_method", "monthly_cap", "auto_reload", "keep_going_on_credits",
        "portal_url", "error", "usage", "plan_usage",
    ];
    const SUBSCRIPTION_KEYS: &[&str] = &[
        "ok", "logged_in", "is_admin", "can_change_plan", "org_name", "org_id", "role", "context",
        "current", "tiers", "portal_url", "error", "usage", "plan_usage",
    ];

    fn assert_keys(value: &Value, keys: &[&str]) {
        let object = value.as_object().expect("result object");
        let actual: std::collections::BTreeSet<&str> = object.keys().map(String::as_str).collect();
        let expected: std::collections::BTreeSet<&str> = keys.iter().copied().collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn billing_ready_serializes_the_pinned_shape() {
        let payload = json!({
            "org": {"name": "Acme Org", "slug": "acme", "role": "OWNER"},
            "balanceUsd": "142.5",
            "cliBillingEnabled": true,
            "chargePresets": ["10", "20.50", "junk", 5],
            "bounds": {"minUsd": "5", "maxUsd": "1000"},
            "card": {"brand": "Visa", "last4": "4242", "resolvedVia": "subPin"},
            "paymentMethod": {"kind": "link", "email": "a@b.c", "resolvedVia": "customerDefault"},
            "monthlyCap": {"limitUsd": "100", "spentThisMonthUsd": "12.345", "isDefaultCeiling": false},
            "autoReload": {
                "enabled": true, "thresholdUsd": "10", "reloadToUsd": "142.555",
                "card": {"kind": "distinct", "paymentMethodId": "pm_1", "brand": "Mastercard", "last4": "5555"}
            },
            "keepGoingOnCredits": {"enabled": true},
        });
        let fetch = PortalStateFetch::Ready {
            payload,
            portal_url: Some("https://portal.nousresearch.com/billing?topup=open".into()),
        };
        let out = serialize_billing_state(&fetch, false);
        assert_keys(&out, BILLING_KEYS);
        assert_eq!(out["ok"], true);
        assert_eq!(out["logged_in"], true);
        assert_eq!(out["free_tier_account"], false);
        assert!(out["free_tier_model"].is_null());
        assert_eq!(out["org_name"], "Acme Org");
        assert_eq!(out["org_slug"], "acme");
        assert_eq!(out["role"], "OWNER");
        assert_eq!(out["is_admin"], true);
        assert_eq!(out["can_change_plan"], true);
        assert_eq!(out["can_charge"], true);
        assert_eq!(out["balance_usd"], "142.5");
        assert_eq!(out["balance_display"], "$142.50");
        assert_eq!(out["charge_presets"], json!(["10", "20.50", "5"]));
        assert_eq!(out["charge_presets_display"], json!(["$10", "$20.50", "$5"]));
        assert_eq!(out["min_usd"], "5");
        assert_eq!(out["max_usd"], "1000");
        assert_eq!(out["card"]["masked"], "Visa ····4242");
        assert_eq!(out["card"]["display"], "Visa ····4242 — the card on your subscription");
        assert_eq!(out["card"]["resolved_via"], "subPin");
        assert_eq!(out["payment_method"], json!({"kind": "link", "email": "a@b.c", "resolved_via": "customerDefault"}));
        assert_eq!(out["monthly_cap"]["limit_display"], "$100");
        assert_eq!(out["monthly_cap"]["spent_display"], "$12.34");
        assert_eq!(out["monthly_cap"]["is_default_ceiling"], false);
        assert_eq!(out["auto_reload"]["enabled"], true);
        assert_eq!(out["auto_reload"]["threshold_display"], "$10");
        assert_eq!(out["auto_reload"]["reload_to_display"], "$142.56");
        assert_eq!(out["auto_reload"]["card"], json!({"kind": "distinct", "payment_method_id": "pm_1", "brand": "Mastercard", "last4": "5555"}));
        assert_eq!(out["keep_going_on_credits"], true);
        assert_eq!(out["portal_url"], "https://portal.nousresearch.com/billing?topup=open");
        assert!(out["error"].is_null());
        assert_eq!(out["usage"], json!({"ok": true, "available": false}));
        assert!(out["plan_usage"].is_null());
    }

    #[test]
    fn subscription_ready_serializes_the_pinned_shape() {
        let payload = json!({
            "org": {"id": "org_1", "name": "Acme", "role": "ADMIN"},
            "context": "team",
            "current": {
                "tierId": "t2", "tierName": "Plus", "monthlyCredits": "50", "creditsRemaining": "40.25",
                "cycleEndsAt": "2026-08-01T00:00:00Z", "pendingDowngradeTierName": "Free",
                "pendingDowngradeAt": "2026-09-01", "cancelAtPeriodEnd": true,
                "cancellationEffectiveAt": "2026-09-15T12:00:00Z",
            },
            "tiers": [
                {"tierId": "t1", "name": "Free", "tierOrder": 0, "dollarsPerMonthDisplay": "0", "monthlyCredits": "5", "isCurrent": false, "isEnabled": true},
                {"id": "t2", "name": "Plus", "tierOrder": 2, "dollarsPerMonthDisplay": "20", "monthlyCredits": "50", "isCurrent": true},
                {"name": "no id"},
            ],
        });
        let fetch = PortalStateFetch::Ready { payload, portal_url: Some("https://portal.example".into()) };
        let out = serialize_subscription_state(&fetch);
        assert_keys(&out, SUBSCRIPTION_KEYS);
        assert!(!out.as_object().unwrap().contains_key("paid_plan"));
        assert_eq!(out["logged_in"], true);
        assert_eq!(out["is_admin"], true);
        assert_eq!(out["can_change_plan"], true);
        assert_eq!(out["org_id"], "org_1");
        assert_eq!(out["context"], "team");
        assert_eq!(out["current"]["tier_id"], "t2");
        assert_eq!(out["current"]["monthly_credits"], "50");
        assert_eq!(out["current"]["credits_remaining"], "40.25");
        assert_eq!(out["current"]["pending_downgrade_display"], "Sep 1, 2026");
        assert_eq!(out["current"]["cancel_at_period_end"], true);
        assert_eq!(out["current"]["cancellation_effective_display"], "Sep 15, 2026");
        assert_eq!(out["tiers"].as_array().unwrap().len(), 2);
        assert_eq!(out["tiers"][0]["dollars_per_month_display"], "$0");
        assert_eq!(out["tiers"][1]["tier_id"], "t2");
        assert_eq!(out["tiers"][1]["dollars_per_month_display"], "$20");
        assert_eq!(out["tiers"][1]["is_current"], true);
        assert_eq!(out["tiers"][1]["is_enabled"], true);
        assert_eq!(out["usage"], json!({"ok": true, "available": false}));
        assert!(out["plan_usage"].is_null());
    }

    #[test]
    fn fail_open_shapes_cover_logged_out_free_tier_and_error() {
        let logged_out = serialize_billing_state(&PortalStateFetch::LoggedOut, false);
        assert_keys(&logged_out, BILLING_KEYS);
        assert_eq!(logged_out["ok"], true);
        assert_eq!(logged_out["logged_in"], false);
        assert_eq!(logged_out["free_tier_account"], false);
        assert!(logged_out["free_tier_model"].is_null());
        assert_eq!(logged_out["balance_display"], "—");
        assert_eq!(logged_out["charge_presets"], json!([]));
        assert_eq!(logged_out["is_admin"], false);
        assert_eq!(logged_out["can_charge"], false);
        assert_eq!(logged_out["usage"], json!({"available": false}));
        assert!(logged_out["error"].is_null());

        let free = serialize_billing_state(&PortalStateFetch::LoggedOut, true);
        assert_eq!(free["free_tier_account"], true);
        assert_eq!(free["free_tier_model"], "nous/welcome");
        assert_eq!(free["logged_in"], false);

        let failed = serialize_billing_state(
            &PortalStateFetch::Failed("Billing is unavailable (HTTP 500).".into()), false);
        assert_keys(&failed, BILLING_KEYS);
        assert_eq!(failed["logged_in"], false);
        assert_eq!(failed["error"], "Billing is unavailable (HTTP 500).");

        let sub_out = serialize_subscription_state(&PortalStateFetch::LoggedOut);
        assert_keys(&sub_out, SUBSCRIPTION_KEYS);
        assert_eq!(sub_out["context"], "personal");
        assert_eq!(sub_out["tiers"], json!([]));
        assert!(sub_out["current"].is_null());
        assert_eq!(sub_out["usage"], json!({"available": false}));

        let sub_failed = serialize_subscription_state(
            &PortalStateFetch::Failed("could not load subscription state".into()));
        assert_keys(&sub_failed, SUBSCRIPTION_KEYS);
        assert_eq!(sub_failed["error"], "could not load subscription state");
    }

    #[test]
    fn money_and_renews_formatting_match_upstream() {
        assert_eq!(format_money(None), "—");
        assert_eq!(format_money(Some("10")), "$10");
        assert_eq!(format_money(Some("10.5")), "$10.50");
        assert_eq!(format_money(Some("10.00")), "$10");
        assert_eq!(format_money(Some("0.005")), "$0");
        assert_eq!(format_money(Some("99.999")), "$100");
        assert_eq!(normalize_money("010.50").as_deref(), Some("10.50"));
        assert_eq!(normalize_money("1e3"), None);
        assert_eq!(normalize_money("junk"), None);
        assert_eq!(format_renews(Some("2026-07-24")).as_deref(), Some("Jul 24, 2026"));
        assert_eq!(format_renews(Some("2026-07-24T10:00:00Z")).as_deref(), Some("Jul 24, 2026"));
        assert_eq!(format_renews(Some("")), None);
        assert_eq!(format_renews(None), None);
        assert_eq!(format_renews(Some("junk")).as_deref(), Some("junk"));
        // Multi-byte chars straddling byte 10 must not panic the 10-char
        // date prefix truncation; unparseable input passes through.
        assert_eq!(format_renews(Some("😀😀😀garbage!!")).as_deref(), Some("😀😀😀garbage!!"));
        assert_eq!(format_renews(Some("€€€€2026-01-01")).as_deref(), Some("€€€€2026-01-01"));
        assert_eq!(format_renews(Some("2026-07-24éééé")).as_deref(), Some("Jul 24, 2026"));
    }

    #[test]
    fn invalid_last4_omits_card_fields() {
        for bad in ["42", "42424", "abcd", "42x2", "4242 ", ""] {
            assert!(!valid_last4(bad), "{bad:?}");
            let payload = json!({
                "org": {"name": "Acme"},
                "card": {"brand": "Visa", "last4": bad, "resolvedVia": "subPin"},
                "paymentMethod": {"kind": "card", "brand": "Visa", "last4": bad},
                "autoReload": {"enabled": true, "card": {"kind": "distinct", "paymentMethodId": "pm_1", "brand": "Visa", "last4": bad}},
            });
            let fetch = PortalStateFetch::Ready { payload, portal_url: None };
            let out = serialize_billing_state(&fetch, false);
            assert!(out["card"].is_null(), "card for last4 {bad:?}: {}", out["card"]);
            assert_eq!(out["payment_method"]["kind"], "unknown", "payment_method for {bad:?}");
            assert!(out["payment_method"].get("last4").is_none_or(Value::is_null), "{}", out["payment_method"]);
            assert!(out["auto_reload"]["card"].is_null(), "auto_reload card for {bad:?}: {}", out["auto_reload"]["card"]);
        }
        assert!(valid_last4("4242"));
        // A non-string last4 never reaches serialize_card either.
        let payload = json!({"card": {"brand": "Visa", "last4": 4242}});
        let out = serialize_billing_state(&PortalStateFetch::Ready { payload, portal_url: None }, false);
        assert!(out["card"].is_null());
    }

    /// Full dispatch path against a loopback stub Portal (no live network):
    /// the child process carries the fixture profile + stub base via env, so
    /// no real Portal sign-in on the host can leak into the test.
    // Multi-thread: the parent blocks in `Command::status` waiting for the
    // child, so the stub listener needs a second worker to answer it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn billing_dispatch_reads_the_stub_portal() {
        const CHILD: &str = "MERCURY_TEST_BILLING_DISPATCH";
        const FIXTURE: &str = "MERCURY_TEST_BILLING_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let home = tempfile::tempdir().unwrap();
            let token = json!({
                "access_token": "fixture-access",
                "refresh_token": "fixture-refresh",
                "inference_base_url": mercury_engine::portal::INFERENCE,
                "expires_at": chrono::Utc::now().timestamp() + 3600,
                "scope": "inference:invoke",
            });
            std::fs::write(home.path().join("portal-oauth.json"), token.to_string()).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let read = socket.read(&mut buf).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..read]);
                        let body = if request.contains("/api/billing/subscription") {
                            r#"{"org":{"id":"org_1","name":"Stub Org","role":"ADMIN"},"context":"personal","current":{"tierId":"t2","tierName":"Plus"},"tiers":[{"tierId":"t2","name":"Plus","tierOrder":2,"dollarsPerMonthDisplay":"20","monthlyCredits":"50","isCurrent":true}]}"#
                        } else {
                            r#"{"org":{"name":"Stub Org","slug":"stub","role":"OWNER"},"balanceUsd":"12.50","cliBillingEnabled":true}"#
                        };
                        let response = format!(
                            "HTTP/1.1 200 Stub\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "methods::billing::tests::billing_dispatch_reads_the_stub_portal"])
                .env(CHILD, "1")
                .env(FIXTURE, home.path())
                .env("MERCURY_DATA_DIR", home.path())
                .env("HERMES_HOME", home.path())
                .env("MERCURY_PORTAL_BASE_URL", &base)
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let home = std::path::PathBuf::from(std::env::var_os(FIXTURE).unwrap());
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(&home, config)).await.unwrap();
        let shared = &gateway.shared;
        let peer = Peer {
            id: new_id(), events: Arc::default(), stop: CancellationToken::new(),
            canonical: true, local_native: true, provider_admin: true,
            verified_identity: None, member: None, principal: None, allow_unattached: false,
        };
        let billing = shared.dispatch("billing.state", &json!({}), &peer).await.unwrap();
        assert_keys(&billing, BILLING_KEYS);
        assert_eq!(billing["logged_in"], true);
        assert_eq!(billing["org_name"], "Stub Org");
        assert_eq!(billing["balance_display"], "$12.50");
        assert_eq!(billing["can_charge"], true);
        let subscription = shared.dispatch("subscription.state", &json!({"profile": shared.profile_name.clone()}), &peer).await.unwrap();
        assert_keys(&subscription, SUBSCRIPTION_KEYS);
        assert_eq!(subscription["logged_in"], true);
        assert_eq!(subscription["tiers"][0]["name"], "Plus");
        assert!(shared.dispatch("billing.state", &json!({"profile": 5}), &peer).await.is_err());
        gateway.shutdown().await.unwrap();
    }
}
