use serde::{Deserialize, Deserializer, Serialize};

pub const PTY_HOST_PROTOCOL_VERSION: u32 = 1;
pub const MIN_SUPPORTED_PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

fn default_schema_v1() -> u32 {
    1
}

fn is_valid_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

macro_rules! validated_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn parse(raw: &str) -> Result<Self, HostErrorCode> {
                if is_valid_id(raw) {
                    Ok(Self(raw.to_owned()))
                } else {
                    Err(HostErrorCode::InvalidId)
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(d)?;
                Self::parse(&raw).map_err(|_| serde::de::Error::custom("invalid identifier"))
            }
        }
    };
}

validated_id!(PaneId);
validated_id!(HostId);
validated_id!(HostSessionId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostErrorCode {
    Busy,
    HostStarting,
    Timeout,
    IoTransient,
    AuthFailed,
    ProtocolUnsupported,
    InvalidId,
    PathTooLong,
    AlreadyExists,
    NotFound,
    SessionClosed,
    InvalidFrame,
    IoFatal,
    Internal,
    #[serde(other)]
    Unknown,
}

impl HostErrorCode {
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Busy | Self::HostStarting | Self::Timeout | Self::IoTransient
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRole {
    Primary,
    Draining,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbackOffset {
    pub monotonic_written: u64,
    pub file_start_offset: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbackFenceInfo {
    pub reader_busy_seq: u64,
    pub enqueued_bytes: u64,
    pub flushed_bytes: u64,
    pub offset: ScrollbackOffset,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbackRangeChunk {
    pub data: Vec<u8>,
    pub offset: ScrollbackOffset,
    #[serde(default)]
    pub truncated_before_baseline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub pane_id: PaneId,
    pub host_session_id: HostSessionId,
    #[serde(default)]
    pub shell_pid: Option<u32>,
    pub alive: bool,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub has_alt_screen: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    pub host_id: HostId,
    pub protocol_version: u32,
    #[serde(default)]
    pub binary_version: String,
    #[serde(default)]
    pub binary_sha256: String,
    pub pid: u32,
    pub started_at: u64,
    pub socket_path: String,
    #[serde(default)]
    pub token_file: String,
    pub role: HostRole,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryManifest {
    #[serde(default = "default_schema_v1")]
    pub schema_version: u32,
    #[serde(default)]
    pub hosts: Vec<HostRecord>,
}

impl Default for RegistryManifest {
    fn default() -> Self {
        Self {
            schema_version: 1,
            hosts: Vec::new(),
        }
    }
}
