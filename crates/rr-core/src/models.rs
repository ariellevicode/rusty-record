use serde::{Deserialize, Serialize};

/// A song stored on disk and registered in the library.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    pub id: i64,
    /// YouTube video id, if the song came from YouTube.
    pub yt_id: Option<String>,
    pub title: String,
    pub artist: String,
    /// Length in seconds (0 when unknown).
    pub duration: f64,
    pub path: String,
    pub thumb: Option<String>,
    pub added_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub song_count: i64,
    pub total_duration: f64,
    pub created_at: i64,
}

/// Metadata reported by yt-dlp for a finished download.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DownloadedMeta {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration: f64,
    pub filepath: String,
    pub thumb: Option<String>,
    pub playlist_title: Option<String>,
}
