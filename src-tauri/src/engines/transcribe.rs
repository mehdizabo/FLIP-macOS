//! Local speech-to-text: ffmpeg decodes to 16 kHz mono WAV, `whisper-cli` writes the transcript.
//!
//! The engine is pure: the tools and the model arrive as explicit paths and nothing is searched or
//! read from the environment. The whisper.cpp flags in `whisper_args_format` follow upstream's documented
//! command line, but they have never been run against a real binary in this repository (it is not
//! installed on the build machine), so they are kept in that single function to be corrected easily.

use crate::core::preferences::AppPreferences;
use crate::engines::bridge::{self, BridgeError};
use crate::engines::EngineError;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// The only supported model file name.
pub const MODEL_FILE_NAME: &str = "ggml-small.bin";

/// `<app support dir>/models/ggml-small.bin` (`AppPreferences::app_support_dir()`); does not check that the file exists.
pub fn model_path() -> PathBuf {
    AppPreferences::app_support_dir()
        .join("models")
        .join(MODEL_FILE_NAME)
}

/// Explicit paths to the external tools; this engine never searches for them.
pub struct TranscribeTools<'a> {
    /// The `whisper-cli` binary.
    pub whisper_cli: &'a Path,
    /// The multilingual `ggml-small.bin` model file.
    pub model: &'a Path,
    /// The ffmpeg binary used to decode the source to 16 kHz mono WAV.
    pub ffmpeg: &'a Path,
}

/// Safety bound for the ffmpeg decode step; long video files are allowed but never forever.
const FFMPEG_TIMEOUT_SECS: u64 = 2 * 60 * 60;

/// How long whisper-cli may stay completely quiet — no new stdout/stderr line and no growth of
/// the transcript file — while a non-empty transcript file already exists, before the run is
/// treated as finished and the child is terminated. This is the fix for runs that hung at
/// "progress = 96%" with the file complete and the engine idle: the transcript is done, only
/// the process exit is missing. Shortened under `cfg(test)` so the end-to-end tests stay fast.
#[cfg(not(test))]
const WHISPER_IDLE_FINISH_AFTER: Duration = Duration::from_secs(15);
#[cfg(test)]
const WHISPER_IDLE_FINISH_AFTER: Duration = Duration::from_millis(300);

/// How long whisper-cli may produce nothing at all (no line, no progress, no output-file
/// growth) before the run fails with a readable error. This is deliberately NOT a total
/// duration cap: a long transcription that keeps emitting progress lines may run as long as
/// it needs; only total silence fails. Shortened under `cfg(test)` for the same reason.
#[cfg(not(test))]
const WHISPER_SILENCE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
#[cfg(test)]
const WHISPER_SILENCE_TIMEOUT: Duration = Duration::from_secs(2);

/// Pause between checks on the running whisper-cli child (also the cancel reaction time).
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Peak level (dB) at or below which the decoded audio counts as silence. Whisper invents text for
/// silent input (measured with whisper.cpp 1.9.5: the word "you"), and none of its flags removes
/// that, so such files are refused before whisper-cli runs.
const SILENCE_PEAK_DB: f64 = -50.0;

/// Output shape of a whisper run. `Tx` is the existing plain-text transcript; the subtitle
/// shapes keep whisper's cue timings verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscribeFormat {
    Txt,
    Srt,
    Vtt,
}

impl TranscribeFormat {
    /// File extension (and whisper.cpp `-o…` flag suffix) for this shape.
    fn extension(self) -> &'static str {
        match self {
            Self::Txt => "txt",
            Self::Srt => "srt",
            Self::Vtt => "vtt",
        }
    }

    fn whisper_flag(self) -> &'static str {
        match self {
            Self::Txt => "-otxt",
            Self::Srt => "-osrt",
            Self::Vtt => "-ovtt",
        }
    }
}

