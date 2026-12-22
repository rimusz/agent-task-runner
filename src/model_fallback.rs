//! Per-model cooldown for one provider that serves several quota families.
//! Antigravity (`agy`) keeps running on Claude Sonnet, then Claude Opus,
//! after the Gemini quota is exhausted. The provider cools only when every
//! model in the chain is cooling. A signed-in `agy models` listing currently
//! has no OpenAI id, so the default chain does not include one.

use crate::config::Provider;
use crate::db::Db;
use crate::providers::ErrorClass;
use anyhow::Result;
#[cfg(test)]
use std::time::Duration;

/// Ordered Claude ids from a signed-in `agy models` listing on the hub host
/// (2026-12-01): `claude-sonnet-5-5-medium`, then `claude-opus-5-5-medium`.
/// That listing has Gemini and Claude effort tiers only. There is no OpenAI
/// model, so an OpenAI fallback is not possible. Override with
/// `fallback_models` when `agy models` shows different slugs.
pub const AGY_DEFAULT_FALLBACK: &[&str] = &["claude-sonnet-5-5-medium", "claude-opus-5-5-medium"];

/// Empty model means the CLI default, which for agy is a Gemini model.
pub fn family(model: &str) -> &'static str {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() || m.starts_with("gemini") || m.starts_with("orchestrator") {
        "gemini"
    } else if m.starts_with("claude") {
        "claude"
    } else if m.starts_with("gpt")
        || m.starts_with("openai")
        || m.starts_with("o1")
        || m.starts_with("o3")
    {
        "openai"
    } else {
        "other"
    }
}

pub fn chain(provider: &Provider) -> Vec<String> {
    let mut out = Vec::new();
    out.push(provider.model.clone());
    for m in &provider.fallback_models {
        let m = m.trim();
        if m.is_empty() || out.iter().any(|e| e == m) {
            continue;
        }
        out.push(m.to_string());
    }
    out
}

pub fn has_fallback(provider: &Provider) -> bool {
    !provider.fallback_models.is_empty()
}

/// True when the quota text names the account's plan, not one model family:
/// agy's `Individual quota reached. Please upgrade your subscription …`
/// (#361). Another model of the same CLI draws on the same plan, so the
/// provider cools and the task fails over instead of walking the chain.
pub fn is_account_quota(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("individual quota") || t.contains("upgrade your subscription")
}

/// True when this finished run should walk the model chain instead of
/// cooling the whole provider. Gemini quota text counts even if the CLI
/// default model id was empty. A limit on a later family counts too.
pub fn is_family_quota(
    model: &str,
    classified: Option<ErrorClass>,
    outcome: &str,
    text: &str,
) -> bool {
    if outcome != "limit" && classified != Some(ErrorClass::Limit) {
        return false;
    }
    let t = text.to_ascii_lowercase();
    if family(model) == "gemini" {
        return true;
    }
    if t.contains("gemini")
        && (t.contains("quota")
            || t.contains("exhaust")
            || t.contains("limit")
            || t.contains("429"))
    {
        return true;
    }
    t.contains("quota")
        || t.contains("exhaust")
        || t.contains("rate limit")
        || t.contains("rate_limit")
        || t.contains("resource_exhausted")
        || t.contains("429")
        || t.contains("usage limit")
        || classified == Some(ErrorClass::Limit)
}

/// First model in `chain` that is not in `cooled`.
pub fn first_available<'a>(chain: &'a [String], cooled: &[String]) -> Option<&'a str> {
    chain
        .iter()
        .find(|m| !cooled.iter().any(|c| c == *m))
        .map(String::as_str)
}

/// After `current` is marked cooling, the next model, or `None` when the
/// chain is exhausted (caller cools the provider and fails over).
pub fn next_after(chain: &[String], cooled_including_current: &[String]) -> Option<String> {
    first_available(chain, cooled_including_current).map(str::to_string)
}

/// Label for status, `atr providers`, and the dashboard model cell.
pub fn active_label(db: &Db, provider: &Provider) -> String {
    if !has_fallback(provider) {
        return if provider.model.is_empty() {
            "-".into()
        } else {
            provider.model.clone()
        };
    }
    match select_model(db, provider) {
        Ok(Some(m)) if m.is_empty() => "(gemini default)".into(),
        Ok(Some(m)) => m,
        _ => "exhausted".into(),
    }
}

