use crate::{
  audio, desktop,
  mixer::{self, JoinTracks, MixerSettings, Sources},
  overlay::{Feedback, OverlayEvent},
  settings::{self, Codec, Encoding, General, Settings},
};
use anyhow::{bail, Context, Result};
use chrono::Local;
use serde_json::{json, Value};
use std::{
  collections::{BTreeMap, HashMap},
  env,
  fs::{self, File},
  os::windows::process::CommandExt,
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  sync::{atomic::Ordering, mpsc, Arc, Mutex},
  thread,
  time::{Duration, Instant},
};
use uuid::Uuid;

const SEGMENT: u64 = mixer::SEGMENT_SECONDS as u64;

pub struct Recorder {
  data: PathBuf,
  pub media: PathBuf,
  buffer: Option<PathBuf>,
  buffer_codec: Codec,
  child: Option<Child>,
  audio: Option<audio::Loopback>,
  ffmpeg: bool,
  settings: Settings,
  general: General,
  mixer: Arc<Mutex<MixerSettings>>,
  sources: Sources,
  launch_on_login: bool,
  recording: Option<Recording>,
  recovery: Recovery,
  snip: Option<crate::snip::Session>,
  feedback: mpsc::Sender<OverlayEvent>,
  sharing: Option<crate::pulse::Sharing>,
  sharing_error: String,
  pub notice: String,
  error: String,
  pub hotkey_error: String,
  pub hotkeys: Value,
}


#[derive(Default)]
struct Recovery {
  attempts: usize,
  next: Option<Instant>,
  running_since: Option<Instant>,
  pending_confirmation: bool,
  desktop_lost: bool,
}
impl Recovery {
  fn schedule(&mut self, now: Instant) -> bool {
    self.running_since = None;
    self.pending_confirmation = false;
    let delay = [2, 5, 15].get(self.attempts).copied().or(if self.desktop_lost { Some(30) } else { None });
    self.next = delay.map(|seconds| now + Duration::from_secs(seconds));
    self.next.is_some()
  }
  fn confirmation_timed_out(&self, now: Instant) -> bool {
    self.pending_confirmation && self.running_since.is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(15))
  }
  fn take_due(&mut self, now: Instant) -> bool {
    if self.next.is_some_and(|deadline| now >= deadline) {
      self.next = None;
      self.attempts = self.attempts.saturating_add(1);
      self.pending_confirmation = true;
      true
    } else { false }
  }
}

fn desktop_capture_lost(log: &str) -> bool {
  let log = log.to_ascii_lowercase();
  log.contains("dxgi_error_access_lost")
    || log.contains("failed to enumerate dxgi output")
    || ((log.contains("ddagrab") || log.contains("dda "))
      && (log.contains("desktop duplication access denied") || log.contains("releaseframe failed") || log.contains("acquirenextframe failed") || log.contains("887a0026")))
}

struct Recording {
  first_part: Option<PathBuf>,
  resume_buffer: bool,
}

impl Recording {
  fn includes(&self, part: &PathBuf) -> bool {
    self.first_part.as_ref().is_none_or(|first| part >= first)
  }
}

pub fn ffmpeg() -> Command {
  let mut command = Command::new(crate::maintenance::executable("ffmpeg"));
  command
    .creation_flags(0x0800_0000)
    .args(["-hide_banner", "-loglevel", "error"]);
  command
}

fn default_audio_sources() -> Sources {
  Arc::new(Mutex::new(BTreeMap::from([
    ("desktop".into(), "Desktop audio fallback".into()),
    ("microphone".into(), "Microphone".into()),
  ])))
}

fn snapshot_command(output: u64, filters: &str) -> Command {
  let mut command = ffmpeg();
  command.args([
    "-nostdin",
    "-filter_complex",
    &format!("ddagrab=output_idx={output}:draw_mouse=0,hwdownload,format=bgra{filters}[out]"),
    "-map",
    "[out]",
    "-frames:v",
    "1",
  ]);
  command
}

pub fn preview_monitor(output: u64) -> Result<Vec<u8>> {
  let filters = r",scale=w=min(480\,iw):h=min(300\,ih):force_original_aspect_ratio=decrease";
  let result = snapshot_command(output, filters)
    .args(["-c:v", "png", "-f", "image2pipe", "pipe:1"])
    .output()
    .context("Could not run FFmpeg for the monitor preview")?;
  if !result.status.success() || result.stdout.is_empty() {
    let error = String::from_utf8_lossy(&result.stderr);
    bail!(
      "Could not preview this monitor. {}",
      error.trim().chars().take(360).collect::<String>()
    );
  }
  Ok(result.stdout)
}

