use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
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
    path: PathBuf,
}

impl Database {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "cache_size", -4096i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "mmap_size", 0i64)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self {
            conn,
            path: path.to_path_buf(),
        };
        db.migrate()?;
        Ok(db)
    }

    pub fn open_bg(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let _ = conn.pragma_update(None, "cache_size", -2048i64);
        let _ = conn.pragma_update(None, "temp_store", "MEMORY");
        let _ = conn.pragma_update(None, "mmap_size", 0i64);
        let _ = conn.pragma_update(None, "foreign_keys", "ON");
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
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
            CREATE INDEX IF NOT EXISTS idx_play_history_search ON play_history(from_search, played_at DESC);
            CREATE INDEX IF NOT EXISTS idx_tracks_updated_at ON tracks(updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_tracks_local_path ON tracks(local_path) WHERE local_path IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_tracks_artist_id ON tracks(artist_id) WHERE artist_id != '';
            CREATE INDEX IF NOT EXISTS idx_search_history_at ON search_history(searched_at DESC);
            CREATE INDEX IF NOT EXISTS idx_wave_history_session ON wave_history(session_id);
            CREATE INDEX IF NOT EXISTS idx_wave_history_shown_at ON wave_history(shown_at DESC);

            CREATE TABLE IF NOT EXISTS blocked_artists (
                artist_norm TEXT PRIMARY KEY,
                artist_name TEXT NOT NULL,
                blocked_at INTEGER NOT NULL,
                artist_id TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_blocked_artists_at ON blocked_artists(blocked_at DESC);

            CREATE TABLE IF NOT EXISTS wave_cat_cache (
                category_id TEXT PRIMARY KEY,
                track_keys_json TEXT NOT NULL,
                fetched_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS track_playtime (
                track_key TEXT PRIMARY KEY,
                total_secs INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (track_key) REFERENCES tracks(key) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS track_similar_edges (
                seed_key TEXT NOT NULL,
                neighbor_key TEXT NOT NULL,
                rank INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (seed_key, neighbor_key)
            );
            CREATE INDEX IF NOT EXISTS idx_track_similar_seed ON track_similar_edges(seed_key, rank);
            CREATE INDEX IF NOT EXISTS idx_track_similar_neighbor ON track_similar_edges(neighbor_key);

            CREATE TABLE IF NOT EXISTS artist_similar_edges (
                seed_artist_id TEXT NOT NULL,
                neighbor_artist_id TEXT NOT NULL,
                rank INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (seed_artist_id, neighbor_artist_id)
            );
            CREATE INDEX IF NOT EXISTS idx_artist_similar_seed ON artist_similar_edges(seed_artist_id, rank);

            CREATE TABLE IF NOT EXISTS artist_meta_cache (
                artist_id TEXT PRIMARY KEY,
                listeners INTEGER NOT NULL DEFAULT -1,
                top_keys_json TEXT NOT NULL DEFAULT '[]',
                updated_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_lyrics_cache_updated ON lyrics_cache(updated_at DESC);
            ",
        )?;
        const SCHEMA_VERSION: i32 = 12;
        let user_ver: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0);
        if user_ver < SCHEMA_VERSION {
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
            ] {
                let _ = self.conn.execute(sql, []);
            }
            if user_ver < 6 {
                self.repair_taste_weights();
            }
            if user_ver < 7 {
                let _ = self.conn.execute(
                    "UPDATE genre_weights SET weight = CASE WHEN weight > 4.0 THEN 4.0 WHEN weight < -2.0 THEN -2.0 ELSE weight END",
                    [],
                );
                let _ = self.conn.execute(
                    "DELETE FROM play_history WHERE listened_secs = 0 AND skipped_early = 0",
                    [],
                );
                let _ = self.conn.execute("DELETE FROM wave_cat_cache", []);
            }
            if user_ver < 8 {
                let _ = self.conn.execute(
                    "DELETE FROM wave_cat_cache WHERE category_id IN ('ru-top', 'for-me', 'world-top')",
                    [],
                );
            }
            if user_ver < 9 {
                let _ = self.conn.execute("DELETE FROM wave_cat_cache", []);
            }
            if user_ver < 10 {
                let _ = self.conn.execute(
                    "INSERT OR REPLACE INTO track_playtime (track_key, total_secs, updated_at)
                     SELECT track_key, SUM(CASE WHEN listened_secs > 0 THEN listened_secs ELSE 0 END), MAX(played_at)
                     FROM play_history
                     GROUP BY track_key
                     HAVING SUM(CASE WHEN listened_secs > 0 THEN listened_secs ELSE 0 END) > 0",
                    [],
                );
                let _ = self.conn.execute("DELETE FROM wave_cat_cache", []);
            }
            if user_ver < 11 {
                let _ = self.conn.execute("DELETE FROM wave_cat_cache", []);
                let _ = self.conn.execute("DELETE FROM track_similar_edges", []);
            }
            if user_ver < 12 {
                let _ = self.conn.execute(
                    "ALTER TABLE blocked_artists ADD COLUMN artist_id TEXT NOT NULL DEFAULT ''",
                    [],
                );
                let _ = self.conn.execute("DELETE FROM wave_cat_cache", []);
                let _ = self.conn.execute("DELETE FROM artist_weights", []);
                let _ = self.conn.execute("DELETE FROM genre_weights", []);
                self.backfill_blocked_artist_ids();
            }
            let _ = self.conn.pragma_update(None, "user_version", SCHEMA_VERSION);
        }
        let _ = self.conn.execute(
            "DELETE FROM play_history WHERE id NOT IN (SELECT id FROM play_history ORDER BY played_at DESC LIMIT 5000)",
            [],
        );
        let _ = self.conn.execute(
            "DELETE FROM negative_search_cache WHERE expires_at < ?1",
            params![now_unix()],
        );
        let _ = self.conn.execute(
            "DELETE FROM lyrics_cache WHERE pair_key NOT IN (SELECT pair_key FROM lyrics_cache ORDER BY updated_at DESC LIMIT 800)",
            [],
        );
        let _ = self.conn.execute(
            "DELETE FROM track_similar_edges WHERE seed_key NOT IN (SELECT seed_key FROM track_similar_edges GROUP BY seed_key ORDER BY MAX(updated_at) DESC LIMIT 200)",
            [],
        );
        let _ = self.conn.execute(
            "DELETE FROM artist_similar_edges WHERE seed_artist_id NOT IN (SELECT seed_artist_id FROM artist_similar_edges GROUP BY seed_artist_id ORDER BY MAX(updated_at) DESC LIMIT 400)",
            [],
        );
        let _ = self.conn.execute(
            "DELETE FROM artist_meta_cache WHERE artist_id NOT IN (SELECT artist_id FROM artist_meta_cache ORDER BY updated_at DESC LIMIT 2000)",
            [],
        );
        let cutoff_60d = now_unix().saturating_sub(60 * 86_400);
        let _ = self.conn.execute(
            "DELETE FROM tracks WHERE key NOT IN (
                SELECT key FROM tracks ORDER BY updated_at DESC LIMIT 4000
            )
            AND local_path IS NULL
            AND key NOT IN (SELECT track_key FROM likes)
            AND key NOT IN (SELECT track_key FROM dislikes)
            AND key NOT IN (SELECT track_key FROM cache_entries)
            AND key NOT IN (SELECT track_key FROM track_playtime)
            AND key NOT IN (SELECT track_key FROM play_history WHERE played_at >= ?1)",
            params![cutoff_60d],
        );
        Ok(())
    }

    fn backfill_blocked_artist_ids(&self) {
        let rows: Vec<(String, String)> = {
            let Ok(mut stmt) = self
                .conn
                .prepare("SELECT artist_norm, artist_name FROM blocked_artists WHERE artist_id = ''")
            else {
                return;
            };
            let Ok(iter) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) else {
                return;
            };
            iter.flatten().collect()
        };
        if rows.is_empty() {
            return;
        }
        let track_artists: Vec<(String, String)> = {
            let Ok(mut stmt) = self
                .conn
                .prepare("SELECT artist, artist_id FROM tracks WHERE artist_id != '' LIMIT 8000")
            else {
                return;
            };
            let Ok(iter) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) else {
                return;
            };
            iter.flatten().collect()
        };
        let mut norm_to_id: HashMap<String, String> = HashMap::new();
        for (artist, aid) in track_artists {
            if let Some(primary) = artist_names_norm(&artist).into_iter().next() {
                norm_to_id.entry(primary).or_insert(aid);
            }
        }
        for (norm, name) in rows {
            let aid = norm_to_id
                .get(&norm)
                .or_else(|| {
                    artist_names_norm(&name)
                        .into_iter()
                        .next()
                        .and_then(|n| norm_to_id.get(&n))
                });
            if let Some(id) = aid {
                let _ = self.conn.execute(
                    "UPDATE blocked_artists SET artist_id = ?2 WHERE artist_norm = ?1",
                    params![norm, id],
                );
            }
        }
    }

    pub fn upsert_tracks_batch(&self, tracks: &[Track]) -> rusqlite::Result<()> {
        if tracks.is_empty() {
            return Ok(());
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)?;
        for t in tracks {
            let _ = self.upsert_track(t);
        }
        tx.commit()
    }

    fn repair_taste_weights(&self) {
        let liked_pairs: Vec<(String, String, i32)> = {
            let Ok(mut stmt) = self.conn.prepare(
                "SELECT t.artist, t.genre, l.origin FROM likes l JOIN tracks t ON t.key = l.track_key",
            ) else {
                return;
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                ))
            }) else {
                return;
            };
            rows.flatten().collect()
        };
        let mut liked_genres: HashSet<String> = HashSet::new();
        for (artist, genre, origin) in liked_pairs {
            let gn = normalize_text(&genre);
            if !gn.is_empty() {
                liked_genres.insert(gn);
            }
            if origin == 1 {
                let _ = self.bump_artist_weight(&artist, 2.0);
                let _ = self.bump_genre_weight(&genre, 0.8);
            }
        }
        for gn in liked_genres {
            let _ = self.conn.execute(
                "UPDATE genre_weights SET weight = 0.5 WHERE genre_norm = ?1 AND weight < 0.5",
                params![gn],
            );
        }
        let _ = self.conn.execute(
            "UPDATE genre_weights SET weight = -2.0 WHERE weight < -2.0",
            [],
        );
    }

    pub fn import_likes_batch(&self, tracks: &[Track], origin: i32) -> rusqlite::Result<usize> {
        if tracks.is_empty() {
            return Ok(0);
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let mut order = self.next_like_order();
        let mut count = 0usize;
        for t in tracks {
            let existed: bool = tx
                .query_row(
                    "SELECT 1 FROM likes WHERE track_key = ?1 LIMIT 1",
                    params![t.key],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if self.upsert_track(t).is_ok() {
                if !existed {
                    let _ = tx.execute(
                        "INSERT INTO likes (track_key, liked_at, sort_order, origin) VALUES (?1, ?2, ?3, ?4)",
                        params![t.key, now_unix(), order, origin],
                    );
                    let _ = tx.execute("DELETE FROM dislikes WHERE track_key = ?1", params![t.key]);
                    let _ = self.bump_artist_weight(&t.artist, 2.0);
                    let _ = self.bump_genre_weight(&t.genre, 0.8);
                    order += 1;
                    count += 1;
                }
            }
        }
        tx.commit()?;
        Ok(count)
    }

    pub fn upsert_track(&self, t: &Track) -> rusqlite::Result<()> {
        let wf_owned;
        let wf: &str = if t.waveform_48.is_empty() {
            "[]"
        } else {
            wf_owned = serde_json::to_string(&t.waveform_48).unwrap_or_else(|_| "[]".to_string());
            &wf_owned
        };
        let mut stmt = self.conn.prepare_cached(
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
        )?;
        stmt.execute(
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
        let wf_owned;
        let wf: &str = if wf_48.is_empty() {
            "[]"
        } else {
            wf_owned = serde_json::to_string(wf_48).unwrap_or_else(|_| "[]".to_string());
            &wf_owned
        };
        if let Ok(mut stmt) = self.conn.prepare_cached(
            "UPDATE tracks SET
                waveform_json = ?2,
                loudness_gain = ?3,
                duration_secs = CASE WHEN ?4 > 0 THEN ?4 ELSE duration_secs END
             WHERE key = ?1",
        ) {
            let _ = stmt.execute(params![key, wf, gain, duration_secs]);
        }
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
        let norms = artist_names_norm(artist);
        if norms.is_empty() {
            return Ok(());
        }
        for norm in norms {
            self.conn.execute(
                "INSERT INTO artist_weights (artist_norm, weight) VALUES (?1, ?2)
                 ON CONFLICT(artist_norm) DO UPDATE SET weight = MAX(-50.0, MIN(30.0, weight + excluded.weight))",
                params![norm, delta],
            )?;
        }
        Ok(())
    }

    pub fn bump_genre_weight(&self, genre: &str, delta: f32) -> rusqlite::Result<()> {
        let norm = normalize_text(genre);
        if norm.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO genre_weights (genre_norm, weight) VALUES (?1, ?2)
             ON CONFLICT(genre_norm) DO UPDATE SET weight = MAX(-2.0, MIN(4.0, weight + excluded.weight))",
            params![norm, delta],
        )?;
        Ok(())
    }

    pub fn record_play_return_id(&self, key: &str, from_search: bool) -> i64 {
        if self
            .conn
            .execute(
                "INSERT INTO play_history (track_key, played_at, listened_secs, skipped_early, from_search)
                 VALUES (?1, ?2, 0, 0, ?3)",
                params![key, now_unix(), from_search as i32],
            )
            .is_ok()
        {
            self.conn.last_insert_rowid()
        } else {
            0
        }
    }

    pub fn finalize_play(&self, row_id: i64, listened_secs: i32, skipped_early: bool) {
        if row_id <= 0 {
            return;
        }
        let secs = listened_secs.max(0);
        let Ok(tx) = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate) else {
            return;
        };
        if secs <= 0 && !skipped_early {
            let _ = tx.execute("DELETE FROM play_history WHERE id = ?1", params![row_id]);
            let _ = tx.commit();
            return;
        }
        let tk: Option<String> = tx
            .query_row(
                "SELECT track_key FROM play_history WHERE id = ?1",
                params![row_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        let _ = tx.execute(
            "UPDATE play_history SET listened_secs = ?2, skipped_early = ?3 WHERE id = ?1",
            params![row_id, secs, skipped_early as i32],
        );
        if secs > 0 {
            if let Some(track_key) = tk {
                let _ = tx.execute(
                    "INSERT INTO track_playtime (track_key, total_secs, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(track_key) DO UPDATE SET
                         total_secs = track_playtime.total_secs + excluded.total_secs,
                         updated_at = MAX(track_playtime.updated_at, excluded.updated_at)",
                    params![track_key, secs as i64, now_unix()],
                );
            }
        }
        let _ = tx.commit();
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
        let _ = self.conn.execute("DELETE FROM play_history WHERE from_search = 1", []);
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
        let mut stmt = self
            .conn
            .prepare_cached("SELECT file_path FROM cache_entries WHERE track_key = ?1")
            .ok()?;
        stmt.query_row(params![track_key], |r| r.get::<_, String>(0))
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
        if let Ok(mut stmt) = self
            .conn
            .prepare_cached("UPDATE cache_entries SET last_accessed = ?2 WHERE track_key = ?1")
        {
            let _ = stmt.execute(params![track_key, now_unix()]);
        }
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

    pub fn checkpoint_wal(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;");
    }

    pub fn shrink_for_tray(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    pub fn checkpoint_wal_passive(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }

    pub fn get_cached_lyrics(&self, pair_key: &str) -> Option<LyricsPayload> {
        let json: String = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT payload_json FROM lyrics_cache WHERE pair_key = ?1")
                .ok()?;
            stmt.query_row(params![pair_key], |r| r.get(0))
                .optional()
                .ok()??
        };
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
        let mut stmt = self
            .conn
            .prepare_cached("SELECT v FROM settings WHERE k = ?1")
            .ok()?;
        stmt.query_row(params![k], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_setting(&self, k: &str, v: &str) {
        if let Ok(mut stmt) = self
            .conn
            .prepare_cached("INSERT OR REPLACE INTO settings (k, v) VALUES (?1, ?2)")
        {
            let _ = stmt.execute(params![k, v]);
        }
    }

    pub fn get_bool_setting(&self, k: &str, default: bool) -> bool {
        self.get_setting(k)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(default)
    }

    pub fn set_bool_setting(&self, k: &str, v: bool) {
        self.set_setting(k, if v { "1" } else { "0" });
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
        if track_keys.is_empty() {
            return;
        }
        let now = now_unix();
        if let Ok(tx) = self.conn.unchecked_transaction() {
            for key in track_keys {
                let _ = tx.execute(
                    "INSERT OR REPLACE INTO wave_history (track_key, session_id, shown_at) VALUES (?1, ?2, ?3)",
                    params![key, session_id, now],
                );
            }
            let _ = tx.commit();
        }
    }

    pub fn prune_old_wave_history(&self, max_age_secs: i64) {
        let cutoff = now_unix().saturating_sub(max_age_secs.max(3600));
        let _ = self
            .conn
            .execute("DELETE FROM wave_history WHERE shown_at < ?1", params![cutoff]);
    }

    pub fn recent_cooldown_tracks(
        &self,
        played_max_age_secs: i64,
        played_limit: usize,
        shown_max_age_secs: i64,
        shown_limit: usize,
    ) -> (HashSet<String>, HashSet<String>) {
        let played_cutoff = now_unix().saturating_sub(played_max_age_secs.max(0));
        let shown_cutoff = now_unix().saturating_sub(shown_max_age_secs.max(0));
        let mut keys = HashSet::new();
        let mut pairs = HashSet::new();
        let p_lim = played_limit.max(1) as i64;
        let s_lim = shown_limit.max(1) as i64;
        if let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT t.key, t.title, t.artist FROM play_history p
             JOIN tracks t ON t.key = p.track_key
             WHERE p.played_at >= ?1
             ORDER BY p.played_at DESC
             LIMIT ?2",
        ) {
            if let Ok(rows) = stmt.query_map(params![played_cutoff, p_lim], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (k, title, artist) in rows.flatten() {
                    keys.insert(k);
                    let pk = crate::models::canonical_pair_key(&title, &artist);
                    if !pk.is_empty() {
                        pairs.insert(pk);
                    }
                }
            }
        }
        if let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT t.key, t.title, t.artist FROM wave_history w
             JOIN tracks t ON t.key = w.track_key
             WHERE w.shown_at >= ?1
             ORDER BY w.shown_at DESC
             LIMIT ?2",
        ) {
            if let Ok(rows) = stmt.query_map(params![shown_cutoff, s_lim], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (k, title, artist) in rows.flatten() {
                    keys.insert(k);
                    let pk = crate::models::canonical_pair_key(&title, &artist);
                    if !pk.is_empty() {
                        pairs.insert(pk);
                    }
                }
            }
        }
        (keys, pairs)
    }

    pub fn recent_wave_shown_timestamps(&self, max_age_secs: i64) -> HashMap<String, i64> {
        let cutoff = now_unix().saturating_sub(max_age_secs.max(0));
        let mut out: HashMap<String, i64> = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT track_key, MAX(shown_at) FROM wave_history WHERE shown_at >= ?1 GROUP BY track_key",
        ) {
            if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                for (k, ts) in rows.flatten() {
                    out.entry(k)
                        .and_modify(|prev| {
                            if ts > *prev {
                                *prev = ts;
                            }
                        })
                        .or_insert(ts);
                }
            }
        }
        if let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT track_key, MAX(played_at) FROM play_history WHERE played_at >= ?1 GROUP BY track_key",
        ) {
            if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                for (k, ts) in rows.flatten() {
                    out.entry(k)
                        .and_modify(|prev| {
                            if ts > *prev {
                                *prev = ts;
                            }
                        })
                        .or_insert(ts);
                }
            }
        }
        out
    }

    pub fn wave_seen_in_previous_sessions(&self, current_session_id: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        let cutoff = now_unix().saturating_sub(8 * 3600);
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT DISTINCT track_key FROM wave_history WHERE session_id != ?1 AND shown_at >= ?2",
        ) {
            if let Ok(rows) = stmt.query_map(params![current_session_id, cutoff], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.insert(r);
                }
            }
        }
        out
    }

    pub fn delete_wave_cat_cache_all(&self) {
        let _ = self.conn.execute("DELETE FROM wave_cat_cache", []);
    }

    pub fn save_wave_cat_cache(&self, category_id: &str, keys: &[String]) {
        if category_id.is_empty() || category_id == "forgotten" || category_id.starts_with("track:") || keys.is_empty() {
            return;
        }
        let capped: Vec<&String> = keys.iter().take(36).collect();
        if let Ok(json) = serde_json::to_string(&capped) {
            let _ = self.conn.execute(
                "INSERT OR REPLACE INTO wave_cat_cache (category_id, track_keys_json, fetched_at) VALUES (?1, ?2, ?3)",
                params![category_id, json, now_unix()],
            );
        }
    }

    pub fn load_all_wave_cat_cache(&self, max_age_secs: i64) -> HashMap<String, Vec<String>> {
        let cutoff = now_unix().saturating_sub(max_age_secs.max(60));
        let mut out = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT category_id, track_keys_json FROM wave_cat_cache WHERE fetched_at >= ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (cid, raw) in rows.flatten() {
                    if let Ok(keys) = serde_json::from_str::<Vec<String>>(&raw) {
                        if !keys.is_empty() {
                            out.insert(cid, keys);
                        }
                    }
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
        let blocked = self.blocked_artists();
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.artist_id, t.artist, COUNT(*) AS cnt
             FROM likes l
             JOIN tracks t ON t.key = l.track_key
             WHERE t.artist_id != '' AND t.artist != '' AND t.artist != 'Локальный файл' AND t.artist != 'Unknown'
             GROUP BY t.artist_id
             ORDER BY cnt DESC, MAX(l.liked_at) DESC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (aid, artist) in rows.flatten() {
                    if crate::models::is_artist_blocked_for_wave(&artist, &blocked) {
                        continue;
                    }
                    out.push((aid, artist));
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
        out
    }

    pub fn block_artist_with_id(&self, artist_name: &str, artist_id: &str) -> rusqlite::Result<()> {
        let norm = artist_names_norm(artist_name)
            .into_iter()
            .next()
            .unwrap_or_else(|| normalize_text(artist_name));
        if norm.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO blocked_artists (artist_norm, artist_name, blocked_at, artist_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![norm, artist_name.trim(), now_unix(), artist_id.trim()],
        )?;
        self.bump_artist_weight(&norm, -50.0)?;
        tx.commit()
    }

    pub fn save_artist_similar_edges_batch(&self, edges: &[(String, Vec<String>)]) {
        if edges.is_empty() {
            return;
        }
        let now = now_unix();
        if let Ok(tx) = self.conn.unchecked_transaction() {
            for (seed_id, neighbors) in edges {
                if seed_id.is_empty() || neighbors.is_empty() {
                    continue;
                }
                for (rank, nid) in neighbors.iter().take(40).enumerate() {
                    if nid.is_empty() || nid == seed_id {
                        continue;
                    }
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO artist_similar_edges (seed_artist_id, neighbor_artist_id, rank, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![seed_id, nid, rank as i32, now],
                    );
                }
            }
            let _ = tx.commit();
        }
    }

    pub fn save_artist_meta_batch(&self, metas: &[(String, i64, Vec<String>)]) {
        if metas.is_empty() {
            return;
        }
        let now = now_unix();
        if let Ok(tx) = self.conn.unchecked_transaction() {
            for (aid, listeners, top_keys) in metas {
                if aid.is_empty() {
                    continue;
                }
                let json = serde_json::to_string(top_keys).unwrap_or_else(|_| "[]".to_string());
                let _ = tx.execute(
                    "INSERT OR REPLACE INTO artist_meta_cache (artist_id, listeners, top_keys_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![aid, *listeners, json, now],
                );
            }
            let _ = tx.commit();
        }
    }

    pub fn load_artist_meta_cache(&self, max_age_secs: i64) -> HashMap<String, (i64, Vec<String>)> {
        let cutoff = now_unix().saturating_sub(max_age_secs.max(60));
        let mut out = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT artist_id, listeners, top_keys_json FROM artist_meta_cache WHERE updated_at >= ?1 AND listeners >= 0",
        ) {
            if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (aid, listeners, json) in rows.flatten() {
                    let top_keys: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
                    out.insert(aid, (listeners, top_keys));
                }
            }
        }
        out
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
        let mut dislike_counts: HashMap<String, usize> = HashMap::new();
        let mut like_counts: HashMap<String, usize> = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT t.artist FROM dislikes d JOIN tracks t ON t.key = d.track_key",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    for part in artist_names_norm(&r) {
                        *dislike_counts.entry(part).or_insert(0) += 1;
                    }
                }
            }
        }
        if !dislike_counts.is_empty() {
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT t.artist FROM likes l JOIN tracks t ON t.key = l.track_key",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for r in rows.flatten() {
                        for part in artist_names_norm(&r) {
                            *like_counts.entry(part).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        dislike_counts
            .into_iter()
            .filter(|(k, d)| *d >= 2 && *d > like_counts.get(k).copied().unwrap_or(0))
            .map(|(k, _)| k)
            .collect()
    }

    pub fn save_similar_edges(&self, seed_key: &str, neighbor_keys: &[String]) {
        if seed_key.is_empty() || neighbor_keys.is_empty() {
            return;
        }
        let now = now_unix();
        if let Ok(tx) = self.conn.unchecked_transaction() {
            let _ = tx.execute(
                "DELETE FROM track_similar_edges WHERE seed_key = ?1",
                params![seed_key],
            );
            for (rank, nk) in neighbor_keys.iter().take(40).enumerate() {
                if nk.is_empty() || nk == seed_key {
                    continue;
                }
                let _ = tx.execute(
                    "INSERT OR REPLACE INTO track_similar_edges (seed_key, neighbor_key, rank, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![seed_key, nk, rank as i32, now],
                );
            }
            let _ = tx.commit();
        }
    }

    pub fn save_similar_edges_batch(&self, edges: &[(String, Vec<String>)]) {
        if edges.is_empty() {
            return;
        }
        let now = now_unix();
        if let Ok(tx) = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate) {
            for (seed_key, neighbor_keys) in edges {
                if seed_key.is_empty() || neighbor_keys.is_empty() {
                    continue;
                }
                let _ = tx.execute(
                    "DELETE FROM track_similar_edges WHERE seed_key = ?1",
                    params![seed_key],
                );
                for (rank, nk) in neighbor_keys.iter().take(40).enumerate() {
                    if nk.is_empty() || nk == seed_key {
                        continue;
                    }
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO track_similar_edges (seed_key, neighbor_key, rank, updated_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![seed_key, nk, rank as i32, now],
                    );
                }
            }
            let _ = tx.commit();
        }
    }

    pub fn similar_neighbors_for_key(&self, seed_key: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        if seed_key.is_empty() {
            return out;
        }
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT neighbor_key FROM track_similar_edges WHERE seed_key = ?1 AND rank < 20")
        {
            if let Ok(rows) = stmt.query_map(params![seed_key], |r| r.get::<_, String>(0)) {
                for nk in rows.flatten() {
                    out.insert(nk);
                }
            }
        }
        out
    }

    pub fn load_taste_profile(&self) -> TasteProfile {
        let now = now_unix();
        let cutoff = now.saturating_sub(180 * 86_400);
        let blocked = self.blocked_artists();
        let mut artist_raw: HashMap<String, f32> = HashMap::new();
        let mut genre_raw: HashMap<String, f32> = HashMap::new();
        let mut liked_genres_set: HashSet<String> = HashSet::new();
        let mut allowed_niche_genres: HashSet<String> = HashSet::new();
        let mut niche_long_tracks: HashMap<String, HashSet<String>> = HashMap::new();
        let mut track_raw: HashMap<String, f32> = HashMap::new();
        let mut liked_keys: HashSet<String> = HashSet::new();
        let mut disliked_keys: HashSet<String> = HashSet::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT track_key FROM dislikes") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for tk in rows.flatten() {
                    disliked_keys.insert(tk);
                }
            }
        }
        let mut pos_seed_strength: HashMap<String, f32> = HashMap::new();
        let mut neg_seed_strength: HashMap<String, f32> = HashMap::new();
        let mut seed_candidates: HashMap<String, (f32, String, String, String)> = HashMap::new();
        let mut neg_seed_candidates: Vec<(f32, String, String)> = Vec::new();
        let mut pos_artist_seed_weights: HashMap<String, (f32, String)> = HashMap::new();
        let mut neg_artist_seed_weights: HashMap<String, f32> = HashMap::new();
        let mut search_tokens: HashSet<String> = HashSet::new();
        let mut track_meta: HashMap<String, SemanticMeta> = HashMap::new();

        let decay = |ts: i64| -> f32 {
            let age_days = (now.saturating_sub(ts) as f32 / 86_400.0).max(0.0);
            let w = 0.5_f32.powf(age_days / 45.0);
            if w < 0.02 { 0.0 } else { w }
        };

        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT query FROM search_history ORDER BY searched_at DESC LIMIT 40",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for q in rows.flatten() {
                    let qn = normalize_text(&q);
                    if qn.chars().count() >= 3 {
                        search_tokens.insert(qn.clone());
                        for part in qn.split_whitespace() {
                            if part.chars().count() >= 3 && !is_semantic_stopword(part) {
                                search_tokens.insert(part.to_string());
                            }
                        }
                    }
                }
            }
        }

        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT l.track_key, l.liked_at, t.source, t.source_id, t.artist_id, t.artist,
                    t.genre, t.title, t.version, t.album, t.label, t.explicit, t.release_year, t.duration_secs
             FROM likes l JOIN tracks t ON t.key = l.track_key",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    SemanticMeta {
                        pair_key: crate::models::canonical_pair_key(
                            &r.get::<_, String>(7)?,
                            &r.get::<_, String>(5)?,
                        ),
                        title: r.get::<_, String>(7)?,
                        version: r.get::<_, String>(8)?,
                        album: r.get::<_, String>(9)?,
                        label: r.get::<_, String>(10)?,
                        genre: r.get::<_, String>(6)?,
                        explicit: r.get::<_, i32>(11)? != 0,
                        release_year: r.get::<_, i32>(12)?,
                        duration_secs: r.get::<_, i32>(13)?,
                    },
                ))
            }) {
                for (tk, liked_at, src, sid, aid, artist, genre, meta) in rows.flatten() {
                    let w = decay(liked_at).max(0.75);
                    liked_keys.insert(tk.clone());
                    *track_raw.entry(tk.clone()).or_insert(0.0) += 2.0 * w;
                    *pos_seed_strength.entry(tk.clone()).or_insert(0.0) += 2.0 * w;
                    for an in artist_names_norm(&artist) {
                        *artist_raw.entry(an).or_insert(0.0) += 2.0 * w;
                    }
                    let gn = normalize_text(&genre);
                    if !gn.is_empty() {
                        liked_genres_set.insert(gn.clone());
                        allowed_niche_genres.insert(gn.clone());
                        *genre_raw.entry(gn).or_insert(0.0) += 1.0 * w;
                    }
                    if !aid.is_empty()
                        && !crate::models::is_artist_blocked_for_wave(&artist, &blocked)
                    {
                        let e = pos_artist_seed_weights
                            .entry(aid.clone())
                            .or_insert_with(|| (0.0, artist.clone()));
                        e.0 += 2.0 * w;
                    }
                    track_meta.entry(tk.clone()).or_insert(meta);
                    if src == "yandex"
                        && !sid.is_empty()
                        && !crate::models::is_artist_blocked_for_wave(&artist, &blocked)
                    {
                        let entry = seed_candidates
                            .entry(tk)
                            .or_insert_with(|| (0.0, sid, aid, artist));
                        entry.0 += 3.0 + w;
                    }
                }
            }
        }

        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT p.track_key, p.played_at, p.listened_secs, p.from_search,
                    t.duration_secs, t.source, t.source_id, t.artist_id, t.artist,
                    t.genre, t.title, t.version, t.album, t.label, t.explicit, t.release_year
             FROM play_history p JOIN tracks t ON t.key = p.track_key
             WHERE p.played_at >= ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i32>(2)?,
                    r.get::<_, i32>(3)? != 0,
                    r.get::<_, i32>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    SemanticMeta {
                        pair_key: crate::models::canonical_pair_key(
                            &r.get::<_, String>(10)?,
                            &r.get::<_, String>(8)?,
                        ),
                        title: r.get::<_, String>(10)?,
                        version: r.get::<_, String>(11)?,
                        album: r.get::<_, String>(12)?,
                        label: r.get::<_, String>(13)?,
                        genre: r.get::<_, String>(9)?,
                        explicit: r.get::<_, i32>(14)? != 0,
                        release_year: r.get::<_, i32>(15)?,
                        duration_secs: r.get::<_, i32>(4)?,
                    },
                ))
            }) {
                for (tk, played_at, listened, from_search, dur, src, sid, aid, artist, genre, meta) in rows.flatten() {
                    let w = decay(played_at);
                    if w <= 0.0 {
                        continue;
                    }
                    let is_blk = crate::models::is_artist_blocked_for_wave(&artist, &blocked);
                    if is_blk || disliked_keys.contains(&tk) {
                        continue;
                    }
                    let is_finish = dur > 0 && (listened as f32) >= (dur as f32) * 0.8;
                    let base = if from_search {
                        if listened < 20 {
                            continue;
                        }
                        1.6 + if is_finish { 0.8 } else { 0.0 }
                    } else if is_finish {
                        2.0
                    } else if listened >= 30 {
                        let frac = if dur > 0 {
                            (listened as f32 / dur as f32).clamp(0.0, 1.0)
                        } else {
                            0.45
                        };
                        let t = ((frac - 0.15) / 0.65).clamp(0.0, 1.0);
                        t * t * 1.5
                    } else {
                        continue;
                    };
                    let delta = base * w;
                    *track_raw.entry(tk.clone()).or_insert(0.0) += delta;
                    for an in artist_names_norm(&artist) {
                        *artist_raw.entry(an).or_insert(0.0) += delta;
                    }
                    let gn = normalize_text(&genre);
                    if !gn.is_empty() {
                        *genre_raw.entry(gn.clone()).or_insert(0.0) += delta * if from_search { 0.5 } else { 0.35 };
                        if from_search && listened >= 60 {
                            allowed_niche_genres.insert(gn);
                        } else if listened >= 180 {
                            let set = niche_long_tracks.entry(gn.clone()).or_default();
                            set.insert(tk.clone());
                            if set.len() >= 2 {
                                allowed_niche_genres.insert(gn);
                            }
                        }
                    }
                    if !aid.is_empty() {
                        let e = pos_artist_seed_weights
                            .entry(aid.clone())
                            .or_insert_with(|| (0.0, artist.clone()));
                        e.0 += delta * 0.8;
                    }
                    if from_search || is_finish || listened >= 180 {
                        track_meta.entry(tk.clone()).or_insert(meta);
                    }
                    if (from_search || base >= 1.5) && src == "yandex" && !sid.is_empty() {
                        let entry = seed_candidates
                            .entry(tk)
                            .or_insert_with(|| (0.0, sid, aid, artist));
                        entry.0 += delta;
                    }
                }
            }
        }

        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT d.track_key, t.source, t.source_id, t.artist_id, t.artist, t.genre,
                    t.title, t.version, t.album, t.label, t.explicit, t.release_year, t.duration_secs
             FROM dislikes d JOIN tracks t ON t.key = d.track_key",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    SemanticMeta {
                        pair_key: crate::models::canonical_pair_key(
                            &r.get::<_, String>(6)?,
                            &r.get::<_, String>(4)?,
                        ),
                        title: r.get::<_, String>(6)?,
                        version: r.get::<_, String>(7)?,
                        album: r.get::<_, String>(8)?,
                        label: r.get::<_, String>(9)?,
                        genre: r.get::<_, String>(5)?,
                        explicit: r.get::<_, i32>(10)? != 0,
                        release_year: r.get::<_, i32>(11)?,
                        duration_secs: r.get::<_, i32>(12)?,
                    },
                ))
            }) {
                for (tk, src, sid, aid, artist, genre, meta) in rows.flatten() {
                    disliked_keys.insert(tk.clone());
                    pos_seed_strength.remove(&tk);
                    seed_candidates.remove(&tk);
                    *track_raw.entry(tk.clone()).or_insert(0.0) -= 5.0;
                    for an in artist_names_norm(&artist) {
                        *artist_raw.entry(an).or_insert(0.0) -= 1.2;
                    }
                    let gn = normalize_text(&genre);
                    if !gn.is_empty() && !liked_genres_set.contains(&gn) {
                        *genre_raw.entry(gn).or_insert(0.0) -= 0.5;
                    }
                    if !aid.is_empty() {
                        *neg_artist_seed_weights.entry(aid).or_insert(0.0) += 3.5;
                    }
                    *neg_seed_strength.entry(tk.clone()).or_insert(0.0) = 6.0;
                    track_meta.insert(tk.clone(), meta);
                    if src == "yandex" && !sid.is_empty() {
                        neg_seed_candidates.push((6.0, tk, sid));
                    }
                }
            }
        }

        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT artist_id, artist_norm FROM blocked_artists")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (aid, anorm) in rows.flatten() {
                    if !aid.is_empty() {
                        *neg_artist_seed_weights.entry(aid.clone()).or_insert(0.0) += 6.0;
                        if let Ok(Some((tk, sid))) = self
                            .conn
                            .query_row(
                                "SELECT key, source_id FROM tracks WHERE artist_id = ?1 AND source = 'yandex' AND source_id != '' LIMIT 1",
                                params![aid],
                                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                            )
                            .optional()
                        {
                            neg_seed_candidates.push((5.0, tk, sid));
                        }
                    } else if !anorm.is_empty() {
                        *artist_raw.entry(anorm).or_insert(0.0) -= 10.0;
                    }
                }
            }
        }

        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT tp.track_key, tp.total_secs, t.source, t.source_id, t.artist_id, t.artist,
                    t.genre, t.title, t.version, t.album, t.label, t.explicit, t.release_year, t.duration_secs
             FROM track_playtime tp JOIN tracks t ON t.key = tp.track_key
             WHERE tp.total_secs >= 180
             ORDER BY tp.total_secs DESC
             LIMIT 64",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    SemanticMeta {
                        pair_key: crate::models::canonical_pair_key(
                            &r.get::<_, String>(7)?,
                            &r.get::<_, String>(5)?,
                        ),
                        title: r.get::<_, String>(7)?,
                        version: r.get::<_, String>(8)?,
                        album: r.get::<_, String>(9)?,
                        label: r.get::<_, String>(10)?,
                        genre: r.get::<_, String>(6)?,
                        explicit: r.get::<_, i32>(11)? != 0,
                        release_year: r.get::<_, i32>(12)?,
                        duration_secs: r.get::<_, i32>(13)?,
                    },
                ))
            }) {
                for (tk, secs, src, sid, aid, artist, genre, meta) in rows.flatten() {
                    if disliked_keys.contains(&tk)
                        || crate::models::is_artist_blocked_for_wave(&artist, &blocked)
                    {
                        continue;
                    }
                    let gn = normalize_text(&genre);
                    if !gn.is_empty() && (liked_keys.contains(&tk) || secs >= 600) {
                        allowed_niche_genres.insert(gn);
                    }
                    let hour_boost = ((secs as f32 / 3600.0) * 5.0).min(50.0);
                    *pos_seed_strength.entry(tk.clone()).or_insert(0.0) += hour_boost;
                    if !aid.is_empty() {
                        let e = pos_artist_seed_weights
                            .entry(aid.clone())
                            .or_insert_with(|| (0.0, artist.clone()));
                        e.0 += hour_boost * 0.4;
                    }
                    track_meta.entry(tk.clone()).or_insert(meta);
                    if src == "yandex" && !sid.is_empty() {
                        let entry = seed_candidates
                            .entry(tk)
                            .or_insert_with(|| (0.0, sid, aid, artist));
                        entry.0 += hour_boost;
                    }
                }
            }
        }

        let mut cached_similar_seeds: HashSet<String> = HashSet::new();
        let mut pos_edge_max: HashMap<String, f32> = HashMap::new();
        let mut pos_edge_sum: HashMap<String, f32> = HashMap::new();
        let mut neg_similar_penalty: HashMap<String, f32> = HashMap::new();
        let mut neg_similar_keys: HashSet<String> = HashSet::new();
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT seed_key, neighbor_key, rank FROM track_similar_edges")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                ))
            }) {
                for (sk, nk, rank) in rows.flatten() {
                    cached_similar_seeds.insert(sk.clone());
                    if let Some(&ps) = pos_seed_strength.get(&sk) {
                        let rf = (1.0 - (rank.max(0) as f32) * 0.015).clamp(0.55, 1.0);
                        let b = ps * rf;
                        let mx = pos_edge_max.entry(nk.clone()).or_insert(0.0);
                        if b > *mx {
                            *mx = b;
                        }
                        *pos_edge_sum.entry(nk.clone()).or_insert(0.0) += b;
                    }
                    if let Some(&ns) = neg_seed_strength.get(&sk) {
                        let rf = (1.0 - (rank.max(0) as f32) * 0.02).clamp(0.45, 1.0);
                        let pen = -(ns * rf);
                        let cur = neg_similar_penalty.entry(nk.clone()).or_insert(0.0);
                        if pen < *cur {
                            *cur = pen;
                        }
                        if ns >= 5.0 && rank < 20 {
                            neg_similar_keys.insert(nk);
                        }
                    }
                }
            }
        }
        let pos_similar_boost: HashMap<String, f32> = pos_edge_sum
            .into_iter()
            .map(|(k, sum)| {
                let mx = pos_edge_max.get(&k).copied().unwrap_or(0.0);
                let combined = (mx + (sum - mx).max(0.0) * 0.35).min(60.0);
                (k, combined)
            })
            .collect();
        let neg_similar_penalty: HashMap<String, f32> = neg_similar_penalty
            .into_iter()
            .map(|(k, v)| (k, v.max(-12.0)))
            .collect();

        let mut cached_artist_seeds: HashSet<String> = HashSet::new();
        let mut pos_artist_affinity: HashMap<String, f32> = HashMap::new();
        let mut neg_artist_affinity: HashMap<String, f32> = HashMap::new();
        let mut neg_overlap_count: HashMap<String, usize> = HashMap::new();
        if let Ok(mut stmt) = self
            .conn
            .prepare("SELECT seed_artist_id, neighbor_artist_id, rank FROM artist_similar_edges")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                ))
            }) {
                for (sa, na, rank) in rows.flatten() {
                    cached_artist_seeds.insert(sa.clone());
                    if let Some((pw, _)) = pos_artist_seed_weights.get(&sa) {
                        let rf = (1.0 - (rank.max(0) as f32) * 0.02).clamp(0.4, 1.0);
                        let add = (*pw * rf).min(6.0);
                        let cur = pos_artist_affinity.entry(na.clone()).or_insert(0.0);
                        *cur = (*cur + add * 0.65).min(18.0);
                    }
                    if let Some(&nw) = neg_artist_seed_weights.get(&sa) {
                        let rf = (1.0 - (rank.max(0) as f32) * 0.02).clamp(0.45, 1.0);
                        let pen = (nw * rf).min(7.0);
                        let cur = neg_artist_affinity.entry(na.clone()).or_insert(0.0);
                        *cur = (*cur + pen).min(20.0);
                        if nw >= 3.5 && rank < 25 {
                            *neg_overlap_count.entry(na).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        let hard_neg_artist_ids: HashSet<String> = neg_overlap_count
            .into_iter()
            .filter(|(aid, cnt)| *cnt >= 2 && pos_artist_affinity.get(aid).copied().unwrap_or(0.0) < 2.0)
            .map(|(aid, _)| aid)
            .collect();

        let mut listener_samples: Vec<i64> = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT DISTINCT m.listeners FROM artist_meta_cache m
             JOIN tracks t ON t.artist_id = m.artist_id
             JOIN likes l ON l.track_key = t.key
             WHERE m.listeners > 0",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, i64>(0)) {
                for l in rows.flatten() {
                    listener_samples.push(l);
                }
            }
        }
        let user_median_listeners = if listener_samples.len() >= 3 {
            listener_samples.sort_unstable();
            listener_samples[listener_samples.len() / 2]
        } else {
            100_000
        };

        let mut top_pos_artists: Vec<(f32, String, String)> = pos_artist_seed_weights
            .into_iter()
            .map(|(aid, (w, name))| (w, aid, name))
            .collect();
        top_pos_artists.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let top_pos_artist_ids: Vec<(String, String)> = top_pos_artists
            .into_iter()
            .take(16)
            .map(|(_, aid, name)| (aid, name))
            .collect();

        let mut neg_art_ranked: Vec<(f32, String)> = neg_artist_seed_weights
            .into_iter()
            .filter(|(aid, _)| !cached_artist_seeds.contains(aid))
            .map(|(aid, w)| (w, aid))
            .collect();
        neg_art_ranked.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let neg_artist_ids_to_enrich: Vec<String> = neg_art_ranked
            .into_iter()
            .take(12)
            .map(|(_, aid)| aid)
            .collect();

        let artist_scores: HashMap<String, f32> = artist_raw
            .into_iter()
            .map(|(k, v)| (k, saturate_score(v)))
            .collect();
        let max_genre_raw = genre_raw
            .values()
            .copied()
            .fold(0.0_f32, f32::max);
        let top_genres: HashSet<String> = if max_genre_raw > 0.0 {
            let floor = (max_genre_raw * 0.15).max(1.5);
            genre_raw
                .iter()
                .filter(|(_, v)| **v >= floor)
                .map(|(k, _)| k.clone())
                .collect()
        } else {
            HashSet::new()
        };
        let genre_scores: HashMap<String, f32> = genre_raw
            .into_iter()
            .map(|(k, v)| {
                let s = if v > 0.0 && max_genre_raw > 0.0 {
                    (v / max_genre_raw) * 4.0
                } else {
                    saturate_score(v).clamp(-4.0, 0.0)
                };
                (k, s)
            })
            .collect();
        let track_scores: HashMap<String, f32> = track_raw
            .into_iter()
            .map(|(k, v)| (k, saturate_score(v)))
            .collect();

        let mut seed_list: Vec<(f32, String, String, String, String)> = seed_candidates
            .into_iter()
            .map(|(tk, (sc, sid, aid, artist))| (sc, tk, sid, aid, artist))
            .collect();
        seed_list.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut artist_seed_counts: HashMap<String, usize> = HashMap::new();
        let mut top_seed_track_ids = Vec::new();
        for (_, tk, sid, aid, artist) in seed_list {
            let primary = artist_names_norm(&artist).into_iter().next().unwrap_or_default();
            if !primary.is_empty() {
                let c = artist_seed_counts.entry(primary).or_insert(0);
                if *c >= 2 {
                    continue;
                }
                *c += 1;
            }
            top_seed_track_ids.push((tk, sid, aid, artist));
            if top_seed_track_ids.len() >= 16 {
                break;
            }
        }

        neg_seed_candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut seen_neg = HashSet::new();
        let mut neg_seed_track_ids = Vec::new();
        for (_, tk, sid) in neg_seed_candidates {
            if seen_neg.insert(tk.clone()) {
                neg_seed_track_ids.push((tk, sid));
                if neg_seed_track_ids.len() >= 16 {
                    break;
                }
            }
        }

        let mut lyrics_tokens_by_pair: HashMap<String, Vec<u64>> = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT pair_key, payload_json FROM lyrics_cache WHERE pair_key LIKE 'v6::%' OR pair_key LIKE 'v5c::%' ORDER BY updated_at DESC LIMIT 200",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for (raw_pk, json) in rows.flatten() {
                    let clean_pk = raw_pk
                        .split_once("::")
                        .map(|(_, rest)| rest)
                        .unwrap_or(&raw_pk)
                        .to_string();
                    if lyrics_tokens_by_pair.contains_key(&clean_pk) {
                        continue;
                    }
                    let toks = extract_lyrics_tokens(&json, 28);
                    if !toks.is_empty() {
                        lyrics_tokens_by_pair.insert(clean_pk, toks);
                    }
                }
            }
        }

        let mut raw_pos_docs: Vec<(f32, Vec<(u64, f32)>)> = Vec::new();
        let mut raw_neg_docs: Vec<(f32, Vec<(u64, f32)>)> = Vec::new();
        let mut pos_ranked: Vec<(String, f32)> = pos_seed_strength
            .into_iter()
            .filter(|(_, w)| *w > 0.25)
            .collect();
        pos_ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        pos_ranked.truncate(28);
        for (tk, w) in pos_ranked {
            if let Some(meta) = track_meta.get(&tk) {
                let lyr = lyrics_tokens_by_pair.get(&meta.pair_key).map(|v| v.as_slice());
                let doc = build_semantic_raw_terms(meta, lyr);
                if !doc.is_empty() {
                    raw_pos_docs.push((w.min(25.0), doc));
                }
            }
        }
        let mut neg_ranked: Vec<(String, f32)> = neg_seed_strength.into_iter().collect();
        neg_ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        neg_ranked.truncate(28);
        for (tk, w) in neg_ranked {
            if let Some(meta) = track_meta.get(&tk) {
                let lyr = lyrics_tokens_by_pair.get(&meta.pair_key).map(|v| v.as_slice());
                let doc = build_semantic_raw_terms(meta, lyr);
                if !doc.is_empty() {
                    raw_neg_docs.push((w.min(8.0), doc));
                }
            }
        }

        let total_docs = (raw_pos_docs.len() + raw_neg_docs.len()) as f32;
        let mut df: HashMap<u64, usize> = HashMap::new();
        for (_, doc) in raw_pos_docs.iter().chain(raw_neg_docs.iter()) {
            let mut seen_t: HashSet<u64> = HashSet::with_capacity(doc.len());
            for &(h, _) in doc {
                if seen_t.insert(h) {
                    *df.entry(h).or_insert(0) += 1;
                }
            }
        }
        let semantic_idf: HashMap<u64, f32> = df
            .into_iter()
            .map(|(h, c)| (h, ((total_docs + 1.0) / (c as f32 + 1.0)).ln() + 1.0))
            .collect();

        let pos_semantic_seeds = raw_pos_docs
            .into_iter()
            .filter_map(|(w, doc)| {
                let vec = tfidf_normalize(doc, &semantic_idf);
                (!vec.is_empty()).then_some(SemanticSeed { weight: w, vec })
            })
            .collect();
        let neg_semantic_seeds = raw_neg_docs
            .into_iter()
            .filter_map(|(w, doc)| {
                let vec = tfidf_normalize(doc, &semantic_idf);
                (!vec.is_empty()).then_some(SemanticSeed { weight: w, vec })
            })
            .collect();

        TasteProfile {
            artist_scores,
            genre_scores,
            track_scores,
            pos_similar_boost,
            neg_similar_penalty,
            neg_similar_keys,
            pos_artist_affinity,
            neg_artist_affinity,
            hard_neg_artist_ids,
            top_genres,
            allowed_niche_genres,
            search_tokens,
            user_median_listeners,
            top_pos_artist_ids,
            neg_artist_ids_to_enrich,
            top_seed_track_ids,
            neg_seed_track_ids,
            cached_similar_seeds,
            cached_artist_seeds,
            semantic_idf,
            pos_semantic_seeds,
            neg_semantic_seeds,
            lyrics_tokens_by_pair,
        }
    }
}

