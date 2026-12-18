//! MPRIS2 over D-Bus: the interface desktops and media keys speak.
//!
//! Claiming `org.mpris.MediaPlayer2.kkmp` is what makes XF86AudioPlay,
//! XF86AudioNext and friends reach kkmp while it sits in some other tmux
//! window, and it is the same interface `playerctl` speaks.
//!
//! Async is quarantined in here: one thread owns the bus connection, the ui
//! publishes a snapshot every tick and drains commands through a channel.
//! A watcher thread polls the snapshot and emits the signals that changed.
//! Without a session bus (a bare tty, CI) `start` fails and the app simply
//! runs without media key support.

use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::mpsc::channel;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
const PATH: &str = "/org/mpris/MediaPlayer2";
#[cfg(target_os = "linux")]
const NAME: &str = "org.mpris.MediaPlayer2.kkmp";

/// Something the desktop asked us to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Remote {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Prev,
    /// Relative seek, in microseconds, as the spec sends it.
    Seek(i64),
    /// Absolute position in the playing track, in microseconds.
    SetPosition(i64),
    Volume(f64),
    Quit,
}

/// What the desktop is allowed to know about us. Refreshed every tick.
#[derive(Clone, Default, PartialEq)]
pub struct Status {
    pub has_track: bool,
    pub paused: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub path: PathBuf,
    /// The MPRIS track id of the playing track, so cue-sheet pseudo-tracks
    /// of one image do not collide.
    pub id: String,
    pub length_us: u64,
    pub pos_us: u64,
    /// 0.0 to 1.0, as MPRIS wants it.
    pub volume: f64,
    pub can_next: bool,
    pub can_prev: bool,
    /// "None", "Track" or "Playlist".
    pub loop_status: String,
    pub shuffle: bool,
    /// Bumped on every seek, so the watcher knows to send `Seeked`.
    pub seeks: u64,
}

impl Status {
    /// The spec's three playback states.
    pub fn state(&self) -> &'static str {
        match (self.has_track, self.paused) {
            (false, _) => "Stopped",
            (true, true) => "Paused",
            (true, false) => "Playing",
        }
    }
}

/// The handle the ui keeps: commands coming in, status going out.
pub struct Mpris {
    pub rx: Receiver<Remote>,
    status: Arc<Mutex<Status>>,
}

impl Mpris {
    /// Publish the current state; the watcher turns changes into signals.
    pub fn publish(&self, status: &Status) {
        if let Ok(mut slot) = self.status.lock() {
            if *slot != *status {
                slot.clone_from(status);
            }
        }
    }
}

/// Connect to the session bus and serve the two MPRIS interfaces. Errors
/// when there is no session bus, which is normal on a bare tty.
pub fn start() -> std::io::Result<Mpris> {
    #[cfg(target_os = "linux")]
    {
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        // A second kkmp cannot claim the plain name, and the spec has it park
        // under an instance name instead of failing.
        let conn = linux::serve(NAME, &tx, &status)
            .or_else(|_| {
                linux::serve(
                    &format!("{NAME}.instance{}", std::process::id()),
                    &tx,
                    &status,
                )
            })
            .map_err(std::io::Error::other)?;

        // Desktop widgets update off signals, so watch the snapshot and announce
        // the transitions that matter.
        let watched = Arc::clone(&status);
        std::thread::Builder::new()
            .name("kkmp-mpris".into())
            .spawn(move || linux::watch(conn, watched))
            .map_err(std::io::Error::other)?;

        Ok(Mpris { rx, status })
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "mpris needs a session bus, which only linux has",
        ))
    }
}

/// The track id for a track, which has to be a valid object path: archive
/// entries and cue slices hash into one together with the file.
pub fn track_id(t: &crate::track::TrackRef) -> String {
    let mut src = t.path.to_string_lossy().into_owned();
    if let Some(e) = &t.entry {
        src.push('#');
        src.push_str(e);
    }
    if let Some(o) = t.span.as_ref().map(|s| s.start_ms) {
        src.push('+');
        src.push_str(&o.to_string());
    }
    let id = src.bytes().fold(0u64, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u64::from(b))
    });
    format!("/org/mpris/kkmp/track/{id}")
}

