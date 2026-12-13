//! Read-only `billing.state` (pinned `BillingStateResult`): a structured
//! Portal read via the engine, fail-open like upstream — a logged-out,
//! free-tier, or unreachable Portal answers a valid empty view, never a
//! JSON-RPC error. The result's `ok` mirrors whether the fetch recorded
//! an error (`ok: false` exactly when `error` is present), as the pinned
//! contract specifies; the platform lineage hardcodes `ok: true` even on
//! failure — that divergence is deliberate contract compliance, not a
//! regression. No charge or plan mutations and no
//! step-up flow live here. Money stays decimal strings end-to-end (the
//! Portal emits strings; display forms are formatted here exactly as
//! upstream's `format_money`). The shared two-bar dollar `usage` model and
//! window-plan `plan_usage` have no Mercury account snapshot source, so
//! they stay fail-open (`{available: false}` / null) rather than
//! substituting local session counts.
use super::*;
use mercury_engine::portal::{has_free_tier_account, PortalStateFetch};

impl Shared {
    pub(super) async fn billing_state(&self, params: &Value) -> RpcResult {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        if let Some(key) = object.keys().find(|key| key.as_str() != "profile") {
            return Err(RpcError::invalid(format!("Unknown billing.state parameter {key}")));
        }
        let _profile = optional_string(params, "profile")?;
        Ok(billing_state_value().await)
    }
}

// The Portal account is install-wide (portal-oauth.json, the disconnect
// marker, and the free tier all live under `Session::default_dir()`), so
// billing resolves that directory — via the engine's no-arg reads — rather
// than this profile's library root, which differs for a named profile.
async fn billing_state_value() -> Value {
    let fetch = mercury_engine::portal::billing_state().await;
    // The Nous free tier has no account to bill: answered locally, without a
    // Portal round-trip. Serialization only reports it while logged out,
    // so a real account always wins over a stale guest — and a failed
    // fetch with an active guest still reports the free tier.
    let free_tier = has_free_tier_account();
    serialize_billing_state(&fetch, free_tier)
}

