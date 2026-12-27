//! e4mc "quiclime" control protocol, clean-room from the public MIT sources
//! (vgskye/e4mc-minecraft-architectury client, ookkoouu/ql relay).
//!
//! Wire format on the control stream: Minecraft-style varint length prefix,
//! then a UTF-8 JSON object with a `"kind"` tag. Guest connections arrive as
//! separate bidirectional QUIC streams carrying raw Minecraft bytes.

/// ALPN token the relay expects.
pub const ALPN: &[u8] = b"quiclime";
/// Default broker that picks the nearest relay.
pub const BROKER_URL: &str = "https://broker.e4mc.link/getBestRelay";
/// Fallback relay when the broker is unreachable (the Java mod's default).
pub const FALLBACK_RELAY_HOST: &str = "test.e4mc.link";
pub const FALLBACK_RELAY_PORT: u16 = 25575;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    DomainAssignmentComplete { domain: String },
    RequestMessageBroadcast { message: String },
    HasCapabilities { caps: Vec<String> },
    UnknownMessage,
    Other(String),
}

pub fn encode_varint(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// Decode a varint from the front of `buf`; returns (value, bytes used).
pub fn decode_varint(buf: &[u8]) -> Option<(u32, usize)> {
    let mut value: u32 = 0;
    for (i, &byte) in buf.iter().enumerate().take(5) {
        value |= ((byte & 0x7f) as u32) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// Frame one JSON control message: varint length + JSON bytes.
pub fn frame(json: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len() + 5);
    encode_varint(json.len() as u32, &mut out);
    out.extend_from_slice(json.as_bytes());
    out
}

pub fn probe_capabilities() -> Vec<u8> {
    frame(r#"{"kind":"probe_capabilities"}"#)
}

pub fn request_domain_assignment() -> Vec<u8> {
    frame(r#"{"kind":"request_domain_assignment"}"#)
}

/// Extract a JSON string field without a JSON dependency. The relay's
/// messages are flat objects; this handles escapes conservatively.
fn json_string(json: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let start = json.find(&needle)? + needle.len();
    let rest = json[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

fn json_string_array(json: &str, field: &str) -> Vec<String> {
    let needle = format!("\"{field}\"");
    let Some(start) = json.find(&needle) else {
        return Vec::new();
    };
    let rest = &json[start + needle.len()..];
    let Some(open) = rest.find('[') else {
        return Vec::new();
    };
    let Some(close) = rest[open..].find(']') else {
        return Vec::new();
    };
    let inner = &rest[open + 1..open + close];
    inner
        .split(',')
        .filter_map(|part| {
            let part = part.trim().strip_prefix('"')?.strip_suffix('"')?;
            Some(part.to_string())
        })
        .collect()
}

pub fn parse_control_message(json: &str) -> ControlMessage {
    match json_string(json, "kind").as_deref() {
        Some("domain_assignment_complete") => ControlMessage::DomainAssignmentComplete {
            domain: json_string(json, "domain").unwrap_or_default(),
        },
        Some("request_message_broadcast") => ControlMessage::RequestMessageBroadcast {
            message: json_string(json, "message").unwrap_or_default(),
        },
        Some("has_capabilities") => ControlMessage::HasCapabilities {
            caps: json_string_array(json, "caps"),
        },
        Some("unknown_message") => ControlMessage::UnknownMessage,
        _ => ControlMessage::Other(json.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayInfo {
    pub id: String,
    pub host: String,
    pub port: u16,
}

/// Parse the broker's `{"id":..,"host":..,"port":..}` response.
pub fn parse_broker_response(json: &str) -> Option<RelayInfo> {
    let host = json_string(json, "host")?;
    let port_at = json.find("\"port\"")? + 6;
    let rest = json[port_at..].trim_start().strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some(RelayInfo {
        id: json_string(json, "id").unwrap_or_default(),
        host,
        port: digits.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for value in [0u32, 1, 127, 128, 255, 16_384, u32::MAX] {
            let mut buf = Vec::new();
            encode_varint(value, &mut buf);
            assert_eq!(decode_varint(&buf), Some((value, buf.len())));
        }
        assert_eq!(decode_varint(&[0x80]), None);
    }

    #[test]
    fn request_frames_match_relay_expectation() {
        // The relay reads a length then that many JSON bytes.
        let framed = request_domain_assignment();
        let (len, used) = decode_varint(&framed).unwrap();
        assert_eq!(len as usize, framed.len() - used);
        assert_eq!(
            &framed[used..],
            br#"{"kind":"request_domain_assignment"}"#
        );
        let framed = probe_capabilities();
        assert!(framed.ends_with(br#"{"kind":"probe_capabilities"}"#));
    }

    #[test]
    fn parse_domain_assignment() {
        let msg = parse_control_message(
            r#"{"kind":"domain_assignment_complete","domain":"amber-fox.eu.e4mc.link"}"#,
        );
        assert_eq!(
            msg,
            ControlMessage::DomainAssignmentComplete {
                domain: "amber-fox.eu.e4mc.link".into()
            }
        );
    }

    #[test]
    fn parse_other_messages() {
        assert_eq!(
            parse_control_message(r#"{"kind":"unknown_message"}"#),
            ControlMessage::UnknownMessage
        );
        assert_eq!(
            parse_control_message(
                r#"{"kind":"has_capabilities","caps":["dialtone_sidecar","x"]}"#
            ),
            ControlMessage::HasCapabilities {
                caps: vec!["dialtone_sidecar".into(), "x".into()]
            }
        );
        assert!(matches!(
            parse_control_message(r#"{"kind":"ticket_registered"}"#),
            ControlMessage::Other(_)
        ));
    }

    #[test]
    fn parse_broker() {
        let relay = parse_broker_response(r#"{"id":"na","host":"na.e4mc.link","port":25575}"#)
            .unwrap();
        assert_eq!(relay.host, "na.e4mc.link");
        assert_eq!(relay.port, 25575);
        assert_eq!(parse_broker_response("{}"), None);
    }
}
