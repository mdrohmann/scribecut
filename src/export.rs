//! Renders the edited video with ffmpeg: overlays are drawn on the source
//! timeline, then the kept ranges are trimmed and concatenated.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};

use crate::project::{Background, CameraMode, Corner, Project, Range};
use crate::sources::{self, Input};

/// Single-quotes a filtergraph option value (paths must not contain ":").
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `between(t,a,b)+…` for an overlay's `enable` option.
fn enable(ranges: impl IntoIterator<Item = (f64, f64)>) -> String {
    let parts: Vec<String> = ranges.into_iter().map(|(a, b)| format!("between(t,{a:.3},{b:.3})")).collect();
    if parts.is_empty() { "0".into() } else { parts.join("+") }
}

/// Scales a picture to fit the frame, letterboxed on black.
fn fit(w: u32, h: u32) -> String {
    format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1")
}

/// How far before the first kept second ffmpeg starts reading the recording.
/// More than the recorder's keyframe interval (2 s), so that decoding has
/// reached a keyframe before the first frame that is shown.
const SEEK_MARGIN: f64 = 5.0;

/// Where ffmpeg starts reading the recording (`-ss`), in whole milliseconds as
/// the recording's timestamps are: shortly before the first kept second.
/// Decoding and composing everything before it only delays the first frame,
/// and the progress bar with it, since everything there is cut.
pub fn seek(p: &Project) -> f64 {
    let first = p.kept_ranges().first().map_or(0.0, |r| r.start);
    (((first - SEEK_MARGIN) * 1000.0).floor() / 1000.0).max(0.0)
}

/// Input indices for the camera with its background replaced: the matte from
/// `cutout::matte`, and the background picture unless the camera's own
/// picture is blurred.
#[derive(Clone, Copy, Debug)]
pub struct CutoutInputs {
    pub matte: usize,
    pub image: Option<usize>,
}