/// Decode `source` with ffmpeg, run whisper-cli, write the transcript to `out_txt`. Errors: `EngineError`.
pub fn transcribe(
    source: &Path,
    out_txt: &Path,
    tools: &TranscribeTools<'_>,
    work_dir: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<(), EngineError> {
    transcribe_format(
        source,
        out_txt,
        tools,
        work_dir,
        cancel,
        unit_progress,
        TranscribeFormat::Txt,
    )
}

/// Like [`transcribe`], but asks whisper-cli for `fmt` (`-otxt`/`-osrt`/`-ovtt`) and writes that
/// shape to `out_path`. Subtitle shapes keep their cue timings instead of the plain-text cleanup.
pub fn transcribe_format(
    source: &Path,
    out_path: &Path,
    tools: &TranscribeTools<'_>,
    work_dir: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
    fmt: TranscribeFormat,
) -> Result<(), EngineError> {
    let wav = work_dir.join("transcribe-input.wav");
    let out_prefix = work_dir.join("transcript");
    let transcript_file = work_dir.join(format!("transcript.{}", fmt.extension()));
    let out_existed = out_path.exists();

    // A stale transcript from an earlier run must never be mistaken for this run's output.
    let _ = std::fs::remove_file(&wav);
    let _ = std::fs::remove_file(&transcript_file);

    let result: Result<(), EngineError> = (|| {
        decode_to_wav(source, &wav, tools.ffmpeg, cancel, unit_progress)?;
        if peak_level_db(tools.ffmpeg, &wav, cancel)?.is_some_and(|peak| peak <= SILENCE_PEAK_DB) {
            return Err(EngineError::ConversionFailed(
                "No speech was recognised in this file. Nothing was written.".to_string(),
            ));
        }
        run_whisper(&out_prefix, &wav, tools, fmt, cancel, unit_progress)?;

        let raw = std::fs::read_to_string(&transcript_file).map_err(|e| {
            EngineError::ConversionFailed(format!(
                "whisper-cli produced no transcript file `{}`: {e}",
                transcript_file.display()
            ))
        })?;
        let (text, empty_msg) = match fmt {
            TranscribeFormat::Txt => (
                clean_transcript(&raw),
                "No speech was recognised in this file. Nothing was written.".to_string(),
            ),
            TranscribeFormat::Srt | TranscribeFormat::Vtt => (clean_subtitle(&raw), {
                "No speech was recognised in this file. Nothing was written.".to_string()
            }),
        };
        if text.is_empty() {
            return Err(EngineError::ConversionFailed(empty_msg));
        }
        if matches!(fmt, TranscribeFormat::Srt) && !text.contains("-->") {
            return Err(EngineError::ConversionFailed(
                "No speech was recognised in this file. Nothing was written.".to_string(),
            ));
        }
        if matches!(fmt, TranscribeFormat::Vtt)
            && !(text.starts_with("WEBVTT") || text.contains("-->"))
        {
            return Err(EngineError::ConversionFailed(
                "No speech was recognised in this file. Nothing was written.".to_string(),
            ));
        }

        let mut output = text;
        if !output.ends_with('\n') {
            output.push('\n');
        }
        std::fs::write(out_path, output.as_bytes())?;
        unit_progress(100);
        Ok(())
    })();

    let _ = std::fs::remove_file(&wav);
    let _ = std::fs::remove_file(&transcript_file);
    if result.is_err() && !out_existed {
        let _ = std::fs::remove_file(out_path);
    }
    result
}

fn decode_to_wav(
    source: &Path,
    wav: &Path,
    ffmpeg: &Path,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<(), EngineError> {
    unit_progress(5);
    let args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-nostdin".to_string(),
        "-y".to_string(),
        "-i".to_string(),
        source.to_string_lossy().into_owned(),
        "-vn".to_string(),
        "-ac".to_string(),
        "1".to_string(),
        "-ar".to_string(),
        "16000".to_string(),
        "-c:a".to_string(),
        "pcm_s16le".to_string(),
        wav.to_string_lossy().into_owned(),
    ];
    bridge::run_external_command(ffmpeg, &args, None, FFMPEG_TIMEOUT_SECS, Some(cancel))
        .map(|_| ())
        .map_err(ffmpeg_error)?;
    unit_progress(30);
    Ok(())
}

/// Highest sample level of `wav` in dB, from ffmpeg's `volumedetect`. `None` when it cannot be
/// measured: the check is a safeguard, so whisper-cli still gets the file in that case.
fn peak_level_db(
    ffmpeg: &Path,
    wav: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<f64>, EngineError> {
    let args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-i".to_string(),
        wav.to_string_lossy().into_owned(),
        "-af".to_string(),
        "volumedetect".to_string(),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ];
    match bridge::run_external_command(ffmpeg, &args, None, FFMPEG_TIMEOUT_SECS, Some(cancel)) {
        Ok((_, stderr)) => Ok(parse_max_volume(&stderr)),
        Err(BridgeError::Cancelled) => Err(EngineError::Cancelled),
        Err(_) => Ok(None),
    }
}

/// The `max_volume: -12.3 dB` value of ffmpeg's `volumedetect` report (`-inf` for pure silence).
fn parse_max_volume(report: &str) -> Option<f64> {
    let line = report.lines().find(|l| l.contains("max_volume:"))?;
    let value = line.split("max_volume:").nth(1)?.trim().trim_end_matches("dB");
    value.trim().parse::<f64>().ok()
}

fn ffmpeg_error(err: BridgeError) -> EngineError {
    match err {
        BridgeError::Cancelled => EngineError::Cancelled,
        BridgeError::CommandFailed(label, detail) => EngineError::ConversionFailed(format!(
            "ffmpeg ({label}) failed: {}",
            last_non_empty_line(&detail)
        )),
        BridgeError::TimedOut(label, secs) => EngineError::ConversionFailed(format!(
            "ffmpeg ({label}) exceeded the {secs} second safety timeout"
        )),
        other => EngineError::Bridge(other),
    }
}

/// The whisper.cpp command line, kept in one place so the flags can be corrected together.
fn whisper_args_format(
    model: &Path,
    wav: &Path,
    out_prefix: &Path,
    fmt: TranscribeFormat,
) -> Vec<String> {
    vec![
        "-m".to_string(),
        model.to_string_lossy().into_owned(),
        "-f".to_string(),
        wav.to_string_lossy().into_owned(),
        "-l".to_string(),
        "auto".to_string(),
        fmt.whisper_flag().to_string(),
        "-of".to_string(),
        out_prefix.to_string_lossy().into_owned(),
        // `-pp` makes whisper.cpp print its `progress = NN%` lines.
        "-pp".to_string(),
    ]
}

/// Pure idle-silence tracker for a whisper-cli run (no I/O, deterministic under test).
///
/// `tick(now, saw_output)` is called once per poll:
/// - when `saw_output` is true (any new stdout/stderr line, any progress update, or growth of
///   the transcript file) both timers restart and the previous "done" verdict clears;
/// - otherwise, once the transcript file exists and is non-empty and no activity has been
///   seen for `idle_finish_after`, `tick` returns `true` — the transcript is complete and the
///   child may be terminated successfully;
/// - once no activity at all has been seen for `silence_timeout`, `tick` returns `true` —
///   the run produced nothing for an implausibly long time and must fail.
///
/// There is deliberately no total-duration cap: a long transcription that keeps emitting
/// progress or growing its output file resets both timers and runs as long as it needs.
struct IdleWatch {
    idle_finish_after: Duration,
    silence_timeout: Duration,
    last_activity: Instant,
    has_output_file: bool,
}

impl IdleWatch {
    fn new(start: Instant, idle_finish_after: Duration, silence_timeout: Duration) -> Self {
        Self {
            idle_finish_after,
            silence_timeout,
            last_activity: start,
            has_output_file: false,
        }
    }

    /// Record whether the transcript file (the shape whisper-cli was asked for) currently
    /// exists and is non-empty. Only then may idleness count as "transcription finished".
    fn set_has_output_file(&mut self, has_output_file: bool) {
        self.has_output_file = has_output_file;
    }

    /// Returns true when the run should stop: either the transcript is finished-and-idle
    /// ([`Self::finished`]) or nothing arrived for `silence_timeout` ([`Self::timed_out`]).
    fn tick(&mut self, now: Instant, saw_output: bool) -> bool {
        if saw_output {
            self.last_activity = now;
            return false;
        }
        let idle_for = now.saturating_duration_since(self.last_activity);
        if idle_for >= self.silence_timeout {
            return true;
        }
        self.has_output_file && idle_for >= self.idle_finish_after
    }

    /// True when the last `tick` fired because the transcript file existed and went quiet.
    fn finished(&self, now: Instant) -> bool {
        self.has_output_file
            && now.saturating_duration_since(self.last_activity) >= self.idle_finish_after
            && now.saturating_duration_since(self.last_activity) < self.silence_timeout
    }

    /// True when the last `tick` fired because of total silence. Test-visible verdict for the
    /// pure `IdleWatch` tests; the run loop branches on `finished` vs. the complement.
    #[cfg(test)]
    fn timed_out(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_activity) >= self.silence_timeout
    }

    fn idle_duration(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.last_activity)
    }
}

