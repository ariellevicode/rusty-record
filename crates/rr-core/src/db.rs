//! SQLite-backed music library.

use crate::models::{DownloadedMeta, Playlist, Song};
use crate::util::now;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::Path;

pub struct Db {
    conn: Connection,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS songs (
    id        INTEGER PRIMARY KEY,
    yt_id     TEXT UNIQUE,
    title     TEXT NOT NULL,
    artist    TEXT NOT NULL DEFAULT '',
    duration  REAL NOT NULL DEFAULT 0,
    path      TEXT NOT NULL UNIQUE,
    thumb     TEXT,
    added_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS playlists (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS playlist_songs (
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    song_id     INTEGER NOT NULL REFERENCES songs(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    PRIMARY KEY (playlist_id, song_id)
);
CREATE INDEX IF NOT EXISTS idx_ps_pos ON playlist_songs(playlist_id, position);
"#;

const SONG_COLS: &str = "s.id, s.yt_id, s.title, s.artist, s.duration, s.path, s.thumb, s.added_at";

fn song_from_row(r: &Row) -> rusqlite::Result<Song> {
    Ok(Song {
        id: r.get(0)?,
        yt_id: r.get(1)?,
        title: r.get(2)?,
        artist: r.get(3)?,
        duration: r.get(4)?,
        path: r.get(5)?,
        thumb: r.get(6)?,
        added_at: r.get(7)?,
    })
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db { conn })
    }

    // ---------- songs ----------

    pub fn songs(&self, search: Option<&str>) -> Result<Vec<Song>> {
        let q = search.map(|s| s.trim()).filter(|s| !s.is_empty());
        let sql = format!(
            "SELECT {SONG_COLS} FROM songs s {} ORDER BY s.added_at DESC, s.id DESC",
            if q.is_some() { "WHERE s.title LIKE ?1 OR s.artist LIKE ?1" } else { "" }
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = match q {
            Some(q) => st.query_map([format!("%{q}%")], song_from_row)?.collect::<Result<Vec<_>, _>>()?,
            None => st.query_map([], song_from_row)?.collect::<Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    pub fn song(&self, id: i64) -> Result<Option<Song>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {SONG_COLS} FROM songs s WHERE s.id = ?1"), [id], song_from_row)
            .optional()?)
    }

    /// A song downloaded from YouTube before, by its video id, if its file
    /// is still there: what a download needs to use it instead of fetching
    /// it again.
    pub fn downloaded(&self, yt_id: &str) -> Result<Option<DownloadedMeta>> {
        let song = self
            .conn
            .query_row(&format!("SELECT {SONG_COLS} FROM songs s WHERE s.yt_id = ?1"), [yt_id], song_from_row)
            .optional()?;
        Ok(song.filter(|s| Path::new(&s.path).is_file()).map(|s| DownloadedMeta {
            id: yt_id.to_string(),
            title: s.title,
            artist: s.artist,
            duration: s.duration,
            filepath: s.path,
            thumb: s.thumb,
            playlist_title: None,
        }))
    }

    pub fn songs_by_ids(&self, ids: &[i64]) -> Result<Vec<Song>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(s) = self.song(*id)? {
                out.push(s);
            }
        }
        Ok(out)
    }

    /// Insert or update a song downloaded from YouTube. Returns its id.
    pub fn upsert_downloaded(&self, m: &DownloadedMeta) -> Result<i64> {
        let existing: Option<i64> = self
            .conn
            .query_row("SELECT id FROM songs WHERE yt_id = ?1 OR path = ?2", params![m.id, m.filepath], |r| r.get(0))
            .optional()?;
        if let Some(id) = existing {
            self.conn.execute(
                "UPDATE songs SET path = ?2, thumb = COALESCE(?3, thumb), duration = CASE WHEN ?4 > 0 THEN ?4 ELSE duration END WHERE id = ?1",
                params![id, m.filepath, m.thumb, m.duration],
            )?;
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO songs (yt_id, title, artist, duration, path, thumb, added_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![m.id, m.title, m.artist, m.duration, m.filepath, m.thumb, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Register a local audio file. Returns `Some(id)` if newly added.
    pub fn add_local_file(&self, path: &str, title: &str, artist: &str) -> Result<Option<i64>> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO songs (title, artist, path, added_at) VALUES (?1, ?2, ?3, ?4)",
            params![title, artist, path, now()],
        )?;
        Ok(if n > 0 { Some(self.conn.last_insert_rowid()) } else { None })
    }

    pub fn update_song(&self, id: i64, title: &str, artist: &str) -> Result<()> {
        self.conn
            .execute("UPDATE songs SET title = ?2, artist = ?3 WHERE id = ?1", params![id, title, artist])?;
        Ok(())
    }

    pub fn set_duration(&self, id: i64, duration: f64) -> Result<()> {
        self.conn
            .execute("UPDATE songs SET duration = ?2 WHERE id = ?1 AND duration <= 0", params![id, duration])?;
        Ok(())
    }

    /// Remove a song from the library. Returns the removed row so the caller can delete files.
    pub fn delete_song(&self, id: i64) -> Result<Option<Song>> {
        let s = self.song(id)?;
        self.conn.execute("DELETE FROM songs WHERE id = ?1", [id])?;
        Ok(s)
    }

    // ---------- playlists ----------

    pub fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut st = self.conn.prepare(
            "SELECT p.id, p.name, COUNT(ps.song_id), COALESCE(SUM(s.duration), 0), p.created_at
             FROM playlists p
             LEFT JOIN playlist_songs ps ON ps.playlist_id = p.id
             LEFT JOIN songs s ON s.id = ps.song_id
             GROUP BY p.id ORDER BY p.name COLLATE NOCASE",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok(Playlist {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    song_count: r.get(2)?,
                    total_duration: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_playlist(&self, name: &str) -> Result<i64> {
        self.conn
            .execute("INSERT INTO playlists (name, created_at) VALUES (?1, ?2)", params![name, now()])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn find_playlist(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM playlists WHERE name = ?1", [name], |r| r.get(0))
            .optional()?)
    }

    /// Put the songs of a finished playlist download into the local playlist
    /// called `name`, creating it if needed. Songs already in it keep their
    /// place; new ones are appended in download order. Returns the playlist id.
    pub fn add_downloaded_playlist(&self, name: &str, song_ids: &[i64]) -> Result<i64> {
        let id = match self.find_playlist(name)? {
            Some(id) => id,
            None => self.create_playlist(name)?,
        };
        self.add_to_playlist(id, song_ids)?;
        Ok(id)
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> Result<()> {
        self.conn.execute("UPDATE playlists SET name = ?2 WHERE id = ?1", params![id, name])?;
        Ok(())
    }

    pub fn delete_playlist(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM playlists WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn playlist_songs(&self, id: i64) -> Result<Vec<Song>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SONG_COLS} FROM playlist_songs ps JOIN songs s ON s.id = ps.song_id
             WHERE ps.playlist_id = ?1 ORDER BY ps.position"
        ))?;
        let rows = st.query_map([id], song_from_row)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Append songs to a playlist (songs already in it are skipped).
    pub fn add_to_playlist(&self, playlist_id: i64, song_ids: &[i64]) -> Result<usize> {
        let mut pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), -1) FROM playlist_songs WHERE playlist_id = ?1",
            [playlist_id],
            |r| r.get(0),
        )?;
        let mut added = 0;
        for sid in song_ids {
            pos += 1;
            added += self.conn.execute(
                "INSERT OR IGNORE INTO playlist_songs (playlist_id, song_id, position) VALUES (?1, ?2, ?3)",
                params![playlist_id, sid, pos],
            )?;
        }
        Ok(added)
    }

