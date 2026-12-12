use crate::errors::{AppError, AppResult};
use crate::ffmpeg::{self, escape_concat_path};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum number of stale warnings to keep. Older warnings are dropped so a
/// long buffering session does not grow this vec without bound.
const MAX_WARNINGS: usize = 50;

fn push_warning(warnings: &mut Vec<String>, message: String) {
  if warnings.len() >= MAX_WARNINGS {
    warnings.remove(0);
  }
  warnings.push(message);
}

/// The number of seconds in each segment file. Segments are written as MPEG-TS
/// so the file FFmpeg is still writing can be read: an MP4 only gets its index
/// (`moov`) when it is closed, which used to drop the newest ~2 s of every save.
pub const SEGMENT_SECONDS: u32 = 2;
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaptureBackend {
  /// Prefer the fast Windows Graphics Capture filter, fall back to GDI.
  Auto,
  /// `gfxcapture` through Windows Graphics Capture.
  Gfx,
  /// `gdigrab`, the compatibility path used by older FFmpeg builds.
  Gdi,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureConfig {
  pub output_dir: PathBuf,
  pub temp_dir: PathBuf,
  pub width: u32,
  pub height: u32,
  pub frame_rate: u32,
  pub bitrate_kbps: u32,
  /// Encoder requested by the user.
  pub encoder: String,
  pub quality_preset: String,
  pub replay_duration_seconds: u32,
  pub segment_seconds: u32,
  pub mic_enabled: bool,
  pub mic_device: Option<String>,
  pub desktop_audio_enabled: bool,
  pub desktop_audio_device: Option<String>,
  pub audio_sample_rate: u32,
  pub capture_source: String,
  pub monitor_offset_x: Option<i32>,
  pub monitor_offset_y: Option<i32>,
  /// Index in the monitor list, used by the Windows Graphics Capture filter.
  pub monitor_index: Option<u32>,
  /// Kept as GDI for deterministic unit tests; production selects `Auto`.
  pub capture_backend: CaptureBackend,
}

impl Default for CaptureConfig {
  fn default() -> Self {
    Self {
      output_dir: std::env::temp_dir().join("kenta_output"),
      temp_dir: std::env::temp_dir().join("kenta_buffer"),
      width: 1920,
      height: 1080,
      frame_rate: 60,
      // 1080p60 gameplay at the quality tier needs about 22 Mbps to keep motion
      // clean. The old 12 Mbps default was a visible smear on fast movement.
      bitrate_kbps: 22_000,
      encoder: "libx264".into(),
      quality_preset: "quality".into(),
      replay_duration_seconds: 60,
      segment_seconds: SEGMENT_SECONDS,
      mic_enabled: false,
      mic_device: None,
      desktop_audio_enabled: false,
      desktop_audio_device: None,
      audio_sample_rate: 48000,
      capture_source: "desktop".into(),
      monitor_offset_x: None,
      monitor_offset_y: None,
      monitor_index: None,
      capture_backend: CaptureBackend::Gdi,
    }
  }
}

impl CaptureConfig {
  pub fn has_audio(&self) -> bool {
    self.mic_enabled || self.desktop_audio_enabled
  }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum CaptureState {
  Idle,
  Starting,
  Buffering,
  Recording,
  Error(String),
}

impl CaptureState {
  pub fn label(&self) -> &'static str {
    match self {
      CaptureState::Idle => "Idle",
      CaptureState::Starting => "Starting",
      CaptureState::Buffering => "Buffering",
      CaptureState::Recording => "Recording",
      CaptureState::Error(_) => "Error",
    }
  }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentInfo {
  pub path: PathBuf,
  /// Seconds from the start of the capture session.
  pub start_seconds: f64,
  pub end_seconds: f64,
  pub duration_seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveResult {
  pub path: PathBuf,
  pub duration_seconds: f64,
  pub file_size_bytes: u64,
  pub source: String,
  pub has_audio: bool,
  pub width: u32,
  pub height: u32,
  pub frame_rate: u32,
}

#[derive(Debug, Clone)]
pub struct ExportPlan {
  pub segments: Vec<SegmentInfo>,
  pub output_path: PathBuf,
  pub list_path: PathBuf,
  pub source: String,
  pub has_audio: bool,
  pub width: u32,
  pub height: u32,
  pub frame_rate: u32,
}

pub struct CaptureEngine {
  config: CaptureConfig,
  state: CaptureState,
  child: Option<Child>,
  stderr_tail: Arc<Mutex<VecDeque<String>>>,
  segments: VecDeque<SegmentInfo>,
  session_dir: PathBuf,
  segment_list_path: PathBuf,
  /// Last observed (modified, length) of `segments.csv`. Status polling runs
  /// twice a second; skipping unchanged lists avoids re-statting every segment.
  segment_list_stamp: Option<(std::time::SystemTime, u64)>,
  recording_started_at: Option<DateTime<Utc>>,
  recording_start_elapsed: f64,
  encoder_in_use: String,
  fallback_reason: Option<String>,
  warnings: Vec<String>,
}

impl CaptureEngine {
  pub fn new(config: CaptureConfig) -> Self {
    Self {
      config,
      state: CaptureState::Idle,
      child: None,
      stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
      segments: VecDeque::new(),
      session_dir: PathBuf::new(),
      segment_list_path: PathBuf::new(),
      segment_list_stamp: None,
      recording_started_at: None,
      recording_start_elapsed: 0.0,
      encoder_in_use: String::new(),
      fallback_reason: None,
      warnings: Vec::new(),
    }
  }

  pub fn state(&self) -> &CaptureState {
    &self.state
  }

  pub fn segments(&self) -> Vec<SegmentInfo> {
    self.segments.iter().cloned().collect()
  }

  pub fn encoder_in_use(&self) -> &str {
    &self.encoder_in_use
  }

  pub fn fallback_reason(&self) -> Option<&str> {
    self.fallback_reason.as_deref()
  }

  pub fn warnings(&self) -> Vec<String> {
    self.warnings.clone()
  }

  pub fn output_dir(&self) -> &Path {
    &self.config.output_dir
  }

  pub fn replay_duration(&self) -> u32 {
    self.config.replay_duration_seconds
  }

  pub fn config(&self) -> &CaptureConfig {
    &self.config
  }

  /// Change where future clips are written without interrupting the buffer.
  pub fn set_output_dir(&mut self, dir: PathBuf) {
    self.config.output_dir = dir;
  }

  /// Change the replay window without interrupting the buffer. Existing footage
  /// is pruned on the next refresh using the new window.
  pub fn set_replay_duration(&mut self, seconds: u32) {
    self.config.replay_duration_seconds = seconds.max(1);
    self.prune();
  }

  /// Drop the current session's buffer files. Used after a manual recording has
  /// been exported successfully so the next buffer starts clean.
  pub fn discard_session(&mut self) {
    self.kill_child();
    self.segments.clear();
    self.remove_session_dir();
    self.state = CaptureState::Idle;
    self.recording_started_at = None;
    self.recording_start_elapsed = 0.0;
  }

  pub fn recording_seconds(&self) -> Option<f64> {
    self
      .recording_started_at
      .map(|start| (Utc::now() - start).num_milliseconds().max(0) as f64 / 1000.0)
  }

  pub fn buffered_seconds(&self) -> f64 {
    self
      .segments
      .iter()
      .map(|s| s.duration_seconds)
      .sum::<f64>()
      .max(0.0)
  }

  pub fn start(&mut self) -> AppResult<()> {
    if matches!(
      self.state,
      CaptureState::Starting | CaptureState::Buffering | CaptureState::Recording
    ) {
      return Ok(());
    }
    self.validate_config()?;
    self.warnings.clear();
    self.fallback_reason = None;
    self.prepare_session()?;

    let requested = self.config.encoder.clone();
    let preferred_backend = self.config.capture_backend;
    let direct_gpu_capture = use_direct_gpu_capture(&self.config, &requested);
    match self.spawn_and_wait(&requested, direct_gpu_capture) {
      Ok(()) => {
        self.encoder_in_use = requested;
        return Ok(());
      }
      Err(mut first_error) => {
        self.kill_child();
        if direct_gpu_capture {
          push_warning(
            &mut self.warnings,
            "The GPU-resident capture path could not start, so Kenta is retrying WGC with a CPU frame transfer.".into(),
          );
          self.fallback_reason = Some(first_error.to_string());
          self.reset_session()?;
          match self.spawn_and_wait(&requested, false) {
            Ok(()) => {
              self.encoder_in_use = requested;
              return Ok(());
            }
            Err(download_error) => {
              self.kill_child();
              first_error = AppError::Capture(format!("{first_error} {download_error}"));
            }
          }
        }
        // Graphics Capture is the smooth path. If it cannot start, retry with
        // the older GDI grabber before giving up on the encoder.
        let used_gfx = preferred_backend != CaptureBackend::Gdi
          && resolve_backend(&self.config) == CaptureBackend::Gfx;
        if used_gfx {
          push_warning(
            &mut self.warnings,
            "Windows Graphics Capture could not start, so Kenta switched to the GDI capture path. Smoothness may be limited.".into(),
          );
          self.fallback_reason = Some(first_error.to_string());
          self.config.capture_backend = CaptureBackend::Gdi;
          self.reset_session()?;
          match self.spawn_and_wait(&requested, false) {
            Ok(()) => {
              self.encoder_in_use = requested;
              return Ok(());
            }
            Err(second_error) => {
              self.kill_child();
              return self.fallback_to_cpu(requested, format!("{first_error} {second_error}"));
            }
          }
        }
        self.fallback_to_cpu(requested, first_error.to_string())
      }
    }
  }

  /// Last-resort encoder fallback: the CPU x264 encoder almost always exists,
  /// so a hardware/driver problem does not leave the user without capture.
  fn fallback_to_cpu(&mut self, requested: String, first_error: String) -> AppResult<()> {
    if requested != "libx264" && ffmpeg::encoder_available("libx264") {
      push_warning(
        &mut self.warnings,
        format!(
          "{} was unavailable, so Kenta switched to the CPU x264 encoder.",
          encoder_display(&requested)
        ),
      );
      self.fallback_reason = Some(first_error.clone());
      self.reset_session()?;
      match self.spawn_and_wait("libx264", false) {
        Ok(()) => {
          self.encoder_in_use = "libx264".into();
          Ok(())
        }
        Err(second) => {
          self.kill_child();
          let message = format!("{first_error} {second}");
          self.state = CaptureState::Error(message.clone());
          Err(AppError::Capture(message))
        }
      }
    } else {
      self.state = CaptureState::Error(first_error.clone());
      Err(AppError::Capture(first_error))
    }
  }

  pub fn stop(&mut self) -> AppResult<()> {
    if matches!(self.state, CaptureState::Recording) {
      return Err(AppError::Capture(
        "Stop the recording before stopping capture.".into(),
      ));
    }
    let keep_session = matches!(self.state, CaptureState::Error(_));
    self.finalize_process();
    self.segments.clear();
    if !keep_session {
      self.remove_session_dir();
    }
    self.state = CaptureState::Idle;
    self.recording_started_at = None;
    Ok(())
  }

  /// Add the segment FFmpeg is still writing to the buffer. The live segment
  /// list only mentions a file once the next segment starts, so without this
  /// the newest one to two seconds are missing from every save. MPEG-TS can be
  /// probed while it is open, so its real duration is used.
  fn attach_open_segment(&mut self) {
    let Ok(entries) = std::fs::read_dir(&self.session_dir) else {
      return;
    };
    let names: Vec<String> = entries
      .flatten()
      .filter(|entry| entry.metadata().map(|meta| meta.len() > 0).unwrap_or(false))
      .map(|entry| entry.file_name().to_string_lossy().to_string())
      .collect();
    let known: Vec<String> = self
      .segments
      .iter()
      .filter_map(|segment| {
        segment
          .path
          .file_name()
          .map(|name| name.to_string_lossy().to_string())
      })
      .collect();
    let Some(name) = newest_unknown_segment(&names, &known) else {
      return;
    };
    let path = self.session_dir.join(&name);
    let Ok(duration) = ffmpeg::probe_duration(&path) else {
      return;
    };
    let start = self.segments.back().map(|s| s.end_seconds).unwrap_or(0.0);
    push_open_segment(&mut self.segments, path, start, duration);
  }

  /// Re-read the segment list and (optionally) prune footage that is older than
  /// the configured replay window. Pruning is skipped while an export is in
  /// flight so an exported segment can never be deleted underneath FFmpeg.
  pub fn refresh(&mut self, prune: bool) {
    self.check_process();
    if matches!(self.state, CaptureState::Error(_)) {
      return;
    }
    self.reload_segments();
    if prune {
      self.prune();
    }
  }

  pub fn plan_replay(&mut self, seconds: u32, source: &str) -> AppResult<ExportPlan> {
    self.refresh(true);
    if let CaptureState::Error(message) = &self.state {
      return Err(AppError::Capture(message.clone()));
    }
    if !matches!(
      self.state,
      CaptureState::Buffering | CaptureState::Recording | CaptureState::Starting
    ) {
      return Err(AppError::Capture(
        "The replay buffer is not running. Start capture first.".into(),
      ));
    }
    self.attach_open_segment();
    if self.segments.is_empty() {
      return Err(AppError::Capture(
        "The replay buffer is still filling. Wait a few seconds and try again.".into(),
      ));
    }
    let selected = select_last_seconds(&self.segments, seconds.max(1));
    if selected.is_empty() {
      return Err(AppError::Capture("No buffered footage is available yet.".into()));
    }
    Ok(ExportPlan {
      segments: selected,
      output_path: self.next_output_path(source)?,
      list_path: self.session_dir.join(format!("export_{}.txt", uuid::Uuid::new_v4())),
      source: source.to_string(),
      has_audio: self.config.has_audio(),
      width: self.config.width,
      height: self.config.height,
      frame_rate: self.config.frame_rate,
    })
  }

  pub fn start_manual_recording(&mut self) -> AppResult<()> {
    if !matches!(self.state, CaptureState::Buffering) {
      return Err(AppError::Capture(
        "The replay buffer must be running before recording.".into(),
      ));
    }
    self.refresh(true);
    if !matches!(self.state, CaptureState::Buffering) {
      return Err(AppError::Capture(
        "The replay buffer stopped before recording could start.".into(),
      ));
    }
    self.recording_start_elapsed = self
      .segments
      .back()
      .map(|segment| segment.end_seconds)
      .unwrap_or_else(|| self.buffered_seconds());
    self.recording_started_at = Some(Utc::now());
    self.state = CaptureState::Recording;
    Ok(())
  }

  /// Gracefully close the current segment, select everything recorded since
  /// `start_manual_recording`, and return an export plan. The caller restarts
  /// the buffer after a successful export.
  pub fn finish_manual_recording(&mut self) -> AppResult<ExportPlan> {
    if !matches!(self.state, CaptureState::Recording) {
      return Err(AppError::Capture("Kenta is not recording.".into()));
    }
    let start_elapsed = self.recording_start_elapsed;
    self.finalize_process();
    let selected = select_after(&self.segments, start_elapsed);
    self.state = CaptureState::Idle;
    self.recording_started_at = None;
    if selected.is_empty() {
      self.state = CaptureState::Error(
        "The recording stopped before any footage was written. Try a longer recording.".into(),
      );
      return Err(AppError::Capture(
        "The recording stopped before any footage was written.".into(),
      ));
    }
    Ok(ExportPlan {
      segments: selected,
      output_path: self.next_output_path("recording")?,
      list_path: self.session_dir.join(format!("export_{}.txt", uuid::Uuid::new_v4())),
      source: "recording".into(),
      has_audio: self.config.has_audio(),
      width: self.config.width,
      height: self.config.height,
      frame_rate: self.config.frame_rate,
    })
  }

  fn validate_config(&self) -> AppResult<()> {
    if self.config.width == 0 || self.config.height == 0 {
      return Err(AppError::Validation("Invalid capture resolution.".into()));
    }
    if self.config.frame_rate == 0 {
      return Err(AppError::Validation("Invalid frame rate.".into()));
    }
    if self.config.segment_seconds == 0 {
      return Err(AppError::Validation("Invalid segment duration.".into()));
    }
    if self.config.replay_duration_seconds == 0 {
      return Err(AppError::Validation("Invalid replay duration.".into()));
    }
    if self.config.bitrate_kbps == 0 {
      return Err(AppError::Validation("Invalid bitrate.".into()));
    }
    Ok(())
  }

  fn prepare_session(&mut self) -> AppResult<()> {
    std::fs::create_dir_all(&self.config.temp_dir)
      .map_err(|e| AppError::Capture(format!("Could not create the buffer folder: {e}")))?;
    cleanup_old_sessions(&self.config.temp_dir, 24 * 60 * 60);
    let stamp = Local::now().format("%Y%m%d_%H%M%S");
    let session = self
      .config
      .temp_dir
      .join(format!("session_{stamp}_{}", &uuid::Uuid::new_v4().to_string()[..8]));
    std::fs::create_dir_all(&session)
      .map_err(|e| AppError::Capture(format!("Could not create a buffer session: {e}")))?;
    self.session_dir = session;
    self.segment_list_path = self.session_dir.join("segments.csv");
    self.segment_list_stamp = None;
    self.segments.clear();
    self.recording_started_at = None;
    self.recording_start_elapsed = 0.0;
    Ok(())
  }

  fn reset_session(&mut self) -> AppResult<()> {
    self.remove_session_dir();
    self.prepare_session()
  }

  fn remove_session_dir(&self) {
    if !self.session_dir.as_os_str().is_empty() && self.session_dir.exists() {
      let _ = std::fs::remove_dir_all(&self.session_dir);
    }
  }

  fn spawn_and_wait(&mut self, encoder: &str, direct_gpu_capture: bool) -> AppResult<()> {
    if let Ok(mut tail) = self.stderr_tail.lock() {
      tail.clear();
    }
    let args = build_segment_args_with_gpu_mode(
      &self.config,
      &self.session_dir,
      &self.segment_list_path,
      encoder,
      direct_gpu_capture,
    )?;
    let mut command = Command::new(ffmpeg::ffmpeg());
    crate::process::hide_console(&mut command);
    let mut child = command
      .args(&args)
      .stdin(Stdio::piped())
      .stdout(Stdio::null())
      .stderr(Stdio::piped())
      .spawn()
      .map_err(|e| {
        AppError::Ffmpeg(format!(
          "FFmpeg could not be started ({e}). Install FFmpeg or place ffmpeg.exe next to Kenta.exe."
        ))
      })?;
    crate::process::contain(&child);
    if let Some(stderr) = child.stderr.take() {
      let tail = self.stderr_tail.clone();
      thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
          let trimmed = line.trim();
          if trimmed.is_empty() {
            continue;
          }
          if let Ok(mut tail) = tail.lock() {
            if tail.len() >= 15 {
              tail.pop_front();
            }
            tail.push_back(trimmed.to_string());
          }
        }
      });
    }
    self.child = Some(child);
    self.state = CaptureState::Starting;
    self.reload_segments();

    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
      if let Some(child) = self.child.as_mut() {
        match child.try_wait() {
          Ok(Some(status)) => {
            self.child = None;
            let details = self.stderr_summary();
            let message = friendly_ffmpeg_error(&details, encoder);
            let _ = status;
            return Err(AppError::Capture(message));
          }
          Ok(None) => {}
          Err(e) => return Err(AppError::Capture(format!("Could not monitor FFmpeg: {e}"))),
        }
      }
      self.reload_segments();
      if !self.segments.is_empty() || self.has_segment_file() {
        self.state = CaptureState::Buffering;
        return Ok(());
      }
      if Instant::now() >= deadline {
        // FFmpeg is alive but slow to produce the first keyframe. Treat it as
        // buffering; the UI shows 0s until a completed segment appears.
        self.state = CaptureState::Buffering;
        return Ok(());
      }
      thread::sleep(Duration::from_millis(50));
    }
  }

  fn has_segment_file(&self) -> bool {
    std::fs::read_dir(&self.session_dir)
      .ok()
      .into_iter()
      .flatten()
      .flatten()
      .any(|entry| {
        entry
          .path()
          .extension()
          .map(|ext| ext.eq_ignore_ascii_case("ts"))
          .unwrap_or(false)
          && entry.metadata().map(|m| m.len() > 0).unwrap_or(false)
      })
  }

  fn check_process(&mut self) {
    let Some(child) = self.child.as_mut() else {
      return;
    };
    match child.try_wait() {
      Ok(Some(_)) => {
        self.child = None;
        let details = self.stderr_summary();
        let message = friendly_ffmpeg_error(&details, &self.encoder_in_use);
        self.state = CaptureState::Error(message);
      }
      Ok(None) => {}
      Err(e) => {
        self.child = None;
        self.state = CaptureState::Error(format!("Could not monitor FFmpeg: {e}"));
      }
    }
  }

  fn stderr_summary(&self) -> String {
    self
      .stderr_tail
      .lock()
      .map(|tail| tail.iter().cloned().collect::<Vec<_>>().join("\n"))
      .unwrap_or_default()
  }

  fn reload_segments(&mut self) {
    let Ok(meta) = std::fs::metadata(&self.segment_list_path) else {
      return;
    };
    let stamp = meta.modified().ok().map(|modified| (modified, meta.len()));
    if stamp.is_some() && stamp == self.segment_list_stamp {
      return;
    }
    self.segment_list_stamp = stamp;
    let Ok(content) = std::fs::read_to_string(&self.segment_list_path) else {
      return;
    };
    let mut found = VecDeque::new();
    for (name, start, end) in parse_segment_list(&content) {
      let path = self.session_dir.join(name);
      let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
      if size == 0 {
        continue;
      }
      found.push_back(SegmentInfo {
        path,
        start_seconds: start,
        end_seconds: end,
        duration_seconds: (end - start).max(0.0),
      });
    }
    self.segments = found;
  }

  fn prune(&mut self) {
    let keep = self.config.replay_duration_seconds as f64 + self.config.segment_seconds as f64;
    while self.segments.len() > 1 && self.buffered_seconds() > keep {
      if let Some(oldest) = self.segments.front() {
        let path = oldest.path.clone();
        let _ = std::fs::remove_file(path);
      }
      self.segments.pop_front();
    }
  }

  fn finalize_process(&mut self) {
    if let Some(mut child) = self.child.take() {
      if let Some(stdin) = child.stdin.as_mut() {
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
      }
      let deadline = Instant::now() + Duration::from_secs(6);
      loop {
        match child.try_wait() {
          Ok(Some(_)) => break,
          Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
          _ => {
            let _ = child.kill();
            let _ = child.wait();
            break;
          }
        }
      }
      // Give the segment muxer a moment to flush its list and final file.
      thread::sleep(Duration::from_millis(120));
    }
    self.reload_segments();
  }

  fn kill_child(&mut self) {
    if let Some(mut child) = self.child.take() {
      let _ = child.kill();
      let _ = child.wait();
    }
  }

  fn next_output_path(&self, source: &str) -> AppResult<PathBuf> {
    std::fs::create_dir_all(&self.config.output_dir).map_err(|e| {
      AppError::Capture(format!(
        "Could not create the clip folder {}: {e}",
        self.config.output_dir.display()
      ))
    })?;
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    let safe_source: String = source
      .chars()
      .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
      .collect();
    let base = format!("Kenta_{stamp}_{safe_source}");
    let mut candidate = self.config.output_dir.join(format!("{base}.mp4"));
    let mut counter = 2;
    while candidate.exists() {
      candidate = self
        .config
        .output_dir
        .join(format!("{base}_{counter}.mp4"));
      counter += 1;
    }
    Ok(candidate)
  }

}