impl Recorder {
  pub fn new(feedback: mpsc::Sender<OverlayEvent>) -> Result<Self> {
    let app_data = PathBuf::from(env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is missing")?);
    let mut data = app_data.join("rsclip");
    let legacy = app_data.join("Clipline");
    if !data.join("media").exists() && legacy.join("media").is_dir() {
      data = legacy;
    }
    let default_media = data.join("media");
    fs::create_dir_all(&default_media)?;
    let general_path = data.join("general.json");
    let mut general = General::load(&general_path).unwrap_or_default();
    let logging_warning = crate::diagnostics::configure(general.error_log_folder.clone().unwrap_or_else(|| data.join("logs")).join("rsclip-errors.log"), general.error_logging).err().map(|e| format!("Could not open error log: {e:#}"));
    let mut launch_on_login = desktop::launches_on_login();
    let startup_warning = if general.launch_on_login == Some(true) {
      match desktop::set_launch_on_login(true) {
        Ok(()) => {
          launch_on_login = true;
          None
        }
        Err(error) => Some(format!("Could not restore Windows startup. {error:#}")),
      }
    } else if general.launch_on_login.is_none() && launch_on_login {
      general.launch_on_login = Some(true);
      general
        .save(&general_path)
        .err()
        .map(|error| format!("{error:#}"))
    } else {
      None
    };
    let media = general
      .media_folder
      .as_ref()
      .filter(|folder| folder.is_absolute() && folder.is_dir())
      .cloned()
      .unwrap_or_else(|| default_media.clone());
    let (settings, notice) = match Settings::load(&data.join("capture.json")) {
      Ok(settings) => (settings, String::new()),
      Err(_) => (
        Settings::default(),
        "Saved capture settings could not be read. Defaults are active.".into(),
      ),
    };
    let notice = if general
      .media_folder
      .as_ref()
      .is_some_and(|folder| folder != &media)
    {
      "Your selected media folder is unavailable. Using the default folder.".into()
    } else {
      notice
    };
    let mixer: MixerSettings = settings::load_json(&data.join("audio.json")).unwrap_or_default();
    let sources = default_audio_sources();
    sources.lock().unwrap().extend(mixer.names.clone());
    Ok(Self {
      data,
      media,
      buffer: None,
      buffer_codec: Codec::default(),
      child: None,
      audio: None,
      ffmpeg: ffmpeg()
        .arg("-version")
        .output()
        .is_ok_and(|result| result.status.success()),
      settings,
      general,
      mixer: Arc::new(Mutex::new(mixer)),
      sources,
      launch_on_login,
      recording: None,
      recovery: Recovery::default(),
      snip: None,
      feedback,
      sharing: None,
      sharing_error: String::new(),
      notice: startup_warning.or(logging_warning).unwrap_or(notice),
      error: String::new(),
      hotkey_error: String::new(),
      hotkeys: json!({}),
    })
  }

  pub fn initialize_sharing(&mut self) {
    match crate::pulse::Sharing::new(self.data.join("pulse-connection.dpapi")) {
      Ok(sharing) => self.sharing = Some(sharing),
      Err(error) => self.sharing_error = error.to_string(),
    }
  }

  pub fn pulse_sharing(&self) -> Result<crate::pulse::Sharing> {
    self.sharing.clone().with_context(|| self.sharing_error.clone())
  }

  pub fn pulse_state(&self) -> Value {
    self.sharing.as_ref().map_or_else(|| json!({ "unavailable": self.sharing_error }), |sharing| sharing.state())
  }

  pub fn log_path(&self) -> PathBuf {
    self.general.error_log_folder.clone().unwrap_or_else(|| self.data.join("logs")).join("rsclip-errors.log")
  }

  pub fn set_log_folder(&mut self, folder: PathBuf) -> Result<()> {
    if !folder.is_absolute() || !folder.is_dir() { bail!("Choose an available log folder."); }
    let test = folder.join(format!(".rsclip-log-test-{}", Uuid::new_v4()));
    File::create(&test).context("The selected log folder is not writable")?;
    fs::remove_file(&test)?;
    let previous = self.log_path();
    let mut general = self.general.clone();
    general.error_log_folder = Some(folder.clone());
    crate::diagnostics::configure(folder.join("rsclip-errors.log"), general.error_logging)?;
    if let Err(error) = general.save(&self.data.join("general.json")) {
      let _ = crate::diagnostics::configure(previous, self.general.error_logging);
      return Err(error);
    }
    self.general = general;
    self.notice = "Log folder updated".into();
    Ok(())
  }

  pub fn playback_cache(&self) -> PathBuf {
    self.data.join("playback-cache")
  }

  pub fn hotkey_path(&self) -> PathBuf {
    self.data.join("hotkeys.json")
  }

  pub fn refresh_ffmpeg(&mut self) {
    let was_missing = !self.ffmpeg;
    self.ffmpeg = ffmpeg()
      .arg("-version")
      .output()
      .is_ok_and(|result| result.status.success());
    if self.ffmpeg && (was_missing || self.error.contains("nvenc API version")) { self.error.clear(); }
    self.start_automatically();
  }

  pub fn starts_hidden(&self) -> bool {
    self.general.start_hidden
  }

  pub fn start_automatically(&mut self) {
    if self.general.auto_buffer && self.ffmpeg && !self.active() {
      if let Err(error) = self.start() {
        self.error = format!("Could not start the replay buffer. {error:#}");
      }
    }
  }

  pub fn set_media_folder(&mut self, folder: PathBuf) -> Result<()> {
    if !folder.is_absolute() || !folder.is_dir() {
      bail!("Choose an available folder.");
    }
    let test = folder.join(format!(".rsclip-write-test-{}", Uuid::new_v4()));
    let file = fs::OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&test)
      .context("Umbra Clips cannot write to that folder")?;
    drop(file);
    fs::remove_file(test)?;
    let mut general = self.general.clone();
    general
      .library_folders
      .retain(|known| known != &folder && known != &self.media);
    if self.media != folder {
      general.library_folders.insert(0, self.media.clone());
    }
    general.media_folder = Some(folder.clone());
    general.save(&self.data.join("general.json"))?;
    self.general = general;
    self.media = folder;
    self.notice = "Media folder updated".into();
    Ok(())
  }

  pub fn add_library_folder(&mut self, folder: PathBuf) -> Result<()> {
    if !folder.is_absolute() || !folder.is_dir() {
      bail!("Choose an available folder.");
    }
    if !self.media_folders().contains(&folder) {
      let mut general = self.general.clone();
      general.library_folders.push(folder);
      general.save(&self.data.join("general.json"))?;
      self.general = general;
    }
    self.notice = "Library folder added".into();
    Ok(())
  }

