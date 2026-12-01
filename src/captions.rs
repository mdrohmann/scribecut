//! Captions: the words the viewer hears, as subtitles in the exported video.
//!
//! The raw words come from the transcripts (the recording's and the
//! re-recorded takes', see [`Project::heard_words`]). Whisper mishears names
//! and leaves out punctuation, so the text can be corrected in
//! `<media>.captions.txt`, one phrase per line:
//!
//! ```text
//! [01:13.45 - 01:19.01] First, in Linux we now rebuild the kernel with the latest patches
//! ```
//!
//! The times say which words a line replaces; only the text is meant to be
//! edited. The corrected words are matched back to the transcript's, so they
//! keep the transcript's timing and cuts still remove the right ones. Words no
//! line covers (a passage kept later, a new take) are shown as transcribed, and
//! a line that no longer matches what is heard is ignored with a warning.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::editor::fmt_time;
use crate::project::{Project, Word};

/// How captions go into the export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Drawn into the picture: what Slack and browsers show.
    #[default]
    Burned,
    /// A subtitle track the viewer can switch on, and a `.srt` file beside the video.
    Track,
    Off,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Burned, Mode::Track, Mode::Off];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Burned => "burned",
            Mode::Track => "track",
            Mode::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Burned => "Captions burned in",
            Mode::Track => "Subtitle track + .srt",
            Mode::Off => "No captions",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == s.trim().to_lowercase())
    }
}

/// Characters per caption line, and lines per caption: the usual limits for
/// subtitles that can be read at speaking pace.
const LINE_CHARS: usize = 42;
const MAX_LINES: usize = 2;
/// A caption stays up at most this long, and a pause this long ends one.
const MAX_SECONDS: f64 = 6.0;
const PAUSE: f64 = 0.8;
/// Shown at least this long (if the next one allows), and this long after the last word.
const MIN_SECONDS: f64 = 1.0;
const LINGER: f64 = 0.5;
/// A sentence this short ("Two changes.") shares its caption with the next.
const MIN_SENTENCE_CHARS: usize = 15;

/// A phrase in the captions file, on the original recording's timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// One caption on the export's timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    /// At most [`MAX_LINES`] lines, joined with `\n`.
    pub text: String,
}

/// Where a recording's corrected captions are kept.
pub fn path_for(media: &Path) -> PathBuf {
    media.with_extension("captions.txt")
}

const HEADER: &str = "\
# scribecut captions: the words heard in the exported video, one phrase per line.
# Correct the text (misheard words, names, spelling, punctuation, capitals; drop
# \"um\"s and false starts) but leave the [from - to] times alone: they say which
# transcribed words the line replaces, on the original recording's timeline.
# Run `scribecut <recording> --captions` again after changing cuts or takes: it adds
# lines for words that are newly heard and keeps these.
";

/// Reads the captions file. Missing is fine (no corrections).
pub fn load(media: &Path) -> Result<Vec<Line>> {
    let path = path_for(media);
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).with_context(|| format!("reading {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn parse(text: &str) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let parsed = (|| {
            let rest = raw.strip_prefix('[')?;
            let (times, text) = rest.split_once(']')?;
            let (from, to) = times.split_once('-')?;
            let start = crate::edit_file::parse_time(from).ok()?;
            let end = crate::edit_file::parse_time(to).ok()?;
            Some(Line { start, end, text: text.trim().to_string() })
        })();
        match parsed {
            Some(line) if line.end >= line.start => lines.push(line),
            _ => bail!("line {}: expected \"[m:ss.ss - m:ss.ss] text\", got \"{raw}\"", n + 1),
        }
    }
    lines.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(lines)
}

fn format(lines: &[Line]) -> String {
    let mut out = String::from(HEADER);
    for l in lines {
        let _ = writeln!(out, "[{} - {}] {}", fmt_time(l.start), fmt_time(l.end), l.text);
    }
    out
}

