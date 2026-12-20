//! Understanding the YouTube links people paste.
//!
//! Links copied from the YouTube apps carry tracking junk (`si=`, `pp=`,
//! `feature=`, `playnext=` …) and come in many shapes: `youtu.be/…`,
//! `m.youtube.com`, `music.youtube.com`, `watch?v=…&list=…`,
//! `playlist?list=…`. [`prepare`] turns all of them into one clean link for
//! yt-dlp and tells the downloader what kind of link it is.
//!
//! ## Mixes
//!
//! A YouTube Mix (list id starting with `RD`) isn't a stored playlist: YouTube
//! makes it up on the fly from a starting song and keeps adding to it as you
//! play. yt-dlp reads it from the watch page's side panel, which can go on
//! for a very long time, so we always download a bounded batch
//! ([`MIX_BATCH`] songs). The downloader reads that batch first, with a time
//! limit, and then downloads the songs one by one (see downloader.rs). A `playlist?list=RD…` link has no starting song in
//! it, but for the common kinds the song id is part of the list id
//! (`RD<id>`, `RDAMVM<id>`, `RDMM<id>`), so we rebuild the watch link from it.

/// How many songs to take from a Mix. Mixes have no real end, and YouTube
/// shows about this many in its side panel.
pub const MIX_BATCH: u32 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkKind {
    /// One video, no list.
    Video,
    /// A normal playlist (or a video inside one).
    Playlist,
    /// A YouTube Mix (auto-generated radio).
    Mix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub kind: LinkKind,
    /// The video the link points at (for a Mix: its starting song), if any.
    pub video: Option<String>,
    /// The list id (`PL…`, `OLAK…`, `RD…`), if any.
    pub list: Option<String>,
}

/// What to hand to yt-dlp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub url: String,
    pub kind: LinkKind,
    /// Download the list (true) or just the one video (false).
    pub playlist: bool,
    /// Extra yt-dlp arguments (the batch limit for Mixes).
    pub args: Vec<String>,
}

const YT_HOSTS: [&str; 5] = ["youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com", "youtube-nocookie.com"];

/// Is this list id a Mix? `RDCLAK5uy_…` ids start with RD too, but those are
/// YouTube Music's real (finite) curated playlists.
pub fn is_mix_list(list: &str) -> bool {
    list.starts_with("RD") && !list.starts_with("RDCLAK")
}

/// The starting song hidden in a Mix id, for the kinds that have one.
fn mix_seed(list: &str) -> Option<String> {
    let rest = list.strip_prefix("RD")?;
    let rest = rest.strip_prefix("AMVM").or_else(|| rest.strip_prefix("MM")).unwrap_or(rest);
    is_video_id(rest).then(|| rest.to_string())
}

fn is_video_id(s: &str) -> bool {
    s.len() == 11 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_list_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Split `https://host/path?query#frag` into (host, path, query pairs).
/// Returns None for anything that isn't an http(s) link.
fn split(url: &str) -> Option<(String, String, Vec<(String, String)>)> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let rest = rest.split('#').next().unwrap_or("");
    let (before_q, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = match before_q.find('/') {
        Some(i) => (&before_q[..i], &before_q[i..]),
        None => (before_q, "/"),
    };
    let host = host.rsplit('@').next().unwrap_or(host).split(':').next().unwrap_or("").to_ascii_lowercase();
    let pairs = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_string(), v.to_string())
        })
        .collect();
    Some((host, path.to_string(), pairs))
}