struct SemanticMeta {
    pair_key: String,
    title: String,
    version: String,
    album: String,
    label: String,
    genre: String,
    explicit: bool,
    release_year: i32,
    duration_secs: i32,
}

#[derive(Clone)]
pub struct SemanticSeed {
    pub weight: f32,
    pub vec: Vec<(u64, f32)>,
}

pub struct TasteProfile {
    pub artist_scores: HashMap<String, f32>,
    pub genre_scores: HashMap<String, f32>,
    pub track_scores: HashMap<String, f32>,
    pub pos_similar_boost: HashMap<String, f32>,
    pub neg_similar_penalty: HashMap<String, f32>,
    pub neg_similar_keys: HashSet<String>,
    pub pos_artist_affinity: HashMap<String, f32>,
    pub neg_artist_affinity: HashMap<String, f32>,
    pub hard_neg_artist_ids: HashSet<String>,
    pub top_genres: HashSet<String>,
    pub allowed_niche_genres: HashSet<String>,
    pub search_tokens: HashSet<String>,
    pub user_median_listeners: i64,
    pub top_pos_artist_ids: Vec<(String, String)>,
    pub neg_artist_ids_to_enrich: Vec<String>,
    pub top_seed_track_ids: Vec<(String, String, String, String)>,
    pub neg_seed_track_ids: Vec<(String, String)>,
    pub cached_similar_seeds: HashSet<String>,
    pub cached_artist_seeds: HashSet<String>,
    semantic_idf: HashMap<u64, f32>,
    pos_semantic_seeds: Vec<SemanticSeed>,
    neg_semantic_seeds: Vec<SemanticSeed>,
    lyrics_tokens_by_pair: HashMap<String, Vec<u64>>,
}

