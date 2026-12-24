//! Who is watching, and what they need from the encoder.
//!
//! Every authenticated session — LAN or WebRTC — holds a [`Viewer`] while it
//! streams. The capture thread reads the shared [`Viewers`] to decide:
//!
//! - whether to capture at all: with nobody watching it parks, so an idle
//!   daemon costs next to nothing (and macOS shows no recording indicator);
//! - the encoder bitrate: every session shares one encode, so it runs at what
//!   the *slowest* link can take;
//! - when to force a keyframe: a viewer joining, or one whose link backed up
//!   and lost frames, can't decode a delta and shouldn't wait out the periodic
//!   keyframe interval.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::capture::EncodedFrame;

#[derive(Default)]
struct Inner {
    /// Bitrate each viewer's link can take (kbps), by viewer id.
    watching: HashMap<u64, u32>,
    /// Viewers that ever joined; doubles as the id source.
    joins: u64,
    keyframe_wanted: bool,
}

/// The viewers currently streaming, shared between sessions and the capture
/// thread.
#[derive(Default)]
pub struct Viewers {
    inner: Mutex<Inner>,
    joined: Condvar,
}

impl Viewers {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start watching, at up to `kbps`. Wakes a parked capture thread and asks
    /// for a keyframe. Call only once the controller has authenticated.
    pub fn join(self: &Arc<Self>, kbps: u32) -> Viewer {
        let mut inner = self.lock();
        inner.joins += 1;
        let id = inner.joins;
        inner.watching.insert(id, kbps);
        inner.keyframe_wanted = true;
        drop(inner);
        self.joined.notify_all();
        Viewer {
            id,
            viewers: Arc::clone(self),
            last_sent: None,
        }
    }

    pub fn count(&self) -> usize {
        self.lock().watching.len()
    }

    /// How many viewers have ever joined: a change means a new one did, even
    /// if another left in the meantime.
    pub fn joins(&self) -> u64 {
        self.lock().joins
    }

    /// The bitrate every current viewer can take (kbps); `None` = no viewers.
    pub fn bitrate_kbps(&self) -> Option<u32> {
        self.lock().watching.values().copied().min()
    }

    pub fn keyframe_wanted(&self) -> bool {
        self.lock().keyframe_wanted
    }

    /// The capture thread is about to encode a keyframe.
    pub fn keyframe_coming(&self) {
        self.lock().keyframe_wanted = false;
    }

    /// Block up to `timeout` for a viewer; returns whether there is one.
    pub fn wait(&self, timeout: Duration) -> bool {
        let (inner, _) = self
            .joined
            .wait_timeout_while(self.lock(), timeout, |i| i.watching.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        !inner.watching.is_empty()
    }
}

/// One session's claim on the video stream; dropping it leaves.
pub struct Viewer {
    id: u64,
    viewers: Arc<Viewers>,
    /// Sequence number of the last frame [`admit`](Self::admit) let through.
    last_sent: Option<u32>,
}

impl Viewer {
    /// What this viewer's link can take right now (adaptive bitrate).
    pub fn set_bitrate(&self, kbps: u32) {
        if let Some(wanted) = self.viewers.lock().watching.get_mut(&self.id) {
            *wanted = kbps;
        }
    }

    /// Whether `frame` is decodable after what this viewer was already sent.
    /// An H.264 delta references the frame before it, so once one is missed
    /// (the link backed up, or the viewer just joined) every delta up to the
    /// next keyframe is wasted bytes: hold them back and ask for a keyframe.
    pub fn admit(&mut self, frame: &EncodedFrame) -> bool {
        let follows = self
            .last_sent
            .is_some_and(|s| s.wrapping_add(1) == frame.seq);
        if !follows && !frame.is_independent() {
            self.viewers.lock().keyframe_wanted = true;
            return false;
        }
        self.last_sent = Some(frame.seq);
        true
    }

