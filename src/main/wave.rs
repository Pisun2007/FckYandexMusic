use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::db::Database;
use crate::models::{
    artist_names_norm, canonical_pair_key, contains_cyrillic, dedup_rank,
    is_artist_blocked_for_wave, is_valid_wave_duration, is_wave_niche_or_regional_genre,
    is_wave_track_allowed_for_taste, normalize_text, Track,
};
use crate::MainWindow;

use super::state::{push_ui_event, AppState, PlaybackContext, UiEvent};

const WAVE_PREWARM_CATEGORIES: &[&str] = &[
    "for-me",
    "ru-top",
    "world-top",
    "gaming",
    "energetic",
    "happy",
    "calm",
    "weekly-new",
    "pop",
];

pub fn current_year_month_utc() -> (i32, u32) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + if mo <= 2 { 1 } else { 0 }) as i32, mo as u32)
}

pub fn current_year_utc() -> i32 {
    current_year_month_utc().0
}

pub fn weekly_new_min_year() -> i32 {
    let (y, m) = current_year_month_utc();
    if m <= 3 { y - 1 } else { y }
}

pub fn pick_next_from_wave(
    ctx_raw: &[String],
    wave_keys: &[String],
    tracks: &HashMap<String, Track>,
    current_key: Option<&str>,
    wave_played_keys: &HashSet<String>,
    wave_played_pairs: &HashSet<String>,
    use_wave_keys: bool,
) -> Option<String> {
    let list = if use_wave_keys {
        wave_keys
    } else {
        ctx_raw
    };
    if list.is_empty() {
        return None;
    }
    let cur_pair = current_key
        .and_then(|c| tracks.get(c))
        .map(|t| canonical_pair_key(&t.title, &t.artist));
    let is_distinct_valid = |k: &str| -> bool {
        if Some(k) == current_key {
            return false;
        }
        if let Some(t) = tracks.get(k) {
            if t.disliked {
                return false;
            }
            if let Some(ref cp) = cur_pair {
                if &canonical_pair_key(&t.title, &t.artist) == cp {
                    return false;
                }
            }
        }
        true
    };
    let is_pair_played = |k: &str| -> bool {
        tracks
            .get(k)
            .map(|t| wave_played_pairs.contains(&canonical_pair_key(&t.title, &t.artist)))
            .unwrap_or(false)
    };
    let start = current_key
        .and_then(|c| list.iter().position(|k| k == c))
        .map(|i| i + 1)
        .unwrap_or(0);
    let cur_idx_i32 = current_key
        .and_then(|c| list.iter().position(|k| k == c))
        .map(|i| i as i32)
        .unwrap_or(-1);
    let cur_pair_hash = cur_pair
        .as_deref()
        .map(crate::ffi::fnv1a_u64)
        .unwrap_or(0);
    let key_hashes: Vec<u64> = list.iter().map(|k| crate::ffi::fnv1a_u64(k)).collect();
    let mut pair_hashes = Vec::with_capacity(list.len());
    let mut disliked_flags = Vec::with_capacity(list.len());
    for k in list {
        if let Some(t) = tracks.get(k) {
            pair_hashes.push(crate::ffi::fnv1a_u64(&canonical_pair_key(&t.title, &t.artist)));
            disliked_flags.push(if t.disliked { 1 } else { 0 });
        } else {
            pair_hashes.push(0);
            disliked_flags.push(0);
        }
    }
    let pk_hashes: Vec<u64> = wave_played_keys.iter().map(|k| crate::ffi::fnv1a_u64(k)).collect();
    let pp_hashes: Vec<u64> = wave_played_pairs.iter().map(|p| crate::ffi::fnv1a_u64(p)).collect();
    if let Some(res) = crate::ffi::pick_next_from_wave_index(
        &key_hashes,
        &pair_hashes,
        &disliked_flags,
        cur_idx_i32,
        cur_pair_hash,
        &pk_hashes,
        &pp_hashes,
    ) {
        return res.and_then(|idx| list.get(idx).cloned());
    }
    for k in list.iter().skip(start) {
        if !is_distinct_valid(k) || wave_played_keys.contains(k) || is_pair_played(k) {
            continue;
        }
        return Some(k.clone());
    }
    for k in list.iter().take(start) {
        if !is_distinct_valid(k) || wave_played_keys.contains(k) || is_pair_played(k) {
            continue;
        }
        return Some(k.clone());
    }
    None
}

impl AppState {
    pub fn save_active_wave_cache(&mut self) {
        if self.active_wave_id == "forgotten"
            || self.active_wave_id.starts_with("track:")
            || self.wave_keys.is_empty()
        {
            return;
        }
        let mut capped_keys: Vec<String> = Vec::with_capacity(36);
        for k in &self.wave_keys {
            if self.current_key.as_deref() == Some(k.as_str()) && !self.wave_fetched_keys.contains(k) {
                continue;
            }
            capped_keys.push(k.clone());
            if capped_keys.len() >= 36 {
                break;
            }
        }
        if capped_keys.is_empty() {
            return;
        }
        self.db.save_wave_cat_cache(&self.active_wave_id, &capped_keys);
        let mut kept_fetched = HashSet::with_capacity(capped_keys.len());
        let mut kept_order = HashMap::with_capacity(capped_keys.len());
        for k in &capped_keys {
            if self.wave_fetched_keys.contains(k) {
                kept_fetched.insert(k.clone());
            }
            if let Some(&ord) = self.wave_fetched_order.get(k) {
                kept_order.insert(k.clone(), ord);
            }
        }
        self.wave_cat_cache.insert(
            self.active_wave_id.clone(),
            (capped_keys, kept_fetched, kept_order),
        );
    }

    pub fn restore_wave_cache(&mut self, cat_id: &str) -> bool {
        let Some((keys, fetched, order)) = self.wave_cat_cache.get(cat_id).cloned() else {
            return false;
        };
        if keys.is_empty() {
            return false;
        }
        self.wave_keys = keys;
        self.wave_fetched_keys = fetched;
        self.wave_fetched_order = order;
        true
    }

    pub fn mark_wave_played(&mut self, key: &str) {
        if self.wave_played_keys.len() > 2500 {
            self.wave_played_keys.clear();
            self.wave_played_pairs.clear();
            self.wave_seen_prev.clear();
        }
        self.wave_played_keys.insert(key.to_string());
        self.wave_seen_prev.insert(key.to_string());
        if let Some(t) = self.tracks.get(key) {
            self.wave_played_pairs
                .insert(canonical_pair_key(&t.title, &t.artist));
        }
        let sid = self.wave_session_id.clone();
        self.db.record_wave_shown(&sid, &[key.to_string()]);
    }