impl TasteProfile {
    pub fn track_semantic_vec(&self, t: &Track) -> Vec<(u64, f32)> {
        let pk = crate::models::canonical_pair_key(&t.title, &t.artist);
        let lyr = self.lyrics_tokens_by_pair.get(&pk).map(|v| v.as_slice());
        let meta = SemanticMeta {
            pair_key: pk,
            title: t.title.clone(),
            version: t.version.clone(),
            album: t.album.clone(),
            label: t.label.clone(),
            genre: t.genre.clone(),
            explicit: t.explicit,
            release_year: t.release_year,
            duration_secs: t.duration_secs,
        };
        let doc = build_semantic_raw_terms(&meta, lyr);
        tfidf_normalize(doc, &self.semantic_idf)
    }

    pub fn semantic_scores(&self, t: &Track, live_neg_seeds: &[SemanticSeed]) -> (f32, f32) {
        if self.pos_semantic_seeds.is_empty()
            && self.neg_semantic_seeds.is_empty()
            && live_neg_seeds.is_empty()
        {
            return (0.0, 0.0);
        }
        let cand = self.track_semantic_vec(t);
        if cand.is_empty() {
            return (0.0, 0.0);
        }
        let mut best_pos_0 = 0.0_f32;
        let mut best_pos_1 = 0.0_f32;
        for seed in &self.pos_semantic_seeds {
            let sim = sparse_cosine(&cand, &seed.vec);
            if sim >= 0.16 {
                let contrib = sim * seed.weight * 0.9;
                if contrib >= best_pos_0 {
                    best_pos_1 = best_pos_0;
                    best_pos_0 = contrib;
                } else if contrib > best_pos_1 {
                    best_pos_1 = contrib;
                }
            }
        }
        let pos_boost = (best_pos_0 + best_pos_1 * 0.35).min(18.0);

        let mut best_neg_0 = 0.0_f32;
        let mut best_neg_1 = 0.0_f32;
        for seed in self.neg_semantic_seeds.iter().chain(live_neg_seeds.iter()) {
            let sim = sparse_cosine(&cand, &seed.vec);
            if sim >= 0.18 {
                let contrib = sim * seed.weight * 1.4;
                if contrib >= best_neg_0 {
                    best_neg_1 = best_neg_0;
                    best_neg_0 = contrib;
                } else if contrib > best_neg_1 {
                    best_neg_1 = contrib;
                }
            }
        }
        let neg_pen = -(best_neg_0 + best_neg_1 * 0.35).min(8.5);
        (pos_boost, neg_pen)
    }
}