/// Builds the `-filter_complex` graph. Input 0 is the recording (camera = its
/// 2nd video stream); input `i + 1` is slide `i`, a video clip if `clips[i]`;
/// after the slides come the voiceover takes, in order. The recording's sound
/// is read from input `sound` (0, or the cleaned-up voice as an extra input).
/// `text_files[i]` holds overlay i's text. `cutout` replaces the room behind
/// the person on camera.
/// `audio_cleanup` is an ffmpeg filter chain applied to the finished
/// programme, after the kept ranges have been joined, so that leveling and
/// loudness see exactly what the viewer will hear rather than each piece
/// separately.
pub fn filter_graph(
    p: &Project,
    clips: &[bool],
    text_files: &[PathBuf],
    font: Option<&Path>,
    audio_cleanup: Option<&str>,
    cutout: Option<CutoutInputs>,
    sound: usize,
) -> String {
    let mut g = String::new();
    let (w, h) = (p.width, p.height);
    // Everything below is composed on the source timeline, then trimmed.
    let mut base = "[0:v:0]".to_string();
    let mut step = 0;
    let mut layer = |g: &mut String, base: &mut String, top: &str, options: String| {
        let _ = write!(g, "{base}{top}overlay=eof_action=pass:{options}[b{step}];");
        *base = format!("[b{step}]");
        step += 1;
    };

    // Slides replace the screen recording.
    for (i, (s, &clip)) in p.slides.iter().zip(clips).enumerate() {
        if clip {
            let _ = write!(g, "[{}:v]{},fps={},setpts=PTS-STARTPTS+{:.3}/TB[s{i}];", i + 1, fit(w, h), p.fps, s.start);
        } else {
            // A still is one picture: scaled once, then repeated at the frame
            // rate for its own range only (plus a frame either side).
            let repeats = ((s.end - s.start) * p.fps).ceil() as u64 + 1;
            let _ = write!(
                g,
                "[{}:v]{},loop=loop={repeats}:size=1,settb=AVTB,setpts={:.3}/TB+N/({}*TB)[s{i}];",
                i + 1,
                fit(w, h),
                s.start,
                p.fps
            );
        }
        layer(&mut g, &mut base, &format!("[s{i}]"), format!("enable='{}'", enable([(s.start, s.end)])));
    }

    // Camera: full frame and/or a small window, on top of slides.
    if let Some((cw, ch)) = p.camera_size {
        let full = p.camera_intervals(CameraMode::Full);
        let pip = p.camera_intervals(CameraMode::Pip);
        let wanted: Vec<&str> = [(!full.is_empty()).then_some("[cf]"), (!pip.is_empty()).then_some("[cp]")]
            .into_iter()
            .flatten()
            .collect();
        if !wanted.is_empty() {
            let mut camera = "[0:v:1]";
            if let Some(c) = cutout {
                // The person, made see-through where the matte is dark, over the background.
                // In RGB throughout: left to itself, ffmpeg picks the formats from the
                // whole graph, so the result would change with an unrelated `-ss`.
                // At the output's frame rate first: a pause leaves a gap in the camera
                // track, and ffmpeg would otherwise compose the frame before the gap
                // once, with that frame's own matte - black where the pause is cut
                // away, which blurs the person along with the room. Resampled, every
                // moment is matted with the matte made for it.
                let _ = write!(
                    g,
                    "[0:v:1]fps={},format=gbrp,split=2[camfg][camroom];[{}:v]scale={cw}:{ch},format=gray",
                    p.fps, c.matte
                );
                match c.image {
                    Some(i) => {
                        let _ = write!(
                            g,
                            "[matte];[camroom]nullsink;[{i}:v]scale={cw}:{ch}:force_original_aspect_ratio=increase,\
                             crop={cw}:{ch},setsar=1[cambg];"
                        );
                    }
                    None => {
                        // The room without the person, blurred: colours weighted by how much of
                        // each pixel is room, blurred, then divided by the blurred weights (blend
                        // divide is top * 255 / bottom). A plain blur smears the person into a
                        // dark halo around them. As in `cutout::compose` for the preview.
                        let r = crate::cutout::blur_radius(cw, ch);
                        let _ = write!(
                            g,
                            ",split=2[matte][mroom];[mroom]negate,format=gbrp,split=2[weight][wblur];\
                             [camroom]format=gbrp[roomrgb];[roomrgb][weight]blend=all_mode=multiply,boxblur={r}:2[roomsum];\
                             [wblur]boxblur={r}:2[weightsum];[roomsum][weightsum]blend=all_mode=divide[cambg];"
                        );
                    }
                }
                let _ = write!(g, "[camfg][matte]alphamerge[camcut];[cambg][camcut]overlay=format=auto[cam];");
                camera = "[cam]";
            }
            let _ = write!(g, "{camera}split={}{};", wanted.len(), wanted.concat());
        }
        if !full.is_empty() {
            let _ = write!(g, "[cf]{}[camfull];", fit(w, h));
            layer(&mut g, &mut base, "[camfull]", format!("enable='{}'", enable(full.iter().map(|r| (r.start, r.end)))));
        }
        if !pip.is_empty() {
            let c = p.camera;
            let pw = ((w as f32 * c.width / 2.0).round() as u32 * 2).max(2);
            let m = (w as f32 * c.margin).round() as u32;
            let x = if matches!(c.corner, Corner::TopLeft | Corner::BottomLeft) { format!("{m}") } else { format!("main_w-overlay_w-{m}") };
            let y = if matches!(c.corner, Corner::TopLeft | Corner::TopRight) { format!("{m}") } else { format!("main_h-overlay_h-{m}") };
            let _ = write!(g, "[cp]scale={pw}:-2,setsar=1[campip];");
            layer(&mut g, &mut base, "[campip]", format!("x={x}:y={y}:enable='{}'", enable(pip.iter().map(|r| (r.start, r.end)))));
        }
    }

    // Text overlays on top of everything.
    let mut chain: Vec<String> = Vec::new();
    for (o, file) in p.overlays.iter().zip(text_files) {
        let font = font.map(|f| format!("fontfile={}:", quote(&f.display().to_string()))).unwrap_or_default();
        let [r, gr, b] = o.color;
        chain.push(format!(
            "drawtext={font}textfile={}:expansion=none:fontsize={}:fontcolor=0x{r:02x}{gr:02x}{b:02x}:\
             shadowcolor=black@0.6:shadowx=2:shadowy=2:\
             x=w*{:.5}-text_w/2:y=h*{:.5}-text_h/2:enable='between(t,{:.3},{:.3})'",
            quote(&file.display().to_string()),
            ((o.size * p.height as f32).round() as u32).max(4),
            o.x,
            o.y,
            o.start,
            o.end,
        ));
    }
    if chain.is_empty() {
        chain.push("null".into());
    }
    let _ = write!(g, "{base}{}[vov];", chain.join(","));

    let kept = p.kept_ranges();
    let n = kept.len();
    let _ = write!(g, "[vov]split={n}{};", (0..n).map(|i| format!("[vs{i}]")).collect::<String>());
    if p.has_audio {
        // Re-recorded narration goes in on the source timeline, so that it is
        // cut along with everything else.
        let recording = format!("[{sound}:a]");
        let audio = match crate::voiceover::splice(p, &recording, 1 + p.slides.len(), "[spliced]") {
            Some(splice) => {
                let _ = write!(g, "{splice};");
                "[spliced]".to_string()
            }
            None => recording,
        };
        let _ = write!(g, "{audio}asplit={n}{};", (0..n).map(|i| format!("[as{i}]")).collect::<String>());
    }
    let frames = piece_frames(&kept, p.fps);
    let fps = p.fps.max(1.0);
    for (i, (r, &n)) in kept.iter().zip(&frames).enumerate() {
        if n == 0 {
            let _ = write!(g, "[vs{i}]nullsink;");
        } else {
            // Exactly `n` frames from the piece's start (one spare frame's time
            // read, then capped), so the picture's length tracks the sound's.
            let _ = write!(
                g,
                "[vs{i}]trim=start={:.4}:end={:.4},setpts=PTS-STARTPTS,trim=end_frame={n}[v{i}];",
                r.start,
                r.start + (n as f64 + 1.0) / fps,
            );
        }
        if p.has_audio {
            let _ = write!(g, "[as{i}]atrim=start={:.4}:end={:.4},asetpts=PTS-STARTPTS[a{i}];", r.start, r.end);
        }
    }
    // Picture and sound are joined separately. A video piece can only end on
    // a whole frame; joined together, `concat` pads the sound of every piece
    // to its picture with silence, which is a dropout in the middle of a
    // word wherever narration runs across a cut.
    let pictures: Vec<String> = (0..n).filter(|&i| frames[i] > 0).map(|i| format!("[v{i}]")).collect();
    let _ = write!(g, "{}concat=n={}:v=1:a=0[outv]", pictures.concat(), pictures.len());
    if p.has_audio {
        let _ = write!(g, ";{}concat=n={n}:v=0:a=1", (0..n).map(|i| format!("[a{i}]")).collect::<String>());
        match audio_cleanup {
            Some(cleanup) => {
                let _ = write!(g, "[acat];[acat]{cleanup}[outa]");
            }
            None => g.push_str("[outa]"),
        }
    }
    g
}