fn opt_string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// Portal-echoed display text (brand, email, org fields), bounded for the
/// wire: control characters stripped, ends trimmed, at most `max`
/// characters kept. Portal payloads are external input; an unbounded or
/// control-laden name must not reach a client verbatim.
fn capped_portal_text(value: Option<String>, max: usize) -> Option<String> {
    value.map(|text| {
        text.chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .chars()
            .take(max)
            .collect()
    })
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
    if fraction.is_some_and(|fraction| {
        fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    let mut out = String::new();
    if negative
        && !(whole == "0"
            && fraction.is_none_or(|fraction| fraction.bytes().all(|byte| byte == b'0')))
    {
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
/// half-even) otherwise, `—` for a missing amount. The sign follows the
/// dollar (`$-5.50`) exactly as the platform lineage's identical
/// formatter renders it — compared function-for-function, no divergence.
fn format_money(wire: Option<&str>) -> String {
    let Some(wire) = wire else {
        return "—".into();
    };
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
    while cents.len() < 2 {
        cents.push(b'0');
    }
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
            (
                whole.to_owned(),
                vec![b'0' + (total / 10) as u8, b'0' + (total % 10) as u8],
            )
        }
    } else {
        (whole.to_owned(), cents)
    };
    if cents == [b'0', b'0'] {
        return format!("${sign}{whole}");
    }
    format!(
        "${sign}{whole}.{}",
        std::str::from_utf8(&cents).unwrap_or("00")
    )
}

fn increment_whole(whole: &str) -> String {
    let mut digits: Vec<u8> = whole.bytes().collect();
    let mut carry = 1u8;
    for digit in digits.iter_mut().rev() {
        let next = *digit - b'0' + carry;
        carry = next / 10;
        *digit = b'0' + next % 10;
        if carry == 0 {
            break;
        }
    }
    let mut out = String::new();
    if carry > 0 {
        out.push('1');
    }
    out.push_str(std::str::from_utf8(&digits).unwrap_or(whole));
    out
}

fn org_fields(payload: &Value) -> (Value, Option<bool>) {
    let org = match payload.get("org") {
        Some(value @ Value::Object(_)) => value.clone(),
        _ => Value::Object(Default::default()),
    };
    (org, payload.get("canChangePlan").and_then(Value::as_bool))
}

fn role_capabilities(role: Option<&str>, can_change_plan_raw: Option<bool>) -> (bool, bool) {
    let is_admin =
        role.is_some_and(|role| matches!(role.to_ascii_uppercase().as_str(), "OWNER" | "ADMIN"));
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
/// Full card numbers never leave the engine payload handling: only the
/// validated last4 is serialized.
fn valid_last4(value: &str) -> bool {
    value.len() == 4 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn serialize_card(raw: &Value) -> Value {
    let brand = capped_portal_text(opt_string(&raw["brand"]), 64).unwrap_or_default();
    let last4 = opt_string(&raw["last4"])
        .filter(|value| valid_last4(value))
        .unwrap_or_default();
    let masked = if last4.is_empty() {
        brand.clone()
    } else {
        format!("{brand} ····{last4}")
    };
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
        "resolved_via": capped_portal_text(opt_string(&raw["resolvedVia"]), 64),
    })
}

fn serialize_payment_method(raw: &Value) -> Value {
    let kind = raw["kind"].as_str().unwrap_or_default();
    let resolved_via = capped_portal_text(opt_string(&raw["resolvedVia"]), 64);
    if kind == "card"
        && opt_string(&raw["brand"]).is_some_and(|brand| !brand.is_empty())
        && opt_string(&raw["last4"]).is_some_and(|last4| valid_last4(&last4))
    {
        json!({
            "kind": "card",
            "brand": capped_portal_text(opt_string(&raw["brand"]), 64),
            "last4": opt_string(&raw["last4"]),
            "wallet": opt_string(&raw["wallet"]),
            "resolved_via": resolved_via,
        })
    } else if kind == "link" {
        json!({
            "kind": "link",
            "email": capped_portal_text(raw["email"].as_str().filter(|email| !email.is_empty()).map(str::to_owned), 254),
            "resolved_via": resolved_via,
        })
    } else {
        json!({
            "kind": "unknown",
            "raw_kind": capped_portal_text(raw["kind"].as_str().map(str::to_owned), 64),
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
            Some("distinct")
                if opt_string(&card["last4"]).is_some_and(|last4| valid_last4(&last4)) =>
            {
                json!({
                    "kind": "distinct",
                    "payment_method_id": capped_portal_text(opt_string(&card["paymentMethodId"]), 64),
                    "brand": capped_portal_text(opt_string(&card["brand"]), 64),
                    "last4": opt_string(&card["last4"]),
                })
            }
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
        PortalStateFetch::Ready {
            payload,
            portal_url,
        } => (payload, portal_url.clone(), true, None),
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
    let presets: Vec<String> = payload
        .get("chargePresets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(money_wire)
        .collect();
    let presets_display: Vec<String> = presets
        .iter()
        .map(|preset| format_money(Some(preset)))
        .collect();
    let card = match payload.get("card") {
        Some(card @ Value::Object(_))
            if card["brand"].as_str().is_some()
                && card["last4"].as_str().is_some_and(valid_last4) =>
        {
            serialize_card(card)
        }
        _ => Value::Null,
    };
    let payment_method = match payload.get("paymentMethod") {
        Some(method @ Value::Object(_)) if method["kind"].is_string() => {
            serialize_payment_method(method)
        }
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
    // Pinned contract: `ok` is the fetch success flag — false exactly
    // when an error was recorded (the platform lineage hardcodes true;
    // see the module docs for the deliberate divergence).
    let ok = error.is_none();
    json!({
        "ok": ok,
        "logged_in": logged_in,
        "free_tier_account": free_tier_account && !logged_in,
        "free_tier_model": (free_tier_account && !logged_in).then_some(mercury_engine::free_tier::MODEL),
        "org_name": capped_portal_text(opt_string(&org["name"]), 128),
        "org_slug": capped_portal_text(opt_string(&org["slug"]), 128),
        "role": capped_portal_text(role, 64),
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

#[cfg(test)]
mod tests {
    use super::*;

    // Pinned contract key set (additionalProperties: false).
    const BILLING_KEYS: &[&str] = &[
        "ok",
        "logged_in",
        "free_tier_account",
        "free_tier_model",
        "org_name",
        "org_slug",
        "role",
        "is_admin",
        "can_change_plan",
        "can_charge",
        "balance_usd",
        "balance_display",
        "cli_billing_enabled",
        "charge_presets",
        "charge_presets_display",
        "min_usd",
        "max_usd",
        "card",
        "payment_method",
        "monthly_cap",
        "auto_reload",
        "keep_going_on_credits",
        "portal_url",
        "error",
        "usage",
        "plan_usage",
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
        assert_eq!(
            out["charge_presets_display"],
            json!(["$10", "$20.50", "$5"])
        );
        assert_eq!(out["min_usd"], "5");
        assert_eq!(out["max_usd"], "1000");
        assert_eq!(out["card"]["masked"], "Visa ····4242");
        assert_eq!(
            out["card"]["display"],
            "Visa ····4242 — the card on your subscription"
        );
        assert_eq!(out["card"]["resolved_via"], "subPin");
        assert_eq!(
            out["payment_method"],
            json!({"kind": "link", "email": "a@b.c", "resolved_via": "customerDefault"})
        );
        assert_eq!(out["monthly_cap"]["limit_display"], "$100");
        assert_eq!(out["monthly_cap"]["spent_display"], "$12.34");
        assert_eq!(out["monthly_cap"]["is_default_ceiling"], false);
        assert_eq!(out["auto_reload"]["enabled"], true);
        assert_eq!(out["auto_reload"]["threshold_display"], "$10");
        assert_eq!(out["auto_reload"]["reload_to_display"], "$142.56");
        assert_eq!(
            out["auto_reload"]["card"],
            json!({"kind": "distinct", "payment_method_id": "pm_1", "brand": "Mastercard", "last4": "5555"})
        );
        assert_eq!(out["keep_going_on_credits"], true);
        assert_eq!(
            out["portal_url"],
            "https://portal.nousresearch.com/billing?topup=open"
        );
        assert!(out["error"].is_null());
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
            &PortalStateFetch::Failed("Billing is unavailable (HTTP 500).".into()),
            false,
        );
        assert_keys(&failed, BILLING_KEYS);
        // Pinned contract: ok mirrors the recorded error (the platform
        // lineage hardcodes true here — deliberate divergence, see the
        // module docs).
        assert_eq!(failed["ok"], false);
        assert_eq!(failed["logged_in"], false);
        assert_eq!(failed["error"], "Billing is unavailable (HTTP 500).");

        // A failed fetch with an active guest still reports the free tier.
        let failed_guest = serialize_billing_state(
            &PortalStateFetch::Failed("Billing is unavailable (HTTP 500).".into()),
            true,
        );
        assert_eq!(failed_guest["ok"], false);
        assert_eq!(failed_guest["free_tier_account"], true);
        assert_eq!(failed_guest["free_tier_model"], "nous/welcome");
    }

    #[test]
    fn money_formatting_matches_upstream() {
        assert_eq!(format_money(None), "—");
        assert_eq!(format_money(Some("10")), "$10");
        assert_eq!(format_money(Some("10.5")), "$10.50");
        assert_eq!(format_money(Some("10.00")), "$10");
        assert_eq!(format_money(Some("0.005")), "$0");
        assert_eq!(format_money(Some("99.999")), "$100");
        // Negative amounts keep the platform formatter's sign placement.
        assert_eq!(format_money(Some("-5.5")), "$-5.50");
        assert_eq!(format_money(Some("-10")), "$-10");
        assert_eq!(normalize_money("010.50").as_deref(), Some("10.50"));
        assert_eq!(normalize_money("1e3"), None);
        assert_eq!(normalize_money("junk"), None);
    }

    #[test]
    fn portal_echoed_text_is_capped_and_control_stripped() {
        let payload = json!({
            "org": {"name": format!("Acme\u{1} {}", "x".repeat(300)), "slug": "ac\u{0}me", "role": "OWNER"},
            "card": {"brand": format!("Vi\u{7}sa{}", "b".repeat(200)), "last4": "4242"},
            "paymentMethod": {"kind": "link", "email": format!("{}@example.com\u{1b}", "a".repeat(300))},
        });
        let out = serialize_billing_state(
            &PortalStateFetch::Ready { payload, portal_url: None },
            false,
        );
        assert_eq!(out["org_name"].as_str().unwrap().chars().count(), 128);
        assert!(!out["org_name"].as_str().unwrap().contains('\u{1}'));
        assert_eq!(out["org_slug"], "acme");
        assert_eq!(out["card"]["brand"].as_str().unwrap().chars().count(), 64);
        assert!(!out["card"]["brand"].as_str().unwrap().contains('\u{7}'));
        assert_eq!(out["payment_method"]["email"].as_str().unwrap().chars().count(), 254);
        assert!(!out.to_string().contains('\u{1b}'), "control char leaked: {out}");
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
            let fetch = PortalStateFetch::Ready {
                payload,
                portal_url: None,
            };
            let out = serialize_billing_state(&fetch, false);
            assert!(out["card"].is_null());
            assert_eq!(
                out["payment_method"]["kind"], "unknown",
                "payment_method mismatch"
            );
            assert!(out["payment_method"]
                .get("last4")
                .is_none_or(Value::is_null));
            assert!(out["auto_reload"]["card"].is_null());
            // The unvalidated value must not leak anywhere in the result.
            assert!(
                !out.to_string().contains(bad) || bad.is_empty(),
                "last4 {bad:?} leaked"
            );
        }
        assert!(valid_last4("4242"));
        // A non-string last4 never reaches serialize_card either: a full
        // card number smuggled as a JSON number is dropped whole.
        let payload = json!({"card": {"brand": "Visa", "last4": 4242}});
        let out = serialize_billing_state(
            &PortalStateFetch::Ready {
                payload,
                portal_url: None,
            },
            false,
        );
        assert!(out["card"].is_null());
    }
}