fn fnv1a_u64(s: &str) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01B3);
    }
    h
}

fn is_semantic_stopword(w: &str) -> bool {
    matches!(
        w,
        "что" | "как" | "это" | "так" | "для" | "все" | "всё" | "она" | "они" | "оно"
            | "его" | "её" | "еще" | "ещё" | "уже" | "при" | "про" | "над" | "под" | "без"
            | "или" | "если" | "меня" | "тебя" | "тебе" | "мне" | "нас" | "вас"
            | "нам" | "вам" | "мой" | "моя" | "мои" | "твоя" | "твой" | "твои" | "наш"
            | "ваш" | "быть" | "был" | "была" | "было" | "были" | "есть" | "нет" | "тут"
            | "там" | "где" | "кто" | "чем" | "когда" | "тогда" | "здесь" | "только" | "даже"
            | "себя" | "себе" | "собой" | "просто" | "очень" | "знаю" | "знаешь" | "хочу"
            | "буду" | "будем" | "теперь" | "никогда" | "всегда" | "снова" | "опять"
            | "the" | "and" | "for" | "that" | "this" | "with" | "you" | "your" | "are"
            | "was" | "were" | "have" | "has" | "had" | "not" | "but" | "from" | "they"
            | "their" | "them" | "she" | "her" | "him" | "his" | "out" | "all" | "one"
            | "can" | "will" | "just" | "like" | "don" | "ain" | "got" | "get" | "yeah"
            | "feat" | "prod" | "version" | "single" | "album" | "deluxe"
    )
}