  fn update_general(&mut self, body: &Value) -> Result<()> {
    let enabled = body["enabled"].as_bool().context("Invalid setting value")?;
    let mut general = self.general.clone();
    let setting = body["setting"].as_str();
    match setting {
      Some("launchOnLogin") => general.launch_on_login = Some(enabled),
      Some("autoBuffer") => general.auto_buffer = enabled,
      Some("startHidden") => general.start_hidden = enabled,
      Some("captureOverlay") => general.capture_overlay = enabled,
      Some("recoveryNotifications") => general.recovery_notifications = Some(enabled),
      Some("recoverySound") => general.recovery_sound = enabled,
      Some("overlayStreamProof") => general.overlay_stream_proof = enabled,
      Some("saveSounds") => general.save_sounds = enabled,
      Some("errorLogging") => general.error_logging = enabled,
      _ => bail!("Unknown general setting."),
    }
    let startup_changed = setting == Some("launchOnLogin");
    if startup_changed {
      desktop::set_launch_on_login(enabled).context("Could not update Windows startup")?;
    }
    if setting == Some("errorLogging") { crate::diagnostics::configure(self.log_path(), enabled)?; }
    if let Err(error) = general.save(&self.data.join("general.json")) {
      if setting == Some("errorLogging") { let _ = crate::diagnostics::configure(self.log_path(), self.general.error_logging); }
      if startup_changed {
        let _ = desktop::set_launch_on_login(self.launch_on_login);
      }
      return Err(error);
    }
    self.general = general;
    if startup_changed {
      self.launch_on_login = enabled;
    }
    if (matches!(setting, Some("captureOverlay" | "recoveryNotifications")) && !enabled) || setting == Some("overlayStreamProof") {
      let _ = self.feedback.send(OverlayEvent::Disable);
    }
    self.notice = "Settings saved".into();
    Ok(())
  }

  pub fn mixer_settings(&self) -> MixerSettings {
    self.mixer.lock().unwrap().clone()
  }

  fn update_mixer(&mut self, body: &Value) -> Result<()> {
    let mut config = self.mixer_settings();
    config.apply(body)?;
    config.names = self.sources.lock().unwrap().clone();
    settings::save_json(&self.data.join("audio.json"), &config)
      .context("Could not save audio settings")?;
    *self.mixer.lock().unwrap() = config;
    self.notice = "Audio settings saved".into();
    Ok(())
  }

  fn active(&self) -> bool {
    self.child.is_some()
  }

  fn start(&mut self) -> Result<()> {
    if !self.ffmpeg {
      bail!("FFmpeg is not ready. Open Settings / General / Software for setup progress, the exact error, and Retry FFmpeg setup.");
    }
    if let Some(previous) = &self.buffer {
      fs::remove_dir_all(previous)?;
      self.buffer = None;
    }
    self.error.clear();
    let buffer = self.data.join(format!("buffer-{}", Uuid::new_v4()));
    fs::create_dir(&buffer)?;
    self.buffer = Some(buffer.clone());
    let audio = audio::open(buffer.clone(), self.mixer.clone(), self.sources.clone())?;
    let encoding = self.settings.encoding;
    let capture = encoding.source();
    let mut command = ffmpeg();
    command.args([
      "-nostdin",
      "-thread_queue_size",
      "64",
      "-probesize",
      "32",
      "-analyzeduration",
      "1",
      "-f",
      "s16le",
      "-ar",
      &mixer::RATE.to_string(),
      "-ac",
      &mixer::CHANNELS.to_string(),
      "-i",
      "pipe:0",
      "-f",
      "lavfi",
      "-i",
      &capture,
      "-map",
      "1:v:0",
      "-map",
      "0:a:0",
    ]);
    encoding.args(&mut command, SEGMENT);
    let mut child = command
      .args([
        "-c:a",
        "aac",
        "-b:a",
        "160k",
        "-ac",
        "2",
        "-ar",
        "48000",
        "-shortest",
        "-f",
        "segment",
        "-segment_time",
        &SEGMENT.to_string(),
        "-reset_timestamps",
        "1",
        "part-%09d.mp4",
      ])
      .current_dir(&buffer)
      .stdin(Stdio::piped())
      .stdout(Stdio::null())
      .stderr(File::create(buffer.join("ffmpeg.log"))?)
      .spawn()
      .context("Could not start FFmpeg")?;
    if audio
      .input
      .send(child.stdin.take().context("Missing FFmpeg audio pipe")?)
      .is_err()
    {
      let _ = child.kill();
      let _ = child.wait();
      bail!("WASAPI stopped before FFmpeg could start");
    }
    self.buffer_codec = encoding.codec;
    self.child = Some(child);
    self.audio = Some(audio);
    self.recovery.running_since = Some(Instant::now());
    self.notice = "Replay buffer started · desktop audio on".into();
    Ok(())
  }

  fn finish_audio(&mut self) -> Result<()> {
    if let Some(audio) = self.audio.take() {
      audio.stop.store(true, Ordering::Relaxed);
      return audio
        .worker
        .join()
        .map_err(|_| anyhow::anyhow!("Audio capture worker panicked"))?;
    }
    Ok(())
  }

