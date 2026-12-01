//! The editing screen: video preview, word-linked transcript, timeline with
//! cuts, text overlays, slides, camera layout and re-recorded narration.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result};
use egui::{Align, Align2, Color32, FontFamily, FontId, Key, Pos2, Rect, RichText, Sense, Stroke, Vec2, pos2, vec2};

use crate::player::{Player, preview_size};
use crate::project::{Background, CameraMode, Corner, Overlay, Project, Range, Slide, Voiceover, Word, word_at};
use crate::transcribe;
use crate::voiceover::Microphone;

pub const OVERLAY_FONT: &str = "overlay";

const SELECTION: Color32 = Color32::from_rgba_premultiplied(40, 90, 160, 90);
const CUT: Color32 = Color32::from_rgba_premultiplied(150, 30, 30, 150);
const CURRENT_WORD: Color32 = Color32::from_rgb(120, 95, 10);
const SELECTED_WORD: Color32 = Color32::from_rgb(35, 70, 125);
const SEGMENT: Color32 = Color32::from_rgb(230, 180, 40);
const OVERLAY_BAR: Color32 = Color32::from_rgb(60, 140, 90);
const WAVE: Color32 = Color32::from_rgb(70, 170, 200);
const SLIDE_BAR: Color32 = Color32::from_rgb(120, 80, 170);
const CAMERA_FULL: Color32 = Color32::from_rgb(220, 120, 40);
const CAMERA_PIP: Color32 = Color32::from_rgb(170, 110, 60);
const VOICEOVER: Color32 = Color32::from_rgba_premultiplied(120, 60, 140, 70);
const WARNING: Color32 = Color32::from_rgb(230, 90, 90);

/// Width of the timeline's hover previews, in pixels.
const THUMB_WIDTH: u32 = 200;

/// Seconds between the timeline's hover previews: one per second, at most about 450 in all.
fn thumbnail_step(duration: f64) -> f64 {
    (duration / 450.0).max(1.0)
}

/// A change of which sound plays over a re-recorded stretch.
enum TakeSwitch {
    /// The recording's own sound over the range.
    Original(Range),
    /// Spare take `i` instead of what is in use.
    Spare(usize),
    /// Drop spare take `i` from the project.
    Forget(usize),
}

/// Seconds counted down before a re-recording starts.
const COUNTDOWN: f64 = 3.0;

/// A background task reporting progress and a final result.
struct Job<T> {
    rx: mpsc::Receiver<JobMsg<T>>,
    label: String,
    progress: f32,
}

enum JobMsg<T> {
    Progress(String, f32),
    Done(Result<T>),
}

impl<T: Send + 'static> Job<T> {
    fn spawn(
        ctx: &egui::Context,
        label: &str,
        work: impl FnOnce(Box<dyn Fn(String, f32) + Send>) -> Result<T> + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let progress_ctx = ctx.clone();
            let report = Box::new(move |label: String, p: f32| {
                let _ = progress_tx.send(JobMsg::Progress(label, p));
                progress_ctx.request_repaint();
            });
            let _ = tx.send(JobMsg::Done(work(report)));
            ctx.request_repaint();
        });
        Self { rx, label: label.to_string(), progress: 0.0 }
    }

    /// Drains progress messages; returns the result once finished.
    fn poll(&mut self) -> Option<Result<T>> {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                JobMsg::Progress(label, p) => (self.label, self.progress) = (label, p),
                JobMsg::Done(r) => return Some(r),
            }
        }
        None
    }

    fn ui(&self, ui: &mut egui::Ui) {
        ui.add(
            egui::ProgressBar::new(self.progress)
                .desired_width(160.0)
                .text(format!("{} {:.0}%", self.label, self.progress * 100.0)),
        );
    }
}

/// Identifies a slide picture: resolved file, page and clip position.
type SlideKey = (PathBuf, u32, u64);

enum SlideImage {
    Loading(Job<egui::ColorImage>),
    Ready(egui::TextureHandle),
    Failed(String),
}

/// A slide being created or edited in the dialog.
struct SlideDraft {
    index: Option<usize>,
    slide: Slide,
}

/// Loads an image file for display, at most 1600 pixels wide.
fn load_image(path: &Path) -> Result<egui::ColorImage> {
    let img = image::open(path).with_context(|| format!("reading {}", path.display()))?;
    let img = if img.width() > 1600 { img.resize(1600, 1600 * img.height() / img.width(), image::imageops::FilterType::Triangle) } else { img };
    let rgba = img.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()))
}

/// The largest rect with `aspect` (w/h) centred in `outer`.
fn fit_rect(outer: Rect, aspect: f32) -> Rect {
    let mut size = vec2(outer.width(), outer.width() / aspect);
    if size.y > outer.height() {
        size = vec2(outer.height() * aspect, outer.height());
    }
    Rect::from_center_size(outer.center(), size)
}

/// Recording the narration for a range again, over the edited video.
struct Dub {
    range: Range,
    /// Seconds of the range left after the cuts: how long the take runs.
    length: f64,
    /// What is said there now, to read from.
    script: String,
    /// The edited picture of the range, playing while the take is recorded.
    texture: Option<egui::TextureHandle>,
    stage: DubStage,
}

enum DubStage {
    /// Rendering the edited picture of the range.
    Preparing(Job<PathBuf>),
    /// Showing its first frame, waiting for Start.
    Ready(Player),
    /// The microphone is already running, so that it has settled by the time
    /// the take starts.
    Countdown { clip: Player, mic: Microphone, go: Instant },
    /// `offset`: seconds into the microphone file where the picture started.
    Recording { clip: Player, mic: Microphone, offset: f64 },
    /// Cutting the take out of the microphone file and transcribing it.
    Saving(Job<Voiceover>),
    Failed(String),
}

impl Dub {
    fn clip(&mut self) -> Option<&mut Player> {
        match &mut self.stage {
            DubStage::Ready(clip) | DubStage::Countdown { clip, .. } | DubStage::Recording { clip, .. } => Some(clip),
            _ => None,
        }
    }
}

/// An overlay being created or edited in the dialog.
struct Draft {
    index: Option<usize>,
    overlay: Overlay,
}

pub enum Action {
    Home,
}

pub struct Editor {
    pub project: Project,
    /// The words as heard: the recording's, with re-recorded ranges replaced.
    words: Vec<Word>,
    /// Re-recording in progress.
    dub: Option<Dub>,
    /// How the takes are spliced in, as of the last audio render.
    audio_key: Option<String>,
    /// The sound on the source timeline (cleaned up, takes spliced in), or
    /// the recording itself, once known.
    programme: Option<PathBuf>,
    /// The kept ranges `sound` was rendered for.
    sound_cuts: Vec<Range>,
    /// The sound as the export will have it, cuts removed. Once there it
    /// drives playback: it plays straight through, and the picture follows
    /// it, jumping over cuts, so the sound is never interrupted at a cut.
    sound: Option<Player>,
    sound_job: Option<Job<PathBuf>>,
    /// When the picture was last moved to follow the sound.
    last_follow: Instant,
    player: Player,
    texture: Option<egui::TextureHandle>,
    pos: f64,
    selection: Option<Range>,
    anchor_word: Option<usize>,
    /// Visible timeline window: start and length in seconds, on the timeline shown
    /// (the edited video's when `edited_view`, else the recording's).
    view: (f64, f64),
    /// The timeline shows the edited video: cut parts collapse to thin marks.
    edited_view: bool,
    /// The project's kept ranges, refreshed every frame for the timeline's time mapping.
    kept: Vec<Range>,
    drag_from: Option<f64>,
    draft: Option<Draft>,
    placing: bool,
    slide_draft: Option<SlideDraft>,
    /// Earlier states of the edits (words excluded) for undo.
    undo: Vec<Project>,
    /// Camera track player, kept in step with `player`.
    camera: Option<Player>,
    camera_texture: Option<egui::TextureHandle>,
    /// The latest camera frame as decoded, before its background is replaced.
    camera_raw: Option<crate::player::Frame>,
    /// The camera texture needs redrawing (new frame, new matte or new background).
    camera_dirty: bool,
    /// Cuts the person out of camera frames while a background is set.
    live_matte: Option<crate::cutout::LiveMatte>,
    /// Number of the matte the camera texture was drawn with.
    matte_seen: u64,
    /// `camera_raw` has been handed to `live_matte`.
    camera_submitted: bool,
    /// The background picture at the camera preview's size: (file, size, RGBA).
    background_pixels: Option<(PathBuf, (usize, usize), Vec<u8>)>,
    /// The last background picture chosen, so B can come back to it.
    last_background_image: Option<PathBuf>,
    /// Slide pictures for the preview, by slide file/page.
    slide_images: HashMap<SlideKey, SlideImage>,
    /// Modification time of the edit file as we last wrote or read it.
    edit_mtime: Option<SystemTime>,
    last_reload_check: Instant,
    /// The words, and why saving them failed if it did.
    transcription: Option<Job<(Vec<Word>, Option<String>)>>,
    /// Loudness envelope (see `media::audio_peaks`), empty until loaded.
    waveform: Vec<f32>,
    /// Background-noise level in dB; the waveform is drawn from here up to 0 dB.
    waveform_floor_db: f32,
    waveform_job: Option<Job<Vec<f32>>>,
    /// Pictures of the recording for the timeline's hover preview, one every `thumb_step` seconds.
    /// RGB pixels of each picture, kept compact: a long recording has hundreds.
    thumbnails: Vec<Vec<u8>>,
    thumb_size: [usize; 2],
    thumb_step: f64,
    thumbnail_job: Option<Job<crate::media::Thumbnails>>,
    /// The hover preview's texture and which thumbnail it shows.
    thumb_texture: Option<(usize, egui::TextureHandle)>,
    /// Renders the cleaned-up narration; playback switches to it when done.
    clean_audio_job: Option<Job<Option<PathBuf>>>,
    ctx: egui::Context,
    export: Option<Job<(PathBuf, Vec<String>)>>,
    /// How the next export shows the transcript.
    captions: crate::captions::Mode,
    message: Option<String>,
    last_scrolled_word: Option<usize>,
}

impl Editor {
    /// Opens a video file (with its edit file, if any) or an edit file.
    pub fn open(path: &Path, ctx: &egui::Context) -> Result<Self> {
        let is_video = !path.extension().is_some_and(|e| e == "toml" || e == "json");
        let project = if is_video && !Project::path_for(path).is_file() && !path.with_extension("scribecut.json").is_file() {
            new_project(path, Vec::new())?
        } else {
            Project::load(path)?
        };
        Self::new(project, ctx)
    }

