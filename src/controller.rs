use crate::lounge::LoungeEvent;
use std::time::{Duration, Instant};
use tracing::{debug, info};

#[derive(Debug, Clone)]
pub struct ControllerConfig {
    pub language: String,
    pub re_enable_on_drop: bool,
    pub max_reenable_retries: u32,
    pub reenable_cooldown: Duration,
}

impl ControllerConfig {
    pub fn new(language: impl Into<String>, re_enable_on_drop: bool) -> Self {
        Self {
            language: language.into(),
            re_enable_on_drop,
            max_reenable_retries: 2,
            reenable_cooldown: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerAction {
    SetSubtitles {
        video_id: String,
        language_code: String,
        reason: &'static str,
    },
}

#[derive(Debug, Clone)]
pub struct CaptionController {
    config: ControllerConfig,
    current_video_id: Option<String>,
    last_enabled_video_id: Option<String>,
    in_ad: bool,
    current_lang: Option<String>,
    current_lang_video_id: Option<String>,
    reenable_attempts: u32,
    last_send_at: Option<Instant>,
}

impl CaptionController {
    pub fn new(config: ControllerConfig) -> Self {
        Self {
            config,
            current_video_id: None,
            last_enabled_video_id: None,
            in_ad: false,
            current_lang: None,
            current_lang_video_id: None,
            reenable_attempts: 0,
            last_send_at: None,
        }
    }

    pub fn handle_event(&mut self, event: &LoungeEvent, now: Instant) -> Option<ControllerAction> {
        match event {
            LoungeEvent::NowPlaying { video_id, .. } => match video_id.as_deref() {
                Some(vid) if !vid.is_empty() => {
                    self.set_current_video(vid);
                    self.maybe_enable_for_current_video(now)
                }
                _ => {
                    debug!("Playback cleared (nowPlaying without videoId)");
                    self.clear_playback();
                    None
                }
            },
            LoungeEvent::StateChange { video_id, .. } => {
                if let Some(vid) = video_id.as_deref().filter(|v| !v.is_empty()) {
                    self.set_current_video(vid);
                    self.maybe_enable_for_current_video(now)
                } else {
                    None
                }
            }
            LoungeEvent::AdPlaying { .. } => {
                debug!("Ad started (adPlaying)");
                self.in_ad = true;
                None
            }
            LoungeEvent::AdStateChange { ad_state, video_id } => {
                let was_in_ad = self.in_ad;
                // In the YouTube Lounge API, adState > 0 indicates active/paused/buffering ad.
                self.in_ad = *ad_state > 0;
                if was_in_ad && !self.in_ad {
                    info!(ad_state, "Ad finished; checking main video captions");
                }
                if !self.in_ad
                    && self.current_video_id.is_none()
                    && let Some(vid) = video_id.as_deref().filter(|v| !v.is_empty())
                {
                    self.set_current_video(vid);
                }
                if !self.in_ad {
                    self.maybe_enable_for_current_video(now)
                } else {
                    None
                }
            }
            LoungeEvent::SubtitlesTrackChanged {
                video_id,
                language_code,
            } => {
                if self.in_ad {
                    debug!(
                        language = %language_code,
                        "Ignoring onSubtitlesTrackChanged during ad"
                    );
                    return None;
                }

                if let Some(vid) = video_id.as_deref().filter(|v| !v.is_empty())
                    && self.current_video_id.as_deref() != Some(vid)
                {
                    self.set_current_video(vid);
                }

                self.current_lang = Some(language_code.clone());
                self.current_lang_video_id = self.current_video_id.clone();

                if lang_matches(language_code, &self.config.language) {
                    if let Some(vid) = self.current_video_id.clone() {
                        debug!(video_id = %vid, language = %language_code, "Target captions already active");
                        self.last_enabled_video_id = Some(vid);
                        self.reenable_attempts = 0;
                    }
                    return None;
                }

                if !self.config.re_enable_on_drop {
                    debug!(
                        language = %language_code,
                        "Captions changed/disabled; re_enable_on_drop is false"
                    );
                    return None;
                }

                let current_vid = self.current_video_id.clone()?;

                if self.last_enabled_video_id.as_deref() != Some(current_vid.as_str()) {
                    // Initial enable hasn't happened yet; defer to maybe_enable_for_current_video.
                    return self.maybe_enable_for_current_video(now);
                }

                if self.reenable_attempts >= self.config.max_reenable_retries {
                    debug!(
                        video_id = %current_vid,
                        attempts = self.reenable_attempts,
                        "Re-enable retry cap reached; video may not have target captions"
                    );
                    return None;
                }

                if let Some(last_sent) = self.last_send_at
                    && now.duration_since(last_sent) < self.config.reenable_cooldown
                {
                    debug!(
                        video_id = %current_vid,
                        "Skipping re-enable during cooldown"
                    );
                    return None;
                }

                self.reenable_attempts += 1;
                self.last_send_at = Some(now);
                info!(
                    video_id = %current_vid,
                    target = %self.config.language,
                    reported = %language_code,
                    attempt = self.reenable_attempts,
                    max_attempts = self.config.max_reenable_retries,
                    "Re-enabling dropped closed captions"
                );
                Some(ControllerAction::SetSubtitles {
                    video_id: current_vid,
                    language_code: self.config.language.clone(),
                    reason: "re_enable_on_drop",
                })
            }
            _ => None,
        }
    }

    fn set_current_video(&mut self, vid: &str) {
        if self.current_video_id.as_deref() != Some(vid) {
            debug!(video_id = %vid, "Active video changed");
            self.current_video_id = Some(vid.to_string());
            self.reenable_attempts = 0;
            if self.current_lang_video_id.as_deref() != Some(vid) {
                self.current_lang = None;
                self.current_lang_video_id = None;
            }
        }
    }

    fn clear_playback(&mut self) {
        self.current_video_id = None;
        self.last_enabled_video_id = None;
        self.in_ad = false;
        self.current_lang = None;
        self.current_lang_video_id = None;
        self.reenable_attempts = 0;
    }

    fn maybe_enable_for_current_video(&mut self, now: Instant) -> Option<ControllerAction> {
        if self.in_ad {
            debug!("Suppressing caption command while ad is playing");
            return None;
        }
        let vid = self.current_video_id.clone()?;
        if self.last_enabled_video_id.as_deref() == Some(vid.as_str()) {
            return None;
        }

        if let Some(lang) = self.current_lang.as_deref()
            && lang_matches(lang, &self.config.language)
        {
            info!(
                video_id = %vid,
                language = %lang,
                "Captions already enabled in target language; skipping command"
            );
            self.last_enabled_video_id = Some(vid);
            return None;
        }

        self.last_enabled_video_id = Some(vid.clone());
        self.last_send_at = Some(now);
        info!(
            video_id = %vid,
            language = %self.config.language,
            "Enabling closed captions for new video"
        );
        Some(ControllerAction::SetSubtitles {
            video_id: vid,
            language_code: self.config.language.clone(),
            reason: "new_video",
        })
    }
}

/// Returns true if `current` satisfies `target` (case-insensitive exact match,
/// or regional variant such as `en-US` when target is `en`).
pub fn lang_matches(current: &str, target: &str) -> bool {
    if current.is_empty() || target.is_empty() {
        return false;
    }
    let cur = current.to_ascii_lowercase();
    let tgt = target.to_ascii_lowercase();
    if cur == tgt {
        return true;
    }
    cur.strip_prefix(&tgt)
        .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(re_enable: bool) -> CaptionController {
        CaptionController::new(ControllerConfig {
            language: "en".into(),
            re_enable_on_drop: re_enable,
            max_reenable_retries: 2,
            reenable_cooldown: Duration::from_secs(2),
        })
    }

    #[test]
    fn new_video_triggers_and_same_video_does_not_retrigger() {
        let mut c = ctrl(false);
        let t0 = Instant::now();

        let action = c.handle_event(
            &LoungeEvent::NowPlaying {
                video_id: Some("vid1".into()),
                state: Some(1),
            },
            t0,
        );
        assert_eq!(
            action,
            Some(ControllerAction::SetSubtitles {
                video_id: "vid1".into(),
                language_code: "en".into(),
                reason: "new_video",
            })
        );

        let dup = c.handle_event(
            &LoungeEvent::StateChange {
                video_id: Some("vid1".into()),
                state: Some(1),
            },
            t0 + Duration::from_secs(1),
        );
        assert_eq!(dup, None);

        let next = c.handle_event(
            &LoungeEvent::NowPlaying {
                video_id: Some("vid2".into()),
                state: Some(1),
            },
            t0 + Duration::from_secs(10),
        );
        assert_eq!(
            next,
            Some(ControllerAction::SetSubtitles {
                video_id: "vid2".into(),
                language_code: "en".into(),
                reason: "new_video",
            })
        );
    }

    #[test]
    fn already_english_skips_redundant_command() {
        let mut c = ctrl(false);
        let t0 = Instant::now();

        let _ = c.handle_event(
            &LoungeEvent::SubtitlesTrackChanged {
                video_id: Some("vid1".into()),
                language_code: "en-US".into(),
            },
            t0,
        );

        let action = c.handle_event(
            &LoungeEvent::NowPlaying {
                video_id: Some("vid1".into()),
                state: Some(1),
            },
            t0 + Duration::from_secs(1),
        );
        assert_eq!(action, None);
    }

    #[test]
    fn ad_suppresses_command_until_main_video_resumes() {
        let mut c = ctrl(false);
        let t0 = Instant::now();

        assert_eq!(
            c.handle_event(
                &LoungeEvent::AdPlaying {
                    video_id: Some("ad1".into()),
                },
                t0,
            ),
            None
        );

        assert_eq!(
            c.handle_event(
                &LoungeEvent::NowPlaying {
                    video_id: Some("main1".into()),
                    state: Some(1),
                },
                t0 + Duration::from_secs(1),
            ),
            None
        );

        let resumed = c.handle_event(
            &LoungeEvent::AdStateChange {
                ad_state: 0,
                video_id: Some("main1".into()),
            },
            t0 + Duration::from_secs(15),
        );
        assert_eq!(
            resumed,
            Some(ControllerAction::SetSubtitles {
                video_id: "main1".into(),
                language_code: "en".into(),
                reason: "new_video",
            })
        );
    }

    #[test]
    fn re_enable_on_drop_respects_cooldown_and_retry_cap() {
        let mut c = ctrl(true);
        let t0 = Instant::now();

        // Initial enable
        assert!(
            c.handle_event(
                &LoungeEvent::NowPlaying {
                    video_id: Some("vid1".into()),
                    state: Some(1),
                },
                t0,
            )
            .is_some()
        );

        // Echo within cooldown is suppressed
        assert_eq!(
            c.handle_event(
                &LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("vid1".into()),
                    language_code: "".into(),
                },
                t0 + Duration::from_millis(500),
            ),
            None
        );

        // Attempt 1 after cooldown
        assert_eq!(
            c.handle_event(
                &LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("vid1".into()),
                    language_code: "".into(),
                },
                t0 + Duration::from_secs(3),
            ),
            Some(ControllerAction::SetSubtitles {
                video_id: "vid1".into(),
                language_code: "en".into(),
                reason: "re_enable_on_drop",
            })
        );

        // Attempt 2 after cooldown
        assert_eq!(
            c.handle_event(
                &LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("vid1".into()),
                    language_code: "".into(),
                },
                t0 + Duration::from_secs(6),
            ),
            Some(ControllerAction::SetSubtitles {
                video_id: "vid1".into(),
                language_code: "en".into(),
                reason: "re_enable_on_drop",
            })
        );

        // Attempt 3 hits retry cap -> suppressed
        assert_eq!(
            c.handle_event(
                &LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("vid1".into()),
                    language_code: "".into(),
                },
                t0 + Duration::from_secs(9),
            ),
            None
        );
    }

    #[test]
    fn re_enable_disabled_does_not_fight_user() {
        let mut c = ctrl(false);
        let t0 = Instant::now();

        assert!(
            c.handle_event(
                &LoungeEvent::NowPlaying {
                    video_id: Some("vid1".into()),
                    state: Some(1),
                },
                t0,
            )
            .is_some()
        );

        assert_eq!(
            c.handle_event(
                &LoungeEvent::SubtitlesTrackChanged {
                    video_id: Some("vid1".into()),
                    language_code: "".into(),
                },
                t0 + Duration::from_secs(10),
            ),
            None
        );
    }

    #[test]
    fn clearing_playback_allows_reenabling_same_video_later() {
        let mut c = ctrl(false);
        let t0 = Instant::now();

        assert!(
            c.handle_event(
                &LoungeEvent::NowPlaying {
                    video_id: Some("vid1".into()),
                    state: Some(1),
                },
                t0,
            )
            .is_some()
        );

        assert_eq!(
            c.handle_event(
                &LoungeEvent::NowPlaying {
                    video_id: None,
                    state: None,
                },
                t0 + Duration::from_secs(10),
            ),
            None
        );

        assert!(
            c.handle_event(
                &LoungeEvent::NowPlaying {
                    video_id: Some("vid1".into()),
                    state: Some(1),
                },
                t0 + Duration::from_secs(20),
            )
            .is_some()
        );
    }
}
