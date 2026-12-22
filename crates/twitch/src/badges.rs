//! Twitch chat badge images, fetched without authentication.
//!
//! Global and channel-specific badges are fetched from IVR's public badge
//! endpoints (`api.ivr.fi/v2/twitch/badges/global` and `…/channel?login=…`),
//! which mirror Twitch's Helix badge schema without requiring OAuth. (Twitch's
//! anonymous `gql.twitch.tv` `ChatList_Badges` endpoint began returning empty
//! `data: {}` payloads without browser Client-Integrity tokens.) The IRC
//! `badges` tag identifies a user's badges as `set-id/version` (e.g.
//! `subscriber/6`), which we key this map on.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use anyhow::Context;
use serde::Deserialize;

const IVR_GLOBAL_BADGES_URL: &str = "https://api.ivr.fi/v2/twitch/badges/global";
const IVR_CHANNEL_BADGES_URL: &str = "https://api.ivr.fi/v2/twitch/badges/channel";
const MAX_RESOLVED_CACHE: usize = 2048;

/// Composite lookup key `(set_and_version, badge_info)` supporting zero-alloc
/// lookups via [`ResolvedKeyRef`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedKey {
    badge: String,
    info: String,
}

impl Hash for ResolvedKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.badge.as_str().hash(state);
        self.info.as_str().hash(state);
    }
}

trait ResolvedKeyRef {
    fn as_pair(&self) -> (&str, &str);
}

impl ResolvedKeyRef for ResolvedKey {
    fn as_pair(&self) -> (&str, &str) {
        (&self.badge, &self.info)
    }
}

impl ResolvedKeyRef for (&str, &str) {
    fn as_pair(&self) -> (&str, &str) {
        *self
    }
}

impl<'a> Borrow<dyn ResolvedKeyRef + 'a> for ResolvedKey {
    fn borrow(&self) -> &(dyn ResolvedKeyRef + 'a) {
        self
    }
}

impl PartialEq for dyn ResolvedKeyRef + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for dyn ResolvedKeyRef + '_ {}

impl Hash for dyn ResolvedKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (badge, info) = self.as_pair();
        badge.hash(state);
        info.hash(state);
    }
}

/// Maps `"set-id/version"` (as it appears in the IRC `badges` tag) to shared
/// [`bks_core::Badge`] definitions.
#[derive(Debug)]
pub struct BadgeMap {
    defs: HashMap<String, Arc<bks_core::Badge>>,
    /// Memoized fallback and badge-info-enriched badges (e.g. `subscriber/117`
    /// -> `subscriber/72` URL, `subscriber/3003` -> `subscriber/3` URL + Tier 3
    /// title) capped at [`MAX_RESOLVED_CACHE`] entries so high-traffic fallbacks
    /// share a single `Arc<Badge>` without unbounded growth.
    resolved: std::sync::Mutex<bks_core::BoundedMap<ResolvedKey, Arc<bks_core::Badge>>>,
}

impl Default for BadgeMap {
    fn default() -> Self {
        Self {
            defs: HashMap::new(),
            resolved: std::sync::Mutex::new(bks_core::BoundedMap::new(MAX_RESOLVED_CACHE)),
        }
    }
}

impl Clone for BadgeMap {
    fn clone(&self) -> Self {
        Self {
            defs: self.defs.clone(),
            resolved: std::sync::Mutex::new(bks_core::BoundedMap::new(MAX_RESOLVED_CACHE)),
        }
    }
}

fn format_subscriber_title(base_title: &str, tier: Option<u64>) -> String {
    match tier {
        Some(tier @ (2 | 3)) => {
            let title = if base_title.is_empty() {
                "Subscriber"
            } else {
                base_title
            };
            format!("{title} · Tier {tier}")
        }
        _ => base_title.to_string(),
    }
}