  fn stop(&mut self) -> Result<()> {
    self.recovery = Recovery::default();
    let Some(mut child) = self.child.take() else {
      return Ok(());
    };
    if let Some(audio) = &self.audio {
      audio.stop.store(true, Ordering::Relaxed);
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    let status = loop {
      if let Some(status) = child.try_wait()? {
        break status;
      }
      if Instant::now() >= deadline {
        child.kill()?;
        break child.wait()?;
      }
      thread::sleep(Duration::from_millis(30));
    };
    let audio_result = self.finish_audio();
    if !status.success() {
      self.discard_partial()?;
      bail!("Capture did not shut down cleanly. Completed segments are still available.");
    }
    audio_result?;
    self.notice = "Replay buffer stopped".into();
    Ok(())
  }

  fn parts(&self) -> Result<Vec<PathBuf>> {
    let Some(buffer) = &self.buffer else {
      return Ok(Vec::new());
    };
    let mut files: Vec<_> = fs::read_dir(buffer)?
      .filter_map(|entry| entry.ok().map(|entry| entry.path()))
      .filter(|path| {
        path
          .file_name()
          .and_then(|name| name.to_str())
          .is_some_and(|name| name.starts_with("part-") && name.ends_with(".mp4"))
      })
      .collect();
    files.sort_unstable();
    Ok(files)
  }

  fn discard_partial(&self) -> Result<()> {
    if let Some(path) = self.parts()?.last() {
      fs::remove_file(path)?;
    }
    Ok(())
  }

  pub fn maintain(&mut self) -> Result<()> {
    if let Some(child) = &mut self.child {
      if let Some(status) = child.try_wait()? {
        self.child = None;
        let audio_result = self.finish_audio();
        let log = self.buffer.as_ref().and_then(|path| fs::read_to_string(path.join("ffmpeg.log")).ok()).unwrap_or_default();
        self.recovery.desktop_lost = desktop_capture_lost(&log);
        if !status.success() || self.recovery.desktop_lost {
          crate::diagnostics::record("FFmpeg capture", &format!("Exit: {status}; profile: {:?}\n{log}", self.settings.encoding));
          if !status.success() { self.discard_partial()?; }
          if self.recovery.desktop_lost {
            bail!("Desktop capture was interrupted (Desktop Duplication). See the capture status and Developer error log for recovery details.");
          }
          bail!("Capture stopped. {}", log.trim().chars().take(900).collect::<String>());
        }
        audio_result.context("Desktop audio stopped unexpectedly")?;
        self.notice = "Replay buffer ended".into();
      }
    }
    let parts = self.parts()?;
    let retain =
      self.settings.long_seconds.div_ceil(SEGMENT) as usize + 1 + usize::from(self.active());
    let discard = parts.len().saturating_sub(retain);
    for path in parts.into_iter().take(discard) {
      if self
        .recording
        .as_ref()
        .is_some_and(|recording| recording.includes(&path))
      {
        break;
      }
      if let (Some(buffer), Some(index)) = (&self.buffer, mixer::part_index(&path)) {
        let folder = mixer::segment_folder(buffer, index);
        if folder.is_dir() {
          fs::remove_dir_all(folder)?;
        }
      }
      fs::remove_file(path)?;
    }
    Ok(())
  }

  pub fn shutdown(&mut self) {
    self.snip = None;
    let _ = self.stop();
    if self.recording.is_some() && self.finish_recording(false).is_err() {
      return;
    }
    if let Some(buffer) = self.buffer.take() {
      let _ = fs::remove_dir_all(buffer);
    }
  }

  fn status_notification(&self, title: &'static str) {
    let _ = self.feedback.send(OverlayEvent::Status {
      title, show_overlay: self.general.capture_overlay, stream_proof: self.general.overlay_stream_proof, compact: false,
    });
  }

  fn recovery_notification(&self, title: &'static str) {
    let _ = self.feedback.send(OverlayEvent::Status {
      title, show_overlay: self.general.shows_recovery_notifications(), stream_proof: self.general.overlay_stream_proof, compact: true,
    });
  }

  fn schedule_restart(&mut self, now: Instant) {
    if self.recovery.schedule(now) {
      if self.recovery.desktop_lost && self.recovery.attempts >= 3 {
        self.notice = "Waiting for the desktop to become capturable. Retrying every 30 seconds; Stop cancels recovery.".into();
        if self.recovery.attempts == 3 { self.recovery_notification("Waiting for desktop capture"); }
      } else {
        self.notice = if self.recovery.desktop_lost {
          "Desktop capture interrupted. Reconnecting automatically."
        } else { "Replay buffer stopped. Automatic restart scheduled." }.into();
        self.recovery_notification("Buffer stopped · retrying");
      }
    } else {
      self.notice = "Replay buffer could not recover after 3 attempts. Start it manually to try again.".into();
      self.recovery_notification("Buffer restart failed");
    }
  }

  pub fn tick(&mut self) {
    let selected = self.snip.as_ref().and_then(|snip| match snip.result.try_recv() {
      Ok(result) => Some(result),
      Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("Screenshot selector exited unexpectedly"))),
      Err(mpsc::TryRecvError::Empty) => None,
    });
    if let Some(result) = selected {
      self.snip = None;
      match result {
        Ok(Some(_path)) => { self.notice = "Screenshot saved".into(); if self.general.save_sounds { desktop::play_saved_sound(true); } }
        Ok(None) => self.notice = "Screenshot cancelled".into(),
        Err(error) => { self.notice = format!("Screenshot failed: {error:#}"); crate::diagnostics::record("screenshot", &self.notice); }
      }
    }

