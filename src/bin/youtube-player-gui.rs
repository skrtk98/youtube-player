//! GUI front end (egui). Search and the result list live in this window;
//! video plays in mpv's own window and is controlled over mpv's JSON IPC.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use eframe::egui;

use youtube_player::cli::{self, parse_args};
use youtube_player::mpv_ipc;
use youtube_player::player::{self, Backend, Outcome, Playback};
use youtube_player::proc;
use youtube_player::youtube::{SearchJob, Source, Video, YtOptions, format_duration};

const SEARCH_LIMIT: usize = 30;

struct GuiApp {
    backend: Backend,
    source: Source,
    opts: YtOptions,
    query: String,
    search: Option<SearchJob>,
    videos: Vec<Video>,
    selected: Option<usize>,
    playback: Option<Playback>,
    /// Volume carried over between tracks (0..=100).
    volume: f64,
    /// Seek position while the user drags the slider.
    seek_drag: Option<f64>,
    autoplay: bool,
    status: String,
    focus_search: bool,
}

impl GuiApp {
    fn new(cc: &eframe::CreationContext<'_>, backend: Backend, args: cli::Args) -> Self {
        install_cjk_font(&cc.egui_ctx);
        let mut app = GuiApp {
            backend,
            source: args.source,
            opts: args.opts,
            query: args.query,
            search: None,
            videos: Vec::new(),
            selected: None,
            playback: None,
            volume: 70.0,
            seek_drag: None,
            autoplay: true,
            status: match backend {
                Backend::Mpv => "検索ワードを入力してください".into(),
                _ => format!(
                    "{} で再生します（mpv がないため一時停止・シーク・音量は使えません）",
                    backend.name()
                ),
            },
            focus_search: true,
        };
        if !app.query.trim().is_empty() {
            app.start_search();
        }
        app
    }

    fn start_search(&mut self) {
        let query = self.query.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.search = None; // kills the previous search
        match SearchJob::start(&query, SEARCH_LIMIT, self.source, &self.opts) {
            Ok(job) => {
                self.status = format!("{} を検索中: {query}", self.source.label());
                self.search = Some(job);
            }
            Err(e) => self.status = format!("検索に失敗しました: {e:#}"),
        }
    }

    fn play(&mut self, index: usize, audio_only: bool, ctx: &egui::Context) {
        let Some(video) = self.videos.get(index).cloned() else {
            return;
        };
        self.selected = Some(index);
        // Kill the old player (and close its IPC connection) first.
        self.playback = None;
        self.seek_drag = None;
        match player::play(
            self.backend,
            &video,
            audio_only,
            &self.opts,
            Some(self.volume),
        ) {
            Ok(pb) => {
                ctx.request_repaint();
                self.status = format!(
                    "{}: {}",
                    if audio_only {
                        "音声を再生中"
                    } else {
                        "再生中"
                    },
                    video.title
                );
                self.playback = Some(pb);
            }
            Err(e) => self.status = format!("再生に失敗しました: {e:#}"),
        }
    }

    fn stop(&mut self) {
        if let Some(pb) = self.playback.take() {
            self.status = format!("停止しました: {}", pb.video.title);
        }
    }

    fn current_index(&self) -> Option<usize> {
        let pb = self.playback.as_ref()?;
        self.videos.iter().position(|v| v.id == pb.video.id)
    }