    pub fn new(project: Project, ctx: &egui::Context) -> Result<Self> {
        let preview = preview_size(project.width, project.height, 1600);
        let player = Player::new(&project.media, preview, ctx.clone())
            .with_context(|| format!("opening {}", project.media.display()))?;
        let duration = project.duration.max(0.1);
        let camera = match project.camera_size {
            Some((w, h)) => Player::silent_stream(&project.media, 1, preview_size(w, h, 640), ctx.clone()).ok(),
            None => None,
        };
        let mut editor = Self {
            words: project.heard_words(),
            dub: None,
            audio_key: crate::voiceover::splice(&project, "", 0, ""),
            programme: None,
            sound_cuts: Vec::new(),
            sound: None,
            sound_job: None,
            last_follow: Instant::now(),
            project,
            player,
            texture: None,
            pos: 0.0,
            selection: None,
            anchor_word: None,
            view: (0.0, duration),
            edited_view: false,
            kept: Vec::new(),
            drag_from: None,
            draft: None,
            placing: false,
            slide_draft: None,
            undo: Vec::new(),
            camera,
            camera_texture: None,
            camera_raw: None,
            camera_dirty: false,
            live_matte: None,
            matte_seen: 0,
            camera_submitted: false,
            background_pixels: None,
            last_background_image: None,
            slide_images: HashMap::new(),
            edit_mtime: None,
            last_reload_check: Instant::now(),
            transcription: None,
            waveform: Vec::new(),
            waveform_floor_db: -50.0,
            waveform_job: None,
            thumbnails: Vec::new(),
            thumb_size: [0, 0],
            thumb_step: thumbnail_step(duration),
            thumbnail_job: None,
            thumb_texture: None,
            clean_audio_job: None,
            ctx: ctx.clone(),
            export: None,
            captions: crate::captions::Mode::default(),
            message: None,
            last_scrolled_word: None,
        };
        {
            let (media, step) = (editor.project.media.clone(), editor.thumb_step);
            editor.thumbnail_job =
                Some(Job::spawn(ctx, "Timeline previews", move |_| crate::media::thumbnails(&media, step, THUMB_WIDTH)));
        }
        if editor.project.has_audio {
            let media = editor.project.media.clone();
            editor.waveform_job = Some(Job::spawn(ctx, "Waveform", move |_| crate::media::audio_peaks(&media)));
            editor.render_audio();
            if editor.project.words.is_empty() {
                editor.start_transcription(ctx);
            }
        }
        editor.save();
        Ok(editor)
    }

    fn start_transcription(&mut self, ctx: &egui::Context) {
        let media = self.project.media.clone();
        self.transcription = Some(Job::spawn(ctx, "Transcribing", move |report| {
            let words = transcribe::transcribe(&media, move |s| match s {
                transcribe::Status::Downloading(p) => report("Downloading model".into(), p),
                transcribe::Status::Transcribing(p) => report("Transcribing".into(), p),
            })
            .inspect_err(|e| eprintln!("scribecut: transcription failed: {e:#}"))?;
            // Saved here, not when the UI picks the words up: a window that is
            // hidden or on another workspace gets no frames, so that could be
            // much later, or never if the app is closed first. Only the
            // transcript files are written; the edit file stays the UI's.
            let saved = crate::edit_file::write_transcript(&media, &words).map_err(|e| {
                eprintln!("scribecut: saving the transcript failed: {e:#}");
                format!("Saving the transcript failed: {e:#}")
            });
            Ok((words, saved.err()))
        }));
    }

    /// Renders the narration for playback (cleaned up, takes spliced in);
    /// playback switches over to it when done.
    fn render_audio(&mut self) {
        let project = self.snapshot();
        self.clean_audio_job = Some(Job::spawn(&self.ctx, "Preparing audio", move |_| crate::audio::render_clean(&project)));
    }

    /// After any change to the edits: the heard words, and the playback
    /// audio if the takes or the cuts inside them changed.
    fn refresh(&mut self) {
        self.words = self.project.heard_words();
        self.camera_dirty = true;
        if let Some(Background::Image(file)) = &self.project.camera_background {
            self.last_background_image = Some(file.clone());
        }
        let key = crate::voiceover::splice(&self.project, "", 0, "");
        if key != self.audio_key {
            self.audio_key = key;
            if self.project.has_audio {
                self.render_audio();
            }
        } else if self.project.kept_ranges() != self.sound_cuts {
            self.render_sound();
        }
    }

    /// Renders the sound with the current cuts removed, from `programme`.
    fn render_sound(&mut self) {
        let Some(programme) = self.programme.clone() else { return };
        let kept = self.project.kept_ranges();
        self.sound_cuts = kept.clone();
        let media = self.project.media.clone();
        self.sound_job =
            Some(Job::spawn(&self.ctx, "Preparing audio", move |_| crate::audio::render_cut(&media, &programme, &kept)));
    }

    /// Plays `file` (the sound with the cuts removed) from now on, with a
    /// silent picture following it.
    fn use_sound(&mut self, file: &Path) {
        let playing = self.player.playing;
        let mut sound = match Player::new(file, (16, 16), self.ctx.clone()) {
            Ok(sound) => sound,
            Err(e) => {
                self.message = Some(format!("Playing the audio: {e:#}"));
                return;
            }
        };
        if self.sound.is_none() {
            let preview = preview_size(self.project.width, self.project.height, 1600);
            match Player::silent(&self.project.media, preview, self.ctx.clone()) {
                Ok(mut player) => {
                    player.seek(self.pos);
                    self.player = player;
                }
                Err(e) => {
                    self.message = Some(format!("Playing the video: {e:#}"));
                    return;
                }
            }
        }
        sound.seek(self.project.output_time(self.pos));
        self.sound = Some(sound);
        if playing {
            self.play();
        }
    }

    fn play(&mut self) {
        if let Some(sound) = &mut self.sound {
            if self.project.cut_at(self.pos).is_some() {
                // Start where the export continues.
                self.pos = self.project.source_time(self.project.output_time(self.pos));
                self.player.seek(self.pos);
            }
            sound.seek(self.project.output_time(self.pos));
            sound.play();
        }
        self.player.play();
    }

    fn pause(&mut self) {
        self.player.pause();
        if let Some(sound) = &mut self.sound {
            sound.pause();
        }
    }

    fn toggle_play(&mut self) {
        if self.player.playing { self.pause() } else { self.play() }
    }

    /// Where playback is: from the sound while it drives playback (moving
    /// the picture over cuts as the sound passes them), else from the picture.
    fn follow_sound(&mut self) {
        let Some(sound) = &mut self.sound else {
            self.pos = self.player.position();
            self.skip_cuts();
            return;
        };
        if let Some(err) = sound.poll() {
            self.message = Some(format!("Playback error: {err}"));
        }
        if !self.player.playing {
            self.pos = self.player.position();
            return;
        }
        if !sound.playing {
            // The end.
            self.player.pause();
            self.pos = self.player.position();
            return;
        }
        let t = self.project.source_time(sound.position());
        let shown = self.player.position();
        let off = (shown - t).abs() > 0.3 && self.last_follow.elapsed() > Duration::from_millis(500);
        if off || (self.project.cut_at(shown).is_some() && self.last_follow.elapsed() > Duration::from_millis(150)) {
            self.player.seek(t);
            self.last_follow = Instant::now();
        }
        self.pos = t;
    }

    fn edit_path(&self) -> PathBuf {
        Project::path_for(&self.project.media)
    }

    fn save(&mut self) {
        match self.project.save() {
            Ok(()) => self.edit_mtime = std::fs::metadata(self.edit_path()).and_then(|m| m.modified()).ok(),
            Err(e) => self.message = Some(format!("Saving failed: {e:#}")),
        }
    }

