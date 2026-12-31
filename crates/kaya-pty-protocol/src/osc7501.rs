use serde::{Deserialize, Serialize};

const PREFIX: &[u8] = b"\x1b]7501;";
const MAX_SEQUENCE_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyWireTurnStatus {
    Idle,
    Working,
    Waiting,
    Done,
    Error,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyWireStatus {
    pub owner_pid: i32,
    pub owner_started_at: u64,
    #[serde(default)]
    pub status: Option<AgyWireTurnStatus>,
    pub host_seq: u64,
    #[serde(default)]
    pub age_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyWireQuery {
    pub query_id: String,
    pub candidate_pid: i32,
    pub candidate_started_at: u64,
    #[serde(default)]
    pub candidate_exe: Option<String>,
    pub host_seq: u64,
    #[serde(default)]
    pub age_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Osc7501Event<C> {
    Status {
        candidate: C,
        status: Option<AgyWireTurnStatus>,
    },
    Query {
        candidate: C,
    },
}

/// 纯字节流 OSC 7501 剥离解析器（与 `kaya-core::pty::agy_status::AgyOscFilter` 语义对齐）。
pub struct Osc7501Stripper<C> {
    matched: usize,
    payload: Vec<u8>,
    origin: Option<C>,
    oversize: bool,
    saw_escape: bool,
}

impl<C> Default for Osc7501Stripper<C> {
    fn default() -> Self {
        Self {
            matched: 0,
            payload: Vec::new(),
            origin: None,
            oversize: false,
            saw_escape: false,
        }
    }
}

impl<C: Clone + PartialEq> Osc7501Stripper<C> {
    pub fn strip(
        &mut self,
        chunk: &[u8],
        mut sample: impl FnMut() -> Option<C>,
    ) -> (Vec<u8>, Vec<Osc7501Event<C>>) {
        let mut visible = Vec::with_capacity(chunk.len());
        let mut events = Vec::new();
        let mut before: Option<Option<C>> = None;
        let mut after: Option<Option<C>> = None;
        let mut offset = 0;

        while offset < chunk.len() {
            if self.matched == 0 {
                let tail = &chunk[offset..];
                let Some(esc) = tail.iter().position(|b| *b == PREFIX[0]) else {
                    visible.extend_from_slice(tail);
                    break;
                };
                visible.extend_from_slice(&tail[..esc]);
                offset += esc;
                let avail = (chunk.len() - offset).min(PREFIX.len());
                if chunk[offset..offset + avail] != PREFIX[..avail] {
                    visible.push(PREFIX[0]);
                    offset += 1;
                    continue;
                }
                self.origin = before.get_or_insert_with(&mut sample).clone();
                self.matched = avail;
                offset += avail;
                continue;
            }
            let byte = chunk[offset];
            if self.matched < PREFIX.len() {
                if byte == PREFIX[self.matched] {
                    self.matched += 1;
                    offset += 1;
                } else {
                    visible.extend_from_slice(&PREFIX[..self.matched]);
                    self.reset();
                }
                continue;
            }
            if self.saw_escape && byte != b'\\' {
                self.reset();
                self.matched = 1;
                self.origin = before.get_or_insert_with(&mut sample).clone();
                continue;
            }
            offset += 1;
            if self.saw_escape || byte == b'\x07' {
                let term_len = 1 + usize::from(self.saw_escape);
                if !self.oversize
                    && PREFIX.len() + self.payload.len() + term_len <= MAX_SEQUENCE_BYTES
                {
                    if let Some(src) = self.origin.take() {
                        if after.get_or_insert_with(&mut sample).as_ref() == Some(&src) {
                            if self.payload == b"?" {
                                events.push(Osc7501Event::Query { candidate: src });
                            } else if let Some(status) = parse_root_state(&self.payload) {
                                events.push(Osc7501Event::Status {
                                    candidate: src,
                                    status,
                                });
                            }
                        }
                    }
                }
                self.reset();
            } else if byte == PREFIX[0] {
                self.saw_escape = true;
            } else if matches!(byte, 0x18 | 0x1a) {
                self.reset();
            } else if self.payload.len() < MAX_SEQUENCE_BYTES - PREFIX.len() - 1 {
                self.payload.push(byte);
            } else {
                self.oversize = true;
            }
        }
        (visible, events)
    }

    fn reset(&mut self) {
        self.matched = 0;
        self.payload.clear();
        self.origin = None;
        self.oversize = false;
        self.saw_escape = false;
    }
}

fn parse_root_state(payload: &[u8]) -> Option<Option<AgyWireTurnStatus>> {
    let mut value = None;
    for pair in payload.split(|b| *b == b':') {
        let Some(sep) = pair.iter().position(|b| *b == b'=') else {
            continue;
        };
        match pair[..sep].trim_ascii() {
            b"id" => return None,
            b"state" => value = Some(pair[sep + 1..].trim_ascii()),
            _ => {}
        }
    }
    Some(match value? {
        b"idle" => Some(AgyWireTurnStatus::Idle),
        b"working" => Some(AgyWireTurnStatus::Working),
        b"blocked" => Some(AgyWireTurnStatus::Waiting),
        b"done" => Some(AgyWireTurnStatus::Done),
        b"error" => Some(AgyWireTurnStatus::Error),
        b"clear" => None,
        _ => return None,
    })
}