/// Build the concat arguments for a save. Kept separate so the stream mapping
/// is covered by a unit test: FFmpeg otherwise keeps only one audio stream.
pub fn build_concat_args(plan: &ExportPlan) -> Vec<String> {
  vec![
    "-hide_banner".into(),
    "-loglevel".into(),
    "error".into(),
    "-y".into(),
    "-fflags".into(),
    "+genpts".into(),
    "-f".into(),
    "concat".into(),
    "-safe".into(),
    "0".into(),
    "-i".into(),
    plan.list_path.to_string_lossy().to_string(),
    // Without an explicit map FFmpeg keeps only one stream per type, which
    // silently dropped the microphone or PC audio track from every save.
    "-map".into(),
    "0".into(),
    "-c".into(),
    "copy".into(),
    "-movflags".into(),
    "+faststart".into(),
    plan.output_path.to_string_lossy().to_string(),
  ]
}

/// Execute a previously planned export. This is intentionally a free function
/// so the capture mutex can be released while FFmpeg concatenates segments.
pub fn export_plan(plan: &ExportPlan) -> AppResult<SaveResult> {
  let mut content = String::new();
  for segment in &plan.segments {
    content.push_str(&format!("file '{}'\n", escape_concat_path(&segment.path)));
  }
  std::fs::write(&plan.list_path, content)
    .map_err(|e| AppError::Capture(format!("Could not prepare the clip: {e}")))?;

  let args = build_concat_args(plan);
  let output = ffmpeg::run_ffmpeg(&args).map_err(|e| {
    let _ = std::fs::remove_file(&plan.output_path);
    let _ = std::fs::remove_file(&plan.list_path);
    e
  })?;
  let _ = std::fs::remove_file(&plan.list_path);
  if !output.status.success() {
    let _ = std::fs::remove_file(&plan.output_path);
    let details = String::from_utf8_lossy(&output.stderr);
    return Err(AppError::Capture(format!(
      "The clip could not be finalized. {}",
      last_meaningful_line(&details)
    )));
  }

  let meta = std::fs::metadata(&plan.output_path)
    .map_err(|e| AppError::Capture(format!("The exported clip is missing: {e}")))?;
  if meta.len() == 0 {
    let _ = std::fs::remove_file(&plan.output_path);
    return Err(AppError::Capture(
      "The exported clip is empty. The buffer may have been interrupted.".into(),
    ));
  }
  let duration = match ffmpeg::probe_duration(&plan.output_path) {
    Ok(duration) => duration,
    Err(e) => {
      let _ = std::fs::remove_file(&plan.output_path);
      return Err(AppError::Capture(format!(
        "The exported clip could not be verified: {e}"
      )));
    }
  };
  Ok(SaveResult {
    path: plan.output_path.clone(),
    duration_seconds: duration,
    file_size_bytes: meta.len(),
    source: plan.source.clone(),
    has_audio: plan.has_audio,
    width: plan.width,
    height: plan.height,
    frame_rate: plan.frame_rate,
  })
}