fn push_text_terms(raw: &str, weight: f32, out: &mut HashMap<u64, f32>) {
    let mut tok = String::new();
    let flush = |buf: &mut String, map: &mut HashMap<u64, f32>| {
        if buf.is_empty() {
            return;
        }
        let chars: Vec<char> = buf.chars().collect();
        buf.clear();
        if chars.len() < 3 || chars.iter().all(|c| c.is_ascii_digit()) {
            return;
        }
        let word: String = chars.iter().collect();
        if is_semantic_stopword(&word) {
            return;
        }
        let is_cyr = chars.iter().any(|c| ('\u{0400}'..='\u{04FF}').contains(c));
        let stem_len = if is_cyr && chars.len() >= 6 {
            5
        } else if !is_cyr && chars.len() >= 7 {
            6
        } else {
            chars.len()
        };
        let stem: String = chars[..stem_len].iter().collect();
        let key = fnv1a_u64(&stem);
        let cur = map.entry(key).or_insert(0.0);
        *cur = (*cur + weight).min(weight * 2.5);
    };
    for ch in raw.chars() {
        let low = ch.to_lowercase().next().unwrap_or(ch);
        if low.is_alphanumeric() {
            tok.push(low);
        } else {
            flush(&mut tok, out);
        }
    }
    flush(&mut tok, out);
}

