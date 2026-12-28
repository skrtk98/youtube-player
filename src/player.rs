//! Playback through an external player (mpv preferred, ffplay as fallback).

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::mpv_ipc::{self, MpvIpc};
use crate::proc::{Exit, GroupChild};
use crate::youtube::{Video, YtOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// mpv resolves YouTube URLs itself through its yt-dlp hook.
    Mpv,
    /// `yt-dlp -o - URL | ffplay -`. `merge` is true when ffmpeg is available,
    /// which yt-dlp needs to combine separate video and audio streams.
    Ffplay { merge: bool },
}

impl Backend {
    pub fn detect() -> Result<Self> {
        if which("mpv") {
            Ok(Backend::Mpv)
        } else if which("ffplay") {
            Ok(Backend::Ffplay {
                merge: which("ffmpeg"),
            })
        } else {
            bail!("neither mpv nor ffplay was found on PATH")
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Backend::Mpv => "mpv",
            Backend::Ffplay { merge: true } => "ffplay",
            Backend::Ffplay { merge: false } => "ffplay (no ffmpeg: single-file formats only)",
        }
    }
}

pub fn which(cmd: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            dir.join(cmd)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Outcome of a playback that ended on its own.
pub enum Outcome {
    /// Reached the end of the media.
    Finished,
    /// The user closed the player (mpv: `q` or the window's close button).
    Stopped,
    /// Something went wrong; the string says what.
    Failed(String),
}

/// What ffplay logs (at `error` level) once every audio device configuration
/// has been rejected. It still exits with code 0 afterwards.
const FFPLAY_AUDIO_FAILURE: &[u8] = b"audio open failed";

/// Drains ffplay's stderr on a thread, watching for an audio-open failure.
struct FfplayLog {
    audio_failed: Arc<AtomicBool>,
    reader: JoinHandle<()>,
}

impl FfplayLog {
    fn watch(stderr: impl Read + Send + 'static) -> Self {
        let audio_failed = Arc::new(AtomicBool::new(false));
        let flag = audio_failed.clone();
        let reader = thread::spawn(move || {
            let mut stderr = BufReader::new(stderr);
            // Bytes, not `String`: titles and metadata need not be UTF-8, and
            // the pipe must keep being drained so ffplay never blocks on it.
            let mut line = Vec::new();
            while stderr.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                if line
                    .windows(FFPLAY_AUDIO_FAILURE.len())
                    .any(|w| w == FFPLAY_AUDIO_FAILURE)
                {
                    flag.store(true, Ordering::SeqCst);
                }
                line.clear();
            }
        });
        FfplayLog {
            audio_failed,
            reader,
        }
    }
}

/// A running playback. All spawned processes are killed when this is dropped.
pub struct Playback {
    pub video: Video,
    pub audio_only: bool,
    /// mpv control connection (mpv backend only). Declared before `player` so
    /// it is closed before mpv is killed.
    ipc: Option<MpvIpc>,
    /// Optional downloader feeding the player (ffplay backend only).
    downloader: Option<GroupChild>,
    /// ffplay's log (ffplay backend only).
    ffplay_log: Option<FfplayLog>,
    player: GroupChild,
    /// When the player exit was first seen (used to let reader threads drain).
    exited_at: Option<Instant>,
}

impl Playback {
    /// The mpv control connection, if the backend is mpv.
    pub fn ipc(&self) -> Option<&MpvIpc> {
        self.ipc.as_ref()
    }

