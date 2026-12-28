//! One active media element per tab. A turn identifies one file, including
//! its asynchronous metadata, progress writes and optional HLS session.
//! The lazy DOM adapter owns the element and performs same-origin requests.
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

const SAVE_INTERVAL_MS: f64 = 15_000.0;
const GRANT_RENEW_INTERVAL_MS: f64 = 240_000.0;
const SEEK_STEP_SECS: f64 = 10.0;
const MAX_SUBTITLES: usize = 128;
const DIRECT_SPEEDS: [f64; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

#[derive(Default, PartialEq)]
enum Hls {
    #[default]
    Direct,
    Starting,
    Owned(String),
    Shared(String),
}

#[derive(Default)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct Playback {
    turn: u32,
    active: bool,
    loaded: bool,
    resume: f64,
    saved: Option<(f64, f64, bool)>,
    hls: Hls,
    hls_offset: f64,
    subtitle_ids: Vec<u32>,
    subtitle: usize,
    last_subtitle: usize,
    speed: f64,
    revision: String,
    last_grant_ms: Option<f64>,
    revoked: bool,
    delivery: &'static str,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl Playback {
    /// The adapter must release the previous file before selecting another.
    pub fn begin(&mut self) -> u32 {
        if self.active {
            return 0;
        }
        *self = Self {
            turn: self.turn.wrapping_add(1).max(1),
            active: true,
            speed: 1.0,
            ..Self::default()
        };
        self.turn
    }

    pub fn current(&self, turn: u32) -> bool {
        self.active && self.turn == turn
    }

    pub fn restore(&mut self, turn: u32, position: f64, completed: bool) {
        if self.current(turn)
            && !self.loaded
            && !completed
            && position.is_finite()
            && position > 0.0
        {
            self.resume = position;
        }
    }

    /// A negative result suppresses repeated or stale metadata events.
    pub fn loaded(&mut self, turn: u32, duration: f64) -> f64 {
        if !self.current(turn) || self.loaded {
            return -1.0;
        }
        self.loaded = true;
        let at = std::mem::take(&mut self.resume);
        if duration.is_finite() && at < duration {
            if at > 0.0 && self.hls == Hls::Direct {
                // Remember the existing server value without writing it back.
                self.saved = Some((f64::NEG_INFINITY, at, false));
            }
            at
        } else {
            0.0
        }
    }

    pub fn seek(&self, turn: u32, position: f64, duration: f64, key: &str) -> f64 {
        if !self.current(turn)
            || !self.loaded
            || !position.is_finite()
            || !duration.is_finite()
            || duration <= 0.0
        {
            return -1.0;
        }
        let at = match key {
            "ArrowRight" | "l" => position + SEEK_STEP_SECS,
            "ArrowLeft" | "j" => position - SEEK_STEP_SECS,
            "Home" => 0.0,
            "End" => duration,
            _ => match key.as_bytes() {
                [digit @ b'0'..=b'9'] => duration * (f64::from(digit - b'0') / 10.0),
                _ => return -1.0,
            },
        };
        at.clamp(0.0, duration)
    }

    /// Sidecar IDs belong to the server and may be sparse. The browser picker
    /// uses one-based slots, with zero reserved for subtitles off.
    pub fn register_subtitle(&mut self, turn: u32, id: f64, language: &str) -> Option<String> {
        if !self.current(turn)
            || self.loaded
            || self.subtitle_ids.len() >= MAX_SUBTITLES
            || id != f64::from(id as u32)
            || self.subtitle_ids.contains(&(id as u32))
        {
            return None;
        }
        self.subtitle_ids.push(id as u32);
        let tag = language.trim();
        let valid = tag.len() <= 35
            && tag.split('-').enumerate().all(|(part, s)| {
                if part == 0 {
                    (2..=8).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphabetic())
                } else {
                    (1..=8).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric())
                }
            });
        Some(if valid { tag } else { "und" }.to_owned())
    }

    pub fn choose_subtitle(&mut self, turn: u32, slot: usize) -> bool {
        if !self.current(turn) || !self.loaded || slot > self.subtitle_ids.len() {
            return false;
        }
        self.subtitle = slot;
        if slot > 0 {
            self.last_subtitle = slot;
        }
        true
    }

    pub fn subtitle(&self, turn: u32) -> usize {
        if self.current(turn) {
            self.subtitle
        } else {
            0
        }
    }

    /// The same options drive the picker and validate native media controls.
    pub fn speed_option(&self, index: usize) -> f64 {
        DIRECT_SPEEDS.get(index).copied().unwrap_or(0.0)
    }

    /// Zero leaves the media element alone. Direct playback continues until
    /// HLS actually attaches. Checkpoints always use media time in seconds.
    pub fn choose_speed(&mut self, turn: u32, requested: f64) -> f64 {
        if !self.current(turn) || !self.loaded || !matches!(self.hls, Hls::Direct | Hls::Starting) {
            return 0.0;
        }
        if DIRECT_SPEEDS.contains(&requested) {
            self.speed = requested;
        }
        self.speed
    }

    /// Keep toggles separate from repeatable seeks. A held key must not
    /// immediately undo a user's playback or caption choice.
    pub fn shortcut(&mut self, turn: u32, key: &str, repeat: bool) -> Option<String> {
        if !self.current(turn) || !self.loaded || repeat {
            return None;
        }
        let action = match key {
            "k" | " " => "play",
            "m" => "mute",
            "c" if !self.subtitle_ids.is_empty() => {
                let next = if self.subtitle == 0 {
                    self.last_subtitle.max(1)
                } else {
                    0
                };
                self.choose_subtitle(turn, next);
                "captions"
            }
            _ => return None,
        };
        Some(action.into())
    }

    /// Return the bounded position to submit, or a negative value to skip.
    /// A pause, completion or close bypasses the timer but not duplicate checks.
    pub fn checkpoint(
        &mut self,
        turn: u32,
        now_ms: f64,
        position: f64,
        duration: f64,
        ended: bool,
        force: bool,
    ) -> f64 {
        if !self.current(turn)
            || !self.loaded
            || !now_ms.is_finite()
            || !duration.is_finite()
            || duration <= 0.0
            || !position.is_finite()
            || position < 0.0
            // Ignore source-reset events. An explicit rewind from a saved
            // position must still clear that checkpoint on pause or close.
            || (!ended && position == 0.0 && (!force || !matches!(self.saved, Some((_, _, false)))))
        {
            return -1.0;
        }
        let at = if ended {
            duration
        } else {
            position.min(duration)
        };
        if let Some((time, previous, done)) = self.saved {
            if (previous == at && done == ended)
                || (!force && !ended && now_ms - time < SAVE_INTERVAL_MS)
            {
                return -1.0;
            }
        }
        self.saved = Some((now_ms, at, ended));
        at
    }

    pub fn save_failed(&mut self, turn: u32, when_ms: f64) -> bool {
        if self.current(turn) && self.saved.is_some_and(|(time, _, _)| time == when_ms) {
            self.saved = None;
            return true;
        }
        false
    }

    pub fn start_hls(&mut self, turn: u32) -> bool {
        if self.current(turn) && self.hls == Hls::Direct {
            self.hls = Hls::Starting;
            return true;
        }
        false
    }

    pub fn hls_position(&self, turn: u32, position: f64, duration: f64) -> f64 {
        if !self.current(turn) {
            return 0.0;
        }
        let at = if self.loaded {
            self.playback_time(position)
        } else {
            self.resume
        };
        if at.is_finite() && at > 0.0 && (!duration.is_finite() || at < duration) {
            at
        } else {
            0.0
        }
    }

    pub fn hls_failed(&mut self, turn: u32) -> bool {
        if self.current(turn) && self.hls == Hls::Starting {
            self.hls = Hls::Direct;
            return true;
        }
        false
    }

    /// 1 attaches this session, 0 leaves the current source alone, and -1
    /// releases a newly allocated session that arrived after a file switch.
    pub fn hls_ready(&mut self, turn: u32, position: f64, session: String, reused: bool) -> i32 {
        if !self.current(turn) {
            // Reopening the same file may have adopted this exact session
            // before the original request received its response.
            if reused {
                return 0;
            }
            return match &self.hls {
                Hls::Shared(id) if *id == session => {
                    // The original owner was this tab. Defer its one stop
                    // until the turn currently using the session finishes.
                    self.hls = Hls::Owned(session);
                    0
                }
                Hls::Owned(id) if *id == session => 0,
                _ => -1,
            };
        }
        if self.hls != Hls::Starting {
            return 0;
        }
        self.hls = if reused {
            Hls::Shared(session)
        } else {
            Hls::Owned(session)
        };
        if self.loaded && position.is_finite() && position >= 0.0 {
            self.resume = position;
        }
        self.hls_offset = 0.0;
        self.loaded = false;
        self.speed = 1.0;
        1
    }

    pub fn hls_offset(&mut self, turn: u32, offset: f64) -> bool {
        if !self.current(turn)
            || !matches!(self.hls, Hls::Owned(_) | Hls::Shared(_))
            || !offset.is_finite()
            || offset < 0.0
        {
            return false;
        }
        self.hls_offset = if offset == 0.0 { 0.0 } else { offset };
        self.resume = 0.0;
        true
    }

    /// A progressive transcode starts at the requested offset on the server.
    /// A direct file starts at zero and needs a local seek instead.
    pub fn switch_source(&mut self, turn: u32, position: f64, progressive: bool) -> bool {
        if !self.current(turn) || !position.is_finite() || position < 0.0 {
            return false;
        }
        self.loaded = false;
        self.hls_offset = if progressive { position } else { 0.0 };
        self.resume = if progressive { 0.0 } else { position };
        true
    }

    /// Changing delivery must never stop another player's reused session.
    pub fn detach_hls(&mut self, turn: u32) -> Option<String> {
        if !self.current(turn) {
            return None;
        }
        match std::mem::take(&mut self.hls) {
            Hls::Owned(id) => Some(id),
            _ => None,
        }
    }

    pub fn playback_time(&self, local: f64) -> f64 {
        if local.is_finite() && local >= 0.0 {
            local + self.hls_offset
        } else {
            -1.0
        }
    }

    pub fn direct_source(&mut self, turn: u32) {
        if self.current(turn) {
            self.hls_offset = 0.0;
        }
    }

    /// Synchronizes revision pinning/check, grant renewal timing, and delivery mode selection
    /// via one compact WASM call (`"revoked|renew_needed|delivery"`).
    /// `flags`: bit 0 = pin_rev, bit 1 = mark_refreshed, bit 2 = force_renew,
    /// bit 3 = native_hls, bit 4 = mse_hls, bit 5 = audio_only.
    pub fn sync_policy(
        &mut self,
        turn: u32,
        mode: &str,
        container: &str,
        flags: u8,
        now_ms: f64,
        rev: &str,
    ) -> String {
        if (flags & 1) != 0 {
            self.pin_revision(turn, rev);
        } else if !rev.trim().is_empty() {
            let _ = self.check_revision(turn, rev);
        }
        if (flags & 2) != 0 {
            self.mark_grant_refreshed(turn, now_ms);
        }
        let renew = self.needs_grant_renewal(turn, now_ms, (flags & 4) != 0);
        if !mode.is_empty() {
            let _ = self.select_delivery(
                turn,
                mode,
                container,
                (flags & 8) != 0,
                (flags & 16) != 0,
                (flags & 32) != 0,
            );
        }
        let mut out = String::with_capacity(16 + self.delivery.len());
        out.push(if self.is_revoked(turn) { '1' } else { '0' });
        out.push('|');
        out.push(if renew { '1' } else { '0' });
        out.push('|');
        out.push_str(self.delivery);
        out
    }

    /// Classifies a playback error into `"kind|fatal|message"`, separating
    /// `unsupported`, `browser`, `device`, and `server` failures cleanly.
    pub fn classify_api_failure(
        &mut self,
        turn: u32,
        status: u16,
        code: &str,
        detail: &str,
    ) -> String {
        let trimmed = detail.trim();
        let c = code.trim();
        let (kind, fatal, fallback): (&str, bool, &str) =
            if status == 422 || c == "unsupported_combination" || c == "incompatible" {
                if self.current(turn) {
                    self.revoked = true;
                }
                ("unsupported", true, "Unsupported media/client combination")
            } else if c == "device_lost" || c == "encoder_failed" || status == 502 {
                ("device", false, "Encoder or device failure")
            } else if c == "browser_unsupported"
                || c == "mse_unsupported"
                || c == "media_src_unsupported"
            {
                ("browser", true, "Browser cannot play media")
            } else if status == 401 || status == 403 {
                if self.current(turn) {
                    self.revoked = true;
                }
                ("server", true, "Playback authorization revoked")
            } else if status == 409 || c == "revision_mismatch" {
                if self.current(turn) {
                    self.revoked = true;
                }
                ("server", true, "Media file changed on disk")
            } else {
                ("server", false, "Server playback failed")
            };
        let mut out = String::with_capacity(kind.len() + trimmed.len() + fallback.len() + 6);
        out.push_str(kind);
        out.push('|');
        out.push(if fatal { '1' } else { '0' });
        out.push('|');
        out.push_str(if trimmed.is_empty() || matches!(status, 401 | 403 | 409) {
            fallback
        } else {
            trimmed
        });
        out
    }

    /// Only the owner may stop a session, at most once.
    pub fn finish(&mut self, turn: u32) -> Option<String> {
        if !self.current(turn) {
            return None;
        }
        let owned = self.detach_hls(turn);
        self.active = false;
        self.revoked = false;
        self.hls_offset = 0.0;
        self.revision.clear();
        self.last_grant_ms = None;
        self.delivery = "";
        owned
    }
}