/// Read a YouTube link. None if it isn't a YouTube video/playlist link we
/// know how to clean up (those are passed to yt-dlp untouched).
pub fn parse(url: &str) -> Option<Link> {
    let (host, path, pairs) = split(url.trim())?;
    let get = |k: &str| pairs.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());

    let mut video = None;
    if host == "youtu.be" || host == "www.youtu.be" {
        let id = path.trim_start_matches('/').split('/').next().unwrap_or("");
        video = Some(id.to_string());
    } else if YT_HOSTS.contains(&host.as_str()) {
        match path.trim_end_matches('/') {
            "/watch" => video = get("v").map(str::to_string),
            "/playlist" => {}
            _ => return None, // shorts, channels, embeds …: leave alone
        }
    } else {
        return None;
    }
    if let Some(v) = &video {
        if !is_video_id(v) {
            return None;
        }
    }
    let list = get("list").filter(|l| is_list_id(l)).map(str::to_string);

    let kind = match &list {
        Some(l) if is_mix_list(l) => LinkKind::Mix,
        Some(_) => LinkKind::Playlist,
        None => LinkKind::Video,
    };
    if kind == LinkKind::Mix && video.is_none() {
        video = list.as_deref().and_then(mix_seed);
    }
    if video.is_none() && list.is_none() {
        return None;
    }
    Some(Link { kind, video, list })
}

/// Turn a pasted link into what we run yt-dlp with. `want_list` is the
/// user's choice between the whole list and just the one song.
pub fn prepare(url: &str, want_list: bool) -> Prepared {
    let url = url.trim();
    let Some(link) = parse(url) else {
        return Prepared { url: url.to_string(), kind: LinkKind::Video, playlist: want_list, args: Vec::new() };
    };
    let watch = |v: &str| format!("https://www.youtube.com/watch?v={v}");
    match (&link.kind, link.video.as_deref(), link.list.as_deref()) {
        // Just the song, if there is one.
        (_, Some(v), _) if !want_list || link.list.is_none() => {
            Prepared { url: watch(v), kind: link.kind.clone(), playlist: false, args: Vec::new() }
        }
        (LinkKind::Mix, video, Some(l)) => Prepared {
            // A Mix only exists on a watch page, so give yt-dlp one.
            url: match video {
                Some(v) => format!("{}&list={l}", watch(v)),
                None => format!("https://www.youtube.com/playlist?list={l}"),
            },
            kind: LinkKind::Mix,
            playlist: true,
            args: vec!["--playlist-items".into(), format!("1:{MIX_BATCH}")],
        },
        (kind, video, Some(l)) => Prepared {
            url: match video {
                Some(v) => format!("{}&list={l}", watch(v)),
                None => format!("https://www.youtube.com/playlist?list={l}"),
            },
            kind: kind.clone(),
            playlist: true,
            args: Vec::new(),
        },
        // Unreachable in practice (parse needs a video or a list).
        _ => Prepared { url: url.to_string(), kind: link.kind.clone(), playlist: want_list, args: Vec::new() },
    }
}