/// Full-run variant with explicit idle/silence bounds, used by the robustness tests so
/// timing stays deterministic and fast without touching the production constants.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn run_whisper_timed(
    out_prefix: &Path,
    wav: &Path,
    tools: &TranscribeTools<'_>,
    fmt: TranscribeFormat,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
    idle_finish_after: Duration,
    silence_timeout: Duration,
) -> Result<(), EngineError> {
    run_whisper_with_timeouts(
        out_prefix,
        wav,
        tools,
        fmt,
        cancel,
        unit_progress,
        idle_finish_after,
        silence_timeout,
    )
}

fn run_whisper(
    out_prefix: &Path,
    wav: &Path,
    tools: &TranscribeTools<'_>,
    fmt: TranscribeFormat,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
) -> Result<(), EngineError> {
    run_whisper_with_timeouts(
        out_prefix,
        wav,
        tools,
        fmt,
        cancel,
        unit_progress,
        WHISPER_IDLE_FINISH_AFTER,
        WHISPER_SILENCE_TIMEOUT,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_whisper_with_timeouts(
    out_prefix: &Path,
    wav: &Path,
    tools: &TranscribeTools<'_>,
    fmt: TranscribeFormat,
    cancel: &Arc<AtomicBool>,
    unit_progress: &dyn Fn(u8),
    idle_finish_after: Duration,
    silence_timeout: Duration,
) -> Result<(), EngineError> {
    let args = whisper_args_format(tools.model, wav, out_prefix, fmt);
    let transcript_file = out_prefix.with_extension(fmt.extension());
    let mut child = Command::new(tools.whisper_cli)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // Every line on either stream is forwarded, so the poll loop sees activity (any new
    // line counts, not only `progress = NN%` lines) and can apply the idle/silence rules.
    let (tx, rx) = mpsc::channel::<Option<u8>>();
    let stdout = child.stdout.take();
    let stdout_tx = tx.clone();
    let stdout_handle = std::thread::spawn(move || {
        if let Some(out) = stdout {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                let pct = parse_progress_line(&line);
                if stdout_tx.send(pct).is_err() {
                    // Receiver is gone; keep draining so the child never blocks on a full pipe.
                }
            }
        }
    });

    let last_stderr_line = Arc::new(Mutex::new(String::new()));
    let stderr_state = last_stderr_line.clone();
    let stderr = child.stderr.take();
    let stderr_handle = std::thread::spawn(move || {
        if let Some(err) = stderr {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                let pct = parse_progress_line(&line);
                let _ = tx.send(pct);
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    if let Ok(mut slot) = stderr_state.lock() {
                        *slot = trimmed.chars().take(300).collect();
                    }
                }
            }
        }
    });

    let mut last_pct = 30u8;
    let mut emit = |pct: u8| {
        let mapped = 30 + (u16::from(pct) * 65 / 100) as u8;
        if mapped > last_pct {
            last_pct = mapped;
            unit_progress(mapped);
        }
    };

    let start = Instant::now();
    let mut watch = IdleWatch::new(start, idle_finish_after, silence_timeout);
    let mut last_transcript_len: u64 = 0;
    let mut finished_on_idle = false;

    let status = loop {
        let mut saw_output = false;
        for item in rx.try_iter() {
            saw_output = true;
            if let Some(pct) = item {
                emit(pct);
            }
        }

        // Growth of the transcript file also counts as activity (whisper writes it at the end
        // of a run, which may be after the last progress line).
        let transcript_len = std::fs::metadata(&transcript_file)
            .map(|m| m.len())
            .unwrap_or(0);
        if transcript_len > last_transcript_len {
            saw_output = true;
        }
        last_transcript_len = transcript_len;
        watch.set_has_output_file(transcript_len > 0);

        let now = Instant::now();
        if watch.tick(now, saw_output) {
            if watch.finished(now) {
                // Transcript file complete, engine quiet: stop waiting for an exit that
                // may never come (the hang at 96%) and treat the run as finished.
                finished_on_idle = true;
                let _ = child.kill();
                let _ = child.wait();
            } else {
                let idle_secs = watch.idle_duration(now).as_secs();
                let _ = child.kill();
                let _ = child.wait();
                // Join the reader threads before reading last_stderr_line so a
                // line emitted just before the kill is not lost (race on Linux).
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                let detail = last_stderr_line
                    .lock()
                    .map(|slot| slot.clone())
                    .unwrap_or_default();
                let detail = if detail.is_empty() {
                    "no output from whisper-cli".to_string()
                } else {
                    detail
                };
                return Err(EngineError::ConversionFailed(format!(
                    "whisper-cli produced no output for {idle_secs} seconds: {detail}"
                )));
            }
            break None;
        }

        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err(EngineError::Cancelled);
        }
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        std::thread::sleep(POLL_INTERVAL);
    };

    let _ = stdout_handle.join();
    for pct in rx.try_iter().flatten() {
        emit(pct);
    }
    let _ = stderr_handle.join();

    if finished_on_idle {
        return Ok(());
    }

    let status = match status {
        Some(status) => status,
        None => return Ok(()),
    };
    if !status.success() {
        let detail = last_stderr_line
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_default();
        let detail = if detail.is_empty() {
            "no error output".to_string()
        } else {
            detail
        };
        return Err(EngineError::ConversionFailed(format!(
            "whisper-cli failed ({}): {detail}",
            status.code().unwrap_or(-1)
        )));
    }
    Ok(())
}

