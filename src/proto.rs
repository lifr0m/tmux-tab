//! Client/server protocol: [kind: 1 byte][length: 4 bytes BE][data].
use serde_json::Value;
use std::io::{self, Read};

pub const JSON: u8 = b'J'; // JSON request/reply
pub const OUT: u8 = b'O'; // rendered screen update → client
pub const STATUS: u8 = b'S'; // session state (windows, active one) → client
pub const EXIT: u8 = b'X'; // session closed / server stopped → client
pub const MSG: u8 = b'M'; // short message for the status line → client
pub const INPUT: u8 = b'I'; // keyboard input → server
pub const RESIZE: u8 = b'R'; // new terminal size → server
pub const CTRL: u8 = b'C'; // command (new window, switch, …) → server

pub fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + data.len());
    v.push(kind);
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

pub fn json_frame(kind: u8, v: &Value) -> Vec<u8> {
    frame(kind, v.to_string().as_bytes())
}

pub fn read_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let n = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if n > 64 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut data = vec![0u8; n];
    r.read_exact(&mut data)?;
    Ok((h[0], data))
}