fn extract_lyrics_tokens(json: &str, cap: usize) -> Vec<u64> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut counts: HashMap<u64, u32> = HashMap::new();
    let mut add_line = |line: &str| {
        let mut buf = String::new();
        for ch in line.chars().chain(std::iter::once(' ')) {
            let low = ch.to_lowercase().next().unwrap_or(ch);
            if low.is_alphanumeric() {
                buf.push(low);
            } else if !buf.is_empty() {
                let chars: Vec<char> = buf.chars().collect();
                buf.clear();
                if chars.len() >= 3 && !chars.iter().all(|c| c.is_ascii_digit()) {
                    let word: String = chars.iter().collect();
                    if !is_semantic_stopword(&word) {
                        let is_cyr = chars.iter().any(|c| ('\u{0400}'..='\u{04FF}').contains(c));
                        let stem_len = if is_cyr && chars.len() >= 6 {
                            5
                        } else if !is_cyr && chars.len() >= 7 {
                            6
                        } else {
                            chars.len()
                        };
                        let stem: String = chars[..stem_len].iter().collect();
                        *counts.entry(fnv1a_u64(&stem)).or_insert(0) += 1;
                    }
                }
            }
        }
    };
    let mut lines_seen = 0usize;
    if let Some(arr) = val.get("plain_lines").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                add_line(s);
                lines_seen += 1;
                if lines_seen >= 40 {
                    break;
                }
            }
        }
    }
    if lines_seen == 0 {
        if let Some(arr) = val.get("lines").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.get("text").and_then(|t| t.as_str()) {
                    add_line(s);
                    lines_seen += 1;
                    if lines_seen >= 40 {
                        break;
                    }
                }
            }
        }
    }
    let mut pairs: Vec<(u64, u32)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1));
    pairs.truncate(cap);
    pairs.into_iter().map(|(h, _)| h).collect()
}