    /// Picks up changes to the edit file made outside the app (by hand or an agent).
    fn reload_if_changed(&mut self) {
        if self.last_reload_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_reload_check = Instant::now();
        let path = self.edit_path();
        let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return };
        if Some(mtime) == self.edit_mtime {
            return;
        }
        self.edit_mtime = Some(mtime);
        match Project::load(&path) {
            Ok(mut fresh) => {
                fresh.words = std::mem::take(&mut self.project.words);
                self.undo.push(self.snapshot());
                self.project = fresh;
                self.draft = None;
                self.slide_draft = None;
                self.placing = false;
                self.refresh();
                self.message = Some(format!("{} changed - reloaded", path.file_name().unwrap_or_default().to_string_lossy()));
            }
            Err(e) => self.message = Some(format!("Not reloaded, {e:#}")),
        }
    }

    /// The edits without the (large, unchanging) word list.
    fn snapshot(&self) -> Project {
        Project { words: Vec::new(), ..self.project.clone() }
    }

    /// Records the current edits so they can be undone, then applies `f`.
    fn edit(&mut self, f: impl FnOnce(&mut Project)) {
        self.undo.push(self.snapshot());
        f(&mut self.project);
        self.save();
        self.refresh();
    }

    fn undo(&mut self) {
        if let Some(mut previous) = self.undo.pop() {
            previous.words = std::mem::take(&mut self.project.words);
            self.project = previous;
            self.draft = None;
            self.slide_draft = None;
            self.placing = false;
            self.save();
            self.refresh();
        }
    }

    fn seek(&mut self, t: f64) {
        let t = t.clamp(0.0, self.project.duration);
        self.player.seek(t);
        if let Some(sound) = &mut self.sound {
            sound.seek(self.project.output_time(t));
        }
        if let Some(cam) = &mut self.camera {
            cam.seek(t);
        }
        self.pos = t;
    }

    fn cut_selection(&mut self) {
        if let Some(sel) = self.selection.take() {
            self.edit(|p| p.add_cut(sel));
        }
    }

    fn new_overlay_draft(&mut self) {
        let range = self
            .selection
            .unwrap_or_else(|| Range::new(self.pos, (self.pos + 3.0).min(self.project.duration)));
        self.draft = Some(Draft {
            index: None,
            overlay: Overlay {
                start: range.start,
                end: range.end,
                text: String::new(),
                x: 0.5,
                y: 0.85,
                size: 0.06,
                color: [255, 255, 255],
            },
        });
        self.placing = false;
    }

    fn export_script(&mut self) {
        let media = &self.project.media;
        let stem = output_stem(media);
        let mut dialog = rfd::FileDialog::new()
            .set_file_name(format!("{stem}_script.md"))
            .add_filter("Markdown", &["md"]);
        if let Some(dir) = media.parent() {
            dialog = dialog.set_directory(dir);
        }
        let Some(out) = dialog.save_file() else { return };
        self.message = Some(match std::fs::write(&out, crate::script::script(&self.project)) {
            Ok(()) => format!("Script saved to {}", out.display()),
            Err(e) => format!("Saving script failed: {e}"),
        });
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        let media = &self.project.media;
        let stem = output_stem(media);
        let mut dialog = rfd::FileDialog::new()
            .set_file_name(format!("{stem}_edited.mp4"))
            .add_filter("MP4 video", &["mp4"]);
        if let Some(dir) = media.parent() {
            dialog = dialog.set_directory(dir);
        }
        let Some(out) = dialog.save_file() else { return };
        let project = self.project.clone();
        let captions = self.captions;
        self.export = Some(Job::spawn(ctx, "Exporting", move |report| {
            let warnings = crate::export::export(&project, &out, captions, |p| report("Exporting".into(), p))?;
            Ok((out, warnings))
        }));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let ctx = ui.ctx().clone();
        self.reload_if_changed();
        self.poll_jobs();
        if let Some(err) = self.player.poll() {
            self.message = Some(format!("Playback error: {err}"));
        }
        self.follow_sound();
        self.sync_camera();
        if self.player.playing {
            self.follow_playhead();
            ctx.request_repaint();
        } else {
            // Keep checking the edit file for outside changes.
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        self.upload_frame(&ctx);
        self.upload_camera_frame(&ctx);
        self.update_dub(&ctx);
        self.kept = self.project.kept_ranges();
        self.keyboard(&ctx);

        let mut action = None;
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| action = self.toolbar(ui, &ctx));
            ui.add_space(4.0);
        });
        egui::Panel::bottom("timeline").resizable(false).show(ui, |ui| {
            ui.add_space(6.0);
            self.timeline(ui);
            ui.add_space(6.0);
        });
        egui::Panel::right("side").resizable(true).default_size(400.0).show(ui, |ui| self.side_panel(ui, &ctx));
        egui::CentralPanel::default().show(ui, |ui| self.video(ui));
        self.overlay_dialog(&ctx);
        self.slide_dialog(&ctx);
        self.dub_dialog(&ctx);
        action
    }

    // ------------------------------------------------------- re-recording

    /// Starts re-recording the narration for the selection: first renders the
    /// edited picture of it to speak over.
    fn open_dub(&mut self) {
        let Some(range) = self.selection else { return };
        // To the hundredth, as the edit file stores it, so the take lines up
        // the same way after the project is opened again.
        let round = |t: f64| (t * 100.0).round() / 100.0;
        let range = Range::new(round(range.start), round(range.end));
        let length = self.project.kept_length(range);
        if length < 0.5 {
            self.message = Some("Select at least half a second that isn't cut to re-record".into());
            return;
        }
        self.pause();
        let script = self
            .words
            .iter()
            .filter(|w| {
                let mid = (w.start + w.end) / 2.0;
                range.start <= mid && mid < range.end && self.project.cut_at(mid).is_none()
            })
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let project = self.snapshot();
        let width = preview_size(project.width, project.height, 960).0;
        let out = project.base_dir().join(".scribecut-cache").join("voiceover-picture.mp4");
        let job = Job::spawn(&self.ctx, "Preparing the video", move |report| {
            std::fs::create_dir_all(out.parent().unwrap())?;
            crate::export::preview_clip(&project, range, width, &out, |p| report("Preparing the video".into(), p))?;
            Ok(out)
        });
        self.dub = Some(Dub { range, length, script, texture: None, stage: DubStage::Preparing(job) });
    }

    /// Moves a re-recording along: picture ready, countdown over, take ended.
    fn update_dub(&mut self, ctx: &egui::Context) {
        let Some(dub) = &mut self.dub else { return };
        let preview = preview_size(self.project.width, self.project.height, 960);
        let stage = std::mem::replace(&mut dub.stage, DubStage::Failed(String::new()));
        let mut saved = None;
        dub.stage = match stage {
            DubStage::Preparing(mut job) => match job.poll() {
                None => DubStage::Preparing(job),
                Some(Ok(clip)) => match Player::new(&clip, preview, ctx.clone()) {
                    Ok(player) => DubStage::Ready(player),
                    Err(e) => DubStage::Failed(format!("Playing the video: {e:#}")),
                },
                Some(Err(e)) => DubStage::Failed(format!("Preparing the video failed: {e:#}")),
            },
            DubStage::Countdown { mut clip, mic, go } => {
                ctx.request_repaint();
                if let Some(e) = mic.error() {
                    DubStage::Failed(e)
                } else if Instant::now() >= go {
                    let offset = mic.position();
                    clip.play();
                    DubStage::Recording { clip, mic, offset }
                } else {
                    DubStage::Countdown { clip, mic, go }
                }
            }
            DubStage::Recording { mut clip, mic, offset } => {
                ctx.request_repaint();
                let _ = clip.poll();
                if let Some(e) = mic.error() {
                    DubStage::Failed(e)
                } else if !clip.playing {
                    // The picture reached its end.
                    Self::save_take(&self.project, dub.range, dub.length, mic, offset, ctx)
                } else {
                    DubStage::Recording { clip, mic, offset }
                }
            }
            DubStage::Saving(mut job) => match job.poll() {
                None => DubStage::Saving(job),
                Some(Ok(take)) => {
                    saved = Some(take);
                    DubStage::Failed(String::new())
                }
                Some(Err(e)) => DubStage::Failed(format!("Saving the take failed: {e:#}")),
            },
            other => other,
        };
        if let Some(take) = saved {
            self.message = Some(format!(
                "Re-recorded {} – {} ({} words)",
                fmt_time(take.start),
                fmt_time(take.end),
                take.words.len()
            ));
            self.dub = None;
            self.edit(|p| p.add_voiceover(take));
            return;
        }
        if let Some(frame) = dub.clip().and_then(|c| c.frame.lock().unwrap().take()) {
            let image = egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match &mut dub.texture {
                Some(t) => t.set(image, egui::TextureOptions::LINEAR),
                None => dub.texture = Some(ctx.load_texture("dub", image, egui::TextureOptions::LINEAR)),
            }
        }
    }

    /// Ends the take: cuts it out of the microphone file and transcribes it.
    fn save_take(p: &Project, range: Range, length: f64, mic: Microphone, offset: f64, ctx: &egui::Context) -> DubStage {
        let recorded = (mic.position() - offset).clamp(0.0, length);
        let raw = mic.stop();
        let out = match crate::voiceover::new_take_path(p) {
            Ok(out) => out,
            Err(e) => return DubStage::Failed(format!("{e:#}")),
        };
        let file = out.strip_prefix(p.base_dir()).map(Path::to_path_buf).unwrap_or_else(|_| out.clone());
        let pieces: Vec<Range> = p.kept_pieces(range).into_iter().map(|(r, _)| r).collect();
        DubStage::Saving(Job::spawn(ctx, "Saving the take", move |report| {
            crate::voiceover::save_take(&raw, offset, recorded, &out)?;
            let _ = std::fs::remove_file(&raw);
            report("Transcribing the take".into(), 0.0);
            let words = transcribe::transcribe(&out, move |s| {
                if let transcribe::Status::Transcribing(f) = s {
                    report("Transcribing the take".into(), f);
                }
            })
            .unwrap_or_else(|e| {
                eprintln!("scribecut: transcribing the take failed: {e:#}");
                Vec::new()
            });
            crate::edit_file::write_transcript(&out, &words)?;
            Ok(Voiceover { start: range.start, end: range.end, file, pieces, stale_length: None, words })
        }))
    }

    fn dub_dialog(&mut self, ctx: &egui::Context) {
        let Some(dub) = &mut self.dub else { return };
        let (mut open, mut start, mut stop) = (true, false, false);
        let replaces: Vec<String> = self
            .project
            .voiceovers
            .iter()
            .filter(|v| v.start < dub.range.end && v.end > dub.range.start)
            .map(|v| format!("{} – {}", fmt_time(v.start), fmt_time(v.end)))
            .collect();
        egui::Window::new("Re-record audio")
            .open(&mut open)
            .resizable(false)
            .default_pos(ctx.content_rect().right_top() + vec2(-460.0, 60.0))
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                ui.label(format!(
                    "{} – {}: {:.1} s after cuts",
                    fmt_time(dub.range.start),
                    fmt_time(dub.range.end),
                    dub.length
                ));
                if !replaces.is_empty() {
                    ui.colored_label(WARNING, format!("Replaces the earlier take at {}", replaces.join(", ")));
                }
                ui.separator();
                match &dub.stage {
                    DubStage::Preparing(job) => job.ui(ui),
                    DubStage::Saving(job) => job.ui(ui),
                    DubStage::Ready(_) => {
                        ui.label("The edited video plays without sound while you speak. Recording stops by itself at the end of the selection.");
                        if ui.button("⏺ Start recording").clicked() {
                            start = true;
                        }
                    }
                    DubStage::Countdown { go, .. } => {
                        let left = go.saturating_duration_since(Instant::now()).as_secs_f64().ceil();
                        ui.heading(format!("Starting in {left:.0}…"));
                    }
                    DubStage::Recording { clip: _, mic, offset } => {
                        let done = (mic.position() - offset).max(0.0);
                        ui.add(
                            egui::ProgressBar::new((done / dub.length) as f32)
                                .text(format!("Recording {} / {}", fmt_time(done), fmt_time(dub.length))),
                        );
                        if ui.button("⏹ Stop early").clicked() {
                            stop = true;
                        }
                    }
                    DubStage::Failed(e) => {
                        ui.colored_label(WARNING, e);
                    }
                }
                if !dub.script.is_empty() {
                    ui.separator();
                    ui.weak("Said there now:");
                    egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| ui.label(RichText::new(&dub.script).size(16.0)));
                }
            });
        if start
            && let DubStage::Ready(clip) = std::mem::replace(&mut dub.stage, DubStage::Failed(String::new()))
        {
            let raw = self.project.base_dir().join(".scribecut-cache").join("voiceover-mic.wav");
            dub.stage = match Microphone::start(&raw) {
                Ok(mic) => DubStage::Countdown { clip, mic, go: Instant::now() + Duration::from_secs_f64(COUNTDOWN) },
                Err(e) => DubStage::Failed(format!("{e:#}")),
            };
        }
        if stop
            && let DubStage::Recording { mic, offset, .. } = std::mem::replace(&mut dub.stage, DubStage::Failed(String::new()))
        {
            dub.stage = Self::save_take(&self.project, dub.range, dub.length, mic, offset, ctx);
        }
        // Closing throws the take away, except while it is being saved.
        if !open && !matches!(dub.stage, DubStage::Saving(_)) {
            self.dub = None;
        }
    }

    /// Keeps the camera player playing in step with the main one.
    fn sync_camera(&mut self) {
        let Some(cam) = &mut self.camera else { return };
        let _ = cam.poll();
        if cam.playing != self.player.playing {
            if self.player.playing { cam.play() } else { cam.pause() }
        }
        if self.player.playing && (cam.position() - self.pos).abs() > 0.15 {
            cam.seek(self.pos);
        }
    }

    /// The preview picture for slide `i`, loading it in the background on first use.
    fn slide_texture(&mut self, i: usize, ctx: &egui::Context) -> Result<Option<egui::TextureHandle>, String> {
        let slide = self.project.slides[i].clone();
        let key: SlideKey = (self.project.resolve(&slide.file), slide.page, slide.clip_start.to_bits());
        if let Some(SlideImage::Loading(job)) = self.slide_images.get_mut(&key)
            && let Some(result) = job.poll()
        {
            let state = match result {
                Ok(img) => SlideImage::Ready(ctx.load_texture("slide", img, egui::TextureOptions::LINEAR)),
                Err(e) => SlideImage::Failed(format!("{e:#}")),
            };
            self.slide_images.insert(key.clone(), state);
        }
        match self.slide_images.get(&key) {
            Some(SlideImage::Ready(tex)) => Ok(Some(tex.clone())),
            Some(SlideImage::Failed(e)) => Err(e.clone()),
            Some(SlideImage::Loading(_)) => Ok(None),
            None => {
                let project = self.snapshot();
                let job = Job::spawn(ctx, "Slide", move |_| load_image(&crate::sources::still(&project, &slide, 720)?));
                self.slide_images.insert(key, SlideImage::Loading(job));
                Ok(None)
            }
        }
    }

    fn poll_jobs(&mut self) {
        if let Some(job) = &mut self.clean_audio_job
            && let Some(result) = job.poll()
        {
            self.clean_audio_job = None;
            match result {
                Ok(Some(audio)) => {
                    if !self.project.voiceovers.is_empty() {
                        // The waveform shows what is heard, takes included.
                        let peaks = audio.clone();
                        self.waveform_job = Some(Job::spawn(&self.ctx, "Waveform", move |_| crate::media::audio_peaks(&peaks)));
                    }
                    self.programme = Some(audio);
                }
                Ok(None) => self.programme = Some(self.project.media.clone()),
                Err(e) => {
                    self.message = Some(format!("Playing the original audio, cleanup failed: {e:#}"));
                    self.programme = Some(self.project.media.clone());
                }
            }
            self.render_sound();
        }
        if let Some(job) = &mut self.sound_job
            && let Some(result) = job.poll()
        {
            self.sound_job = None;
            match result {
                Ok(file) => self.use_sound(&file),
                Err(e) => self.message = Some(format!("Preparing the audio failed: {e:#}")),
            }
        }
        if let Some(job) = &mut self.thumbnail_job
            && let Some(result) = job.poll()
        {
            self.thumbnail_job = None;
            match result {
                Ok((w, h, pictures)) => {
                    self.thumb_size = [w as usize, h as usize];
                    self.thumbnails = pictures;
                }
                Err(e) => self.message = Some(format!("Timeline previews failed: {e:#}")),
            }
        }
        if let Some(job) = &mut self.waveform_job
            && let Some(result) = job.poll()
        {
            self.waveform_job = None;
            match result {
                Ok(peaks) => {
                    self.waveform_floor_db = noise_floor_db(&peaks);
                    self.waveform = peaks;
                }
                Err(e) => self.message = Some(format!("Waveform failed: {e:#}")),
            }
        }
        if let Some(job) = &mut self.transcription
            && let Some(result) = job.poll()
        {
            self.transcription = None;
            match result {
                Ok((words, save_error)) => {
                    self.project.words = words;
                    self.words = self.project.heard_words();
                    if save_error.is_some() {
                        self.message = save_error;
                    }
                }
                Err(e) => self.message = Some(format!("Transcription failed: {e:#}")),
            }
        }
        if let Some(job) = &mut self.export
            && let Some(result) = job.poll()
        {
            self.export = None;
            self.message = Some(match result {
                Ok((out, warnings)) if warnings.is_empty() => format!("Exported to {}", out.display()),
                Ok((out, warnings)) => format!("Exported to {}. {}", out.display(), warnings.join("; ")),
                Err(e) => format!("Export failed: {e:#}"),
            });
        }
    }

    /// During playback, jumps over cut ranges so the preview matches the export.
    fn skip_cuts(&mut self) {
        if !self.player.playing {
            return;
        }
        if let Some(i) = self.project.cut_at(self.pos) {
            let end = self.project.cuts[i].end;
            if end >= self.project.duration - 0.05 {
                self.pause();
            } else {
                self.seek(end);
            }
        }
    }

    fn follow_playhead(&mut self) {
        let (start, len) = self.view;
        let at = self.source_to_view(self.pos);
        if at < start || at > start + len {
            self.view.0 = (at - len * 0.1).clamp(0.0, (self.view_duration() - len).max(0.0));
        }
    }

    fn upload_frame(&mut self, ctx: &egui::Context) {
        let Some(frame) = self.player.frame.lock().unwrap().take() else { return };
        let image = egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
        match &mut self.texture {
            Some(t) => t.set(image, egui::TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture("video", image, egui::TextureOptions::LINEAR)),
        }
    }

    fn upload_camera_frame(&mut self, ctx: &egui::Context) {
        let Some(cam) = &self.camera else { return };
        let Some(camera_size) = self.project.camera_size else { return };
        let cutout = self.project.camera_background.is_some() && self.project.camera_mode_at(self.pos) != CameraMode::Off;
        if cutout && self.live_matte.is_none() {
            let ctx = ctx.clone();
            self.live_matte = Some(crate::cutout::LiveMatte::start(camera_size, move || ctx.request_repaint()));
            self.camera_dirty = true;
        }
        if let Some(frame) = cam.frame.lock().unwrap().take() {
            self.camera_raw = Some(frame);
            self.camera_dirty = true;
            self.camera_submitted = false;
        }
        let mut matte = None;
        if let Some(live) = &self.live_matte {
            if let Some(e) = live.error() {
                self.message = Some(format!("Camera background: {e}"));
                self.project.camera_background = None;
                self.live_matte = None;
                return;
            }
            let (latest, n) = live.latest();
            if n != self.matte_seen {
                self.matte_seen = n;
                self.camera_dirty = true;
            }
            matte = latest;
        }
        if !std::mem::take(&mut self.camera_dirty) {
            return;
        }
        let Some(frame) = &self.camera_raw else { return };
        let (w, h) = (frame.width, frame.height);
        let mut rgba = frame.rgba.clone();
        if cutout {
            if let Some(live) = &self.live_matte
                && !self.camera_submitted
            {
                live.submit(w, h, frame.rgba.clone());
                self.camera_submitted = true;
            }
            if let Some(matte) = matte {
                let picture = match self.project.camera_background.clone() {
                    Some(Background::Image(file)) => self.background_pixels(&file, w, h),
                    _ => None,
                };
                crate::cutout::compose(&mut rgba, w, h, &matte, picture.as_deref());
            }
        }
        let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
        match &mut self.camera_texture {
            Some(t) => t.set(image, egui::TextureOptions::LINEAR),
            None => self.camera_texture = Some(ctx.load_texture("camera", image, egui::TextureOptions::LINEAR)),
        }
    }

    /// The background picture scaled and cropped to fill `w`×`h`, as RGBA.
    fn background_pixels(&mut self, file: &Path, w: usize, h: usize) -> Option<Vec<u8>> {
        let path = self.project.resolve(file);
        if !matches!(&self.background_pixels, Some((p, size, _)) if *p == path && *size == (w, h)) {
            let picture = match image::open(&path) {
                Ok(i) => i.resize_to_fill(w as u32, h as u32, image::imageops::FilterType::Triangle).to_rgba8(),
                Err(e) => {
                    self.message = Some(format!("Camera background {}: {e}", file.display()));
                    return None;
                }
            };
            self.background_pixels = Some((path, (w, h), picture.into_raw()));
        }
        self.background_pixels.as_ref().map(|(_, _, px)| px.clone())
    }

    /// Sets what replaces the room behind the person on camera.
    fn set_background(&mut self, background: Option<Background>) {
        if self.project.camera_background != background {
            self.edit(|p| p.camera_background = background);
        }
    }

    /// B: no background → blurred room → the last picture (if one was chosen) → no background.
    fn cycle_background(&mut self) {
        let next = match (&self.project.camera_background, &self.last_background_image) {
            (None, _) => Some(Background::Blur),
            (Some(Background::Blur), Some(file)) => Some(Background::Image(file.clone())),
            _ => None,
        };
        self.set_background(next);
    }

    /// Picks a picture to show behind the person on camera.
    fn pick_background(&mut self) {
        let dialog = rfd::FileDialog::new()
            .add_filter("Picture", &["png", "jpg", "jpeg"])
            .set_directory(self.project.base_dir());
        let Some(file) = dialog.pick_file() else { return };
        let base = self.project.base_dir();
        let file = file.strip_prefix(&base).map(Path::to_path_buf).unwrap_or(file);
        self.last_background_image = Some(file.clone());
        self.set_background(Some(Background::Image(file)));
    }

    fn frame_step(&self) -> f64 {
        1.0 / self.project.fps.max(1.0)
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() || self.dub.is_some() {
            return;
        }
        if ctx.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, Key::C)) {
            self.center_view();
        }
        if ctx.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, Key::E)) {
            self.toggle_edited_view();
        }
        if self.project.camera_size.is_some() && ctx.input_mut(|inp| inp.consume_key(egui::Modifiers::NONE, Key::B)) {
            self.cycle_background();
        }
        // Consume the keys before widgets run, so e.g. Space doesn't also press a focused button.
        // Shift variants first: consume_key ignores extra Shift when matching.
        let (shift_left, shift_right, space, i, o, del, esc, left, right, undo) = ctx.input_mut(|inp| {
            use egui::Modifiers as M;
            (
                inp.consume_key(M::SHIFT, Key::ArrowLeft),
                inp.consume_key(M::SHIFT, Key::ArrowRight),
                inp.consume_key(M::NONE, Key::Space),
                inp.consume_key(M::NONE, Key::I),
                inp.consume_key(M::NONE, Key::O),
                inp.consume_key(M::NONE, Key::Delete) || inp.consume_key(M::NONE, Key::X),
                inp.consume_key(M::NONE, Key::Escape),
                inp.consume_key(M::NONE, Key::ArrowLeft),
                inp.consume_key(M::NONE, Key::ArrowRight),
                inp.consume_key(M::COMMAND, Key::Z),
            )
        });
        if space {
            self.toggle_play();
        }
        if i {
            self.mark_in();
        }
        if o {
            self.mark_out();
        }
        if del {
            self.cut_selection();
        }
        if esc {
            self.selection = None;
            self.placing = false;
        }
        let frame = self.frame_step();
        for (pressed, delta) in [(left, -frame), (right, frame), (shift_left, -1.0), (shift_right, 1.0)] {
            if pressed {
                self.seek(self.pos + delta);
            }
        }
        if undo {
            self.undo();
        }
        let (home, end, back, pause, forward, prev_word, next_word, prev_point, next_point) = ctx.input_mut(|inp| {
            use egui::Modifiers as M;
            (
                inp.consume_key(M::NONE, Key::Home),
                inp.consume_key(M::NONE, Key::End),
                inp.consume_key(M::NONE, Key::J),
                inp.consume_key(M::NONE, Key::K),
                inp.consume_key(M::NONE, Key::L),
                inp.consume_key(M::COMMAND, Key::ArrowLeft),
                inp.consume_key(M::COMMAND, Key::ArrowRight),
                inp.consume_key(M::NONE, Key::ArrowUp),
                inp.consume_key(M::NONE, Key::ArrowDown),
            )
        });
        if home {
            self.seek(0.0);
        }
        if end {
            self.seek(self.project.duration);
        }
        if pause && self.player.playing {
            self.toggle_play();
        }
        for (pressed, delta) in [(back, -5.0), (forward, 5.0)] {
            if pressed {
                self.seek(self.pos + delta);
            }
        }
        // A little slack, so pressing again moves on rather than staying put.
        let slack = self.frame_step() / 2.0;
        let words: Vec<f64> = self.words.iter().map(|w| w.start).collect();
        let points = self.edit_points();
        for (pressed, times, forward) in
            [(prev_word, &words, false), (next_word, &words, true), (prev_point, &points, false), (next_point, &points, true)]
        {
            if !pressed {
                continue;
            }
            let target = if forward {
                times.iter().copied().filter(|&t| t > self.pos + slack).reduce(f64::min)
            } else {
                times.iter().copied().filter(|&t| t < self.pos - slack).reduce(f64::max)
            };
            if let Some(t) = target {
                self.seek(t);
            }
        }
    }

    /// Where something changes: cut, slide, overlay, camera and re-recording edges and resume points.
    fn edit_points(&self) -> Vec<f64> {
        let p = &self.project;
        let ranges = p
            .cuts
            .iter()
            .map(|c| (c.start, c.end))
            .chain(p.slides.iter().map(|s| (s.start, s.end)))
            .chain(p.overlays.iter().map(|o| (o.start, o.end)))
            .chain(p.camera_ranges.iter().map(|r| (r.start, r.end)))
            .chain(p.voiceovers.iter().map(|v| (v.start, v.end)));
        ranges.flat_map(|(a, b)| [a, b]).chain(p.segment_starts.iter().copied()).collect()
    }

    /// Scrolls the timeline so the playhead is in the middle, keeping the zoom.
    fn center_view(&mut self) {
        let len = self.view.1;
        self.view.0 = (self.source_to_view(self.pos) - len / 2.0).clamp(0.0, (self.view_duration() - len).max(0.0));
    }

    /// Switches between the recording's timeline and the edited video's,
    /// keeping the playhead where it is on screen.
    fn toggle_edited_view(&mut self) {
        let (start, len) = self.view;
        let on_screen = (self.source_to_view(self.pos) - start) / len;
        self.edited_view = !self.edited_view;
        let len = len.min(self.view_duration());
        let start = self.source_to_view(self.pos) - on_screen * len;
        self.view = (start.clamp(0.0, (self.view_duration() - len).max(0.0)), len);
    }

    /// A time on the recording as a time on the timeline shown.
    fn source_to_view(&self, t: f64) -> f64 {
        if !self.edited_view {
            return t;
        }
        self.kept.iter().map(|r| (t.min(r.end) - r.start).max(0.0)).sum()
    }

    /// A time on the timeline shown as a time on the recording.
    fn view_to_source(&self, v: f64) -> f64 {
        if !self.edited_view {
            return v;
        }
        let mut left = v.max(0.0);
        for r in &self.kept {
            if left <= r.len() {
                return r.start + left;
            }
            left -= r.len();
        }
        self.kept.last().map_or(0.0, |r| r.end)
    }

    /// Length of the timeline shown.
    fn view_duration(&self) -> f64 {
        let d = if self.edited_view { self.kept.iter().map(Range::len).sum() } else { self.project.duration };
        d.max(0.1)
    }

    fn mark_in(&mut self) {
        let end = self.selection.map_or(self.project.duration, |s| s.end.max(self.pos));
        self.selection = Some(Range::new(self.pos, end));
    }

    fn mark_out(&mut self) {
        let start = self.selection.map_or(0.0, |s| s.start.min(self.pos));
        self.selection = Some(Range::new(start, self.pos));
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Option<Action> {
        let mut action = None;
        if ui.button("⏴ Home").clicked() {
            action = Some(Action::Home);
        }
        ui.separator();
        let label = if self.player.playing { "Pause" } else { "▶ Play" };
        if ui.button(label).on_hover_text("Space").clicked() {
            self.toggle_play();
        }
        ui.monospace(format!("{} / {}", fmt_time(self.pos), fmt_time(self.project.duration)));
        ui.separator();
        if ui.button("[ In").on_hover_text("Set selection start at playhead (I)").clicked() {
            self.mark_in();
        }
        if ui.button("Out ]").on_hover_text("Set selection end at playhead (O)").clicked() {
            self.mark_out();
        }
        ui.separator();
        if ui
            .add_enabled(self.selection.is_some(), egui::Button::new("✂ Cut selection"))
            .on_hover_text("Delete / X")
            .clicked()
        {
            self.cut_selection();
        }
        if ui.button("+ Add overlay").on_hover_text("Text over the selected time range").clicked() {
            self.new_overlay_draft();
        }
        if ui.button("+ Slide…").on_hover_text("Show an image, PDF/presentation page or video clip instead of the screen for the selected time range").clicked() {
            self.add_slide();
        }
        if ui
            .add_enabled(self.selection.is_some() && self.dub.is_none(), egui::Button::new("Re-record audio…"))
            .on_hover_text("Speak the narration for the selection again, over the edited video")
            .clicked()
        {
            self.open_dub();
        }
        let has_camera = self.project.camera_size.is_some();
        ui.add_enabled_ui(has_camera, |ui| {
            ui.menu_button("Camera", |ui| {
                ui.label("For the selection:");
                for mode in CameraMode::ALL {
                    if ui.add_enabled(self.selection.is_some(), egui::Button::new(mode.label())).clicked()
                        && let Some(sel) = self.selection
                    {
                        self.edit(|p| p.set_camera(sel, mode));
                        ui.close();
                    }
                }
                ui.separator();
                ui.label("Everywhere else:");
                for mode in CameraMode::ALL {
                    if ui.radio(self.project.camera.default == mode, mode.label()).clicked() {
                        self.edit(|p| p.camera.default = mode);
                    }
                }
                ui.separator();
                ui.label("Small window corner:");
                for corner in Corner::ALL {
                    if ui.radio(self.project.camera.corner == corner, corner.name()).clicked() {
                        self.edit(|p| p.camera.corner = corner);
                    }
                }
            })
        })
        .response
        .on_disabled_hover_text("This recording has no camera track");
        let label = match &self.project.camera_background {
            None => "Background".to_string(),
            Some(Background::Blur) => "Background: blur".to_string(),
            Some(Background::Image(f)) => {
                format!("Background: {}", f.file_name().map_or_else(|| f.display().to_string(), |n| n.to_string_lossy().into()))
            }
        };
        ui.add_enabled_ui(has_camera, |ui| {
            ui.menu_button(label, |ui| {
                if ui.radio(self.project.camera_background.is_none(), "Room (as recorded)").clicked() {
                    self.set_background(None);
                    ui.close();
                }
                if ui.radio(self.project.camera_background == Some(Background::Blur), "Blurred room").clicked() {
                    self.set_background(Some(Background::Blur));
                    ui.close();
                }
                if let Some(file) = self.last_background_image.clone() {
                    let chosen = self.project.camera_background == Some(Background::Image(file.clone()));
                    if ui.radio(chosen, format!("Picture: {}", file.display())).clicked() {
                        self.set_background(Some(Background::Image(file)));
                        ui.close();
                    }
                }
                if ui.button("Picture…").clicked() {
                    ui.close();
                    self.pick_background();
                }
            })
            .response
            .on_hover_text("What is behind you on camera (B). The model cutting you out runs on first use; the preview's cut-out is rougher than the export's")
        })
        .response
        .on_disabled_hover_text("This recording has no camera track");
        if ui.add_enabled(!self.undo.is_empty(), egui::Button::new("Undo")).on_hover_text("Ctrl+Z").clicked() {
            self.undo();
        }
        ui.separator();
        match &self.export {
            Some(job) => job.ui(ui),
            None => {
                if ui.button("Export…").clicked() {
                    self.start_export(ctx);
                }
                egui::ComboBox::from_id_salt("captions")
                    .selected_text(self.captions.label())
                    .show_ui(ui, |ui| {
                        for mode in crate::captions::Mode::ALL {
                            ui.selectable_value(&mut self.captions, mode, mode.label());
                        }
                    })
                    .response
                    .on_hover_text(format!(
                        "How the export shows the transcript. Burned in is what Slack shows; corrections go in {}",
                        crate::captions::path_for(&self.project.media)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ));
                if ui
                    .add_enabled(!self.words.is_empty(), egui::Button::new("Export script…"))
                    .on_hover_text("The transcript after cuts, as Markdown, to re-record from")
                    .clicked()
                {
                    self.export_script();
                }
            }
        }
        ui.monospace(format!("→ {}", fmt_time(self.project.output_duration())))
            .on_hover_text("Length after cuts");
        if ui
            .selectable_label(self.edited_view, "Hide cuts")
            .on_hover_text("Show the timeline as the edited video: cut parts shrink to thin red marks (E)")
            .clicked()
        {
            self.toggle_edited_view();
        }
        // Selection info goes last so the buttons above never shift around.
        if let Some(sel) = self.selection {
            ui.separator();
            ui.monospace(format!("sel {} – {} ({:.2}s)", fmt_time(sel.start), fmt_time(sel.end), sel.len()));
            if ui.small_button("×").on_hover_text("Clear selection (Esc)").clicked() {
                self.selection = None;
            }
        }
        if let Some(msg) = &self.message {
            ui.separator();
            ui.label(msg);
            if ui.small_button("×").clicked() {
                self.message = None;
            }
        }
        action
    }

    // ---------------------------------------------------------------- video

    fn video(&mut self, ui: &mut egui::Ui) {
        let avail = ui.available_rect_before_wrap();
        let aspect = self.project.width.max(1) as f32 / self.project.height.max(1) as f32;
        let mut size = vec2(avail.width(), avail.width() / aspect);
        if size.y > avail.height() {
            size = vec2(avail.height() * aspect, avail.height());
        }
        let rect = Rect::from_center_size(avail.center(), size);
        let response = ui.allocate_rect(rect, Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        // While re-recording: the edited picture of the range, and the countdown.
        if let Some(dub) = &self.dub {
            if let Some(tex) = &dub.texture {
                painter.image(tex.id(), rect, uv, Color32::WHITE);
            }
            if let DubStage::Countdown { go, .. } = &dub.stage {
                let left = go.saturating_duration_since(Instant::now()).as_secs_f64().ceil();
                // On a dark disc: the picture behind it is often a white page.
                painter.circle_filled(rect.center(), rect.height() / 6.0, Color32::from_black_alpha(170));
                painter.text(rect.center(), Align2::CENTER_CENTER, format!("{left:.0}"), FontId::proportional(rect.height() / 5.0), Color32::WHITE);
            }
            if let DubStage::Recording { .. } = &dub.stage {
                painter.circle_filled(rect.left_top() + vec2(24.0, 24.0), 10.0, Color32::RED);
            }
            return;
        }
        if let Some(tex) = &self.texture {
            painter.image(tex.id(), rect, uv, Color32::WHITE);
        }

        // Same layering as the export: screen < slide < camera < text.
        if let Some(i) = self.project.slide_at(self.pos) {
            painter.rect_filled(rect, 0.0, Color32::BLACK);
            match self.slide_texture(i, ui.ctx()) {
                Ok(Some(tex)) => {
                    let [w, h] = tex.size();
                    painter.image(tex.id(), fit_rect(rect, w as f32 / h.max(1) as f32), uv, Color32::WHITE);
                }
                Ok(None) => {
                    painter.text(rect.center(), Align2::CENTER_CENTER, "loading slide…", FontId::proportional(16.0), Color32::GRAY);
                }
                Err(e) => {
                    painter.text(rect.center(), Align2::CENTER_CENTER, format!("slide {}: {e}", i + 1), FontId::proportional(14.0), Color32::from_rgb(230, 90, 90));
                }
            }
        }
        if let (Some(tex), Some((cw, ch))) = (&self.camera_texture, self.project.camera_size) {
            let aspect = cw as f32 / ch.max(1) as f32;
            match self.project.camera_mode_at(self.pos) {
                CameraMode::Full => {
                    painter.rect_filled(rect, 0.0, Color32::BLACK);
                    painter.image(tex.id(), fit_rect(rect, aspect), uv, Color32::WHITE);
                }
                CameraMode::Pip => {
                    let c = self.project.camera;
                    let w = rect.width() * c.width;
                    let m = rect.width() * c.margin;
                    let size = vec2(w, w / aspect);
                    let x = if matches!(c.corner, Corner::TopLeft | Corner::BottomLeft) { rect.left() + m } else { rect.right() - m - size.x };
                    let y = if matches!(c.corner, Corner::TopLeft | Corner::TopRight) { rect.top() + m } else { rect.bottom() - m - size.y };
                    painter.image(tex.id(), Rect::from_min_size(pos2(x, y), size), uv, Color32::WHITE);
                }
                CameraMode::Off => {}
            }
        }

        let editing = self.draft.as_ref().and_then(|d| d.index);
        for (i, o) in self.project.overlays.iter().enumerate() {
            if Some(i) != editing && o.start <= self.pos && self.pos < o.end {
                paint_overlay(&painter, rect, o, None);
            }
        }

        if let Some(draft) = &mut self.draft {
            if self.placing {
                if let Some(p) = response.hover_pos() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                    paint_overlay(&painter, rect, &draft.overlay, Some(p));
                }
                let hint = painter.layout_no_wrap(
                    "Click where the text should go  (Esc to cancel)".into(),
                    FontId::proportional(16.0),
                    Color32::YELLOW,
                );
                let at = rect.left_top() + vec2(10.0, 10.0);
                painter.rect_filled(Rect::from_min_size(at, hint.size()).expand(6.0), 4.0, Color32::from_black_alpha(200));
                painter.galley(at, hint, Color32::YELLOW);
                if response.clicked()
                    && let Some(p) = response.interact_pointer_pos()
                {
                    draft.overlay.x = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                    draft.overlay.y = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                    self.placing = false;
                    self.commit_draft();
                }
            } else if draft.index.is_some() || !draft.overlay.text.is_empty() {
                paint_overlay(&painter, rect, &draft.overlay, None);
            }
        } else if response.clicked() {
            self.toggle_play();
        }
    }

    // ------------------------------------------------------------- overlays

    fn commit_draft(&mut self) {
        let Some(draft) = self.draft.take() else { return };
        self.edit(|p| match draft.index {
            Some(i) if i < p.overlays.len() => p.overlays[i] = draft.overlay,
            _ => p.overlays.push(draft.overlay),
        });
    }

    fn overlay_dialog(&mut self, ctx: &egui::Context) {
        // Hidden while placing so the whole video is clickable.
        if self.placing {
            return;
        }
        let Some(draft) = &mut self.draft else { return };
        let mut open = true;
        let mut place = false;
        let mut save = false;
        let mut delete = false;
        let duration = self.project.duration;
        let (selection, pos) = (self.selection, self.pos);
        let title = if draft.index.is_some() { "Edit overlay" } else { "Add overlay" };
        egui::Window::new(title)
            .open(&mut open)
            .resizable(false)
            .default_pos(ctx.content_rect().center() - vec2(160.0, 120.0))
            .show(ctx, |ui| {
                ui.label("Text");
                ui.add(egui::TextEdit::multiline(&mut draft.overlay.text).desired_rows(2).desired_width(300.0));
                egui::Grid::new("overlay_grid").num_columns(2).show(ui, |ui| {
                    let o = &mut draft.overlay;
                    ui.label("From");
                    ui.add(egui::DragValue::new(&mut o.start).speed(0.05).range(0.0..=duration).custom_formatter(|v, _| fmt_time(v)));
                    ui.end_row();
                    ui.label("To");
                    ui.add(egui::DragValue::new(&mut o.end).speed(0.05).range(0.0..=duration).custom_formatter(|v, _| fmt_time(v)));
                    ui.end_row();
                    ui.label("");
                    ui.horizontal(|ui| {
                        if ui.add_enabled(selection.is_some(), egui::Button::new("Use selection")).clicked()
                            && let Some(s) = selection
                        {
                            (o.start, o.end) = (s.start, s.end);
                        }
                        if ui.button("Playhead +3s").clicked() {
                            (o.start, o.end) = (pos, (pos + 3.0).min(duration));
                        }
                    });
                    ui.end_row();
                    ui.label("Size");
                    let mut pct = o.size * 100.0;
                    if ui.add(egui::Slider::new(&mut pct, 2.0..=20.0).suffix("% of height")).changed() {
                        o.size = pct / 100.0;
                    }
                    ui.end_row();
                    ui.label("Colour");
                    ui.color_edit_button_srgb(&mut o.color);
                    ui.end_row();
                    if draft.index.is_some() {
                        ui.label("Position");
                        ui.label(format!("{:.0}%, {:.0}%", o.x * 100.0, o.y * 100.0));
                        ui.end_row();
                    }
                });
                if draft.overlay.end < draft.overlay.start {
                    std::mem::swap(&mut draft.overlay.start, &mut draft.overlay.end);
                }
                ui.separator();
                let has_text = !draft.overlay.text.trim().is_empty();
                ui.horizontal(|ui| {
                    let label = if draft.index.is_some() { "Move on video…" } else { "Place on video…" };
                    if ui.add_enabled(has_text, egui::Button::new(label)).clicked() {
                        place = true;
                    }
                    if draft.index.is_some() {
                        if ui.add_enabled(has_text, egui::Button::new("Save")).clicked() {
                            save = true;
                        }
                        if ui.button("Delete").clicked() {
                            delete = true;
                        }
                    }
                });
            });
        if place {
            self.placing = true;
            let start = self.draft.as_ref().map(|d| d.overlay.start).unwrap_or(0.0);
            if !(self.draft.as_ref().is_some_and(|d| d.overlay.start <= self.pos && self.pos < d.overlay.end)) {
                self.seek(start);
            }
        }
        if save {
            self.commit_draft();
        } else if delete {
            if let Some(i) = self.draft.take().and_then(|d| d.index) {
                self.edit(|p| {
                    p.overlays.remove(i);
                });
            }
        } else if !open {
            self.draft = None;
            self.placing = false;
        }
    }

    /// Picks a file and opens the slide dialog for the selection (or 5 s from the playhead).
    fn add_slide(&mut self) {
        let mut dialog = rfd::FileDialog::new().add_filter("Image, PDF, presentation or video", crate::sources::EXTENSIONS);
        dialog = dialog.set_directory(self.project.base_dir());
        let Some(file) = dialog.pick_file() else { return };
        let base = self.project.base_dir();
        let file = file.strip_prefix(&base).map(Path::to_path_buf).unwrap_or(file);
        let range = self
            .selection
            .unwrap_or_else(|| Range::new(self.pos, (self.pos + 5.0).min(self.project.duration)));
        self.slide_draft = Some(SlideDraft {
            index: None,
            slide: Slide { start: range.start, end: range.end, file, page: 1, clip_start: 0.0 },
        });
    }

    fn edit_slide(&mut self, i: usize) {
        self.slide_draft = Some(SlideDraft { index: Some(i), slide: self.project.slides[i].clone() });
    }

    fn slide_dialog(&mut self, ctx: &egui::Context) {
        let Some(draft) = &mut self.slide_draft else { return };
        let (duration, selection, pos) = (self.project.duration, self.selection, self.pos);
        let kind = crate::sources::kind(&draft.slide.file);
        let (mut open, mut save, mut delete, mut change_file) = (true, false, false, false);
        let title = if draft.index.is_some() { "Edit slide" } else { "Add slide" };
        egui::Window::new(title).open(&mut open).resizable(false).show(ctx, |ui| {
            let s = &mut draft.slide;
            egui::Grid::new("slide_grid").num_columns(2).show(ui, |ui| {
                ui.label("File");
                ui.horizontal(|ui| {
                    ui.monospace(s.file.display().to_string());
                    if ui.small_button("Change…").clicked() {
                        change_file = true;
                    }
                });
                ui.end_row();
                ui.label("From");
                ui.add(egui::DragValue::new(&mut s.start).speed(0.05).range(0.0..=duration).custom_formatter(|v, _| fmt_time(v)));
                ui.end_row();
                ui.label("To");
                ui.add(egui::DragValue::new(&mut s.end).speed(0.05).range(0.0..=duration).custom_formatter(|v, _| fmt_time(v)));
                ui.end_row();
                ui.label("");
                ui.horizontal(|ui| {
                    if ui.add_enabled(selection.is_some(), egui::Button::new("Use selection")).clicked()
                        && let Some(sel) = selection
                    {
                        (s.start, s.end) = (sel.start, sel.end);
                    }
                    if ui.button("Playhead +5s").clicked() {
                        (s.start, s.end) = (pos, (pos + 5.0).min(duration));
                    }
                });
                ui.end_row();
                match kind {
                    Some(crate::sources::Kind::Pdf | crate::sources::Kind::Presentation) => {
                        ui.label("Page");
                        ui.add(egui::DragValue::new(&mut s.page).range(1..=9999));
                        ui.end_row();
                    }
                    Some(crate::sources::Kind::Video) => {
                        ui.label("Start clip at");
                        ui.add(egui::DragValue::new(&mut s.clip_start).speed(0.05).range(0.0..=f64::MAX).custom_formatter(|v, _| fmt_time(v)));
                        ui.end_row();
                    }
                    _ => {}
                }
            });
            if s.end < s.start {
                std::mem::swap(&mut s.start, &mut s.end);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button(if draft.index.is_some() { "Save" } else { "Add" }).clicked() {
                    save = true;
                }
                if draft.index.is_some() && ui.button("Delete").clicked() {
                    delete = true;
                }
            });
        });
        if change_file
            && let Some(file) = rfd::FileDialog::new()
                .add_filter("Image, PDF, presentation or video", crate::sources::EXTENSIONS)
                .set_directory(self.project.base_dir())
                .pick_file()
        {
            let base = self.project.base_dir();
            draft.slide.file = file.strip_prefix(&base).map(Path::to_path_buf).unwrap_or(file);
        }
        if save {
            let draft = self.slide_draft.take().unwrap();
            self.edit(|p| match draft.index {
                Some(i) if i < p.slides.len() => p.slides[i] = draft.slide,
                _ => p.slides.push(draft.slide),
            });
        } else if delete {
            if let Some(i) = self.slide_draft.take().and_then(|d| d.index) {
                self.edit(|p| {
                    p.slides.remove(i);
                });
            }
        } else if !open {
            self.slide_draft = None;
        }
    }

    fn edit_overlay(&mut self, i: usize) {
        self.draft = Some(Draft { index: Some(i), overlay: self.project.overlays[i].clone() });
        self.placing = false;
        let start = self.project.overlays[i].start;
        self.seek(start);
    }

    // ------------------------------------------------------------- timeline

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let (rect, response) = ui.allocate_exact_size(vec2(width, 184.0), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let duration = self.view_duration();

        // Zoom with the wheel around the pointer; pan with shift+wheel / horizontal scroll.
        if response.hovered() {
            let (scroll, pointer) = ui.input(|i| (i.smooth_scroll_delta, i.pointer.hover_pos()));
            let (mut start, mut len) = self.view;
            if scroll.y != 0.0 {
                let anchor = pointer.map_or(start + len / 2.0, |p| start + ((p.x - rect.left()) / rect.width()) as f64 * len);
                let new_len = (len * (-scroll.y as f64 * 0.003).exp()).clamp(1.0, duration);
                start = anchor - (anchor - start) * new_len / len;
                len = new_len;
            }
            if scroll.x != 0.0 {
                start -= scroll.x as f64 / rect.width() as f64 * len;
            }
            self.view = (start.clamp(0.0, (duration - len).max(0.0)), len);
        }

        let ruler = Rect::from_min_size(rect.min, vec2(width, 18.0));
        let track = Rect::from_min_size(pos2(rect.left(), ruler.bottom() + 2.0), vec2(width, 44.0));
        let wave = Rect::from_min_size(pos2(rect.left(), track.bottom() + 2.0), vec2(width, 56.0));
        let visual = Rect::from_min_size(pos2(rect.left(), wave.bottom() + 4.0), vec2(width, 22.0));
        let cam = Rect::from_min_size(pos2(rect.left(), visual.bottom() + 2.0), vec2(width, 8.0));
        let lane = Rect::from_min_size(pos2(rect.left(), cam.bottom() + 2.0), vec2(width, 22.0));
        let visuals = ui.visuals();
        painter.rect_filled(track, 3.0, visuals.extreme_bg_color);
        painter.rect_filled(wave, 3.0, visuals.extreme_bg_color);
        painter.rect_filled(lane, 3.0, visuals.faint_bg_color);
        painter.rect_filled(visual, 3.0, visuals.faint_bg_color);

        // Ruler ticks.
        let (start, len) = self.view;
        let px_per_s = width as f64 / len;
        let step = [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0]
            .into_iter()
            .find(|s| s * px_per_s >= 80.0)
            .unwrap_or(3600.0);
        let mut t = (start / step).floor() * step;
        while t <= start + len {
            let x = rect.left() + ((t - start) / len) as f32 * width;
            painter.line_segment([pos2(x, ruler.top() + 10.0), pos2(x, ruler.bottom())], Stroke::new(1.0, visuals.weak_text_color()));
            painter.text(pos2(x + 3.0, ruler.top()), Align2::LEFT_TOP, fmt_time(t), FontId::monospace(10.0), visuals.weak_text_color());
            t += step;
        }

        // Words as alternating blocks, labelled when zoomed in far enough.
        let shades = [Color32::from_gray(55), Color32::from_gray(75)];
        let word_font = FontId::proportional(11.0);
        let (from, to) = (self.view_to_source(start), self.view_to_source(start + len));
        for (i, w) in self.words.iter().enumerate() {
            if w.end < from || w.start > to {
                continue;
            }
            let r = self.span(track, w.start, w.end).shrink2(vec2(0.5, 8.0));
            painter.rect_filled(r, 2.0, shades[i % 2]);
            if r.width() > 6.0 * w.text.len() as f32 {
                painter.with_clip_rect(r).text(r.center(), Align2::CENTER_CENTER, &w.text, word_font.clone(), Color32::from_gray(210));
            }
        }

        self.paint_waveform(&painter, wave);
        // Re-recorded stretches: the take in use filled, with how many versions there are.
        for (range, takes) in self.project.take_groups() {
            let versions = takes.len() + 1;
            let in_use: Vec<&crate::project::Voiceover> =
                takes.iter().filter(|t| t.0).map(|&(_, i)| &self.project.voiceovers[i]).collect();
            if in_use.is_empty() {
                let r = self.span(wave, range.start, range.end);
                painter.rect_stroke(r, 0.0, Stroke::new(1.0, VOICEOVER), egui::StrokeKind::Inside);
                let label = format!("original sound · {versions} versions, switch in the list");
                painter.with_clip_rect(r).text(r.left_top() + vec2(4.0, 2.0), Align2::LEFT_TOP, label, FontId::proportional(11.0), Color32::WHITE);
            }
            for v in in_use {
                let r = self.span(wave, v.start, v.end);
                painter.rect_filled(r, 0.0, VOICEOVER);
                let stale = self.project.voiceover_problem(v).is_some();
                if stale {
                    painter.rect_stroke(r, 0.0, Stroke::new(2.0, WARNING), egui::StrokeKind::Inside);
                }
                let name = v.file.file_stem().unwrap_or_default().to_string_lossy();
                let label = match (stale, versions) {
                    (true, _) => format!("{name} - needs attention, see the list"),
                    (false, 2) => format!("re-recorded: {name}"),
                    (false, n) => format!("re-recorded: {name} · {n} versions, switch in the list"),
                };
                painter.with_clip_rect(r).text(r.left_top() + vec2(4.0, 2.0), Align2::LEFT_TOP, label, FontId::proportional(11.0), Color32::WHITE);
            }
        }

        // Cuts, selection and resume points span the word track and the waveform.
        let edit_area = track.union(wave);
        for c in &self.project.cuts {
            painter.rect_filled(self.span(edit_area, c.start, c.end), 0.0, CUT);
        }
        if let Some(s) = self.selection {
            painter.rect_filled(self.span(edit_area, s.start, s.end), 0.0, SELECTION);
        }
        for &b in &self.project.segment_starts {
            let x = self.t_to_x(rect, b);
            painter.line_segment([pos2(x, edit_area.top()), pos2(x, edit_area.bottom())], Stroke::new(2.0, SEGMENT));
        }
        for s in &self.project.slides {
            let r = self.span(visual, s.start, s.end).shrink2(vec2(0.0, 2.0));
            painter.rect_filled(r, 3.0, SLIDE_BAR);
            let name = s.file.file_name().unwrap_or_default().to_string_lossy();
            let label = match crate::sources::kind(&s.file) {
                Some(crate::sources::Kind::Pdf | crate::sources::Kind::Presentation) => format!("{name} p{}", s.page),
                _ => name.to_string(),
            };
            painter.with_clip_rect(r).text(r.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(12.0), Color32::WHITE);
        }
        // Camera: effective layout as fill, explicit ranges outlined.
        if self.project.camera_size.is_some() {
            for (mode, color) in [(CameraMode::Full, CAMERA_FULL), (CameraMode::Pip, CAMERA_PIP)] {
                for r in self.project.camera_intervals(mode) {
                    painter.rect_filled(self.span(cam, r.start, r.end), 2.0, color);
                }
            }
            for r in &self.project.camera_ranges {
                painter.rect_stroke(self.span(cam, r.start, r.end), 2.0, Stroke::new(1.0, Color32::WHITE), egui::StrokeKind::Inside);
            }
        }
        for o in &self.project.overlays {
            let r = self.span(lane, o.start, o.end).shrink2(vec2(0.0, 2.0));
            painter.rect_filled(r, 3.0, OVERLAY_BAR);
            painter.with_clip_rect(r).text(
                r.left_center() + vec2(4.0, 0.0),
                Align2::LEFT_CENTER,
                o.text.lines().next().unwrap_or(""),
                FontId::proportional(12.0),
                Color32::WHITE,
            );
        }
        let x = self.t_to_x(rect, self.pos);
        painter.line_segment([pos2(x, ruler.top()), pos2(x, lane.bottom())], Stroke::new(2.0, Color32::WHITE));

        // Interaction: click = seek, drag = select, right-click = remove cut / edit overlay.
        if response.drag_started()
            && let Some(p) = response.interact_pointer_pos()
        {
            self.drag_from = Some(self.x_to_t(rect, p.x));
        }
        if response.dragged()
            && let (Some(from), Some(p)) = (self.drag_from, response.interact_pointer_pos())
        {
            let to = self.x_to_t(rect, p.x);
            self.selection = Some(Range::new(from, to));
            self.seek(to);
        }
        if response.drag_stopped() {
            self.drag_from = None;
            if self.selection.is_some_and(|s| s.len() < 0.02) {
                self.selection = None;
            }
        }
        if response.clicked()
            && let Some(p) = response.interact_pointer_pos()
        {
            let t = self.x_to_t(rect, p.x);
            if let Some(i) = self.overlay_at(lane, p, t) {
                self.edit_overlay(i);
            } else if let Some(i) = self.slide_at_lane(visual, p, t) {
                self.edit_slide(i);
            } else {
                self.seek(t);
            }
        }
        if response.secondary_clicked()
            && let Some(p) = response.interact_pointer_pos()
        {
            let t = self.x_to_t(rect, p.x);
            if let Some(i) = self.overlay_at(lane, p, t) {
                self.edit_overlay(i);
            } else if let Some(i) = self.slide_at_lane(visual, p, t) {
                self.edit_slide(i);
            } else if cam.expand2(vec2(0.0, 2.0)).contains(p)
                && let Some(i) = self.project.camera_ranges.iter().rposition(|r| r.start <= t && t < r.end)
            {
                self.edit(|p| {
                    p.camera_ranges.remove(i);
                });
            } else if let Some(i) = self.project.cut_at(t) {
                self.edit(|p| {
                    p.cuts.remove(i);
                });
            }
        }
        // Hovering: a picture of the recording at the pointer, above the timeline.
        if let Some(p) = response.hover_pos()
            && !ruler.contains(p)
            && !response.dragged()
        {
            self.thumbnail_popup(ui.ctx(), rect, p);
        }
        // Help on the ruler, where it doesn't cover the preview.
        if response.hover_pos().is_some_and(|p| ruler.contains(p)) {
            response.on_hover_text_at_pointer(
            "Click: seek · Drag: select · Wheel: zoom · Shift+wheel: pan · C: centre on the playhead\n\
             ←/→: one frame · Shift+←/→: one second · J/L: 5 seconds · K: pause · Ctrl+←/→: word · ↑/↓: next edit point · Home/End\nRight-click a red cut to restore it · Click a slide (purple) or overlay (green) bar to edit it\nCamera strip: orange = only me, brown = small window; right-click an outlined range to remove it · B: camera background · E: hide cuts",
            );
        }
    }

    /// The recording's picture at the pointer's time, floating above the timeline.
    fn thumbnail_popup(&mut self, ctx: &egui::Context, timeline: Rect, pointer: Pos2) {
        let t = self.x_to_t(timeline, pointer.x);
        if self.thumbnails.is_empty() {
            return;
        }
        let i = ((t / self.thumb_step) as usize).min(self.thumbnails.len() - 1);
        let picture = || egui::ColorImage::from_rgb(self.thumb_size, &self.thumbnails[i]);
        match &mut self.thumb_texture {
            Some((shown, _)) if *shown == i => {}
            Some((shown, tex)) => {
                tex.set(picture(), egui::TextureOptions::LINEAR);
                *shown = i;
            }
            None => {
                let tex = ctx.load_texture("timeline preview", picture(), egui::TextureOptions::LINEAR);
                self.thumb_texture = Some((i, tex));
            }
        }
        let Some((_, tex)) = &self.thumb_texture else { return };
        let size = tex.size_vec2();
        let screen = ctx.content_rect();
        let x = (pointer.x - size.x / 2.0).clamp(screen.left() + 4.0, (screen.right() - size.x - 16.0).max(screen.left()));
        let y = timeline.top() - size.y - 34.0;
        let label = match self.project.cut_at(t) {
            Some(_) => format!("{} (cut)", fmt_time(t)),
            None => fmt_time(t),
        };
        egui::Area::new(egui::Id::new("timeline preview"))
            .fixed_pos(pos2(x, y))
            .order(egui::Order::Tooltip)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.image((tex.id(), size));
                    ui.monospace(label);
                });
            });
    }

    /// Draws the loudness envelope on a dB scale, so pauses between words show
    /// up as clear gaps. One bar per pixel column, using the column's peak.
    fn paint_waveform(&self, painter: &egui::Painter, wave: Rect) {
        if self.waveform.is_empty() {
            let text = if self.waveform_job.is_some() { "loading waveform…" } else { "no audio" };
            painter.text(wave.center(), Align2::CENTER_CENTER, text, FontId::proportional(11.0), Color32::from_gray(110));
            return;
        }
        let rate = crate::media::PEAKS_PER_SEC as f64;
        let mid = wave.center().y;
        let half = wave.height() / 2.0 - 2.0;
        let columns = wave.width().ceil() as usize;
        for c in 0..columns {
            let x = wave.left() + c as f32;
            let (t0, t1) = (self.x_to_t(wave, x), self.x_to_t(wave, x + 1.0));
            let (i0, i1) = ((t0 * rate) as usize, ((t1 * rate).ceil() as usize).max((t0 * rate) as usize + 1));
            let Some(bins) = self.waveform.get(i0.min(self.waveform.len())..i1.min(self.waveform.len())) else { continue };
            let peak = bins.iter().copied().fold(0.0f32, f32::max);
            if peak <= 0.0 {
                continue;
            }
            let floor = self.waveform_floor_db;
            let level = ((20.0 * peak.log10() - floor) / -floor).clamp(0.0, 1.0);
            let h = (level * half).max(0.5);
            painter.line_segment([pos2(x + 0.5, mid - h), pos2(x + 0.5, mid + h)], Stroke::new(1.0, WAVE));
        }
        // Word starts as faint guides, to relate the gaps to the transcript.
        let guide = Stroke::new(1.0, Color32::from_white_alpha(28));
        let (start, len) = self.view;
        let (from, to) = (self.view_to_source(start), self.view_to_source(start + len));
        for w in self.words.iter().filter(|w| w.start >= from && w.start <= to) {
            let x = self.t_to_x(wave, w.start);
            painter.line_segment([pos2(x, wave.top()), pos2(x, wave.bottom())], guide);
        }
    }

    fn slide_at_lane(&self, lane: Rect, p: Pos2, t: f64) -> Option<usize> {
        if !lane.contains(p) {
            return None;
        }
        self.project.slide_at(t)
    }

    fn overlay_at(&self, lane: Rect, p: Pos2, t: f64) -> Option<usize> {
        if !lane.contains(p) {
            return None;
        }
        self.project.overlays.iter().position(|o| o.start <= t && t < o.end)
    }

    fn t_to_x(&self, rect: Rect, t: f64) -> f32 {
        rect.left() + ((self.source_to_view(t) - self.view.0) / self.view.1) as f32 * rect.width()
    }

    fn x_to_t(&self, rect: Rect, x: f32) -> f64 {
        let v = (self.view.0 + ((x - rect.left()) / rect.width()) as f64 * self.view.1).clamp(0.0, self.view_duration());
        self.view_to_source(v).clamp(0.0, self.project.duration)
    }

    fn span(&self, row: Rect, a: f64, b: f64) -> Rect {
        let (xa, xb) = (self.t_to_x(row, a), self.t_to_x(row, b));
        Rect::from_min_max(pos2(xa, row.top()), pos2(xb.max(xa + 1.0), row.bottom())).intersect(row)
    }

    // ----------------------------------------------------------- side panel

    fn side_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Panel::bottom("lists").resizable(true).default_size(200.0).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.lists(ui));
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.heading("Transcript");
            match &self.transcription {
                Some(job) => job.ui(ui),
                None if self.project.has_audio => {
                    if ui.small_button("Re-transcribe").clicked() {
                        self.start_transcription(ctx);
                    }
                }
                None => {
                    ui.weak("(no audio)");
                }
            }
        });
        ui.weak("Click a word to jump there · Shift+click to select a range");
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.transcript(ui));
    }

    fn transcript(&mut self, ui: &mut egui::Ui) {
        let current = word_at(&self.words, self.pos);
        let scroll_to_current = self.player.playing && current != self.last_scrolled_word;
        let shift = ui.input(|i| i.modifiers.shift);
        let mut clicked = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 6.0);
            let mut boundaries = self.project.segment_starts.iter().peekable();
            for (i, w) in self.words.iter().enumerate() {
                if let Some(&&b) = boundaries.peek()
                    && w.start >= b
                {
                    while boundaries.next_if(|&&b| w.start >= b).is_some() {}
                    ui.end_row();
                    ui.label(RichText::new("— resumed —").small().color(SEGMENT));
                    ui.end_row();
                } else if i > 0 && w.start - self.words[i - 1].end > 1.5 {
                    ui.end_row();
                }
                let mut text = RichText::new(&w.text).size(15.0);
                if self.project.cut_at((w.start + w.end) / 2.0).is_some() {
                    text = text.strikethrough().color(ui.visuals().weak_text_color());
                }
                if Some(i) == current {
                    text = text.background_color(CURRENT_WORD).color(Color32::WHITE);
                } else if self.selection.is_some_and(|s| w.start >= s.start - 0.01 && w.end <= s.end + 0.01) {
                    text = text.background_color(SELECTED_WORD);
                }
                let r = ui
                    .add(egui::Label::new(text).sense(Sense::click()).selectable(false))
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if r.clicked() {
                    clicked = Some(i);
                }
                if scroll_to_current && Some(i) == current {
                    r.scroll_to_me(Some(Align::Center));
                }
            }
        });
        if scroll_to_current {
            self.last_scrolled_word = current;
        }
        if self.words.is_empty() && self.transcription.is_none() && self.project.has_audio {
            ui.weak("No speech found.");
        }

        if let Some(i) = clicked {
            let w = &self.words[i];
            match self.anchor_word.filter(|_| shift) {
                Some(a) => {
                    let a = &self.words[a.min(self.words.len() - 1)];
                    self.selection = Some(Range::new(a.start.min(w.start), a.end.max(w.end)));
                }
                None => {
                    self.anchor_word = Some(i);
                    let t = w.start;
                    self.seek(t);
                }
            }
        }
    }

    fn lists(&mut self, ui: &mut egui::Ui) {
        let mut seek = None;
        let mut restore = None;
        let mut edit = None;
        egui::CollapsingHeader::new(format!("Cuts ({})", self.project.cuts.len()))
            .default_open(true)
            .show(ui, |ui| {
                for (i, c) in self.project.cuts.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.link(format!("{} – {}", fmt_time(c.start), fmt_time(c.end))).clicked() {
                            seek = Some(c.start);
                        }
                        ui.weak(format!("{:.1}s", c.len()));
                        if !c.note.is_empty() {
                            ui.weak(&c.note);
                        }
                        if ui.small_button("Restore").clicked() {
                            restore = Some(i);
                        }
                    });
                }
            });
        egui::CollapsingHeader::new(format!("Overlays ({})", self.project.overlays.len()))
            .default_open(true)
            .show(ui, |ui| {
                for (i, o) in self.project.overlays.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.link(format!("{} – {}", fmt_time(o.start), fmt_time(o.end))).clicked() {
                            seek = Some(o.start);
                        }
                        ui.label(o.text.lines().next().unwrap_or(""));
                        if ui.small_button("Edit").clicked() {
                            edit = Some(i);
                        }
                    });
                }
            });
        let mut edit_slide = None;
        egui::CollapsingHeader::new(format!("Slides ({})", self.project.slides.len()))
            .default_open(true)
            .show(ui, |ui| {
                for (i, s) in self.project.slides.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.link(format!("{} – {}", fmt_time(s.start), fmt_time(s.end))).clicked() {
                            seek = Some(s.start);
                        }
                        ui.label(s.file.file_name().unwrap_or_default().to_string_lossy());
                        if ui.small_button("Edit").clicked() {
                            edit_slide = Some(i);
                        }
                    });
                }
            });
        let mut remove_camera = None;
        if self.project.camera_size.is_some() {
            egui::CollapsingHeader::new(format!("Camera ({}, otherwise {})", self.project.camera_ranges.len(), self.project.camera.default.label().to_lowercase()))
                .default_open(true)
                .show(ui, |ui| {
                    for (i, r) in self.project.camera_ranges.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.link(format!("{} – {}", fmt_time(r.start), fmt_time(r.end))).clicked() {
                                seek = Some(r.start);
                            }
                            ui.label(r.mode.label());
                            if ui.small_button("Remove").clicked() {
                                remove_camera = Some(i);
                            }
                        });
                    }
                });
        }
        // Each stretch with re-recordings: the recording's own sound or one of the takes.
        let mut switch = None;
        let groups = self.project.take_groups();
        egui::CollapsingHeader::new(format!("Re-recorded audio ({})", groups.len()))
            .default_open(true)
            .show(ui, |ui| {
                for (range, takes) in &groups {
                    ui.horizontal_wrapped(|ui| {
                        if ui.link(format!("{} – {}", fmt_time(range.start), fmt_time(range.end))).clicked() {
                            seek = Some(range.start);
                        }
                        let original = !takes.iter().any(|&(used, _)| used);
                        if ui.radio(original, "original").on_hover_text("The recording's own sound").clicked() && !original {
                            switch = Some(TakeSwitch::Original(*range));
                        }
                        for &(used, i) in takes {
                            let v = if used { &self.project.voiceovers[i] } else { &self.project.spare_takes[i] };
                            let name = v.file.file_stem().unwrap_or_default().to_string_lossy();
                            let said: Vec<&str> = v.words.iter().take(8).map(|w| w.text.as_str()).collect();
                            let hover = format!("{} – {}: {}…", fmt_time(v.start), fmt_time(v.end), said.join(" "));
                            if ui.radio(used, name).on_hover_text(hover).clicked() && !used {
                                switch = Some(TakeSwitch::Spare(i));
                            }
                            if used && let Some(problem) = self.project.voiceover_problem(v) {
                                ui.colored_label(WARNING, "needs attention").on_hover_text(problem);
                            }
                            if !used
                                && ui
                                    .small_button("×")
                                    .on_hover_text("Drop this take from the list (its file stays in voiceovers/)")
                                    .clicked()
                            {
                                switch = Some(TakeSwitch::Forget(i));
                            }
                        }
                    });
                }
            });
        match switch {
            Some(TakeSwitch::Original(range)) => self.edit(|p| p.use_original_sound(range)),
            Some(TakeSwitch::Spare(i)) => self.edit(|p| p.use_spare_take(i)),
            Some(TakeSwitch::Forget(i)) => self.edit(|p| {
                p.spare_takes.remove(i);
            }),
            None => {}
        }
        if let Some(t) = seek {
            self.seek(t);
        }
        if let Some(i) = edit_slide {
            self.edit_slide(i);
        }
        if let Some(i) = remove_camera {
            self.edit(|p| {
                p.camera_ranges.remove(i);
            });
        }
        if let Some(i) = restore {
            self.edit(|p| {
                p.cuts.remove(i);
            });
        }
        if let Some(i) = edit {
            self.edit_overlay(i);
        }
    }
}