    fn play_offset(&mut self, offset: isize, ctx: &egui::Context) {
        let Some(pb) = &self.playback else { return };
        let audio_only = pb.audio_only;
        let Some(i) = self.current_index() else {
            return;
        };
        let Some(next) = i
            .checked_add_signed(offset)
            .filter(|n| *n < self.videos.len())
        else {
            self.status = "前後の曲がありません".into();
            return;
        };
        self.play(next, audio_only, ctx);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.search.as_mut().and_then(|j| j.poll()) {
            self.search = None;
            match result {
                Ok(videos) => {
                    self.status = format!("{} 件見つかりました", videos.len());
                    self.selected = (!videos.is_empty()).then_some(0);
                    self.videos = videos;
                }
                Err(e) => self.status = format!("検索に失敗しました: {e:#}"),
            }
        }
        if let Some(outcome) = self.playback.as_mut().and_then(|p| p.poll()) {
            let pb = self.playback.take().expect("polled above");
            match outcome {
                Outcome::Finished => {
                    let next = self
                        .videos
                        .iter()
                        .position(|v| v.id == pb.video.id)
                        .map(|i| i + 1)
                        .filter(|n| *n < self.videos.len());
                    match next {
                        Some(n) if self.autoplay => self.play(n, pb.audio_only, ctx),
                        _ => self.status = format!("再生が終わりました: {}", pb.video.title),
                    }
                }
                Outcome::Stopped => self.status = format!("停止しました: {}", pb.video.title),
                Outcome::Failed(why) => {
                    self.status = format!("再生に失敗しました（{why}）: {}", pb.video.title)
                }
            }
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for source in [Source::YouTube, Source::Music] {
                if ui
                    .selectable_label(self.source == source, source.label())
                    .clicked()
                    && self.source != source
                {
                    self.source = source;
                    // Music plays one song after another by default.
                    self.start_search();
                }
            }
            ui.separator();
            let search_button =
                ui.add_enabled(!self.query.trim().is_empty(), egui::Button::new("検索"));
            let edit = ui.add_sized(
                [ui.available_width(), 24.0],
                egui::TextEdit::singleline(&mut self.query).hint_text("検索ワード"),
            );
            if self.focus_search {
                edit.request_focus();
                self.focus_search = false;
            }
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter || search_button.clicked() {
                self.start_search();
            }
        });
    }

    fn results(&mut self, ui: &mut egui::Ui) {
        if self.videos.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.weak(if self.search.is_some() {
                    "検索中…"
                } else {
                    "結果はまだありません"
                });
            });
            return;
        }
        let playing = self.current_index();
        let default_audio = self.source == Source::Music;
        let mut action: Option<(usize, bool)> = None;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                for (i, v) in self.videos.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.small_button("▶").on_hover_text("動画を再生").clicked() {
                            action = Some((i, false));
                        }
                        if ui.small_button("♪").on_hover_text("音声だけ再生").clicked() {
                            action = Some((i, true));
                        }
                        ui.monospace(format!("{:>8}", v.duration_label()));
                        let marker = if playing == Some(i) { "● " } else { "" };
                        let row = ui.selectable_label(
                            self.selected == Some(i),
                            format!("{marker}{}", v.title),
                        );
                        if row.clicked() {
                            self.selected = Some(i);
                        }
                        if row.double_clicked() {
                            action = Some((i, default_audio));
                        }
                        if !v.channel.is_empty() {
                            ui.weak(&v.channel);
                        }
                    });
                }
            });
        if let Some((i, audio)) = action {
            self.play(i, audio, ui.ctx());
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let state = self
            .playback
            .as_ref()
            .and_then(|p| p.ipc())
            .map(|i| i.state())
            .unwrap_or_default();
        let has_ipc = self.playback.as_ref().and_then(|p| p.ipc()).is_some() && state.connected;
        let playing = self.playback.is_some();

        match &self.playback {
            Some(pb) => ui.strong(&pb.video.title),
            None => ui.weak("停止中"),
        };

        ui.horizontal(|ui| {
            if ui.add_enabled(playing, egui::Button::new("前へ")).clicked() {
                self.play_offset(-1, ui.ctx());
            }
            let pause_label = if state.paused {
                "再開"
            } else {
                "一時停止"
            };
            if ui
                .add_enabled(
                    has_ipc,
                    egui::Button::new(pause_label).min_size(egui::vec2(72.0, 0.0)),
                )
                .clicked()
                && let Some(ipc) = self.playback.as_ref().and_then(|p| p.ipc())
            {
                ipc.set_pause(!state.paused);
            }
            if ui.add_enabled(playing, egui::Button::new("停止")).clicked() {
                self.stop();
            }
            if ui.add_enabled(playing, egui::Button::new("次へ")).clicked() {
                self.play_offset(1, ui.ctx());
            }
            if ui
                .add_enabled(has_ipc, egui::Button::new("-10秒"))
                .clicked()
                && let Some(ipc) = self.playback.as_ref().and_then(|p| p.ipc())
            {
                ipc.seek_by(-10.0);
            }
            if ui
                .add_enabled(has_ipc, egui::Button::new("+10秒"))
                .clicked()
                && let Some(ipc) = self.playback.as_ref().and_then(|p| p.ipc())
            {
                ipc.seek_by(10.0);
            }
            ui.separator();
            ui.label("音量");
            let vol = ui.add(egui::Slider::new(&mut self.volume, 0.0..=100.0).show_value(false));
            if vol.changed()
                && let Some(ipc) = self.playback.as_ref().and_then(|p| p.ipc())
            {
                ipc.set_volume(self.volume);
            }
            ui.separator();
            ui.checkbox(&mut self.autoplay, "連続再生");
        });

        // Seek bar.
        ui.horizontal(|ui| {
            let duration = state.duration.filter(|d| *d > 0.0);
            let pos = self.seek_drag.or(state.time_pos).unwrap_or(0.0);
            let time_text = match duration {
                Some(d) => format!(
                    "{} / {}",
                    format_duration(pos as u64),
                    format_duration(d as u64)
                ),
                None if playing && state.buffering => "読み込み中…".to_string(),
                None => format_duration(pos as u64),
            };
            ui.monospace(time_text);
            let mut value = pos;
            ui.spacing_mut().slider_width = ui.available_width().max(50.0);
            let slider = ui.add_enabled(
                has_ipc && duration.is_some(),
                egui::Slider::new(&mut value, 0.0..=duration.unwrap_or(1.0)).show_value(false),
            );
            if slider.dragged() {
                self.seek_drag = Some(value);
            }
            if (slider.drag_stopped() || (slider.changed() && !slider.dragged()))
                && let Some(ipc) = self.playback.as_ref().and_then(|p| p.ipc())
            {
                ipc.seek_to(value);
                self.seek_drag = None;
            }
        });

        if let Some(v) = state.volume
            && self.seek_drag.is_none()
            && (v - self.volume).abs() > 0.5
            && !ui.ctx().egui_is_using_pointer()
        {
            // Keep the slider in sync with volume changes made inside mpv.
            self.volume = v.clamp(0.0, 100.0);
        }
    }
}

