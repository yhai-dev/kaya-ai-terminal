pub mod agent_sink;
pub mod device;
pub mod event_sink;
pub mod inbound;
pub mod peer_access;
pub mod peer_agent_access;
pub mod peer_diag;
pub mod peer_event_stream;
pub mod peer_protocol;
pub mod peer_registry;
pub mod peer_sender;
pub mod protocol;
pub mod registry;
pub mod relay_client;
pub mod transport;

#[cfg(any(test, feature = "test-helpers"))]
pub mod mock_relay;

/// 远端设备名与文本共用的不可见双向、零宽格式字符集合。
pub(crate) fn is_bidi_or_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}
