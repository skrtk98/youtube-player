# youtube-player

A YouTube / YouTube Music player written in Rust, with two front ends:

- `youtube-player`: terminal UI (ratatui)
- `youtube-player-gui`: desktop GUI (egui). Video plays in mpv's own window and is controlled from the GUI (pause, seek, volume, previous/next).

Search uses `yt-dlp`, and playback uses an external player.

## Requirements

- `yt-dlp`
- `mpv` (recommended). Without it, `ffplay` is used as a fallback; the GUI's pause, seek and volume controls then don't work.
  - With the ffplay backend, combining separate video and audio streams also needs `ffmpeg`. Without `ffmpeg`, only single-file formats are played (lower quality).
- GUI: OpenGL (it falls back to wgpu). It also works over SSH X forwarding.

## Usage

```sh
cargo run --release --bin youtube-player -- [options] [search query...]
cargo run --release --bin youtube-player-gui -- [options] [search query...]
```

| Option | Description |
|---|---|
| `--music` | Start in YouTube Music mode (audio by default, auto-advance) |
| `--browser SPEC` | Use a browser's login cookies (`firefox`, `chrome`, `"chrome:Profile 1"` …). Needed for members-only and age-restricted videos |
| `--cookies FILE` | Use a `cookies.txt` exported from a logged-in browser (for machines without a browser). Can't be combined with `--browser` |

### TUI keys

| Mode | Key | Action |
|---|---|---|
| Search box | Enter | Search |
| | Esc / Tab | Move to the results |
| Results | j / k, ↑ / ↓ | Move the selection |
| | Enter / p | Play (video in YouTube mode, audio in Music mode) |
| | a / v | Play audio only / play video |
| | n | Next entry |
| | s / Esc | Stop |
| | m | Switch between YouTube and YouTube Music |
| | / / i / Tab | Back to the search box |
| | q | Quit |
| Any | Ctrl-T | Switch between YouTube and YouTube Music |
| | Ctrl-C | Quit |

In YouTube Music mode, the next result plays automatically when a track ends. Closing the mpv window or pressing `q` in mpv counts as a stop and does not advance.

### GUI

Search at the top, then use ▶ (video) or ♪ (audio) on a row. Double-clicking a row plays it (audio in Music mode). The bottom bar has previous/next, pause, stop, ±10 s, a seek bar, volume and the auto-advance toggle.

## Process handling

Quitting, starting another playback, or receiving SIGTERM/SIGHUP stops the player and its child processes together. In the TUI, the same happens when the terminal itself disappears.

## Known limitations

- ffplay exits with code 0 even when it can't open the audio device, so that case shows as "finished" rather than as a failure.
- YouTube Music search results carry no track length, so it shows as `-:--` (the GUI shows it once playback starts).
- Cookie login was only tested for argument handling; there was no logged-in browser on the development machine.

## License

MIT. See [LICENSE](LICENSE).
