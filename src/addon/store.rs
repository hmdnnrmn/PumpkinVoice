//! Per-plugin state documents: validation, limits, generations and leases
//! (docs/ADDON_API.md §3.4, §3.5, §5 and §9). Pure; time is passed in.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use pumpkin_voice_api::{self as api, ApiError, ErrorCode, Lease, StateSnapshot};
use serde_json::json;

use crate::config::{API_MIN_TTL_MS, ApiConfig};

/// Maximum nesting of `any_of` / `all_of` / `not`.
pub const MAX_SELECTOR_DEPTH: usize = 4;
const MAX_ID_LENGTH: usize = 64;
const MAX_WORLD_LENGTH: usize = 256;
const MAX_DISTANCE: f64 = 1_000_000.0;
const MAX_COORDINATE: f64 = 1.0e8;

#[derive(Clone, Debug)]
pub struct Document {
    pub state: api::State,
    pub generation: u64,
    pub ttl: Duration,
    pub expires_at: Instant,
}

impl Document {
    fn lease(&self, now: Instant) -> Lease {
        Lease {
            generation: self.generation,
            expires_in_ms: millis(self.expires_at.saturating_duration_since(now)),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Read-only facts validation needs besides the document itself.
pub struct Context<'a> {
    pub config: &'a ApiConfig,
    /// Ids of the categories defined in `config.toml`.
    pub config_categories: &'a [String],
}

/// All plugins' documents, keyed (and therefore ordered) by plugin name.
#[derive(Debug, Default)]
pub struct Store {
    documents: BTreeMap<String, Document>,
}

impl Store {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Documents in plugin-name order, for [`super::compile::compile`].
    pub fn states(&self) -> impl Iterator<Item = (&str, &api::State)> {
        self.documents
            .iter()
            .map(|(name, document)| (name.as_str(), &document.state))
    }

    #[must_use]
    pub fn document(&self, caller: &str) -> Option<&Document> {
        self.documents.get(caller)
    }

    /// Every runtime category with its owner, sorted by id.
    #[must_use]
    pub fn categories(&self) -> Vec<(String, api::Category)> {
        let mut list: Vec<(String, api::Category)> = self
            .documents
            .iter()
            .flat_map(|(name, document)| {
                document
                    .state
                    .categories
                    .iter()
                    .map(move |category| (name.clone(), category.clone()))
            })
            .collect();
        list.sort_by(|left, right| left.1.id.cmp(&right.1.id));
        list
    }

    pub fn set(
        &mut self,
        caller: &str,
        ttl_ms: Option<u64>,
        state: api::State,
        ctx: &Context<'_>,
        now: Instant,
    ) -> Result<Lease, ApiError> {
        if !self.documents.contains_key(caller)
            && self.documents.len() >= ctx.config.max_callers as usize
        {
            return Err(limit(
                "max_callers",
                ctx.config.max_callers,
                self.documents.len() + 1,
            ));
        }
        self.validate(caller, &state, ctx)?;
        let previous = self.documents.get(caller);
        let ttl = lease_ttl(ttl_ms, previous.map(|document| document.ttl), ctx.config);
        let generation = previous.map_or(1, |document| document.generation.saturating_add(1));
        let document = Document {
            state,
            generation,
            ttl,
            expires_at: deadline(now, ttl),
        };
        let lease = document.lease(now);
        self.documents.insert(caller.to_string(), document);
        Ok(lease)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn patch(
        &mut self,
        caller: &str,
        expected: Option<u64>,
        ttl_ms: Option<u64>,
        remove: &api::Removals,
        upsert: api::State,
        ctx: &Context<'_>,
        now: Instant,
    ) -> Result<Lease, ApiError> {
        let Some(document) = self.documents.get(caller) else {
            return Err(no_state());
        };
        if let Some(expected) = expected
            && expected != document.generation
        {
            return Err(ApiError::new(
                ErrorCode::GenMismatch,
                format!(
                    "expected generation {expected}, current is {}",
                    document.generation
                ),
            )
            .with_details(json!({ "current": document.generation })));
        }
        let mut state = document.state.clone();
        apply_removals(&mut state, remove);
        apply_upserts(&mut state, upsert);
        self.validate(caller, &state, ctx)?;
        let ttl = lease_ttl(ttl_ms, Some(document.ttl), ctx.config);
        let generation = document.generation.saturating_add(1);
        let document = Document {
            state,
            generation,
            ttl,
            expires_at: deadline(now, ttl),
        };
        let lease = document.lease(now);
        self.documents.insert(caller.to_string(), document);
        Ok(lease)
    }

    pub fn heartbeat(
        &mut self,
        caller: &str,
        ttl_ms: Option<u64>,
        config: &ApiConfig,
        now: Instant,
    ) -> Result<Lease, ApiError> {
        let Some(document) = self.documents.get_mut(caller) else {
            return Err(no_state());
        };
        document.ttl = lease_ttl(ttl_ms, Some(document.ttl), config);
        document.expires_at = deadline(now, document.ttl);
        Ok(document.lease(now))
    }

    pub fn clear(&mut self, caller: &str) -> bool {
        self.documents.remove(caller).is_some()
    }

    pub fn snapshot(&self, caller: &str, now: Instant) -> Result<StateSnapshot, ApiError> {
        let document = self.documents.get(caller).ok_or_else(no_state)?;
        Ok(StateSnapshot {
            generation: document.generation,
            expires_in_ms: millis(document.expires_at.saturating_duration_since(now)),
            state: document.state.clone(),
        })
    }

    /// Drops every document whose lease has passed; returns their owners.
    pub fn expire(&mut self, now: Instant) -> Vec<String> {
        let expired: Vec<String> = self
            .documents
            .iter()
            .filter(|(_, document)| document.expires_at <= now)
            .map(|(name, _)| name.clone())
            .collect();
        for name in &expired {
            self.documents.remove(name);
        }
        expired
    }

    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        self.documents
            .values()
            .map(|document| document.expires_at)
            .min()
    }

    fn validate(
        &self,
        caller: &str,
        state: &api::State,
        ctx: &Context<'_>,
    ) -> Result<(), ApiError> {
        let config = ctx.config;
        check_count("max_zones", config.max_zones, state.zones.len())?;
        check_count("max_players", config.max_players, state.players.len())?;
        check_count("max_routes", config.max_routes, state.routes.len())?;
        check_count("max_effects", config.max_effects, state.effects.len())?;
        check_count(
            "max_categories",
            config.max_categories,
            state.categories.len(),
        )?;

        let mut zones = HashSet::new();
        for (index, zone) in state.zones.iter().enumerate() {
            let path = format!("zones[{index}]");
            check_id(&zone.id, &format!("{path}.id"))?;
            if !zones.insert(zone.id.as_str()) {
                return Err(invalid(&format!("{path}.id"), "duplicate zone id"));
            }
            if let Some(ceiling) = zone.ceiling_y {
                check_coordinate(ceiling, &format!("{path}.ceiling_y"))?;
            }
            if let Some(distance) = zone.distance {
                check_distance(distance, &format!("{path}.distance"))?;
            }
        }

        let mut effects = HashSet::new();
        for (index, effect) in state.effects.iter().enumerate() {
            let path = format!("effects[{index}]");
            check_id(&effect.id, &format!("{path}.id"))?;
            if !effects.insert(effect.id.as_str()) {
                return Err(invalid(&format!("{path}.id"), "duplicate effect id"));
            }
            check_range(effect.gain, 0.0, 8.0, &format!("{path}.gain"))?;
            if let Some(cutoff) = effect.lowpass_hz {
                check_range(cutoff, 50.0, 20_000.0, &format!("{path}.lowpass_hz"))?;
            }
            if let Some(cutoff) = effect.highpass_hz {
                check_range(cutoff, 20.0, 20_000.0, &format!("{path}.highpass_hz"))?;
            }
            if let (Some(low), Some(high)) = (effect.lowpass_hz, effect.highpass_hz)
                && high >= low
            {
                return Err(invalid(
                    &format!("{path}.highpass_hz"),
                    "high-pass cutoff must be below the low-pass cutoff",
                ));
            }
            if !(1..=4).contains(&effect.stages) {
                return Err(invalid(&format!("{path}.stages"), "must be 1..=4"));
            }
        }

        let mut categories = HashSet::new();
        for (index, category) in state.categories.iter().enumerate() {
            let path = format!("categories[{index}]");
            if category.id.is_empty()
                || category.id.len() > 16
                || !category
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            {
                return Err(invalid(&format!("{path}.id"), "must match ^[a-z_]{1,16}$"));
            }
            if category.name.is_empty() || category.name.encode_utf16().count() > 16 {
                return Err(invalid(
                    &format!("{path}.name"),
                    "must have 1 to 16 UTF-16 units",
                ));
            }
            if category
                .description
                .as_ref()
                .is_some_and(|text| text.encode_utf16().count() > 32767)
            {
                return Err(invalid(
                    &format!("{path}.description"),
                    "must have at most 32767 UTF-16 units",
                ));
            }
            if !categories.insert(category.id.as_str()) {
                return Err(invalid(&format!("{path}.id"), "duplicate category id"));
            }
            let owner = if ctx.config_categories.contains(&category.id) {
                Some("config.toml".to_string())
            } else {
                self.documents
                    .iter()
                    .find(|(name, document)| {
                        name.as_str() != caller
                            && document
                                .state
                                .categories
                                .iter()
                                .any(|other| other.id == category.id)
                    })
                    .map(|(name, _)| name.clone())
            };
            if let Some(owner) = owner {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "category `{}` is already registered by {owner}",
                        category.id
                    ),
                )
                .with_details(json!({ "path": format!("{path}.id"), "owner": owner })));
            }
        }

