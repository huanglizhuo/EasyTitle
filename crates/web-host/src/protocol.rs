//! Native messaging frames: native-endian u32 length followed by UTF-8 JSON.

use std::io::{self, ErrorKind, Read, Write};

use serde::{Deserialize, Serialize};

pub const PROTOCOL: u32 = 1;
pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_IN: usize = 64 * 1024 * 1024;
/// Chrome drops the connection on a larger host message.
pub const MAX_OUT: usize = 1024 * 1024 - 1;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Incoming {
    Hello {
        protocol: u32,
        #[serde(rename = "extVersion")]
        ext_version: String,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Outgoing {
    Hello {
        protocol: u32,
        #[serde(rename = "hostVersion")]
        host_version: &'static str,
    },
    Error {
        code: &'static str,
        retryable: bool,
        detail: &'static str,
        // Only on VERSION, so the extension can tell which side to update.
        #[serde(skip_serializing_if = "Option::is_none")]
        protocol: Option<u32>,
        #[serde(rename = "hostVersion", skip_serializing_if = "Option::is_none")]
        host_version: Option<&'static str>,
    },
}

impl Outgoing {
    pub fn error(code: &'static str, retryable: bool, detail: &'static str) -> Self {
        Self::Error {
            code,
            retryable,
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