impl Playback {
    fn pin_revision(&mut self, turn: u32, revision: &str) {
        if self.current(turn) && !self.revoked {
            self.revision = revision.trim().to_string();
        }
    }

    #[cfg(test)]
    fn revision(&self, turn: u32) -> String {
        if self.current(turn) {
            self.revision.clone()
        } else {
            String::new()
        }
    }

    fn check_revision(&mut self, turn: u32, observed: &str) -> bool {
        if !self.current(turn) || self.revoked {
            return false;
        }
        let obs = observed.trim();
        if !self.revision.is_empty() && !obs.is_empty() && obs != self.revision {
            self.revoked = true;
            return false;
        }
        true
    }

    fn mark_grant_refreshed(&mut self, turn: u32, now_ms: f64) {
        if self.current(turn) && now_ms.is_finite() && now_ms >= 0.0 {
            self.last_grant_ms = Some(now_ms);
        }
    }

    fn needs_grant_renewal(&self, turn: u32, now_ms: f64, force: bool) -> bool {
        if !self.current(turn) || self.revoked {
            return false;
        }
        if force {
            return true;
        }
        let Some(last) = self.last_grant_ms else {
            return true;
        };
        !now_ms.is_finite() || (now_ms - last) >= GRANT_RENEW_INTERVAL_MS
    }

