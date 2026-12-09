//! YouTube search via `yt-dlp`.

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use crate::proc::GroupChild;

/// Where to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    YouTube,
    Music,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::YouTube => "YouTube",
            Source::Music => "YouTube Music",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Source::YouTube => Source::Music,
            Source::Music => Source::YouTube,
        }
    }
}

/// Options passed to every yt-dlp invocation.
#[derive(Debug, Clone, Default)]
pub struct YtOptions {
    /// Value for yt-dlp's `--cookies-from-browser`, e.g. `firefox` or
    /// `chrome:Profile 1`. Lets members-only / age-restricted videos and
    /// YouTube Music Premium audio play with the browser's login.
    pub cookies_browser: Option<String>,
    /// Netscape-format cookies.txt (yt-dlp `--cookies`), for machines without
    /// a logged-in browser.
    pub cookies_file: Option<String>,
}

impl YtOptions {
    pub fn ytdlp_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(b) = &self.cookies_browser {
            args.extend(["--cookies-from-browser".into(), b.clone()]);
        }
        if let Some(f) = &self.cookies_file {
            args.extend(["--cookies".into(), f.clone()]);
        }
        args
    }
}

/// Percent-encode a string for use in a URL query component.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub id: String,
    pub source: Source,
    pub title: String,
    pub channel: String,
    /// Duration in seconds; `None` for live streams or unknown.
    pub duration: Option<u64>,
}

impl Video {
    pub fn url(&self) -> String {
        match self.source {
            Source::YouTube => format!("https://www.youtube.com/watch?v={}", self.id),
            Source::Music => format!("https://music.youtube.com/watch?v={}", self.id),
        }
    }

    pub fn duration_label(&self) -> String {
        match self.duration {
            Some(d) => format_duration(d),
            None => "-:--".to_string(),
        }
    }
}

pub fn format_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    id: Option<String>,
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
}

/// Parse the JSON produced by `yt-dlp --flat-playlist -J "ytsearchN:..."`.
pub fn parse_search_json(json: &str, source: Source) -> Result<Vec<Video>> {
    let result: SearchResult =
        serde_json::from_str(json).context("failed to parse yt-dlp JSON output")?;
    Ok(result
        .entries
        .into_iter()
        .filter_map(|e| {
            let id = e.id?;
            // Skip channels/playlists that occasionally show up in search results.
            if id.len() != 11 {
                return None;
            }
            Some(Video {
                id,
                source,
                title: e.title.unwrap_or_else(|| "(no title)".to_string()),
                channel: e.channel.or(e.uploader).unwrap_or_default(),
                duration: e.duration.filter(|d| *d >= 0.0).map(|d| d as u64),
            })
        })
        .collect())
}

/// A running `yt-dlp` search. Dropping it kills the search process group.
pub struct SearchJob {
    child: GroupChild,
    rx: Receiver<(Vec<u8>, Vec<u8>)>,
    output: Option<(Vec<u8>, Vec<u8>)>,
    source: Source,
}

impl SearchJob {
    /// Start searching YouTube for up to `limit` videos in the background.
    pub fn start(query: &str, limit: usize, source: Source, opts: &YtOptions) -> Result<Self> {
        let target = match source {
            Source::YouTube => format!("ytsearch{limit}:{query}"),
            Source::Music => format!(
                "https://music.youtube.com/search?q={}#songs",
                url_encode(query)
            ),
        };
        let mut cmd = Command::new("yt-dlp");
        cmd.args(["--flat-playlist", "-J", "--no-warnings"])
            .args(["--playlist-items", &format!("1:{limit}")])
            .args(opts.ytdlp_args())
            .arg("--")
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn(&mut cmd)
            .context("failed to run yt-dlp (is it installed and on PATH?)")?;
        let mut stdout = child.inner_mut().stdout.take().expect("piped");
        let mut stderr = child.inner_mut().stderr.take().expect("piped");
        let (tx, rx) = mpsc::channel();
        // These threads only own pipe ends, never the process, so they end on
        // EOF once the process group is killed.
        thread::spawn(move || {
            let err_thread = thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf);
                buf
            });
            let mut out = Vec::new();
            let _ = stdout.read_to_end(&mut out);
            let err = err_thread.join().unwrap_or_default();
            let _ = tx.send((out, err));
        });
        Ok(SearchJob {
            child,
            rx,
            output: None,
            source,
        })
    }

    /// Non-blocking. `Some` once the search has completed.
    pub fn poll(&mut self) -> Option<Result<Vec<Video>>> {
        if self.output.is_none() {
            // If yt-dlp itself has exited but a leftover descendant still holds
            // the pipes open, kill the group so the readers see EOF.
            if self.child.poll_exit().is_some() {
                self.child.kill_group();
            }
            match self.rx.try_recv() {
                Ok(o) => self.output = Some(o),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    return Some(Err(anyhow!("yt-dlp output reader failed")));
                }
            }
        }
        let exit = self.child.poll_exit()?;
        let (out, err) = self.output.take().expect("checked above");
        if !exit.success() {
            let stderr = String::from_utf8_lossy(&err);
            return Some(Err(anyhow!("yt-dlp failed ({exit}): {}", stderr.trim())));
        }
        Some(parse_search_json(
            &String::from_utf8_lossy(&out),
            self.source,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(149), "2:29");
        assert_eq!(format_duration(3600), "1:00:00");
        assert_eq!(format_duration(50350), "13:59:10");
    }

    #[test]
    fn parses_search_json() {
        let json = r#"{"entries":[
            {"id":"5C_HPTJg5ek","title":"Rust in 100 Seconds","channel":"Fireship","duration":149.0},
            {"id":"UCxxxxxxxxxxxxxxxxxxxxxx","title":"A channel"},
            {"id":"abcdefghijk","title":null,"uploader":"someone","duration":null}
        ]}"#;
        let v = parse_search_json(json, Source::YouTube).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].title, "Rust in 100 Seconds");
        assert_eq!(v[0].duration_label(), "2:29");
        assert_eq!(v[0].url(), "https://www.youtube.com/watch?v=5C_HPTJg5ek");
        assert_eq!(v[1].title, "(no title)");
        assert_eq!(v[1].channel, "someone");
        assert_eq!(v[1].duration_label(), "-:--");
        let m = parse_search_json(json, Source::Music).unwrap();
        assert_eq!(m[0].url(), "https://music.youtube.com/watch?v=5C_HPTJg5ek");
    }

    #[test]
    fn empty_entries_ok() {
        assert!(parse_search_json("{}", Source::YouTube).unwrap().is_empty());
        assert!(parse_search_json("not json", Source::YouTube).is_err());
    }

    #[test]
    fn encodes_queries() {
        assert_eq!(url_encode("a b&c=d#e"), "a%20b%26c%3Dd%23e");
        assert_eq!(url_encode("夜に"), "%E5%A4%9C%E3%81%AB");
        assert_eq!(url_encode("A-z_0.~"), "A-z_0.~");
    }

    #[test]
    fn cookie_args() {
        assert!(YtOptions::default().ytdlp_args().is_empty());
        let o = YtOptions {
            cookies_browser: Some("firefox".into()),
            cookies_file: Some("/tmp/c.txt".into()),
        };
        assert_eq!(
            o.ytdlp_args(),
            [
                "--cookies-from-browser",
                "firefox",
                "--cookies",
                "/tmp/c.txt"
            ]
        );
    }
}