/// Number before `%` on a whisper.cpp `progress = NN%` line.
fn parse_progress_line(line: &str) -> Option<u8> {
    if !line.to_ascii_lowercase().contains("progress") {
        return None;
    }
    let before_pct = &line[..line.find('%')?];
    let digits: String = before_pct
        .chars()
        .rev()
        .skip_while(|c| c.is_whitespace())
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse::<u8>().ok()
}

/// Trimmed transcript text without the lines that hold only a whisper placeholder tag.
fn clean_transcript(raw: &str) -> String {
    raw.lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !is_placeholder_line(trimmed)
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Trimmed subtitle text: drops placeholder-only cues but keeps cue numbers and `-->` timings.
/// An all-placeholder subtitle collapses to empty so the caller reports "no speech" instead of
/// writing a cue file with nothing in it.
fn clean_subtitle(raw: &str) -> String {
    // Split into cues on blank-line boundaries, keeping each cue's lines intact.
    let mut cues: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                cues.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        cues.push(current);
    }

    let kept: Vec<String> = cues
        .into_iter()
        .filter(|cue| {
            // The cue's text is every line that is not a cue number nor a timing line.
            let text_lines: Vec<&str> = cue
                .iter()
                .copied()
                .filter(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.contains("-->") && t.parse::<u64>().is_err()
                })
                .collect();
            !text_lines.is_empty()
                && text_lines
                    .iter()
                    .any(|t| !is_placeholder_line(t.trim()))
        })
        .map(|cue| cue.join("\n"))
        .collect();

    kept.join("\n\n").trim().to_string()
}

fn is_placeholder_line(line: &str) -> bool {
    line.len() > 2
        && ((line.starts_with('[') && line.ends_with(']'))
            || (line.starts_with('(') && line.ends_with(')')))
}