/// Formats an enriched hover title from IRC `badge-info` / `source-badge-info`
/// metadata for subscriber, founder, and prediction badges.
fn format_badge_info_title(set_id: &str, base_title: &str, info: &str) -> Option<String> {
    let trimmed = info.trim();
    if trimmed.is_empty() {
        return None;
    }
    match set_id {
        "subscriber" => {
            let months = trimmed.parse::<u64>().ok().filter(|&m| m > 0)?;
            let base = if base_title.is_empty() {
                "Subscriber"
            } else {
                base_title
            };
            Some(format!(
                "{base} ({months} {})",
                bks_core::plural(months, "month", "months")
            ))
        }
        "founder" => {
            let months = trimmed.parse::<u64>().ok().filter(|&m| m > 0)?;
            let base = if base_title.is_empty() {
                "Founder"
            } else {
                base_title
            };
            Some(format!(
                "{base} ({months} {})",
                bks_core::plural(months, "month", "months")
            ))
        }
        "predictions" => Some(format!("Predicted: {trimmed}")),
        _ => None,
    }
}

impl BadgeMap {
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// Resolves an IRC badge id like `"subscriber/6"` to a shared [`bks_core::Badge`],
    /// enriching its hover title with `badge-info` metadata when provided (exact
    /// subscriber/founder months or prediction outcome labels).
    pub fn resolve_with_info(
        &self,
        set_and_version: &str,
        info: Option<&str>,
    ) -> Option<Arc<bks_core::Badge>> {
        let Some(info) = info.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.resolve(set_and_version);
        };
        let set_id = set_and_version.split('/').next().unwrap_or("");
        if !matches!(set_id, "subscriber" | "founder" | "predictions") {
            return self.resolve(set_and_version);
        }
        if matches!(set_id, "subscriber" | "founder")
            && info.parse::<u64>().ok().filter(|&m| m > 0).is_none()
        {
            return self.resolve(set_and_version);
        }

