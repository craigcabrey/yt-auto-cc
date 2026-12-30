use anyhow::{Context, Result, anyhow};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use std::time::Duration;
use tracing::{debug, trace};
use uuid::Uuid;

pub const BASE_URL: &str = "https://www.youtube.com/api/lounge";

#[derive(Debug)]
pub enum LoungeError {
    AuthExpired(StatusCode),
    SessionExpired(StatusCode, String),
    Http(reqwest::Error),
    Protocol(String),
}

impl fmt::Display for LoungeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AuthExpired(code) => write!(f, "Lounge token expired or unauthorized ({code})"),
            Self::SessionExpired(code, body) => {
                if body.is_empty() {
                    write!(f, "Lounge session expired ({code})")
                } else {
                    write!(f, "Lounge session expired ({code}): {body}")
                }
            }
            Self::Http(err) => write!(f, "HTTP error: {err}"),
            Self::Protocol(msg) => write!(f, "Lounge protocol error: {msg}"),
        }
    }
}

impl std::error::Error for LoungeError {}

impl From<reqwest::Error> for LoungeError {
    fn from(value: reqwest::Error) -> Self {
        Self::Http(value)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScreenInfo {
    #[serde(rename = "screenId")]
    pub screen_id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Deserialize)]
struct GetScreenResponse {
    screen: ScreenInfo,
}

#[derive(Debug, Deserialize)]
struct LoungeTokenBatchResponse {
    screens: Vec<LoungeTokenEntry>,
}

#[derive(Debug, Deserialize)]
struct LoungeTokenEntry {
    #[serde(rename = "loungeToken")]
    lounge_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoungeDevice {
    pub id: Option<String>,
    pub name: Option<String>,
    pub device_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoungeEvent {
    SessionId(String),
    GSessionId(String),
    Noop,
    NowPlaying {
        video_id: Option<String>,
        state: Option<i64>,
    },
    StateChange {
        video_id: Option<String>,
        state: Option<i64>,
    },
    SubtitlesTrackChanged {
        video_id: Option<String>,
        language_code: String,
    },
    AdPlaying {
        video_id: Option<String>,
    },
    AdStateChange {
        ad_state: i64,
        video_id: Option<String>,
    },
    LoungeStatus {
        devices: Vec<LoungeDevice>,
        has_lounge_screen: bool,
    },
    RemoteDisconnected,
    ScreenDisconnected,
    Unknown(String),
}

/// Incremental parser for Google BrowserChannel length-prefixed JSON chunks:
/// `<decimal_utf16_len>\n<json_payload>`
#[derive(Debug, Default)]
pub struct ChunkParser {
    buffer: Vec<u8>,
}

impl ChunkParser {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Value>> {
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();

        loop {
            // Skip any leading blank newlines between chunks.
            let trim_pos = self
                .buffer
                .iter()
                .position(|&b| b != b'\r' && b != b'\n')
                .unwrap_or(self.buffer.len());
            if trim_pos > 0 {
                self.buffer.drain(..trim_pos);
            }

            if self.buffer.is_empty() {
                break;
            }

            let Some(nl_pos) = self.buffer.iter().position(|&b| b == b'\n') else {
                break;
            };

            let len_slice = &self.buffer[..nl_pos];
            let len_str = std::str::from_utf8(len_slice)
                .map_err(|e| anyhow!("Invalid UTF-8 in chunk length header: {e}"))?
                .trim();
            let expected_utf16_len: usize = len_str
                .parse()
                .map_err(|e| anyhow!("Invalid BrowserChannel chunk length '{len_str}': {e}"))?;

            let payload_start = nl_pos + 1;
            if expected_utf16_len == 0 {
                self.buffer.drain(..payload_start);
                continue;
            }

            let Some(payload_end) =
                find_utf16_boundary(&self.buffer[payload_start..], expected_utf16_len)
            else {
                // Incomplete chunk (either fewer chars than declared or split UTF-8 char).
                break;
            };

            let total_end = payload_start + payload_end;
            let payload_str = std::str::from_utf8(&self.buffer[payload_start..total_end])
                .map_err(|e| anyhow!("Invalid UTF-8 in BrowserChannel chunk payload: {e}"))?;

            let value: Value = serde_json::from_str(payload_str.trim())
                .with_context(|| format!("Failed to parse chunk JSON: {payload_str}"))?;
            out.push(value);

            self.buffer.drain(..total_end);
        }

        Ok(out)
    }
}

/// Returns the byte offset covering `target_utf16_units` in `bytes`.
/// Returns `Ok`-style `Some(offset)` when enough complete UTF-8 characters are present,
/// or `None` if more bytes are needed. If an invalid UTF-8 sequence is encountered,
/// returns `None` only when it is incomplete at the end of the slice.
fn find_utf16_boundary(bytes: &[u8], target_utf16_units: usize) -> Option<usize> {
    if bytes.is_empty() || target_utf16_units == 0 {
        return None;
    }

    let (valid_str, truncated_or_invalid) = match std::str::from_utf8(bytes) {
        Ok(valid) => (valid, Ok(())),
        Err(err) => {
            let valid = std::str::from_utf8(&bytes[..err.valid_up_to()]).unwrap();
            (valid, Err(err))
        }
    };

    let mut byte_idx = 0usize;
    let mut utf16_units = 0usize;
    for ch in valid_str.chars() {
        utf16_units += ch.len_utf16();
        byte_idx += ch.len_utf8();
        if utf16_units >= target_utf16_units {
            return Some(byte_idx);
        }
    }

    match truncated_or_invalid {
        Ok(()) => None,
        Err(err) => {
            // Truncated multi-byte UTF-8 sequence at end of buffer: wait for more bytes.
            err.error_len()?;
            // Invalid UTF-8 byte inside payload: let caller report the UTF-8 error.
            Some(bytes.len())
        }
    }
}

/// Parses a BrowserChannel batch JSON array into `(max_aid, events)`.
pub fn parse_batch(value: &Value) -> (Option<u64>, Vec<LoungeEvent>) {
    let mut max_aid: Option<u64> = None;
    let mut events = Vec::new();

    let Some(items) = value.as_array() else {
        trace!("Skipping non-array BrowserChannel payload: {value}");
        return (None, events);
    };

    for item in items {
        let Some(pair) = item.as_array() else {
            continue;
        };
        if let Some(aid) = pair.first().and_then(|v| v.as_u64()) {
            max_aid = Some(max_aid.map_or(aid, |prev| prev.max(aid)));
        }
        let Some(cmd) = pair.get(1).and_then(|v| v.as_array()) else {
            continue;
        };
        let Some(event_name) = cmd.first().and_then(|v| v.as_str()) else {
            continue;
        };

        let event = match event_name {
            "c" => match cmd.get(1).and_then(|v| v.as_str()) {
                Some(sid) => LoungeEvent::SessionId(sid.to_string()),
                None => LoungeEvent::Unknown("c".to_string()),
            },
            "S" => match cmd.get(1).and_then(|v| v.as_str()) {
                Some(gsid) => LoungeEvent::GSessionId(gsid.to_string()),
                None => LoungeEvent::Unknown("S".to_string()),
            },
            "noop" => LoungeEvent::Noop,
            "nowPlaying" => {
                let payload = cmd.get(1);
                LoungeEvent::NowPlaying {
                    video_id: payload.and_then(|p| get_nonempty_str(p, "videoId")),
                    state: payload.and_then(|p| get_i64(p, "state")),
                }
            }
            "onStateChange" => {
                let payload = cmd.get(1);
                LoungeEvent::StateChange {
                    video_id: payload.and_then(|p| get_nonempty_str(p, "videoId")),
                    state: payload.and_then(|p| get_i64(p, "state")),
                }
            }
            "onSubtitlesTrackChanged" => {
                let payload = cmd.get(1);
                LoungeEvent::SubtitlesTrackChanged {
                    video_id: payload.and_then(|p| get_nonempty_str(p, "videoId")),
                    language_code: payload
                        .and_then(|p| p.get("languageCode"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                }
            }
            "adPlaying" => {
                let payload = cmd.get(1);
                LoungeEvent::AdPlaying {
                    video_id: payload.and_then(|p| get_nonempty_str(p, "videoId")),
                }
            }
            "onAdStateChange" => {
                let payload = cmd.get(1);
                let ad_state = payload.and_then(|p| get_i64(p, "adState")).unwrap_or(0);
                LoungeEvent::AdStateChange {
                    ad_state,
                    video_id: payload.and_then(|p| get_nonempty_str(p, "videoId")),
                }
            }
            "loungeStatus" => {
                let devices = cmd.get(1).map(parse_lounge_devices).unwrap_or_default();
                let has_lounge_screen = devices
                    .iter()
                    .any(|d| d.device_type.as_deref() == Some("LOUNGE_SCREEN"));
                LoungeEvent::LoungeStatus {
                    devices,
                    has_lounge_screen,
                }
            }
            "remoteDisconnected" => LoungeEvent::RemoteDisconnected,
            "screenDisconnected" => LoungeEvent::ScreenDisconnected,
            other => LoungeEvent::Unknown(other.to_string()),
        };

        events.push(event);
    }

    (max_aid, events)
}

fn parse_lounge_devices(payload: &Value) -> Vec<LoungeDevice> {
    let devices_value = match payload.get("devices") {
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok(),
        Some(other) => Some(other.clone()),
        None => None,
    };

    let Some(Value::Array(arr)) = devices_value else {
        return Vec::new();
    };

    arr.iter()
        .map(|entry| LoungeDevice {
            id: entry.get("id").and_then(|v| v.as_str()).map(String::from),
            name: entry.get("name").and_then(|v| v.as_str()).map(String::from),
            device_type: entry.get("type").and_then(|v| v.as_str()).map(String::from),
        })
        .collect()
}

fn get_nonempty_str(val: &Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn get_i64(val: &Value, key: &str) -> Option<i64> {
    match val.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn normalize_pairing_code(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect()
}

fn random_zx() -> String {
    Uuid::new_v4().simple().to_string()[..12].to_string()
}

fn build_api_client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(20))
        .build()
        .context("Failed to build HTTP client")
}

fn build_longpoll_client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(90))
        .build()
        .context("Failed to build long-poll HTTP client")
}

pub async fn get_screen(pairing_code: &str) -> Result<ScreenInfo> {
    get_screen_with_base(BASE_URL, pairing_code).await
}

pub async fn get_screen_with_base(base_url: &str, pairing_code: &str) -> Result<ScreenInfo> {
    let clean = normalize_pairing_code(pairing_code);
    if clean.is_empty() {
        return Err(anyhow!("Pairing code is empty"));
    }

    let client = build_api_client()?;
    let url = format!("{base_url}/pairing/get_screen");
    let resp = client
        .post(&url)
        .form(&[("pairing_code", clean.as_str())])
        .send()
        .await
        .context("Failed to send get_screen request")?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("get_screen failed ({status}): {body}"));
    }