    let audio_events: Vec<_> = self.audio.as_ref().map(|a| a.events.try_iter().collect()).unwrap_or_default();
    for event in audio_events {
      let title = match event {
        audio::AudioEvent::Interrupted => "Audio interrupted — retrying",
        audio::AudioEvent::Recovered => "Audio capture restored",
        audio::AudioEvent::TracksLost => "Audio tracks unavailable",
        audio::AudioEvent::TracksRecovered => "Audio tracks restored",
      };
      self.notice = match event {
        audio::AudioEvent::Interrupted => "Audio capture interrupted. Reconnecting; video continues with silence for missing sources.",
        audio::AudioEvent::TracksLost => "Separate audio tracks could not be written. The mixed audio feed continues; retrying track writes.",
        _ => title,
      }.into();
      self.status_notification(title);
    }
    let was_active = self.active();
    if let Err(error) = self.maintain() { self.error = format!("{error:#}"); }
    let now = Instant::now();
    if was_active && !self.active() {
      if self.recording.is_none() {
        self.schedule_restart(now);
      } else {
        // Retain recording segments so Save recording can recover them. A new
        // replay buffer would otherwise delete these files in start().
        self.recovery = Recovery::default();
        self.notice = "Recording stopped unexpectedly. Save recording to recover completed segments.".into();
        self.status_notification("Recording stopped unexpectedly");
      }
    }
    if self.active() && self.recording.is_none() && self.recovery.confirmation_timed_out(now)
      && self.parts().is_ok_and(|parts| parts.len() < 2) {
      let mut recovery = std::mem::take(&mut self.recovery);
      if let Some(log) = self.buffer.as_ref().and_then(|path| fs::read_to_string(path.join("ffmpeg.log")).ok()) {
        recovery.desktop_lost |= desktop_capture_lost(&log);
        crate::diagnostics::record("stalled capture", &log);
      }
      if let Err(error) = self.stop() { crate::diagnostics::record("capture recovery shutdown", &format!("{error:#}")); }
      self.recovery = recovery;
      self.error = "Capture restarted but did not produce video within 15 seconds. Reconnecting.".into();
      self.schedule_restart(Instant::now());
    }
    if !self.active() && self.recording.is_none() && self.recovery.take_due(now) {
      let previous_error = self.error.clone();
      if let Err(error) = self.start() {
        self.error = format!("Replay buffer restart failed. {error:#}");
        self.schedule_restart(now);
      } else {
        self.error = previous_error;
      }
    }
    if self.active() && self.recovery.pending_confirmation && self.parts().is_ok_and(|parts| parts.len() >= 2) {
      self.recovery.pending_confirmation = false;
      self.error.clear();
      self.notice = "Replay buffer restarted. The replay history is filling again.".into();
      self.recovery_notification("Replay buffer restarted");
      if self.general.recovery_sound { desktop::play_recovery_sound(); }
    }
    if !self.error.is_empty() { crate::diagnostics::record("capture", &self.error); }
    if self.active() && self.recovery.running_since.is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(30)) {
      self.recovery.attempts = 0;
      self.recovery.desktop_lost = false;
    }
  }

  fn publish(media: &Path, extension: &str, label: &str, mut command: Command) -> Result<PathBuf> {
    let name = format!(
      "{} {}{label}",
      Local::now().format("%Y-%m-%d %H-%M-%S"),
      &Uuid::new_v4().simple().to_string()[..4]
    );
    let destination = media.join(format!("{name}.{extension}"));
    let temp = media.join(format!(".{name}.{extension}"));
    let result = (|| -> Result<()> {
      let output = command
        .arg(&temp)
        .output()
        .context("Could not launch FFmpeg")?;
      if !output.status.success() {
        let log = String::from_utf8_lossy(&output.stderr);
        bail!(
          "FFmpeg failed. {}",
          log.trim().chars().take(900).collect::<String>()
        );
      }
      fs::rename(&temp, &destination)?;
      Ok(())
    })();
    if result.is_err() {
      let _ = fs::remove_file(temp);
    }
    result.map(|()| destination)
  }

  fn feedback(&self, title: &'static str, source: PathBuf, next_segment: Option<PathBuf>) {
    if self.general.capture_overlay {
      let _ = self.feedback.send(OverlayEvent::Show(Feedback {
        stream_proof: self.general.overlay_stream_proof,
        title,
        source: Some(source),
        cache: self.playback_cache(),
        next_segment,
      }));
    }
  }

  fn save(&mut self, long: bool) -> Result<()> {
    let mut parts = self.parts()?;
    if self.active() {
      parts.pop();
    }
    let seconds = if long {
      self.settings.long_seconds
    } else {
      self.settings.seconds
    };
    let count = seconds.div_ceil(SEGMENT) as usize;
    let parts = &parts[parts.len().saturating_sub(count)..];
    if parts.is_empty() {
      bail!("Start the replay buffer and wait for the first segment.");
    }
    let (label, notice) = if long {
      (" long", "Long clip saved")
    } else {
      (" short", "Short clip saved")
    };
    let path = self.remux(parts, label)?;
    if let Some(sharing) = &self.sharing { let _ = sharing.enqueue(&path, true); }
    self.feedback(notice, path, None);
    self.notice = notice.into();
    if self.general.save_sounds {
      desktop::play_saved_sound(false);
    }
    Ok(())
  }

  fn remux(&self, parts: &[PathBuf], label: &str) -> Result<PathBuf> {
    let buffer = self.buffer.as_ref().unwrap();
    let mut playlist = String::from("ffconcat version 1.0\n");
    for path in parts {
      let name = path.file_name().unwrap().to_string_lossy();
      playlist.push_str(&format!("file '{name}'\n"));
    }
    fs::write(buffer.join("save.ffconcat"), playlist)?;
    let tracks = JoinTracks::prepare(buffer, parts, &self.sources)?;
    let mut command = ffmpeg();
    command.current_dir(buffer).args([
      "-nostdin",
      "-f",
      "concat",
      "-safe",
      "1",
      "-i",
      "save.ffconcat",
    ]);
    for (_, _, path) in &tracks.inputs {
      command
        .args([
          "-f",
          "s16le",
          "-ar",
          &mixer::RATE.to_string(),
          "-ac",
          "2",
          "-i",
        ])
        .arg(path);
    }
    command.args([
      "-map",
      "0",
      "-c",
      "copy",
      "-tag:v",
      self.buffer_codec.mp4_tag(),
      "-movflags",
      "+faststart",
    ]);
    for (index, (id, name, _)) in tracks.inputs.iter().enumerate() {
      let track = index + 1;
      command.args([
        "-map",
        &format!("{track}:a:0"),
        &format!("-c:a:{track}"),
        "aac",
        &format!("-b:a:{track}"),
        "128k",
        &format!("-disposition:a:{track}"),
        "0",
        &format!("-metadata:s:a:{track}"),
        &format!("handler_name=rsclip:{id}:{name}"),
      ]);
    }
    if !tracks.inputs.is_empty() {
      command.args(["-shortest", "-disposition:a:0", "default"]);
    }
    Self::publish(&self.media, "mp4", label, command)
  }

  fn toggle_recording(&mut self) -> Result<()> {
    if self.recording.is_some() {
      return self.finish_recording(true);
    }
    let resume_buffer = self.active();
    let first_part = if resume_buffer {
      self.parts()?.pop()
    } else {
      self.start()?;
      None
    };
    if let Some(buffer) = &self.buffer {
      let source = first_part
        .clone()
        .unwrap_or_else(|| buffer.join("part-000000000.mp4"));
      let number = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_prefix("part-"))
        .and_then(|number| number.parse::<u64>().ok());
      let next = number.map(|number| buffer.join(format!("part-{:09}.mp4", number + 1)));
      self.feedback("Recording started", source, next);
    }
    self.recording = Some(Recording {
      first_part,
      resume_buffer,
    });
    self.notice = "Recording started".into();
    Ok(())
  }

  fn finish_recording(&mut self, resume: bool) -> Result<()> {
    // A failed stop can still leave completed segments available for export.
    let stop_error = self.stop().err();
    let Some(recording) = self.recording.as_ref() else {
      return Ok(());
    };
    let parts: Vec<_> = self
      .parts()?
      .into_iter()
      .filter(|part| recording.includes(part))
      .collect();
    let resume_buffer = resume && recording.resume_buffer;
    if parts.is_empty() {
      self.recording = None;
      if resume_buffer {
        self.start()?;
      }
      bail!("Recording was too short to save.");
    }
    let saved = self.remux(&parts, " recording").context(
      "Could not save the recording. Change the media folder if needed, then retry Save recording.",
    )?;
    self.recording = None;
    if resume {
      self.feedback("Recording stopped", saved, None);
    }
    if resume_buffer {
      if let Err(error) = self.start() {
        self.error = format!("Recording saved. Replay buffer could not restart. {error:#}");
      }
    }
    self.notice = if stop_error.is_some() {
      "Recording saved from completed segments"
    } else {
      "Recording saved"
    }
    .into();
    Ok(())
  }

  fn screenshot(&mut self) -> Result<()> {
    if self.snip.is_none() {
      self.snip = Some(crate::snip::start(self.media.clone(), self.general.overlay_stream_proof)?);
      self.notice = "Drag to select a screenshot area. Esc cancels.".into();
    }
    Ok(())
  }

  pub fn export(
    media: &Path,
    source: &Path,
    body: &Value,
    trim: bool,
    mix: &MixerSettings,
  ) -> Result<&'static str> {
    if source
      .extension()
      .is_none_or(|extension| extension != "mp4")
      || !source.is_file()
    {
      bail!("Clip not found.");
    }
    let mut command = ffmpeg();
    command.arg("-nostdin");
    let span = if trim {
      let (Some(start), Some(end)) = (body["start"].as_f64(), body["end"].as_f64()) else {
        bail!("Choose a valid trim range.");
      };
      if !(0.0 <= start && start < end && end.is_finite()) {
        bail!("Choose a valid trim range.");
      }
      command.args(["-ss", &start.to_string()]);
      Some(end - start)
    } else {
      None
    };
    command
      .args(["-threads", "2", "-filter_threads", "2", "-i"])
      .arg(source);
    if let Some(duration) = span {
      command.args(["-t", &duration.to_string()]);
    }
    let probe = Command::new(crate::maintenance::executable("ffprobe"))
      .creation_flags(0x0800_0000)
      .args([
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "stream_tags=handler_name",
        "-of",
        "json",
      ])
      .arg(source)
      .output()
      .ok()
      .filter(|output| output.status.success())
      .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok());
    command.args(["-map", "0:v:0"]);
    if let Some(graph) = probe
      .as_ref()
      .and_then(|probe| mixer::export_filter(probe, mix))
    {
      command.args(["-filter_complex", &graph, "-map", "[audio]"]);
    } else {
      command.args(["-map", "0:a:0?"]);
    }
    let codec: Codec = if trim {
      serde_json::from_value(body.get("codec").cloned().unwrap_or(json!("h264")))
        .context("Choose H.264, H.265, or AV1 for export")?
    } else { Codec::H264 };
    let encoder = match codec { Codec::H264 => "h264_nvenc", Codec::Hevc => "hevc_nvenc", Codec::Av1 => "av1_nvenc" };
    let filter = if trim {
      "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p"
    } else {
      r"fps=min(source_fps\,60),scale=w=min(1920\,iw):h=min(1080\,ih):force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuv420p"
    };
    command.args(["-vf", filter, "-c:v", encoder, "-preset", "p4", "-rc", "vbr", "-cq", "20", "-b:v", "0", "-tag:v", codec.mp4_tag()]);
    if codec == Codec::H264 { command.args(["-profile:v", "high"]); }
    command.args(["-c:a", "aac", "-b:a", "192k", "-ac", "2", "-ar", "48000", "-movflags", "+faststart"]);
    Self::publish(media, "mp4", "", command)?;
    Ok(match (codec, trim) {
      (Codec::H264, true) => "H.264 trim saved", (Codec::H264, false) => "H.264 copy saved to Clips",
      (Codec::Hevc, _) => "H.265 export saved", (Codec::Av1, _) => "AV1 export saved",
    })
  }

  fn verify_encoding(&self, encoding: Encoding) -> Result<()> {
    let mut command = ffmpeg();
    command.args([
      "-nostdin",
      "-f",
      "lavfi",
      "-i",
      &encoding.source(),
      "-frames:v",
      "1",
      "-an",
    ]);
    encoding.args(&mut command, SEGMENT);
    let result = command
      .args([
        "-f",
        "mp4",
        "-movflags",
        "+empty_moov+frag_keyframe",
        "pipe:1",
      ])
      .stdout(Stdio::null())
      .output()
      .context("Could not test capture settings with FFmpeg")?;
    if !result.status.success() {
      let error = String::from_utf8_lossy(&result.stderr);
      bail!(
        "This capture profile did not work with your display, GPU, driver, and FFmpeg build. {}",
        error.trim().chars().take(650).collect::<String>()
      );
    }
    Ok(())
  }

  fn update_settings(&mut self, body: &Value) -> Result<()> {
    let settings = serde_json::from_value::<Settings>(body.clone())
      .context("Invalid capture settings")?
      .validate()?;
    if settings.encoding != self.settings.encoding {
      if self.active() {
        bail!("Stop the replay buffer before changing capture settings.");
      }
      if self.ffmpeg {
        self.verify_encoding(settings.encoding)?;
      } else if settings.encoding.codec != Codec::H264 {
        bail!("Install FFmpeg before testing and selecting this codec.");
      }
    }
    settings.save(&self.data.join("capture.json"))?;
    self.settings = settings;
    self.notice = "Settings saved".into();
    Ok(())
  }

  pub fn act(&mut self, action: &str, body: &Value) -> Result<Value> {
    self.tick();
    match action {
      "toggle" if self.recording.is_some() => {
        bail!("Save the current recording before toggling the buffer.")
      }
      "toggle" if self.active() || self.recovery.next.is_some() => {
        self.stop()?;
        self.error.clear();
        self.notice = "Replay buffer stopped".into();
        self.status_notification("Buffer stopped");
      }
      "toggle" => { self.recovery = Recovery::default(); self.start()?; },
      "record" => self.toggle_recording()?,
      "general" => self.update_general(body)?,
      "mixer" => self.update_mixer(body)?,
      "save" => self.save(false)?,
      "save_long" => self.save(true)?,
      "screenshot" => self.screenshot()?,
      "settings" => self.update_settings(body)?,
      _ => bail!("Unknown action."),
    }
    Ok(self.state())
  }

  pub fn state(&self) -> Value {
    json!({
      "active": self.active(), "recovering": self.recovery.next.is_some() || self.recovery.pending_confirmation, "recording": self.recording.is_some(), "settings": self.settings, "error": self.error,
      "mixer": self.mixer_settings(), "audioSources": *self.sources.lock().unwrap(),
      "general": { "autoBuffer": self.general.auto_buffer, "startHidden": self.general.start_hidden, "saveSounds": self.general.save_sounds, "captureOverlay": self.general.capture_overlay, "recoveryNotifications": self.general.shows_recovery_notifications(), "recoverySound": self.general.recovery_sound, "overlayStreamProof": self.general.overlay_stream_proof, "errorLogging": self.general.error_logging, "launchOnLogin": self.launch_on_login },
      "notice": self.notice, "hotkeyError": self.hotkey_error, "hotkeys": self.hotkeys, "available": self.ffmpeg, "mediaFolder": self.media.to_string_lossy(), "errorLog": self.log_path().to_string_lossy()
    })
  }

  fn media_folders(&self) -> Vec<PathBuf> {
    let mut folders = vec![self.media.clone()];
    let defaults = self
      .data
      .parent()
      .into_iter()
      .flat_map(|parent| ["rsclip", "Clipline"].map(|name| parent.join(name).join("media")));
    for folder in self.general.library_folders.iter().cloned().chain(defaults) {
      if folder.is_absolute() && !folders.contains(&folder) {
        folders.push(folder);
      }
    }
    folders
  }

  pub fn media_source(&self, name: &str) -> Option<PathBuf> {
    if !valid_media(name) {
      return None;
    }
    self
      .media_folders()
      .into_iter()
      .map(|folder| folder.join(name))
      .find(|path| path.is_file())
  }

  pub fn files(&self) -> Result<Vec<Value>> {
    let mut files = HashMap::new();
    for folder in self.media_folders() {
      let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if folder == self.media => return Err(error.into()),
        Err(_) => continue,
      };
      for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str().filter(|name| valid_media(name)) {
          if let Ok(info) = entry.metadata() {
            if info.is_file() {
              files.entry(name.to_owned()).or_insert(info.len());
            }
          }
        }
      }
    }
    let mut files: Vec<_> = files.into_iter().collect();
    files.sort_unstable_by(|left, right| right.0.cmp(&left.0));
    Ok(
      files
        .into_iter()
        .map(|(name, size)| json!({ "name": name, "size": size }))
        .collect(),
    )
  }
}

