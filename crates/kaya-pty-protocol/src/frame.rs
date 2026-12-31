use crate::types::{HostErrorCode, MAX_FRAME_BYTES};
use std::io::{ErrorKind, Read};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    ControlReq = 1,
    ControlResp = 2,
    HostEvent = 3,
    RawOutput = 4,
}

impl FrameKind {
    pub fn from_u8(v: u8) -> Result<Self, HostErrorCode> {
        match v {
            1 => Ok(Self::ControlReq),
            2 => Ok(Self::ControlResp),
            3 => Ok(Self::HostEvent),
            4 => Ok(Self::RawOutput),
            _ => Err(HostErrorCode::InvalidFrame),
        }
    }
}

pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Result<Vec<u8>, HostErrorCode> {
    let body_len = payload
        .len()
        .checked_add(1)
        .filter(|n| *n <= MAX_FRAME_BYTES)
        .ok_or(HostErrorCode::InvalidFrame)?;
    let mut out = Vec::with_capacity(4 + body_len);
    out.extend_from_slice(&(body_len as u32).to_be_bytes());
    out.push(kind as u8);
    out.extend_from_slice(payload);
    Ok(out)
}

fn read_mid_frame<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> Result<(), HostErrorCode> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => return Err(HostErrorCode::InvalidFrame),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                return Err(HostErrorCode::InvalidFrame);
            }
            Err(_) => return Err(HostErrorCode::IoFatal),
        }
    }
    Ok(())
}

pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<(FrameKind, Vec<u8>)>, HostErrorCode> {
    let mut hdr = [0u8; 4];
    let first = loop {
        match reader.read(&mut hdr) {
            Ok(0) => return Ok(None),
            Ok(n) => break n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(HostErrorCode::Timeout);
            }
            Err(_) => return Err(HostErrorCode::IoFatal),
        }
    };
    if first < 4 {
        read_mid_frame(reader, &mut hdr[first..])?;
    }
    let body_len = u32::from_be_bytes(hdr) as usize;
    if !(1..=MAX_FRAME_BYTES).contains(&body_len) {
        return Err(HostErrorCode::InvalidFrame);
    }
    let mut body = vec![0u8; body_len];
    read_mid_frame(reader, &mut body)?;
    let kind = FrameKind::from_u8(body[0])?;
    Ok(Some((kind, body.split_off(1))))
}