        let mut players = HashSet::new();
        for (index, player) in state.players.iter().enumerate() {
            let path = format!("players[{index}]");
            if !players.insert(player.player) {
                return Err(invalid(
                    &format!("{path}.player"),
                    "duplicate player override",
                ));
            }
            if let Some(zone) = &player.zone
                && !zones.contains(zone.as_str())
            {
                return Err(invalid(&format!("{path}.zone"), "unknown zone"));
            }
            if let Some(locator) = &player.speak_from {
                check_locator(locator, &format!("{path}.speak_from"))?;
            }
            if let Some(locator) = &player.listen_at {
                check_locator(locator, &format!("{path}.listen_at"))?;
            }
            if let Some(multiplier) = player.distance_multiplier
                && !(multiplier.is_finite() && multiplier > 0.0 && multiplier <= 16.0)
            {
                return Err(invalid(
                    &format!("{path}.distance_multiplier"),
                    "must be in (0, 16]",
                ));
            }
        }

        let mut routes = HashSet::new();
        for (index, route) in state.routes.iter().enumerate() {
            let path = format!("routes[{index}]");
            check_id(&route.id, &format!("{path}.id"))?;
            if !routes.insert(route.id.as_str()) {
                return Err(invalid(&format!("{path}.id"), "duplicate route id"));
            }
            for (name, selector) in [("from", &route.from), ("to", &route.to)] {
                let mut terms = 0usize;
                check_selector(
                    selector,
                    &zones,
                    &format!("{path}.{name}"),
                    1,
                    &mut terms,
                    config.max_selector_terms as usize,
                )?;
            }
            match &route.render {
                api::Render::Locational {
                    anchor: Some(anchor),
                } => check_locator(anchor, &format!("{path}.render.anchor"))?,
                api::Render::Overhead { y, height } => {
                    if let Some(y) = y {
                        check_coordinate(*y, &format!("{path}.render.y"))?;
                    }
                    if let Some(height) = height {
                        check_range(*height, 0.0, 10_000.0, &format!("{path}.render.height"))?;
                    }
                }
                _ => {}
            }
            check_range(route.gain, 0.0, 4.0, &format!("{path}.gain"))?;
            if let Some(distance) = route.distance {
                check_distance(distance, &format!("{path}.distance"))?;
            }
            if let Some(effect) = &route.effect
                && !effects.contains(effect.as_str())
            {
                return Err(invalid(&format!("{path}.effect"), "unknown effect"));
            }
            if let Some(category) = &route.category {
                let known = categories.contains(category.as_str())
                    || ctx.config_categories.contains(category)
                    || self.documents.iter().any(|(name, document)| {
                        name.as_str() != caller
                            && document
                                .state
                                .categories
                                .iter()
                                .any(|other| &other.id == category)
                    });
                if !known {
                    return Err(invalid(&format!("{path}.category"), "unknown category"));
                }
            }
            if !(1..=32).contains(&route.hop) {
                return Err(invalid(&format!("{path}.hop"), "must be 1..=32"));
            }
            if route.include_group_audio && !config.allow_group_audio_routes {
                return Err(ApiError::new(
                    ErrorCode::Forbidden,
                    "include_group_audio requires api.allow_group_audio_routes = true",
                )
                .with_details(json!({ "path": format!("{path}.include_group_audio") })));
            }
        }
        Ok(())
    }
}

