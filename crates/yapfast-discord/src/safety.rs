//! Discord account standing, passive safety flags, and Safety Hub parsing.
//! See <https://docs.discord.food/resources/safety-hub> and
//! <https://docs.discord.food/resources/user>.

use serde_json::Value;

use crate::message::iso_ms;

/// User flags (from `READY` / `USER_UPDATE` `user.flags`) indicating safety notices
/// or account-level restrictions.
pub const HAS_UNREAD_URGENT_MESSAGES: u64 = 1 << 13;
pub const DISABLED_SUSPICIOUS_ACTIVITY: u64 = 1 << 35;
pub const DISABLED: u64 = 1 << 41;
pub const QUARANTINED: u64 = 1 << 44;

/// Safety Hub `account_standing.state` values.
const STANDING_ALL_GOOD: u64 = 100;
const STANDING_SUSPENDED: u64 = 500;

/// Safety Hub `appeal_status.status` value when a classification was invalidated.
const APPEAL_INVALIDATED: u64 = 3;

/// Safety Hub `action_type` values that restrict messaging/account capabilities.
const ACTION_BAN: u64 = 0;
const ACTION_TEMP_BAN: u64 = 1;
const ACTION_GLOBAL_QUARANTINE: u64 = 2;
const ACTION_REQUIRE_VERIFICATION: u64 = 3;
const ACTION_DISABLE_SUSPICIOUS_ACTIVITY: u64 = 8;
const ACTION_LIMITED_ACCESS: u64 = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestrictionKind {
    UrgentSystemMessage,
    Quarantined,
    LimitedAccess,
    VerificationRequired,
    Suspended,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRestriction {
    pub kind: RestrictionKind,
    pub reason: Option<String>,
    /// Active action expiration in Unix milliseconds, only when explicitly provided
    /// on the active action itself (never inferred from classification retention).
    pub expires_at_ms: Option<u64>,
}

/// Derives passive restriction state from `user.flags` when present in `READY` or
/// `USER_UPDATE`.
pub fn from_user_flags(flags: u64) -> Option<AccountRestriction> {
    if flags & (DISABLED | DISABLED_SUSPICIOUS_ACTIVITY) != 0 {
        Some(AccountRestriction {
            kind: RestrictionKind::Suspended,
            reason: None,
            expires_at_ms: None,
        })
    } else if flags & QUARANTINED != 0 {
        Some(AccountRestriction {
            kind: RestrictionKind::Quarantined,
            reason: None,
            expires_at_ms: None,
        })
    } else if flags & HAS_UNREAD_URGENT_MESSAGES != 0 {
        Some(AccountRestriction {
            kind: RestrictionKind::UrgentSystemMessage,
            reason: None,
            expires_at_ms: None,
        })
    } else {
        None
    }
}

/// Parses an action timestamp field as Unix milliseconds when still in the future.
fn parse_action_expiry(value: &Value, now_ms: u64) -> Option<u64> {
    let ms = value.as_str().and_then(iso_ms).or_else(|| {
        value
            .as_u64()
            .map(|n| if n < 10_000_000_000 { n * 1000 } else { n })
    })?;
    (ms > now_ms).then_some(ms)
}

fn non_empty_str(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Parses `GET /safety-hub/@me` into an active [`AccountRestriction`], or `None`
/// when standing is `ALL_GOOD` (`100`) or absent.
pub fn parse_hub(value: &Value, now_ms: u64) -> Option<AccountRestriction> {
    let state = value["account_standing"]["state"].as_u64()?;
    if state <= STANDING_ALL_GOOD {
        return None;
    }

    let mut fallback_reason: Option<String> = None;

    for classification in value["classifications"].as_array().into_iter().flatten() {
        if classification["appeal_status"]["status"].as_u64() == Some(APPEAL_INVALIDATED) {
            continue;
        }
        if let Some(exp) = classification["max_expiration_time"]
            .as_str()
            .and_then(iso_ms)
            && exp <= now_ms
        {
            continue;
        }
        let class_reason = non_empty_str(&classification["description"]).map(str::to_owned);
        if fallback_reason.is_none() {
            fallback_reason = class_reason.clone();
        }

        for action in classification["actions"].as_array().into_iter().flatten() {
            let kind = match action["action_type"].as_u64() {
                Some(ACTION_BAN | ACTION_TEMP_BAN | ACTION_DISABLE_SUSPICIOUS_ACTIVITY) => {
                    RestrictionKind::Suspended
                }
                Some(ACTION_GLOBAL_QUARANTINE) => RestrictionKind::Quarantined,
                Some(ACTION_REQUIRE_VERIFICATION) => RestrictionKind::VerificationRequired,
                Some(ACTION_LIMITED_ACCESS) => RestrictionKind::LimitedAccess,
                _ => continue,
            };
            let descriptions: Vec<&str> = action["descriptions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(non_empty_str)
                .collect();
            let reason = if descriptions.is_empty() {
                class_reason
            } else {
                Some(descriptions.join(" "))
            };
            let expires_at_ms = ["expires_at", "action_expires_at", "end_time"]
                .into_iter()
                .find_map(|field| parse_action_expiry(&action[field], now_ms));
            return Some(AccountRestriction {
                kind,
                reason,
                expires_at_ms,
            });
        }
    }

    Some(AccountRestriction {
        kind: if state >= STANDING_SUSPENDED {
            RestrictionKind::Suspended
        } else {
            RestrictionKind::LimitedAccess
        },
        reason: fallback_reason,
        expires_at_ms: None,
    })
}

/// Combines passive `user.flags` restriction with an explicit override from
/// Safety Hub or a `40002`/`40004` send refusal.
pub fn combine(
    passive: Option<AccountRestriction>,
    explicit: Option<&AccountRestriction>,
) -> Option<AccountRestriction> {
    match (explicit, passive) {
        (Some(explicit), _) => Some(explicit.clone()),
        (None, passive) => passive,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn passive_flags_detect_restrictions() {
        assert_eq!(from_user_flags(0), None);
        assert_eq!(
            from_user_flags(HAS_UNREAD_URGENT_MESSAGES),
            Some(AccountRestriction {
                kind: RestrictionKind::UrgentSystemMessage,
                reason: None,
                expires_at_ms: None,
            })
        );
        assert_eq!(
            from_user_flags(QUARANTINED).map(|r| r.kind),
            Some(RestrictionKind::Quarantined)
        );
        assert_eq!(
            from_user_flags(DISABLED).map(|r| r.kind),
            Some(RestrictionKind::Suspended)
        );
    }

    #[test]
    fn hub_does_not_confuse_classification_expiration_with_action_expiry() {
        let now_ms = 1_800_000_000_000;
        let hub = json!({
            "account_standing": {"state": 200},
            "classifications": [{
                "id": "100",
                "classification_type": 3030,
                "description": "Spam",
                "max_expiration_time": "2030-01-01T00:00:00Z",
                "actions": [{
                    "id": "200",
                    "action_type": 9,
                    "descriptions": ["Sending messages is temporarily disabled for 1 day."]
                }]
            }]
        });
        let restriction = parse_hub(&hub, now_ms).unwrap();
        assert_eq!(restriction.kind, RestrictionKind::LimitedAccess);
        assert_eq!(
            restriction.reason.as_deref(),
            Some("Sending messages is temporarily disabled for 1 day.")
        );
        assert_eq!(
            restriction.expires_at_ms, None,
            "90-day classification max_expiration_time must not become the ban timer"
        );
    }

    #[test]
    fn hub_reads_explicit_action_expiry_and_ignores_invalidated() {
        let now_ms = 1_800_000_000_000;
        let hub = json!({
            "account_standing": {"state": 200},
            "classifications": [
                {
                    "id": "1",
                    "appeal_status": {"status": 3},
                    "actions": [{"id": "a1", "action_type": 9, "descriptions": ["Old"]}]
                },
                {
                    "id": "2",
                    "description": "Limited",
                    "actions": [{
                        "id": "a2",
                        "action_type": 9,
                        "descriptions": ["Chat restricted"],
                        "expires_at": "2030-01-01T00:00:00+00:00"
                    }]
                }
            ]
        });
        let restriction = parse_hub(&hub, now_ms).unwrap();
        assert_eq!(restriction.kind, RestrictionKind::LimitedAccess);
        assert_eq!(restriction.reason.as_deref(), Some("Chat restricted"));
        assert_eq!(restriction.expires_at_ms, Some(1_893_456_000_000));
        assert_eq!(
            parse_hub(&json!({"account_standing": {"state": 100}}), now_ms),
            None
        );
    }
}