pub fn select_last_seconds(segments: &VecDeque<SegmentInfo>, seconds: u32) -> Vec<SegmentInfo> {
  let mut selected = Vec::new();
  let mut total = 0.0;
  for segment in segments.iter().rev() {
    selected.push(segment.clone());
    total += segment.duration_seconds;
    if total >= seconds as f64 {
      break;
    }
  }
  selected.reverse();
  selected
}

pub fn select_after(segments: &VecDeque<SegmentInfo>, start_seconds: f64) -> Vec<SegmentInfo> {
  segments
    .iter()
    .filter(|segment| segment.end_seconds > start_seconds + 0.01)
    .cloned()
    .collect()
}

/// Parse FFmpeg's `-segment_list_type csv` output. Quoted filenames are
/// supported so temporary folders containing commas do not break exports.
pub fn parse_segment_list(content: &str) -> Vec<(String, f64, f64)> {
  let mut result = Vec::new();
  for line in content.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    let fields = split_csv(line);
    if fields.len() < 3 {
      continue;
    }
    let Ok(start) = fields[1].trim().parse::<f64>() else {
      continue;
    };
    let Ok(end) = fields[2].trim().parse::<f64>() else {
      continue;
    };
    if end <= start {
      continue;
    }
    result.push((fields[0].clone(), start, end));
  }
  result
}

