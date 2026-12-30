use crate::config::DeviceConfig;
use crate::controller::{CaptionController, ControllerAction, ControllerConfig};
use crate::lounge::{ChunkParser, LoungeClient, LoungeError, LoungeEvent, parse_batch};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{debug, error, info, trace, warn};

const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const HEALTHY_SESSION_DURATION: Duration = Duration::from_secs(30);

pub async fn run_device(
    device: DeviceConfig,
    global_language: String,
    global_re_enable_on_drop: bool,
    remote_name: String,
    mut shutdown: watch::Receiver<bool>,
) {
    let language = device.effective_language(&global_language);
    let re_enable_on_drop = device.effective_re_enable_on_drop(global_re_enable_on_drop);

    info!(
        device = %device.name,
        screen_id = %device.screen_id,
        language = %language,
        re_enable_on_drop,
        "Starting device watcher"
    );

    let mut client = match LoungeClient::new(&device.screen_id, &remote_name) {
        Ok(c) => c,
        Err(err) => {
            error!(device = %device.name, error = %err, "Failed to initialize HTTP client");
            return;
        }
    };

    let mut controller = CaptionController::new(ControllerConfig::new(language, re_enable_on_drop));
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if *shutdown.borrow() {
            info!(device = %device.name, "Shutdown requested; exiting device task");
            return;
        }

        let session_started = Instant::now();
        let result = run_session(&device.name, &mut client, &mut controller, &mut shutdown).await;

        if *shutdown.borrow() {
            info!(device = %device.name, "Device task shut down cleanly");
            return;
        }

        if session_started.elapsed() >= HEALTHY_SESSION_DURATION {
            backoff = INITIAL_BACKOFF;
        }

        match result {
            Ok(()) => {
                info!(
                    device = %device.name,
                    retry_in_secs = backoff.as_secs(),
                    "Session closed; reconnecting"
                );
            }
            Err(SessionExit::AuthExpired(msg)) => {
                warn!(
                    device = %device.name,
                    error = %msg,
                    retry_in_secs = backoff.as_secs(),
                    "Lounge token expired; clearing token and reconnecting"
                );
                client.clear_token();
            }
            Err(SessionExit::Reconnect(msg)) => {
                warn!(
                    device = %device.name,
                    error = %msg,
                    retry_in_secs = backoff.as_secs(),
                    "Session interrupted; reconnecting"
                );
                client.clear_session();
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!(device = %device.name, "Device task shut down during backoff");
                    return;
                }
            }
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

enum SessionExit {
    AuthExpired(String),
    Reconnect(String),
}

async fn run_session(
    device_name: &str,
    client: &mut LoungeClient,
    controller: &mut CaptionController,
    shutdown: &mut watch::Receiver<bool>,
) -> std::result::Result<(), SessionExit> {
    if let Err(err) = client.ensure_lounge_token().await {
        return Err(SessionExit::AuthExpired(err.to_string()));
    }

    let initial_events = match client.bind().await {
        Ok(events) => events,
        Err(LoungeError::AuthExpired(code)) => {
            return Err(SessionExit::AuthExpired(format!("bind returned {code}")));
        }
        Err(err) => return Err(SessionExit::Reconnect(err.to_string())),
    };

    info!(device = %device_name, "Connected to YouTube Lounge session");
    let mut screen_connected = true;

    for ev in initial_events {
        if !handle_event(device_name, client, controller, ev, &mut screen_connected).await? {
            return Ok(());
        }
    }

    // Re-open long-poll GET requests in a loop while the Lounge session remains valid.
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }

        let mut resp = match client.open_subscribe_stream().await {
            Ok(r) => r,
            Err(LoungeError::AuthExpired(code)) => {
                return Err(SessionExit::AuthExpired(format!(
                    "subscribe returned {code}"
                )));
            }
            Err(err) => return Err(SessionExit::Reconnect(err.to_string())),
        };

        let mut parser = ChunkParser::new();

        loop {
            let chunk_res = tokio::select! {
                res = resp.chunk() => res,
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return Ok(());
                    }
                    continue;
                }
            };

            let chunk = match chunk_res {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    debug!(device = %device_name, "Long-poll connection ended cleanly; resuming");
                    break;
                }
                Err(err) => {
                    if err.is_timeout() {
                        debug!(device = %device_name, "Long-poll read timed out; resuming");
                        break;
                    }
                    return Err(SessionExit::Reconnect(format!("stream read error: {err}")));
                }
            };

            let batches = parser
                .push(&chunk)
                .map_err(|e| SessionExit::Reconnect(format!("chunk parse error: {e}")))?;

            for batch in batches {
                let (aid, events) = parse_batch(&batch);
                client.record_aid(aid);
                for ev in events {
                    if !handle_event(device_name, client, controller, ev, &mut screen_connected)
                        .await?
                    {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Processes a single event. Returns `Ok(true)` to continue the session,
/// or `Ok(false)` to reconnect gracefully.
async fn handle_event(
    device_name: &str,
    client: &mut LoungeClient,
    controller: &mut CaptionController,
    event: LoungeEvent,
    screen_connected: &mut bool,
) -> std::result::Result<bool, SessionExit> {
    match &event {
        LoungeEvent::Noop => {
            trace!(device = %device_name, "noop");
            return Ok(true);
        }
        LoungeEvent::Unknown(name) => {
            trace!(device = %device_name, event = %name, "Ignoring unknown event");
            return Ok(true);
        }
        LoungeEvent::LoungeStatus {
            has_lounge_screen,
            devices,
        } => {
            if *has_lounge_screen != *screen_connected {
                *screen_connected = *has_lounge_screen;
                if *has_lounge_screen {
                    info!(device = %device_name, device_count = devices.len(), "TV screen connected");
                } else {
                    info!(device = %device_name, "Waiting for TV screen to connect");
                }
            } else {
                debug!(device = %device_name, has_lounge_screen, "loungeStatus updated");
            }
        }
        LoungeEvent::RemoteDisconnected | LoungeEvent::ScreenDisconnected => {
            info!(device = %device_name, ?event, "Session disconnected by Lounge server");
            return Ok(false);
        }
        _ => {
            debug!(device = %device_name, ?event, "Lounge event");
        }
    }

    if let Some(ControllerAction::SetSubtitles {
        video_id,
        language_code,
        reason,
    }) = controller.handle_event(&event, Instant::now())
    {
        if !*screen_connected {
            debug!(
                device = %device_name,
                video_id = %video_id,
                "Skipping setSubtitlesTrack while no lounge screen is connected"
            );
            return Ok(true);
        }
        match client.set_subtitles_track(&video_id, &language_code).await {
            Ok(()) => {
                info!(
                    device = %device_name,
                    video_id = %video_id,
                    language = %language_code,
                    reason,
                    "Sent setSubtitlesTrack"
                );
            }
            Err(LoungeError::AuthExpired(code)) => {
                return Err(SessionExit::AuthExpired(format!(
                    "setSubtitlesTrack returned {code}"
                )));
            }
            Err(err) => {
                return Err(SessionExit::Reconnect(format!(
                    "setSubtitlesTrack failed: {err}"
                )));
            }
        }
    }

    Ok(true)
}