    /// This viewer missed frames and `frame` can't catch it up: the session
    /// may as well let its send queue drain before asking for a keyframe.
    pub fn is_behind(&self, frame: &EncodedFrame) -> bool {
        self.last_sent
            .is_some_and(|s| s.wrapping_add(1) != frame.seq)
            && !frame.is_independent()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.viewers.lock().watching.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use tether_protocol::Codec;

    fn h264(seq: u32, nal: u8) -> EncodedFrame {
        EncodedFrame {
            codec: Codec::H264,
            seq,
            timestamp_micros: 0,
            payload: Bytes::from(vec![0, 0, 0, 1, nal, 0xAA]),
        }
    }
    const IDR: u8 = 0x65;
    const DELTA: u8 = 0x41;

    #[test]
    fn leaving_is_automatic_and_joins_only_grow() {
        let v = Viewers::new();
        assert_eq!((v.count(), v.joins(), v.bitrate_kbps()), (0, 0, None));
        let a = v.join(4000);
        let b = v.join(4000);
        assert_eq!((v.count(), v.joins()), (2, 2));
        drop(a);
        assert_eq!((v.count(), v.joins()), (1, 2));
        drop(b);
        assert_eq!((v.count(), v.joins(), v.bitrate_kbps()), (0, 2, None));
    }

    #[test]
    fn the_slowest_viewer_sets_the_bitrate_until_it_leaves() {
        let v = Viewers::new();
        let fast = v.join(4000);
        let slow = v.join(4000);
        slow.set_bitrate(900);
        fast.set_bitrate(3500);
        assert_eq!(v.bitrate_kbps(), Some(900));
        drop(slow);
        assert_eq!(v.bitrate_kbps(), Some(3500));
    }

    #[test]
    fn a_joiner_gets_nothing_until_a_keyframe_and_asks_for_one() {
        let v = Viewers::new();
        let mut viewer = v.join(4000);
        assert!(v.keyframe_wanted());
        v.keyframe_coming();
        assert!(!viewer.admit(&h264(7, DELTA)));
        assert!(v.keyframe_wanted(), "a held-back delta must ask again");
        assert!(viewer.admit(&h264(8, IDR)));
        assert!(viewer.admit(&h264(9, DELTA)));
    }

    #[test]
    fn a_missed_frame_holds_deltas_until_the_next_keyframe() {
        let v = Viewers::new();
        let mut viewer = v.join(4000);
        assert!(viewer.admit(&h264(u32::MAX, IDR)));
        assert!(viewer.admit(&h264(0, DELTA)), "sequence numbers wrap");
        v.keyframe_coming();
        assert!(viewer.is_behind(&h264(2, DELTA)));
        assert!(!viewer.admit(&h264(2, DELTA)));
        assert!(!viewer.admit(&h264(3, DELTA)), "still undecodable");
        assert!(v.keyframe_wanted());
        assert!(!viewer.is_behind(&h264(4, IDR)));
        assert!(viewer.admit(&h264(4, IDR)));
        assert!(!viewer.is_behind(&h264(5, DELTA)));
    }

    #[test]
    fn jpeg_frames_never_wait() {
        let v = Viewers::new();
        let mut viewer = v.join(4000);
        v.keyframe_coming();
        for seq in [3, 9, 10] {
            assert!(viewer.admit(&EncodedFrame {
                codec: Codec::Jpeg,
                ..h264(seq, 0)
            }));
        }
        assert!(!v.keyframe_wanted());
    }

    #[test]
    fn waiting_ends_when_a_viewer_joins() {
        let v = Viewers::new();
        assert!(!v.wait(Duration::from_millis(5)));
        let joiner = Arc::clone(&v);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            joiner.join(1000)
        });
        assert!(v.wait(Duration::from_secs(10)));
        drop(t.join().unwrap());
        assert!(!v.wait(Duration::from_millis(5)));
    }
}