fn lease_ttl(requested: Option<u64>, previous: Option<Duration>, config: &ApiConfig) -> Duration {
    let millis = requested
        .or_else(|| previous.map(millis))
        .unwrap_or(config.default_ttl_ms)
        .clamp(API_MIN_TTL_MS, config.max_ttl_ms.max(API_MIN_TTL_MS));
    Duration::from_millis(millis)
}

fn apply_removals(state: &mut api::State, remove: &api::Removals) {
    state.zones.retain(|zone| !remove.zones.contains(&zone.id));
    state
        .players
        .retain(|player| !remove.players.contains(&player.player));
    state
        .routes
        .retain(|route| !remove.routes.contains(&route.id));
    state
        .effects
        .retain(|effect| !remove.effects.contains(&effect.id));
    state
        .categories
        .retain(|category| !remove.categories.contains(&category.id));
}

fn upsert_by<T>(list: &mut Vec<T>, items: Vec<T>, same: impl Fn(&T, &T) -> bool) {
    for item in items {
        match list.iter_mut().find(|existing| same(existing, &item)) {
            Some(existing) => *existing = item,
            None => list.push(item),
        }
    }
}

fn apply_upserts(state: &mut api::State, upsert: api::State) {
    upsert_by(&mut state.zones, upsert.zones, |a, b| a.id == b.id);
    upsert_by(&mut state.players, upsert.players, |a, b| {
        a.player == b.player
    });
    upsert_by(&mut state.routes, upsert.routes, |a, b| a.id == b.id);
    upsert_by(&mut state.effects, upsert.effects, |a, b| a.id == b.id);
    upsert_by(&mut state.categories, upsert.categories, |a, b| {
        a.id == b.id
    });
}

