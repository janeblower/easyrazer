//! Frames on the pipe: a little-endian `u32` length, then that many bytes of JSON.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{self, Read, Write};

/// Largest frame a client may send.
pub const CLIENT_LIMIT: usize = 1 << 20;
/// Largest frame the service may send; the HID log holds up to 50 000 entries.
pub const SERVER_LIMIT: usize = 32 << 20;

pub fn write<W: Write, T: Serialize>(out: &mut W, msg: &T, limit: usize) -> io::Result<()> {
    write_with(out, msg, limit, &mut Vec::new())
}

/// `write`, building the frame in `bytes`, which a writer can keep between frames.
pub fn write_with<W: Write, T: Serialize>(
    out: &mut W,
    msg: &T,
    limit: usize,
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    bytes.clear();
    bytes.extend_from_slice(&[0; 4]);
    serde_json::to_writer(&mut *bytes, msg)?;
    let length = bytes.len() - 4;
    if length > limit {
        bytes.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    bytes[..4].copy_from_slice(&(length as u32).to_le_bytes());
    out.write_all(bytes)?;
    out.flush()
}

/// Reads one frame; a length over `limit` fails before anything is allocated for it.
pub fn read<R: Read, T: DeserializeOwned>(input: &mut R, limit: usize) -> io::Result<T> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    if length > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientMsg, PROTO, Role};
    use std::io::Cursor;

    fn hello() -> ClientMsg {
        ClientMsg::Hello {
            proto: PROTO,
            role: Role::Window,
            version: "v".into(),
        }
    }

    fn raw(length: u32, body: &[u8]) -> Cursor<Vec<u8>> {
        let mut bytes = length.to_le_bytes().to_vec();
        bytes.extend_from_slice(body);
        Cursor::new(bytes)
    }

    #[test]
    fn frames_round_trip() {
        let mut bytes = Vec::new();
        write(&mut bytes, &hello(), CLIENT_LIMIT).unwrap();
        write(
            &mut bytes,
            &ClientMsg::Subscribe {
                depth: true,
                hid_log: true,
            },
            CLIENT_LIMIT,
        )
        .unwrap();
        let mut input = Cursor::new(bytes);
        assert_eq!(
            read::<_, ClientMsg>(&mut input, CLIENT_LIMIT).unwrap(),
            hello()
        );
        assert_eq!(
            read::<_, ClientMsg>(&mut input, CLIENT_LIMIT).unwrap(),
            ClientMsg::Subscribe {
                depth: true,
                hid_log: true
            }
        );
    }

    #[test]
    fn oversized_frames_are_refused_both_ways() {
        let mut bytes = Vec::new();
        let err = write(&mut bytes, &"x".repeat(100), 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(bytes.is_empty());
        let mut input = raw(u32::MAX, b"");
        let err = read::<_, ClientMsg>(&mut input, CLIENT_LIMIT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let mut input = raw(CLIENT_LIMIT as u32 + 1, b"");
        let err = read::<_, ClientMsg>(&mut input, CLIENT_LIMIT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn garbage_is_invalid_data() {
        for body in [&b"garbage"[..], b"{\"Hello\":1}", b"\xff\xfe", b""] {
            let mut input = raw(body.len() as u32, body);
            let err = read::<_, ClientMsg>(&mut input, CLIENT_LIMIT).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn truncated_frames_are_eof() {
        let mut bytes = Vec::new();
        write(&mut bytes, &hello(), CLIENT_LIMIT).unwrap();
        for cut in [0, 2, 4, bytes.len() - 1] {
            let mut input = Cursor::new(bytes[..cut].to_vec());
            let err = read::<_, ClientMsg>(&mut input, CLIENT_LIMIT).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
    }
}