/// Estimates the background noise as the 15th percentile of the peaks, so
/// pauses sit at the bottom of the waveform even in a noisy recording.
fn noise_floor_db(peaks: &[f32]) -> f32 {
    let mut sorted: Vec<f32> = peaks.iter().copied().filter(|p| *p > 0.0).collect();
    if sorted.is_empty() {
        return -50.0;
    }
    sorted.sort_by(f32::total_cmp);
    let noise = sorted[sorted.len() * 15 / 100];
    // Keep at least 12 dB of range so a constantly loud track still shows shape.
    (20.0 * noise.log10() + 3.0).clamp(-60.0, -12.0)
}

/// Creates a project for a media file by probing it.
pub fn new_project(media: &Path, segment_starts: Vec<f64>) -> Result<Project> {
    let info = crate::media::probe(media)?;
    Ok(Project {
        media: std::fs::canonicalize(media)?,
        duration: info.duration,
        width: info.width,
        height: info.height,
        fps: info.fps,
        has_audio: info.has_audio,
        camera_size: info.camera,
        segment_starts,
        ..Default::default()
    })
}

/// Base name for exported files: the project folder's name for scribecut's
/// own recordings (all called "recording.mkv"), else the video's own name.
fn output_stem(media: &Path) -> String {
    let stem = media.file_stem().and_then(|s| s.to_str()).unwrap_or("video");
    let folder = media.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str());
    match folder {
        Some(folder) if stem == "recording" => folder.to_owned(),
        _ => stem.to_owned(),
    }
}