    pub fn primary_artist_norm(s: &str) -> String {
        let low = s.to_lowercase();
        let mut head = low.as_str();
        for sep in [",", " feat.", " feat ", " ft.", " ft ", " & ", " x "] {
            if let Some(pos) = head.find(sep) {
                head = &head[..pos];
            }
        }
        normalize_text(head.trim())
    }

    pub fn get_taste_profile(&self) -> Rc<crate::db::TasteProfile> {
        let now = Instant::now();
        if let Some((at, ref cached)) = *self.taste_cache.borrow() {
            if now.saturating_duration_since(at) < Duration::from_secs(30) {
                return Rc::clone(cached);
            }
        }
        let fresh = Rc::new(self.db.load_taste_profile());
        *self.taste_cache.borrow_mut() = Some((now, Rc::clone(&fresh)));
        fresh
    }

    pub fn invalidate_taste_cache(&self) {
        *self.taste_cache.borrow_mut() = None;
    }

    fn live_neg_semantic_seeds(&self, taste: &crate::db::TasteProfile) -> Vec<crate::db::SemanticSeed> {
        let mut out = Vec::new();
        for k in &self.wave_session_disliked_keys {
            if let Some(t) = self.tracks.get(k) {
                let vec = taste.track_semantic_vec(t);
                if !vec.is_empty() {
                    out.push(crate::db::SemanticSeed { weight: 6.0, vec });
                }
            }
        }
        out
    }

    pub fn remove_from_wave(
        &mut self,
        key: &str,
        disliked_artist: Option<&str>,
        disliked_neighbors: Option<&HashSet<String>>,
    ) {
        let cur = self.current_key.clone();
        let d_norms: HashSet<String> = disliked_artist
            .map(|a| artist_names_norm(a).into_iter().collect())
            .unwrap_or_default();
        self.wave_keys.retain(|k| {
            if k == key {
                return false;
            }
            if cur.as_deref() == Some(k.as_str()) {
                return true;
            }
            if !d_norms.is_empty() {
                if let Some(t) = self.tracks.get(k) {
                    if !t.liked
                        && artist_names_norm(&t.artist)
                            .iter()
                            .any(|n| d_norms.contains(n))
                    {
                        return false;
                    }
                }
            }
            if let Some(nbs) = disliked_neighbors {
                if nbs.contains(k) {
                    if let Some(t) = self.tracks.get(k) {
                        if !t.liked {
                            return false;
                        }
                    }
                }
            }
            true
        });
    }

    pub fn record_wave_session_like(&mut self, artist: &str, genre: &str) {
        if self.wave_session_artist_delta.len() > 500 {
            self.wave_session_artist_delta.clear();
        }
        if self.wave_session_genre_delta.len() > 200 {
            self.wave_session_genre_delta.clear();
        }
        for an in artist_names_norm(artist) {
            *self.wave_session_artist_delta.entry(an).or_insert(0.0) += 1.0;
        }
        let gn = normalize_text(genre);
        if !gn.is_empty() {
            *self.wave_session_genre_delta.entry(gn).or_insert(0.0) += 0.35;
        }
    }

    pub fn record_wave_session_dislike(&mut self, key: &str, artist: &str, _genre: &str) {
        if self.wave_session_disliked_keys.len() > 500 {
            self.wave_session_disliked_keys.clear();
        }
        if self.wave_session_artist_delta.len() > 500 {
            self.wave_session_artist_delta.clear();
        }
        self.wave_session_disliked_keys.insert(key.to_string());
        for an in artist_names_norm(artist) {
            *self.wave_session_artist_delta.entry(an).or_insert(0.0) -= 1.2;
        }
        self.rerank_upcoming_wave_queue();
    }

    pub fn rerank_upcoming_wave_queue(&mut self) {
        if self.active_wave_id == "forgotten" || self.wave_keys.len() <= 2 {
            return;
        }
        let cur = self.current_key.clone();
        let taste = self.get_taste_profile();
        let live_neg = self.live_neg_semantic_seeds(&taste);
        let is_for_me = self.active_wave_id == "for-me";
        let mut head = Vec::new();
        let mut upcoming: Vec<(f32, String)> = Vec::new();
        for (idx, k) in self.wave_keys.iter().enumerate() {
            if cur.as_deref() == Some(k.as_str()) || self.wave_played_keys.contains(k) {
                head.push(k.clone());
                continue;
            }
            let Some(t) = self.tracks.get(k) else { continue };
            let art_norms = artist_names_norm(&t.artist);
            let mut score = -(idx as f32) * 0.08;
            score += compute_taste_score(
                t,
                &art_norms,
                &taste,
                &self.wave_session_artist_delta,
                &self.wave_session_genre_delta,
                &live_neg,
                is_for_me,
            );
            upcoming.push((score, k.clone()));
        }
        upcoming.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        head.extend(upcoming.into_iter().map(|(_, k)| k));
        self.wave_keys = head;
        self.dirty.queue = true;
    }