        let mut resolved = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        let lookup_key: &dyn ResolvedKeyRef = &(set_and_version, info);
        if let Some(cached) = resolved.get(lookup_key).cloned() {
            return Some(cached);
        }
        let base = self.resolve_locked(&mut resolved, set_and_version)?;
        let Some(title) =
            format_badge_info_title(set_id, base.title.as_deref().unwrap_or_default(), info)
        else {
            return Some(base);
        };
        let badge = Arc::new(bks_core::Badge {
            id: base.id.clone(),
            url: base.url.clone(),
            title: Some(title),
            info: None,
        });
        resolved.insert(
            ResolvedKey {
                badge: set_and_version.to_string(),
                info: info.to_string(),
            },
            Arc::clone(&badge),
        );
        Some(badge)
    }

    /// Resolves an IRC badge id like `"subscriber/6"` to a shared [`bks_core::Badge`].
    ///
    /// Exact matches return directly from the static definition map with no locking.
    /// Subscriber tier fallbacks (e.g. `subscriber/117` or `subscriber/3003`) are
    /// resolved once and cached so repeated messages share the same `Arc<Badge>`.
    pub fn resolve(&self, set_and_version: &str) -> Option<Arc<bks_core::Badge>> {
        if let Some(exact) = self.defs.get(set_and_version) {
            return Some(Arc::clone(exact));
        }
        let version = set_and_version
            .strip_prefix("subscriber/")?
            .parse::<u64>()
            .ok()?;
        let mut resolved = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        self.resolve_subscriber_fallback_locked(&mut resolved, set_and_version, version)
    }

    fn resolve_locked(
        &self,
        resolved: &mut bks_core::BoundedMap<ResolvedKey, Arc<bks_core::Badge>>,
        set_and_version: &str,
    ) -> Option<Arc<bks_core::Badge>> {
        if let Some(exact) = self.defs.get(set_and_version) {
            return Some(Arc::clone(exact));
        }
        let version = set_and_version
            .strip_prefix("subscriber/")?
            .parse::<u64>()
            .ok()?;
        self.resolve_subscriber_fallback_locked(resolved, set_and_version, version)
    }

    fn resolve_subscriber_fallback_locked(
        &self,
        resolved: &mut bks_core::BoundedMap<ResolvedKey, Arc<bks_core::Badge>>,
        set_and_version: &str,
        version: u64,
    ) -> Option<Arc<bks_core::Badge>> {
        let lookup_key: &dyn ResolvedKeyRef = &(set_and_version, "");
        if let Some(cached) = resolved.get(lookup_key).cloned() {
            return Some(cached);
        }
        let (same_tier, base) = self.best_subscriber_tier(version)?;
        let title = if same_tier {
            base.title.clone()
        } else {
            Some(format_subscriber_title(
                base.title.as_deref().unwrap_or_default(),
                Some(version / 1000),
            ))
        };
        let badge = Arc::new(bks_core::Badge {
            id: set_and_version.to_string(),
            url: base.url.clone(),
            title,
            info: None,
        });
        resolved.insert(
            ResolvedKey {
                badge: set_and_version.to_string(),
                info: String::new(),
            },
            Arc::clone(&badge),
        );
        Some(badge)
    }

    /// The image URL for an IRC badge id like `"subscriber/6"`, if known.
    ///
    /// Subscriber badges fall back to the nearest lower tier: IRC sends the
    /// chatter's exact month count (e.g. `subscriber/117`), but the channel only
    /// defines images at tier thresholds (…/48, /60, /72), so an exact lookup
    /// often misses for long-time subs. We then use the highest `subscriber/M`
    /// the channel has with `M <= N` — what Twitch itself renders.
    pub fn url(&self, set_and_version: &str) -> Option<&str> {
        self.lookup(set_and_version).map(|b| b.url.as_str())
    }

    /// The hover title, including Tier 2/3 for subscriber badges. The base title
    /// follows the image fallback; the subscription tier comes from the IRC id.
    pub fn title(&self, set_and_version: &str) -> Option<String> {
        self.resolve(set_and_version).and_then(|b| b.title.clone())
    }

    /// Resolves a badge id to its backing definition: exact match, else (for
    /// subscribers) the nearest lower defined tier.
    fn lookup(&self, set_and_version: &str) -> Option<&bks_core::Badge> {
        if let Some(info) = self.defs.get(set_and_version) {
            return Some(info);
        }
        let months = set_and_version
            .strip_prefix("subscriber/")
            .and_then(|v| v.parse::<u64>().ok())?;
        self.best_subscriber_tier(months).map(|(_, info)| info)
    }

    /// The info for the highest defined `subscriber/V` badge at or below
    /// `version` within the same tier (`version / 1000`, where Tier 1 = 0,
    /// Tier 2 = 2, Tier 3 = 3), returning `(true, badge)` on an in-tier match
    /// or `(false, badge)` when falling back to Tier 1 (`0`).
    fn best_subscriber_tier(&self, version: u64) -> Option<(bool, &bks_core::Badge)> {
        let tier = version / 1000;
        let months = version % 1000;
        let best_in_tier = |target_tier: u64| {
            self.defs
                .iter()
                .filter_map(|(key, info)| {
                    let v = key.strip_prefix("subscriber/")?.parse::<u64>().ok()?;
                    (v / 1000 == target_tier && v % 1000 <= months)
                        .then_some((v % 1000, info.as_ref()))
                })
                .max_by_key(|(m, _)| *m)
                .map(|(_, info)| info)
        };
        if let Some(info) = best_in_tier(tier) {
            Some((true, info))
        } else if tier > 0 {
            best_in_tier(0).map(|info| (false, info))
        } else {
            None
        }
    }

    /// Inserts each badge set keyed on `set_id/version`, picking the image size
    /// for the display DPI (1x at 100% scaling, 2x above — matches the emote
    /// sizing), falling back to the other size, and skipping any without an image.
    /// Later calls overwrite earlier keys, so extending with channel badges after
    /// globals lets the channel set win.
    fn extend_sets(&mut self, sets: &[IvrBadgeSet]) {
        self.resolved.lock().unwrap().clear();
        let prefer_2x = bks_core::preferred_scale() >= 2;
        for set in sets {
            for version in &set.versions {
                let (first, second) = if prefer_2x {
                    (&version.image_url_2x, &version.image_url_1x)
                } else {
                    (&version.image_url_1x, &version.image_url_2x)
                };
                if let Some(url) = first.as_deref().or(second.as_deref())
                    && !url.is_empty()
                {
                    let base_title = version.title.as_deref().unwrap_or_default();
                    let tier = (set.set_id == "subscriber")
                        .then(|| version.id.parse::<u64>().ok().map(|v| v / 1000))
                        .flatten();
                    let id = format!("{}/{}", set.set_id, version.id);
                    self.defs.insert(
                        id.clone(),
                        Arc::new(bks_core::Badge {
                            id,
                            url: url.to_string(),
                            title: Some(format_subscriber_title(base_title, tier)),
                            info: None,
                        }),
                    );
                }
            }
        }
    }
}