fn build_semantic_raw_terms(meta: &SemanticMeta, lyrics_tokens: Option<&[u64]>) -> Vec<(u64, f32)> {
    if let Some(v) = crate::ffi::build_semantic_raw_terms(
        &meta.title,
        &meta.version,
        &meta.album,
        &meta.label,
        &meta.genre,
        meta.explicit,
        meta.release_year,
        meta.duration_secs,
        lyrics_tokens.unwrap_or(&[]),
    ) {
        return v;
    }
    let mut terms: HashMap<u64, f32> = HashMap::new();
    push_text_terms(&meta.title, 2.0, &mut terms);
    push_text_terms(&meta.version, 1.5, &mut terms);
    push_text_terms(&meta.album, 1.0, &mut terms);
    push_text_terms(&meta.label, 0.7, &mut terms);
    if let Some(lyr) = lyrics_tokens {
        for &h in lyr {
            terms.entry(h).and_modify(|v| *v = (*v + 0.9).min(2.2)).or_insert(0.9);
        }
    }
    let gn = normalize_text(&meta.genre);
    if !gn.is_empty() {
        terms.insert(fnv1a_u64(&format!("#g:{gn}")), 0.75);
    }
    terms.insert(fnv1a_u64(if meta.explicit { "#exp" } else { "#cln" }), 0.35);
    let era = if meta.release_year >= 2024 {
        "#y24"
    } else if meta.release_year >= 2020 {
        "#y20"
    } else if meta.release_year >= 2015 {
        "#y15"
    } else if meta.release_year > 0 {
        "#yold"
    } else {
        ""
    };
    if !era.is_empty() {
        terms.insert(fnv1a_u64(era), 0.35);
    }
    let dur_tag = if meta.duration_secs > 0 && meta.duration_secs < 130 {
        "#ds"
    } else if meta.duration_secs <= 220 {
        "#dm"
    } else if meta.duration_secs > 220 {
        "#dl"
    } else {
        ""
    };
    if !dur_tag.is_empty() {
        terms.insert(fnv1a_u64(dur_tag), 0.25);
    }
    terms.into_iter().collect()
}