/// How many frames of each kept piece to show. Each piece's picture can only
/// end on a whole frame; rounding every piece on its own adds up over many
/// cuts, so the picture would drift away from the sound (which is cut
/// exactly). Rounding where each piece ends *in the export* instead keeps the
/// picture within half a frame of the sound throughout.
fn piece_frames(kept: &[Range], fps: f64) -> Vec<u64> {
    let fps = fps.max(1.0);
    let mut end = 0.0;
    let mut shown = 0u64;
    kept.iter()
        .map(|r| {
            end += r.len();
            let until = (end * fps).round() as u64;
            let n = until.saturating_sub(shown);
            shown += n;
            n
        })
        .collect()
}

/// Runs the export, calling `progress` with 0..1. Blocks until done. Returns
/// warnings about the captions (corrected lines that no longer match).
pub fn export(p: &Project, out: &Path, captions: crate::captions::Mode, progress: impl FnMut(f32)) -> Result<Vec<String>> {
    render(p, out, None, captions, progress)
}

/// The edited picture of `range` alone (cuts, slides, camera and text as in
/// the export), silent and at most `width` pixels wide: what is shown while
/// the narration for that range is recorded again.
pub fn preview_clip(p: &Project, range: Range, width: u32, out: &Path, progress: impl FnMut(f32)) -> Result<()> {
    let mut clip = Project { has_audio: false, voiceovers: Vec::new(), ..p.clone() };
    clip.add_cut(Range::new(0.0, range.start));
    clip.add_cut(Range::new(range.end, clip.duration));
    render(&clip, out, Some(width), crate::captions::Mode::Off, progress).map(|_| ())
}