fn split_csv(line: &str) -> Vec<String> {
  let mut fields = Vec::new();
  let mut current = String::new();
  let mut quoted = false;
  let mut chars = line.chars().peekable();
  while let Some(c) = chars.next() {
    match c {
      '"' if quoted && chars.peek() == Some(&'"') => {
        current.push('"');
        chars.next();
      }
      '"' => quoted = !quoted,
      ',' if !quoted => {
        fields.push(current.clone());
        current.clear();
      }
      _ => current.push(c),
    }
  }
  fields.push(current);
  fields
}

pub fn encoder_display(name: &str) -> &str {
  match name {
    "h264_nvenc" => "NVIDIA NVENC",
    "hevc_nvenc" => "NVIDIA NVENC HEVC",
    "h264_amf" => "AMD AMF",
    "hevc_amf" => "AMD AMF HEVC",
    "h264_qsv" => "Intel Quick Sync",
    "hevc_qsv" => "Intel Quick Sync HEVC",
    "libx264" => "CPU x264",
    "libx265" => "CPU x265",
    other => other,
  }
}

pub fn preset_for(encoder: &str, quality: &str) -> &'static str {
  match encoder {
    "libx264" | "libx265" => match quality {
      "performance" => "veryfast",
      "quality" => "slow",
      _ => "medium",
    },
    "h264_nvenc" | "hevc_nvenc" => match quality {
      "performance" => "p3",
      "quality" => "p7",
      _ => "p5",
    },
    "h264_amf" | "hevc_amf" => match quality {
      "performance" => "speed",
      "quality" => "quality",
      _ => "balanced",
    },
    _ => "medium",
  }
}

/// Encoder preset for live capture. This is deliberately faster than the
/// offline editor preset: a replay buffer must encode in real time, and a
/// dropped frame is more visible than a slightly larger file.
pub fn capture_preset_for(encoder: &str, quality: &str) -> &'static str {
  match encoder {
    "libx264" | "libx265" => match quality {
      "performance" => "ultrafast",
      // x264 at 1080p120 already drops frames at `fast`; `faster` is the
      // slowest CPU preset that keeps a real-time buffer smooth.
      "quality" => "faster",
      _ => "veryfast",
    },
    "h264_nvenc" | "hevc_nvenc" => match quality {
      "performance" => "p3",
      // Keep the existing quality tier on p6: it is the measured preset that
      // retains the desired image quality while sustaining high-refresh input.
      "quality" => "p6",
      _ => "p4",
    },
    "h264_amf" | "hevc_amf" => match quality {
      "performance" => "speed",
      "quality" => "quality",
      _ => "balanced",
    },
    "h264_qsv" | "hevc_qsv" => match quality {
      "performance" => "veryfast",
      "quality" => "medium",
      _ => "fast",
    },
    _ => "medium",
  }
}

/// Highest QP rate control may use. A ceiling is what stops difficult frames
/// (fast motion, particles, camera turns) from dissolving into blocks while the
/// rest of the clip looks fine.
pub fn capture_qp_max(quality: &str) -> u32 {
  match quality {
    "performance" => 38,
    "quality" => 28,
    _ => 32,
  }
}

/// Lowest QP rate control may use, i.e. how many bits an easy frame is allowed
/// to waste. Measured on a 1080p60 desktop with a 22 Mbps target: a floor of 1
/// produced 37 Mbps, a floor of 10 produced 22.9 Mbps, and no floor at all
/// produced 13.9 Mbps. QP 10 already looks identical to the source in 8-bit, so
/// the higher floors buy nothing a viewer can see.
pub fn capture_qp_min(quality: &str) -> u32 {
  match quality {
    "performance" => 16,
    "quality" => 10,
    _ => 12,
  }
}

/// NVENC first-pass mode. The full-resolution first pass is the archiving
/// setting: it measures every frame before the second pass spends bits on it.
fn nvenc_multipass(quality: &str) -> &'static str {
  match quality {
    "performance" => "disabled",
    "quality" => "fullres",
    _ => "qres",
  }
}

/// Lookahead depth in frames. NVENC's recording recommendation asks for it: the
/// encoder buffers this many frames, measures their complexity, and spreads the
/// bit budget accordingly. A replay buffer has no viewer waiting, so the added
/// delay costs nothing.
fn nvenc_lookahead(quality: &str) -> u32 {
  match quality {
    "performance" => 0,
    "quality" => 20,
    _ => 10,
  }
}

/// Pixel format for software frames handed to the encoder. The direct WGC/NVENC
/// path uses `d3d11` separately so the capture texture stays on the GPU.
pub fn capture_pixel_format(encoder: &str) -> &'static str {
  match encoder {
    "h264_nvenc" | "hevc_nvenc" => "bgra",
    _ => "yuv420p",
  }
}

