//! Clean-room prototype of the Simple Voice Chat UDP wire format.
//!
//! Written from the publicly documented protocol shape only; no code was
//! copied or decompiled from the original mod.
//!
//! Frame layout (client -> server):
//!   0xFF | player UUID (16 bytes, clear) | VarInt payload_len |
//!   IV (12 bytes) | AES-128-GCM ciphertext | GCM tag (16 bytes)
//! Frame layout (server -> client): same, without the UUID.
//! The plaintext is: packet type (u8) | body.
//! The 16-byte secret handed out over the `voicechat:secret` plugin
//! channel is the AES-128 key.

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM};

pub const MAGIC: u8 = 0xFF;
pub const IV_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const SECRET_LEN: usize = 16;
/// Opus payload cap documented for SVC mic packets.
pub const MAX_OPUS_PAYLOAD: usize = 1275;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    Mic = 1,
    PlayerSound = 2,
    GroupSound = 3,
    LocationSound = 4,
    Authenticate = 5,
    AuthenticateAck = 6,
    Ping = 7,
    KeepAlive = 8,
    ConnectionCheck = 9,
    ConnectionCheckAck = 10,
}

impl PacketType {
    pub fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::Mic,
            2 => Self::PlayerSound,
            3 => Self::GroupSound,
            4 => Self::LocationSound,
            5 => Self::Authenticate,
            6 => Self::AuthenticateAck,
            7 => Self::Ping,
            8 => Self::KeepAlive,
            9 => Self::ConnectionCheck,
            10 => Self::ConnectionCheckAck,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub kind: PacketType,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    BadMagic,
    Truncated,
    BadVarInt,
    LengthMismatch,
    UnknownType(u8),
    Crypto,
    BadSecretLen,
}

fn key(secret: &[u8]) -> Result<LessSafeKey, CodecError> {
    if secret.len() != SECRET_LEN {
        return Err(CodecError::BadSecretLen);
    }
    let unbound = UnboundKey::new(&AES_128_GCM, secret).map_err(|_| CodecError::Crypto)?;
    Ok(LessSafeKey::new(unbound))
}

/// Minecraft-style VarInt: 7 bits per byte, little-endian groups, MSB = continue.
pub fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7F) as u8;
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

pub fn read_varint(data: &[u8]) -> Result<(u32, usize), CodecError> {
    let mut value: u32 = 0;
    for i in 0..5 {
        let byte = *data.get(i).ok_or(CodecError::Truncated)?;
        value |= ((byte & 0x7F) as u32) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((value, i + 1));
        }
    }
    Err(CodecError::BadVarInt)
}

fn encrypt(secret: &[u8], iv: &[u8; IV_LEN], packet: &Packet) -> Result<Vec<u8>, CodecError> {
    let mut plain = Vec::with_capacity(1 + packet.body.len());
    plain.push(packet.kind as u8);
    plain.extend_from_slice(&packet.body);
    let nonce = Nonce::assume_unique_for_key(*iv);
    key(secret)?
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut plain)
        .map_err(|_| CodecError::Crypto)?;
    Ok(plain) // ciphertext || tag
}

fn decrypt(secret: &[u8], iv: &[u8; IV_LEN], cipher_and_tag: &[u8]) -> Result<Packet, CodecError> {
    if cipher_and_tag.len() < TAG_LEN + 1 {
        return Err(CodecError::Truncated);
    }
    let mut buf = cipher_and_tag.to_vec();
    let nonce = Nonce::assume_unique_for_key(*iv);
    let plain = key(secret)?
        .open_in_place(nonce, Aad::empty(), &mut buf)
        .map_err(|_| CodecError::Crypto)?;
    let kind = PacketType::from_byte(plain[0]).ok_or(CodecError::UnknownType(plain[0]))?;
    Ok(Packet {
        kind,
        body: plain[1..].to_vec(),
    })
}

