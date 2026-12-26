use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::models::{
    artist_names_norm, canonical_pair_key, contains_cyrillic, dedup_rank, is_valid_wave_duration,
    is_wave_track_allowed, normalize_text, Track,
};
use crate::MainWindow;

use super::state::{push_ui_event, AppState, PlaybackContext, UiEvent};

pub fn pick_next_from_wave(
    ctx_raw: &[String],
    wave_keys: &[String],
    tracks: &HashMap<String, Track>,
    current_key: Option<&str>,
    wave_played_keys: &HashSet<String>,
    wave_played_pairs: &HashSet<String>,
) -> Option<String> {
    let list = if ctx_raw.len() <= 1 {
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

    pub fn remove_from_wave(&mut self, key: &str, disliked_artist: Option<&str>) {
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
            true
        });
    }

    pub fn append_wave_candidates(&mut self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let mut existing_keys: HashSet<String> = self.wave_keys.iter().cloned().collect();
        let mut existing_pairs: HashSet<String> = self
            .wave_keys
            .iter()
            .filter_map(|k| self.tracks.get(k))
            .map(|t| canonical_pair_key(&t.title, &t.artist))
            .collect();
        let disliked_artists = self.db.disliked_artists();
        let blocked_artists = self.db.blocked_artists();
        let mut fresh: Vec<String> = Vec::new();
        for k in keys {
            if existing_keys.contains(&k) || self.wave_played_keys.contains(&k) {
                continue;
            }
            let Some(t) = self.tracks.get(&k) else {
                continue;
            };
            if t.disliked || !is_wave_track_allowed(t, &self.active_wave_id) {
                continue;
            }
            let art_norms = artist_names_norm(&t.artist);
            if art_norms.iter().any(|a| blocked_artists.contains(a)) {
                continue;
            }
            if !t.liked && art_norms.iter().any(|a| disliked_artists.contains(a)) {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            if existing_pairs.contains(&pk) || self.wave_played_pairs.contains(&pk) {
                continue;
            }
            existing_keys.insert(k.clone());
            existing_pairs.insert(pk);
            fresh.push(k);
        }
        let artist_gap: usize = if self.active_wave_id.starts_with("track:") { 3 } else { 5 };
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
        self.wave_keys.extend(deferred);
    }

    pub fn rebuild_wave_ranking(&mut self) {
        let (artist_w, genre_w) = self.db.load_weights();
        let disliked_artists = self.db.disliked_artists();
        let blocked_artists = self.db.blocked_artists();
        let only_fetched = self.active_wave_id != "forgotten" && !self.wave_fetched_keys.is_empty();
        let (cooldown_keys, cooldown_pairs) = self.db.recent_cooldown_tracks(72 * 3600, 1500);
        let recent_ts = self.db.recent_wave_shown_timestamps(72 * 3600);
        let last_track_key = self.db.get_setting("last_track_key");
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let forgotten_order: HashMap<String, usize> = self
            .db
            .forgotten_liked_keys()
            .into_iter()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();

        let is_track_wave = self.active_wave_id.starts_with("track:");
        let mut best_all: HashMap<String, &Track> = HashMap::new();
        let mut best_unseen: HashMap<String, &Track> = HashMap::new();
        for t in self.tracks.values() {
            if t.source != "yandex" && t.source != "local" {
                continue;
            }
            if only_fetched && !self.wave_fetched_keys.contains(&t.key) {
                continue;
            }
            if t.disliked {
                continue;
            }
            if !is_wave_track_allowed(t, &self.active_wave_id) {
                continue;
            }
            let art_norms = artist_names_norm(&t.artist);
            if art_norms.iter().any(|a| blocked_artists.contains(a)) {
                continue;
            }
            if !t.liked && art_norms.iter().any(|a| disliked_artists.contains(a)) {
                continue;
            }
            if self.active_wave_id == "forgotten" && !t.liked {
                continue;
            }
            let pk = canonical_pair_key(&t.title, &t.artist);
            match best_all.get(&pk) {
                Some(existing) if dedup_rank(existing) >= dedup_rank(t) => {}
                _ => {
                    best_all.insert(pk.clone(), t);
                }
            }
            let seen_or_played = if is_track_wave {
                self.wave_played_keys.contains(&t.key) || self.wave_played_pairs.contains(&pk)
            } else {
                self.wave_seen_prev.contains(&t.key)
                    || self.wave_played_keys.contains(&t.key)
                    || self.wave_played_pairs.contains(&pk)
                    || cooldown_keys.contains(&t.key)
                    || cooldown_pairs.contains(&pk)
            };
            if !seen_or_played || self.active_wave_id == "forgotten" {
                match best_unseen.get(&pk) {
                    Some(existing) if dedup_rank(existing) >= dedup_rank(t) => {}
                    _ => {
                        best_unseen.insert(pk, t);
                    }
                }
            }
        }

        let pool = if !best_unseen.is_empty() {
            best_unseen
        } else {
            best_all
        };

        let seed = self.wave_session_seed;
        let is_ru_wave = self.active_wave_id == "ru-top";
        let is_world_wave = self.active_wave_id == "world-top";
        let mut ranked: Vec<(f32, String)> = pool
            .into_values()
            .map(|t| {
                let pk = canonical_pair_key(&t.title, &t.artist);
                let mut score = (dedup_rank(t) as f32) * 0.001;
                if is_track_wave {
                    if let Some(&pos) = self.wave_fetched_order.get(&t.key) {
                        score += (30.0 - (pos as f32) * 0.8).max(0.0);
                    }
                    let mut h = seed ^ 0x9E37_79B9_7F4A_7C15;
                    for b in t.key.bytes() {
                        h = h.wrapping_mul(6364136223846793005).wrapping_add(b as u64);
                    }
                    let jitter = ((h >> 40) as f32) / ((1u64 << 24) as f32);
                    score += jitter * 0.7;
                    return (score, t.key.clone());
                }
                if let Some(&pos) = self.wave_fetched_order.get(&t.key) {
                    score += (2.5 - (pos as f32) * 0.05).max(0.0);
                }
                if let Some(&aw) = artist_w.get(&normalize_text(&t.artist)) {
                    score += (aw * 0.8).clamp(-8.0, 6.0);
                }
                if let Some(&gw) = genre_w.get(&normalize_text(&t.genre)) {
                    score += (gw * 0.5).clamp(-4.0, 4.0);
                }
                if t.liked {
                    score += 2.0;
                }
                if t.release_year >= 2024 {
                    score += 3.5;
                } else if t.release_year >= 2021 {
                    score += 2.0;
                } else if t.release_year > 0 && t.release_year < 2012 {
                    score -= 3.0;
                }
                let has_cyr = contains_cyrillic(&t.title) || contains_cyrillic(&t.artist);
                if is_ru_wave && has_cyr {
                    score += 3.0;
                }
                if is_world_wave && !has_cyr {
                    score += 4.5;
                }
                if self.active_wave_id == "forgotten" {
                    if let Some(&rank) = forgotten_order.get(&t.key) {
                        score += 100.0 - (rank as f32);
                    }
                } else {
                    let is_recent = self.wave_seen_prev.contains(&t.key)
                        || cooldown_keys.contains(&t.key)
                        || cooldown_pairs.contains(&pk)
                        || recent_ts.contains_key(&t.key);
                    if last_track_key.as_deref() == Some(t.key.as_str()) {
                        score -= 2000.0;
                    } else if is_recent {
                        let age_secs = recent_ts
                            .get(&t.key)
                            .map(|ts| (now_ts - *ts).clamp(0, 72 * 3600))
                            .unwrap_or(0);
                        let recency = 1.0 - (age_secs as f32 / (72.0 * 3600.0));
                        score -= 1000.0 + recency * 500.0;
                    }
                }
                let mut h = seed ^ 0x9E37_79B9_7F4A_7C15;
                for b in t.key.bytes() {
                    h = h.wrapping_mul(6364136223846793005).wrapping_add(b as u64);
                }
                let jitter = ((h >> 40) as f32) / ((1u64 << 24) as f32);
                score += jitter * 18.0;
                (score, t.key.clone())
            })
            .collect();

        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

        let artist_gap: usize = if is_track_wave { 3 } else { 6 };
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
        spaced.extend(deferred);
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
        let locked_history = self.is_history_locked_ctx() && !ctx_raw.is_empty();
        let is_wave = self.playback_ctx == PlaybackContext::Wave
            || (!locked_history && ctx_raw.len() <= 1);
        let cur = self.current_key.as_deref();
        if is_wave {
            return pick_next_from_wave(
                &ctx_raw,
                &self.wave_keys,
                &self.tracks,
                cur,
                &self.wave_played_keys,
                &self.wave_played_pairs,
            );
        }
        let list = ctx_raw;
        if list.is_empty() {
            return None;
        }
        if locked_history && list.len() == 1 {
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
            let locked_history = self.is_history_locked_ctx() && !ctx.is_empty();
            if !locked_history && ctx.len() <= 1 {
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
        let la_ids = s.db.top_liked_artist_ids(8);
        let lg = s.db.top_liked_genres(4);
        let blocked = s.db.blocked_artists();
        let (cd_keys, cd_pairs) = s.db.recent_cooldown_tracks(72 * 3600, 1500);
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
        (
            req_gen,
            s.active_wave_id.clone(),
            "Все жанры".to_string(),
            s.wave_page,
            s.wave_session_seed,
            seed_artist_id,
            seed_artist_name,
            la_ids,
            lg,
            blocked,
            exclude_keys,
            exclude_pairs,
            session_exclude_keys,
            session_exclude_pairs,
            recent_queue_ids,
            is_refill,
            s.sources.clone(),
            Arc::clone(&s.rt),
        )
    };
    {
        let mut s = st.borrow_mut();
        s.dirty.queue = true;
        s.dirty.current = true;
    }
    st.borrow().refresh_ui(ui);

    let (
        req_gen,
        cat_id,
        genre,
        page,
        seed,
        seed_artist_id,
        seed_artist_name,
        liked_artist_ids,
        liked_genres,
        blocked_artists,
        exclude_keys,
        exclude_pairs,
        session_exclude_keys,
        session_exclude_pairs,
        recent_queue_ids,
        is_refill,
        client,
        rt,
    ) = payload;

    let handle = rt.spawn(async move {
        let res = match tokio::time::timeout(
            Duration::from_secs(12),
            client.fetch_wave_category(
                &cat_id,
                &genre,
                page,
                seed,
                seed_artist_id.as_deref(),
                seed_artist_name.as_deref(),
                &liked_artist_ids,
                &liked_genres,
                &blocked_artists,
                &exclude_keys,
                &exclude_pairs,
                &session_exclude_keys,
                &session_exclude_pairs,
                &recent_queue_ids,
                is_refill,
            ),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err("Таймаут загрузки волны (12 с)".to_string()),
        };
        push_ui_event(UiEvent::WaveResult { req_gen, res });
    });
    if !is_refill {
        st.borrow_mut().active_wave_abort = Some(handle.abort_handle());
    }
}