    let parsed: GetScreenResponse = serde_json::from_str(&body)
        .with_context(|| format!("Failed to parse get_screen response: {body}"))?;
    Ok(parsed.screen)
}

pub async fn get_lounge_token_with_base(base_url: &str, screen_id: &str) -> Result<String> {
    let client = build_api_client()?;
    let url = format!("{base_url}/pairing/get_lounge_token_batch");
    let resp = client
        .post(&url)
        .form(&[("screen_ids", screen_id)])
        .send()
        .await
        .context("Failed to send get_lounge_token_batch request")?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("get_lounge_token_batch failed ({status}): {body}"));
    }

    let parsed: LoungeTokenBatchResponse = serde_json::from_str(&body)
        .with_context(|| format!("Failed to parse get_lounge_token_batch response: {body}"))?;
    parsed
        .screens
        .into_iter()
        .next()
        .map(|s| s.lounge_token)
        .ok_or_else(|| anyhow!("No lounge token returned for screen_id '{screen_id}'"))
}

pub struct LoungeClient {
    base_url: String,
    screen_id: String,
    remote_id: String,
    remote_name: String,
    lounge_token: Option<String>,
    sid: Option<String>,
    gsessionid: Option<String>,
    last_aid: u64,
    rid: u64,
    ofs: u64,
    api_client: Client,
    longpoll_client: Client,
}

