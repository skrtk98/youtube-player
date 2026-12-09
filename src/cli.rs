//! Command-line options shared by the TUI and GUI.

use anyhow::Result;

use crate::youtube::{Source, YtOptions};

/// Help text for a binary named `bin` (`kind` = "TUI" or "GUI").
pub fn usage(bin: &str, kind: &str) -> String {
    format!(
        "\
usage: {bin} [--music] [--browser SPEC] [--cookies FILE] [QUERY...]

{kind} YouTube / YouTube Music player. Requires yt-dlp and mpv (or ffplay).

options:
  --music              start in YouTube Music mode (audio, auto-advance)
  --browser SPEC       use this browser's login cookies (yt-dlp
                       --cookies-from-browser), e.g. firefox, chrome,
                       \"chrome:Profile 1\". Needed for members-only videos.
  --cookies FILE       use a Netscape-format cookies.txt exported from a
                       logged-in browser (for machines without one).
  -h, --help           show this help"
    )
}

#[derive(Clone)]
pub struct Args {
    pub source: Source,
    pub opts: YtOptions,
    pub query: String,
}

/// Parse command-line arguments. `Ok(None)` means `--help` was requested.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Args>> {
    let mut source = Source::YouTube;
    let mut opts = YtOptions::default();
    let mut words = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--music" => source = Source::Music,
            "--browser" => {
                let spec = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--browser needs a value"))?;
                if spec.is_empty() || spec.contains(',') {
                    anyhow::bail!("invalid --browser value: {spec:?}");
                }
                opts.cookies_browser = Some(spec);
            }
            "--cookies" => {
                let file = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--cookies needs a file path"))?;
                if !std::path::Path::new(&file).is_file() {
                    anyhow::bail!("cookies file not found: {file}");
                }
                if file.contains(',') {
                    anyhow::bail!("cookies file path must not contain ',': {file}");
                }
                opts.cookies_file = Some(file);
            }
            "--" => {
                words.extend(it.by_ref());
            }
            s if s.starts_with("--") => anyhow::bail!("unknown option: {s} (see --help)"),
            _ => words.push(a),
        }
    }
    if opts.cookies_browser.is_some() && opts.cookies_file.is_some() {
        // yt-dlp would merge every browser cookie (all sites) into the jar and
        // save it back to the --cookies file.
        anyhow::bail!("--browser and --cookies cannot be used together");
    }
    Ok(Some(Args {
        source,
        opts,
        query: words.join(" "),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(v: &[&str]) -> Result<Option<Args>> {
        parse_args(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_args() {
        let a = parse(&[
            "--music",
            "--browser",
            "chrome:Profile 1",
            "yoasobi",
            "idol",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(a.source, Source::Music);
        assert_eq!(a.opts.cookies_browser.as_deref(), Some("chrome:Profile 1"));
        assert_eq!(a.query, "yoasobi idol");
        assert!(parse(&["-h"]).unwrap().is_none());
        assert!(parse(&["--browser"]).is_err());
        assert!(parse(&["--browser", "a,b"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["--cookies", "/nonexistent/c.txt"]).is_err());
        assert!(parse(&["--cookies"]).is_err());
        assert!(parse(&["--browser", "firefox", "--cookies", "Cargo.toml"]).is_err());
        let a = parse(&["--cookies", "Cargo.toml"]).unwrap().unwrap();
        assert_eq!(a.opts.cookies_file.as_deref(), Some("Cargo.toml"));
        let a = parse(&["--", "--music"]).unwrap().unwrap();
        assert_eq!(a.query, "--music");
        assert_eq!(a.source, Source::YouTube);
    }
}
