//! Length-prefixed JSON frames.
//!
//! A frame is `u32` little-endian length followed by exactly that many UTF-8
//! bytes of JSON. The length is checked *before* allocating, so a hostile or
//! broken peer cannot make the reader reserve gigabytes, and the cap is shared
//! by both ends so the failure is symmetric.
//!
//! Reads are bounded in time by the caller's socket/pipe timeouts; this module
//! only bounds size.

use anyhow::Result;
use std::io::{self, Read, Write};

/// 1 MiB. Large enough for a 500-row page of alerts with evidence, small enough
/// that a stuck peer cannot pin much memory per connection.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1024 * 1024;

/// 4-byte length prefix.
pub const LENGTH_PREFIX_BYTES: usize = 4;

#[derive(Debug)]
pub enum FrameError {
    /// Peer closed cleanly between frames. Not an error condition.
    Closed,
    /// Announced length is zero or above the cap.
    BadLength(u32),
    /// Peer closed mid-frame.
    Truncated {
        wanted: usize,
        got: usize,
    },
    /// Body was not valid UTF-8 or not valid JSON.
    Body(String),
    Io(io::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("连接已关闭"),
            Self::BadLength(length) => write!(f, "帧长度不合法: {length}"),
            Self::Truncated { wanted, got } => {
                write!(f, "帧不完整: 期望 {wanted} 字节，只读到 {got} 字节")
            }
            Self::Body(message) => write!(f, "帧内容无效: {message}"),
            Self::Io(error) => write!(f, "读取帧失败: {error}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Serializes one frame into a buffer.
pub fn encode_frame(body: &[u8], max: usize) -> Result<Vec<u8>> {
    anyhow::ensure!(!body.is_empty(), "帧内容为空");
    anyhow::ensure!(body.len() <= max, "帧超过上限: {} > {max} 字节", body.len());
    anyhow::ensure!(body.len() <= u32::MAX as usize, "帧长度超出 u32 表示范围");
    let mut out = Vec::with_capacity(LENGTH_PREFIX_BYTES + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

/// Splits a raw buffer into one frame body. Used by tests and by transports
/// that hand over whole buffers (Windows message mode, for instance).
pub fn decode_frame(buffer: &[u8], max: usize) -> Result<Vec<u8>, FrameError> {
    if buffer.len() < LENGTH_PREFIX_BYTES {
        return Err(FrameError::Truncated {
            wanted: LENGTH_PREFIX_BYTES,
            got: buffer.len(),
        });
    }
    let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    if length == 0 || length > max {
        return Err(FrameError::BadLength(length as u32));
    }
    let body = &buffer[LENGTH_PREFIX_BYTES..];
    if body.len() < length {
        return Err(FrameError::Truncated {
            wanted: length,
            got: body.len(),
        });
    }
    Ok(body[..length].to_vec())
}

/// Writes one frame. The whole frame goes out under a single `write_all`, so a
/// peer never observes a half frame from a concurrent writer.
pub fn write_frame(writer: &mut impl Write, body: &[u8], max: usize) -> Result<()> {
    let frame = encode_frame(body, max)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Reads one frame. Returns [`FrameError::Closed`] only when the peer closed
/// before the first byte of the prefix; a close mid-frame is `Truncated`,
/// because that means the peer died while sending and the caller should log it.
pub fn read_frame(reader: &mut impl Read, max: usize) -> Result<Vec<u8>, FrameError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    let mut filled = 0;
    while filled < LENGTH_PREFIX_BYTES {
        match reader.read(&mut prefix[filled..]) {
            Ok(0) if filled == 0 => return Err(FrameError::Closed),
            Ok(0) => {
                return Err(FrameError::Truncated {
                    wanted: LENGTH_PREFIX_BYTES,
                    got: filled,
                });
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(FrameError::Io(error)),
        }
    }
    let length = u32::from_le_bytes(prefix) as usize;
    if length == 0 || length > max {
        return Err(FrameError::BadLength(length as u32));
    }
    // Allocate only after the length has been validated.
    let mut body = vec![0u8; length];
    let mut filled = 0;
    while filled < length {
        match reader.read(&mut body[filled..]) {
            Ok(0) => {
                return Err(FrameError::Truncated {
                    wanted: length,
                    got: filled,
                });
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(FrameError::Io(error)),
        }
    }
    Ok(body)
}

/// Convenience wrapper: read a frame and parse it as JSON.
pub fn read_json_frame<T: serde::de::DeserializeOwned>(
    reader: &mut impl Read,
    max: usize,
) -> Result<T, FrameError> {
    let body = read_frame(reader, max)?;
    serde_json::from_slice(&body).map_err(|error| FrameError::Body(error.to_string()))
}

/// Convenience wrapper: serialize to JSON and write it as one frame.
pub fn write_json_frame<T: serde::Serialize>(
    writer: &mut impl Write,
    value: &T,
    max: usize,
) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    write_frame(writer, &body, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_frame() {
        let body = br#"{"id":1,"method":"status"}"#;
        let frame = encode_frame(body, 1024).unwrap();
        assert_eq!(&frame[..4], &(body.len() as u32).to_le_bytes());
        assert_eq!(decode_frame(&frame, 1024).unwrap(), body);
    }

    #[test]
    fn reads_back_to_back_frames_from_one_stream() {
        let mut stream = Vec::new();
        for index in 0..3u32 {
            write_json_frame(&mut stream, &serde_json::json!({"id": index}), 1024).unwrap();
        }
        let mut cursor = io::Cursor::new(stream);
        for index in 0..3u32 {
            let value: serde_json::Value = read_json_frame(&mut cursor, 1024).unwrap();
            assert_eq!(value["id"], index);
        }
        assert!(matches!(
            read_frame(&mut cursor, 1024),
            Err(FrameError::Closed)
        ));
    }

    #[test]
    fn rejects_an_announced_length_above_the_cap() {
        let mut frame = ((DEFAULT_MAX_FRAME_BYTES + 1) as u32)
            .to_le_bytes()
            .to_vec();
        frame.extend_from_slice(b"x");
        assert!(matches!(
            decode_frame(&frame, DEFAULT_MAX_FRAME_BYTES),
            Err(FrameError::BadLength(_))
        ));
    }

    #[test]
    fn rejects_zero_length() {
        assert!(matches!(
            decode_frame(&0u32.to_le_bytes(), 1024),
            Err(FrameError::BadLength(0))
        ));
        let mut writer = Vec::new();
        assert!(write_frame(&mut writer, b"", 1024).is_err());
    }

    #[test]
    fn reports_truncation_instead_of_guessing() {
        let mut frame = 100u32.to_le_bytes().to_vec();
        frame.extend_from_slice(b"short");
        assert!(matches!(
            decode_frame(&frame, 1024),
            Err(FrameError::Truncated {
                wanted: 100,
                got: 5
            })
        ));

        let partial_prefix = vec![1u8, 2];
        assert!(matches!(
            decode_frame(&partial_prefix, 1024),
            Err(FrameError::Truncated { wanted: 4, got: 2 })
        ));
    }

    #[test]
    fn distinguishes_clean_close_from_a_death_mid_frame() {
        let empty: Vec<u8> = Vec::new();
        let mut cursor = io::Cursor::new(empty);
        assert!(matches!(
            read_frame(&mut cursor, 1024),
            Err(FrameError::Closed)
        ));

        // Prefix says 10 bytes, then the stream ends after 3.
        let mut partial = 10u32.to_le_bytes().to_vec();
        partial.extend_from_slice(b"abc");
        let mut cursor = io::Cursor::new(partial);
        assert!(matches!(
            read_frame(&mut cursor, 1024),
            Err(FrameError::Truncated { wanted: 10, got: 3 })
        ));
    }

    #[test]
    fn rejects_invalid_json_bodies() {
        let mut stream = Vec::new();
        write_frame(&mut stream, b"{not json", 1024).unwrap();
        let mut cursor = io::Cursor::new(stream);
        let result: Result<serde_json::Value, FrameError> = read_json_frame(&mut cursor, 1024);
        assert!(matches!(result, Err(FrameError::Body(_))));
    }

    #[test]
    fn does_not_allocate_for_an_oversized_announced_length() {
        // A peer announcing 512 MiB must be rejected on the prefix alone.
        let frame = (512u32 * 1024 * 1024).to_le_bytes();
        let start = std::time::Instant::now();
        let error = decode_frame(&frame, DEFAULT_MAX_FRAME_BYTES).unwrap_err();
        assert!(matches!(error, FrameError::BadLength(_)));
        assert!(start.elapsed().as_millis() < 50);
    }
}