pub fn select_model(db: &Db, provider: &Provider) -> Result<Option<String>> {
    if !has_fallback(provider) {
        return Ok(Some(provider.model.clone()));
    }
    let cooled = db.cooled_models(&provider.name)?;
    Ok(first_available(&chain(provider), &cooled).map(str::to_string))
}

/// Record a cooldown for `current` and say which model to retry on.
/// `None` means every model in the chain is cooling.
pub fn note_limit(
    db: &Db,
    provider: &Provider,
    current: &str,
    until: &str,
) -> Result<Option<String>> {
    db.set_model_cooldown(&provider.name, current, until)?;
    let cooled = db.cooled_models(&provider.name)?;
    Ok(next_after(&chain(provider), &cooled))
}

#[cfg(test)]
pub fn cooldown_until(d: Duration) -> String {
    crate::db::cooldown_rfc3339(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_quota_is_not_a_model_family_quota() {
        // #361: another agy model draws on the same Individual plan.
        assert!(is_account_quota(
            "error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h27m34s."
        ));
        assert!(!is_account_quota(
            "RESOURCE_EXHAUSTED: gemini quota exceeded"
        ));
    }
    use crate::config::Provider;

    fn agy(fallbacks: &[&str]) -> Provider {
        let mut p = Provider::test_stub("agy");
        p.kind = "agy".into();
        p.model.clear();
        p.fallback_models = fallbacks.iter().map(|s| (*s).to_string()).collect();
        p
    }

    fn mem() -> Db {
        let dir = tempfile::tempdir().unwrap();
        Db::open(&dir.path().join("t.db")).unwrap()
    }

    #[test]
    fn gemini_quota_error_selects_the_next_model() {
        let p = agy(AGY_DEFAULT_FALLBACK);
        let text = "RESOURCE_EXHAUSTED: gemini quota exceeded (429)";
        assert!(is_family_quota("", Some(ErrorClass::Limit), "limit", text));
        assert_eq!(family(""), "gemini");
        let db = mem();
        let until = cooldown_until(Duration::from_secs(600));
        let next = note_limit(&db, &p, "", &until).unwrap();
        assert_eq!(next.as_deref(), Some("claude-sonnet-5-5-medium"));
        assert!(!db.provider_blocked("agy").unwrap().0);
        let chosen = select_model(&db, &p).unwrap();
        assert_eq!(chosen.as_deref(), Some("claude-sonnet-5-5-medium"));
    }

    #[test]
    fn all_models_exhausted_cools_the_provider_for_failover() {
        let p = agy(AGY_DEFAULT_FALLBACK);
        let db = mem();
        let until = cooldown_until(Duration::from_secs(600));
        assert_eq!(
            note_limit(&db, &p, "", &until).unwrap().as_deref(),
            Some("claude-sonnet-5-5-medium")
        );
        assert_eq!(
            note_limit(&db, &p, "claude-sonnet-5-5-medium", &until)
                .unwrap()
                .as_deref(),
            Some("claude-opus-5-5-medium")
        );
        assert!(note_limit(&db, &p, "claude-opus-5-5-medium", &until)
            .unwrap()
            .is_none());
        assert!(select_model(&db, &p).unwrap().is_none());
        db.set_cooldown("agy", &until).unwrap();
        assert!(db.provider_blocked("agy").unwrap().0);
    }

    #[test]
    fn per_model_cooldown_expiry_unblocks_only_that_model() {
        let p = agy(&["claude-sonnet-5-5-medium"]);
        let db = mem();
        db.set_model_cooldown("agy", "", "2000-01-01T00:00:00Z")
            .unwrap();
        db.set_model_cooldown("agy", "claude-sonnet-5-5-medium", "2099-01-01T00:00:00Z")
            .unwrap();
        let cooled = db.cooled_models("agy").unwrap();
        assert!(!cooled.iter().any(|m| m.is_empty()));
        assert!(cooled.iter().any(|m| m == "claude-sonnet-5-5-medium"));
        assert_eq!(select_model(&db, &p).unwrap().as_deref(), Some(""));
        db.set_model_cooldown("agy", "claude-sonnet-5-5-medium", "2000-01-01T00:00:00Z")
            .unwrap();
        assert!(db.cooled_models("agy").unwrap().is_empty());
        assert_eq!(
            select_model(&db, &p).unwrap().as_deref(),
            Some(""),
            "expired gemini cooldown does not keep claude blocked"
        );
    }
}
