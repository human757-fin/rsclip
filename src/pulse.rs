use crate::pulse_crypto::{decrypt, encrypt, hex, random, sha256};
use crate::recorder::Recorder;
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{
  blocking::{Client, RequestBuilder},
  Method, Url,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
  collections::{BTreeMap, VecDeque},
  fs::{self, File},
  io::{Read, Seek, SeekFrom},
  path::{Path, PathBuf},
  sync::{mpsc, Arc, Mutex},
  thread,
  time::{Duration, Instant},
};
use uuid::Uuid;
use windows::{
  core::{w, HSTRING, PCWSTR},
  Win32::{
    Foundation::{LocalFree, HLOCAL},
    Security::Cryptography::{
      CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
  },
};

const UMBRA_URL: &str = "https://umbra.solarfyi.dev";
const LEGACY_UMBRA_URL: &str = "https://pulse.overclockd.shop";
const CHUNK_SIZE: usize = 8 * 1024 * 1024;
const MAX_BYTES: u64 = 750_000_000;
const MAX_QUEUE: usize = 8;

#[derive(Clone)]
pub struct Sharing(Arc<SharingInner>);

struct SharingInner {
  origin: Url,
  storage: PathBuf,
  client: Client,
  wake: mpsc::SyncSender<()>,
  state: Mutex<State>,
}

#[derive(Default)]
struct State {
  connection: Option<Connection>,
  pairing: Option<Pairing>,
  jobs: VecDeque<Job>,
  notice: String,
}

struct Pairing {
  operation: Uuid,
  code: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
  origin: String,
  grant: Grant,
  keys: BTreeMap<String, String>,
  auto_send: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
  link_id: String,
  token: String,
  user_id: String,
  username: String,
  target_id: String,
  label: String,
  expires_at: i64,
  #[serde(default)]
  all_chats: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Approval {
  #[serde(flatten)]
  grant: Grant,
  link_nonce: String,
  sealed: Envelope,
}

#[derive(Clone, Deserialize, Serialize)]
struct Envelope {
  iv: String,
  ciphertext: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
  Queued,
  Sending,
  Sent,
  Failed,
}

struct Job {
  id: String,
  path: PathBuf,
  status: Status,
  detail: String,
  destination: Option<Destination>,
}

#[derive(Clone, Deserialize)]
struct Destination {
  id: String,
  fingerprint: String,
  keys: BTreeMap<String, String>,
}

fn valid_clip_keys(keys: &BTreeMap<String, String>, user_id: &str) -> bool {
  (1..=100).contains(&keys.len())
    && keys.contains_key(user_id)
    && keys.iter().all(|(member, key)| {
      valid_hex(member, 32) && STANDARD.decode(key).is_ok_and(|key| key.len() == 32)
    })
}

impl Sharing {
  pub fn new(storage: PathBuf) -> Result<Self> {
    let configured = std::env::var("UMBRA_URL").or_else(|_| std::env::var("UMBRA_PULSE_URL")).ok();
    let mut origin = Url::parse(configured.as_deref().unwrap_or(UMBRA_URL))?;
    let local = matches!(origin.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if !(origin.scheme() == "https" || origin.scheme() == "http" && local)
      || origin.path() != "/"
      || origin.host_str().is_none()
      || !origin.username().is_empty()
      || origin.password().is_some()
      || origin.query().is_some()
      || origin.fragment().is_some()
    {
      bail!(
        "Set UMBRA_URL to an Umbra HTTPS origin, or an HTTP loopback origin for development."
      );
    }
    let client = Client::builder()
      .connect_timeout(Duration::from_secs(10))
      .timeout(Duration::from_secs(90))
      .redirect(reqwest::redirect::Policy::none())
      .build()?;
    if configured.is_none() && !client.get(origin.join("/api/health")?).timeout(Duration::from_secs(3)).send()
      .and_then(|response| response.error_for_status()?.json::<Value>()).is_ok_and(|health| health["ok"] == true) {
      origin = Url::parse(LEGACY_UMBRA_URL)?;
    }
    let hosted_pair = |value: &str| matches!(value, "https://umbra.solarfyi.dev/" | "https://pulse.overclockd.shop/");
    let (wake, incoming) = mpsc::sync_channel(1);
    let mut state = State::default();
    match fs::read(&storage) {
      Ok(encrypted) => match protect(&encrypted, false)
        .and_then(|bytes| Ok(serde_json::from_slice::<Connection>(&bytes)?))
      {
        Ok(mut connection)
          if (connection.origin == origin.as_str() || hosted_pair(&connection.origin) && hosted_pair(origin.as_str()))
            && connection.grant.expires_at > chrono::Utc::now().timestamp_millis() =>
        {
          connection.origin = origin.as_str().into();
          state.connection = Some(connection)
        }
        _ => state.notice = "Connect to Umbra again to send clips.".into(),
      },
      Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
        state.notice = "Umbra Clips could not read the Umbra connection.".into()
      }
      Err(_) => {}
    }
    let sharing = Self(Arc::new(SharingInner {
      origin,
      storage,
      client,
      wake,
      state: Mutex::new(state),
    }));
    let worker = Arc::downgrade(&sharing.0);
    thread::spawn(move || {
      while incoming.recv().is_ok() {
        let Some(worker) = worker.upgrade() else {
          break;
        };
        Sharing(worker).process_queue();
      }
    });
    Ok(sharing)
  }

  pub fn state(&self) -> Value {
    let state = self.0.state.lock().unwrap();
    let connection = state.connection.as_ref();
    let jobs: Vec<_> = state.jobs.iter().rev().map(|job| json!({
      "id": job.id, "name": job.path.file_name().unwrap_or_default().to_string_lossy(), "detail": job.detail,
      "status": match job.status { Status::Queued => "queued", Status::Sending => "sending", Status::Sent => "sent", Status::Failed => "failed" },
    })).collect();
    json!({
      "account": connection.map(|connection| &connection.grant.username),
      "target": connection.map(|connection| &connection.grant.label),
      "allChats": connection.is_some_and(|connection| connection.grant.all_chats),
      "autoSend": connection.is_some_and(|connection| connection.auto_send),
      "pairing": state.pairing.is_some(),
      "code": state.pairing.as_ref().and_then(|pairing| pairing.code.as_ref()),
      "notice": state.notice, "jobs": jobs,
    })
  }

  pub fn connect(&self) -> Result<()> {
    let mut state = self.0.state.lock().unwrap();
    if state.connection.is_some() || state.pairing.is_some() {
      bail!("Disconnect or cancel the current Umbra connection first.");
    }
    let operation = Uuid::new_v4();
    state.pairing = Some(Pairing {
      operation,
      code: None,
    });
    state.notice.clear();
    let worker = self.clone();
    thread::spawn(move || {
      if let Err(error) = worker.pair(operation) {
        let mut state = worker.0.state.lock().unwrap();
        if state
          .pairing
          .as_ref()
          .is_some_and(|pairing| pairing.operation == operation)
        {
          state.pairing = None;
          state.notice = error.to_string();
        }
      }
    });
    Ok(())
  }

  fn pair(&self, operation: Uuid) -> Result<()> {
    let proof = hex(&random::<32>()?);
    let secret = random::<32>()?;
    let started = request(|| {
      self
        .api(Method::POST, "pairings")
        .json(&json!({"proofHash": sha256(proof.as_bytes()), "supportsAllChats": true}))
    })?;
    let id = started["id"]
      .as_str()
      .filter(|&id| valid_hex(id, 32))
      .context("Umbra did not return a valid Umbra Clips pairing.")?;
    let code = hex(&secret);
    let mut url = self.0.origin.clone();
    url.query_pairs_mut().append_pair("umbra", id);
    url.set_fragment(Some(&code));
    {
      let mut state = self.0.state.lock().unwrap();
      let Some(pairing) = state
        .pairing
        .as_mut()
        .filter(|pairing| pairing.operation == operation)
      else {
        return Ok(());
      };
      pairing.code = Some(format!("{id}.{code}"));
      state.notice = if open_browser(&url) {
        "Approve the connection in the Umbra chat app."
      } else {
        "Open Umbra and paste the connection code under Sign-in security."
      }
      .into();
    }
    let deadline = Instant::now() + Duration::from_secs(300);
    let endpoint = format!("pairings/{id}/claim");
    while Instant::now() < deadline {
      thread::sleep(Duration::from_secs(2));
      if !self
        .0
        .state
        .lock()
        .unwrap()
        .pairing
        .as_ref()
        .is_some_and(|pairing| pairing.operation == operation)
      {
        return Ok(());
      }
      let response = request(|| self.api(Method::GET, &endpoint).bearer_auth(&proof))?;
      if response["pending"].as_bool() == Some(true) {
        continue;
      }
      let approval: Approval = serde_json::from_value(response)
        .context("Umbra returned an invalid Umbra Clips connection.")?;
      let Grant {
        link_id,
        token,
        user_id,
        target_id,
        expires_at,
        ..
      } = &approval.grant;
      if !valid_hex(link_id, 32)
        || !valid_hex(token, 64)
        || !valid_hex(&approval.link_nonce, 32)
        || !valid_hex(user_id, 32)
        || !valid_hex(target_id, 32)
        || *expires_at <= chrono::Utc::now().timestamp_millis()
      {
        bail!("Umbra returned an invalid Umbra Clips connection.");
      }
      let aad = format!(
        "pulse-umbra-pairing-v1:{id}:{}:{user_id}:{target_id}",
        approval.link_nonce
      );
      let mut ciphertext = STANDARD
        .decode(&approval.sealed.ciphertext)
        .context("Invalid Umbra connection data.")?;
      let nonce = STANDARD
        .decode(&approval.sealed.iv)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .context("Invalid Umbra connection data.")?;
      let keys: BTreeMap<String, String> =
        serde_json::from_slice(decrypt(&secret, nonce, &aad, &mut ciphertext)?)
          .context("Invalid Umbra connection keys.")?;
      if !valid_clip_keys(&keys, user_id) {
        bail!("Umbra returned invalid clip encryption keys.");
      }
      let connection = Connection {
        origin: self.0.origin.as_str().into(),
        grant: approval.grant,
        keys,
        auto_send: false,
      };
      let mut state = self.0.state.lock().unwrap();
      if !state
        .pairing
        .as_ref()
        .is_some_and(|pairing| pairing.operation == operation)
      {
        drop(state);
        let _ = request(|| {
          self
            .api(Method::DELETE, "link")
            .bearer_auth(&connection.grant.token)
        });
        return Ok(());
      }
      self.store(&connection)?;
      state.notice = format!("Connected to {}.", connection.grant.label);
      state.connection = Some(connection);
      state.pairing = None;
      return Ok(());
    }
    bail!("The Umbra connection expired. Start again in Umbra Clips.");
  }

  pub fn disconnect(&self) -> Result<()> {
    let mut state = self.0.state.lock().unwrap();
    if state.connection.is_some() {
      if let Err(error) = fs::remove_file(&self.0.storage) {
        if error.kind() != std::io::ErrorKind::NotFound {
          return Err(error).context("Could not clear the saved Umbra connection.");
        }
      }
    }
    let previous = state.connection.take();
    state.pairing = None;
    state.jobs.clear();
    state.notice = if previous.is_some() {
      "Disconnected from Umbra."
    } else {
      "Umbra connection cancelled."
    }
    .into();
    if let Some(previous) = previous {
      let worker = self.clone();
      thread::spawn(move || {
        if request(|| {
          worker
            .api(Method::DELETE, "link")
            .bearer_auth(&previous.grant.token)
        })
        .is_err()
        {
          let mut state = worker.0.state.lock().unwrap();
          if state.connection.is_none() && state.pairing.is_none() {
            state.notice = "Disconnected in Umbra Clips. Open Umbra → Settings → Sign-in security to remove the server connection.".into();
          }
        }
      });
    }
    Ok(())
  }

  pub fn set_auto(&self, enabled: bool) -> Result<()> {
    let mut state = self.0.state.lock().unwrap();
    let connection = state
      .connection
      .as_mut()
      .context("Connect an Umbra account first.")?;
    let mut updated = connection.clone();
    updated.auto_send = enabled;
    self.store(&updated)?;
    *connection = updated;
    Ok(())
  }

  pub fn enqueue(&self, path: &Path, automatic: bool) -> Result<()> {
    self.enqueue_inner(path, automatic, None, None)
  }

  fn enqueue_inner(
    &self,
    path: &Path,
    automatic: bool,
    remote: Option<(&str, &str)>,
    destination: Option<Destination>,
  ) -> Result<()> {
    let mut state = self.0.state.lock().unwrap();
    if automatic
      && !state
        .connection
        .as_ref()
        .is_some_and(|connection| connection.auto_send)
    {
      return Ok(());
    }
    let connection = state
      .connection
      .as_ref()
      .context("Connect Umbra from Umbra Clips settings first.")?;
    if let Some((link_id, request_id)) = remote {
      if connection.grant.link_id != link_id {
        bail!("Umbra Clips disconnected from Umbra.");
      }
      if state.jobs.iter().any(|job| job.id == request_id) {
        return Ok(());
      }
    }
    let default_target = connection.grant.target_id.as_str();
    let target = destination
      .as_ref()
      .map_or(default_target, |target| target.id.as_str());
    if state.jobs.iter().any(|job| {
      let existing_target = job
        .destination
        .as_ref()
        .map_or(default_target, |target| target.id.as_str());
      job.path == path
        && existing_target == target
        && matches!(job.status, Status::Queued | Status::Sending)
    }) {
      return Ok(());
    }
    if state
      .jobs
      .iter()
      .filter(|job| matches!(job.status, Status::Queued | Status::Sending))
      .count()
      >= MAX_QUEUE
    {
      state.notice = "The Umbra upload queue is full. This clip was saved locally.".into();
      bail!("The Umbra upload queue is full.");
    }
    if state.jobs.len() >= 12 {
      if let Some(index) = state
        .jobs
        .iter()
        .position(|job| matches!(job.status, Status::Sent | Status::Failed))
      {
        state.jobs.remove(index);
      }
    }
    if let Some(job) = state.jobs.iter_mut().find(|job| {
      remote.is_none()
        && job.destination.is_none()
        && job.status == Status::Failed
        && job.path == path
    }) {
      job.status = Status::Queued;
      job.detail.clear();
    } else {
      let id = remote.map_or_else(
        || Uuid::new_v4().simple().to_string(),
        |(_, request)| request.to_string(),
      );
      state.jobs.push_back(Job {
        id,
        path: path.to_path_buf(),
        status: Status::Queued,
        detail: String::new(),
        destination,
      });
    }
    let _ = self.0.wake.try_send(());
    Ok(())
  }

  pub fn retry(&self, id: &str) -> Result<()> {
    let mut state = self.0.state.lock().unwrap();
    if state
      .jobs
      .iter()
      .filter(|job| matches!(job.status, Status::Queued | Status::Sending))
      .count()
      >= MAX_QUEUE
    {
      bail!("The Umbra upload queue is full.");
    }
    let job = state
      .jobs
      .iter_mut()
      .find(|job| job.id == id && job.status == Status::Failed)
      .context("That failed upload is no longer available.")?;
    job.status = Status::Queued;
    job.detail.clear();
    let _ = self.0.wake.try_send(());
    Ok(())
  }

  pub fn start_picker(&self, recorder: &Arc<Mutex<Recorder>>) {
    let recorder = Arc::downgrade(recorder);
    let sharing = Arc::downgrade(&self.0);
    thread::spawn(move || loop {
      thread::sleep(Duration::from_secs(3));
      let (Some(sharing), Some(recorder)) = (sharing.upgrade(), recorder.upgrade()) else {
        break;
      };
      let sharing = Sharing(sharing);
      let connection = sharing.0.state.lock().unwrap().connection.clone();
      if let Some(connection) = connection {
        sharing.process_picker(&connection, &recorder);
      }
    });
  }

  fn process_picker(&self, connection: &Connection, recorder: &Mutex<Recorder>) {
    let Some(key) = connection
      .keys
      .get(&connection.grant.user_id)
      .and_then(|key| STANDARD.decode(key).ok())
    else {
      return;
    };
    let Ok(requests) = request(|| {
      self
        .api(Method::GET, "library")
        .timeout(Duration::from_secs(5))
        .bearer_auth(&connection.grant.token)
    }) else {
      return;
    };
    let Some(commands) = requests["commands"].as_array() else {
      return;
    };
    for command in commands {
      let Some(id) = command["id"].as_str().filter(|id| valid_hex(id, 32)) else {
        continue;
      };
      if self.ensure_connected(connection).is_err() {
        return;
      }
      let result = self.handle_picker(connection, recorder, &key, id, &command["command"]);
      let result = result.unwrap_or_else(|error| json!({ "error": error.to_string() }));
      let Ok(nonce) = random::<12>() else { return };
      let aad = format!(
        "pulse-umbra-library-v1:{}:{id}:response",
        connection.grant.link_id
      );
      let mut ciphertext = result.to_string().into_bytes();
      if encrypt(&key, nonce, &aad, &mut ciphertext).is_err() {
        continue;
      }
      let reply = json!({ "result": Envelope { iv: STANDARD.encode(nonce), ciphertext: STANDARD.encode(ciphertext) } });
      let _ = request(|| {
        self
          .api(Method::POST, &format!("library/{id}"))
          .timeout(Duration::from_secs(5))
          .bearer_auth(&connection.grant.token)
          .json(&reply)
      });
    }
  }

  fn handle_picker(
    &self,
    connection: &Connection,
    recorder: &Mutex<Recorder>,
    key: &[u8],
    id: &str,
    command: &Value,
  ) -> Result<Value> {
    let command: Envelope =
      serde_json::from_value(command.clone()).context("Invalid Umbra clip request.")?;
    let nonce = STANDARD
      .decode(command.iv)
      .ok()
      .and_then(|bytes| bytes.try_into().ok())
      .context("Invalid Umbra clip request.")?;
    let mut bytes = STANDARD
      .decode(command.ciphertext)
      .context("Invalid Umbra clip request.")?;
    let aad = format!(
      "pulse-umbra-library-v1:{}:{id}:request",
      connection.grant.link_id
    );
    let command: Value = serde_json::from_slice(decrypt(key, nonce, &aad, &mut bytes)?)
      .context("Invalid Umbra clip request.")?;
    match command["action"].as_str() {
      Some("list") => {
        let files = recorder
          .lock()
          .unwrap()
          .files()
          .context("Could not read the Umbra Clips library.")?;
        let eligible = files.into_iter().filter(|file| {
          file["name"]
            .as_str()
            .is_some_and(|name| name.ends_with(".mp4"))
            && file["size"]
              .as_u64()
              .is_some_and(|size| (12..=MAX_BYTES).contains(&size))
        });
        let mut clips = Vec::new();
        let mut bytes = 20;
        for file in eligible.take(100) {
          bytes += file.to_string().len() + 1;
          if bytes > 25_000 {
            break;
          }
          clips.push(file);
        }
        Ok(json!({ "clips": clips }))
      }
      Some("send") => {
        let name = command["name"]
          .as_str()
          .filter(|name| name.ends_with(".mp4"))
          .context("Choose a saved MP4 clip.")?;
        let path = recorder
          .lock()
          .unwrap()
          .media_source(name)
          .context("That clip is no longer available in Umbra Clips.")?;
        let destination = command
          .get("destination")
          .map(|value| serde_json::from_value::<Destination>(value.clone()))
          .transpose()
          .context("Invalid clip destination. Reopen the clip picker.")?;
        if destination.as_ref().is_some_and(|target| {
          !connection.grant.all_chats
            || !valid_hex(&target.id, 32)
            || !valid_hex(&target.fingerprint, 64)
            || !valid_clip_keys(&target.keys, &connection.grant.user_id)
        }) {
          bail!("Invalid clip destination. Reopen the clip picker.");
        }
        self.enqueue_inner(
          &path,
          false,
          Some((&connection.grant.link_id, id)),
          destination,
        )?;
        Ok(json!({ "queued": true }))
      }
      _ => bail!("Invalid Umbra clip request."),
    }
  }

  fn process_queue(&self) {
    loop {
      let (connection, id, path, destination) = {
        let mut state = self.0.state.lock().unwrap();
        let Some(connection) = state.connection.clone() else {
          return;
        };
        let Some(job) = state
          .jobs
          .iter_mut()
          .find(|job| job.status == Status::Queued)
        else {
          return;
        };
        job.status = Status::Sending;
        (
          connection,
          job.id.clone(),
          job.path.clone(),
          job.destination.clone(),
        )
      };
      let result = self.send(&connection, &id, &path, destination.as_ref());
      let mut state = self.0.state.lock().unwrap();
      if let Some(job) = state.jobs.iter_mut().find(|job| job.id == id) {
        match result {
          Ok(()) => {
            job.status = Status::Sent;
            job.detail.clear();
            job.destination = None;
          }
          Err(error) => {
            job.status = Status::Failed;
            job.detail = error.to_string();
          }
        }
      }
    }
  }

  fn send(
    &self,
    connection: &Connection,
    job_id: &str,
    path: &Path,
    destination: Option<&Destination>,
  ) -> Result<()> {
    let clips = |method, suffix: &str| {
      self
        .api(method, &format!("clips/{suffix}"))
        .bearer_auth(&connection.grant.token)
    };
    self.ensure_connected(connection)?;
    if request(|| clips(Method::GET, job_id))?["sent"].as_bool() == Some(true) {
      return Ok(());
    }
    if path.extension().and_then(|value| value.to_str()) != Some("mp4")
      || fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file())
    {
      bail!("Choose a saved MP4 clip.");
    }
    let mut file = File::open(path).context("That clip is no longer available.")?;
    let size = file.metadata()?.len();
    if !(12..=MAX_BYTES).contains(&size) {
      bail!("Umbra accepts MP4 clips up to 750 MB.");
    }
    let mut magic = [0; 12];
    file.read_exact(&mut magic)?;
    if &magic[4..8] != b"ftyp" {
      bail!("This file is not a supported MP4 clip.");
    }
    file.seek(SeekFrom::Start(0))?;
    let id = hex(&random::<16>()?);
    let prefix = random::<8>()?;
    let prefix_base64 = STANDARD.encode(prefix);
    let key = random::<32>()?;
    let chunk_count = size.div_ceil(CHUNK_SIZE as u64);
    let mut chunk_hashes = Vec::with_capacity(chunk_count as usize);
    let mut registration = json!({ "id": id, "size": size, "ivPrefix": prefix_base64 });
    if let Some(destination) = destination {
      registration["targetId"] = json!(destination.id);
      registration["targetFingerprint"] = json!(destination.fingerprint);
    }
    if request(|| clips(Method::POST, job_id).json(&registration))?["sent"].as_bool() == Some(true)
    {
      return Ok(());
    }

    for index in 0..chunk_count {
      self.ensure_connected(connection)?;
      let mut chunk = vec![0; (size - index * CHUNK_SIZE as u64).min(CHUNK_SIZE as u64) as usize];
      file
        .read_exact(&mut chunk)
        .context("The clip changed before it could be sent.")?;
      chunk_hashes.push(sha256(&chunk));
      let mut nonce = [0; 12];
      nonce[..8].copy_from_slice(&prefix);
      nonce[8..].copy_from_slice(&(index as u32).to_be_bytes());
      encrypt(
        &key,
        nonce,
        &format!("pulse-group-file-v1:umbra:{id}:{index}"),
        &mut chunk,
      )?;
      let endpoint = format!("{id}/{index}");
      request(|| {
        clips(Method::PUT, &endpoint)
          .header("Content-Type", "application/octet-stream")
          .body(chunk.clone())
      })?;
      if let Some(job) = self
        .0
        .state
        .lock()
        .unwrap()
        .jobs
        .iter_mut()
        .find(|job| job.id == job_id)
      {
        job.detail = format!("{}%", (index + 1) * 100 / chunk_count);
      }
    }

    let name: String = path
      .file_name()
      .unwrap_or_default()
      .to_string_lossy()
      .chars()
      .take(120)
      .collect();
    let metadata = json!({ "id": id, "name": name, "type": "video/mp4", "size": size, "chunkCount": chunk_count, "ivPrefix": prefix_base64, "chunkHashes": chunk_hashes, "clipKey": STANDARD.encode(key) });
    let content = format!("PULSE_ATTACHMENT_V2:{metadata}");
    let mut envelopes = BTreeMap::new();
    for (member, key) in destination.map_or(&connection.keys, |target| &target.keys) {
      let mut ids = [connection.grant.user_id.as_str(), member];
      ids.sort_unstable();
      let aad = format!("pulse-dm-v1:{}:{}", ids[0], ids[1]);
      let nonce = random::<12>()?;
      let mut encrypted = content.as_bytes().to_vec();
      encrypt(&STANDARD.decode(key)?, nonce, &aad, &mut encrypted)?;
      envelopes.insert(
        member,
        Envelope {
          iv: STANDARD.encode(nonce),
          ciphertext: STANDARD.encode(encrypted),
        },
      );
    }
    self.ensure_connected(connection)?;
    let endpoint = format!("{job_id}/publish");
    let publish = json!({ "id": id, "envelopes": envelopes });
    request(|| clips(Method::POST, &endpoint).json(&publish))?;
    Ok(())
  }

  fn ensure_connected(&self, connection: &Connection) -> Result<()> {
    if !self
      .0
      .state
      .lock()
      .unwrap()
      .connection
      .as_ref()
      .is_some_and(|current| current.grant.link_id == connection.grant.link_id)
    {
      bail!("Umbra Clips disconnected from Umbra.");
    }
    Ok(())
  }

  fn api(&self, method: Method, endpoint: &str) -> RequestBuilder {
    self.0.client.request(
      method,
      self
        .0
        .origin
        .join(&format!("/api/umbra/{endpoint}"))
        .expect("fixed Umbra API route"),
    )
  }

  fn store(&self, connection: &Connection) -> Result<()> {
    let encrypted = protect(&serde_json::to_vec(connection)?, true)?;
    let temp = self.0.storage.with_extension("tmp");
    fs::write(&temp, encrypted).context("Could not save the Umbra connection.")?;
    fs::rename(temp, &self.0.storage).context("Could not update the saved Umbra connection.")
  }
}

fn request(build: impl Fn() -> RequestBuilder) -> Result<Value> {
  for attempt in 0..3 {
    match build().send() {
      Ok(response) => {
        let status = response.status();
        if !status.is_server_error() || attempt == 2 {
          let body: Value = serde_json::from_reader(response.take(256 * 1024))
            .context("Umbra returned an unexpected response.")?;
          if !status.is_success() {
            bail!(
              "{}",
              body["error"]
                .as_str()
                .unwrap_or("Umbra rejected the request.")
            );
          }
          return Ok(body);
        }
      }
      Err(_) if attempt == 2 => {
        bail!("Could not reach Umbra. Check your connection and try again.")
      }
      Err(_) => {}
    }
    thread::sleep(Duration::from_secs(1 + attempt));
  }
  unreachable!()
}

fn open_browser(url: &Url) -> bool {
  let target = HSTRING::from(url.as_str());
  unsafe {
    ShellExecuteW(
      None,
      w!("open"),
      &target,
      PCWSTR::null(),
      PCWSTR::null(),
      SW_SHOWNORMAL,
    )
    .0 as isize
      > 32
  }
}

fn valid_hex(value: &str, len: usize) -> bool {
  value.len() == len
    && value
      .bytes()
      .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn protect(bytes: &[u8], encrypt: bool) -> Result<Vec<u8>> {
  let input = CRYPT_INTEGER_BLOB {
    cbData: bytes.len().try_into()?,
    pbData: bytes.as_ptr().cast_mut(),
  };
  let mut output = CRYPT_INTEGER_BLOB::default();
  unsafe {
    if encrypt {
      CryptProtectData(
        &input,
        w!("Umbra Clips sharing"),
        None,
        None,
        None,
        CRYPTPROTECT_UI_FORBIDDEN,
        &mut output,
      )
    } else {
      CryptUnprotectData(
        &input,
        None,
        None,
        None,
        None,
        CRYPTPROTECT_UI_FORBIDDEN,
        &mut output,
      )
    }
    .map_err(|_| {
      anyhow!(
        "Windows could not {} the Umbra connection.",
        if encrypt { "protect" } else { "read" }
      )
    })?;
    let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
    let _ = LocalFree(HLOCAL(output.pbData.cast()));
    Ok(bytes)
  }
}