/// Video encoder arguments for the replay buffer.
///
/// These follow the NVENC recording/archiving profile, not a streaming or
/// low-latency profile: B-frames, both adaptive-quantisation modes and a
/// quality-bound rate control are all acceptable because nothing waits for the
/// frames in real time.
///
/// `-cq` is deliberately absent. Measured on this FFmpeg build with a static
/// 1080p60 desktop, `-b:v 12000k -rc vbr -cq 17` produced 41 Mbps while still
/// letting QP swing between 19 and 29; the same clip with VBR and a QP ceiling
/// held the requested bitrate and encoded 3.5x faster than real time.
pub fn capture_encoder_args(encoder: &str, quality: &str, bitrate_kbps: u32) -> Vec<String> {
  let mut args: Vec<String> = vec!["-b:v".into(), format!("{bitrate_kbps}k")];
  match encoder {
    "h264_nvenc" | "hevc_nvenc" => {
      args.extend([
        "-preset".into(),
        capture_preset_for(encoder, quality).into(),
        "-tune".into(),
        "hq".into(),
        "-rc".into(),
        "vbr".into(),
        "-qmin".into(),
        capture_qp_min(quality).to_string(),
        "-qmax".into(),
        capture_qp_max(quality).to_string(),
        "-multipass".into(),
        nvenc_multipass(quality).into(),
        "-bf".into(),
        "3".into(),
        "-b_ref_mode".into(),
        "middle".into(),
        // NVENC's recording table asks for a very large VBV buffer (four
        // seconds) and both rate bounds, so a hard scene change is not squeezed
        // into the next few frames.
        "-maxrate".into(),
        format!("{}k", bitrate_kbps * 3 / 2),
        "-bufsize".into(),
        format!("{}k", bitrate_kbps * 4),
        "-rc-lookahead".into(),
        nvenc_lookahead(quality).to_string(),
        "-spatial-aq".into(),
        "1".into(),
        "-temporal-aq".into(),
        "1".into(),
        "-profile".into(),
        "high".into(),
      ]);
    }
    "h264_amf" | "hevc_amf" => {
      args.extend([
        "-quality".into(),
        capture_preset_for(encoder, quality).into(),
        "-rc".into(),
        "vbr_peak".into(),
      ]);
    }
    "h264_qsv" | "hevc_qsv" => {
      args.extend([
        "-preset".into(),
        capture_preset_for(encoder, quality).into(),
      ]);
    }
    _ => {
      args.extend([
        "-preset".into(),
        capture_preset_for(encoder, quality).into(),
      ]);
      if encoder == "libx264" || encoder == "libx265" {
        // B-frames and reference frames are the cheapest real quality gain a
        // CPU encoder has. `-tune zerolatency` removed them; for a replay
        // buffer nothing waits for the frames, so that trade is not needed.
        args.extend([
          "-bf".into(),
          "3".into(),
          "-refs".into(),
          "4".into(),
          "-threads".into(),
          capture_threads().to_string(),
        ]);
      }
    }
  }
  args
}

/// Bits per pixel of encoded video for each quality tier. Gameplay is harder
/// than a static desktop, so these are higher than a generic screen recorder.
fn bits_per_pixel(quality: &str) -> f64 {
  match quality {
    "performance" => 0.07,
    "quality" => 0.18,
    _ => 0.10,
  }
}

/// NVENC constant-quality target for each tier. Lower is better quality. The
/// quality tier gets real detail instead of the old one-size-fits-all 23.
pub fn quality_cq(quality: &str) -> u32 {
  match quality {
    "performance" => 25,
    "quality" => 17,
    _ => 22,
  }
}

/// Frame-thread count for the CPU encoder. x264 sizes its default pool from
/// the logical core count (1.5 threads per core), and every frame thread keeps
/// its own frame buffers. On a 20-thread machine that alone added hundreds of
/// megabytes for no real-time benefit: 1080p120 still encodes faster than the
/// capture rate with eight threads. The cap is a throughput setting, not a
/// memory limit; slower machines simply use fewer threads.
fn capture_threads_for(logical_cores: usize) -> usize {
  logical_cores.clamp(1, 8)
}

fn capture_threads() -> usize {
  std::thread::available_parallelism()
    .map(|count| capture_threads_for(count.get()))
    .unwrap_or(4)
}

/// A bitrate that keeps motion clean at the requested size and frame rate.
/// This is a starting point, not a cap: users can still type any value.
pub fn recommended_bitrate_kbps(width: u32, height: u32, frame_rate: u32, quality: &str) -> u32 {
  let pixels_per_second = (width.max(16) as f64)
    * (height.max(16) as f64)
    * (frame_rate.max(1) as f64);
  let kbps = (pixels_per_second * bits_per_pixel(quality) / 1000.0).round() as u32;
  kbps.clamp(2_000, 100_000)
}

/// Resolve `Auto` once per capture attempt. The caller can force GDI after a
/// failed Graphics Capture start.
pub fn resolve_backend(config: &CaptureConfig) -> CaptureBackend {
  match config.capture_backend {
    CaptureBackend::Auto => {
      if ffmpeg::filter_available("gfxcapture") {
        CaptureBackend::Gfx
      } else {
        CaptureBackend::Gdi
      }
    }
    forced => forced,
  }
}

fn is_nvenc_encoder(encoder: &str) -> bool {
  matches!(encoder, "h264_nvenc" | "hevc_nvenc")
}

fn use_direct_gpu_capture(config: &CaptureConfig, encoder: &str) -> bool {
  resolve_backend(config) == CaptureBackend::Gfx && is_nvenc_encoder(encoder)
}

const WGC_MONOTONIC_PTS_FILTER: &str =
  "setpts=if(eq(N\\,0)\\,PTS\\,max(PTS\\,PREV_OUTPTS+ceil(1/(90000*TB))))";

fn gfxcapture_source(config: &CaptureConfig) -> String {
  format!(
    "gfxcapture=monitor_idx={}:max_framerate={}:capture_cursor=1:output_fmt=bgra:resize_mode=scale:width={}:height={}",
    config.monitor_index.unwrap_or(0),
    config.frame_rate,
    config.width,
    config.height
  )
}

pub fn build_segment_args(
  config: &CaptureConfig,
  session_dir: &Path,
  segment_list: &Path,
  encoder: &str,
) -> AppResult<Vec<String>> {
  build_segment_args_with_gpu_mode(
    config,
    session_dir,
    segment_list,
    encoder,
    use_direct_gpu_capture(config, encoder),
  )
}

