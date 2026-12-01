# scribecut

Screen recorder with transcript-driven editing (Rust, egui, GStreamer, whisper.cpp, ffmpeg).
Runs on Linux (sway / xdg-desktop-portal) and macOS.

## Run

```sh
cargo run --release                       # home screen: record or open
cargo run --release -- video.mkv          # open a video (or its .edit.toml) directly
cargo run --release -- video.mkv --export out.mp4   # render the saved edits without a window
cargo run --release -- video.mkv --script out.md    # write the edited transcript as a script
cargo run --release -- video.mkv --check            # validate video.edit.toml (after editing it by hand)
cargo run --release -- video.mkv --transcribe       # (re)write video.transcript.json/.txt, no window;
                                                    # works on any video, e.g. an export, without an edit file
cargo run --release -- --setup-window-capture       # sway: let scribecut pick what the portal shares
```

On macOS, record through an app bundle instead — see [macOS](#macos) below.

## Installing

Everywhere: `ffmpeg` (with `ffprobe`), GStreamer (for playback), plus `cmake` and a C/C++
compiler to build whisper.cpp. Slides need `pdfinfo` and `pdftoppm` (poppler) for PDFs and
LibreOffice for presentations; without them the other slide kinds still work.

The Whisper model (`small.en`, ~480 MB) is downloaded on first transcription to
`~/.local/share/scribecut/models/` (`~/Library/Application Support/scribecut/models/` on
macOS); set `SCRIBECUT_MODEL=base.en` for a smaller, faster one (or e.g. `small` for
non-English).

On Linux, build with `--features vulkan` (e.g. `cargo run --release --features vulkan`) to
transcribe on the GPU through Vulkan, which also works on integrated Intel and AMD graphics and
leaves the CPU free. It needs the Vulkan headers and the `glslc` shader compiler to build
(`libvulkan-dev` and `glslc` on Debian/Ubuntu) and a Vulkan driver (Mesa) to run;
`SCRIBECUT_GPU=off` makes such a build use the CPU. The words come out the same apart from the
odd word or comma.

### Linux

GStreamer good/ugly plugins (`pipewiresrc`, `x264enc`, `opusenc`, `matroskamux`), a
ScreenCast portal (`xdg-desktop-portal-wlr` on sway), `fc-match` for the overlay font,
`slurp` for region recording, and `dunstctl` to mute notifications while recording.
The camera is read from `/dev/video0` by default.

### macOS

```sh
sudo port install pkgconfig cmake ffmpeg gstreamer1 \
    gstreamer1-gst-plugins-base gstreamer1-gst-plugins-good gstreamer1-gst-libav
# optional, for slides:
sudo port install poppler          # PDF slides
```

(Homebrew equivalents work too: `brew install pkg-config cmake ffmpeg gstreamer poppler`.)
LibreOffice is found in `/Applications` if it is installed; presentation slides need it.

Then build the app bundle and launch it:

```sh
scripts/bundle-macos.sh
open target/scribecut.app
```

**Record through the bundle, not `cargo run`.** macOS grants Screen Recording and
Microphone permission to an *application*; a bare binary inherits whatever the terminal
was granted, which usually means recording a black screen. The first recording raises both
prompts — grant them under *System Settings › Privacy & Security* and restart the app.
Window *titles* also need Screen Recording permission: until it is granted the window list
shows application names only. Editing and exporting an existing video need no permissions,
so `cargo run` is fine for that.

Because the bundle is only ad-hoc signed, its identity changes whenever the binary does,
so macOS may ask for permission again after a rebuild.

The camera is an AVFoundation device, named rather than numbered (its index moves as
devices come and go), so `camera_device` in the settings holds something like
`FaceTime HD Camera`; a partial name or a bare index works too. Two things sway can do and
macOS cannot: enlarging the pointer for the duration of a recording, and muting
notifications — turn on Do Not Disturb yourself before recording.

## Recording

Pick what to record:

- **Full screen** – with one monitor it is simply recorded. With several, scribecut lists
  them (macOS, and sway with scribecut's portal chooser, below) or the system's sharing
  dialog asks (other Linux desktops).
- **Window** – on sway scribecut lists the open windows (browsers first, filterable by
  title, or click one on screen). With sway ≥ 1.12 and scribecut's portal chooser the chosen
  window is recorded on its own: windows on top of it don't show, it can be on another
  workspace, and resizing it keeps the video's size (it is scaled to fit). Chrome and some
  other apps stop drawing windows you can't see, though, so keep the window in view; the
  recording screen warns when no picture arrives. xdg-desktop-portal-wlr 0.8.4 can crash
  while sharing a Chrome window ([#404](https://github.com/emersion/xdg-desktop-portal-wlr/issues/404));
  scribecut then carries on recording the window cut out of the screen. On GNOME and KDE
  the portal's own window picker is used, with the same result. Otherwise — sway 1.11, sway
  without the chooser, and macOS, whose AVFoundation only hands out whole displays —
  scribecut brings the chosen window to the front and records the monitor cropped to it.
  Keep it in place; the recording pauses
  automatically while the window is not visible and resumes when it is. On macOS the
  window's *application* is brought forward, since raising one particular window of another
  app needs Accessibility permission, so put the right window in front yourself first.
- **Region** – drag out a rectangle. On Linux this uses `slurp`; on macOS scribecut dims
  the screen and you drag on it directly (the menu bar stays on top, so start below it).

Without the chooser, the monitor choice is remembered on Linux, so the portal dialog
usually only appears once. dunst notifications are paused while recording and
restored afterwards; macOS has no equivalent, so turn on Do Not Disturb yourself.

Options on the home screen (saved in `~/.config/scribecut/settings.toml`):

- **Record camera** – records the webcam as a second video track of the same file, in sync
  with screen and mic. Whether you appear is decided per part of the video when editing.
  `camera_device` is a V4L2 node on Linux (default `/dev/video0`) and an AVFoundation
  device name on macOS (e.g. `FaceTime HD Camera`; a partial name or a bare index also
  works). If the camera is busy the recording carries on without it and says so.
- **Bigger pointer** (sway) – doubles the mouse pointer size while recording
  (`pointer_scale`) and restores it afterwards. Apps that draw their own pointer may keep
  theirs. macOS only has a global accessibility setting that needs apps restarted, so the
  option is hidden there.

### Portal chooser (sway)

xdg-desktop-portal-wlr asks a chooser command which monitor or window to share; its default
(`slurp`, the crosshair) can only pick monitors. `scribecut --setup-window-capture`, or
"Record windows on their own…" on the home screen, installs a chooser that answers with
what you picked in scribecut and falls back to the usual crosshair for every other app. It
writes `~/.local/share/scribecut/portal-chooser` and
`~/.config/xdg-desktop-portal-wlr/config`, then restarts the portal, which ends any screen
share in progress. An existing portal config is left alone; the command prints the two
lines to add to it instead.

Then Pause / Resume as often as you like → Stop & edit. Each piece is saved to
`~/Videos/scribecut/<timestamp>/` (`~/Movies/scribecut/...` on macOS), joined into
`recording.mkv`, and transcribed in the background. Resume points show as yellow lines on
the timeline.

Recordings are H.264: x264 on Linux, VideoToolbox hardware encoding on macOS. Override
with `SCRIBECUT_ENCODER` (e.g. `libx264`) and `SCRIBECUT_BITRATE` (default `12M`) on macOS.

## Audio

Narration from a built-in microphone comes in quiet, uneven, sitting on
low-frequency rumble and, at arm's length, full of the room's reverb. So the export,
the waveform and the transcription all run it through a voice cleanup chain first:
a high-pass to clear the rumble, denoising (and dereverberation, with DeepFilterNet),
a little EQ, the gain that brings the speech to about -16 LUFS, a gentle downward
expander that quiets the reverb tails between words, a soft compressor, a de-esser,
and a limiter that leaves room for the AAC encoder. The comment at the top of
`src/audio.rs` has the details and the measurements behind them.

**DeepFilterNet** (optional, recommended for a built-in microphone) removes reverb as
well as noise. Install its `deep-filter` tool with

```sh
cargo install --git https://github.com/Rikorose/DeepFilterNet --tag v0.5.6 deep_filter \
    --features tract,bin,default-model,wav-utils
```

It is found on `PATH` or in `~/.cargo/bin`. It is not an ffmpeg filter, so each
recording and re-recorded take goes through it once (a few seconds per minute of
sound), and the result is kept in `.scribecut-cache/` next to it. Without it,
RNNoise does the denoising, and only the expander works on the reverb.

On macOS the microphone is **not** captured by ffmpeg. Its AVFoundation audio input
drops 8 to 22 per cent of its samples even with nothing else running — measured at 4
per cent of one core, writing uncompressed, with no screen capture in the process —
and the demuxer offers nothing to tune. That is what made recordings sound chopped up,
and it took the waveform and the transcript with it, since both are derived from the
audio track. Padding the gaps afterwards only buys the right duration around missing
speech.

So the microphone is recorded through GStreamer's CoreAudio source, which captured
everything in the same test, and muxed with the picture when each piece ends. The
screen device takes a second or two to start delivering while the microphone opens
almost at once, so the extra sound at the front is trimmed: both halves stop together,
which makes the difference in their lengths the right amount to drop.

The recording itself is never processed — cleanup happens on the way out, so the
original is always there to fall back on.

| Setting | Default | What it does |
| --- | --- | --- |
| `SCRIBECUT_AUDIO` | `voice` | `off` for the raw recording, `voice` for the chain above, `strong` to add a second, stationary-hiss denoiser for a very noisy microphone |
| `SCRIBECUT_LOUDNESS` | `-16` | Target programme loudness in LUFS |
| `SCRIBECUT_DEEP_FILTER` | found on `PATH` | Path to the `deep-filter` tool, or `off` to use RNNoise |

**You should not need to tune this per microphone.** The gain is measured first and
applied before the expander and compressor, so they always work on speech at the
target loudness: the same recording fed in 20 dB quieter comes out at the same
loudness, with the same amount of reverb taken out. A close microphone (a headset or
a USB dynamic) goes through the same chain; it has less room in it to begin with, so
the reverb stages simply find less to do. The one judgement call left is how noisy
your room is, which is what `strong` is for.

It helps far more to record at a sensible level in the first place. On a real
recording measured here the microphone was about 19 dB below the usual speech
target, and gain applied afterwards cannot add detail that was never captured —
raise the input level in the system's sound settings and the chain has less to do.

Apart from DeepFilterNet, everything here is plain ffmpeg filtering, so it behaves
the same on Linux and macOS. `deesser` needs ffmpeg 4.3 or newer; an older build
quietly drops that stage instead of failing the export.

## Editing

| Action | How |
| --- | --- |
| Jump to a word | Click it in the transcript |
| Select a range | Shift+click a second word, drag on the timeline, or `I` / `O` at the playhead |
| Fine-tune | `←` `→` one frame, `Shift+←` `Shift+→` one second |
| Move through the video | `J` / `L` five seconds back / on, `K` pause, `Ctrl+←` `Ctrl+→` previous / next word, `↑` `↓` previous / next edit point (cut, slide, overlay, camera or re-recording edge, resume point), `Home` / `End` |
| Preview while hovering | Hover over the timeline: a picture of the recording at that moment floats above it. Hover over the time ruler for the timeline's controls |
| Hide cuts | "Hide cuts" / `E`: the timeline shows the edited video, cut parts shrunk to thin red marks; `E` again for the whole recording |
| Find pauses | The blue waveform under the words shows loudness (scaled to the recording's noise floor), so gaps between words stand out; zoom in to place cut edges in them |
| Cut | `Delete` / `X` / "Cut selection"; right-click a red cut (or "Restore") to undo it |
| Overlay text | "+ Add overlay" (uses the selection as its time range) → text → "Place on video…" → click the spot |
| Edit overlay | Click its green bar on the timeline, or "Edit" in the list |
| Undo | `Ctrl+Z` (`Cmd+Z` on macOS) |
| Zoom / pan timeline | Mouse wheel / Shift+wheel; `C` centres the view on the playhead without changing the zoom |
| Slides | "+ Slide…" → pick an image, PDF, presentation (.pptx/.odp/.key, converted with LibreOffice) or video clip; it replaces the screen recording for the selection. Set the page (or the clip's start) in the dialog; click its purple bar to edit |
| Camera | "Camera" menu → for the selection: Only me / Small window / Hide me; also the layout everywhere else and the small window's corner. Right-click an outlined range on the camera strip to remove it |
| Camera background | "Background" menu: the room as recorded, the room blurred, or a picture; `B` steps through them. The preview cuts you out live (a little behind and rougher than the export) |
| Re-record audio | Select a range → "Re-record audio…". The edited video of the selection (cuts skipped, slides, camera and text shown) plays without sound after a 3-second countdown while you speak; recording stops by itself at the end (or "Stop early"). What is said there now is shown to read from. The take replaces the recording's sound in that range, its words replace the transcript's, and it is saved as `voiceovers/take-N.flac`. A purple band on the waveform marks it. Earlier takes over the same stretch are kept: the "Re-recorded audio" list has a choice per stretch, "original" (the recording's own sound) or any take, and the band names the take in use and how many versions there are. Cuts made inside the range afterwards remove narration and picture together, so you can trim pauses and slips from a take; restoring a cut it was recorded around leaves that part without narration (marked in red) |
| Export | "Export…" → MP4 (H.264/AAC) |
| Script | "Export script…" → Markdown of the transcript after cuts: paragraphs at pauses with their time in the edited video, `---` between recorded pieces, `[On screen: …]` notes for overlays. Handy as a script for re-recording |

Playback skips cuts and shows slides, camera and overlays, so the preview matches the export. The
sound plays straight through with the cuts already removed and the picture follows it, so a cut
never interrupts the sound
(layering: screen < slide < camera < text).

**Camera background.** `background = "blur"` or `background = "office.jpg"` in the edit file's
`[camera]` section replaces the room behind you in the export (the "Background" menu or `B` in the editor). A
portrait-matting model cuts you out of the camera picture, only where the camera is on screen.
That takes a while on the first export, roughly 5 seconds per second of camera shown; the
result is cached in `.scribecut-cache/` and reused until the cuts or camera ranges change. The
blur is made from the room alone, so it leaves no shadow of you behind your outline.

The model is the platform's own: Vision's person segmentation on macOS, and through ONNX Runtime
elsewhere MODNet for the export (about 25 MB) and MediaPipe's selfie segmentation for the
editor's preview (under 1 MB), both downloaded on first use. The selfie model keeps up with
playback but draws a coarser outline, which is why the export doesn't use it. The models draw the
outline a little differently — hair and glasses are where it shows — so the cached matte names
the one that made it and is never reused for another. `SCRIBECUT_CUTOUT_MODEL` runs one model for
both (`modnet`, `modnet-fp16`, `modnet-uint8`, `modnet-quantized`, `modnet-q4`, `selfie`,
`selfie-landscape`), for comparing them.

## Editing with text files (or an agent)

All edit state is plain text next to the video, so you can change it in an editor or have an agent do it:

- `<video>.edit.toml` – cuts (with optional notes), slides, camera layout, overlays and re-recorded
  audio (`[[voiceover]]`, made in the app; its words are in `voiceovers/take-N.transcript.json`). Its header
  explains the format. Times are `"m:ss.s"` strings on the original recording's timeline, so cuts never
  shift other times. scribecut reloads the file within a second when it changes on disk; mistakes are
  reported in the app and the previous state is kept.
- `<video>.transcript.txt` – the words, one phrase per line with its time (`[02:19.36] and we want…`),
  to find where things are said. `<video>.transcript.json` has every word's timing.
- `<video>.captions.txt` – the captions, one phrase per line (`[01:13.45 - 01:19.01] First, in Linux…`).
  `scribecut <video> --captions` writes it from the words heard in the edited video; correct the text
  (misheard names, spelling, punctuation) and leave the times, which say which transcribed words a line
  replaces. Run it again after changing cuts or takes: it adds lines for newly heard words and keeps yours.
  A line that no longer matches what is heard is reported by `--check` and shown as transcribed.
- `scribecut <video> --check` – validates the edit file (times, files, PDF pages) and exits non-zero on
  problems; run it after each change. `--export out.mp4` renders without the UI, with the captions
  burned into the picture (`--captions track` for a subtitle track plus `out.srt` instead, `--captions off`
  for none). The app's export has the same choice next to its Export button. Slack and browsers only
  show burned-in captions; an `.srt` is what YouTube and LinkedIn take.

Example instruction for an agent: *"In recording.transcript.txt find where I say 'battery decline tab';
show slides/deck.pdf page 3 from there for 20 seconds, with me in the small window; then run --check."*

A Claude Code skill for the whole job (cut retakes and pauses, add title and closing slides, stay
under a length limit, export for Slack and check the cuts by re-transcribing the export) is in
[`skills/scribecut-edit/`](skills/scribecut-edit/SKILL.md). To use it from the recordings folder,
link it there: `ln -s ~/projects/scribecut/skills/scribecut-edit ~/Videos/scribecut/.claude/skills/`
(`~/Movies/scribecut` on macOS). Its scripts need nothing but `python3`, including the 3.9 that
macOS ships.

Rendered PDF pages, converted presentations and video poster frames are cached in `.scribecut-cache/`.
Projects from older versions (`<video>.scribecut.json`) are converted on open (the old file is kept as
`.json.bak`).

Overlays are drawn with a bold sans face found via `fc-match`, falling back to a face
shipped with the OS; `SCRIBECUT_FONT=/path/to/font.ttf` picks one explicitly. The same file
is used for the preview and the export so the two match.

## Tests

```sh
cargo test                      # unit tests
cargo test -- --ignored         # tests that touch real media and devices
```

The `--ignored` set does real work: an ffmpeg export, a playbin decode, a whisper
transcription (downloads the model and a sample), and two screen recordings. The recording
ones need Screen Recording permission for whatever runs them — granted to your terminal
when you use `cargo test`, which is separate from the app bundle's own permission.
`audio::tests::deep_filter_keeps_the_timeline` needs DeepFilterNet's `deep-filter`
installed (see [Audio](#audio)); the other audio tests run with or without it.

## Layout

| Module | What it does |
| --- | --- |
| `app` | Top-level screens: home, display/window pickers, recording, editing |
| `capture` | Recording to segment files; `capture/linux.rs` (portal + PipeWire), `capture/macos.rs` (AVFoundation via ffmpeg) |
| `platform` | Listing windows and monitors; `platform/sway.rs`, `platform/macos.rs` (CoreGraphics) |
| `geom` | Screen rectangles, monitors, and the crop maths shared by both platforms |
| `region` | scribecut's own full-screen region picker |
| `editor` | The editing screen |
| `player` | Playback through GStreamer's `playbin` |
| `audio` | The voice cleanup chain and its presets |
| `media` | ffmpeg/ffprobe wrappers, audio peaks, tool lookup |
| `export` | Rendering the edit with ffmpeg |
| `transcribe` | whisper.cpp with word timestamps |
| `project` | The edit model (saved by `edit_file` as `.edit.toml`) |
| `voiceover` | Re-recorded narration: the microphone take and splicing takes into the sound |
| `cutout` | Cutting the person out of the camera picture (Vision on macOS, MODNet via ONNX Runtime elsewhere): mattes for the export, live for the preview |