#[derive(Clone, Deserialize)]
struct IvrBadgeSet {
    set_id: String,
    #[serde(default)]
    versions: Vec<IvrBadgeVersion>,
}

#[derive(Clone, Deserialize)]
struct IvrBadgeVersion {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    image_url_1x: Option<String>,
    #[serde(default)]
    image_url_2x: Option<String>,
}

/// Returns the process-wide cached global Twitch badge sets, fetching once from
/// IVR on first use (and retrying if a prior startup attempt failed/was empty).
async fn global_badge_sets() -> anyhow::Result<Arc<Vec<IvrBadgeSet>>> {
    static CACHE: tokio::sync::Mutex<Option<Arc<Vec<IvrBadgeSet>>>> =
        tokio::sync::Mutex::const_new(None);
    let mut slot = CACHE.lock().await;
    if let Some(sets) = slot.as_ref() {
        return Ok(sets.clone());
    }
    let sets: Vec<IvrBadgeSet> = crate::http::client()
        .get(IVR_GLOBAL_BADGES_URL)
        .send()
        .await
        .context("fetching global Twitch badges")?
        .error_for_status()
        .context("global Twitch badges HTTP error")?
        .json()
        .await
        .context("parsing global Twitch badges")?;
    anyhow::ensure!(!sets.is_empty(), "IVR returned no global Twitch badges");
    let sets = Arc::new(sets);
    *slot = Some(sets.clone());
    Ok(sets)
}

async fn channel_badge_sets(channel_login: &str) -> anyhow::Result<Vec<IvrBadgeSet>> {
    let login = bks_core::channel_login(channel_login);
    if login.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!(
        "{IVR_CHANNEL_BADGES_URL}?login={}",
        bks_core::encode_url_component(&login)
    );
    let resp = crate::http::client()
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetching Twitch channel badges for {login}"))?;
    // 400/404 means the channel doesn't exist or has no channel badges; don't
    // discard global badges over it.
    if matches!(
        resp.status(),
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::NOT_FOUND
    ) {
        return Ok(Vec::new());
    }
    resp.error_for_status()
        .with_context(|| format!("Twitch channel badges HTTP error for {login}"))?
        .json()
        .await
        .with_context(|| format!("parsing Twitch channel badges for {login}"))
}

