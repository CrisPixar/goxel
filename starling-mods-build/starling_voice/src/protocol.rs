//! Simple Voice Chat control-channel and packet-body formats.
//!
//! Clean-room, from publicly documented protocol descriptions (voicechat 2.6,
//! compatibility version 20). All multi-byte numbers are big-endian
//! (Minecraft FriendlyByteBuf style); strings are VarInt-length UTF-8;
//! byte arrays are VarInt-length prefixed.

use crate::wire::{read_varint, write_varint};

pub const COMPATIBILITY_VERSION: i32 = 20;
pub const CHANNEL_REQUEST_SECRET: &str = "voicechat:request_secret";
pub const CHANNEL_SECRET: &str = "voicechat:secret";
/// Other channels the server may send on; declared so the client announces
/// them like the original mod does. Bodies are not interpreted yet.
pub const CHANNELS_ANNOUNCE: [&str; 7] = [
    "voicechat:player_states",
    "voicechat:player_state",
    "voicechat:update_state",
    "voicechat:joined_group",
    "voicechat:create_group",
    "voicechat:set_group",
    "voicechat:leave_group",
];

/// Body of `voicechat:request_secret`: one big-endian i32.
pub fn request_secret_body() -> Vec<u8> {
    COMPATIBILITY_VERSION.to_be_bytes().to_vec()
}