    pub fn remove_from_playlist(&self, playlist_id: i64, song_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM playlist_songs WHERE playlist_id = ?1 AND song_id = ?2",
            params![playlist_id, song_id],
        )?;
        Ok(())
    }

    /// Set the full order of a playlist.
    pub fn reorder_playlist(&mut self, playlist_id: i64, song_ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (i, sid) in song_ids.iter().enumerate() {
            tx.execute(
                "UPDATE playlist_songs SET position = ?3 WHERE playlist_id = ?1 AND song_id = ?2",
                params![playlist_id, sid, i as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str) -> DownloadedMeta {
        DownloadedMeta {
            id: id.into(),
            title: format!("Song {id}"),
            artist: "Artist".into(),
            duration: 120.0,
            filepath: format!("/music/{id}.m4a"),
            thumb: None,
            playlist_title: None,
        }
    }

    #[test]
    fn downloaded_needs_the_file() {
        let db = Db::open_in_memory().unwrap();
        let dir = std::env::temp_dir().join(format!("rr-db-have-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut here = meta("here");
        here.filepath = dir.join("here.m4a").to_string_lossy().into_owned();
        std::fs::write(&here.filepath, b"x").unwrap();
        db.upsert_downloaded(&here).unwrap();
        db.upsert_downloaded(&meta("gone")).unwrap();
        let got = db.downloaded("here").unwrap().unwrap();
        assert_eq!((got.title.as_str(), got.filepath.as_str()), ("Song here", here.filepath.as_str()));
        assert!(db.downloaded("gone").unwrap().is_none(), "file was deleted");
        assert!(db.downloaded("never").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The app answers `Request::have` from a lock it borrows, the way
    /// commands.rs does.
    #[test]
    fn have_can_borrow_the_library() {
        let db = std::sync::Mutex::new(Db::open_in_memory().unwrap());
        let have = |id: &str| db.lock().unwrap().downloaded(id).ok().flatten();
        let dir = std::path::PathBuf::new();
        let req = crate::downloader::Request { job: 1, url: "x", playlist: false, out_dir: &dir, have: Some(&have) };
        assert!(req.have.unwrap()("nothing").is_none());
    }

    #[test]
    fn songs_and_playlists() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.upsert_downloaded(&meta("a")).unwrap();
        let b = db.upsert_downloaded(&meta("b")).unwrap();
        assert_eq!(db.upsert_downloaded(&meta("a")).unwrap(), a, "upsert keeps id");
        assert_eq!(db.songs(None).unwrap().len(), 2);
        assert_eq!(db.songs(Some("Song b")).unwrap().len(), 1);

        let p = db.create_playlist("Mix").unwrap();
        assert_eq!(db.add_to_playlist(p, &[a, b, a]).unwrap(), 2);
        db.reorder_playlist(p, &[b, a]).unwrap();
        let ids: Vec<i64> = db.playlist_songs(p).unwrap().iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![b, a]);
        let pl = &db.playlists().unwrap()[0];
        assert_eq!(pl.song_count, 2);
        assert_eq!(pl.total_duration, 240.0);

        db.delete_song(a).unwrap();
        assert_eq!(db.playlist_songs(p).unwrap().len(), 1, "cascade");
        assert!(db.add_local_file("/x.mp3", "x", "").unwrap().is_some());
        assert!(db.add_local_file("/x.mp3", "x", "").unwrap().is_none());
    }

    /// Downloading a playlist that has a song you already have: the song is
    /// reused (no second copy in the library) and lands in the playlist in
    /// the playlist's order.
    #[test]
    fn playlist_download_with_song_already_in_library() {
        let db = Db::open_in_memory().unwrap();
        let have = db.upsert_downloaded(&meta("b")).unwrap();

        // yt-dlp reports every entry in playlist order, including the one
        // that was already on disk.
        let ids: Vec<i64> = ["a", "b", "c"].iter().map(|id| db.upsert_downloaded(&meta(id)).unwrap()).collect();
        assert_eq!(ids[1], have, "existing song keeps its id");
        assert_eq!(db.songs(None).unwrap().len(), 3, "no duplicate song");

        let p = db.add_downloaded_playlist("My Mix", &ids).unwrap();
        let order: Vec<i64> = db.playlist_songs(p).unwrap().iter().map(|s| s.id).collect();
        assert_eq!(order, ids);

        // Downloading the same playlist again later (now with a new song at
        // the end) reuses the playlist and only appends what's new.
        let d = db.upsert_downloaded(&meta("d")).unwrap();
        let again = [ids[0], ids[1], ids[2], d];
        assert_eq!(db.add_downloaded_playlist("My Mix", &again).unwrap(), p);
        let order: Vec<i64> = db.playlist_songs(p).unwrap().iter().map(|s| s.id).collect();
        assert_eq!(order, again.to_vec());
        assert_eq!(db.playlists().unwrap().len(), 1);
        assert_eq!(db.songs(None).unwrap().len(), 4);
    }
}
