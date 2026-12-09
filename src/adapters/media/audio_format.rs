//! Shared basic container checks for operator input and generated audio.

pub(crate) fn media_type(format: &str) -> Option<&'static str> {
    match format {
        "mp3" | "mpeg" | "mpga" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "opus" | "ogg" => Some("audio/ogg"),
        "webm" => Some("audio/webm"),
        "m4a" | "mp4" => Some("audio/mp4"),
        "aac" => Some("audio/aac"),
        _ => None,
    }
}

pub(crate) fn matches(format: &str, bytes: &[u8]) -> bool {
    match format {
        "mp3" | "mpeg" | "mpga" => {
            bytes.starts_with(b"ID3")
                || (bytes.len() >= 2
                    && bytes[0] == 0xff
                    && bytes[1] & 0xe0 == 0xe0
                    && bytes[1] & 0x06 != 0)
        }
        "wav" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "flac" => bytes.starts_with(b"fLaC"),
        "opus" => {
            bytes.starts_with(b"OggS") && bytes.windows(8).any(|window| window == b"OpusHead")
        }
        "ogg" => bytes.starts_with(b"OggS"),
        "webm" => bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]),
        "m4a" | "mp4" => bytes.len() >= 12 && &bytes[4..8] == b"ftyp",
        "aac" => {
            bytes.starts_with(b"ADIF")
                || (bytes.len() >= 2 && bytes[0] == 0xff && bytes[1] & 0xf6 == 0xf0)
        }
        _ => false,
    }
}
