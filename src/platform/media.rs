
use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub enum OsMediaAction {
    Toggle,
    Play,
    Pause,
    Next,
    Prev,
}

pub struct MediaSession {
    controls: MediaControls,
}

impl MediaSession {
    pub fn new<F>(hwnd: Option<*mut std::ffi::c_void>, on_action: F) -> Option<Self>
    where
        F: Fn(OsMediaAction) + Send + 'static,
    {
        let config = PlatformConfig {
            dbus_name: "FckYandex",
            display_name: "FckYandex",
            hwnd,
        };
        let mut controls = MediaControls::new(config).ok()?;
        let _ = controls.attach(move |ev| match ev {
            MediaControlEvent::Toggle => on_action(OsMediaAction::Toggle),
            MediaControlEvent::Play => on_action(OsMediaAction::Play),
            MediaControlEvent::Pause => on_action(OsMediaAction::Pause),
            MediaControlEvent::Next => on_action(OsMediaAction::Next),
            MediaControlEvent::Previous => on_action(OsMediaAction::Prev),
            _ => {}
        });
        Some(Self { controls })
    }

    pub fn update_metadata(&mut self, title: &str, artist: &str, duration_secs: i32, cover_url: Option<&str>) {
        let duration = if duration_secs > 0 {
            Some(Duration::from_secs(duration_secs as u64))
        } else {
            None
        };
        let _ = self.controls.set_metadata(MediaMetadata {
            title: Some(title),
            artist: Some(artist),
            album: None,
            duration,
            cover_url,
        });
    }

    pub fn update_playback(&mut self, playing: bool, elapsed_ms: u64) {
        let progress = Some(MediaPosition(Duration::from_millis(elapsed_ms)));
        let pb = if playing {
            MediaPlayback::Playing { progress }
        } else {
            MediaPlayback::Paused { progress }
        };
        let _ = self.controls.set_playback(pb);
    }
}