fn last_non_empty_line(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    line.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fake_tool(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let path = dir.join(name);
        // Write to a unique sibling temp file, close it, then rename over the
        // final path: a direct write could hit ETXTBSY ("Text file busy") on
        // Linux if the previous instance of the script is still executing.
        let tmp = dir.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let mut file = fs::File::create(&tmp).unwrap();
            file.write_all(body.as_bytes()).unwrap();
            file.sync_all().unwrap();
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&tmp, &path).unwrap();
        path
    }

    fn fake_ffmpeg(args_log: Option<&Path>) -> String {
        fake_ffmpeg_with_peak(args_log, Some("-12.0"))
    }

    /// A fake ffmpeg: decoding writes a stub WAV to its last argument; the `volumedetect` call
    /// prints the given peak level (nothing at all for `None`) and writes no file. Calls are logged
    /// in append mode so a test can see every invocation.
    fn fake_ffmpeg_with_peak(args_log: Option<&Path>, peak_db: Option<&str>) -> String {
        let log = args_log
            .map(|p| format!("printf '%s\\n' \"$@\" >> '{}'\n", p.display()))
            .unwrap_or_default();
        let report = peak_db
            .map(|db| format!("printf '[Parsed_volumedetect_0 @ 0x0] max_volume: {db} dB\\n' >&2\n"))
            .unwrap_or_default();
        format!(
            "#!/bin/sh\n{log}case \"$*\" in\n  *volumedetect*)\n{report}    exit 0 ;;\nesac\nfor last do :; done\nprintf 'RIFFfake' > \"$last\"\n"
        )
    }

    fn fake_whisper_writing(content_file: &Path) -> String {
        format!(
            "#!/bin/sh\nprefix=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -of) prefix=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\ncat '{}' > \"$prefix.txt\"\n",
            content_file.display()
        )
    }

    /// Fake whisper that honours the `-o…` flag: writes `$prefix.<ext>` from the content file
    /// named for that extension. Args are logged when `args_log` is given.
    fn fake_whisper_format(
        dir: &Path,
        stem: &str,
        ext: &str,
        content: &str,
        args_log: Option<&Path>,
    ) -> PathBuf {
        let content_path = dir.join(format!("{stem}-content.{ext}"));
        fs::write(&content_path, content).unwrap();
        let log = args_log
            .map(|p| format!("printf '%s\\n' \"$@\" >> '{}'\n", p.display()))
            .unwrap_or_default();
        fake_tool(
            dir,
            &format!("whisper-fake-{stem}"),
            &format!(
                "#!/bin/sh\n{log}prefix=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -of) prefix=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\ncat '{}' > \"$prefix.{ext}\"\n",
                content_path.display()
            ),
        )
    }

    struct Env {
        _dir: tempfile::TempDir,
        bin: PathBuf,
        work: PathBuf,
        model: PathBuf,
        source: PathBuf,
        out: PathBuf,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let work = dir.path().join("work");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&work).unwrap();
        let model = dir.path().join(MODEL_FILE_NAME);
        fs::write(&model, b"fake-model").unwrap();
        let source = dir.path().join("audio.mp3");
        fs::write(&source, b"fake audio").unwrap();
        let out = dir.path().join("audio.txt");
        Env {
            _dir: dir,
            bin,
            work,
            model,
            source,
            out,
        }
    }

    fn no_cancel() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    #[test]
    fn transcribes_with_fake_tools_and_cleans_temporary_files() {
        let e = env();
        let args_log = e.work.parent().unwrap().join("ffmpeg-args.txt");
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(Some(&args_log)));
        let content = e.work.parent().unwrap().join("whisper-out.txt");
        fs::write(&content, "Ciao, questo è un test.\n").unwrap();
        let whisper = fake_tool(&e.bin, "whisper-cli", &fake_whisper_writing(&content));

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {}).unwrap();

        assert_eq!(
            fs::read_to_string(&e.out).unwrap(),
            "Ciao, questo è un test.\n"
        );
        assert!(!e.work.join("transcribe-input.wav").exists());
        assert!(!e.work.join("transcript.txt").exists());

        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged
            .lines()
            .any(|line| line == e.source.to_string_lossy()));
    }

    #[test]
    fn reports_monotonic_progress_from_whisper_output() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            r#"#!/bin/sh
prefix=""
while [ $# -gt 0 ]; do
  case "$1" in
    -of) prefix="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf 'progress =   0%%\n' >&2
