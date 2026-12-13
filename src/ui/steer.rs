//! While this computer steers a phone, the player shows the phone's song and
//! queue, and every control goes to the phone; this computer's own queue waits
//! aside until it stops (Mochy Link).

use super::{App, Repeat};
use crate::mochy_link::RemoteView;
use crate::model::Track;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

/// This computer's own queue, set aside while the player shows the phone's.
pub(crate) struct Steer {
    queue: Vec<Track>,
    index: Option<usize>,
    repeat: Repeat,
    /// Shuffle as it was: the order the tail goes back to.
    shuffle_original: Option<Vec<Track>>,
}

impl App {
    /// The steered phone, as its last answer said: a copy, so callers never
    /// hold the app. Only while the player is showing it — the hub keeps the
    /// last view a moment after steering stops, so the pill and the reads don't.
    pub(super) fn steered(&self) -> Option<RemoteView> {
        self.steer.as_ref().and_then(|_| self.connect.link.remote_view())
    }

    /// Starts, follows or ends showing the phone, called whenever the link's
    /// state comes in (once a frame, in `connect::tick`).
    pub(super) fn steer_follow(&mut self) {
        let remote = self.connect.link.remote_view();
        match (&remote, self.steer.is_some()) {
            (Some(r), false) => {
                self.steer_begin();
                self.steer_show(r);
            }
            (Some(r), true) => self.steer_show(r),
            (None, true) => self.steer_end(),
            (None, false) => {}
        }
    }

    /// Sets this computer's queue aside and quiets its speaker, so nothing
    /// starts playing by surprise when it comes back.
    fn steer_begin(&mut self) {
        if self.playing() {
            self.audio.send(crate::audio::AudioCmd::Pause);
        }
        // A song still buffering is retired rather than paused: a pause doesn't
        // reach it, and its decoder would start the desktop's speaker from under
        // the phone once it loaded. Its generation is invalidated, the place it
        // had got to waits in the resume, and nothing sounds until steering ends.
        if self.buffering {
            let at = self.audio.status.position();
            let keep_version = self.playing_as().is_some();
            self.generation = self.alloc_generation();
            if let Some(version) = self.playing_as.as_mut().filter(|_| keep_version) {
                version.generation = self.generation;
            }
            self.audio.status.wanted_gen.store(self.generation, Ordering::Relaxed);
            self.audio.send(crate::audio::AudioCmd::Stop);
            self.hold_interrupted_track(at);
        }
        // A handoff half-done keeps the outgoing song on the player; the phone's
        // song shows from here on, so the hold can't outlive the queue it held.
        self.mix_from = None;
        self.steer = Some(Steer {
            queue: std::mem::take(&mut self.queue.tracks),
            index: self.queue.index,
            repeat: self.queue.repeat,
            shuffle_original: self.queue.shuffle_original.take(),
        });
        self.connect.link.remote_watch(true);
        self.drop_pending_play();
    }

    /// The phone's song becomes the player's, with what plays after it, and a
    /// new song brings its lyrics.
    fn steer_show(&mut self, remote: &RemoteView) {
        let changed = self.shown().map(|t| &t.id) != remote.song.as_ref().map(|s| &s.id);
        if self.steer.is_none() {
            return;
        }
        self.queue.tracks = remote.song.clone().into_iter().chain(remote.up_next.iter().map(|(_, s)| s.clone())).collect();
        self.queue.index = remote.song.is_some().then_some(0);
        self.queue.repeat = match remote.repeat {
            // The phone's three modes, all of them this player has: 0 off, 1
            // the one song, 2 the whole queue.
            1 => Repeat::One,
            2 => Repeat::All,
            _ => Repeat::Off,
        };
        if !changed {
            return;
        }
        match remote.song.clone() {
            Some(song) => {
                self.refresh_lyrics(song);
                self.request_art();
            }
            None => {}
        }
    }

    /// This computer's own queue comes back as it was, paused, so nothing
    /// starts playing by surprise.
    fn steer_end(&mut self) {
        let Some(steer) = self.steer.take() else { return };
        self.queue.tracks = steer.queue;
        self.queue.index = steer.index;
        self.queue.repeat = steer.repeat;
        self.queue.shuffle_original = steer.shuffle_original;
        self.connect.link.remote_watch(false);
        match self.current().cloned() {
            Some(song) => {
                self.refresh_lyrics(song);
                self.request_art();
            }
            None => {}
        }
    }

    /// The phone's position runs on from when it last said, while it plays.
    pub(super) fn steer_position(&self) -> f64 {
        match self.steered() {
            Some(remote) if remote.playing => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
                let ran = (now - remote.read_at).max(0) as f64 / 1000.0;
                let at = remote.position + ran;
                if remote.duration > 0.0 { at.min(remote.duration) } else { at }
            }
            Some(remote) => remote.position,
            None => 0.0,
        }
    }
}

/// The phone's own queue spot behind a row the player shows: the playing song
/// is row 0, and each row after it is one of the phone's `upNext` spots.
pub(super) fn steer_spot(remote: &RemoteView, row: usize) -> Option<i64> {
    row.checked_sub(1).and_then(|i| remote.up_next.get(i).map(|(spot, _)| *spot))
}
