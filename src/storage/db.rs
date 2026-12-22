use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

use crate::models::{
    artist_names_norm, is_paywall_lyrics, normalize_text, strip_ru_translation, LyricsPayload,
    Track,
};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct Database {
    conn: Connection,
}

impl Database {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS tracks (
                key TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                artist TEXT NOT NULL,
                version TEXT NOT NULL DEFAULT '',
                duration_secs INTEGER NOT NULL DEFAULT 0,
                source TEXT NOT NULL,
                source_id TEXT NOT NULL,
                stream_url TEXT NOT NULL DEFAULT '',
                artwork_url TEXT NOT NULL DEFAULT '',
                page_url TEXT NOT NULL DEFAULT '',
                bitrate_kbps INTEGER NOT NULL DEFAULT 0,
                codec TEXT NOT NULL DEFAULT '',
                lossless INTEGER NOT NULL DEFAULT 0,
                explicit INTEGER NOT NULL DEFAULT 0,
                cache_allowed INTEGER NOT NULL DEFAULT 1,
                local_path TEXT,
                genre TEXT NOT NULL DEFAULT '',
                region TEXT NOT NULL DEFAULT 'GLOBAL',
                availability TEXT NOT NULL DEFAULT 'full',
                release_year INTEGER NOT NULL DEFAULT 0,
                album TEXT NOT NULL DEFAULT '',
                album_type TEXT NOT NULL DEFAULT '',
                label TEXT NOT NULL DEFAULT '',
                artist_id TEXT NOT NULL DEFAULT '',
                album_id TEXT NOT NULL DEFAULT '',
                waveform_json TEXT NOT NULL DEFAULT '[]',
                loudness_gain REAL NOT NULL DEFAULT 1.0,
                updated_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS likes (
                track_key TEXT PRIMARY KEY,
                liked_at INTEGER NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0,
                origin INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (track_key) REFERENCES tracks(key) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS dislikes (
                track_key TEXT PRIMARY KEY,
                disliked_at INTEGER NOT NULL,
                FOREIGN KEY (track_key) REFERENCES tracks(key) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS artist_weights (
                artist_norm TEXT PRIMARY KEY,
                weight REAL NOT NULL DEFAULT 0.0
            );

            CREATE TABLE IF NOT EXISTS genre_weights (
                genre_norm TEXT PRIMARY KEY,
                weight REAL NOT NULL DEFAULT 0.0
            );

            CREATE TABLE IF NOT EXISTS play_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                track_key TEXT NOT NULL,
                played_at INTEGER NOT NULL,
                listened_secs INTEGER NOT NULL DEFAULT 0,
                skipped_early INTEGER NOT NULL DEFAULT 0,
                from_search INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (track_key) REFERENCES tracks(key) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_play_history_time ON play_history(played_at DESC);

            CREATE TABLE IF NOT EXISTS search_history (
                query_norm TEXT PRIMARY KEY,
                query TEXT NOT NULL,
                searched_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS cache_entries (
                track_key TEXT PRIMARY KEY,
                file_path TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                last_accessed INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cache_lru ON cache_entries(last_accessed ASC);

            CREATE TABLE IF NOT EXISTS lyrics_cache (
                pair_key TEXT PRIMARY KEY,
                payload_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS negative_search_cache (
                query_norm TEXT PRIMARY KEY,
                expires_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                k TEXT PRIMARY KEY,
                v TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS local_folders (
                path TEXT PRIMARY KEY
            );

            CREATE TABLE IF NOT EXISTS wave_history (
                track_key TEXT NOT NULL,
                session_id TEXT NOT NULL,
                shown_at INTEGER NOT NULL,
                PRIMARY KEY (track_key, session_id)
            );
            CREATE INDEX IF NOT EXISTS idx_play_history_track_time ON play_history(track_key, played_at DESC);
            CREATE INDEX IF NOT EXISTS idx_wave_history_session ON wave_history(session_id);

            CREATE TABLE IF NOT EXISTS blocked_artists (
                artist_norm TEXT PRIMARY KEY,
                artist_name TEXT NOT NULL,
                blocked_at INTEGER NOT NULL
            );
            ",
        )?;
        for sql in [
            "ALTER TABLE tracks ADD COLUMN release_year INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE tracks ADD COLUMN album TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE tracks ADD COLUMN album_type TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE tracks ADD COLUMN label TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE tracks ADD COLUMN artist_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE tracks ADD COLUMN album_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE likes ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE likes ADD COLUMN origin INTEGER NOT NULL DEFAULT 0",
            "UPDATE tracks SET artwork_url = '' WHERE artwork_url LIKE '%archive.org/services/img/%'",
            "DELETE FROM lyrics_cache WHERE payload_json LIKE '%подписку на %' OR payload_json LIKE '%Подписку на %' OR payload_json LIKE '%подписка на %' OR payload_json LIKE '%Подписка на %' OR payload_json LIKE '%чтобы видеть тексты%' OR payload_json LIKE '%оформите Плюс%' OR payload_json LIKE '%оформите плюс%' OR payload_json LIKE '%Яндекс Плюс%'",
            "DELETE FROM play_history WHERE id NOT IN (SELECT id FROM play_history ORDER BY played_at DESC LIMIT 5000)",
        ] {
            let _ = self.conn.execute(sql, []);
        }
        Ok(())
    }

    pub fn upsert_track(&self, t: &Track) -> rusqlite::Result<()> {
        let wf = serde_json::to_string(&t.waveform_48).unwrap_or_else(|_| "[]".to_string());
        self.conn.execute(
            "INSERT INTO tracks (
                key, title, artist, version, duration_secs, source, source_id,
                stream_url, artwork_url, page_url, bitrate_kbps, codec, lossless,
                explicit, cache_allowed, local_path, genre, region, availability,
                release_year, album, album_type, label, artist_id, album_id,
                waveform_json, loudness_gain, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23, ?24, ?25,
                ?26, ?27, ?28
            )
            ON CONFLICT(key) DO UPDATE SET
                title = excluded.title,
                artist = excluded.artist,
                version = CASE WHEN excluded.version != '' THEN excluded.version ELSE tracks.version END,
                duration_secs = CASE WHEN excluded.duration_secs > 0 THEN excluded.duration_secs ELSE tracks.duration_secs END,
                stream_url = CASE WHEN excluded.stream_url != '' THEN excluded.stream_url ELSE tracks.stream_url END,
                artwork_url = CASE WHEN excluded.artwork_url != '' THEN excluded.artwork_url ELSE tracks.artwork_url END,
                page_url = CASE WHEN excluded.page_url != '' THEN excluded.page_url ELSE tracks.page_url END,
                bitrate_kbps = CASE WHEN excluded.bitrate_kbps > 0 THEN excluded.bitrate_kbps ELSE tracks.bitrate_kbps END,
                codec = CASE WHEN excluded.codec != '' THEN excluded.codec ELSE tracks.codec END,
                lossless = MAX(tracks.lossless, excluded.lossless),
                explicit = MAX(tracks.explicit, excluded.explicit),
                cache_allowed = excluded.cache_allowed,
                local_path = COALESCE(excluded.local_path, tracks.local_path),
                genre = CASE WHEN excluded.genre != '' THEN excluded.genre ELSE tracks.genre END,
                region = CASE WHEN excluded.region != 'GLOBAL' THEN excluded.region ELSE tracks.region END,
                availability = excluded.availability,
                release_year = CASE WHEN excluded.release_year > 0 THEN excluded.release_year ELSE tracks.release_year END,
                album = CASE WHEN excluded.album != '' THEN excluded.album ELSE tracks.album END,
                album_type = CASE WHEN excluded.album_type != '' THEN excluded.album_type ELSE tracks.album_type END,
                label = CASE WHEN excluded.label != '' THEN excluded.label ELSE tracks.label END,
                artist_id = CASE WHEN excluded.artist_id != '' THEN excluded.artist_id ELSE tracks.artist_id END,
                album_id = CASE WHEN excluded.album_id != '' THEN excluded.album_id ELSE tracks.album_id END,
                waveform_json = CASE WHEN length(excluded.waveform_json) > 4 THEN excluded.waveform_json ELSE tracks.waveform_json END,
                loudness_gain = CASE WHEN excluded.loudness_gain != 1.0 THEN excluded.loudness_gain ELSE tracks.loudness_gain END,
                updated_at = excluded.updated_at",
            params![
                t.key,
                t.title,
                t.artist,
                t.version,
                t.duration_secs,
                t.source,
                t.source_id,
                t.stream_url,
                t.artwork_url,
                t.page_url,
                t.bitrate_kbps,
                t.codec,
                t.lossless as i32,
                t.explicit as i32,
                t.cache_allowed as i32,
                t.local_path,
                t.genre,
                t.region,
                t.availability,
                t.release_year,
                t.album,
                t.album_type,
                t.label,
                t.artist_id,
                t.album_id,
                wf,
                t.loudness_gain,
                now_unix(),
            ],
        )?;
        Ok(())
    }

    pub fn update_track_waveform_and_gain(&self, key: &str, wf_48: &[f32], gain: f32, duration_secs: i32) {
        let wf = serde_json::to_string(wf_48).unwrap_or_else(|_| "[]".to_string());
        let _ = self.conn.execute(
            "UPDATE tracks SET
                waveform_json = ?2,
                loudness_gain = ?3,
                duration_secs = CASE WHEN ?4 > 0 THEN ?4 ELSE duration_secs END
             WHERE key = ?1",
            params![key, wf, gain, duration_secs],
        );
    }

    pub fn load_all_tracks(&self) -> rusqlite::Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                t.key, t.title, t.artist, t.version, t.duration_secs,
                t.source, t.source_id, t.stream_url, t.artwork_url, t.page_url,
                t.bitrate_kbps, t.codec, t.lossless, t.explicit, t.cache_allowed,
                t.local_path, t.genre, t.region, t.availability, t.release_year,
                t.album, t.album_type, t.label, t.artist_id, t.album_id,
                t.waveform_json,
                t.loudness_gain,
                (l.track_key IS NOT NULL) AS liked,
                (d.track_key IS NOT NULL) AS disliked,
                (c.track_key IS NOT NULL) AS cached
             FROM tracks t
             LEFT JOIN likes l ON l.track_key = t.key
             LEFT JOIN dislikes d ON d.track_key = t.key
             LEFT JOIN cache_entries c ON c.track_key = t.key
             ORDER BY t.updated_at DESC",
        )?;

        let rows = stmt.query_map([], |row| {
            let wf_json: String = row.get(25)?;
            let wf_48: Vec<f32> = serde_json::from_str(&wf_json).unwrap_or_default();
            let wf_76 = if wf_48.is_empty() {
                Vec::new()
            } else {
                crate::models::resample_waveform(&wf_48, 76)
            };
            Ok(Track {
                key: row.get(0)?,
                title: strip_ru_translation(&crate::models::clean_display_title(&row.get::<_, String>(1)?)),
                artist: crate::models::clean_display_title(&row.get::<_, String>(2)?),
                version: row.get(3)?,
                duration_secs: row.get(4)?,
                source: row.get(5)?,
                source_id: row.get(6)?,
                stream_url: row.get(7)?,
                artwork_url: row.get(8)?,
                page_url: row.get(9)?,
                bitrate_kbps: row.get(10)?,
                codec: row.get(11)?,
                lossless: row.get::<_, i32>(12)? != 0,
                explicit: row.get::<_, i32>(13)? != 0,
                cache_allowed: row.get::<_, i32>(14)? != 0,
                local_path: row.get(15)?,
                genre: row.get(16)?,
                region: row.get(17)?,
                availability: row.get(18)?,
                release_year: row.get(19)?,
                album: row.get(20)?,
                album_type: row.get(21)?,
                label: row.get(22)?,
                artist_id: row.get(23)?,
                album_id: row.get(24)?,
                waveform_48: wf_48,
                waveform_76: wf_76,
                loudness_gain: row.get(26)?,
                liked: row.get::<_, i32>(27)? != 0,
                disliked: row.get::<_, i32>(28)? != 0,
                cached: row.get::<_, i32>(29)? != 0,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn next_like_order(&self) -> i64 {
        self.conn
            .query_row("SELECT COALESCE(MAX(sort_order), 0) + 1 FROM likes", [], |r| r.get::<_, i64>(0))
            .unwrap_or(1)
    }

    pub fn load_like_order(&self) -> HashMap<String, (i32, i64, i64)> {
        let mut out = HashMap::new();
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT track_key, origin, sort_order, liked_at FROM likes")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            }) {
                for r in rows.flatten() {
                    out.insert(r.0, (r.1, r.2, r.3));
                }
            }
        }
        out
    }

    pub fn set_like_ordered(
        &self,
        key: &str,
        artist: &str,
        genre: &str,
        sort_order: i64,
        origin: i32,
        bump_weight: bool,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO likes (track_key, liked_at, sort_order, origin) VALUES (?1, ?2, ?3, ?4)",
            params![key, now_unix(), sort_order, origin],
        )?;
        tx.execute("DELETE FROM dislikes WHERE track_key = ?1", params![key])?;
        if bump_weight {
            self.bump_artist_weight(artist, 2.5)?;
            self.bump_genre_weight(genre, 1.0)?;
        }
        tx.commit()
    }

    pub fn set_like(&self, key: &str, artist: &str, genre: &str, liked: bool) -> rusqlite::Result<()> {
        if liked {
            let order = self.next_like_order();
            self.set_like_ordered(key, artist, genre, order, 0, true)?;
        } else {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute("DELETE FROM likes WHERE track_key = ?1", params![key])?;
            self.bump_artist_weight(artist, -2.5)?;
            self.bump_genre_weight(genre, -1.0)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub fn set_dislike(&self, key: &str, artist: &str, genre: &str, disliked: bool) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if disliked {
            tx.execute(
                "INSERT OR REPLACE INTO dislikes (track_key, disliked_at) VALUES (?1, ?2)",
                params![key, now_unix()],
            )?;
            tx.execute("DELETE FROM likes WHERE track_key = ?1", params![key])?;
            self.bump_artist_weight(artist, -4.0)?;
            self.bump_genre_weight(genre, -1.5)?;
        } else {
            tx.execute("DELETE FROM dislikes WHERE track_key = ?1", params![key])?;
            self.bump_artist_weight(artist, 4.0)?;
            self.bump_genre_weight(genre, 1.5)?;
        }
        tx.commit()
    }

    pub fn bump_artist_weight(&self, artist: &str, delta: f32) -> rusqlite::Result<()> {
        let norm = normalize_text(artist);
        if norm.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO artist_weights (artist_norm, weight) VALUES (?1, ?2)
             ON CONFLICT(artist_norm) DO UPDATE SET weight = weight + excluded.weight",
            params![norm, delta],
        )?;
        Ok(())
    }

    pub fn bump_genre_weight(&self, genre: &str, delta: f32) -> rusqlite::Result<()> {
        let norm = normalize_text(genre);
        if norm.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO genre_weights (genre_norm, weight) VALUES (?1, ?2)
             ON CONFLICT(genre_norm) DO UPDATE SET weight = weight + excluded.weight",
            params![norm, delta],
        )?;
        Ok(())
    }

    pub fn load_weights(&self) -> (HashMap<String, f32>, HashMap<String, f32>) {
        let mut artists = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT artist_norm, weight FROM artist_weights") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f32>(1)?))) {
                for r in rows.flatten() {
                    artists.insert(r.0, r.1);
                }
            }
        }
        let mut genres = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT genre_norm, weight FROM genre_weights") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f32>(1)?))) {
                for r in rows.flatten() {
                    genres.insert(r.0, r.1);
                }
            }
        }
        (artists, genres)
    }

    pub fn record_play(&self, key: &str, listened_secs: i32, skipped_early: bool, from_search: bool) {
        let _ = self.conn.execute(
            "INSERT INTO play_history (track_key, played_at, listened_secs, skipped_early, from_search)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![key, now_unix(), listened_secs, skipped_early as i32, from_search as i32],
        );
    }

    pub fn recent_listened_keys(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT track_key, MAX(played_at) AS ts FROM play_history
             GROUP BY track_key ORDER BY ts DESC LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn recent_search_played_keys(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT track_key, MAX(played_at) AS ts FROM play_history
             WHERE from_search = 1 GROUP BY track_key ORDER BY ts DESC LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn forgotten_liked_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT l.track_key, COALESCE(MAX(p.played_at), 0) AS last_ts
             FROM likes l
             LEFT JOIN play_history p ON p.track_key = l.track_key
             GROUP BY l.track_key
             ORDER BY last_ts ASC, l.liked_at ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn record_search_query(&self, query: &str) {
        let q = query.trim();
        if q.is_empty() {
            return;
        }
        let norm = normalize_text(q);
        if norm.is_empty() {
            return;
        }
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO search_history (query_norm, query, searched_at) VALUES (?1, ?2, ?3)",
            params![norm, q, now_unix()],
        );
    }

    pub fn recent_search_queries(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT query FROM search_history ORDER BY searched_at DESC LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn clear_search_history(&self) {
        let _ = self.conn.execute("DELETE FROM search_history", []);
    }

    pub fn is_negative_cached(&self, query_norm: &str) -> bool {
        let now = now_unix();
        self.conn
            .query_row(
                "SELECT expires_at FROM negative_search_cache WHERE query_norm = ?1",
                params![query_norm],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(|exp| exp > now)
            .unwrap_or(false)
    }

    pub fn set_negative_cache(&self, query_norm: &str, ttl_secs: i64) {
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO negative_search_cache (query_norm, expires_at) VALUES (?1, ?2)",
            params![query_norm, now_unix() + ttl_secs],
        );
    }

    pub fn get_cache_file(&self, track_key: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT file_path FROM cache_entries WHERE track_key = ?1",
                params![track_key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn upsert_cache_entry(&self, track_key: &str, file_path: &str, size_bytes: u64) {
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO cache_entries (track_key, file_path, size_bytes, last_accessed)
             VALUES (?1, ?2, ?3, ?4)",
            params![track_key, file_path, size_bytes as i64, now_unix()],
        );
    }

    pub fn touch_cache_entry(&self, track_key: &str) {
        let _ = self.conn.execute(
            "UPDATE cache_entries SET last_accessed = ?2 WHERE track_key = ?1",
            params![track_key, now_unix()],
        );
    }

    pub fn remove_cache_entry(&self, track_key: &str) {
        let _ = self.conn.execute(
            "DELETE FROM cache_entries WHERE track_key = ?1",
            params![track_key],
        );
    }

    pub fn cache_total_bytes(&self) -> u64 {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(size_bytes), 0) FROM cache_entries",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as u64
    }

    pub fn cache_entries_lru(&self) -> Vec<(String, String, u64)> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT track_key, file_path, size_bytes FROM cache_entries ORDER BY last_accessed ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?.max(0) as u64,
                ))
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn clear_cache_entries(&self) {
        let _ = self.conn.execute("DELETE FROM cache_entries", []);
    }

    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    pub fn checkpoint_wal(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;");
    }

    pub fn get_cached_lyrics(&self, pair_key: &str) -> Option<LyricsPayload> {
        let json: String = self
            .conn
            .query_row(
                "SELECT payload_json FROM lyrics_cache WHERE pair_key = ?1",
                params![pair_key],
                |r| r.get(0),
            )
            .optional()
            .ok()??;
        let payload: LyricsPayload = serde_json::from_str(&json).ok()?;
        let poisoned = payload.plain_lines.iter().any(|l| is_paywall_lyrics(l))
            || payload.lines.iter().any(|l| is_paywall_lyrics(&l.text));
        if poisoned {
            let _ = self.conn.execute(
                "DELETE FROM lyrics_cache WHERE pair_key = ?1",
                params![pair_key],
            );
            return None;
        }
        Some(payload)
    }

    pub fn save_cached_lyrics(&self, pair_key: &str, payload: &LyricsPayload) {
        let poisoned = payload.plain_lines.iter().any(|l| is_paywall_lyrics(l))
            || payload.lines.iter().any(|l| is_paywall_lyrics(&l.text));
        if poisoned {
            return;
        }
        if let Ok(json) = serde_json::to_string(payload) {
            let _ = self.conn.execute(
                "INSERT OR REPLACE INTO lyrics_cache (pair_key, payload_json, updated_at) VALUES (?1, ?2, ?3)",
                params![pair_key, json, now_unix()],
            );
        }
    }

    pub fn get_setting(&self, k: &str) -> Option<String> {
        self.conn
            .query_row("SELECT v FROM settings WHERE k = ?1", params![k], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_setting(&self, k: &str, v: &str) {
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO settings (k, v) VALUES (?1, ?2)",
            params![k, v],
        );
    }

    pub fn get_bool_setting(&self, k: &str, default: bool) -> bool {
        self.get_setting(k)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(default)
    }

    pub fn set_bool_setting(&self, k: &str, v: bool) {
        self.set_setting(k, if v { "1" } else { "0" });
    }

    #[allow(dead_code)]
    pub fn add_local_folder(&self, path: &str) {
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO local_folders (path) VALUES (?1)",
            params![path],
        );
    }

    pub fn local_folders(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT path FROM local_folders") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn record_wave_shown(&self, session_id: &str, track_keys: &[String]) {
        let now = now_unix();
        for key in track_keys {
            let _ = self.conn.execute(
                "INSERT OR IGNORE INTO wave_history (track_key, session_id, shown_at) VALUES (?1, ?2, ?3)",
                params![key, session_id, now],
            );
        }
    }

    pub fn wave_seen_in_previous_sessions(&self, current_session_id: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT DISTINCT track_key FROM wave_history WHERE session_id != ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![current_session_id], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.insert(r);
                }
            }
        }
        out
    }

    pub fn clear_old_wave_history(&self, keep_session_id: &str) {
        let _ = self.conn.execute(
            "DELETE FROM wave_history WHERE session_id != ?1",
            params![keep_session_id],
        );
    }

    pub fn top_liked_artists(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.artist, COUNT(*) AS cnt
             FROM likes l
             JOIN tracks t ON t.key = l.track_key
             WHERE t.artist != '' AND t.artist != 'Локальный файл' AND t.artist != 'Unknown'
             GROUP BY t.artist
             ORDER BY cnt DESC, MAX(l.liked_at) DESC
             LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn top_liked_genres(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.genre, COUNT(*) AS cnt
             FROM likes l
             JOIN tracks t ON t.key = l.track_key
             WHERE t.genre != ''
             GROUP BY t.genre
             ORDER BY cnt DESC, MAX(l.liked_at) DESC
             LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn top_liked_artist_ids(&self, limit: usize) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.artist_id, t.artist, COUNT(*) AS cnt
             FROM likes l
             JOIN tracks t ON t.key = l.track_key
             WHERE t.artist_id != '' AND t.artist != '' AND t.artist != 'Локальный файл' AND t.artist != 'Unknown'
             GROUP BY t.artist_id
             ORDER BY cnt DESC, MAX(l.liked_at) DESC
             LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![limit as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn block_artist(&self, artist_name: &str) -> rusqlite::Result<()> {
        let norm = artist_names_norm(artist_name)
            .into_iter()
            .next()
            .unwrap_or_else(|| normalize_text(artist_name));
        if norm.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO blocked_artists (artist_norm, artist_name, blocked_at)
             VALUES (?1, ?2, ?3)",
            params![norm, artist_name.trim(), now_unix()],
        )?;
        self.bump_artist_weight(&norm, -50.0)?;
        tx.commit()
    }

    pub fn unblock_artist(&self, artist_name: &str) -> rusqlite::Result<()> {
        let norm = artist_names_norm(artist_name)
            .into_iter()
            .next()
            .unwrap_or_else(|| normalize_text(artist_name));
        if norm.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "DELETE FROM blocked_artists WHERE artist_norm = ?1",
            params![norm],
        )?;
        self.conn.execute(
            "DELETE FROM artist_weights WHERE artist_norm = ?1 AND weight < 0",
            params![norm],
        )?;
        Ok(())
    }

    pub fn delete_missing_local_tracks_in_roots(
        &self,
        valid_keys: &HashSet<String>,
        accessible_roots: &[std::path::PathBuf],
    ) {
        if accessible_roots.is_empty() {
            return;
        }
        let stale: Vec<String> = {
            let Ok(mut stmt) = self
                .conn
                .prepare("SELECT key, local_path FROM tracks WHERE local_path IS NOT NULL")
            else {
                return;
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) else {
                return;
            };
            rows.flatten()
                .filter(|(k, lp)| {
                    if valid_keys.contains(k) {
                        return false;
                    }
                    let p = Path::new(lp);
                    accessible_roots.iter().any(|root| p.starts_with(root))
                })
                .map(|(k, _)| k)
                .collect()
        };
        if stale.is_empty() {
            return;
        }
        if let Ok(tx) = self.conn.unchecked_transaction() {
            for k in stale {
                let _ = tx.execute("DELETE FROM tracks WHERE key = ?1", params![k]);
            }
            let _ = tx.commit();
        }
    }

    #[allow(dead_code)]
    pub fn delete_missing_local_tracks(&self, valid_keys: &HashSet<String>) {
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT key FROM tracks WHERE local_path IS NOT NULL")
        {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                let stale: Vec<String> = rows
                    .flatten()
                    .filter(|k| !valid_keys.contains(k))
                    .collect();
                if let Ok(tx) = self.conn.unchecked_transaction() {
                    for k in stale {
                        let _ = tx.execute("DELETE FROM tracks WHERE key = ?1", params![k]);
                    }
                    let _ = tx.commit();
                }
            }
        }
    }

    pub fn blocked_artists(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT artist_norm FROM blocked_artists") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    if !r.is_empty() {
                        out.insert(r);
                    }
                }
            }
        }
        out
    }

    pub fn blocked_artists_list(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT artist_name FROM blocked_artists ORDER BY blocked_at DESC")
        {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    let t = r.trim();
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                }
            }
        }
        out
    }

    pub fn disliked_artists(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT DISTINCT t.artist FROM dislikes d JOIN tracks t ON t.key = d.track_key",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    for part in artist_names_norm(&r) {
                        out.insert(part);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LyricEntry;

    fn sample_track(key: &str, title: &str, artist: &str) -> Track {
        Track {
            key: key.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            version: String::new(),
            duration_secs: 200,
            source: "hearthis.at".to_string(),
            source_id: key.to_string(),
            stream_url: "https://example.com/a.mp3".to_string(),
            artwork_url: String::new(),
            page_url: String::new(),
            bitrate_kbps: 256,
            codec: "mp3".to_string(),
            lossless: false,
            explicit: false,
            cache_allowed: true,
            local_path: None,
            genre: "phonk".to_string(),
            region: "EU".to_string(),
            availability: "full".to_string(),
            release_year: 2025,
            album: String::new(),
            album_type: String::new(),
            label: String::new(),
            artist_id: String::new(),
            album_id: String::new(),
            waveform_48: vec![0.2, 0.8],
            waveform_76: Vec::new(),
            loudness_gain: 1.0,
            liked: false,
            disliked: false,
            cached: false,
        }
    }

    #[test]
    fn sqlite_likes_dislikes_weights_history_and_cache() {
        let tmp = std::env::temp_dir().join(format!("FckYandex_test_{}.db", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let db = Database::open(&tmp).expect("open temp db");

        let t1 = sample_track("k1", "Alpha", "Artist One");
        let t2 = sample_track("k2", "Beta", "Artist Two");
        db.upsert_track(&t1).unwrap();
        db.upsert_track(&t2).unwrap();

        db.set_like("k1", "Artist One", "phonk", true).unwrap();
        db.set_dislike("k2", "Artist Two", "phonk", true).unwrap();
        let (aw, _gw) = db.load_weights();
        assert!(*aw.get("artist one").unwrap() > 0.0);
        assert!(*aw.get("artist two").unwrap() < 0.0);

        let loaded = db.load_all_tracks().unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.iter().find(|t| t.key == "k1").unwrap().liked);
        assert!(loaded.iter().find(|t| t.key == "k2").unwrap().disliked);

        db.block_artist("Choir Group").unwrap();
        assert!(db.blocked_artists().contains("choir group"));

        db.record_play("k1", 100, false, true);
        db.record_search_query("Alpha");
        assert_eq!(db.recent_listened_keys(10), vec!["k1".to_string()]);
        assert_eq!(db.recent_search_played_keys(10), vec!["k1".to_string()]);
        assert_eq!(db.recent_search_queries(10), vec!["Alpha".to_string()]);

        db.set_negative_cache("no such song", 60);
        assert!(db.is_negative_cached("no such song"));
        assert!(!db.is_negative_cached("alpha"));

        let payload = LyricsPayload {
            has_synced: true,
            lines: vec![LyricEntry { start_ms: 1000, end_ms: 4000, text: "Hello".into(), words: Vec::new() }],
            plain_lines: vec!["Hello".into()],
        };
        db.save_cached_lyrics("alpha||artist one", &payload);
        let cached = db.get_cached_lyrics("alpha||artist one").expect("cached lyrics");
        assert!(cached.has_synced);
        assert_eq!(cached.lines[0].text, "Hello");

        let paywall = LyricsPayload {
            has_synced: false,
            lines: Vec::new(),
            plain_lines: vec!["Подключите подписку на Плюс, чтобы видеть тексты".into()],
        };
        db.save_cached_lyrics("8 миля||madk1d", &paywall);
        assert!(db.get_cached_lyrics("8 миля||madk1d").is_none());
        db.conn.execute(
            "INSERT OR REPLACE INTO lyrics_cache (pair_key, payload_json, updated_at) VALUES (?1, ?2, 1)",
            params!["poison||row", serde_json::to_string(&paywall).unwrap()],
        ).unwrap();
        assert!(db.get_cached_lyrics("poison||row").is_none());

        db.upsert_cache_entry("k1", "C:\\fake\\k1.mp3", 1024);
        assert_eq!(db.cache_total_bytes(), 1024);
        db.clear_cache_entries();
        assert_eq!(db.cache_total_bytes(), 0);

        db.record_wave_shown("s1", &["k1".to_string()]);
        assert!(!db.wave_seen_in_previous_sessions("s1").contains("k1"));
        assert!(db.wave_seen_in_previous_sessions("s2").contains("k1"));
        db.clear_old_wave_history("s2");
        assert!(db.wave_seen_in_previous_sessions("s2").is_empty());

        db.set_like_ordered("k2", "Artist Two", "phonk", 1, 1, true).unwrap();
        db.set_like_ordered("k1", "Artist One", "phonk", 2, 0, true).unwrap();
        let lo = db.load_like_order();
        assert_eq!(lo.get("k2").unwrap().0, 1);
        assert_eq!(lo.get("k2").unwrap().1, 1);
        assert_eq!(lo.get("k1").unwrap().0, 0);
        assert_eq!(lo.get("k1").unwrap().1, 2);

        db.set_like("k1", "Sym Artist", "indie", true).unwrap();
        db.set_like("k1", "Sym Artist", "indie", false).unwrap();
        let (aw_after, gw_after) = db.load_weights();
        assert!(aw_after.get("sym artist").copied().unwrap_or(0.0).abs() < 1e-4);
        assert!(gw_after.get("indie").copied().unwrap_or(0.0).abs() < 1e-4);

        drop(db);
        let _ = fs::remove_file(&tmp);
    }
}