    fn is_revoked(&self, turn: u32) -> bool {
        !self.current(turn) || self.revoked
    }

    fn select_delivery(
        &mut self,
        turn: u32,
        mode: &str,
        container: &str,
        native_hls: bool,
        mse_hls: bool,
        audio_only: bool,
    ) -> &'static str {
        if !self.current(turn) || self.revoked {
            self.delivery = "unsupported";
            return self.delivery;
        }
        let chosen = if audio_only || mode == "direct_play" {
            "direct_play"
        } else if mode == "unsupported" {
            "unsupported"
        } else if mode == "progressive_mp4_transcode" {
            "progressive"
        } else if native_hls {
            "hls_native"
        } else if mse_hls && container != "mpegts" {
            "hls_mse"
        } else {
            "unsupported"
        };
        self.delivery = chosen;
        chosen
    }

    #[cfg(test)]
    fn delivery(&self, turn: u32) -> &'static str {
        if self.current(turn) {
            self.delivery
        } else {
            ""
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn install() {
    // Reuse the initialized, versioned dashboard WASM instance. Loading a
    // second module from the lazy player could split session ownership.
    let _ = js_sys::Reflect::set(
        &super::window(),
        &JsValue::from_str("__monarrPlayback"),
        &Playback::default().into(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_is_bounded_and_scoped_to_the_loaded_direct_source() {
        let mut p = Playback::default();
        let t = p.begin();
        assert_eq!(p.choose_speed(t, 1.5), 0.0);
        p.loaded(t, 90.0);
        for (index, speed) in DIRECT_SPEEDS.iter().copied().enumerate() {
            assert_eq!(p.speed_option(index), speed);
            assert_eq!(p.choose_speed(t, speed), speed);
        }
        assert_eq!(p.speed_option(DIRECT_SPEEDS.len()), 0.0);
        assert_eq!(p.choose_speed(t, 1.5), 1.5);
        for bad in [0.25, 1.1, 3.0, f64::INFINITY, f64::NAN] {
            assert_eq!(p.choose_speed(t, bad), 1.5);
        }
        assert_eq!(p.checkpoint(t, 50.0, 21.0, 90.0, false, true), 21.0);
        assert!(p.start_hls(t));
        assert_eq!(p.choose_speed(t, 2.0), 2.0);
        assert!(p.hls_failed(t));
        assert_eq!(p.choose_speed(t, 0.0), 2.0);
        assert!(p.start_hls(t));
        assert_eq!(p.hls_ready(t, 21.0, "shared".into(), true), 1);
        assert_eq!(p.loaded(t, 90.0), 21.0);
        assert_eq!(p.choose_speed(t, 1.5), 0.0);
        p.finish(t);
        let next = p.begin();
        p.loaded(next, 40.0);
        assert_eq!(p.choose_speed(t, 1.75), 0.0);
        assert_eq!(p.choose_speed(next, 0.0), 1.0);
    }

    #[test]
    fn sparse_subtitles_and_shortcuts_are_scoped_to_one_turn() {
        let mut p = Playback::default();
        let t = p.begin();
        for bad in [-1.0, 1.5, f64::NAN, f64::INFINITY, 4294967296.0] {
            assert_eq!(p.register_subtitle(t, bad, "en"), None);
        }
        assert_eq!(
            p.register_subtitle(t, 7.0, "pt-BR").as_deref(),
            Some("pt-BR")
        );
        assert_eq!(p.register_subtitle(t, 7.0, "es"), None);
        assert_eq!(
            p.register_subtitle(t, 11.0, "../bad").as_deref(),
            Some("und")
        );
        assert!(!p.choose_subtitle(t, 1));
        p.loaded(t, 80.0);
        assert_eq!(p.register_subtitle(t, 1.0, "en"), None);
        assert!(p.choose_subtitle(t, 2));
        assert!(!p.choose_subtitle(t, 3));
        assert_eq!(p.shortcut(t, "c", true), None);
        assert_eq!(p.subtitle(t), 2);
        assert_eq!(p.shortcut(t, "c", false).as_deref(), Some("captions"));
        assert_eq!(p.subtitle(t), 0);
        p.shortcut(t, "c", false);
        assert_eq!(p.subtitle(t), 2);
        assert_eq!(p.seek(t, 3.0, 80.0, "5"), 40.0);
        assert_eq!(p.seek(t, 3.0, 80.0, "j"), 0.0);
        assert_eq!(p.seek(t, 79.0, 80.0, "l"), 80.0);
        p.finish(t);
        let next = p.begin();
        p.loaded(next, 20.0);
        assert!(!p.choose_subtitle(t, 1));
        assert_eq!(p.shortcut(next, "c", false), None);
        assert_eq!(p.subtitle(next), 0);
    }

    #[test]
    fn resume_and_seek_stay_within_the_current_file() {
        let mut player = Playback::default();
        for (saved, complete, expected) in [
            (8.5, false, 8.5),
            (10.0, true, 0.0),
            (20.0, false, 0.0),
            (-1.0, false, 0.0),
            (f64::NAN, false, 0.0),
        ] {
            let turn = player.begin();
            player.restore(turn, saved, complete);
            assert!(player.seek(turn, 1.0, 20.0, "ArrowRight") < 0.0);
            assert_eq!(player.loaded(turn, 20.0), expected);
            assert!(player.loaded(turn, 20.0) < 0.0);
            assert_eq!(player.seek(turn, 12.0, 20.0, "ArrowRight"), 20.0);
            assert_eq!(player.seek(turn, 8.0, 20.0, "ArrowLeft"), 0.0);
            assert!(player.seek(turn, 8.0, f64::INFINITY, "l") < 0.0);
            assert_eq!(player.finish(turn), None);
            assert!(!player.current(turn));
        }
    }

    #[test]
    fn watch_progress_throttles_retries_and_preserves_explicit_rewinds() {
        let mut player = Playback::default();
        let turn = player.begin();
        player.restore(turn, 33.0, false);
        assert_eq!(player.loaded(turn, 100.0), 33.0);
        assert!(player.checkpoint(turn, 0.0, 33.0, 100.0, false, false) < 0.0);
        assert!(player.checkpoint(turn, 1.0, 0.0, 100.0, false, false) < 0.0);
        assert_eq!(player.checkpoint(turn, 2.0, 0.0, 100.0, false, true), 0.0);
        assert!(player.checkpoint(turn, 15_001.0, 15.0, 100.0, false, false) < 0.0);
        assert_eq!(
            player.checkpoint(turn, 15_002.0, 15.0, 100.0, false, false),
            15.0
        );
        assert!(!player.save_failed(turn, 2.0));
        assert!(player.save_failed(turn, 15_002.0));
        assert_eq!(
            player.checkpoint(turn, 15_003.0, 15.0, 100.0, false, false),
            15.0
        );
        assert!(player.checkpoint(turn, 16_000.0, 16.0, f64::NAN, false, true) < 0.0);
        assert_eq!(
            player.checkpoint(turn, 17_000.0, 99.99, 100.0, true, true),
            100.0
        );
        assert!(player.checkpoint(turn, 18_000.0, 100.0, 100.0, true, true) < 0.0);
        assert_eq!(player.finish(turn), None);
        assert!(!player.save_failed(turn, 17_000.0));
    }

    #[test]
    fn hls_switch_restores_position_and_releases_only_owned_sessions_once() {
        let mut player = Playback::default();
        let first = player.begin();
        assert_eq!(player.loaded(first, 100.0), 0.0);
        assert!(player.start_hls(first));
        assert!(!player.start_hls(first));
        assert!(player.hls_failed(first));
        assert!(player.start_hls(first));
        assert_eq!(player.hls_ready(first, 13.0, "own".into(), false), 1);
        assert!(player.checkpoint(first, 3.0, 0.0, 100.0, false, true) < 0.0);
        assert_eq!(player.loaded(first, 100.0), 13.0);
        assert_eq!(player.finish(first).as_deref(), Some("own"));
        assert_eq!(player.finish(first), None);
    }

    #[test]
    fn late_hls_owner_transfers_only_to_the_same_reopened_session() {
        for (late_id, reused, action, stop) in [
            ("same", false, 0, Some("same")),
            ("same", true, 0, None),
            ("other", false, -1, None),
            ("other", true, 0, None),
        ] {
            let mut player = Playback::default();
            let first = player.begin();
            assert!(player.start_hls(first));
            assert_eq!(player.finish(first), None);
            let next = player.begin();
            assert!(player.start_hls(next));
            assert_eq!(player.hls_ready(next, 0.0, "same".into(), true), 1);
            assert_eq!(player.loaded(next, 90.0), 0.0);
            assert_eq!(player.hls_ready(first, 7.0, late_id.into(), reused), action);
            assert_eq!(player.finish(first), None);
            assert!(player.current(next));
            assert_eq!(player.seek(next, 3.0, 90.0, "l"), 13.0);
            assert_eq!(player.finish(next).as_deref(), stop);
            assert_eq!(player.finish(next), None);
        }
    }

    #[test]
    fn progressive_resume_seeks_once_and_preserves_absolute_progress_on_fallback() {
        let mut player = Playback::default();
        let t = player.begin();
        player.restore(t, 45.0, false);
        assert!(player.switch_source(t, 45.0, true));
        assert_eq!(player.loaded(t, 75.0), 0.0);
        assert_eq!(player.playback_time(5.0), 50.0);
        assert_eq!(player.playback_time(75.0), 120.0);
        assert!(player.switch_source(t, 50.0, false));
        assert_eq!(player.loaded(t, 120.0), 50.0);
        assert_eq!(player.playback_time(51.0), 51.0);
        assert!(player.start_hls(t));
        assert_eq!(player.hls_ready(t, 51.0, "shared".into(), true), 1);
        assert_eq!(player.detach_hls(t), None);
        assert!(player.start_hls(t));
        assert_eq!(player.hls_ready(t, 51.0, "owned".into(), false), 1);
        assert_eq!(player.detach_hls(t).as_deref(), Some("owned"));
        assert_eq!(player.finish(t), None);
        assert!(!player.switch_source(t, 1.0, true));
    }

    #[test]
    fn hls_offset_tracks_absolute_time_across_resume_shared_and_direct_escape() {
        let mut player = Playback::default();

        // Fresh unloaded resume position, including nonfinite progress duration.
        let fresh = player.begin();
        player.restore(fresh, 45.0, false);
        assert!(player.start_hls(fresh));
        assert_eq!(player.hls_position(fresh, 0.0, 120.0), 45.0);
        assert_eq!(player.hls_position(fresh, 0.0, f64::NAN), 45.0);
        assert_eq!(player.hls_position(fresh, 0.0, 45.0), 0.0);
        assert!(!player.hls_offset(fresh, 45.0));
        assert_eq!(player.hls_ready(fresh, 45.0, "fresh".into(), false), 1);
        assert!(!player.hls_offset(fresh, -1.0));
        assert!(!player.hls_offset(fresh, f64::NAN));
        assert!(!player.hls_offset(fresh, f64::INFINITY));
        assert!(player.hls_offset(fresh, 45.0));
        // Pending local resume was cleared; nonfinite metadata does not seek.
        assert_eq!(player.loaded(fresh, f64::INFINITY), 0.0);
        assert_eq!(player.playback_time(0.0), 45.0);
        assert_eq!(player.playback_time(10.0), 55.0);
        assert!(player.playback_time(-0.5) < 0.0);
        assert!(player.playback_time(f64::NAN) < 0.0);
        assert_eq!(
            player.checkpoint(
                fresh,
                1_000.0,
                player.playback_time(10.0),
                120.0,
                false,
                true
            ),
            55.0
        );
        // Direct escape resets offset while preserving session ownership.
        player.direct_source(fresh);
        assert_eq!(player.playback_time(10.0), 10.0);
        assert_eq!(player.finish(fresh).as_deref(), Some("fresh"));

        // Loaded direct position -> HLS, then stale turn & shared offset checks.
        let loaded_turn = player.begin();
        assert_eq!(player.loaded(loaded_turn, 120.0), 0.0);
        assert!(player.start_hls(loaded_turn));
        assert_eq!(player.hls_position(loaded_turn, 32.5, 120.0), 32.5);
        assert_eq!(player.hls_position(loaded_turn, -1.0, 120.0), 0.0);
        assert_eq!(player.hls_position(loaded_turn, f64::NAN, 120.0), 0.0);
        assert_eq!(player.hls_position(fresh, 10.0, 120.0), 0.0);
        assert_eq!(
            player.hls_ready(loaded_turn, 32.5, "shared".into(), true),
            1
        );
        // Shared stream already started at 15.0 on server.
        assert!(player.hls_offset(loaded_turn, 15.0));
        assert!(!player.hls_offset(fresh, 99.0));
        player.direct_source(fresh);
        assert_eq!(player.loaded(loaded_turn, f64::NAN), 0.0);
        assert_eq!(player.playback_time(5.0), 20.0);
        assert_eq!(
            player.checkpoint(
                loaded_turn,
                2_000.0,
                player.playback_time(5.0),
                120.0,
                false,
                true
            ),
            20.0
        );
        player.direct_source(loaded_turn);
        assert_eq!(player.playback_time(5.0), 5.0);
        assert_eq!(player.finish(loaded_turn), None);
    }

    #[test]
    fn wasm_fsm_covers_revision_renewal_delivery_and_distinct_failure_classes() {
        let mut p = Playback::default();
        let t = p.begin();

        p.pin_revision(t, "rev_abc123");
        assert_eq!(p.revision(t), "rev_abc123");
        assert!(p.check_revision(t, "rev_abc123"));
        assert!(!p.is_revoked(t));

        assert!(p.needs_grant_renewal(t, 1_000.0, false));
        p.mark_grant_refreshed(t, 1_000.0);
        assert!(!p.needs_grant_renewal(t, 120_000.0, false));
        assert!(p.needs_grant_renewal(t, 120_000.0, true));
        assert!(p.needs_grant_renewal(t, 241_000.0, false));

        assert_eq!(
            p.select_delivery(t, "hls_fmp4", "fmp4", false, true, false),
            "hls_mse"
        );
        assert_eq!(p.delivery(t), "hls_mse");
        assert_eq!(
            p.select_delivery(t, "hls_fmp4", "fmp4", true, true, false),
            "hls_native"
        );
        assert_eq!(
            p.select_delivery(t, "progressive_mp4_transcode", "mp4", false, false, false),
            "progressive"
        );
        assert_eq!(
            p.select_delivery(t, "unsupported", "", false, true, false),
            "unsupported"
        );

        let dev = p.classify_api_failure(t, 502, "device_lost", "vaapi init error");
        assert!(dev.starts_with("device|0|"), "{dev}");
        assert!(!p.is_revoked(t));

        let br = p.classify_api_failure(t, 0, "browser_unsupported", "codec mismatch");
        assert!(br.starts_with("browser|1|"), "{br}");

        let srv = p.classify_api_failure(t, 409, "revision_mismatch", "");
        assert!(
            srv.starts_with("server|1|Media file changed on disk"),
            "{srv}"
        );
        assert!(p.is_revoked(t));
        assert!(!p.needs_grant_renewal(t, 500_000.0, true));

        let _ = p.finish(t);
        let t2 = p.begin();
        p.pin_revision(t2, "rev_old");
        assert!(!p.check_revision(t2, "rev_new"));
        assert!(p.is_revoked(t2));
        let unsup = p.classify_api_failure(t2, 422, "unsupported_combination", "hevc");
        assert!(unsup.starts_with("unsupported|1|"), "{unsup}");

        let _ = p.finish(t2);
        let t3 = p.begin();
        assert_eq!(
            p.sync_policy(t3, "hls_fmp4", "fmp4", 1 | 2 | 16, 5_000.0, "rev_z"),
            "0|0|hls_mse"
        );
        assert_eq!(
            p.sync_policy(t3, "", "", 4, 6_000.0, "rev_other"),
            "1|0|hls_mse"
        );
    }
}