fn deadline(now: Instant, ttl: Duration) -> Instant {
    now.checked_add(ttl).unwrap_or(now)
}

fn no_state() -> ApiError {
    ApiError::new(
        ErrorCode::NoState,
        "no live state for this plugin; send a full `set`",
    )
}

fn invalid(path: &str, message: &str) -> ApiError {
    ApiError::new(ErrorCode::InvalidArgument, format!("{path}: {message}"))
        .with_details(json!({ "path": path }))
}

fn limit(name: &str, max: u32, requested: usize) -> ApiError {
    ApiError::new(
        ErrorCode::LimitExceeded,
        format!("{name}: {requested} > {max}"),
    )
    .with_details(json!({ "limit": name, "max": max, "requested": requested }))
}

fn check_count(name: &str, max: u32, count: usize) -> Result<(), ApiError> {
    if count > max as usize {
        return Err(limit(name, max, count));
    }
    Ok(())
}

/// Ids are 1-64 bytes of printable, non-space ASCII.
fn check_id(id: &str, path: &str) -> Result<(), ApiError> {
    if id.is_empty() || id.len() > MAX_ID_LENGTH || !id.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(invalid(
            path,
            "ids must be 1-64 printable ASCII characters without spaces",
        ));
    }
    Ok(())
}

fn check_range(value: f64, min: f64, max: f64, path: &str) -> Result<(), ApiError> {
    if !(value.is_finite() && value >= min && value <= max) {
        return Err(invalid(path, &format!("must be in [{min}, {max}]")));
    }
    Ok(())
}