impl LoungeClient {
    pub fn new(screen_id: impl Into<String>, remote_name: impl Into<String>) -> Result<Self> {
        Ok(Self {
            base_url: BASE_URL.to_string(),
            screen_id: screen_id.into(),
            remote_id: Uuid::new_v4().to_string(),
            remote_name: remote_name.into(),
            lounge_token: None,
            sid: None,
            gsessionid: None,
            last_aid: 0,
            rid: 1,
            ofs: 0,
            api_client: build_api_client()?,
            longpoll_client: build_longpoll_client()?,
        })
    }

    pub fn clear_session(&mut self) {
        self.sid = None;
        self.gsessionid = None;
        self.last_aid = 0;
        self.rid = 1;
        self.ofs = 0;
    }

    pub fn clear_token(&mut self) {
        self.lounge_token = None;
        self.clear_session();
    }

    pub async fn refresh_lounge_token(&mut self) -> Result<String> {
        let token = get_lounge_token_with_base(&self.base_url, &self.screen_id).await?;
        self.lounge_token = Some(token.clone());
        Ok(token)
    }

    pub async fn ensure_lounge_token(&mut self) -> Result<String> {
        if let Some(tok) = &self.lounge_token {
            Ok(tok.clone())
        } else {
            self.refresh_lounge_token().await
        }
    }