fn build_segment_args_with_gpu_mode(
  config: &CaptureConfig,
  session_dir: &Path,
  segment_list: &Path,
  encoder: &str,
  direct_gpu_capture: bool,
) -> AppResult<Vec<String>> {
  // Each source becomes its own stream with a title. The editor identifies a
  // track from that title, so the sources must not be mixed here: an `amix`
  // would destroy the information before the file even exists.
  let mut audio_sources: Vec<(String, &'static str)> = Vec::new();
  if config.mic_enabled {
    if let Some(device) = config.mic_device.as_ref().filter(|d| !d.trim().is_empty()) {
      audio_sources.push((device.clone(), "Microphone"));
    }
  }
  if config.desktop_audio_enabled {
    if let Some(device) = config
      .desktop_audio_device
      .as_ref()
      .filter(|d| !d.trim().is_empty())
    {
      // Opening one device twice fails, so when both settings point at the same
      // device it is recorded once and labelled with what it really contains.
      match audio_sources.iter_mut().find(|(existing, _)| existing == device) {
        Some((_, title)) => *title = "Mixed Audio",
        None => audio_sources.push((device.clone(), "PC Audio")),
      }
    }
  }

  let mut args: Vec<String> = vec![
    "-hide_banner".into(),
    "-loglevel".into(),
    "error".into(),
    "-y".into(),
  ];
  let backend = resolve_backend(config);
  let direct_gpu_capture =
    direct_gpu_capture && backend == CaptureBackend::Gfx && is_nvenc_encoder(encoder);
  let audio_input_offset = if direct_gpu_capture { 0 } else { 1 };
  match backend {
    CaptureBackend::Gfx if direct_gpu_capture => {
      // Binding WGC and NVENC to the same NVIDIA D3D11 device lets NVENC
      // register the capture texture directly. The complex graph is required
      // here: `-f lavfi -i gfxcapture=...` creates its own device and ignores
      // the CLI filter device, which can leave capture and encoding on
      // different adapters.
      args.extend([
        "-init_hw_device".into(),
        "d3d11va=gfx:,vendor_id=0x10de".into(),
        "-filter_hw_device".into(),
        "gfx".into(),
        "-filter_complex".into(),
        format!(
          "{}[captured];[captured]{}[capture_video]",
          gfxcapture_source(config),
          WGC_MONOTONIC_PTS_FILTER
        ),
      ]);
    }
    CaptureBackend::Gfx => {
      // Windows Graphics Capture delivers frames at the display refresh rate.
      // The source is scaled to the requested output size instead of being
      // cropped, which is what the resolution presets promise.
      args.push("-f".into());
      args.push("lavfi".into());
      args.push("-i".into());
      args.push(gfxcapture_source(config));
    }
    CaptureBackend::Auto | CaptureBackend::Gdi => {
      args.push("-f".into());
      args.push("gdigrab".into());
      args.push("-framerate".into());
      args.push(config.frame_rate.to_string());
      if let (Some(x), Some(y)) = (config.monitor_offset_x, config.monitor_offset_y) {
        args.push("-offset_x".into());
        args.push(x.to_string());
        args.push("-offset_y".into());
        args.push(y.to_string());
      }
      args.push("-video_size".into());
      args.push(format!("{}x{}", config.width, config.height));
      args.push("-i".into());
      args.push("desktop".into());
    }
  }
  for (device, _) in &audio_sources {
    args.push("-f".into());
    args.push("dshow".into());
    // The default one-second dshow buffer makes FFmpeg block on audio. With
    // two devices open that collapsed a 120 fps capture to ~57 unique fps.
    // A short buffer keeps the audio input responsive while video retains its
    // capture timestamps.
    args.push("-audio_buffer_size".into());
    args.push("50".into());
    args.push("-i".into());
    args.push(format!("audio={device}"));
  }

  args.push("-map".into());
  args.push(if direct_gpu_capture {
    "[capture_video]".into()
  } else {
    "0:v:0".into()
  });
  for index in 0..audio_sources.len() {
    args.push("-map".into());
    args.push(format!("{}:a:0", index + audio_input_offset));
  }
  for (index, (_, title)) in audio_sources.iter().enumerate() {
    args.push(format!("-metadata:s:a:{index}"));
    args.push(format!("title={title}"));
  }

  if backend == CaptureBackend::Gfx && !direct_gpu_capture {
    // Fallback and non-NVENC encoders download the D3D11 frame once. Timestamps
    // are made strictly monotonic by at most one MPEG-TS tick; every acquired
    // frame is kept and its original QPC time is otherwise preserved.
    args.push("-vf".into());
    args.push(format!(
      "{WGC_MONOTONIC_PTS_FILTER},hwdownload,format=bgra"
    ));
  }

  args.push("-c:v".into());
  args.push(encoder.to_string());
  args.extend(capture_encoder_args(
    encoder,
    &config.quality_preset,
    config.bitrate_kbps,
  ));
  args.push("-pix_fmt".into());
  args.push(if direct_gpu_capture {
    "d3d11".into()
  } else {
    capture_pixel_format(encoder).into()
  });
  if !audio_sources.is_empty() {
    args.push("-c:a".into());
    args.push("aac".into());
    args.push("-b:a".into());
    args.push("160k".into());
    args.push("-ar".into());
    args.push(config.audio_sample_rate.to_string());
    args.push("-ac".into());
    args.push("2".into());
  }

  let keyframe_interval = (config.frame_rate * config.segment_seconds).max(1);
  args.push("-g".into());
  args.push(keyframe_interval.to_string());
  args.push("-keyint_min".into());
  args.push(keyframe_interval.to_string());
  args.push("-sc_threshold".into());
  args.push("0".into());
  args.push("-force_key_frames".into());
  args.push(format!(
    "expr:gte(t,n_forced*{})",
    config.segment_seconds
  ));
  // Preserve the actual WGC timestamps and emit each acquired frame exactly
  // once. The setpts filter above adjusts only equal/backwards values by the
  // minimum MPEG-TS tick, avoiding CFR's duplicated frames.
  args.push("-fps_mode".into());
  args.push("passthrough".into());
  if backend == CaptureBackend::Gfx {
    // WGC reports SystemRelativeTime in 100 ns QPC units. Keep that precision
    // through the encoder so output time-base conversion cannot merge frames.
    args.push("-enc_time_base".into());
    args.push("1:10000000".into());
  }
  args.push("-f".into());
  args.push("segment".into());
  args.push("-segment_time".into());
  args.push(config.segment_seconds.to_string());
  args.push("-reset_timestamps".into());
  args.push("1".into());
  // MPEG-TS, not MP4: an MP4 that FFmpeg is still writing has no `moov` index
  // and cannot be read, so the newest segment (up to 2 s) was unusable and
  // every save lost it. A measured run of this exact command line left the open
  // TS segment readable with 1.7 s of decodable frames, and concatenating it
  // with `-c copy` produced a file whose frame numbers ran 0,1,2,... with no
  // gap. Segments are temporary; the saved clip is still MP4.
  args.push("-segment_format".into());
  args.push("mpegts".into());
  args.push("-segment_list".into());
  args.push(segment_list.to_string_lossy().to_string());
  args.push("-segment_list_type".into());
  args.push("csv".into());
  args.push("-segment_list_flags".into());
  args.push("+live".into());
  args.push(session_dir.join("seg_%06d.ts").to_string_lossy().to_string());
  Ok(args)
}

/// Newest `.ts` segment in `entries` that the live segment list has not reported
/// yet. Names are zero padded, so the string order is the recording order.
pub fn newest_unknown_segment(entries: &[String], known: &[String]) -> Option<String> {
  entries
    .iter()
    .filter(|name| name.to_ascii_lowercase().ends_with(".ts"))
    .filter(|name| !known.contains(name))
    .max()
    .cloned()
}

/// Append the open segment to the buffer. A duration of zero means FFmpeg has
/// not written a frame into it yet, and it is left out.
pub fn push_open_segment(
  segments: &mut VecDeque<SegmentInfo>,
  path: PathBuf,
  fallback_start: f64,
  duration: f64,
) {
  if duration <= 0.05 {
    return;
  }
  if segments.iter().any(|segment| segment.path == path) {
    return;
  }
  let start = segments
    .back()
    .map(|segment| segment.end_seconds)
    .unwrap_or(fallback_start);
  segments.push_back(SegmentInfo {
    path,
    start_seconds: start,
    end_seconds: start + duration,
    duration_seconds: duration,
  });
}

fn friendly_ffmpeg_error(details: &str, encoder: &str) -> String {
  let lower = details.to_ascii_lowercase();
  if lower.contains("nvcuda") || lower.contains("nvenc") || lower.contains("cuda") {
    return "The NVIDIA encoder could not start. Update the NVIDIA driver or choose another encoder in Settings.".into();
  }
  if lower.contains("amf") || lower.contains("amd") {
    return "The AMD encoder could not start. Update the AMD driver or choose another encoder in Settings.".into();
  }
  if lower.contains("dshow") || lower.contains("audio") || lower.contains("device") {
    return "An audio device could not be opened. Choose a different device in Settings or turn audio off.".into();
  }
  if lower.contains("error opening input") || lower.contains("gdigrab") || lower.contains("gfxcapture") {
    return "Windows desktop capture could not start. Try a smaller resolution or a different monitor.".into();
  }
  let line = last_meaningful_line(details);
  if line.is_empty() {
    format!(
      "FFmpeg stopped unexpectedly while starting the {} encoder.",
      encoder_display(encoder)
    )
  } else {
    format!("FFmpeg could not start capture: {line}")
  }
}

fn last_meaningful_line(details: &str) -> String {
  details
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .next_back()
    .unwrap_or("")
    .chars()
    .take(240)
    .collect()
}

fn cleanup_old_sessions(base: &Path, max_age_seconds: u64) {
  let Ok(entries) = std::fs::read_dir(base) else {
    return;
  };
  let now = std::time::SystemTime::now();
  for entry in entries.flatten() {
    let path = entry.path();
    if !path.is_dir() {
      continue;
    }
    if !is_session_dir(&path) {
      continue;
    }
    let old = entry
      .metadata()
      .and_then(|meta| meta.modified())
      .ok()
      .and_then(|modified| now.duration_since(modified).ok())
      .map(|age| age.as_secs() > max_age_seconds)
      .unwrap_or(false);
    if old {
      let _ = std::fs::remove_dir_all(path);
    }
  }
}

/// Remove every replay session directory. Called once at startup, before this
/// process creates its own session. With the single-instance guard in place,
/// any session on disk at that moment belongs to a previous run that did not
/// shut down cleanly. Returns the number of directories removed.
pub fn cleanup_stale_sessions(base: &Path) -> usize {
  let Ok(entries) = std::fs::read_dir(base) else {
    return 0;
  };
  let mut removed = 0;
  for entry in entries.flatten() {
    let path = entry.path();
    if path.is_dir() && is_session_dir(&path) && std::fs::remove_dir_all(&path).is_ok() {
      removed += 1;
    }
  }
  removed
}

fn is_session_dir(path: &Path) -> bool {
  path
    .file_name()
    .map(|name| name.to_string_lossy().starts_with("session_"))
    .unwrap_or(false)
}

impl Drop for CaptureEngine {
  fn drop(&mut self) {
    let keep_session = matches!(self.state, CaptureState::Recording);
    self.finalize_process();
    if !keep_session {
      self.remove_session_dir();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn segment(name: &str, start: f64, end: f64) -> SegmentInfo {
    SegmentInfo {
      path: PathBuf::from(name),
      start_seconds: start,
      end_seconds: end,
      duration_seconds: end - start,
    }
  }

  fn buffer() -> VecDeque<SegmentInfo> {
    VecDeque::from(vec![
      segment("a.mp4", 0.0, 2.0),
      segment("b.mp4", 2.0, 4.0),
      segment("c.mp4", 4.0, 6.0),
      segment("d.mp4", 6.0, 8.0),
    ])
  }

  #[test]
  fn save_replay_errors_when_empty() {
    let td = std::env::temp_dir().join(format!("kenta_test_{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&td);
    let mut engine = CaptureEngine::new(CaptureConfig {
      temp_dir: td.clone(),
      output_dir: td.clone(),
      replay_duration_seconds: 60,
      segment_seconds: 2,
      ..Default::default()
    });
    let err = engine.plan_replay(30, "replay").unwrap_err();
    assert!(err.to_string().contains("not running"));
  }

  #[test]
  fn config_defaults_are_sane() {
    let c = CaptureConfig::default();
    assert!(c.frame_rate > 0);
    assert!(c.bitrate_kbps > 0);
    assert_eq!(c.segment_seconds, 2);
    assert!(c.replay_duration_seconds > 0);
    assert_eq!(c.encoder, "libx264");
  }

  #[test]
  fn selects_last_seconds_in_chronological_order() {
    let selected = select_last_seconds(&buffer(), 5);
    assert_eq!(selected.len(), 3);
    assert_eq!(selected[0].path, PathBuf::from("b.mp4"));
    assert_eq!(selected[2].path, PathBuf::from("d.mp4"));
  }

  #[test]
  fn selects_all_when_request_exceeds_buffer() {
    let selected = select_last_seconds(&buffer(), 60);
    assert_eq!(selected.len(), 4);
  }

  #[test]
  fn selects_manual_segments_after_start() {
    let selected = select_after(&buffer(), 3.0);
    assert_eq!(selected.len(), 3);
    assert_eq!(selected[0].path, PathBuf::from("b.mp4"));
  }

  #[test]
  fn parses_segment_csv() {
    let parsed = parse_segment_list("seg_000000.mp4,0.000000,2.000000\nseg_000001.mp4,2.0,4.0\n");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[1].0, "seg_000001.mp4");
    assert_eq!(parsed[1].2, 4.0);
  }

  #[test]
  fn parses_quoted_segment_csv() {
    let parsed = parse_segment_list("\"seg,one.mp4\",0,2\n");
    assert_eq!(parsed[0].0, "seg,one.mp4");
  }

  #[test]
  fn builds_cpu_args_with_audio() {
    let config = CaptureConfig {
      mic_enabled: true,
      mic_device: Some("Microphone (USB)".into()),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-c:v libx264"));
    // The default preset is now quality, so CPU capture uses `faster`.
    assert!(joined.contains("-preset faster"));
    // B-frames are no longer thrown away for latency nobody consumes.
    assert!(joined.contains("-bf 3"));
    assert!(joined.contains("-refs 4"));
    assert!(joined.contains("audio=Microphone (USB)"));
    assert!(joined.contains("-map 1:a:0"));
    assert!(joined.contains("-segment_list_flags +live"));
    assert!(joined.contains("-force_key_frames expr:gte(t,n_forced*2)"));
    // Preserve the real timestamps and frame count rather than forcing CFR.
    assert!(joined.contains("-fps_mode passthrough"));
    assert!(!joined.contains("-r 60"));
  }

  #[test]
  fn cpu_capture_drops_the_low_latency_tune() {
    let args = build_segment_args(
      &CaptureConfig::default(),
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(!joined.contains("zerolatency"));
  }

  #[test]
  fn nvenc_uses_the_recording_profile_not_a_streaming_one() {
    let args = capture_encoder_args("h264_nvenc", "quality", 22_000);
    let joined = args.join(" ");
    assert!(joined.contains("-b:v 22000k"));
    assert!(joined.contains("-rc vbr"));
    assert!(joined.contains("-qmax 28"));
    assert!(joined.contains("-qmin 10"));
    assert!(joined.contains("-bf 3"));
    assert!(joined.contains("-b_ref_mode middle"));
    assert!(joined.contains("-multipass fullres"));
    // Recording/archiving rate control: a four-second VBV and both bounds.
    assert!(joined.contains("-maxrate 33000k"));
    assert!(joined.contains("-bufsize 88000k"));
    assert!(joined.contains("-rc-lookahead 20"));
    assert!(joined.contains("-spatial-aq 1"));
    assert!(joined.contains("-temporal-aq 1"));
    assert!(joined.contains("-tune hq"));
    // -cq silently overrides the bitrate target on this FFmpeg build: a
    // 12 Mbps request produced 41 Mbps on a static desktop. It must not return.
    assert!(!joined.contains("-cq"));
  }

  #[test]
  fn software_capture_pixel_formats_are_encoder_appropriate() {
    assert_eq!(capture_pixel_format("h264_nvenc"), "bgra");
    assert_eq!(capture_pixel_format("hevc_nvenc"), "bgra");
    assert_eq!(capture_pixel_format("libx264"), "yuv420p");

    assert_eq!(capture_pixel_format("libx264"), "yuv420p");
  }

  #[test]
  fn qp_ceiling_tightens_as_quality_rises() {
    assert!(capture_qp_max("quality") < capture_qp_max("balanced"));
    assert!(capture_qp_max("balanced") < capture_qp_max("performance"));
    // A floor of 1 measured a 68% bitrate overshoot on easy frames.
    assert_eq!(capture_qp_min("quality"), 10);
    assert!(capture_qp_min("quality") < capture_qp_min("performance"));
    assert!(capture_qp_min("quality") < capture_qp_max("quality"));
  }

  #[test]
  fn builds_nvenc_args_without_audio() {
    let config = CaptureConfig {
      encoder: "h264_nvenc".into(),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "h264_nvenc",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-c:v h264_nvenc"));
    assert!(joined.contains("-preset p6"));
    assert!(joined.contains("-b:v 22000k"));
    // Hardware encoders manage their own buffers; the CPU-only latency flags
    // must not leak into their argument list.
    assert!(!joined.contains("-tune zerolatency"));
    assert!(!joined.contains("-threads"));
    assert!(!joined.contains("-c:a aac"));
  }

  #[test]
  fn cpu_capture_bounds_encoder_threads() {
    // x264's default pool scales with logical cores and was the replay
    // buffer's largest memory consumer on a high-core machine.
    assert_eq!(capture_threads_for(0), 1);
    assert_eq!(capture_threads_for(1), 1);
    assert_eq!(capture_threads_for(4), 4);
    assert_eq!(capture_threads_for(8), 8);
    assert_eq!(capture_threads_for(20), 8);

    let args = build_segment_args(
      &CaptureConfig::default(),
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let index = args.iter().position(|arg| arg == "-threads").unwrap();
    let threads: usize = args[index + 1].parse().unwrap();
    assert!((1..=8).contains(&threads));
  }

  #[test]
  fn keeps_pc_audio_and_microphone_as_separate_tagged_streams() {
    let config = CaptureConfig {
      mic_enabled: true,
      mic_device: Some("Mic".into()),
      desktop_audio_enabled: true,
      desktop_audio_device: Some("Stereo Mix".into()),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let joined = args.join(" ");
    // Mixing at record time would destroy the source identity the editor needs.
    assert!(!joined.contains("amix"));
    assert!(joined.contains("-map 1:a:0"));
    assert!(joined.contains("-map 2:a:0"));
    assert!(joined.contains("-metadata:s:a:0 title=Microphone"));
    assert!(joined.contains("-metadata:s:a:1 title=PC Audio"));
    // A long dshow buffer starves the video pipeline when two devices are open.
    assert_eq!(joined.matches("-audio_buffer_size 50").count(), 2);
  }

  #[test]
  fn tags_a_lone_desktop_stream_as_pc_audio() {
    let config = CaptureConfig {
      desktop_audio_enabled: true,
      desktop_audio_device: Some("Stereo Mix".into()),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-map 1:a:0"));
    assert!(joined.contains("-metadata:s:a:0 title=PC Audio"));
    assert!(!joined.contains("-map 2:a:0"));
  }

  #[test]
  fn labels_one_device_shared_by_both_sources_as_mixed() {
    let config = CaptureConfig {
      mic_enabled: true,
      mic_device: Some("Same Device".into()),
      desktop_audio_enabled: true,
      desktop_audio_device: Some("Same Device".into()),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let joined = args.join(" ");
    // Opening one device twice fails, so it is recorded once and labelled
    // honestly instead of pretending the sources are separate.
    assert_eq!(joined.matches("audio=Same Device").count(), 1);
    assert!(!joined.contains("-map 2:a:0"));
    assert!(joined.contains("-metadata:s:a:0 title=Mixed Audio"));
  }

  #[test]
  fn maps_quality_presets_per_encoder() {
    assert_eq!(preset_for("libx264", "performance"), "veryfast");
    assert_eq!(preset_for("libx264", "balanced"), "medium");
    assert_eq!(preset_for("libx264", "quality"), "slow");
    assert_eq!(preset_for("h264_nvenc", "quality"), "p7");
    assert_eq!(preset_for("h264_amf", "balanced"), "balanced");
  }

  #[test]
  fn quality_cq_gets_better_as_the_tier_rises() {
    assert_eq!(quality_cq("performance"), 25);
    assert_eq!(quality_cq("balanced"), 22);
    assert_eq!(quality_cq("quality"), 17);
    assert!(quality_cq("quality") < quality_cq("balanced"));
  }

  #[test]
  fn capture_presets_favor_real_time_encoding() {
    assert_eq!(capture_preset_for("libx264", "performance"), "ultrafast");
    assert_eq!(capture_preset_for("libx264", "balanced"), "veryfast");
    assert_eq!(capture_preset_for("libx264", "quality"), "faster");
    assert_eq!(capture_preset_for("h264_nvenc", "performance"), "p3");
    assert_eq!(capture_preset_for("h264_nvenc", "balanced"), "p4");
    assert_eq!(capture_preset_for("h264_nvenc", "quality"), "p6");
    assert_eq!(capture_preset_for("h264_qsv", "balanced"), "fast");
  }

  #[test]
  fn recommended_bitrate_scales_with_pixels_and_frame_rate() {
    let hd60 = recommended_bitrate_kbps(1920, 1080, 60, "balanced");
    let hd120 = recommended_bitrate_kbps(1920, 1080, 120, "balanced");
    let perf = recommended_bitrate_kbps(1920, 1080, 120, "performance");
    let quality = recommended_bitrate_kbps(1920, 1080, 120, "quality");
    assert_eq!(hd60, 12_442);
    assert_eq!(hd120, 24_883);
    assert_eq!(quality, 44_790);
    assert!(perf < hd120 && hd120 < quality);
    // The clamp keeps absurd requests inside the settings range.
    assert_eq!(recommended_bitrate_kbps(16, 16, 1, "performance"), 2_000);
    assert_eq!(recommended_bitrate_kbps(7680, 4320, 240, "quality"), 100_000);
  }

  #[test]
  fn gfx_nvenc_uses_nvidia_d3d11_textures_without_cpu_download() {
    let config = CaptureConfig {
      capture_backend: CaptureBackend::Gfx,
      monitor_index: Some(2),
      width: 2560,
      height: 1440,
      frame_rate: 120,
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "h264_nvenc",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-init_hw_device d3d11va=gfx:,vendor_id=0x10de"));
    assert!(joined.contains("-filter_hw_device gfx"));
    assert!(joined.contains("-filter_complex"));
    assert!(joined.contains("gfxcapture=monitor_idx=2"));
    assert!(joined.contains("max_framerate=120"));
    assert!(joined.contains("resize_mode=scale"));
    assert!(joined.contains("width=2560:height=1440"));
    assert!(joined.contains("setpts=if(eq(N\\,0)"));
    assert!(joined.contains("-pix_fmt d3d11"));
    assert!(joined.contains("-enc_time_base 1:10000000"));
    assert!(joined.contains("-fps_mode passthrough"));
    assert!(!joined.contains("-f lavfi"));
    assert!(!joined.contains("hwdownload"));
    assert!(!joined.contains("-r 120"));
    assert!(!joined.contains("gdigrab"));
  }

  #[test]
  fn gfx_nvenc_falls_back_to_owned_cpu_frames_when_direct_path_is_unavailable() {
    let config = CaptureConfig {
      capture_backend: CaptureBackend::Gfx,
      ..Default::default()
    };
    let args = build_segment_args_with_gpu_mode(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "h264_nvenc",
      false,
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-f lavfi"));
    assert!(joined.contains("hwdownload,format=bgra"));
    assert!(joined.contains("-pix_fmt bgra"));
    assert!(joined.contains("-fps_mode passthrough"));
    assert!(!joined.contains("-init_hw_device"));
    assert!(!joined.contains("-filter_complex"));
  }

  #[test]
  fn gpu_capture_keeps_audio_input_indexes_after_the_complex_video_source() {
    let config = CaptureConfig {
      capture_backend: CaptureBackend::Gfx,
      mic_enabled: true,
      mic_device: Some("Microphone (USB)".into()),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "h264_nvenc",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-map [capture_video]"));
    assert!(joined.contains("-map 0:a:0"));
    assert!(joined.contains("-metadata:s:a:0 title=Microphone"));
  }

  #[test]
  fn gdi_backend_keeps_the_compatibility_grabber() {
    let config = CaptureConfig {
      capture_backend: CaptureBackend::Gdi,
      monitor_offset_x: Some(1920),
      monitor_offset_y: Some(0),
      ..Default::default()
    };
    let args = build_segment_args(
      &config,
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "libx264",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-f gdigrab"));
    assert!(joined.contains("-offset_x 1920"));
    assert!(joined.contains("-offset_y 0"));
    assert!(!joined.contains("gfxcapture"));
    assert!(!joined.contains("hwdownload"));
  }

  #[test]
  fn forced_backends_bypass_detection() {
    let mut config = CaptureConfig::default();
    config.capture_backend = CaptureBackend::Gdi;
    assert_eq!(resolve_backend(&config), CaptureBackend::Gdi);
    config.capture_backend = CaptureBackend::Gfx;
    assert_eq!(resolve_backend(&config), CaptureBackend::Gfx);
  }

  #[test]
  fn segments_use_mpegts_so_the_open_file_stays_readable() {
    let args = build_segment_args(
      &CaptureConfig {
        capture_backend: CaptureBackend::Gfx,
        ..Default::default()
      },
      Path::new("C:/temp/session"),
      Path::new("C:/temp/session/segments.csv"),
      "h264_nvenc",
    )
    .unwrap();
    let joined = args.join(" ");
    assert!(joined.contains("-segment_format mpegts"));
    assert!(!joined.contains("-segment_format mp4"));
    assert!(args.last().unwrap().ends_with("seg_%06d.ts"));
  }

  #[test]
  fn newest_unknown_segment_finds_the_open_file_only() {
    let entries = vec![
      "segments.csv".to_string(),
      "seg_000001.ts".to_string(),
      "seg_000002.ts".to_string(),
    ];
    let known = vec!["seg_000001.ts".to_string()];
    assert_eq!(
      newest_unknown_segment(&entries, &known).as_deref(),
      Some("seg_000002.ts")
    );
    // Nothing new: the live list is already up to date.
    let all = vec!["seg_000001.ts".to_string(), "seg_000002.ts".to_string()];
    assert_eq!(newest_unknown_segment(&entries, &all), None);
    // Only segment files count, and the padded names sort correctly.
    let ten = vec!["seg_000009.ts".to_string(), "seg_000010.ts".to_string()];
    assert_eq!(
      newest_unknown_segment(&ten, &[]).as_deref(),
      Some("seg_000010.ts")
    );
  }

  #[test]
  fn open_segment_extends_the_buffer_timeline() {
    let mut segments = buffer();
    push_open_segment(
      &mut segments,
      PathBuf::from("e.ts"),
      0.0,
      1.7,
    );
    assert_eq!(segments.len(), 5);
    let last = segments.back().unwrap();
    assert_eq!(last.path, PathBuf::from("e.ts"));
    assert_eq!(last.start_seconds, 8.0);
    assert!((last.end_seconds - 9.7).abs() < 1e-9);
    // Adding the same file twice must not double the footage.
    push_open_segment(&mut segments, PathBuf::from("e.ts"), 0.0, 1.7);
    assert_eq!(segments.len(), 5);
    // A segment with no frames yet is not footage.
    push_open_segment(&mut segments, PathBuf::from("f.ts"), 0.0, 0.0);
    assert_eq!(segments.len(), 5);
  }

  #[test]
  fn export_maps_every_stream_so_both_audio_tracks_survive() {
    let plan = ExportPlan {
      segments: Vec::new(),
      output_path: PathBuf::from("C:/out/clip.mp4"),
      list_path: PathBuf::from("C:/temp/list.txt"),
      source: "replay".into(),
      has_audio: true,
      width: 1920,
      height: 1080,
      frame_rate: 120,
    };
    let joined = build_concat_args(&plan).join(" ");
    assert!(joined.contains("-map 0"));
    assert!(joined.contains("-c copy"));
  }
}