/// `file:///home/me/a b.mp3`, with the characters that break url parsers escaped.
pub fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Linux only: the D-Bus side of everything above.
#[cfg(target_os = "linux")]
mod linux {
    use super::{file_uri, Remote, Status, PATH};
    use std::collections::HashMap;

    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use zbus::interface;

    use zbus::zvariant::{ObjectPath, OwnedValue, Value};

    pub fn serve(
        name: &str,
        tx: &Sender<Remote>,
        status: &Arc<Mutex<Status>>,
    ) -> zbus::Result<zbus::blocking::Connection> {
        zbus::blocking::connection::Builder::session()?
            .name(name)?
            .serve_at(PATH, Root { tx: tx.clone() })?
            .serve_at(
                PATH,
                Player {
                    tx: tx.clone(),
                    status: Arc::clone(status),
                },
            )?
            .build()
    }

    /// Whether the metadata a widget draws changed: the title is not the
    /// whole of it. A probe pass fills artist, album and the duration in
    /// after the track is already known, and cue-sheet tracks share one
    /// file path while differing in id.
    pub(super) fn metadata_changed(now: &Status, last: &Status) -> bool {
        now.path != last.path
            || now.title != last.title
            || now.artist != last.artist
            || now.album != last.album
            || now.id != last.id
            || now.length_us != last.length_us
    }