    pub fn record_aid(&mut self, aid: Option<u64>) {
        if let Some(a) = aid
            && a > self.last_aid
        {
            self.last_aid = a;
        }
    }

    pub async fn bind(&mut self) -> std::result::Result<Vec<LoungeEvent>, LoungeError> {
        let token = self
            .lounge_token
            .clone()
            .ok_or_else(|| LoungeError::Protocol("Missing lounge token before bind".into()))?;

        self.clear_session();

        let zx = random_zx();
        let url = format!("{}/bc/bind", self.base_url);
        let resp = self
            .api_client
            .post(&url)
            .header("X-YouTube-LoungeId-Token", &token)
            .query(&[
                ("device", "REMOTE_CONTROL"),
                ("id", self.remote_id.as_str()),
                ("name", self.remote_name.as_str()),
                ("mdx-version", "3"),
                ("loungeIdToken", token.as_str()),
                ("VER", "8"),
                ("v", "2"),
                ("t", "1"),
                ("ui", "1"),
                ("RID", "1"),
                ("CVER", "1"),
                ("zx", zx.as_str()),
            ])
            .form(&[("count", "0")])
            .send()
            .await?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        check_session_status(status, &body)?;

        let mut parser = ChunkParser::new();
        let chunks = parser
            .push(body.as_bytes())
            .map_err(|e| LoungeError::Protocol(format!("Failed to parse bind response: {e}")))?;

        let mut all_events = Vec::new();
        for chunk in chunks {
            let (aid, events) = parse_batch(&chunk);
            self.record_aid(aid);
            for ev in events {
                match &ev {
                    LoungeEvent::SessionId(sid) => self.sid = Some(sid.clone()),
                    LoungeEvent::GSessionId(gsid) => self.gsessionid = Some(gsid.clone()),
                    _ => {}
                }
                all_events.push(ev);
            }
        }

        if self.sid.is_none() || self.gsessionid.is_none() {
            return Err(LoungeError::Protocol(
                "Bind response did not contain both SID and gsessionid".into(),
            ));
        }

        debug!(
            sid = self.sid.as_deref().unwrap_or(""),
            aid = self.last_aid,
            initial_events = all_events.len(),
            "Bound to YouTube Lounge session"
        );
        Ok(all_events)
    }

    /// Opens the long-poll GET `/bc/bind` stream.
    /// Feed bytes from `resp.chunk().await` into a `ChunkParser`, then pass parsed batches to
    /// `parse_batch` and `self.record_aid`.
    pub async fn open_subscribe_stream(
        &self,
    ) -> std::result::Result<reqwest::Response, LoungeError> {
        let token = self
            .lounge_token
            .as_deref()
            .ok_or_else(|| LoungeError::Protocol("Missing lounge token".into()))?;
        let sid = self
            .sid
            .as_deref()
            .ok_or_else(|| LoungeError::Protocol("Missing SID".into()))?;
        let gsessionid = self
            .gsessionid
            .as_deref()
            .ok_or_else(|| LoungeError::Protocol("Missing gsessionid".into()))?;

        let aid_str = self.last_aid.to_string();
        let zx = random_zx();
        let url = format!("{}/bc/bind", self.base_url);

        let resp = self
            .longpoll_client
            .get(&url)
            .header("X-YouTube-LoungeId-Token", token)
            .query(&[
                ("device", "REMOTE_CONTROL"),
                ("id", self.remote_id.as_str()),
                ("name", self.remote_name.as_str()),
                ("mdx-version", "3"),
                ("loungeIdToken", token),
                ("VER", "8"),
                ("v", "2"),
                ("t", "1"),
                ("ui", "1"),
                ("RID", "rpc"),
                ("SID", sid),
                ("CI", "0"),
                ("AID", aid_str.as_str()),
                ("gsessionid", gsessionid),
                ("TYPE", "xmlhttp"),
                ("CVER", "1"),
                ("zx", zx.as_str()),
            ])
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(check_session_status(status, &body).unwrap_err());
        }