/// Draws an overlay the way ffmpeg's drawtext will: centred on (x, y), sized
/// relative to the frame height, with a drop shadow. `at` overrides the position.
fn paint_overlay(painter: &egui::Painter, frame: Rect, o: &Overlay, at: Option<Pos2>) {
    let center = at.unwrap_or_else(|| pos2(frame.left() + o.x * frame.width(), frame.top() + o.y * frame.height()));
    let family = if painter.fonts(|f| f.families().iter().any(|f| *f == FontFamily::Name(OVERLAY_FONT.into()))) {
        FontFamily::Name(OVERLAY_FONT.into())
    } else {
        FontFamily::Proportional
    };
    let font = FontId::new((o.size * frame.height()).max(4.0), family);
    let [r, g, b] = o.color;
    let shadow = (2.0 * frame.height() / 1080.0).max(1.0);
    painter.text(center + Vec2::splat(shadow), Align2::CENTER_CENTER, &o.text, font.clone(), Color32::from_black_alpha(150));
    painter.text(center, Align2::CENTER_CENTER, &o.text, font, Color32::from_rgb(r, g, b));
}

pub fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let cs = (t * 100.0).round() as u64;
    let (h, m, s, c) = (cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100);
    if h > 0 { format!("{h}:{m:02}:{s:02}.{c:02}") } else { format!("{m:02}:{s:02}.{c:02}") }
}

#[cfg(test)]
mod tests {
    use super::{fmt_time, noise_floor_db, output_stem};
    use std::path::Path;

    #[test]
    fn exports_are_named_after_the_project() {
        assert_eq!(output_stem(Path::new("/v/scribecut/Billing demo/recording.mkv")), "Billing demo");
        assert_eq!(output_stem(Path::new("/v/talk.mkv")), "talk");
    }

    #[test]
    fn noise_floor_tracks_quiet_parts() {
        let mut peaks = vec![0.01; 20];
        peaks.extend([1.0; 80]);
        assert!((noise_floor_db(&peaks) - -37.0).abs() < 0.01);
        assert_eq!(noise_floor_db(&[1.0; 10]), -12.0);
        assert_eq!(noise_floor_db(&[]), -50.0);
    }

    #[test]
    fn formats_time() {
        assert_eq!(fmt_time(0.0), "00:00.00");
        assert_eq!(fmt_time(61.234), "01:01.23");
        assert_eq!(fmt_time(3723.5), "1:02:03.50");
    }
}