/// [`export`], or with `small: Some(width)` a quick, small preview.
fn render(
    p: &Project,
    out: &Path,
    small: Option<u32>,
    captions: crate::captions::Mode,
    mut progress: impl FnMut(f32),
) -> Result<Vec<String>> {
    use crate::captions::Mode;
    if p.kept_ranges().is_empty() {
        bail!("everything is cut - nothing to export");
    }
    // A folder per render: a preview clip can be made while an export runs.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("scribecut-export-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let text_files: Vec<PathBuf> = p
        .overlays
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let f = tmp.join(format!("overlay{i}.txt"));
            std::fs::write(&f, &o.text).map(|_| f)
        })
        .collect::<std::io::Result<_>>()?;
    let font = crate::media::overlay_font();
    let inputs: Vec<Input> = p
        .slides
        .iter()
        .enumerate()
        .map(|(i, s)| sources::export_input(p, s).with_context(|| format!("slide {}", i + 1)))
        .collect::<Result<_>>()?;
    let clips: Vec<bool> = inputs.iter().map(|i| matches!(i, Input::Clip { .. })).collect();
    // Measuring the loudness takes a pass over the whole recording: not for a silent clip.
    let cleanup = if p.has_audio { crate::audio::cleanup(&p.media) } else { None };
    // The matte is made first (minutes, the first time); then the progress
    // bar covers the two halves.
    let mut made_matte = false;
    let matte = match &p.camera_background {
        Some(_) if p.camera_size.is_some() && !p.camera_shown().is_empty() => Some(
            crate::cutout::matte(p, |f| {
                made_matte = true;
                progress(f / 2.0);
            })
            .context("cutting the person out of the camera picture")?,
        ),
        _ => None,
    };
    let background_image = match (&matte, &p.camera_background) {
        (Some(_), Some(Background::Image(file))) => Some(p.resolve(file)),
        _ => None,
    };
    let first_extra = 1 + inputs.len() + if p.has_audio { p.voiceovers.len() } else { 0 };
    let cutout = matte
        .as_ref()
        .map(|_| CutoutInputs { matte: first_extra, image: background_image.as_ref().map(|_| first_extra + 1) });
    // DeepFilterNet's voice, if used, comes in last.
    let voice = cleanup.as_ref().and_then(|c| c.voice.as_ref());
    let sound = match voice {
        Some(_) => first_extra + usize::from(matte.is_some()) + usize::from(background_image.is_some()),
        None => 0,
    };
    let mut graph =
        filter_graph(p, &clips, &text_files, font.as_deref(), cleanup.as_ref().map(|c| c.chain.as_str()), cutout, sound);
    let (cues, warnings) = match captions {
        Mode::Off => Default::default(),
        _ if !p.has_audio => Default::default(),
        _ => crate::captions::cues(p)?,
    };
    let mut video_out = "[outv]";
    let mut subtitles = None;
    if !cues.is_empty() {
        match captions {
            Mode::Burned => {
                let file = tmp.join("captions.ass");
                std::fs::write(&file, crate::captions::ass(&cues, p.width, p.height))?;
                let _ = write!(graph, ";[outv]subtitles=filename={}[capv]", quote(&file.display().to_string()));
                video_out = "[capv]";
            }
            Mode::Track => {
                // Beside the video too: Slack, YouTube and LinkedIn take an uploaded .srt.
                let file = out.with_extension("srt");
                std::fs::write(&file, crate::captions::srt(&cues))?;
                subtitles = Some(file);
            }
            Mode::Off => {}
        }
    }
    let video_out = match small {
        Some(width) => {
            let _ = write!(graph, ";{video_out}scale='min({width},iw)':-2[small]");
            "[small]"
        }
        None => video_out,
    };

    let mut cmd = crate::media::ffmpeg();
    // -nostdin + null stdin: ffmpeg must not touch the terminal, or a
    // backgrounded scribecut gets stopped by SIGTTOU.
    cmd.stdin(Stdio::null())
        .args(["-nostdin", "-y", "-v", "error", "-nostats", "-progress", "pipe:1"]);
    // Read from shortly before the first kept second; `-itsoffset` puts the
    // timestamps back on the recording's timeline, where the graph's times are.
    let seek = format!("{:.3}", seek(p));
    let seek_args: &[&str] = if seek != "0.000" { &["-ss", &seek, "-itsoffset", &seek] } else { &[] };
    cmd.args(seek_args).arg("-i").arg(&p.media);
    for (input, slide) in inputs.iter().zip(&p.slides) {
        match input {
            // One picture; the graph repeats it (`loop`).
            Input::Still(img) => cmd.arg("-i").arg(img),
            Input::Clip { path, start } => cmd
                .args(["-ss", &format!("{start:.3}"), "-t", &format!("{:.3}", slide.end - slide.start), "-i"])
                .arg(path),
        };
    }
    if p.has_audio {
        for v in &p.voiceovers {
            cmd.arg("-i").arg(crate::audio::sound(cleanup.as_ref(), &p.resolve(&v.file)));
        }
    }
    if let Some(matte) = &matte {
        cmd.arg("-i").arg(matte);
    }
    if let Some(image) = &background_image {
        cmd.args(["-loop", "1", "-framerate", &format!("{}", p.fps), "-t", &format!("{:.3}", p.duration), "-i"])
            .arg(image);
    }
    if let Some(voice) = voice {
        cmd.args(seek_args).arg("-i").arg(voice);
    }
    // The subtitles are on the export's timeline already: read from the start.
    let subtitle_input = first_extra
        + usize::from(matte.is_some())
        + usize::from(background_image.is_some())
        + usize::from(voice.is_some());
    if let Some(srt) = &subtitles {
        cmd.arg("-i").arg(srt);
    }
    cmd.args(["-filter_complex", &graph, "-map", video_out]);
    if p.has_audio {
        // Stereo AAC-LC at 48 kHz: what Slack, browsers and phones all play.
        // The microphone track is mono, which some players reject or play on
        // one side only.
        cmd.args(["-map", "[outa]", "-c:a", "aac", "-b:a", "160k", "-ac", "2", "-ar", "48000"]);
    }
    if subtitles.is_some() {
        // MP4's own text track: QuickTime, VLC and phones offer it as subtitles.
        cmd.args(["-map", &format!("{subtitle_input}:s"), "-c:s", "mov_text"]);
    }
    // H.264 High, 4:2:0, constant frame rate, `avc1` tag, index at the front
    // (`+faststart`): the MP4 flavour Slack and browsers play inline.
    let (preset, crf) = if small.is_some() { ("ultrafast", "26") } else { ("veryfast", "20") };
    cmd.args(["-c:v", "libx264", "-preset", preset, "-crf", crf, "-pix_fmt", "yuv420p"])
        .args(["-profile:v", "high", "-fps_mode", "cfr", "-tag:v", "avc1"])
        .args(["-movflags", "+faststart"])
        .arg(out)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("running ffmpeg")?;
    let total = p.output_duration().max(0.001);
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        if let Some(us) = line?.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok()) {
            let f = ((us / 1e6) / total).clamp(0.0, 1.0) as f32;
            progress(if made_matte { 0.5 + f / 2.0 } else { f });
        }
    }
    let output = child.wait_with_output()?;
    let _ = std::fs::remove_dir_all(&tmp);
    if !output.status.success() {
        bail!("ffmpeg export failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    progress(1.0);
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Overlay, Slide};
    use std::process::Command;

    fn project() -> Project {
        Project { media: PathBuf::from("in.mkv"), duration: 20.0, width: 1280, height: 720, fps: 30.0, has_audio: true, ..Default::default() }
    }

    #[test]
    fn graph_without_edits_is_single_piece() {
        let g = filter_graph(&project(), &[], &[], None, None, None, 0);
        assert_eq!(
            g,
            "[0:v:0]null[vov];[vov]split=1[vs0];[0:a]asplit=1[as0];\
             [vs0]trim=start=0.0000:end=20.0333,setpts=PTS-STARTPTS,trim=end_frame=600[v0];\
             [as0]atrim=start=0.0000:end=20.0000,asetpts=PTS-STARTPTS[a0];\
             [v0]concat=n=1:v=1:a=0[outv];[a0]concat=n=1:v=0:a=1[outa]"
        );
    }

    #[test]
    fn graph_with_cut_and_overlay() {
        let mut p = project();
        p.has_audio = false;
        p.add_cut(Range::new(5.0, 8.0));
        p.overlays.push(Overlay { start: 1.0, end: 3.5, text: "hi".into(), x: 0.25, y: 0.75, size: 0.1, color: [255, 0, 16] });
        let g = filter_graph(&p, &[], &[PathBuf::from("/t/o0.txt")], Some(Path::new("/f/a b.ttf")), None, None, 0);
        assert!(g.starts_with("[0:v:0]drawtext=fontfile='/f/a b.ttf':textfile='/t/o0.txt':"));
        assert!(g.contains("fontsize=72:fontcolor=0xff0010:"));
        assert!(g.contains("x=w*0.25000-text_w/2:y=h*0.75000-text_h/2:enable='between(t,1.000,3.500)'[vov]"));
        assert!(g.contains("[vs0]trim=start=0.0000:end=5.0333,setpts=PTS-STARTPTS,trim=end_frame=150[v0]"), "{g}");
        assert!(g.contains("[vs1]trim=start=8.0000:end=20.0333,setpts=PTS-STARTPTS,trim=end_frame=360[v1]"), "{g}");
        assert!(g.ends_with("[v0][v1]concat=n=2:v=1:a=0[outv]"));
        assert!(!g.contains("asplit"));
    }

    #[test]
    fn picture_stays_with_the_sound_over_many_cuts() {
        // 100 pieces of 0.05 s at 30 fps: 1.5 frames each. Rounded one by one
        // that is 200 frames (6.67 s) for 5 s of sound.
        let kept: Vec<Range> = (0..100).map(|i| Range::new(i as f64, i as f64 + 0.05)).collect();
        let frames = piece_frames(&kept, 30.0);
        assert_eq!(frames.iter().sum::<u64>(), 150);
        let mut shown = 0;
        for (i, n) in frames.iter().enumerate() {
            shown += n;
            let sound = (i + 1) as f64 * 0.05;
            assert!((shown as f64 / 30.0 - sound).abs() <= 0.5 / 30.0 + 1e-9, "piece {i}");
        }
        // A piece shorter than a frame can get none.
        assert!(frames.contains(&1) && frames.contains(&2));
        assert_eq!(piece_frames(&[Range::new(0.0, 0.01), Range::new(1.0, 2.0)], 30.0), vec![0, 30]);
    }

    #[test]
    fn graph_with_camera_background() {
        let mut p = project();
        p.camera_size = Some((640, 480));
        p.set_camera(Range::new(2.0, 5.0), CameraMode::Full);
        let blur = filter_graph(&p, &[], &[], None, None, Some(CutoutInputs { matte: 1, image: None }), 0);
        assert!(
            blur.starts_with(
                "[0:v:1]fps=30,format=gbrp,split=2[camfg][camroom];[1:v]scale=640:480,format=gray,split=2[matte][mroom];\
                 [mroom]negate,format=gbrp,split=2[weight][wblur];\
                 [camroom]format=gbrp[roomrgb];[roomrgb][weight]blend=all_mode=multiply,boxblur=20:2[roomsum];\
                 [wblur]boxblur=20:2[weightsum];[roomsum][weightsum]blend=all_mode=divide[cambg];\
                 [camfg][matte]alphamerge[camcut];[cambg][camcut]overlay=format=auto[cam];[cam]split=1[cf];"
            ),
            "{blur}"
        );
        let image = filter_graph(&p, &[], &[], None, None, Some(CutoutInputs { matte: 1, image: Some(2) }), 0);
        assert!(image.contains(
            "[matte];[camroom]nullsink;[2:v]scale=640:480:force_original_aspect_ratio=increase,crop=640:480,setsar=1[cambg];"
        ));
        // Without the camera on screen there is nothing to cut out.
        p.camera_ranges.clear();
        let none = filter_graph(&p, &[], &[], None, None, Some(CutoutInputs { matte: 1, image: None }), 0);
        assert!(!none.contains("matte"), "{none}");
    }

    #[test]
    fn graph_with_slides_and_camera() {
        let mut p = project();
        let slide = |start, end| Slide { start, end, file: "x".into(), page: 1, clip_start: 0.0 };
        p.slides = vec![slide(2.0, 4.0), slide(10.0, 12.0)];
        p.camera_size = Some((640, 480));
        p.set_camera(Range::new(13.0, 14.0), CameraMode::Full);
        p.set_camera(Range::new(15.0, 18.0), CameraMode::Pip);
        let g = filter_graph(&p, &[false, true], &[], None, None, None, 0);
        let fit = "scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2:color=black,setsar=1";
        assert!(g.starts_with(&format!(
            "[1:v]{fit},loop=loop=61:size=1,settb=AVTB,setpts=2.000/TB+N/(30*TB)[s0];[0:v:0][s0]overlay=eof_action=pass:enable='between(t,2.000,4.000)'[b0];\
             [2:v]{fit},fps=30,setpts=PTS-STARTPTS+10.000/TB[s1];[b0][s1]overlay=eof_action=pass:enable='between(t,10.000,12.000)'[b1];\
             [0:v:1]split=2[cf][cp];[cf]{fit}[camfull];[b1][camfull]overlay=eof_action=pass:enable='between(t,13.000,14.000)'[b2];\
             [cp]scale=320:-2,setsar=1[campip];[b2][campip]overlay=eof_action=pass:x=main_w-overlay_w-26:y=main_h-overlay_h-26:enable='between(t,15.000,18.000)'[b3];\
             [b3]null[vov];"
        )), "{g}");
    }

    #[test]
    fn reads_from_shortly_before_the_first_kept_second() {
        let mut p = project();
        assert_eq!(seek(&p), 0.0);
        p.add_cut(Range::new(0.0, 3.0));
        assert_eq!(seek(&p), 0.0, "within the margin of the start");
        p.add_cut(Range::new(0.0, 12.3456));
        assert_eq!(seek(&p), 7.345);
    }

    /// Renders a real clip with ffmpeg. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn exports_real_clip() {
        let dir = std::env::temp_dir().join(format!("scribecut-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ffmpeg = |args: &[&str]| {
            assert!(crate::media::ffmpeg().args(["-nostdin", "-y", "-v", "error"]).args(args).status().unwrap().success())
        };
        let path = |name: &str| dir.join(name).display().to_string();
        // Screen (test pattern) + camera (solid green, 2nd video stream) + audio.
        ffmpeg(&["-f", "lavfi", "-i", "testsrc=size=640x360:rate=30:duration=20", "-f", "lavfi", "-i",
            "color=c=0x00ff00:size=320x240:rate=30:duration=20", "-f", "lavfi", "-i", "sine=frequency=440:duration=20",
            "-map", "0", "-map", "1", "-map", "2", "-c:v", "libx264", "-c:a", "libopus", &path("in.mkv")]);
        ffmpeg(&["-f", "lavfi", "-i", "color=c=0xff0000:size=800x600", "-frames:v", "1", &path("red.png")]);
        ffmpeg(&["-f", "lavfi", "-i", "color=c=0x0000ff:size=320x240:rate=30:duration=5", "-c:v", "libx264", &path("blue.mp4")]);
        // A PDF slide needs LibreOffice to make one and poppler to rasterise
        // it. Both are optional extras, so this covers them where they are
        // installed and skips that one slide where they are not.
        let have = |tool: &str| crate::media::tool(tool).is_absolute();
        let pdf_slides = have("soffice") && have("pdfinfo") && have("pdftoppm");
        if pdf_slides {
            std::fs::write(dir.join("page.txt"), "Slide").unwrap();
            assert!(Command::new(crate::media::tool("soffice"))
                .arg(format!("-env:UserInstallation=file://{}", path("lo-profile")))
                .args(["--headless", "--convert-to", "pdf", "--outdir", &path(""), &path("page.txt")])
                .stdin(Stdio::null())
                .output()
                .unwrap()
                .status
                .success());
        } else {
            eprintln!("skipping the PDF slide: needs LibreOffice and poppler");
        }

        let mut p = crate::editor::new_project(&dir.join("in.mkv"), vec![]).unwrap();
        assert!((p.duration - 20.0).abs() < 0.1);
        assert_eq!(p.camera_size, Some((320, 240)));
        let slide = |start, end, file: &str| Slide { start, end, file: file.into(), page: 1, clip_start: 0.0 };
        p.slides = [
            Some(slide(2.0, 4.0, "red.png")),
            pdf_slides.then(|| slide(6.0, 8.0, "page.pdf")),
            Some(slide(10.0, 12.0, "blue.mp4")),
        ]
        .into_iter()
        .flatten()
        .collect();
        p.set_camera(Range::new(13.0, 14.0), CameraMode::Full);
        p.set_camera(Range::new(15.0, 18.0), CameraMode::Pip);
        p.add_cut(Range::new(18.5, 19.5));
        p.overlays.push(Overlay { start: 0.5, end: 1.5, text: "Hello: it's 100%".into(), x: 0.5, y: 0.5, size: 0.1, color: [255, 255, 0] });
        // A re-recorded range over the last cut, as a take of its kept length.
        ffmpeg(&["-f", "lavfi", "-i", "sine=frequency=1000:duration=2", &path("take.flac")]);
        let pieces = p.kept_pieces(Range::new(17.0, 20.0)).into_iter().map(|(r, _)| r).collect();
        p.add_voiceover(crate::project::Voiceover {
            start: 17.0,
            end: 20.0,
            file: "take.flac".into(),
            pieces,
            stale_length: None,
            words: vec![],
        });
        assert_eq!(p.voiceover_problem(&p.voiceovers[0]), None);
        let small = dir.join("small.mp4");
        preview_clip(&p, Range::new(17.0, 20.0), 320, &small, |_| {}).unwrap();
        let info = crate::media::probe(&small).unwrap();
        assert!((info.duration - 2.0).abs() < 0.15, "preview clip duration {}", info.duration);
        assert_eq!(info.width, 320);
        assert!(!info.has_audio, "the picture to speak over is silent");
        let out = dir.join("out.mp4");
        let mut last = 0.0;
        export(&p, &out, crate::captions::Mode::Off, |f| last = f).unwrap();
        assert_eq!(last, 1.0);
        let info = crate::media::probe(&out).unwrap();
        assert!((info.duration - 19.0).abs() < 0.15, "duration {}", info.duration);
        assert!(info.has_audio);
        // The flavour Slack and browsers play inline.
        let streams = Command::new(crate::media::tool("ffprobe"))
            .args(["-v", "error", "-show_entries", "stream=codec_name,profile,pix_fmt,channels", "-of", "compact"])
            .arg(&out)
            .output()
            .unwrap()
            .stdout;
        let streams = String::from_utf8_lossy(&streams);
        assert!(streams.contains("codec_name=h264|profile=High|pix_fmt=yuv420p"), "{streams}");
        assert!(streams.contains("codec_name=aac|profile=LC") && streams.contains("channels=2"), "{streams}");

        // Average colour of a frame region (fractions of the frame).
        let color = |file: &Path, t: f64, (x0, y0, x1, y1): (f64, f64, f64, f64)| -> [u8; 3] {
            let raw = crate::media::ffmpeg()
                .args(["-nostdin", "-v", "error", "-ss", &t.to_string(), "-i"])
                .arg(file)
                .args(["-frames:v", "1", "-vf", "scale=64:36", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                .output()
                .unwrap()
                .stdout;
            let (mut sum, mut n) = ([0u64; 3], 0u64);
            for y in (y0 * 36.0) as usize..(y1 * 36.0) as usize {
                for x in (x0 * 64.0) as usize..(x1 * 64.0) as usize {
                    for c in 0..3 {
                        sum[c] += raw[(y * 64 + x) * 3 + c] as u64;
                    }
                    n += 1;
                }
            }
            sum.map(|v| (v / n) as u8)
        };
        let close = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) < 40);
        let all = (0.0, 0.0, 1.0, 1.0);
        let middle = (0.4, 0.4, 0.6, 0.6);
        let expect = |t: f64, region, want: [u8; 3], is: bool, what: &str| {
            let got = color(&out, t, region);
            assert_eq!(close(got, want), is, "{what} at {t}s: got {got:?}");
        };
        expect(3.0, middle, [255, 0, 0], true, "red image slide");
        if pdf_slides {
            // A portrait page, letterboxed: white in the middle, black at the sides.
            expect(7.0, (0.45, 0.02, 0.55, 0.1), [255, 255, 255], true, "PDF page");
            expect(7.0, (0.0, 0.0, 0.1, 1.0), [0, 0, 0], true, "PDF letterbox");
        }
        expect(11.0, middle, [0, 0, 255], true, "blue clip slide");
        expect(13.5, middle, [0, 255, 0], true, "camera full frame");
        expect(16.0, (0.82, 0.78, 0.96, 0.95), [0, 255, 0], true, "camera window bottom right");
        expect(16.0, middle, [0, 255, 0], false, "screen around the camera window");
        expect(1.0, all, [255, 0, 0], false, "no slide at the start");
        expect(9.0, middle, [0, 0, 255], false, "clip only during its range");

        // Captions, over the red slide, from corrected text.
        let word = |text: &str, start: f64| crate::project::Word { text: text.into(), start, end: start + 0.5 };
        p.words = vec![word("hello", 2.2), word("um", 2.8), word("wold", 3.3)];
        std::fs::write(crate::captions::path_for(&p.media), "[00:02.20 - 00:03.80] Hello, world.\n").unwrap();
        let bottom = (0.45, 0.9, 0.55, 0.96);
        expect(3.0, bottom, [255, 0, 0], true, "no captions in the first export");
        let burned = dir.join("burned.mp4");
        assert!(export(&p, &burned, crate::captions::Mode::Burned, |_| {}).unwrap().is_empty());
        let got = color(&burned, 3.0, bottom);
        assert!(!close(got, [255, 0, 0]), "caption box at the bottom: got {got:?}");
        assert!(close(color(&burned, 3.0, middle), [255, 0, 0]), "the rest of the slide stays");
        let track = dir.join("track.mp4");
        export(&p, &track, crate::captions::Mode::Track, |_| {}).unwrap();
        let srt = std::fs::read_to_string(dir.join("track.srt")).unwrap();
        assert!(srt.starts_with("1\n00:00:02,200 --> ") && srt.contains("\nHello, world.\n"), "{srt}");
        let streams = Command::new(crate::media::tool("ffprobe"))
            .args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
            .arg(&track)
            .output()
            .unwrap()
            .stdout;
        assert!(String::from_utf8_lossy(&streams).contains("mov_text"), "subtitle track");
        assert!(close(color(&track, 3.0, bottom), [255, 0, 0]), "nothing drawn into the picture");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Times the re-recording preview of a real project: `SCRIBECUT_TEST_EDIT`
    /// = an edit file, `SCRIBECUT_TEST_RANGE` = "from-to" in seconds, or unset
    /// for the whole export. Prints when the first progress arrives and how
    /// long the whole render takes, and leaves the result next to the edit
    /// file as `preview-test.mp4`.
    #[test]
    #[ignore]
    fn times_a_real_preview() {
        let edit = PathBuf::from(std::env::var("SCRIBECUT_TEST_EDIT").expect("SCRIBECUT_TEST_EDIT"));
        let p = Project::load(&edit).unwrap();
        let out = edit.with_file_name("preview-test.mp4");
        let started = std::time::Instant::now();
        let mut updates = Vec::new();
        let progress = |f| updates.push((started.elapsed().as_secs_f32(), f));
        match std::env::var("SCRIBECUT_TEST_RANGE") {
            Ok(range) => {
                let (a, b) = range.split_once('-').expect("from-to");
                preview_clip(&p, Range::new(a.parse().unwrap(), b.parse().unwrap()), 960, &out, progress)
            }
            Err(_) => export(&p, &out, crate::captions::Mode::Off, progress).map(|_| ()),
        }
        .unwrap();
        let first = updates.iter().find(|&&(_, f)| f > 0.0);
        println!("first progress (s, fraction) {first:?}, done after {:?}", started.elapsed());
        println!("updates {updates:.2?}");
    }
}