/// Fetches the global + channel badge map for `channel_login` (no auth).
///
/// Globals are cached app-wide; channel badges (`subscriber` tiers, `bits`, …)
/// are fetched per channel and merged on top so channel overrides win on
/// collision.
pub async fn fetch_badges(channel_login: &str) -> anyhow::Result<BadgeMap> {
    let (globals, channel) = tokio::join!(global_badge_sets(), channel_badge_sets(channel_login));
    let globals = globals?;
    let mut map = BadgeMap::default();
    map.extend_sets(&globals);
    match channel {
        Ok(sets) => map.extend_sets(&sets),
        Err(err) => {
            tracing::warn!(
                "failed to load channel-specific Twitch badges for {channel_login} (using globals): {err:#}"
            );
        }
    }
    anyhow::ensure!(
        !map.is_empty(),
        "no Twitch badges resolved for {channel_login}"
    );
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    static SCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ScaleResetGuard;
    impl Drop for ScaleResetGuard {
        fn drop(&mut self) {
            bks_core::set_preferred_scale(1);
        }
    }

    fn parse_unlocked(global_json: &str, channel_json: Option<&str>) -> BadgeMap {
        let globals: Vec<IvrBadgeSet> = serde_json::from_str(global_json).unwrap();
        let mut map = BadgeMap::default();
        map.extend_sets(&globals);
        if let Some(ch) = channel_json {
            let channel: Vec<IvrBadgeSet> = serde_json::from_str(ch).unwrap();
            map.extend_sets(&channel);
        }
        map
    }

    fn parse(global_json: &str, channel_json: Option<&str>) -> BadgeMap {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        parse_unlocked(global_json, channel_json)
    }

    #[test]
    fn picks_size_by_dpi_and_falls_back() {
        let _guard = SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = ScaleResetGuard;
        let json = r#"[
            {"set_id":"subscriber","versions":[{"id":"6","image_url_1x":"a1","image_url_2x":"a2"}]},
            {"set_id":"vip","versions":[{"id":"1","image_url_1x":"v1","image_url_2x":null}]}
        ]"#;
        // 100% DPI → prefer 1x.
        bks_core::set_preferred_scale(1);
        let map = parse_unlocked(json, None);
        assert_eq!(map.url("subscriber/6"), Some("a1"));
        assert_eq!(map.url("vip/1"), Some("v1"));
        // HiDPI → prefer 2x, falling back to 1x when 2x is absent.
        bks_core::set_preferred_scale(2);
        let map = parse_unlocked(json, None);
        assert_eq!(map.url("subscriber/6"), Some("a2"));
        assert_eq!(map.url("vip/1"), Some("v1")); // no 2x → 1x
        assert_eq!(map.url("moderator/1"), None);
    }

    #[test]
    fn resolve_enforces_2048_cache_cap() {
        let map = parse(
            r#"[{"set_id":"subscriber","versions":[{"id":"0","title":"Subscriber","image_url_2x":"s0"}]}]"#,
            None,
        );
        for version in 1..=(MAX_RESOLVED_CACHE as u64 + 100) {
            let key = format!("subscriber/{version}");
            assert!(map.resolve(&key).is_some());
        }
        assert_eq!(map.resolved.lock().unwrap().len(), MAX_RESOLVED_CACHE);
    }

    #[test]
    fn channel_broadcast_badges_are_included_and_override_globals() {
        // Mirrors the real response: generic subscriber/6 in globals,
        // the channel's own subscriber/6 + high tiers in channel badges.
        let map = parse(
            r#"[{"set_id":"subscriber","versions":[{"id":"6","image_url_2x":"global6"}]}]"#,
            Some(
                r#"[{"set_id":"subscriber","versions":[
                    {"id":"6","image_url_2x":"chan6"},
                    {"id":"3120","image_url_2x":"chan3120"}
                ]}]"#,
            ),
        );
        // High channel tier resolves (the original bug).
        assert_eq!(map.url("subscriber/3120"), Some("chan3120"));
        // Channel badge overrides the global of the same set/version.
        assert_eq!(map.url("subscriber/6"), Some("chan6"));
    }

    #[test]
    fn subscriber_falls_back_to_nearest_lower_tier() {
        // Channel defines tier images at 0, 12, 72; IRC sends exact month counts.
        let map = parse(
            r#"[{"set_id":"subscriber","versions":[
                {"id":"0","image_url_2x":"t0"},
                {"id":"12","image_url_2x":"t12"},
                {"id":"72","image_url_2x":"t72"}
            ]}]"#,
            None,
        );
        assert_eq!(map.url("subscriber/72"), Some("t72")); // exact
        assert_eq!(map.url("subscriber/117"), Some("t72")); // → highest ≤ 117
        assert_eq!(map.url("subscriber/24"), Some("t12")); // → 12, not 72
        assert_eq!(map.url("subscriber/5"), Some("t0")); // → 0
        // A non-subscriber miss still returns None (no fallback).
        assert_eq!(map.url("bits/9999"), None);
    }

    #[test]
    fn subscriber_tier2_and_tier3_fall_back_within_tier_then_tier1_months() {
        let map = parse(
            r#"[{"set_id":"subscriber","versions":[
                {"id":"0","image_url_2x":"t1_0"},
                {"id":"3","image_url_2x":"t1_3"},
                {"id":"12","image_url_2x":"t1_12"},
                {"id":"2000","image_url_2x":"t2_0"}
            ]}]"#,
            None,
        );
        // 3-month Tier 2 matches Tier 2 base (2000), not Tier 1 12-month.
        assert_eq!(map.url("subscriber/2003"), Some("t2_0"));
        // 3-month Tier 3 has no Tier 3 badges: falls back to Tier 1 3-month (not Tier 2 2000 or Tier 1 12-month).
        assert_eq!(map.url("subscriber/3003"), Some("t1_3"));
        // 1-month Tier 3 falls back to Tier 1 base (0).
        assert_eq!(map.url("subscriber/3001"), Some("t1_0"));
    }

    #[test]
    fn title_is_parsed_and_follows_subscriber_tier_fallback() {
        let map = parse(
            r#"[
                {"set_id":"moderator","versions":[{"id":"1","title":"Moderator","image_url_2x":"m"}]},
                {"set_id":"subscriber","versions":[
                    {"id":"0","title":"Subscriber","image_url_2x":"s0"},
                    {"id":"6","title":"6-Month Subscriber","image_url_2x":"s6"},
                    {"id":"12","title":"1-Year Subscriber","image_url_2x":"s12"},
                    {"id":"2000","title":"Subscriber","image_url_2x":"s2000"}
                ]}
            ]"#,
            None,
        );
        assert_eq!(map.title("moderator/1").as_deref(), Some("Moderator"));
        assert_eq!(
            map.title("subscriber/12").as_deref(),
            Some("1-Year Subscriber")
        ); // exact
        assert_eq!(
            map.title("subscriber/30").as_deref(),
            Some("1-Year Subscriber")
        ); // → ≤ 30
        assert_eq!(map.title("subscriber/3").as_deref(), Some("Subscriber")); // → tier 0
        // In-tier fallback must NOT double-append " · Tier 2".
        assert_eq!(
            map.title("subscriber/2003").as_deref(),
            Some("Subscriber · Tier 2")
        );
        // Cross-tier fallback from Tier 3 → Tier 1 appends " · Tier 3" once.
        assert_eq!(
            map.title("subscriber/3006").as_deref(),
            Some("6-Month Subscriber · Tier 3")
        );
        assert_eq!(map.title("vip/1"), None);
    }

    #[test]
    fn resolve_with_info_enriches_subscriber_founder_and_prediction_titles() {
        let map = parse(
            r#"[
                {"set_id":"founder","versions":[{"id":"0","title":"Founder","image_url_2x":"f"}]},
                {"set_id":"predictions","versions":[{"id":"blue-1","title":"Predicted Blue","image_url_2x":"p"}]},
                {"set_id":"subscriber","versions":[
                    {"id":"0","title":"Subscriber","image_url_2x":"s0"},
                    {"id":"12","title":"1-Year Subscriber","image_url_2x":"s12"},
                    {"id":"2000","title":"Subscriber","image_url_2x":"s2000"}
                ]}
            ]"#,
            None,
        );
        assert_eq!(
            map.resolve_with_info("subscriber/12", Some("14"))
                .and_then(|b| b.title.clone())
                .as_deref(),
            Some("1-Year Subscriber (14 months)")
        );
        assert_eq!(
            map.resolve_with_info("subscriber/2015", Some("15"))
                .and_then(|b| b.title.clone())
                .as_deref(),
            Some("Subscriber · Tier 2 (15 months)")
        );
        assert_eq!(
            map.resolve_with_info("founder/0", Some("8"))
                .and_then(|b| b.title.clone())
                .as_deref(),
            Some("Founder (8 months)")
        );
        assert_eq!(
            map.resolve_with_info("predictions/blue-1", Some("Yes"))
                .and_then(|b| b.title.clone())
                .as_deref(),
            Some("Predicted: Yes")
        );
        assert_eq!(
            map.resolve_with_info("subscriber/12", None)
                .and_then(|b| b.title.clone())
                .as_deref(),
            Some("1-Year Subscriber")
        );
        assert_eq!(
            map.resolve_with_info("subscriber/12", Some(""))
                .and_then(|b| b.title.clone())
                .as_deref(),
            Some("1-Year Subscriber")
        );
    }
}