/// Encode a client -> server datagram. `iv` must be unique per packet
/// (random 12 bytes in production; a parameter here so tests are exact).
pub fn encode_client(
    secret: &[u8],
    player_uuid: &[u8; 16],
    iv: &[u8; IV_LEN],
    packet: &Packet,
) -> Result<Vec<u8>, CodecError> {
    let sealed = encrypt(secret, iv, packet)?;
    let mut out = Vec::with_capacity(1 + 16 + 5 + IV_LEN + sealed.len());
    out.push(MAGIC);
    out.extend_from_slice(player_uuid);
    write_varint(&mut out, (IV_LEN + sealed.len()) as u32);
    out.extend_from_slice(iv);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Encode a server -> client datagram (no UUID).
pub fn encode_server(
    secret: &[u8],
    iv: &[u8; IV_LEN],
    packet: &Packet,
) -> Result<Vec<u8>, CodecError> {
    let sealed = encrypt(secret, iv, packet)?;
    let mut out = Vec::with_capacity(1 + 5 + IV_LEN + sealed.len());
    out.push(MAGIC);
    write_varint(&mut out, (IV_LEN + sealed.len()) as u32);
    out.extend_from_slice(iv);
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn split_payload<'a>(data: &'a [u8], header_len: usize) -> Result<(&'a [u8; IV_LEN], &'a [u8]), CodecError> {
    if data.first() != Some(&MAGIC) {
        return Err(CodecError::BadMagic);
    }
    let rest = data.get(header_len..).ok_or(CodecError::Truncated)?;
    let (len, used) = read_varint(rest)?;
    let payload = &rest[used..];
    if payload.len() != len as usize {
        return Err(CodecError::LengthMismatch);
    }
    if payload.len() < IV_LEN + TAG_LEN + 1 {
        return Err(CodecError::Truncated);
    }
    let (iv, sealed) = payload.split_at(IV_LEN);
    Ok((iv.try_into().unwrap(), sealed))
}

/// Decode a client -> server datagram, returning (player UUID, packet).
pub fn decode_client(secret: &[u8], data: &[u8]) -> Result<([u8; 16], Packet), CodecError> {
    if data.len() < 17 {
        return Err(CodecError::Truncated);
    }
    let uuid: [u8; 16] = data[1..17].try_into().unwrap();
    let (iv, sealed) = split_payload(data, 17)?;
    Ok((uuid, decrypt(secret, iv, sealed)?))
}

/// Decode a server -> client datagram.
pub fn decode_server(secret: &[u8], data: &[u8]) -> Result<Packet, CodecError> {
    let (iv, sealed) = split_payload(data, 1)?;
    decrypt(secret, iv, sealed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: [u8; 16] = [7u8; 16];
    const UUID: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    const IV: [u8; 12] = [42u8; 12];

    #[test]
    fn varint_roundtrip() {
        for v in [0u32, 1, 127, 128, 300, 16_383, 16_384, 2_097_151, u32::MAX] {
            let mut buf = Vec::new();
            write_varint(&mut buf, v);
            let (got, used) = read_varint(&buf).unwrap();
            assert_eq!(got, v);
            assert_eq!(used, buf.len());
        }
        assert_eq!(read_varint(&[0x80]), Err(CodecError::Truncated));
        assert_eq!(read_varint(&[0x80; 6]), Err(CodecError::BadVarInt));
    }

    #[test]
    fn client_roundtrip_all_types() {
        for kind in [
            PacketType::Mic,
            PacketType::Authenticate,
            PacketType::Ping,
            PacketType::KeepAlive,
            PacketType::ConnectionCheck,
        ] {
            let packet = Packet { kind, body: vec![9, 8, 7, 6] };
            let wire = encode_client(&SECRET, &UUID, &IV, &packet).unwrap();
            assert_eq!(wire[0], MAGIC);
            assert_eq!(&wire[1..17], &UUID);
            let (uuid, got) = decode_client(&SECRET, &wire).unwrap();
            assert_eq!(uuid, UUID);
            assert_eq!(got, packet);
        }
    }

    #[test]
    fn server_roundtrip_max_opus() {
        let packet = Packet {
            kind: PacketType::PlayerSound,
            body: vec![0xAB; MAX_OPUS_PAYLOAD],
        };
        let wire = encode_server(&SECRET, &IV, &packet).unwrap();
        assert_eq!(decode_server(&SECRET, &wire).unwrap(), packet);
    }

    #[test]
    fn tamper_and_wrong_secret_fail() {
        let packet = Packet { kind: PacketType::Mic, body: vec![1, 2, 3] };
        let mut wire = encode_client(&SECRET, &UUID, &IV, &packet).unwrap();
        let last = wire.len() - 1;
        wire[last] ^= 1;
        assert_eq!(decode_client(&SECRET, &wire), Err(CodecError::Crypto));
        let wire = encode_client(&SECRET, &UUID, &IV, &packet).unwrap();
        assert_eq!(decode_client(&[8u8; 16], &wire), Err(CodecError::Crypto));
    }

    #[test]
    fn framing_errors() {
        assert_eq!(decode_server(&SECRET, &[0x00, 1, 2]), Err(CodecError::BadMagic));
        let packet = Packet { kind: PacketType::Ping, body: vec![] };
        let mut wire = encode_server(&SECRET, &IV, &packet).unwrap();
        wire.pop();
        assert_eq!(decode_server(&SECRET, &wire), Err(CodecError::LengthMismatch));
        assert_eq!(
            encode_server(&[1u8; 8], &IV, &packet),
            Err(CodecError::BadSecretLen)
        );
    }
}
