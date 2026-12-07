//! Voice message playback on the OS output device (rodio/cpal).
//!
//! Decoding happens on a detached thread so the UI never blocks. There is no mixer state in the
//! app: each voice message plays to its end, and starting another one plays alongside it.

use std::path::Path;

use rodio::Source as _;

/// Decode `bytes` (MP3/M4A/Opus) and play them on the default output device.
pub fn play(bytes: Vec<u8>) {
    std::thread::spawn(move || {
        let Ok(handle) = rodio::DeviceSinkBuilder::open_default_sink() else {
            return;
        };
        let player = rodio::Player::connect_new(&handle.mixer());
        let Ok(source) = rodio::Decoder::try_from(std::io::Cursor::new(bytes)) else {
            return;
        };
        player.append(source);
        player.sleep_until_end();
    });
}

/// Length of an audio file in milliseconds, when the decoder knows it.
pub fn duration_ms(path: &Path) -> i64 {
    let Ok(file) = std::fs::File::open(path) else {
        return 0;
    };
    let Ok(source) = rodio::Decoder::try_from(file) else {
        return 0;
    };
    source
        .total_duration()
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}
