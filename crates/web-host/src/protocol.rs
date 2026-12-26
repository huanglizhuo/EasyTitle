//! Native messaging frames: native-endian u32 length followed by UTF-8 JSON.

use std::io::{self, ErrorKind, Read, Write};

use serde::{Deserialize, Serialize};

pub const PROTOCOL: u32 = 1;
pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_IN: usize = 64 * 1024 * 1024;
/// Chrome drops the connection on a larger host message.
pub const MAX_OUT: usize = 1024 * 1024 - 1;

/// Unknown fields are ignored; numbers are validated by the receiver.
#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum Incoming {
    Hello {
        protocol: u32,
        ext_version: String,
    },
    Start {
        session: String,
        source: String,
        duration_ms: Option<f64>,
        /// The sound is recorded as it plays, so cues are always late.
        live: Option<bool>,
        asr: Option<String>,
        target: Option<String>,
        mode: Option<String>,
    },
    Configure {
        session: String,
        asr: Option<String>,
        source: Option<String>,
        target: Option<String>,
        mode: Option<String>,
    },
    Models {
        action: String,
        asr: Option<String>,
        mode: Option<String>,
    },
    Media {
        session: String,
        stream: u64,
        seq: u64,
        offset_ms: f64,
        // `init` is part of the contract, but the host only concatenates.
        data: String,
    },
    /// Subtitles the extension already has for `from..to` ms: from the site's
    /// own track, or kept from an earlier session. Nothing there is recognised.
    Cues {
        session: String,
        from: f64,
        to: f64,
        language: Option<String>,
        cues: Vec<Given>,
    },
    Playback {
        session: String,
        media_ms: f64,
        rate: f64,
        paused: bool,
    },
    Stop {
        session: String,
    },
}

/// One line of an incoming `cues`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Given {
    pub start_ms: f64,
    pub end_ms: f64,
    pub text: String,
    pub translation: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Line {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
}

/// One model the popup asks about.
#[derive(Debug, Serialize)]
pub struct Item {
    pub id: &'static str,
    pub name: &'static str,
    pub bytes: u64,
    pub ready: bool,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum Outgoing {
    Hello {
        protocol: u32,
        host_version: &'static str,
        /// What this host understands beyond protocol 1.
        features: &'static [&'static str],
    },
    Status {
        session: String,
        phase: &'static str,
        processed: Vec<(i64, i64)>,
        language: Option<&'static str>,
        behind: bool,
        prepared_ms: Option<i64>,
    },
    Models {
        state: &'static str,
        items: Vec<Item>,
        #[serde(skip_serializing_if = "Option::is_none")]
        done_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        need_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        free_bytes: Option<u64>,
    },
    Cues {
        session: String,
        from: i64,
        to: i64,
        cues: Vec<Line>,
    },
    Resend {
        session: String,
        stream: u64,
    },
    Error {
        code: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        retryable: bool,
        detail: &'static str,
        // Only on VERSION, so the extension can tell which side to update.
        #[serde(skip_serializing_if = "Option::is_none")]
        protocol: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        host_version: Option<&'static str>,
    },
}

impl Outgoing {
    pub fn error(code: &'static str, retryable: bool, detail: &'static str) -> Self {
        Self::Error {
            code,
            session: None,
            retryable,
            detail,
            protocol: None,
            host_version: None,
        }
    }

    pub fn session_error(session: &str, code: &'static str, detail: &'static str) -> Self {
        Self::Error {
            code,
            session: Some(session.to_owned()),
            retryable: false,
            detail,
            protocol: None,
            host_version: None,
        }
    }
}

/// `Ok(None)` is EOF at a frame boundary. `UnexpectedEof` is EOF inside a frame,
/// `InvalidData` an oversized frame (the stream cannot be resynchronised).
pub fn read_frame(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        match input.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    let len = u32::from_ne_bytes(header) as usize;
    if len > MAX_IN {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; len];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

pub fn write_frame(output: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_OUT {
        return Err(ErrorKind::InvalidData.into());
    }
    output.write_all(&(body.len() as u32).to_ne_bytes())?;
    output.write_all(&body)?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32).to_ne_bytes()[..], body].concat()
    }

    #[test]
    fn reads_frames_then_clean_eof() {
        let bytes = [frame(b"ab"), frame(b"")].concat();
        let mut input = &bytes[..];
        assert_eq!(read_frame(&mut input).unwrap().unwrap(), b"ab");
        assert_eq!(read_frame(&mut input).unwrap().unwrap(), b"");
        assert!(read_frame(&mut input).unwrap().is_none());
    }

    #[test]
    fn partial_frame_is_an_error() {
        for cut in [1, 3, 4, 5] {
            let bytes = frame(b"abc");
            let err = read_frame(&mut &bytes[..cut]).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn oversized_frame_is_rejected_from_the_header() {
        let header = (MAX_IN as u32 + 1).to_ne_bytes();
        let err = read_frame(&mut &header[..]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn oversized_output_writes_nothing() {
        let mut out = Vec::new();
        assert!(write_frame(&mut out, &"x".repeat(MAX_OUT)).is_err());
        assert!(out.is_empty());
    }
}