    pub fn append_wave_candidates(&mut self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let taste = self.get_taste_profile();
        let live_neg = self.live_neg_semantic_seeds(&taste);
        let disliked_artists = self.db.disliked_artists();
        let blocked_artists = self.db.blocked_artists();
        let current_year = current_year_utc();
        let mut existing_keys: HashSet<String> = self.wave_keys.iter().cloned().collect();
        let mut existing_pairs: HashSet<String> = self
            .wave_keys
            .iter()
            .filter_map(|k| self.tracks.get(k))
            .map(|t| canonical_pair_key(&t.title, &t.artist))
            .collect();
        let mut scored_fresh: Vec<(f32, String)> = Vec::new();
        let effective_year = if self.active_wave_id == "weekly-new" {
            weekly_new_min_year()
        } else {
            current_year
        };
        let is_track_wave = self.active_wave_id.starts_with("track:");
        for (idx, k) in keys.into_iter().enumerate() {
            if existing_keys.contains(&k) || self.wave_played_keys.contains(&k) {
                continue;
            }
            let Some(t) = self.tracks.get(&k) else {
                continue;
            };
            if t.disliked
                || !is_wave_track_allowed_for_taste(t, &self.active_wave_id, effective_year)
                || (!t.liked && is_wave_niche_or_regional_genre(t, &taste.allowed_niche_genres))
            {
                continue;
            }
            let art_norms = artist_names_norm(&t.artist);
            if is_artist_blocked_for_wave(&t.artist, &blocked_artists) {
                continue;
            }
            if !t.liked && art_norms.iter().any(|a| disliked_artists.contains(a)) {
                continue;
            }
            if !t.liked && !t.artist_id.is_empty() && taste.hard_neg_artist_ids.contains(&t.artist_id) {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            if existing_pairs.contains(&pk) || self.wave_played_pairs.contains(&pk) {
                continue;
            }
            existing_keys.insert(k.clone());
            existing_pairs.insert(pk);
            let is_ru_wave = self.active_wave_id == "ru-top";
            let is_world_wave = self.active_wave_id == "world-top";
            let is_for_me = self.active_wave_id == "for-me";
            let mut score = if is_for_me {
                (18.0 - (idx as f32) * 0.4).max(0.0)
            } else if is_ru_wave {
                (10.0 - (idx as f32) * 0.16).max(0.0)
            } else {
                (5.0 - (idx as f32) * 0.08).max(0.0)
            };
            score += compute_taste_score(
                t,
                &art_norms,
                &taste,
                &self.wave_session_artist_delta,
                &self.wave_session_genre_delta,
                &live_neg,
                is_for_me,
            );
            if is_ru_wave && (contains_cyrillic(&t.title) || contains_cyrillic(&t.artist)) {
                score += 1.0;
            } else if is_world_wave && !contains_cyrillic(&t.title) && !contains_cyrillic(&t.artist) {
                score += 1.0;
            }
            if self.active_wave_id == "weekly-new" && t.release_year >= current_year {
                score += 1.5;
            }
            scored_fresh.push((score, k));
        }
        scored_fresh.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let fresh: Vec<String> = scored_fresh.into_iter().map(|(_, k)| k).collect();
        let artist_gap: usize = if is_track_wave { 3 } else { 8 };
        let mut deferred: Vec<String> = Vec::new();
        let mut tail_artists: std::collections::VecDeque<String> = self
            .wave_keys
            .iter()
            .rev()
            .take(artist_gap)
            .rev()
            .map(|pk| {
                self.tracks
                    .get(pk)
                    .map(|pt| Self::primary_artist_norm(&pt.artist))
                    .unwrap_or_default()
            })
            .collect();
        for k in fresh {
            let a_norm = self
                .tracks
                .get(&k)
                .map(|t| Self::primary_artist_norm(&t.artist))
                .unwrap_or_default();
            let recent_clash = !a_norm.is_empty() && tail_artists.iter().any(|pa| pa == &a_norm);
            if recent_clash {
                deferred.push(k);
            } else {
                if tail_artists.len() >= artist_gap {
                    tail_artists.pop_front();
                }
                tail_artists.push_back(a_norm);
                self.wave_keys.push(k);
            }
        }
        append_spaced_deferred(&mut self.wave_keys, deferred, &self.tracks, artist_gap);
    }

    pub fn rebuild_wave_ranking(&mut self) {
        let taste = self.get_taste_profile();
        let live_neg = self.live_neg_semantic_seeds(&taste);
        let disliked_artists = self.db.disliked_artists();
        let blocked_artists = self.db.blocked_artists();
        if self.active_wave_id != "forgotten" && self.wave_fetched_keys.is_empty() {
            self.wave_keys.clear();
            return;
        }
        let current_year = current_year_utc();
        let (cooldown_keys, cooldown_pairs) = self.db.recent_cooldown_tracks(24 * 3600, 600, 8 * 3600, 400);
        let recent_ts = self.db.recent_wave_shown_timestamps(8 * 3600);
        let last_track_key = self.db.get_setting("last_track_key");
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let forgotten_order: HashMap<String, usize> = if self.active_wave_id == "forgotten" {
            self.db
                .forgotten_liked_keys()
                .into_iter()
                .enumerate()
                .map(|(i, k)| (k, i))
                .collect()
        } else {
            HashMap::new()
        };

        let effective_year = if self.active_wave_id == "weekly-new" {
            weekly_new_min_year()
        } else {
            current_year
        };
        let is_track_wave = self.active_wave_id.starts_with("track:");
        let mut best_all: HashMap<String, &Track> = HashMap::new();
        for t in self.tracks.values() {
            if t.source != "yandex" && t.source != "local" {
                continue;
            }
            if self.active_wave_id != "forgotten" && !self.wave_fetched_keys.contains(&t.key) {
                continue;
            }
            if t.disliked {
                continue;
            }
            if !is_wave_track_allowed_for_taste(t, &self.active_wave_id, effective_year) {
                continue;
            }
            if !t.liked
                && self.active_wave_id != "forgotten"
                && is_wave_niche_or_regional_genre(t, &taste.allowed_niche_genres)
            {
                continue;
            }
            let art_norms = artist_names_norm(&t.artist);
            if is_artist_blocked_for_wave(&t.artist, &blocked_artists) {
                continue;
            }
            if !t.liked && art_norms.iter().any(|a| disliked_artists.contains(a)) {
                continue;
            }
            if !t.liked && !t.artist_id.is_empty() && taste.hard_neg_artist_ids.contains(&t.artist_id) {
                continue;
            }
            if self.active_wave_id == "forgotten" && !t.liked {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            match best_all.get(&pk) {
                Some(existing) if dedup_rank(existing) >= dedup_rank(t) => {}
                _ => {
                    best_all.insert(pk, t);
                }
            }
        }

        let pool = best_all;

        let seed = self.wave_session_seed;
        let is_ru_wave = self.active_wave_id == "ru-top";
        let is_world_wave = self.active_wave_id == "world-top";
        let is_for_me = self.active_wave_id == "for-me";
        let is_weekly = self.active_wave_id == "weekly-new";
        let is_forgotten = self.active_wave_id == "forgotten";
        let mut ranked: Vec<(f32, String)> = pool
            .into_values()
            .map(|t| {
                let pk = canonical_pair_key(&t.title, &t.artist);
                let mut h = seed ^ 0x9E37_79B9_7F4A_7C15;
                for b in t.key.bytes() {
                    h = h.wrapping_mul(6364136223846793005).wrapping_add(b as u64);
                }
                let jitter = ((h >> 40) as f32) / ((1u64 << 24) as f32);
                if is_forgotten {
                    let rank = forgotten_order.get(&t.key).copied().unwrap_or(9999);
                    let score = 10000.0 - (rank as f32) + jitter * 0.4;
                    return (score, t.key.clone());
                }
                let mut score = (dedup_rank(t) as f32) * 0.001;
                if is_track_wave {
                    if let Some(&pos) = self.wave_fetched_order.get(&t.key) {
                        score += (30.0 - (pos as f32) * 0.8).max(0.0);
                    }
                    let art_norms = artist_names_norm(&t.artist);
                    score += compute_taste_score(
                        t,
                        &art_norms,
                        &taste,
                        &self.wave_session_artist_delta,
                        &self.wave_session_genre_delta,
                        &live_neg,
                        false,
                    ) * 0.45;
                    score += jitter * 0.7;
                    return (score, t.key.clone());
                }
                if let Some(&pos) = self.wave_fetched_order.get(&t.key) {
                    if is_for_me {
                        score += (18.0 - (pos as f32) * 0.35).max(0.0);
                    } else if is_ru_wave {
                        score += (12.0 - (pos as f32) * 0.16).max(0.0);
                    } else if is_world_wave {
                        score += (8.0 - (pos as f32) * 0.10).max(0.0);
                    } else {
                        score += (6.0 - (pos as f32) * 0.08).max(0.0);
                    }
                }
                let art_norms = artist_names_norm(&t.artist);
                score += compute_taste_score(
                    t,
                    &art_norms,
                    &taste,
                    &self.wave_session_artist_delta,
                    &self.wave_session_genre_delta,
                    &live_neg,
                    is_for_me,
                );
                if t.liked {
                    score += if is_for_me { 2.0 } else { 0.8 };
                }
                if is_weekly && t.release_year >= current_year {
                    score += 1.5;
                }
                let has_cyr = contains_cyrillic(&t.title) || contains_cyrillic(&t.artist);
                if is_ru_wave && has_cyr {
                    score += 1.0;
                }
                if is_world_wave && !has_cyr {
                    score += 1.5;
                }
                let is_recent = self.wave_seen_prev.contains(&t.key)
                    || cooldown_keys.contains(&t.key)
                    || cooldown_pairs.contains(&pk)
                    || recent_ts.contains_key(&t.key);
                if last_track_key.as_deref() == Some(t.key.as_str()) {
                    score -= 2000.0;
                } else if is_recent {
                    let age_secs = recent_ts
                        .get(&t.key)
                        .map(|ts| (now_ts - *ts).clamp(0, 8 * 3600))
                        .unwrap_or(0);
                    let recency = 1.0 - (age_secs as f32 / (8.0 * 3600.0));
                    score -= 1000.0 + recency * 500.0;
                }
                let jitter_scale = if is_ru_wave {
                    1.8
                } else if is_for_me {
                    2.0
                } else {
                    2.5
                };
                score += jitter * jitter_scale;
                (score, t.key.clone())
            })
            .collect();

        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        let artist_gap: usize = if is_track_wave { 3 } else { 8 };
        let mut spaced: Vec<String> = Vec::with_capacity(ranked.len());
        let mut tail_artists: std::collections::VecDeque<String> =
            std::collections::VecDeque::with_capacity(artist_gap);
        let mut deferred: Vec<String> = Vec::new();
        for (_, k) in ranked {
            let a_norm = self
                .tracks
                .get(&k)
                .map(|t| Self::primary_artist_norm(&t.artist))
                .unwrap_or_default();
            let recent_clash = !a_norm.is_empty() && tail_artists.iter().any(|pa| pa == &a_norm);
            if recent_clash {
                deferred.push(k);
            } else {
                if tail_artists.len() >= artist_gap {
                    tail_artists.pop_front();
                }
                tail_artists.push_back(a_norm);
                spaced.push(k);
            }
        }
        append_spaced_deferred(&mut spaced, deferred, &self.tracks, artist_gap);
        if self.playback_ctx == PlaybackContext::Wave {
            if let Some(ck) = self.current_key.clone() {
                let valid = self
                    .tracks
                    .get(&ck)
                    .map(|t| !t.disliked && is_valid_wave_duration(t.duration_secs))
                    .unwrap_or(false);
                if valid && !spaced.iter().any(|k| k == &ck) {
                    spaced.insert(0, ck);
                }
            }
        }
        self.wave_keys = spaced;
    }

    pub fn active_playlist_keys(&self) -> Vec<String> {
        match self.playback_ctx {
            PlaybackContext::Wave => self.wave_keys.clone(),
            PlaybackContext::Saved => self
                .sorted_liked_tracks()
                .into_iter()
                .map(|t| t.key.clone())
                .collect(),
            PlaybackContext::HistoryListened => {
                if !self.history_playlist_keys.is_empty() {
                    self.history_playlist_keys.clone()
                } else {
                    self.db.recent_listened_keys(100)
                }
            }
            PlaybackContext::HistorySearch => {
                if !self.history_playlist_keys.is_empty() {
                    self.history_playlist_keys.clone()
                } else {
                    self.db.recent_search_played_keys(100)
                }
            }
            PlaybackContext::Search => self.search_result_keys.clone(),
            PlaybackContext::Artist => self.artist_page.top_tracks.iter().map(|t| t.key.clone()).collect(),
            PlaybackContext::Album => self.album_page.tracks.iter().map(|t| t.key.clone()).collect(),
            PlaybackContext::Local => {
                let mut loc: Vec<&Track> = self
                    .tracks
                    .values()
                    .filter(|t| t.local_path.is_some())
                    .collect();
                loc.sort_by(|a, b| a.title.cmp(&b.title));
                loc.into_iter().map(|t| t.key.clone()).collect()
            }
        }
    }

    pub fn remaining_wave_tracks(&self) -> usize {
        if self.wave_keys.is_empty() {
            return 0;
        }
        let Some(pos) = self
            .current_key
            .as_deref()
            .and_then(|c| self.wave_keys.iter().position(|k| k == c))
        else {
            return 0;
        };
        self.wave_keys.len().saturating_sub(pos + 1)
    }

    pub fn unplayed_wave_tracks(&self) -> usize {
        self.wave_keys
            .iter()
            .filter(|k| {
                if self.wave_played_keys.contains(*k) {
                    return false;
                }
                if let Some(t) = self.tracks.get(*k) {
                    if t.disliked {
                        return false;
                    }
                    if self
                        .wave_played_pairs
                        .contains(&canonical_pair_key(&t.title, &t.artist))
                    {
                        return false;
                    }
                }
                true
            })
            .count()
    }

    pub fn is_history_locked_ctx(&self) -> bool {
        matches!(
            self.playback_ctx,
            PlaybackContext::HistorySearch | PlaybackContext::HistoryListened
        )
    }

    pub fn next_track_key(&self) -> Option<String> {
        let ctx_raw = self.active_playlist_keys();
        let is_wave = self.uses_wave_queue(ctx_raw.len());
        let cur = self.current_key.as_deref();
        if is_wave {
            return pick_next_from_wave(
                &ctx_raw,
                &self.wave_keys,
                &self.tracks,
                cur,
                &self.wave_played_keys,
                &self.wave_played_pairs,
                true,
            );
        }
        let list = ctx_raw;
        if list.is_empty() {
            return None;
        }
        if self.is_history_locked_ctx() && list.len() == 1 {
            return Some(list[0].clone());
        }
        if self.is_shuffle && list.len() > 1 {
            let cur_idx = cur
                .and_then(|c| list.iter().position(|k| k == c))
                .unwrap_or(0);
            let mut h = self
                .wave_session_seed
                .wrapping_add(cur_idx as u64)
                .wrapping_add(self.wave_played_keys.len() as u64)
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            for _ in 0..list.len() * 2 {
                let offset = 1 + ((h >> 33) as usize % (list.len() - 1));
                let idx = (cur_idx + offset) % list.len();
                let cand = &list[idx];
                if Some(cand.as_str()) != cur && !self.wave_played_keys.contains(cand) {
                    return Some(cand.clone());
                }
                h = h.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            }
            list.iter()
                .skip(cur_idx + 1)
                .chain(list.iter().take(cur_idx))
                .find(|k| Some(k.as_str()) != cur)
                .cloned()
        } else if let Some(idx) = cur.and_then(|c| list.iter().position(|k| k == c)) {
            if list.len() <= 1 {
                return None;
            }
            let cand = &list[(idx + 1) % list.len()];
            if Some(cand.as_str()) != cur {
                Some(cand.clone())
            } else {
                list.iter().find(|k| Some(k.as_str()) != cur).cloned()
            }
        } else {
            list.iter().find(|k| Some(k.as_str()) != cur).cloned()
        }
    }

    pub fn prev_track_key(&self) -> Option<String> {
        let list = {
            let ctx = self.active_playlist_keys();
            if self.uses_wave_queue(ctx.len()) {
                self.wave_keys.clone()
            } else {
                ctx
            }
        };
        if list.is_empty() {
            return None;
        }
        let cur = self.current_key.as_deref();
        if let Some(idx) = cur.and_then(|c| list.iter().position(|k| k == c)) {
            Some(list[(idx + list.len() - 1) % list.len()].clone())
        } else {
            Some(list[0].clone())
        }
    }

    pub fn sorted_liked_tracks(&self) -> Vec<&Track> {
        let on_saved = self.active_page == 3;
        let mut liked: Vec<&Track> = self
            .tracks
            .values()
            .filter(|t| (t.liked && !t.disliked) || (on_saved && self.saved_session_pinned.contains_key(&t.key)))
            .collect();
        liked.sort_by(|a, b| {
            let (ora, oa, ta) = self
                .like_order
                .get(&a.key)
                .or_else(|| self.saved_session_pinned.get(&a.key))
                .copied()
                .unwrap_or((0, 0, 0));
            let (orb, ob, tb) = self
                .like_order
                .get(&b.key)
                .or_else(|| self.saved_session_pinned.get(&b.key))
                .copied()
                .unwrap_or((0, 0, 0));
            match ora.cmp(&orb) {
                std::cmp::Ordering::Equal => {
                    if ora == 0 {
                        (tb, ob).cmp(&(ta, oa)).then_with(|| a.title.cmp(&b.title))
                    } else {
                        (oa == 0, oa, ta)
                            .cmp(&(ob == 0, ob, tb))
                            .then_with(|| a.title.cmp(&b.title))
                    }
                }
                ord => ord,
            }
        });
        liked
    }
}

fn compute_taste_score(
    t: &Track,
    art_norms: &[String],
    taste: &crate::db::TasteProfile,
    session_art: &HashMap<String, f32>,
    session_genre: &HashMap<String, f32>,
    live_neg: &[crate::db::SemanticSeed],
    is_for_me: bool,
) -> f32 {
    let ts_opt = taste.track_scores.get(&t.key).copied();
    let best_aw = art_norms
        .iter()
        .map(|an| {
            taste.artist_scores.get(an).copied().unwrap_or(0.0)
                + session_art.get(an).copied().unwrap_or(0.0)
        })
        .reduce(f32::max);
    let gn = normalize_text(&t.genre);
    let has_gn = !gn.is_empty();
    let gw = if has_gn {
        taste.genre_scores.get(&gn).copied().unwrap_or(0.0)
            + session_genre.get(&gn).copied().unwrap_or(0.0)
    } else {
        0.0
    };
    let pos_sim = taste.pos_similar_boost.get(&t.key).copied().unwrap_or(0.0);
    let neg_sim = taste.neg_similar_penalty.get(&t.key).copied().unwrap_or(0.0);
    let pos_aff = if !t.artist_id.is_empty() {
        taste.pos_artist_affinity.get(&t.artist_id).copied().unwrap_or(0.0)
    } else {
        0.0
    };
    let neg_aff = if !t.artist_id.is_empty() {
        taste.neg_artist_affinity.get(&t.artist_id).copied().unwrap_or(0.0)
    } else {
        0.0
    };
    let (search_art, search_title) = if !taste.search_tokens.is_empty() {
        let hay_t = normalize_text(&t.title);
        let hay_a = normalize_text(&t.artist);
        let ma = taste.search_tokens.contains(&hay_a)
            || art_norms.iter().any(|a| taste.search_tokens.contains(a));
        let mt = !ma && taste.search_tokens.contains(&hay_t);
        (ma, mt)
    } else {
        (false, false)
    };
    let (sem_pos, sem_neg) = taste.semantic_scores(t, live_neg);
    let ffi_inp = crate::ffi::BloodTasteScoreInput {
        track_score: ts_opt.unwrap_or(0.0),
        has_track_score: if ts_opt.is_some() { 1 } else { 0 },
        liked: if t.liked { 1 } else { 0 },
        is_for_me: if is_for_me { 1 } else { 0 },
        pad0: 0,
        artist_score: best_aw.unwrap_or(0.0),
        has_artist_score: if best_aw.is_some() { 1 } else { 0 },
        has_genre_score: if has_gn { 1 } else { 0 },
        search_match_artist: if search_art { 1 } else { 0 },
        search_match_title: if search_title { 1 } else { 0 },
        genre_score: gw,
        pos_sim_boost: pos_sim,
        neg_sim_penalty: neg_sim,
        pos_artist_affinity: pos_aff,
        neg_artist_affinity: neg_aff,
        sem_pos,
        sem_neg,
    };
    if let Some(v) = crate::ffi::compute_taste_score(&ffi_inp) {
        return v;
    }
    let mut score = 0.0_f32;
    if let Some(ts) = ts_opt {
        score += ts.clamp(-6.0, 4.0) * if is_for_me { 2.5 } else { 1.1 };
    }
    if let Some(aw) = best_aw {
        let (lo, hi, scale) = if is_for_me {
            (-18.0, 20.0, 3.0)
        } else {
            (-10.0, 10.0, 1.5)
        };
        score += (aw * scale).clamp(lo, hi);
    }
    if has_gn {
        let (lo, hi, scale) = if is_for_me {
            (-8.0, 10.0, 2.0)
        } else {
            (-4.5, 4.5, 1.1)
        };
        score += (gw * scale).clamp(lo, hi);
    }
    score += pos_sim;
    if !t.liked {
        score += neg_sim;
    }
    score += pos_aff * if is_for_me { 0.85 } else { 0.45 };
    if !t.liked {
        score -= neg_aff * 0.9;
    }
    if search_art {
        score += if is_for_me { 3.5 } else { 1.8 };
    } else if search_title {
        score += 1.5;
    }
    score += sem_pos * if is_for_me { 1.3 } else { 0.85 };
    if !t.liked {
        score += sem_neg * if is_for_me { 1.2 } else { 1.0 };
    }
    score
}

fn append_spaced_deferred(
    target: &mut Vec<String>,
    deferred: Vec<String>,
    tracks: &HashMap<String, Track>,
    artist_gap: usize,
) {
    if deferred.is_empty() {
        return;
    }
    let tail_hashes: Vec<u64> = target
        .iter()
        .rev()
        .take(artist_gap)
        .rev()
        .map(|pk| {
            tracks
                .get(pk)
                .map(|pt| AppState::primary_artist_norm(&pt.artist))
                .filter(|s| !s.is_empty())
                .map(|s| crate::ffi::fnv1a_u64(&s))
                .unwrap_or(0)
        })
        .collect();
    let def_hashes: Vec<u64> = deferred
        .iter()
        .map(|k| {
            tracks
                .get(k)
                .map(|t| AppState::primary_artist_norm(&t.artist))
                .filter(|s| !s.is_empty())
                .map(|s| crate::ffi::fnv1a_u64(&s))
                .unwrap_or(0)
        })
        .collect();
    if let Some(order) = crate::ffi::append_spaced_deferred(&tail_hashes, &def_hashes, artist_gap) {
        let mut slots: Vec<Option<String>> = deferred.into_iter().map(Some).collect();
        for idx in order {
            if let Some(slot) = slots.get_mut(idx) {
                if let Some(k) = slot.take() {
                    target.push(k);
                }
            }
        }
        return;
    }
    let mut items: Vec<(String, String)> = deferred
        .into_iter()
        .map(|k| {
            let a = tracks
                .get(&k)
                .map(|t| AppState::primary_artist_norm(&t.artist))
                .unwrap_or_default();
            (k, a)
        })
        .collect();
    let mut tail_norms: std::collections::VecDeque<String> = target
        .iter()
        .rev()
        .take(artist_gap)
        .rev()
        .map(|pk| {
            tracks
                .get(pk)
                .map(|pt| AppState::primary_artist_norm(&pt.artist))
                .unwrap_or_default()
        })
        .collect();
    while !items.is_empty() {
        let mut best_idx = 0usize;
        let mut best_dist = 0usize;
        for (idx, (_, a_norm)) in items.iter().enumerate() {
            let dist = if a_norm.is_empty() {
                artist_gap + 1
            } else {
                tail_norms
                    .iter()
                    .rev()
                    .position(|pa| pa == a_norm)
                    .unwrap_or(artist_gap + 1)
            };
            if dist > best_dist {
                best_dist = dist;
                best_idx = idx;
                if dist > artist_gap {
                    break;
                }
            }
        }
        let (k, a_norm) = items.remove(best_idx);
        if artist_gap > 0 {
            if tail_norms.len() >= artist_gap {
                tail_norms.pop_front();
            }
            tail_norms.push_back(a_norm);
        }
        target.push(k);
    }
}

pub fn trigger_wave_fetch(st: &Rc<RefCell<AppState>>, ui: &MainWindow, play_on_ready: bool, is_refill: bool) {
    let payload = {
        let mut s = st.borrow_mut();
        if is_refill && s.wave_loading {
            s.wave_pending_refill = true;
            return;
        }
        if s.active_wave_id == "forgotten" {
            s.wave_loading = false;
            s.wave_pending_refill = false;
            s.rebuild_wave_ranking();
            s.dirty.queue = true;
            s.refresh_ui(ui);
            s.dirty.clear();
            return;
        }
        let req_gen = s.wave_gen.fetch_add(1, Ordering::SeqCst) + 1;
        s.wave_loading = true;
        s.wave_pending_refill = false;
        s.wave_play_on_ready = play_on_ready;
        s.wave_refill_mode = is_refill;
        if !is_refill {
            if let Some(h) = s.active_wave_abort.take() {
                h.abort();
            }
            s.wave_topup_attempts = 0;
            s.sources.reset_wave_session(&s.active_wave_id);
        }
        let (seed_artist_id, seed_artist_name) = s
            .active_wave_id
            .strip_prefix("track:")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|tid| {
                let yk = format!("yandex:{}", tid);
                s.tracks
                    .get(&yk)
                    .or_else(|| s.tracks.values().find(|t| t.source == "yandex" && t.source_id == tid))
                    .map(|t| (Some(t.artist_id.clone()), Some(t.artist.clone())))
            })
            .unwrap_or((None, None));
        let la_ids = s.db.top_liked_artist_ids(12);
        let taste = s.get_taste_profile();
        let seed_tracks: Vec<(String, String)> = taste
            .top_seed_track_ids
            .iter()
            .map(|(tk, sid, _, _)| (tk.clone(), sid.clone()))
            .collect();
        let neg_seed_tracks = taste.neg_seed_track_ids.clone();
        let cached_similar_seeds = taste.cached_similar_seeds.clone();
        let cached_artist_seeds = taste.cached_artist_seeds.clone();
        let pos_similar_boost = taste.pos_similar_boost.clone();
        let neg_similar_keys = taste.neg_similar_keys.clone();
        let pos_artist_affinity = taste.pos_artist_affinity.clone();
        let neg_artist_affinity = taste.neg_artist_affinity.clone();
        let hard_neg_artist_ids = taste.hard_neg_artist_ids.clone();
        let preferred_genres = taste.top_genres.clone();
        let allowed_niche_genres = taste.allowed_niche_genres.clone();
        let search_tokens = taste.search_tokens.clone();
        let user_median_listeners = taste.user_median_listeners;
        let top_pos_artist_ids = taste.top_pos_artist_ids.clone();
        let neg_artist_ids_to_enrich = taste.neg_artist_ids_to_enrich.clone();
        let lg = s.db.top_liked_genres(4);
        let current_year = if s.active_wave_id == "weekly-new" {
            weekly_new_min_year()
        } else {
            current_year_utc()
        };
        let blocked = s.db.blocked_artists();
        let disliked_artists = s.db.disliked_artists();
        let (cd_keys, cd_pairs) = s.db.recent_cooldown_tracks(24 * 3600, 600, 8 * 3600, 400);
        let mut session_exclude_keys = s.wave_played_keys.clone();
        session_exclude_keys.extend(s.wave_keys.iter().cloned());
        if let Some(ref ck) = s.current_key {
            session_exclude_keys.insert(ck.clone());
        }
        let mut session_exclude_pairs = s.wave_played_pairs.clone();
        if let Some(cur) = s.current_track() {
            session_exclude_pairs.insert(canonical_pair_key(&cur.title, &cur.artist));
        }
        let mut exclude_keys = session_exclude_keys.clone();
        exclude_keys.extend(s.wave_seen_prev.iter().cloned());
        exclude_keys.extend(cd_keys);
        let mut exclude_pairs = session_exclude_pairs.clone();
        exclude_pairs.extend(cd_pairs);
        let mut recent_queue_ids: Vec<String> = Vec::new();
        if is_refill {
            if let Some(cur) = s.current_track() {
                if !cur.source_id.is_empty() && cur.source == "yandex" {
                    recent_queue_ids.push(cur.source_id.clone());
                }
            }
            for k in s.wave_keys.iter().rev().take(8) {
                if let Some(t) = s.tracks.get(k) {
                    if t.source == "yandex" && !t.source_id.is_empty() && !recent_queue_ids.contains(&t.source_id) {
                        recent_queue_ids.push(t.source_id.clone());
                    }
                }
            }
        }
        let db_path = s.db.path().to_path_buf();
        (
            req_gen,
            s.active_wave_id.clone(),
            "Все жанры".to_string(),
            s.wave_page,
            s.wave_session_seed,
            seed_artist_id,
            seed_artist_name,
            la_ids,
            seed_tracks,
            neg_seed_tracks,
            cached_similar_seeds,
            cached_artist_seeds,
            pos_similar_boost,
            neg_similar_keys,
            pos_artist_affinity,
            neg_artist_affinity,
            hard_neg_artist_ids,
            lg,
            preferred_genres,
            allowed_niche_genres,
            search_tokens,
            user_median_listeners,
            top_pos_artist_ids,
            neg_artist_ids_to_enrich,
            current_year,
            blocked,
            disliked_artists,
            exclude_keys,
            exclude_pairs,
            session_exclude_keys,
            session_exclude_pairs,
            recent_queue_ids,
            is_refill,
            s.sources.clone(),
            db_path,
            Arc::clone(&s.rt),
        )
    };
    {
        let mut s = st.borrow_mut();
        s.dirty.queue = true;
        s.dirty.current = true;
    }
    st.borrow().refresh_ui(ui);
    st.borrow_mut().dirty.clear();

    let (
        req_gen,
        cat_id,
        genre,
        page,
        seed,
        seed_artist_id,
        seed_artist_name,
        liked_artist_ids,
        seed_tracks,
        neg_seed_tracks,
        cached_similar_seeds,
        cached_artist_seeds,
        pos_similar_boost,
        neg_similar_keys,
        pos_artist_affinity,
        neg_artist_affinity,
        hard_neg_artist_ids,
        liked_genres,
        preferred_genres,
        allowed_niche_genres,
        search_tokens,
        user_median_listeners,
        top_pos_artist_ids,
        neg_artist_ids_to_enrich,
        current_year,
        blocked_artists,
        disliked_artists,
        exclude_keys,
        exclude_pairs,
        session_exclude_keys,
        session_exclude_pairs,
        recent_queue_ids,
        is_refill,
        client,
        db_path,
        rt,
    ) = payload;

    let handle = rt.spawn(async move {
        let (res, edges) = match tokio::time::timeout(
            Duration::from_secs(12),
            client.fetch_wave_category(
                &cat_id,
                &genre,
                page,
                seed,
                seed_artist_id.as_deref(),
                seed_artist_name.as_deref(),
                &liked_artist_ids,
                &seed_tracks,
                &neg_seed_tracks,
                &cached_similar_seeds,
                &cached_artist_seeds,
                &pos_similar_boost,
                &neg_similar_keys,
                &pos_artist_affinity,
                &neg_artist_affinity,
                &hard_neg_artist_ids,
                &liked_genres,
                &preferred_genres,
                &allowed_niche_genres,
                &search_tokens,
                user_median_listeners,
                &top_pos_artist_ids,
                &neg_artist_ids_to_enrich,
                current_year,
                &blocked_artists,
                &disliked_artists,
                &exclude_keys,
                &exclude_pairs,
                &session_exclude_keys,
                &session_exclude_pairs,
                &recent_queue_ids,
                is_refill,
                false,
            ),
        )
        .await
        {
            Ok(Ok(fetched)) => {
                let to_db = fetched.tracks.clone();
                let edges_db = fetched.similar_edges.clone();
                let aedges_db = fetched.similar_artist_edges.clone();
                let ameta_db = fetched.artist_meta.clone();
                let p = db_path;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(bg_db) = Database::open_bg(&p) {
                        let _ = bg_db.upsert_tracks_batch(&to_db);
                        bg_db.save_similar_edges_batch(&edges_db);
                        bg_db.save_artist_similar_edges_batch(&aedges_db);
                        bg_db.save_artist_meta_batch(&ameta_db);
                    }
                })
                .await;
                (Ok(fetched.tracks), fetched.similar_edges)
            }
            Ok(Err(e)) => (Err(e), Vec::new()),
            Err(_) => (Err("Таймаут загрузки волны (12 с)".to_string()), Vec::new()),
        };
        push_ui_event(UiEvent::WaveResult {
            req_gen,
            cat_id,
            res,
            edges,
        });
    });
    if !is_refill {
        st.borrow_mut().active_wave_abort = Some(handle.abort_handle());
    }
}