fn check_distance(value: f64, path: &str) -> Result<(), ApiError> {
    if !(value.is_finite() && value > 0.0 && value <= MAX_DISTANCE) {
        return Err(invalid(path, "must be in (0, 1000000]"));
    }
    Ok(())
}

fn check_coordinate(value: f64, path: &str) -> Result<(), ApiError> {
    if !(value.is_finite() && value.abs() <= MAX_COORDINATE) {
        return Err(invalid(path, "must be a finite coordinate"));
    }
    Ok(())
}

fn check_locator(locator: &api::Locator, path: &str) -> Result<(), ApiError> {
    match locator {
        api::Locator::Fixed { world, pos } => {
            if world.is_empty() || world.len() > MAX_WORLD_LENGTH {
                return Err(invalid(
                    &format!("{path}.fixed.world"),
                    "world ids must have 1-256 bytes",
                ));
            }
            for value in pos {
                check_coordinate(*value, &format!("{path}.fixed.pos"))?;
            }
        }
        api::Locator::Follow { offset, .. } => {
            for value in offset {
                check_range(*value, -1000.0, 1000.0, &format!("{path}.follow.offset"))?;
            }
        }
    }
    Ok(())
}

fn check_selector(
    selector: &api::Selector,
    zones: &HashSet<&str>,
    path: &str,
    depth: usize,
    terms: &mut usize,
    max_terms: usize,
) -> Result<(), ApiError> {
    if depth > MAX_SELECTOR_DEPTH {
        return Err(invalid(path, "selectors may nest at most 4 levels"));
    }
    *terms = terms.saturating_add(match selector {
        api::Selector::Players(players) => players.len().max(1),
        _ => 1,
    });
    if *terms > max_terms {
        return Err(ApiError::new(
            ErrorCode::LimitExceeded,
            format!("{path}: more than {max_terms} selector terms"),
        )
        .with_details(json!({ "limit": "max_selector_terms", "max": max_terms, "path": path })));
    }
    match selector {
        api::Selector::Zone(zone) if !zones.contains(zone.as_str()) => {
            Err(invalid(&format!("{path}.zone"), "unknown zone"))
        }
        api::Selector::World(world) if world.is_empty() || world.len() > MAX_WORLD_LENGTH => Err(
            invalid(&format!("{path}.world"), "world ids must have 1-256 bytes"),
        ),
        api::Selector::Near { at, radius } => {
            check_locator(at, &format!("{path}.near.at"))?;
            check_distance(*radius, &format!("{path}.near.radius"))
        }
        api::Selector::AnyOf(list) | api::Selector::AllOf(list) => {
            if list.is_empty() {
                return Err(invalid(path, "combinators need at least one selector"));
            }
            for (index, inner) in list.iter().enumerate() {
                check_selector(
                    inner,
                    zones,
                    &format!("{path}[{index}]"),
                    depth + 1,
                    terms,
                    max_terms,
                )?;
            }
            Ok(())
        }
        api::Selector::Not(inner) => check_selector(
            inner,
            zones,
            &format!("{path}.not"),
            depth + 1,
            terms,
            max_terms,
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