        Ok(resp)
    }

    pub async fn send_command(
        &mut self,
        command: &str,
        params: &[(&str, &str)],
    ) -> std::result::Result<(), LoungeError> {
        let token = self
            .lounge_token
            .clone()
            .ok_or_else(|| LoungeError::Protocol("Missing lounge token".into()))?;
        let sid = self
            .sid
            .clone()
            .ok_or_else(|| LoungeError::Protocol("Missing SID".into()))?;
        let gsessionid = self
            .gsessionid
            .clone()
            .ok_or_else(|| LoungeError::Protocol("Missing gsessionid".into()))?;

        self.rid += 1;
        let rid_str = self.rid.to_string();
        let aid_str = self.last_aid.to_string();
        let ofs_str = self.ofs.to_string();
        self.ofs += 1;
        let zx = random_zx();

        let mut form: Vec<(String, String)> = Vec::with_capacity(3 + params.len());
        form.push(("count".to_string(), "1".to_string()));
        form.push(("ofs".to_string(), ofs_str));
        form.push(("req0__sc".to_string(), command.to_string()));
        for (k, v) in params {
            form.push((format!("req0_{k}"), (*v).to_string()));
        }

        let url = format!("{}/bc/bind", self.base_url);
        let resp = self
            .api_client
            .post(&url)
            .header("X-YouTube-LoungeId-Token", &token)
            .query(&[
                ("device", "REMOTE_CONTROL"),
                ("id", self.remote_id.as_str()),
                ("name", self.remote_name.as_str()),
                ("mdx-version", "3"),
                ("loungeIdToken", token.as_str()),
                ("VER", "8"),
                ("v", "2"),
                ("t", "1"),
                ("ui", "1"),
                ("SID", sid.as_str()),
                ("gsessionid", gsessionid.as_str()),
                ("RID", rid_str.as_str()),
                ("AID", aid_str.as_str()),
                ("CVER", "1"),
                ("zx", zx.as_str()),
            ])
            .form(&form)
            .send()
            .await?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        check_session_status(status, &body)?;
        debug!(command, ?params, "Sent Lounge command");
        Ok(())
    }

    pub async fn set_subtitles_track(
        &mut self,
        video_id: &str,
        language_code: &str,
    ) -> std::result::Result<(), LoungeError> {
        self.send_command(
            "setSubtitlesTrack",
            &[("videoId", video_id), ("languageCode", language_code)],
        )
        .await
    }
}