pub fn maybe_prewarm_wave_category(st: &Rc<RefCell<AppState>>) {
    let payload = {
        let mut s = st.borrow_mut();
        if s.window_hidden
            || s.window_minimized
            || !s.window_focused
            || s.is_buffering
            || s.wave_loading
            || s.wave_prewarm_inflight
            || !s.sources.has_token()
            || s.wave_prewarm_idx >= WAVE_PREWARM_CATEGORIES.len()
        {
            return;
        }
        if let Some(last) = s.wave_prewarm_last {
            if last.elapsed() < Duration::from_secs(20) {
                return;
            }
        }
        let mut chosen: Option<String> = None;
        while s.wave_prewarm_idx < WAVE_PREWARM_CATEGORIES.len() {
            let cid = WAVE_PREWARM_CATEGORIES[s.wave_prewarm_idx];
            s.wave_prewarm_idx += 1;
            let cached_len = s
                .wave_cat_cache
                .get(cid)
                .map(|(keys, _, _)| keys.len())
                .unwrap_or(0);
            if cid != s.active_wave_id && cached_len < 18 {
                chosen = Some(cid.to_string());
                break;
            }
        }
        let Some(cat_id) = chosen else {
            return;
        };
        let Some(permit) = s.sources.try_acquire_bg_wave() else {
            s.wave_prewarm_idx = s.wave_prewarm_idx.saturating_sub(1);
            return;
        };
        s.wave_prewarm_last = Some(Instant::now());
        s.wave_prewarm_inflight = true;
        let la_ids = s.db.top_liked_artist_ids(12);
        let taste = s.get_taste_profile();
        let seed_tracks: Vec<(String, String)> = taste
            .top_seed_track_ids
            .iter()
            .map(|(tk, sid, _, _)| (tk.clone(), sid.clone()))
            .collect();
        let neg_seed_tracks = taste.neg_seed_track_ids.clone();
        let cached_similar_seeds = taste.cached_similar_seeds.clone();
        let cached_artist_seeds = taste.cached_artist_seeds.clone();
        let pos_similar_boost = taste.pos_similar_boost.clone();
        let neg_similar_keys = taste.neg_similar_keys.clone();
        let pos_artist_affinity = taste.pos_artist_affinity.clone();
        let neg_artist_affinity = taste.neg_artist_affinity.clone();
        let hard_neg_artist_ids = taste.hard_neg_artist_ids.clone();
        let preferred_genres = taste.top_genres.clone();
        let allowed_niche_genres = taste.allowed_niche_genres.clone();
        let search_tokens = taste.search_tokens.clone();
        let user_median_listeners = taste.user_median_listeners;
        let top_pos_artist_ids = taste.top_pos_artist_ids.clone();
        let neg_artist_ids_to_enrich = taste.neg_artist_ids_to_enrich.clone();
        let lg = s.db.top_liked_genres(4);
        let current_year = if cat_id == "weekly-new" {
            weekly_new_min_year()
        } else {
            current_year_utc()
        };
        let blocked = s.db.blocked_artists();
        let disliked_artists = s.db.disliked_artists();
        let (cd_keys, cd_pairs) = s.db.recent_cooldown_tracks(24 * 3600, 600, 8 * 3600, 400);
        let empty_set = HashSet::new();
        (
            permit,
            cat_id,
            s.wave_session_seed,
            la_ids,
            seed_tracks,
            neg_seed_tracks,
            cached_similar_seeds,
            cached_artist_seeds,
            pos_similar_boost,
            neg_similar_keys,
            pos_artist_affinity,
            neg_artist_affinity,
            hard_neg_artist_ids,
            lg,
            preferred_genres,
            allowed_niche_genres,
            search_tokens,
            user_median_listeners,
            top_pos_artist_ids,
            neg_artist_ids_to_enrich,
            current_year,
            blocked,
            disliked_artists,
            cd_keys,
            cd_pairs,
            empty_set,
            s.sources.clone(),
            s.db.path().to_path_buf(),
            Arc::clone(&s.rt),
        )
    };
    let (
        permit,
        cat_id,
        seed,
        liked_artist_ids,
        seed_tracks,
        neg_seed_tracks,
        cached_similar_seeds,
        cached_artist_seeds,
        pos_similar_boost,
        neg_similar_keys,
        pos_artist_affinity,
        neg_artist_affinity,
        hard_neg_artist_ids,
        liked_genres,
        preferred_genres,
        allowed_niche_genres,
        search_tokens,
        user_median_listeners,
        top_pos_artist_ids,
        neg_artist_ids_to_enrich,
        current_year,
        blocked_artists,
        disliked_artists,
        exclude_keys,
        exclude_pairs,
        empty_set,
        client,
        db_path,
        rt,
    ) = payload;
    rt.spawn(async move {
        let _permit = permit;
        let (res, edges) = match tokio::time::timeout(
            Duration::from_secs(9),
            client.fetch_wave_category(
                &cat_id,
                "Все жанры",
                1,
                seed ^ 0xA5A5_5A5A,
                None,
                None,
                &liked_artist_ids,
                &seed_tracks,
                &neg_seed_tracks,
                &cached_similar_seeds,
                &cached_artist_seeds,
                &pos_similar_boost,
                &neg_similar_keys,
                &pos_artist_affinity,
                &neg_artist_affinity,
                &hard_neg_artist_ids,
                &liked_genres,
                &preferred_genres,
                &allowed_niche_genres,
                &search_tokens,
                user_median_listeners,
                &top_pos_artist_ids,
                &neg_artist_ids_to_enrich,
                current_year,
                &blocked_artists,
                &disliked_artists,
                &exclude_keys,
                &exclude_pairs,
                &empty_set,
                &empty_set,
                &[],
                false,
                true,
            ),
        )
        .await
        {
            Ok(Ok(fetched)) => {
                let to_db = fetched.tracks.clone();
                let edges_db = fetched.similar_edges.clone();
                let aedges_db = fetched.similar_artist_edges.clone();
                let ameta_db = fetched.artist_meta.clone();
                let p = db_path;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(bg_db) = Database::open_bg(&p) {
                        let _ = bg_db.upsert_tracks_batch(&to_db);
                        bg_db.save_similar_edges_batch(&edges_db);
                        bg_db.save_artist_similar_edges_batch(&aedges_db);
                        bg_db.save_artist_meta_batch(&ameta_db);
                    }
                })
                .await;
                (Ok(fetched.tracks), fetched.similar_edges)
            }
            Ok(Err(e)) => (Err(e), Vec::new()),
            Err(_) => (Err("prewarm timeout".to_string()), Vec::new()),
        };
        push_ui_event(UiEvent::WavePrewarmResult { cat_id, res, edges });
    });
}