/// The words heard in the export (cuts removed), on the original timeline.
fn kept_words(p: &Project) -> Vec<Word> {
    let speech = speech_frames(p);
    p.heard_words().into_iter().filter(|w| !cut_out(p, speech.as_deref(), mid(w))).collect()
}

/// Frames of [`FRAME`] seconds in which the recording has speech: within
/// 15 dB of its speech level. `None` if the sound can't be read.
fn speech_frames(p: &Project) -> Option<Vec<bool>> {
    const RATE: usize = 8000;
    if p.cuts.is_empty() {
        return None;
    }
    let out = crate::media::ffmpeg()
        .stdin(std::process::Stdio::null())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(&p.media)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", &RATE.to_string(), "-f", "f32le", "-"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let samples: Vec<f32> = out.stdout.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let n = (RATE as f64 * FRAME) as usize;
    let levels: Vec<f32> =
        samples.chunks_exact(n).map(|f| 10.0 * (f.iter().map(|v| v * v).sum::<f32>() / n as f32 + 1e-12).log10()).collect();
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
    let speech = *sorted.get(sorted.len() * 9 / 10)?;
    Some(levels.into_iter().map(|l| l > speech - 15.0).collect())
}

const FRAME: f64 = 0.05;

/// Whether the word at `t` (its middle) is cut out.
///
/// Whisper's word times can be a few hundred milliseconds off, so a word can
/// seem to fall into a cut that only took out the pause next to it. With the
/// sound at hand, a word in a cut is placed on the speech nearest to it, and
/// is cut out only if that speech is.
fn cut_out(p: &Project, speech: Option<&[bool]>, t: f64) -> bool {
    if p.cut_at(t).is_none() {
        return false;
    }
    let Some(speech) = speech else { return true };
    let at = (t / FRAME) as isize;
    let reach = (1.0 / FRAME) as isize;
    let spoken = |i: isize| usize::try_from(i).ok().and_then(|i| speech.get(i)).copied().unwrap_or(false);
    match (0..=reach).flat_map(|d| [at - d, at + d]).find(|&i| spoken(i)) {
        Some(i) => p.cut_at((i as f64 + 0.5) * FRAME).is_some(),
        // Nothing said nearby: whatever the transcript has there isn't heard.
        None => true,
    }
}

fn mid(w: &Word) -> f64 {
    (w.start + w.end) / 2.0
}

fn covered(lines: &[Line], t: f64) -> bool {
    lines.iter().any(|l| l.start - 0.01 <= t && t <= l.end + 0.01)
}

/// Writes the captions file for correcting: the existing lines, plus a line
/// per phrase of heard words no line covers yet. Returns how many lines were
/// added.
pub fn write_file(p: &Project) -> Result<usize> {
    let mut lines = load(&p.media)?;
    let new = phrases(&kept_words(p).into_iter().filter(|w| !covered(&lines, mid(w))).collect::<Vec<_>>());
    let added = new.len();
    lines.extend(new);
    lines.sort_by(|a, b| a.start.total_cmp(&b.start));
    crate::edit_file::write_atomic(&path_for(&p.media), format(&lines).as_bytes())?;
    Ok(added)
}

/// Words grouped into lines: a new line after a sentence ends, at a pause, or
/// every 15 words.
fn phrases(words: &[Word]) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    let mut count = 0;
    for (i, w) in words.iter().enumerate() {
        let new_line = match i.checked_sub(1).map(|j| &words[j]) {
            None => true,
            Some(prev) => w.start - prev.end > 1.0 || count >= 15 || (count >= 6 && ends_sentence(&prev.text)),
        };
        if new_line {
            lines.push(Line { start: w.start, end: w.end, text: w.text.trim().to_string() });
            count = 0;
        } else {
            let l = lines.last_mut().unwrap();
            l.end = w.end;
            l.text.push(' ');
            l.text.push_str(w.text.trim());
        }
        count += 1;
    }
    lines
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['"', '\'', ')']).ends_with(['.', '?', '!'])
}