#[derive(Clone, Debug, PartialEq)]
pub struct SecretInfo {
    pub secret: [u8; 16],
    pub port: i32,
    pub player_uuid: [u8; 16],
    /// 0 = VOIP, 1 = AUDIO, 2 = RESTRICTED_LOWDELAY (server codec enum order).
    pub codec: u8,
    pub mtu: i32,
    pub distance: f64,
    pub keep_alive_ms: i32,
    pub groups_enabled: bool,
    pub voice_host: String,
    pub allow_recording: bool,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let slice = self.data.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn bool(&mut self) -> Option<bool> {
        Some(self.u8()? != 0)
    }
    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    fn uuid(&mut self) -> Option<[u8; 16]> {
        self.take(16)?.try_into().ok()
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let (len, used) = read_varint(&self.data[self.pos..]).ok()?;
        self.pos += used;
        self.take(len as usize)
    }
    fn utf(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

/// Parse the `voicechat:secret` plugin message body.
pub fn parse_secret(data: &[u8]) -> Option<SecretInfo> {
    let mut r = Reader { data, pos: 0 };
    let secret = r.uuid()?;
    let port = r.i32()?;
    let player_uuid = r.uuid()?;
    let codec = r.u8()?;
    let mtu = r.i32()?;
    let distance = r.f64()?;
    let keep_alive_ms = r.i32()?;
    let groups_enabled = r.bool()?;
    let voice_host = r.utf()?;
    // allow_recording was added later; tolerate its absence.
    let allow_recording = if r.remaining() > 0 { r.bool()? } else { false };
    Some(SecretInfo {
        secret,
        port,
        player_uuid,
        codec,
        mtu,
        distance,
        keep_alive_ms,
        groups_enabled,
        voice_host,
        allow_recording,
    })
}

/// Authenticate body: player UUID + the 16 secret bytes again.
pub fn authenticate_body(player_uuid: &[u8; 16], secret: &[u8; 16]) -> Vec<u8> {
    let mut body = Vec::with_capacity(32);
    body.extend_from_slice(player_uuid);
    body.extend_from_slice(secret);
    body
}

/// Mic body: VarInt opus len + opus + i64 sequence + bool whispering.
pub fn mic_body(opus: &[u8], sequence: i64, whispering: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(opus.len() + 16);
    write_varint(&mut body, opus.len() as u32);
    body.extend_from_slice(opus);
    body.extend_from_slice(&sequence.to_be_bytes());
    body.push(whispering as u8);
    body
}

#[derive(Clone, Debug, PartialEq)]
pub struct SoundPacket {
    pub channel: [u8; 16],
    pub sender: [u8; 16],
    /// Present on LocationSound only.
    pub location: Option<[f64; 3]>,
    pub opus: Vec<u8>,
    pub sequence: i64,
    pub whispering: bool,
    /// Hearing distance the server assigned (PlayerSound); 0 if absent.
    pub distance: f32,
}

/// Parse a PlayerSound / GroupSound / LocationSound body.
/// Layout: channel UUID, sender UUID, [x,y,z f64 for location],
/// VarInt opus len + opus, i64 sequence, bool whispering, [f32 distance].
/// Trailing fields are read defensively: older/newer servers may omit them.
pub fn parse_sound(data: &[u8], with_location: bool) -> Option<SoundPacket> {
    let mut r = Reader { data, pos: 0 };
    let channel = r.uuid()?;
    let sender = r.uuid()?;
    let location = if with_location {
        Some([r.f64()?, r.f64()?, r.f64()?])
    } else {
        None
    };
    let opus = r.bytes()?.to_vec();
    let sequence = if r.remaining() >= 8 { r.i64()? } else { 0 };
    let whispering = if r.remaining() >= 1 { r.bool()? } else { false };
    let distance = if r.remaining() >= 4 { r.f32()? } else { 0.0 };
    Some(SoundPacket {
        channel,
        sender,
        location,
        opus,
        sequence,
        whispering,
        distance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret_fixture() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&[9u8; 16]); // secret
        b.extend_from_slice(&24454i32.to_be_bytes());
        b.extend_from_slice(&[1u8; 16]); // player uuid
        b.push(0); // codec VOIP
        b.extend_from_slice(&1275i32.to_be_bytes());
        b.extend_from_slice(&48.0f64.to_be_bytes());
        b.extend_from_slice(&1000i32.to_be_bytes());
        b.push(1); // groups
        write_varint(&mut b, 0); // voice_host ""
        b.push(0); // allow_recording
        b
    }

    #[test]
    fn secret_roundtrip_fields() {
        let info = parse_secret(&secret_fixture()).unwrap();
        assert_eq!(info.secret, [9u8; 16]);
        assert_eq!(info.port, 24454);
        assert_eq!(info.player_uuid, [1u8; 16]);
        assert_eq!(info.codec, 0);
        assert_eq!(info.mtu, 1275);
        assert_eq!(info.distance, 48.0);
        assert_eq!(info.keep_alive_ms, 1000);
        assert!(info.groups_enabled);
        assert_eq!(info.voice_host, "");
        assert!(!info.allow_recording);
    }

    #[test]
    fn secret_with_voice_host_and_no_recording_byte() {
        let mut b = secret_fixture();
        b.truncate(b.len() - 2); // drop empty utf + recording
        write_varint(&mut b, 11);
        b.extend_from_slice(b"example.org");
        let info = parse_secret(&b).unwrap();
        assert_eq!(info.voice_host, "example.org");
        assert!(!info.allow_recording);
    }

    #[test]
    fn request_secret_is_compat_20() {
        assert_eq!(request_secret_body(), vec![0, 0, 0, 20]);
    }

    #[test]
    fn mic_and_sound_bodies() {
        let mic = mic_body(&[1, 2, 3], 42, true);
        assert_eq!(mic[0], 3);
        assert_eq!(&mic[1..4], &[1, 2, 3]);
        assert_eq!(i64::from_be_bytes(mic[4..12].try_into().unwrap()), 42);
        assert_eq!(mic[12], 1);

        let mut snd = Vec::new();
        snd.extend_from_slice(&[2u8; 16]);
        snd.extend_from_slice(&[3u8; 16]);
        write_varint(&mut snd, 2);
        snd.extend_from_slice(&[7, 8]);
        snd.extend_from_slice(&5i64.to_be_bytes());
        snd.push(0);
        snd.extend_from_slice(&48.0f32.to_be_bytes());
        let parsed = parse_sound(&snd, false).unwrap();
        assert_eq!(parsed.sender, [3u8; 16]);
        assert_eq!(parsed.opus, vec![7, 8]);
        assert_eq!(parsed.sequence, 5);
        assert_eq!(parsed.distance, 48.0);
    }

    #[test]
    fn truncated_secret_is_none() {
        assert!(parse_secret(&[0u8; 10]).is_none());
        assert!(parse_sound(&[0u8; 10], false).is_none());
    }
}