    /// Poll the snapshot and emit the signals for whatever changed.
    pub fn watch(conn: zbus::blocking::Connection, watched: Arc<Mutex<Status>>) {
        let Ok(iface) = conn.object_server().interface::<_, Player>(PATH) else {
            return;
        };
        let mut last = Status::default();
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let now = match watched.lock() {
                Ok(s) => s.clone(),
                Err(_) => return,
            };
            // The spec's own signal names, emitted straight through the
            // emitter: the interface macro reserves <property>_changed for
            // its generated PropertiesChanged helpers.
            let emitter = iface.signal_emitter();
            const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
            if now.has_track != last.has_track || now.paused != last.paused {
                let _ =
                    zbus::block_on(emitter.emit(PLAYER, "PlaybackStatusChanged", &(now.state(),)));
            }
            if metadata_changed(&now, &last) {
                let _ = zbus::block_on(emitter.emit(PLAYER, "MetadataChanged", &()));
            }
            if (now.volume - last.volume).abs() > f64::EPSILON {
                let _ = zbus::block_on(emitter.emit(PLAYER, "VolumeChanged", &(now.volume,)));
            }
            if now.shuffle != last.shuffle {
                let _ = zbus::block_on(emitter.emit(PLAYER, "ShuffleChanged", &(now.shuffle,)));
            }
            if now.loop_status != last.loop_status {
                let _ = zbus::block_on(emitter.emit(
                    PLAYER,
                    "LoopStatusChanged",
                    &(now.loop_status.clone(),),
                ));
            }
            // No spec signal for the can-* flags, so desktops get a plain
            // PropertiesChanged when they move.
            if now.can_next != last.can_next || now.can_prev != last.can_prev {
                let mut changed = HashMap::new();
                changed.insert("CanGoNext", OwnedValue::from(now.can_next));
                changed.insert("CanGoPrevious", OwnedValue::from(now.can_prev));
                let _ = zbus::block_on(emitter.emit(
                    PLAYER,
                    "PropertiesChanged",
                    &(PLAYER, changed, Vec::<&str>::new()),
                ));
            }
            // A widget extrapolates the position from the last one it was
            // told, so a jump it is not told about is drawn as if it had
            // never happened.
            if now.seeks != last.seeks {
                let _ = zbus::block_on(emitter.emit(PLAYER, "Seeked", &(now.pos_us as i64,)));
            }
            last = now;
        }
    }

    /// `org.mpris.MediaPlayer2`: the application itself.
    struct Root {
        tx: Sender<Remote>,
    }

    #[interface(name = "org.mpris.MediaPlayer2")]
    impl Root {
        fn raise(&self) {}

        fn quit(&self) {
            let _ = self.tx.send(Remote::Quit);
        }

        #[zbus(property)]
        fn can_quit(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_raise(&self) -> bool {
            // kkmp lives in whatever terminal started it; we cannot summon it.
            false
        }

        #[zbus(property)]
        fn has_track_list(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn identity(&self) -> String {
            "kkmp".into()
        }

        /// Empty: `OpenUri` is a no-op, and the spec reads an empty list as
        /// "do not send me any".
        #[zbus(property)]
        fn supported_uri_schemes(&self) -> Vec<String> {
            Vec::new()
        }

        #[zbus(property)]
        fn supported_mime_types(&self) -> Vec<String> {
            // One entry per extension in track::AUDIO_EXTENSIONS that has a
            // registered media type, so a desktop does not offer kkmp a file
            // it would then refuse to scan.
            [
                "audio/mpeg",
                "audio/flac",
                "audio/ogg",
                "audio/oga",
                "audio/opus",
                "audio/mp4",
                "audio/wav",
                "audio/aac",
                "audio/x-ms-wma",
                "audio/x-aiff",
                "audio/x-ape",
                "audio/x-matroska",
                "audio/webm",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect()
        }
    }

    /// `org.mpris.MediaPlayer2.Player`: the transport controls.
    struct Player {
        tx: Sender<Remote>,
        status: Arc<Mutex<Status>>,
    }

    impl Player {
        fn status(&self) -> Status {
            self.status.lock().map(|s| s.clone()).unwrap_or_default()
        }

        fn send(&self, remote: Remote) {
            let _ = self.tx.send(remote);
        }
    }

    #[interface(name = "org.mpris.MediaPlayer2.Player")]
    impl Player {
        fn next(&self) {
            self.send(Remote::Next);
        }

        fn previous(&self) {
            self.send(Remote::Prev);
        }

        fn pause(&self) {
            self.send(Remote::Pause);
        }

        fn play_pause(&self) {
            self.send(Remote::PlayPause);
        }

        fn stop(&self) {
            self.send(Remote::Stop);
        }

        fn play(&self) {
            self.send(Remote::Play);
        }

        fn seek(&self, offset_us: i64) {
            self.send(Remote::Seek(offset_us));
        }

        /// The spec's absolute seek, ignored when it names a track that is
        /// not the one playing, as it says to.
        fn set_position(&self, track: ObjectPath<'_>, position_us: i64) {
            let status = self.status();
            let id = status.id.clone();
            if track.as_str() == id && position_us >= 0 {
                self.send(Remote::SetPosition(position_us));
            }
        }

        fn open_uri(&self, _uri: String) {}

        #[zbus(property)]
        fn playback_status(&self) -> String {
            self.status().state().into()
        }

        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedValue> {
            let s = self.status();
            let mut meta = HashMap::new();
            if let Ok(path) = ObjectPath::try_from(s.id.as_str()) {
                if let Ok(v) = OwnedValue::try_from(Value::from(path)) {
                    meta.insert("mpris:trackid".into(), v);
                }
            }
            if let Ok(v) = OwnedValue::try_from(Value::from(s.length_us as i64)) {
                meta.insert("mpris:length".into(), v);
            }
            if let Ok(v) = OwnedValue::try_from(Value::from(s.title.clone())) {
                meta.insert("xesam:title".into(), v);
            }
            if let Ok(v) = OwnedValue::try_from(Value::from(vec![s.artist.clone()])) {
                meta.insert("xesam:artist".into(), v);
            }
            if let Ok(v) = OwnedValue::try_from(Value::from(s.album.clone())) {
                meta.insert("xesam:album".into(), v);
            }
            if let Ok(v) = OwnedValue::try_from(Value::from(file_uri(&s.path))) {
                meta.insert("xesam:url".into(), v);
            }
            meta
        }

        #[zbus(property)]
        fn volume(&self) -> f64 {
            self.status().volume
        }

        #[zbus(property)]
        fn set_volume(&self, volume: f64) {
            self.send(Remote::Volume(volume.clamp(0.0, 1.0)));
        }

        #[zbus(property)]
        fn position(&self) -> i64 {
            self.status().pos_us as i64
        }

        #[zbus(property)]
        fn rate(&self) -> f64 {
            1.0
        }

        #[zbus(property)]
        fn minimum_rate(&self) -> f64 {
            1.0
        }

        #[zbus(property)]
        fn maximum_rate(&self) -> f64 {
            1.0
        }

        #[zbus(property)]
        fn loop_status(&self) -> String {
            self.status().loop_status.clone()
        }

        #[zbus(property)]
        fn shuffle(&self) -> bool {
            self.status().shuffle
        }

        #[zbus(property)]
        fn can_go_next(&self) -> bool {
            self.status().can_next
        }

        #[zbus(property)]
        fn can_go_previous(&self) -> bool {
            self.status().can_prev
        }

        #[zbus(property)]
        fn can_play(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_pause(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_seek(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_control(&self) -> bool {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::collections::HashMap;
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    /// Client-side view of the player, for the live test below.
    #[cfg(target_os = "linux")]
    #[zbus::proxy(
        interface = "org.mpris.MediaPlayer2.Player",
        default_service = "org.mpris.MediaPlayer2.kkmp",
        default_path = "/org/mpris/MediaPlayer2"
    )]
    trait PlayerIface {
        #[zbus(property)]
        fn playback_status(&self) -> zbus::Result<String>;

        #[zbus(property)]
        fn metadata(&self) -> zbus::Result<HashMap<String, zbus::zvariant::OwnedValue>>;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn metadata_changed_covers_what_a_widget_draws() {
        use super::linux::metadata_changed;
        let base = Status::default();
        assert!(!metadata_changed(&base, &base), "nothing moved");

        let title = Status {
            title: "Song".into(),
            ..Default::default()
        };
        assert!(metadata_changed(&title, &base));

        // The probe pass filling tags in after the fact is the case the old
        // path/title-only check missed.
        let tagged = Status {
            title: "Song".into(),
            artist: "Someone".into(),
            ..Default::default()
        };
        assert!(
            metadata_changed(&tagged, &title),
            "an artist-only change is a metadata change"
        );
        let mut albumed = tagged.clone();
        albumed.album = "An Album".into();
        assert!(metadata_changed(&albumed, &tagged));
        let mut timed = albumed.clone();
        timed.length_us = 210_000_000;
        assert!(metadata_changed(&timed, &albumed));
    }

    #[test]
    fn track_ids_are_valid_object_paths() {
        let tr = crate::track::TrackRef {
            path: "/home/me/a b/c.flac".into(),
            entry: Some("in.zip#x".into()),
            span: Some(crate::track::ImageSpan {
                start_ms: 12000,
                end_ms: None,
            }),
        };
        let id = track_id(&tr);
        assert!(id.starts_with("/org/mpris/kkmp/track/"));
        assert!(id[1..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '/'));
        // Same identity, same id; different cue slice, different id.
        assert_eq!(id, track_id(&tr.clone()));
        assert_ne!(
            id,
            track_id(&crate::track::TrackRef {
                span: None,
                ..tr.clone()
            })
        );
    }

    #[test]
    fn file_uris_escape_what_breaks_parsers() {
        assert_eq!(
            file_uri(Path::new("/home/a b/c-d.flac")),
            "file:///home/a%20b/c-d.flac"
        );
    }

    #[test]
    fn the_three_playback_states_come_out_right() {
        let mut s = Status::default();
        assert_eq!(s.state(), "Stopped");
        s.has_track = true;
        assert_eq!(s.state(), "Playing");
        s.paused = true;
        assert_eq!(s.state(), "Paused");
    }

    /// Needs a real session bus: KKMP_DBUS=1 cargo test -- --ignored
    #[test]
    #[cfg(target_os = "linux")]
    #[ignore]
    fn a_live_session_bus_shows_the_player() {
        if std::env::var("KKMP_DBUS").is_err() {
            return;
        }
        let m = start().expect("session bus");
        m.publish(&Status {
            has_track: true,
            paused: false,
            title: "Live".into(),
            ..Default::default()
        });
        std::thread::sleep(Duration::from_millis(400));

        let conn = zbus::block_on(zbus::Connection::session()).unwrap();
        let p = zbus::block_on(PlayerIfaceProxy::new(&conn)).unwrap();
        let status = zbus::block_on(p.playback_status()).unwrap();
        assert_eq!(status, "Playing");
        let meta = zbus::block_on(p.metadata()).unwrap();
        let dumped = format!("{meta:?}");
        assert!(
            dumped.contains("xesam:title") && dumped.contains("Live"),
            "{dumped}"
        );
    }
}