/// For matching: lower case, letters and digits only.
fn norm(token: &str) -> String {
    token.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Times the corrected tokens of a line from the transcribed `words` it
/// replaces: a token that matches a word (longest common subsequence, by
/// [`norm`]) takes its time; the others are spread over the gap between
/// matched neighbours. `None` if too little matches: the line is stale.
fn align(text: &str, words: &[Word], start: f64, end: f64) -> Option<Vec<Word>> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        // Emptied on purpose: nothing shown here.
        return Some(Vec::new());
    }
    let (a, b): (Vec<String>, Vec<String>) =
        (tokens.iter().map(|t| norm(t)).collect(), words.iter().map(|w| norm(&w.text)).collect());
    let (n, m) = (a.len(), b.len());
    let mut lcs = vec![vec![0u16; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if !a[i].is_empty() && a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let matched = lcs[0][0] as usize;
    // Corrections change a word here and there; a retake changes most of them.
    if m > 0 && matched * 3 < m.min(n) {
        return None;
    }
    let mut times: Vec<Option<(f64, f64)>> = vec![None; n];
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if !a[i].is_empty() && a[i] == b[j] {
            times[i] = Some((words[j].start, words[j].end));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    // Unmatched runs share the time between their matched neighbours.
    let mut out = Vec::with_capacity(n);
    let mut k = 0;
    while k < n {
        if let Some((s, e)) = times[k] {
            out.push(Word { text: tokens[k].to_string(), start: s, end: e });
            k += 1;
            continue;
        }
        let run_end = (k..n).find(|&r| times[r].is_some()).unwrap_or(n);
        let from = out.last().map_or(start, |w: &Word| w.end);
        let to = times.get(run_end).copied().flatten().map_or(end, |(s, _)| s).max(from);
        let step = (to - from) / (run_end - k) as f64;
        for (r, token) in tokens[k..run_end].iter().enumerate() {
            let s = from + step * r as f64;
            out.push(Word { text: token.to_string(), start: s, end: s + step });
        }
        k = run_end;
    }
    Some(out)
}

/// The words to caption, on the original timeline and cuts removed: the
/// corrected lines where they still match, the transcript elsewhere. Also the
/// lines that were ignored, as warnings.
pub fn words(p: &Project, lines: &[Line]) -> (Vec<Word>, Vec<String>) {
    let heard = p.heard_words();
    let mut out: Vec<Word> = Vec::new();
    let mut warnings = Vec::new();
    let mut used: Vec<&Line> = Vec::new();
    for line in lines {
        let inside: Vec<Word> =
            heard.iter().filter(|w| line.start - 0.01 <= mid(w) && mid(w) <= line.end + 0.01).cloned().collect();
        match align(&line.text, &inside, line.start, line.end) {
            Some(words) => {
                out.extend(words);
                used.push(line);
            }
            None => warnings.push(format!(
                "captions [{} - {}]: \"{}\" no longer matches what is heard there; showing the transcript instead",
                fmt_time(line.start),
                fmt_time(line.end),
                line.text
            )),
        }
    }
    out.extend(heard.into_iter().filter(|w| !used.iter().any(|l| l.start - 0.01 <= mid(w) && mid(w) <= l.end + 0.01)));
    let speech = speech_frames(p);
    out.retain(|w| !cut_out(p, speech.as_deref(), mid(w)));
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    (out, warnings)
}

/// The captions for the export, on its timeline, and any warnings.
pub fn cues(p: &Project) -> Result<(Vec<Cue>, Vec<String>)> {
    let lines = load(&p.media)?;
    let (words, warnings) = words(p, &lines);
    let words: Vec<Word> = words
        .into_iter()
        .map(|w| Word { start: p.output_time(w.start), end: p.output_time(w.end).max(p.output_time(w.start)), text: w.text })
        .collect();
    Ok((group(&words), warnings))
}

/// Words (on the export's timeline) into captions: a sentence each, split at
/// pauses, a sentence too long for one caption split into even parts (at a
/// comma where there is one), a very short one sharing with the next.
fn group(words: &[Word]) -> Vec<Cue> {
    let chars = |g: &[&Word]| g.iter().map(|w| w.text.chars().count() + 1).sum::<usize>().saturating_sub(1);
    let fits = |g: &[&Word]| chars(g) <= LINE_CHARS * MAX_LINES && g[g.len() - 1].end - g[0].start <= MAX_SECONDS;
    let mut runs: Vec<Vec<&Word>> = Vec::new();
    for w in words {
        match runs.last_mut() {
            Some(run) if !ends_sentence(&run[run.len() - 1].text) && w.start - run[run.len() - 1].end <= PAUSE => run.push(w),
            _ => runs.push(vec![w]),
        }
    }
    let mut merged: Vec<Vec<&Word>> = Vec::new();
    for run in runs {
        match merged.last_mut() {
            Some(prev)
                if chars(prev) < MIN_SENTENCE_CHARS
                    && run[0].start - prev[prev.len() - 1].end <= PAUSE
                    && fits(&[prev.as_slice(), run.as_slice()].concat()) =>
            {
                prev.extend(run)
            }
            _ => merged.push(run),
        }
    }
    let mut groups: Vec<Vec<&Word>> = Vec::new();
    let mut todo: Vec<Vec<&Word>> = merged.into_iter().rev().collect();
    while let Some(g) = todo.pop() {
        if g.len() < 2 || fits(&g) {
            groups.push(g);
            continue;
        }
        // Halve it where the two sides are most alike, a comma counting for a lot.
        let total = chars(&g) as i64;
        let split = (1..g.len())
            .min_by_key(|&i| {
                let left = chars(&g[..i]) as i64;
                let comma = g[i - 1].text.ends_with([',', ';', ':']);
                (2 * left - total).abs() - if comma { 30 } else { 0 }
            })
            .unwrap();
        todo.push(g[split..].to_vec());
        todo.push(g[..split].to_vec());
    }
    let mut cues: Vec<Cue> = Vec::with_capacity(groups.len());
    for (i, g) in groups.iter().enumerate() {
        let start = g[0].start;
        let next = groups.get(i + 1).map_or(f64::INFINITY, |n| n[0].start);
        let end = (g[g.len() - 1].end + LINGER).max(start + MIN_SECONDS).min(next).max(start + 0.05);
        let text = g.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
        cues.push(Cue { start, end, text: wrap(&text) });
    }
    cues
}

/// Breaks a caption over two lines at the space nearest the middle, if it is
/// longer than a line.
fn wrap(text: &str) -> String {
    if text.chars().count() <= LINE_CHARS {
        return text.to_string();
    }
    let middle = text.len() / 2;
    let best = text.match_indices(' ').map(|(i, _)| i).min_by_key(|&i| i.abs_diff(middle));
    match best {
        Some(i) => format!("{}\n{}", &text[..i], &text[i + 1..]),
        None => text.to_string(),
    }
}

/// SubRip, for a subtitle track or to upload next to the video.
pub fn srt(cues: &[Cue]) -> String {
    let stamp = |t: f64| {
        let ms = (t.max(0.0) * 1000.0).round() as u64;
        format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
    };
    let mut out = String::new();
    for (i, c) in cues.iter().enumerate() {
        let _ = write!(out, "{}\n{} --> {}\n{}\n\n", i + 1, stamp(c.start), stamp(c.end), c.text);
    }
    out
}

/// Advanced SubStation, for burning in with libass: white text on a
/// translucent box at the bottom centre, sized to the picture.
pub fn ass(cues: &[Cue], width: u32, height: u32) -> String {
    let h = height as f64;
    let stamp = |t: f64| {
        let cs = (t.max(0.0) * 100.0).round() as u64;
        format!("{}:{:02}:{:02}.{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
    };
    let mut out = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {width}\nPlayResY: {height}\nWrapStyle: 2\nScaledBorderAndShadow: yes\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, \
         ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Sans,{},&H00FFFFFF,&H00FFFFFF,&H50000000,&H00000000,0,0,0,0,100,100,0,0,3,{},0,2,{},{},{},1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        (h * 0.05).round(),
        (h * 0.008).round().max(1.0),
        (width as f64 * 0.05).round(),
        (width as f64 * 0.05).round(),
        (h * 0.05).round(),
    );
    for c in cues {
        // `{` starts an override block in ASS and `\` an escape; a newline is `\N`.
        let text = c.text.replace('\\', "/").replace('{', "(").replace('}', ")").replace('\n', "\\N");
        let _ = writeln!(out, "Dialogue: 0,{},{},Default,,0,0,0,,{text}", stamp(c.start), stamp(c.end));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Range;

    fn words(spec: &[(&str, f64)]) -> Vec<Word> {
        spec.iter().map(|&(t, s)| Word { text: t.into(), start: s, end: s + 0.3 }).collect()
    }

    fn project(w: Vec<Word>) -> Project {
        Project { media: PathBuf::from("/nonexistent/rec.mkv"), duration: 60.0, words: w, ..Default::default() }
    }

    #[test]
    fn corrections_keep_the_transcript_timing() {
        let heard = words(&[("the", 1.0), ("colonel", 1.4), ("um", 1.8), ("in", 2.2), ("linnux", 2.6)]);
        let got = align("The kernel in Linux.", &heard, 1.0, 2.9).unwrap();
        let text: Vec<&str> = got.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(text, ["The", "kernel", "in", "Linux."]);
        // "The" and "in" match; "kernel" fills the gap between them, "Linux." runs to the line's end.
        assert_eq!((got[0].start, got[2].start), (1.0, 2.2));
        assert!(got[1].start >= got[0].end && got[1].end <= got[2].start, "{got:?}");
        assert!(got[3].start >= got[2].end && got[3].end <= 2.9 + 1e-9, "{got:?}");
    }

    #[test]
    fn a_line_that_no_longer_matches_is_ignored() {
        let heard = words(&[("completely", 1.0), ("different", 1.4), ("words", 1.8), ("now", 2.2)]);
        assert_eq!(align("The kernel in Linux", &heard, 1.0, 2.5), None);
        assert_eq!(align("", &heard, 1.0, 2.5), Some(Vec::new()), "emptied on purpose");
    }

    #[test]
    fn cuts_remove_corrected_words_and_uncovered_words_stay() {
        let mut p = project(words(&[("so", 1.0), ("the", 1.4), ("the", 1.8), ("kernel", 2.2), ("runs", 5.0)]));
        // A doubled word cut out of the middle of the corrected line.
        p.add_cut(Range::new(1.35, 1.75));
        let lines = parse("[00:01.00 - 00:02.50] So the the kernel").unwrap();
        let (got, warnings) = super::words(&p, &lines);
        let text: Vec<&str> = got.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(text, ["So", "the", "kernel", "runs"]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn words_in_a_cut_go_with_the_speech_nearest_them() {
        let mut p = project(Vec::new());
        p.add_cut(Range::new(1.0, 2.0));
        p.add_cut(Range::new(3.0, 4.0));
        // Speech at 0.5-0.95 and 2.05-2.5 around a silent cut, and 3.2-3.8 inside the second.
        let speech: Vec<bool> = (0..100)
            .map(|i| {
                let t = (i as f64 + 0.5) * FRAME;
                (0.5..0.95).contains(&t) || (2.05..2.5).contains(&t) || (3.2..3.8).contains(&t)
            })
            .collect();
        assert!(!cut_out(&p, Some(&speech), 1.3), "only the pause was cut: the word belongs before it");
        assert!(!cut_out(&p, Some(&speech), 1.9), "or after it");
        assert!(cut_out(&p, Some(&speech), 3.5), "speech cut out");
        assert!(cut_out(&p, Some(&speech), 3.05), "nearest speech is inside the cut");
        assert!(!cut_out(&p, Some(&speech), 5.5), "not in a cut");
        assert!(cut_out(&p, None, 1.3), "without the sound, the transcript's times decide");
    }

    #[test]
    fn stale_lines_warn_and_fall_back() {
        let p = project(words(&[("new", 1.0), ("take", 1.4), ("entirely", 1.8)]));
        let lines = parse("[00:01.00 - 00:02.50] The old text that was said before").unwrap();
        let (got, warnings) = super::words(&p, &lines);
        assert_eq!(got.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["new", "take", "entirely"]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn file_round_trip_and_errors() {
        let lines = vec![Line { start: 73.45, end: 79.01, text: "First, in Linux.".into() }];
        let text = format(&lines);
        assert!(text.contains("[01:13.45 - 01:19.01] First, in Linux.\n"), "{text}");
        assert_eq!(parse(&text).unwrap(), lines);
        let err = parse("# comment\nno times here").unwrap_err().to_string();
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn phrases_break_at_sentences_and_pauses() {
        let w = words(&[
            ("One", 0.0), ("two", 0.4), ("three", 0.8), ("four", 1.2), ("five", 1.6), ("six.", 2.0),
            ("Seven", 2.4), ("eight", 2.8), ("nine", 5.0),
        ]);
        let got: Vec<String> = phrases(&w).into_iter().map(|l| l.text).collect();
        assert_eq!(got, ["One two three four five six.", "Seven eight", "nine"]);
    }

    #[test]
    fn captions_are_short_two_line_and_timed() {
        let text = "This sentence is long enough that it has to be broken over two lines here. Next one.";
        let w: Vec<Word> =
            text.split(' ').enumerate().map(|(i, t)| Word { text: t.into(), start: i as f64 * 0.3, end: i as f64 * 0.3 + 0.25 }).collect();
        let cues = group(&w);
        assert_eq!(cues.len(), 2, "{cues:?}");
        assert!(cues[0].text.ends_with("here."), "the sentence ends the caption: {cues:?}");
        for c in &cues {
            assert!(c.text.lines().count() <= MAX_LINES && c.text.lines().all(|l| l.chars().count() <= LINE_CHARS), "{c:?}");
        }
        assert!(cues[0].end <= cues[1].start, "no overlap: {cues:?}");
        assert!(cues[1].end - cues[1].start >= MIN_SECONDS, "shown long enough: {cues:?}");
        // A long pause ends a caption.
        let w = words(&[("a", 0.0), ("b", 3.0)]);
        assert_eq!(group(&w).len(), 2);
    }

    #[test]
    fn a_long_sentence_splits_at_a_comma_and_a_short_one_shares() {
        let timed = |text: &str| -> Vec<Word> {
            text.split(' ').enumerate().map(|(i, t)| Word { text: t.into(), start: i as f64 * 0.3, end: i as f64 * 0.3 + 0.25 }).collect()
        };
        let w = timed(
            "Two changes. We've also noticed, more generally, that many test builds get started too early, \
             and some test jobs are still running a month after their build.",
        );
        let text: Vec<String> = group(&w).into_iter().map(|c| c.text.replace('\n', " ")).collect();
        assert_eq!(
            text,
            [
                "Two changes.",
                "We've also noticed, more generally, that many test builds get started too early,",
                "and some test jobs are still running a month after their build."
            ]
        );
        // A short sentence goes with the next one when they fit together.
        let text: Vec<String> = group(&timed("Hi there. This is short.")).into_iter().map(|c| c.text).collect();
        assert_eq!(text, ["Hi there. This is short."]);
    }

    #[test]
    fn subtitle_formats() {
        let cues = vec![Cue { start: 1.5, end: 3.25, text: "Hello {there}\nworld".into() }];
        assert_eq!(srt(&cues), "1\n00:00:01,500 --> 00:00:03,250\nHello {there}\nworld\n\n");
        let a = ass(&cues, 1920, 1080);
        assert!(a.contains("PlayResX: 1920\nPlayResY: 1080"), "{a}");
        assert!(a.contains("Dialogue: 0,0:00:01.50,0:00:03.25,Default,,0,0,0,,Hello (there)\\Nworld\n"), "{a}");
        assert_eq!(Mode::parse("Track"), Some(Mode::Track));
        assert_eq!(Mode::parse("nope"), None);
    }
}