impl Drop for Recorder {
  fn drop(&mut self) {
    self.shutdown();
  }
}

pub fn valid_media(name: &str) -> bool {
  let Some((stem, extension)) = name.rsplit_once('.') else {
    return false;
  };
  let stem = if extension == "mp4" {
    stem
      .strip_suffix(" recording")
      .or_else(|| stem.strip_suffix(" short"))
      .or_else(|| stem.strip_suffix(" long"))
      .unwrap_or(stem)
  } else {
    stem
  };
  if !matches!(extension, "mp4" | "png") || stem.len() != 24 {
    return false;
  }
  stem.bytes().enumerate().all(|(index, byte)| match index {
    4 | 7 | 13 | 16 => byte == b'-',
    10 | 19 => byte == b' ',
    20..=23 => byte.is_ascii_hexdigit(),
    _ => byte.is_ascii_digit(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recovery_waits_backs_off_and_stops_after_three_failures() {
    let now = Instant::now();
    let mut recovery = Recovery::default();
    for (attempt, delay) in [2, 5, 15].into_iter().enumerate() {
      assert!(recovery.schedule(now));
      assert!(!recovery.take_due(now));
      assert!(!recovery.take_due(now + Duration::from_secs(delay - 1)));
      assert!(recovery.take_due(now + Duration::from_secs(delay)));
      assert_eq!(recovery.attempts, attempt + 1);
      assert!(recovery.pending_confirmation);
      assert!(!recovery.take_due(now + Duration::from_secs(100)));
    }
    assert!(!recovery.schedule(now));
    assert!(recovery.next.is_none());
    assert!(!recovery.pending_confirmation);
    recovery = Recovery::default();
    assert!(recovery.schedule(now));
  }

  #[test]
  fn display_loss_continues_retrying_and_manual_stop_can_cancel_it() {
    let now = Instant::now();
    let mut recovery = Recovery { desktop_lost: true, ..Recovery::default() };
    for delay in [2, 5, 15, 30, 30, 30, 30] {
      assert!(recovery.schedule(now));
      assert!(!recovery.take_due(now + Duration::from_secs(delay - 1)));
      assert!(recovery.take_due(now + Duration::from_secs(delay)));
    }
    recovery = Recovery::default();
    assert!(!recovery.take_due(now + Duration::from_secs(3600)));
    assert!(recovery.next.is_none());
    // A new permanent failure must not inherit unlimited desktop retries.
    recovery.attempts = 3;
    assert!(!recovery.schedule(now));
  }

  #[test]
  fn recovery_requires_frames_and_has_a_confirmation_deadline() {
    let now = Instant::now();
    let mut recovery = Recovery { pending_confirmation: true, running_since: Some(now), ..Recovery::default() };
    assert!(!recovery.confirmation_timed_out(now + Duration::from_secs(14)));
    assert!(recovery.confirmation_timed_out(now + Duration::from_secs(15)));
    recovery.pending_confirmation = false;
    assert!(!recovery.confirmation_timed_out(now + Duration::from_secs(100)));
  }

  #[test]
  fn desktop_loss_classification_uses_the_primary_capture_error() {
    assert!(desktop_capture_lost("[Parsed_ddagrab_0] DDA ReleaseFrame failed!\nBufferSourceContext.pix_fmt requires hw_frames_ctx to be non-NULL!\nhevc_nvenc Could not open encoder before EOF"));
    assert!(desktop_capture_lost("DDA error ReleaseFrame failed!"));
    assert!(desktop_capture_lost("[Parsed_ddagrab_0] Desktop duplication access denied\nError opening input: Operation not permitted"));
    assert!(!desktop_capture_lost("Error opening output file: Operation not permitted"));
    assert!(desktop_capture_lost("[ddagrab] AcquireNextFrame failed: 887a0026"));
    assert!(desktop_capture_lost("Failed to enumerate DXGI output 1"));
    assert!(!desktop_capture_lost("Driver does not support the required nvenc API version"));
    assert!(!desktop_capture_lost("No space left on device"));
    assert!(!desktop_capture_lost("Setting BufferSourceContext.pix_fmt to a HW format requires hw_frames_ctx to be non-NULL!"));
  }

  #[test]
  fn crashed_buffer_notifies_and_manual_stop_cancels_recovery() -> Result<()> {
    let root = env::current_dir()?.join("target").join(format!("recovery-test-{}", Uuid::new_v4()));
    let data = root.join("rsclip");
    let first = data.join("media");
    let buffer = data.join("buffer-test");
    fs::create_dir_all(&first)?;
    fs::create_dir_all(&buffer)?;
    let (feedback, events) = mpsc::channel();
    let mut recorder = Recorder {
      data: data.clone(),
      media: first.clone(),
      buffer: None,
      buffer_codec: Codec::H264,
      child: None,
      audio: None,
      ffmpeg: false,
      settings: Settings::default(),
      general: General::default(),
      mixer: Arc::new(Mutex::new(MixerSettings::default())),
      sources: default_audio_sources(),
      launch_on_login: false,
      recording: None,
      recovery: Recovery::default(),
      snip: None,
      feedback,
      sharing: None,
      sharing_error: String::new(),
      notice: String::new(),
      error: String::new(),
      hotkey_error: String::new(),
      hotkeys: Value::Null,
    };
    recorder.general.capture_overlay = false;
    recorder.buffer = Some(buffer.clone());
    let mut child = Command::new("cmd.exe").creation_flags(0x0800_0000).args(["/c", "exit", "1"]).spawn()?;
    child.wait()?;
    recorder.child = Some(child);
    recorder.tick();
    assert!(!recorder.active());
    assert!(recorder.recovery.next.is_some());
    assert!(matches!(events.try_recv()?, OverlayEvent::Status { show_overlay: false, .. }));
    recorder.act("toggle", &Value::Null)?;
    assert!(recorder.recovery.next.is_none());
    assert!(!recorder.active());
    fs::write(buffer.join("ffmpeg.log"), "[Parsed_ddagrab_0] DDA ReleaseFrame failed!\nhevc_nvenc Could not open encoder before EOF")?;
    recorder.recovery.attempts = 3;
    let mut child = Command::new("cmd.exe").creation_flags(0x0800_0000).args(["/c", "exit", "1"]).spawn()?;
    child.wait()?;
    recorder.child = Some(child);
    let before = Instant::now();
    recorder.tick();
    assert!(recorder.recovery.desktop_lost);
    assert!(recorder.recovery.next.unwrap() >= before + Duration::from_secs(29));
    assert!(!recorder.error.contains("hevc_nvenc"));
    recorder.act("toggle", &Value::Null)?;
    assert!(recorder.recovery.next.is_none());
    assert!(!recorder.recovery.desktop_lost);
    assert!(recorder.error.is_empty());
    // A recording crash preserves its segments and is never automatically replaced.
    recorder.recording = Some(Recording { first_part: None, resume_buffer: true });
    let mut child = Command::new("cmd.exe").creation_flags(0x0800_0000).args(["/c", "exit", "1"]).spawn()?;
    child.wait()?;
    recorder.child = Some(child);
    recorder.tick();
    assert!(recorder.recording.is_some());
    assert!(recorder.recovery.next.is_none());
    assert!(buffer.is_dir());
    recorder.recording = None;
    recorder.shutdown();
    fs::remove_dir_all(root)?;
    Ok(())
  }

  #[test]
  fn keeps_previous_folders_and_resolves_old_recordings() -> Result<()> {
    let root = env::current_dir()?
      .join("target")
      .join(format!("media-test-{}", Uuid::new_v4()));
    let data = root.join("rsclip");
    let first = data.join("media");
    let second = root.join("new");
    let third = root.join("import");
    for folder in [&first, &second, &third] {
      fs::create_dir_all(folder)?;
    }
    let (feedback, _events) = mpsc::channel();
    let mut recorder = Recorder {
      data: data.clone(),
      media: first.clone(),
      buffer: None,
      buffer_codec: Codec::H264,
      child: None,
      audio: None,
      ffmpeg: false,
      settings: Settings::default(),
      general: General::default(),
      mixer: Arc::new(Mutex::new(MixerSettings::default())),
      sources: default_audio_sources(),
      launch_on_login: false,
      recording: None,
      recovery: Recovery::default(),
      snip: None,
      feedback,
      sharing: None,
      sharing_error: String::new(),
      notice: String::new(),
      error: String::new(),
      hotkey_error: String::new(),
      hotkeys: Value::Null,
    };
    let recording = "2026-11-10 09-00-00 abcd recording.mp4";
    let imported = "2026-11-10 09-00-01 abcd short.mp4";
    fs::write(first.join(recording), b"old recording")?;
    fs::write(third.join(imported), b"imported clip")?;
    recorder.set_media_folder(second.clone())?;
    recorder.add_library_folder(third.clone())?;
    recorder.general = General::load(&data.join("general.json"))?;
    assert_eq!(
      recorder.media_source(recording),
      Some(first.join(recording))
    );
    assert_eq!(recorder.media_source(imported), Some(third.join(imported)));
    assert_eq!(recorder.files()?.len(), 2);
    assert_eq!(recorder.media, second);
    assert!(recorder.media_source("..\\outside.mp4").is_none());
    fs::remove_dir_all(root)?;
    Ok(())
  }
}