impl eframe::App for GuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);

        egui::Panel::top("search").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("controls").show(ui, |ui| {
            ui.add_space(4.0);
            self.controls(ui);
            ui.separator();
            ui.horizontal(|ui| {
                if self.search.is_some() {
                    ui.spinner();
                }
                ui.label(&self.status);
            });
            ui.add_space(2.0);
        });
        egui::CentralPanel::default().show(ui, |ui| self.results(ui));

        if self.search.is_some() || self.playback.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

/// egui's bundled fonts have no Japanese glyphs; add a system CJK font as a
/// fallback so titles do not render as boxes.
fn install_cjk_font(ctx: &egui::Context) {
    let mut candidates: Vec<String> = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", "sans:lang=ja"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    candidates.extend(
        [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        ]
        .map(String::from),
    );
    let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("cjk".into(), Arc::new(egui::FontData::from_owned(bytes)));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("cjk".into());
    }
    ctx.set_fonts(fonts);
}

fn main() -> Result<()> {
    let Some(args) = parse_args(std::env::args().skip(1))? else {
        println!("{}", cli::usage("youtube-player-gui", "GUI"));
        return Ok(());
    };
    let backend = Backend::detect()?;
    proc::reset_sigchld();
    mpv_ipc::remove_stale_sockets();

    // On SIGTERM/SIGHUP/SIGINT, kill player processes (they live in their own
    // process groups and would otherwise outlive us) and exit.
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ])?;
    std::thread::spawn(move || {
        if let Some(sig) = signals.forever().next() {
            proc::kill_all_and_exit(128 + sig);
        }
    });

    // OpenGL (glow) first: it also works over SSH X forwarding, where wgpu
    // cannot create a surface. Fall back to wgpu if OpenGL is unavailable.
    let run = |renderer: eframe::Renderer, args: cli::Args| {
        let options = eframe::NativeOptions {
            renderer,
            viewport: egui::ViewportBuilder::default()
                .with_title("YouTube Player")
                .with_inner_size([960.0, 640.0])
                .with_min_inner_size([480.0, 320.0]),
            ..Default::default()
        };
        eframe::run_native(
            "youtube-player",
            options,
            Box::new(move |cc| Ok(Box::new(GuiApp::new(cc, backend, args)))),
        )
    };
    match run(eframe::Renderer::Glow, args.clone()) {
        Ok(()) => Ok(()),
        Err(glow_err) => {
            eprintln!("OpenGL renderer failed ({glow_err}); trying wgpu");
            run(eframe::Renderer::Wgpu, args).map_err(|e| anyhow::anyhow!("GUI failed: {e}"))
        }
    }
}