/// A name for the local playlist made from a download. Mixes are named after
/// what YouTube calls them ("Mix – Song"), or after the starting song.
pub fn playlist_name(kind: &LinkKind, yt_title: Option<&str>, first_song: Option<&str>) -> String {
    let t = yt_title.map(str::trim).filter(|t| !t.is_empty());
    match kind {
        LinkKind::Mix => match (t, first_song.map(str::trim).filter(|s| !s.is_empty())) {
            (Some(t), _) if t.to_lowercase().starts_with("mix") => t.to_string(),
            (Some(t), _) => format!("Mix - {t}"),
            (None, Some(s)) => format!("Mix - {s}"),
            (None, None) => "YouTube Mix".into(),
        },
        _ => t.map(str::to_string).unwrap_or_else(|| "Downloaded playlist".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIX: &str = "https://youtube.com/playlist?list=RD_e2zsZGYQ_g&playnext=1&si=bei-VhAwlzO-i2pv";

    #[test]
    fn mix_playlist_link_from_the_share_button() {
        let p = prepare(MIX, true);
        assert_eq!(p.kind, LinkKind::Mix);
        assert!(p.playlist);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=_e2zsZGYQ_g&list=RD_e2zsZGYQ_g");
        assert_eq!(p.args, vec!["--playlist-items".to_string(), "1:50".to_string()]);
        // "Just this song" takes the Mix's starting song.
        let one = prepare(MIX, false);
        assert_eq!(one.url, "https://www.youtube.com/watch?v=_e2zsZGYQ_g");
        assert!(!one.playlist);
        assert!(one.args.is_empty());
    }

    #[test]
    fn mix_watch_links() {
        let p = prepare("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ&start_radio=1&pp=abc", true);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ");
        assert_eq!(p.kind, LinkKind::Mix);
        // Playing a different song inside someone's Mix.
        let p = prepare("https://m.youtube.com/watch?list=RDdQw4w9WgXcQ&v=abcdefghijk&index=3", true);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=abcdefghijk&list=RDdQw4w9WgXcQ");
        // YouTube Music radio.
        let p = prepare("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ&si=x", true);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ");
        assert_eq!(p.kind, LinkKind::Mix);
        let p = prepare("https://music.youtube.com/playlist?list=RDAMVMdQw4w9WgXcQ", true);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ");
        let p = prepare("https://youtu.be/dQw4w9WgXcQ?list=RDdQw4w9WgXcQ&si=zz", true);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ");
    }

    #[test]
    fn mix_without_a_starting_song_still_goes_through() {
        let p = prepare("https://www.youtube.com/playlist?list=RDEMabcdefghijklmnopqrstuv", true);
        assert_eq!(p.kind, LinkKind::Mix);
        assert_eq!(p.url, "https://www.youtube.com/playlist?list=RDEMabcdefghijklmnopqrstuv");
        assert!(p.args.contains(&"1:50".to_string()));
    }

    #[test]
    fn curated_music_playlists_are_not_mixes() {
        let p = prepare("https://music.youtube.com/playlist?list=RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs", true);
        assert_eq!(p.kind, LinkKind::Playlist);
        assert!(p.args.is_empty());
        assert_eq!(p.url, "https://www.youtube.com/playlist?list=RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs");
    }

    #[test]
    fn normal_links_lose_their_junk() {
        let p = prepare("https://youtu.be/dQw4w9WgXcQ?si=abc&t=42", false);
        assert_eq!(p, Prepared { url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(), kind: LinkKind::Video, playlist: false, args: vec![] });
        let p = prepare("https://www.youtube.com/playlist?list=PLabc123&si=x", true);
        assert_eq!((p.url.as_str(), p.kind, p.playlist), ("https://www.youtube.com/playlist?list=PLabc123", LinkKind::Playlist, true));
        let p = prepare("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc123&index=2", true);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc123");
        assert!(p.args.is_empty(), "real playlists are downloaded whole");
        let p = prepare("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc123", false);
        assert_eq!(p.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    }

    #[test]
    fn other_links_are_left_alone() {
        for u in ["https://www.youtube.com/shorts/dQw4w9WgXcQ", "https://soundcloud.com/a/b", "https://www.youtube.com/@someone"] {
            let p = prepare(u, true);
            assert_eq!(p.url, u);
            assert!(p.args.is_empty());
        }
        assert_eq!(parse("https://www.youtube.com/watch?v=bad"), None);
    }

    #[test]
    fn mix_names() {
        assert_eq!(playlist_name(&LinkKind::Mix, Some("Mix - Song A"), None), "Mix - Song A");
        assert_eq!(playlist_name(&LinkKind::Mix, Some("Song A"), None), "Mix - Song A");
        assert_eq!(playlist_name(&LinkKind::Mix, None, Some("Song B")), "Mix - Song B");
        assert_eq!(playlist_name(&LinkKind::Mix, None, None), "YouTube Mix");
        assert_eq!(playlist_name(&LinkKind::Playlist, Some("Road trip"), None), "Road trip");
        assert_eq!(playlist_name(&LinkKind::Playlist, None, None), "Downloaded playlist");
    }
}