    /// `Some` once the player has exited.
    pub fn poll(&mut self) -> Option<Outcome> {
        let exit = self.player.poll_exit()?;
        // Checked before the downloader: once ffplay gives up, yt-dlp can fail
        // on the broken pipe, which would hide the real cause.
        if let Some(log) = &self.ffplay_log {
            let exited_at = *self.exited_at.get_or_insert_with(Instant::now);
            if !log.reader.is_finished() && exited_at.elapsed() < Duration::from_secs(1) {
                return None;
            }
            if log.audio_failed.load(Ordering::SeqCst) {
                return Some(Outcome::Failed(
                    "ffplay could not open the audio device".to_string(),
                ));
            }
        }
        // If the downloader failed with a real exit code, that is the root cause.
        // (A signal such as SIGPIPE just means the player stopped reading.)
        if let Some(Exit::Code(c)) = self.downloader.as_mut().and_then(|d| d.poll_exit())
            && c != 0
        {
            return Some(Outcome::Failed(format!("yt-dlp exited with code {c}")));
        }
        let Some(ipc) = &self.ipc else {
            return Some(if exit.success() {
                Outcome::Finished
            } else {
                Outcome::Failed(format!("player ended with {exit}"))
            });
        };
        // mpv sends `end-file` just before exiting; give the IPC thread a
        // moment to read it (it finishes as soon as the socket closes).
        let exited_at = *self.exited_at.get_or_insert_with(Instant::now);
        if !ipc.reader_done() && exited_at.elapsed() < Duration::from_secs(1) {
            return None;
        }
        let state = ipc.state();
        Some(end_file_outcome(
            state.end_reason.as_deref(),
            state.end_error.as_deref(),
            exit,
        ))
    }
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

/// Classify how mpv ended. mpv's exit code is 0 both at end of file and when
/// the user quits, so the `end-file` reason from IPC decides. Without it
/// (IPC never connected), a clean exit is treated as a stop rather than a
/// finish, so a closed window never triggers auto-advance.
pub fn end_file_outcome(reason: Option<&str>, error: Option<&str>, exit: Exit) -> Outcome {
    match reason {
        Some("eof") => Outcome::Finished,
        Some("error") => Outcome::Failed(match error {
            Some(e) => format!("mpv: {e}"),
            None => "mpv: playback error".to_string(),
        }),
        _ if !exit.success() => Outcome::Failed(format!("mpv ended with {exit}")),
        _ => Outcome::Stopped,
    }
}

const VIDEO_FORMAT: &str = "bv*[height<=1080]+ba/b";

pub fn play(
    backend: Backend,
    video: &Video,
    audio_only: bool,
    opts: &YtOptions,
    initial_volume: Option<f64>,
) -> Result<Playback> {
    let url = video.url();
    let mut ipc = None;
    let mut ffplay_log = None;
    let (downloader, player) = match backend {
        Backend::Mpv => {
            let mut cmd = Command::new("mpv");
            quiet(&mut cmd)
                .arg("--no-terminal")
                .arg(format!("--title={}", video.title))
                .arg(format!("--ytdl-format={VIDEO_FORMAT}"));
            if let Some(b) = &opts.cookies_browser {
                // Validated in main: no ',' (mpv's key-value list separator).
                cmd.arg(format!(
                    "--ytdl-raw-options-append=cookies-from-browser={b}"
                ));
            }
            if let Some(f) = &opts.cookies_file {
                cmd.arg(format!("--ytdl-raw-options-append=cookies={f}"));
            }
            if audio_only {
                cmd.arg("--no-video");
            } else {
                cmd.arg("--force-window=immediate");
            }
            if let Some(v) = initial_volume {
                cmd.arg(format!("--volume={}", v.clamp(0.0, 100.0).round()));
            }
            let socket = mpv_ipc::socket_path();
            cmd.arg(format!("--input-ipc-server={}", socket.display()));
            cmd.arg("--").arg(&url);
            let player = GroupChild::spawn(&mut cmd).context("failed to start mpv")?;
            ipc = Some(MpvIpc::connect(&socket, || {}));
            (None, player)
        }
        Backend::Ffplay { merge } => {
            let format = match (audio_only, merge) {
                (true, _) => "ba/b",
                (false, true) => VIDEO_FORMAT,
                (false, false) => "b",
            };
            let mut dl = Command::new("yt-dlp");
            quiet(&mut dl)
                .stdout(Stdio::piped())
                .args(["-q", "--no-warnings", "--no-part", "-f", format, "-o", "-"])
                .args(opts.ytdlp_args())
                .arg("--")
                .arg(&url);
            // Guard owns the group from here; any error below drops (kills) it.
            let mut dl = GroupChild::spawn(&mut dl).context("failed to start yt-dlp")?;
            let pipe = dl.inner_mut().stdout.take().expect("stdout was piped");

            let mut ff = Command::new("ffplay");
            quiet(&mut ff)
                .stdin(Stdio::from(pipe))
                .stderr(Stdio::piped())
                .args(["-autoexit", "-loglevel", "error", "-window_title"])
                .arg(&video.title);
            if audio_only {
                ff.arg("-nodisp");
            }
            ff.arg("-");
            let mut player = GroupChild::spawn(&mut ff).context("failed to start ffplay")?;
            let stderr = player.inner_mut().stderr.take().expect("stderr was piped");
            ffplay_log = Some(FfplayLog::watch(stderr));
            (Some(dl), player)
        }
    };
    Ok(Playback {
        video: video.clone(),
        audio_only,
        ipc,
        downloader,
        ffplay_log,
        player,
        exited_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(o: Outcome) -> String {
        match o {
            Outcome::Finished => "finished".into(),
            Outcome::Stopped => "stopped".into(),
            Outcome::Failed(e) => format!("failed: {e}"),
        }
    }

    use crate::youtube::Source;

    fn sh(script: &str) -> GroupChild {
        let mut cmd = Command::new("sh");
        quiet(&mut cmd).stderr(Stdio::piped()).args(["-c", script]);
        GroupChild::spawn(&mut cmd).unwrap()
    }

    /// Run `script` as a stand-in for ffplay and wait for the outcome.
    fn ffplay_outcome(script: &str, downloader: Option<GroupChild>) -> String {
        let mut player = sh(script);
        let log = FfplayLog::watch(player.inner_mut().stderr.take().unwrap());
        let mut playback = Playback {
            video: Video {
                id: "id".into(),
                title: "title".into(),
                source: Source::YouTube,
                channel: String::new(),
                duration: None,
            },
            audio_only: true,
            ipc: None,
            downloader,
            ffplay_log: Some(log),
            player,
            exited_at: None,
        };
        let start = Instant::now();
        loop {
            if let Some(o) = playback.poll() {
                return kind(o);
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no outcome");
            thread::sleep(Duration::from_millis(10));
        }
    }

    const AUDIO_FAILED: &str = "failed: ffplay could not open the audio device";

    #[test]
    fn ffplay_audio_open_failure_is_not_finished() {
        let script = r"printf '\377\nNo more combinations to try, audio open failed\n' >&2";
        assert_eq!(ffplay_outcome(script, None), AUDIO_FAILED);
    }

    #[test]
    fn ffplay_audio_failure_wins_over_downloader_error() {
        let mut dl = sh("exit 1");
        while dl.poll_exit().is_none() {
            thread::sleep(Duration::from_millis(10));
        }
        let script = "echo 'audio open failed' >&2";
        assert_eq!(ffplay_outcome(script, Some(dl)), AUDIO_FAILED);
    }

    #[test]
    fn ffplay_other_errors_still_finish() {
        let script = "echo 'Invalid data found when processing input' >&2";
        assert_eq!(ffplay_outcome(script, None), "finished");
    }

    #[test]
    fn classifies_mpv_end() {
        let ok = Exit::Code(0);
        assert_eq!(kind(end_file_outcome(Some("eof"), None, ok)), "finished");
        assert_eq!(kind(end_file_outcome(Some("quit"), None, ok)), "stopped");
        assert_eq!(kind(end_file_outcome(Some("stop"), None, ok)), "stopped");
        // No IPC info: a clean exit must not count as finished (no auto-advance).
        assert_eq!(kind(end_file_outcome(None, None, ok)), "stopped");
        assert_eq!(
            kind(end_file_outcome(
                Some("error"),
                Some("unrecognized file format"),
                Exit::Code(2)
            )),
            "failed: mpv: unrecognized file format"
        );
        assert_eq!(
            kind(end_file_outcome(None, None, Exit::Code(2))),
            "failed: mpv ended with exit code 2"
        );
    }
}