fn tfidf_normalize(doc: Vec<(u64, f32)>, idf: &HashMap<u64, f32>) -> Vec<(u64, f32)> {
    let mut out = Vec::with_capacity(doc.len());
    let mut norm_sq = 0.0_f32;
    for (h, tf) in doc {
        let w = tf * idf.get(&h).copied().unwrap_or(1.0);
        norm_sq += w * w;
        out.push((h, w));
    }
    let norm = norm_sq.sqrt();
    if norm <= 0.0001 {
        return Vec::new();
    }
    for (_, w) in &mut out {
        *w /= norm;
    }
    out.sort_unstable_by_key(|(h, _)| *h);
    out
}

fn sparse_cosine(a: &[(u64, f32)], b: &[(u64, f32)]) -> f32 {
    let mut i = 0usize;
    let mut j = 0usize;
    let mut sum = 0.0_f32;
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Equal => {
                sum += a[i].1 * b[j].1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    sum
}

fn saturate_score(v: f32) -> f32 {
    if let Some(res) = crate::ffi::saturate_score(v) {
        return res;
    }
    if v > 2.0 {
        2.0 + 2.0 * (1.0 + (v - 2.0) / 2.0).ln()
    } else if v < -2.0 {
        -2.0 - 2.0 * (1.0 + (-v - 2.0) / 2.0).ln()
    } else {
        v
    }
}