fn check_session_status(status: StatusCode, body: &str) -> std::result::Result<(), LoungeError> {
    if status.is_success() {
        return Ok(());
    }
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(LoungeError::AuthExpired(status)),
        StatusCode::NOT_FOUND | StatusCode::GONE | StatusCode::BAD_REQUEST => {
            Err(LoungeError::SessionExpired(status, body.to_string()))
        }
        _ => Err(LoungeError::Protocol(format!(
            "Unexpected HTTP status {status}: {body}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_parser_single_and_multiple_chunks() {
        let p1 = "[[0,[\"c\",\"SID123\",\"\",8]]]\n";
        let p2 = "[[1,[\"S\",\"GSID456\"]]]\n";
        let stream = format!(
            "{}\n{}{}\n{}",
            p1.encode_utf16().count(),
            p1,
            p2.encode_utf16().count(),
            p2
        );

        let mut parser = ChunkParser::new();
        let vals = parser.push(stream.as_bytes()).unwrap();
        assert_eq!(vals.len(), 2);

        let (aid1, ev1) = parse_batch(&vals[0]);
        assert_eq!(aid1, Some(0));
        assert_eq!(ev1, vec![LoungeEvent::SessionId("SID123".into())]);

        let (aid2, ev2) = parse_batch(&vals[1]);
        assert_eq!(aid2, Some(1));
        assert_eq!(ev2, vec![LoungeEvent::GSessionId("GSID456".into())]);
    }

    #[test]
    fn chunk_parser_handles_split_chunks_and_nested_escaped_json() {
        let payload = "[[5,[\"loungeStatus\",{\"devices\":\"[{\\\"id\\\":\\\"1\\\",\\\"name\\\":\\\"TV\\\",\\\"type\\\":\\\"LOUNGE_SCREEN\\\"}]\"}]]]\n";
        let full = format!("{}\n{}", payload.encode_utf16().count(), payload);
        let bytes = full.as_bytes();

        let mut parser = ChunkParser::new();
        let mut collected = Vec::new();
        // Feed 3 bytes at a time across header and JSON payload boundaries.
        for chunk in bytes.chunks(3) {
            collected.extend(parser.push(chunk).unwrap());
        }

        assert_eq!(collected.len(), 1);
        let (aid, events) = parse_batch(&collected[0]);
        assert_eq!(aid, Some(5));
        assert_eq!(
            events,
            vec![LoungeEvent::LoungeStatus {
                devices: vec![LoungeDevice {
                    id: Some("1".into()),
                    name: Some("TV".into()),
                    device_type: Some("LOUNGE_SCREEN".into()),
                }],
                has_lounge_screen: true,
            }]
        );
    }

    #[test]
    fn chunk_parser_uses_utf16_length_and_handles_split_utf8() {
        // Emoji is 4 UTF-8 bytes and 2 UTF-16 code units.
        let payload = "[[2,[\"nowPlaying\",{\"videoId\":\"abc\",\"title\":\"hi 📺 ok\"}]]]\n";
        let utf16_len = payload.encode_utf16().count();
        assert_ne!(utf16_len, payload.len());
        let full = format!("{utf16_len}\n{payload}");
        let bytes = full.as_bytes();

        let mut parser = ChunkParser::new();
        let mut collected = Vec::new();
        // Feed 1 byte at a time so multi-byte UTF-8 characters are split across pushes.
        for b in bytes {
            collected.extend(parser.push(std::slice::from_ref(b)).unwrap());
        }

        assert_eq!(collected.len(), 1);
        let (aid, events) = parse_batch(&collected[0]);
        assert_eq!(aid, Some(2));
        assert_eq!(
            events,
            vec![LoungeEvent::NowPlaying {
                video_id: Some("abc".into()),
                state: None,
            }]
        );
    }

    #[test]
    fn parse_batch_handles_all_key_events() {
        let batch: Value = serde_json::json!([
            [10, ["nowPlaying", { "videoId": "v123", "state": "1" }]],
            [11, ["onStateChange", { "videoId": "v123", "state": 2 }]],
            [12, ["onSubtitlesTrackChanged", { "videoId": "v123", "languageCode": "en" }]],
            [13, ["onSubtitlesTrackChanged", { "videoId": "v123" }]],
            [14, ["adPlaying", { "videoId": "ad9" }]],
            [15, ["onAdStateChange", { "adState": "0", "videoId": "v123" }]],
            [16, ["noop"]],
            [17, ["remoteDisconnected"]]
        ]);

        let (aid, events) = parse_batch(&batch);
        assert_eq!(aid, Some(17));
        assert_eq!(
            events,
            vec![
                LoungeEvent::NowPlaying {
                    video_id: Some("v123".into()),
                    state: Some(1),
                },
                LoungeEvent::StateChange {
                    video_id: Some("v123".into()),
                    state: Some(2),
                },
                LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("v123".into()),
                    language_code: "en".into(),
                },
                LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("v123".into()),
                    language_code: "".into(),
                },
                LoungeEvent::AdPlaying {
                    video_id: Some("ad9".into()),
                },
                LoungeEvent::AdStateChange {
                    ad_state: 0,
                    video_id: Some("v123".into()),
                },
                LoungeEvent::Noop,
                LoungeEvent::RemoteDisconnected,
            ]
        );
    }

    #[test]
    fn normalize_pairing_code_strips_spaces_and_dashes() {
        assert_eq!(normalize_pairing_code("123-456 789-012"), "123456789012");
        assert_eq!(normalize_pairing_code(" 123 456 "), "123456");
    }
}