printf 'progress =  25%%\n' >&2
printf 'progress =  50%%\n' >&2
printf 'progress =  75%%\n' >&2
printf 'progress = 100%%\n' >&2
printf 'Testo.\n' > "$prefix.txt"
"#,
        );

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let seen = std::cell::RefCell::new(Vec::<u8>::new());
        transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|pct| {
            seen.borrow_mut().push(pct)
        })
        .unwrap();

        let seen = seen.into_inner();
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(seen.first(), Some(&5));
        assert_eq!(seen.last(), Some(&100));
        let before_final = &seen[..seen.len() - 1];
        assert!(
            before_final.iter().any(|&v| v >= 95),
            "progress is not live: {seen:?}"
        );
    }

    #[test]
    fn cancel_kills_whisper_quickly_without_leaving_a_child() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let pid_file = e.work.parent().unwrap().join("whisper.pid");
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
                pid_file.display()
            ),
        );

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let cancel = no_cancel();
        // Cancel once whisper-cli is really running, so the test can never hit the ffmpeg step.
        let flag = cancel.clone();
        let cancel_at = Arc::new(Mutex::new(None::<Instant>));
        let cancel_at_state = cancel_at.clone();
        let pid_wait = pid_file.clone();
        let setter = std::thread::spawn(move || {
            let deadline = Instant::now();
            while !pid_wait.exists() && deadline.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(5));
            }
            if let Ok(mut slot) = cancel_at_state.lock() {
                *slot = Some(Instant::now());
            }
            flag.store(true, Ordering::Relaxed);
        });

        let err = transcribe(&e.source, &e.out, &tools, &e.work, &cancel, &|_| {})
            .expect_err("cancelled run fails");
        setter.join().unwrap();

        assert!(matches!(err, EngineError::Cancelled), "{err:?}");
        let cancelled_at = cancel_at.lock().unwrap().expect("cancel was requested");
        assert!(
            cancelled_at.elapsed() < Duration::from_secs(5),
            "cancel latency: {:?}",
            cancelled_at.elapsed()
        );
        assert!(!e.out.exists());
        assert!(!e.work.join("transcribe-input.wav").exists());
        assert!(!e.work.join("transcript.txt").exists());

        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid])
            .status()
            .unwrap();
        assert!(!alive.success(), "whisper child {pid} still exists");
    }

    #[test]
    fn empty_transcript_is_an_error_and_leaves_no_output() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let content = e.work.parent().unwrap().join("empty.txt");
        fs::write(&content, "").unwrap();
        let whisper = fake_tool(&e.bin, "whisper-cli", &fake_whisper_writing(&content));

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let err = transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {})
            .expect_err("empty transcript fails");

        assert!(matches!(err, EngineError::ConversionFailed(_)), "{err:?}");
        assert_eq!(
            err.to_string(),
            "No speech was recognised in this file. Nothing was written."
        );
        assert!(!e.out.exists());
        assert!(!e.work.join("transcribe-input.wav").exists());
        assert!(!e.work.join("transcript.txt").exists());
    }

    #[test]
    fn blank_audio_only_transcript_is_an_error() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let content = e.work.parent().unwrap().join("blank.txt");
        fs::write(&content, "[BLANK_AUDIO]\n").unwrap();
        let whisper = fake_tool(&e.bin, "whisper-cli", &fake_whisper_writing(&content));

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let err = transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {})
            .expect_err("blank audio fails");

        assert!(matches!(err, EngineError::ConversionFailed(_)), "{err:?}");
        assert!(err.to_string().contains("No speech was recognised"));
        assert!(!e.out.exists());
    }

    #[test]
    fn whisper_failure_names_the_tool_and_quotes_stderr() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            "#!/bin/sh\nprintf 'loading model\\n' >&2\nprintf 'boom: model not found\\n' >&2\nexit 1\n",
        );

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let err = transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {})
            .expect_err("whisper failure fails");

        assert!(matches!(err, EngineError::ConversionFailed(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("whisper"), "{message}");
        assert!(message.contains("boom: model not found"), "{message}");
        assert!(!e.out.exists());
        assert!(!e.work.join("transcribe-input.wav").exists());
    }

    #[test]
    fn ffmpeg_failure_names_the_tool_and_quotes_stderr() {
        let e = env();
        let ffmpeg = fake_tool(
            &e.bin,
            "ffmpeg",
            "#!/bin/sh\nprintf 'boom: no such input\\n' >&2\nexit 1\n",
        );
        let whisper = fake_tool(&e.bin, "whisper-cli", "#!/bin/sh\nexit 0\n");

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let err = transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {})
            .expect_err("ffmpeg failure fails");

        assert!(matches!(err, EngineError::ConversionFailed(_)), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("ffmpeg"), "{message}");
        assert!(message.contains("boom: no such input"), "{message}");
        assert!(!e.out.exists());
    }

    #[test]
    fn handles_accents_and_spaces_in_paths() {
        let e = env();
        let args_log = e.work.parent().unwrap().join("ffmpeg-args.txt");
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(Some(&args_log)));
        let content = e.work.parent().unwrap().join("accented.txt");
        fs::write(&content, "Perché no? È così.\n").unwrap();
        let whisper = fake_tool(&e.bin, "whisper-cli", &fake_whisper_writing(&content));

        let source = e.work.parent().unwrap().join("Il mio audio àèìòù.mp3");
        fs::write(&source, b"fake audio").unwrap();
        let out = e.work.parent().unwrap().join("Il mio audio àèìòù.txt");

        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        transcribe(&source, &out, &tools, &e.work, &no_cancel(), &|_| {}).unwrap();

        assert_eq!(fs::read_to_string(&out).unwrap(), "Perché no? È così.\n");
        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.lines().any(|line| line == source.to_string_lossy()));
    }

    #[test]
    fn whisper_arguments_and_model_path_follow_the_contract() {
        let model = Path::new("/models/ggml-small.bin");
        let wav = Path::new("/work/transcribe-input.wav");
        let prefix = Path::new("/work/transcript");
        let args = whisper_args_format(model, wav, prefix, TranscribeFormat::Txt);

        let model_s = model.to_string_lossy().into_owned();
        let wav_s = wav.to_string_lossy().into_owned();
        let prefix_s = prefix.to_string_lossy().into_owned();
        assert!(args.windows(2).any(|w| w[0] == "-m" && w[1] == model_s));
        assert!(args.windows(2).any(|w| w[0] == "-f" && w[1] == wav_s));
        assert!(args.windows(2).any(|w| w[0] == "-l" && w[1] == "auto"));
        assert!(args.iter().any(|a| a == "-otxt"));
        assert!(args.windows(2).any(|w| w[0] == "-of" && w[1] == prefix_s));
        assert!(args.iter().any(|a| a == "-pp"));

        let path = model_path();
        assert_eq!(
            path,
            AppPreferences::app_support_dir().join("models/ggml-small.bin")
        );
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(MODEL_FILE_NAME));
    }

    #[test]
    fn silent_audio_is_refused_before_whisper_runs() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg_with_peak(None, Some("-91.0")));
        let ran = e.work.parent().unwrap().join("whisper-ran");
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            &format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
        );
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let err = transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {}).unwrap_err();

        assert!(err.to_string().contains("No speech was recognised"), "{err}");
        assert!(!ran.exists(), "whisper-cli must not run on silent audio");
        assert!(!e.out.exists());
        assert!(!e.work.join("transcribe-input.wav").exists());
    }

    #[test]
    fn quiet_speech_and_unmeasurable_audio_still_reach_whisper() {
        for peak in [Some("-40.0"), None] {
            let e = env();
            let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg_with_peak(None, peak));
            let content = e.work.parent().unwrap().join("whisper-out.txt");
            fs::write(&content, "Parlato.\n").unwrap();
            let whisper = fake_tool(&e.bin, "whisper-cli", &fake_whisper_writing(&content));
            let tools = TranscribeTools {
                whisper_cli: &whisper,
                model: &e.model,
                ffmpeg: &ffmpeg,
            };
            transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {}).unwrap();
            assert_eq!(fs::read_to_string(&e.out).unwrap(), "Parlato.\n", "peak {peak:?}");
        }
    }

    #[test]
    fn parse_max_volume_reads_ffmpeg_reports() {
        assert_eq!(
            parse_max_volume("[Parsed_volumedetect_0 @ 0x6000] max_volume: -91.0 dB\n"),
            Some(-91.0)
        );
        assert_eq!(
            parse_max_volume("n_samples: 1\nmean_volume: -20.1 dB\nmax_volume: -3.5 dB\n"),
            Some(-3.5)
        );
        assert_eq!(parse_max_volume("max_volume: -inf dB"), Some(f64::NEG_INFINITY));
        assert_eq!(parse_max_volume("no report here"), None);
        assert_eq!(parse_max_volume("max_volume: loud dB"), None);
    }

    #[test]
    fn transcribe_format_srt_writes_timed_cues_and_cleans_up() {
        let e = env();
        let root = e.work.parent().unwrap().to_path_buf();
        let args_log = root.join("whisper-args-srt.txt");
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let srt_body = "1\n00:00:00,000 --> 00:00:01,500\nCiao, mondo.\n\n2\n00:00:01,500 --> 00:00:03,000\nSecondo cue.\n";
        let whisper = fake_whisper_format(&root, "srt", "srt", srt_body, Some(&args_log));
        let out = e.work.parent().unwrap().join("audio.srt");
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        transcribe_format(&e.source, &out, &tools, &e.work, &no_cancel(), &|_| {}, TranscribeFormat::Srt).unwrap();

        let written = fs::read_to_string(&out).unwrap();
        assert!(written.contains("-->"), "timings must survive: {written}");
        assert!(written.contains("Ciao, mondo."), "{written}");
        assert!(written.contains("Secondo cue."), "{written}");
        assert!(written.ends_with('\n'));
        assert!(!e.work.join("transcript.srt").exists());
        assert!(!e.work.join("transcribe-input.wav").exists());
        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.lines().any(|l| l == "-osrt"), "expected -osrt in: {logged}");
    }

    #[test]
    fn transcribe_format_vtt_writes_webvtt_and_cleans_up() {
        let e = env();
        let root = e.work.parent().unwrap().to_path_buf();
        let args_log = root.join("whisper-args-vtt.txt");
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let vtt_body = "WEBVTT\n\n00:00.000 --> 00:01.500\nHello world.\n";
        let whisper = fake_whisper_format(&root, "vtt", "vtt", vtt_body, Some(&args_log));
        let out = e.work.parent().unwrap().join("audio.vtt");
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        transcribe_format(&e.source, &out, &tools, &e.work, &no_cancel(), &|_| {}, TranscribeFormat::Vtt).unwrap();

        let written = fs::read_to_string(&out).unwrap();
        assert!(written.starts_with("WEBVTT"), "{written}");
        assert!(written.contains("-->"), "{written}");
        assert!(written.contains("Hello world."), "{written}");
        assert!(!e.work.join("transcript.vtt").exists());
        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.lines().any(|l| l == "-ovtt"), "expected -ovtt in: {logged}");
    }

    #[test]
    fn transcribe_format_srt_rejects_placeholder_only_cues() {
        let e = env();
        let root = e.work.parent().unwrap().to_path_buf();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let body = "1\n00:00:00,000 --> 00:00:01,000\n[BLANK_AUDIO]\n";
        let whisper = fake_whisper_format(&root, "blank-srt", "srt", body, None);
        let out = e.work.parent().unwrap().join("audio.srt");
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let err = transcribe_format(&e.source, &out, &tools, &e.work, &no_cancel(), &|_| {}, TranscribeFormat::Srt)
            .expect_err("placeholder-only srt fails");
        assert!(err.to_string().contains("No speech was recognised"), "{err}");
        assert!(!out.exists());
        assert!(!e.work.join("transcript.srt").exists());
    }

    #[test]
    fn whisper_args_format_uses_per_format_flags() {
        let model = Path::new("/models/ggml-small.bin");
        let wav = Path::new("/work/transcribe-input.wav");
        let prefix = Path::new("/work/transcript");
        for (fmt, flag) in [
            (TranscribeFormat::Txt, "-otxt"),
            (TranscribeFormat::Srt, "-osrt"),
            (TranscribeFormat::Vtt, "-ovtt"),
        ] {
            let args = whisper_args_format(model, wav, prefix, fmt);
            assert!(args.iter().any(|a| a == flag), "{fmt:?} missing {flag}: {args:?}");
        }
        // The txt format stays on -otxt for the existing txt path.
        let base = whisper_args_format(model, wav, prefix, TranscribeFormat::Txt);
        assert!(base.iter().any(|a| a == "-otxt"));
    }

    #[test]
    fn idle_watch_pure_ticks_output_idle_then_finished() {
        let t0 = Instant::now();
        let idle = Duration::from_secs(15);
        let silence = Duration::from_secs(600);
        let mut watch = IdleWatch::new(t0, idle, silence);

        // No output file yet: idleness alone can never mean "finished".
        watch.set_has_output_file(false);
        assert!(!watch.tick(t0 + Duration::from_secs(20), false));
        assert!(!watch.finished(t0 + Duration::from_secs(20)));

        // Third tick begins (output arrives): saw_output resets both timers.
        let t_output = t0 + Duration::from_secs(25);
        watch.set_has_output_file(true);
        assert!(!watch.tick(t_output, true));
        assert!(!watch.finished(t_output));

        // Still inside the idle window with a non-empty file: keep running.
        assert!(!watch.tick(t_output + Duration::from_secs(5), false));

        // Idle longer than the finish threshold with the file present: finished.
        let t_idle = t_output + Duration::from_secs(16);
        assert!(watch.tick(t_idle, false));
        assert!(watch.finished(t_idle));
        assert!(!watch.timed_out(t_idle));

        // Total silence past the long timeout: timed out, not silently finished.
        let mut watch_silent = IdleWatch::new(t0, idle, silence);
        watch_silent.set_has_output_file(false);
        let t_silence = t0 + Duration::from_secs(601);
        assert!(watch_silent.tick(t_silence, false));
        assert!(watch_silent.timed_out(t_silence));
        assert!(!watch_silent.finished(t_silence));
    }

    #[test]
    fn idle_watch_never_finishes_without_output_file() {
        let t0 = Instant::now();
        let mut watch = IdleWatch::new(t0, Duration::from_secs(15), Duration::from_secs(600));
        watch.set_has_output_file(false);
        // Long past the idle threshold, but no transcript file: not finished.
        let t = t0 + Duration::from_secs(59);
        assert!(!watch.tick(t, false));
        assert!(!watch.finished(t));
    }

    #[test]
    fn idle_watch_is_indefinite_while_output_keeps_arriving() {
        // Long transcriptions must have no artificial cap: periodic activity beyond any
        // plausible total duration forever resets the silence timer.
        let t0 = Instant::now();
        let mut watch = IdleWatch::new(t0, Duration::from_secs(15), Duration::from_secs(600));
        watch.set_has_output_file(true);
        let mut now = t0;
        for _ in 0..100 {
            now += Duration::from_secs(60);
            assert!(!watch.tick(now, true), "activity must keep the run alive");
            // A brief quiet gap shorter than the idle threshold stays alive too.
            assert!(!watch.tick(now + Duration::from_secs(5), false));
        }
        assert!(!watch.timed_out(now));
    }

    #[test]
    fn whisper_that_writes_file_then_sleeps_completes_on_idle() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let pid_file = e.work.parent().unwrap().join("whisper-idle.pid");
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nprefix=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -of) prefix=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\nprintf 'progress = 96%%\\n' >&2\nprintf 'Testo completo.\\n' > \"$prefix.txt\"\nexec sleep 60\n",
                pid_file.display()
            ),
        );
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let started = Instant::now();
        transcribe(&e.source, &e.out, &tools, &e.work, &no_cancel(), &|_| {}).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "idle finish took {:?}",
            started.elapsed()
        );
        assert_eq!(fs::read_to_string(&e.out).unwrap(), "Testo completo.\n");
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid])
            .status()
            .unwrap();
        assert!(!alive.success(), "whisper child {pid} must not stay hung");
    }

    #[test]
    fn whisper_that_produces_nothing_fails_readably_within_silence_timeout() {
        let e = env();
        let ffmpeg = fake_tool(&e.bin, "ffmpeg", &fake_ffmpeg(None));
        let pid_file = e.work.parent().unwrap().join("whisper-silent.pid");
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nprintf 'loading model\\\\n' >&2\nexec sleep 60\n",
                pid_file.display()
            ),
        );
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &ffmpeg,
        };
        let started = Instant::now();
        let wav = e.work.join("transcribe-input.wav");
        let prefix = e.work.join("transcript");
        let err = run_whisper_timed(
            &prefix,
            &wav,
            &tools,
            TranscribeFormat::Txt,
            &no_cancel(),
            &|_| {},
            Duration::from_millis(300),
            Duration::from_secs(2),
        )
        .expect_err("total silence must fail");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "silence failure took {elapsed:?}"
        );
        let message = err.to_string();
        assert!(message.contains("whisper-cli"), "{message}");
        assert!(message.contains("no output"), "{message}");
        assert!(message.contains("loading model"), "{message}");
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid])
            .status()
            .unwrap();
        assert!(!alive.success(), "silent whisper child {pid} must be killed");
        assert!(!e.work.join("transcript.txt").exists());
    }

    #[test]
    fn run_whisper_timed_cancel_stays_reactive() {
        let e = env();
        let pid_file = e.work.parent().unwrap().join("whisper-cancel.pid");
        let whisper = fake_tool(
            &e.bin,
            "whisper-cli",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
                pid_file.display()
            ),
        );
        let tools = TranscribeTools {
            whisper_cli: &whisper,
            model: &e.model,
            ffmpeg: &e.source,
        };
        let cancel = no_cancel();
        let flag = cancel.clone();
        let pid_wait = pid_file.clone();
        let setter = std::thread::spawn(move || {
            let deadline = Instant::now();
            while !pid_wait.exists() && deadline.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(5));
            }
            flag.store(true, Ordering::Relaxed);
        });
        let wav = e.work.join("transcribe-input.wav");
        let prefix = e.work.join("transcript");
        let started = Instant::now();
        let err = run_whisper_timed(
            &prefix,
            &wav,
            &tools,
            TranscribeFormat::Txt,
            &cancel,
            &|_| {},
            Duration::from_secs(60),
            Duration::from_secs(600),
        )
        .expect_err("cancelled run fails");
        setter.join().unwrap();
        assert!(matches!(err, EngineError::Cancelled), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancel latency: {:?}",
            started.elapsed()
        );
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid])
            .status()
            .unwrap();
        assert!(!alive.success(), "whisper child {pid} must be killed on cancel");
    }
}
