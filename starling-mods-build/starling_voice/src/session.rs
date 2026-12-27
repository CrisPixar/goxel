//! UDP voice session: handshake, keep-alive, receive/decode, mic transmit.
//! Runs on its own thread; the game thread only touches `Shared`.

use crate::protocol::{authenticate_body, mic_body, parse_sound, SecretInfo};
use crate::wire::{decode_server, encode_client, Packet, PacketType};
use std::collections::{HashMap, VecDeque};
use std::net::{ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Idle,
    WaitingSecret,
    Connecting,
    Connected,
    Failed(String),
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Status::Idle => "voice: off".into(),
            Status::WaitingSecret => "voice: waiting for server".into(),
            Status::Connecting => "voice: connecting".into(),
            Status::Connected => "voice: connected".into(),
            Status::Failed(e) => format!("voice: {e}"),
        }
    }
}

/// Decoded PCM waiting for the mixer, per speaker.
pub struct SpeakerBuffer {
    pub queue: Mutex<VecDeque<i16>>,
    /// Hearing distance from the last packet (blocks); 0 = flat/group.
    pub range: Mutex<f32>,
    pub location: Mutex<Option<[f64; 3]>>,
    pub last_heard: Mutex<Instant>,
}

impl SpeakerBuffer {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            range: Mutex::new(0.0),
            location: Mutex::new(None),
            last_heard: Mutex::new(Instant::now()),
        }
    }
    fn push(&self, pcm: &[i16]) {
        let mut q = self.queue.lock().unwrap();
        // Cap at ~1 s; drop oldest so latency cannot grow without bound.
        while q.len() + pcm.len() > SAMPLE_RATE as usize {
            q.pop_front();
        }
        q.extend(pcm.iter().copied());
        *self.last_heard.lock().unwrap() = Instant::now();
    }
}

pub struct Shared {
    pub status: Mutex<Status>,
    pub speakers: Mutex<HashMap<[u8; 16], Arc<SpeakerBuffer>>>,
    /// Master transmit switch (V toggles).
    pub mic_enabled: AtomicBool,
    /// True while voice activation is sending.
    pub talking: AtomicBool,
    pub stop: AtomicBool,
    /// Mic PCM frames from the game thread, consumed by the session thread.
    pub mic_queue: Mutex<VecDeque<[i16; FRAME_SAMPLES]>>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(Status::Idle),
            speakers: Mutex::new(HashMap::new()),
            mic_enabled: AtomicBool::new(true),
            talking: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            mic_queue: Mutex::new(VecDeque::new()),
        })
    }
    pub fn set_status(&self, s: Status) {
        *self.status.lock().unwrap() = s;
    }
    pub fn speaker(&self, uuid: [u8; 16]) -> Arc<SpeakerBuffer> {
        self.speakers
            .lock()
            .unwrap()
            .entry(uuid)
            .or_insert_with(|| Arc::new(SpeakerBuffer::new()))
            .clone()
    }
}

/// Strip ":port" (and brackets) from a Minecraft server address.
fn host_only(address: &str) -> String {
    let a = address.trim();
    if let Some(rest) = a.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return rest[..end].to_string();
        }
    }
    match a.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => {
            host.to_string()
        }
        _ => a.to_string(),
    }
}

/// voice_host may be "", "host", or "host:port".
fn resolve_target(info: &SecretInfo, server_address: &str) -> Option<std::net::SocketAddr> {
    let (host, port) = if info.voice_host.is_empty() {
        (host_only(server_address), info.port)
    } else if let Some((h, p)) = info.voice_host.rsplit_once(':') {
        match p.parse::<i32>() {
            Ok(p) if p > 0 => (h.to_string(), p),
            _ => (info.voice_host.clone(), info.port),
        }
    } else {
        (info.voice_host.clone(), info.port)
    };
    let port = if port > 0 { port as u16 } else { 24454 };
    (host.as_str(), port)
        .to_socket_addrs()
        .ok()?
        .next()
}

fn random_iv(counter: u64) -> [u8; 12] {
    // IV must be unique per packet under one secret; a counter mixed with
    // the process start time is unique within the session. (Not secret.)
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut iv = [0u8; 12];
    iv[..8].copy_from_slice(&(nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_be_bytes());
    iv[8..].copy_from_slice(&(counter as u32).to_be_bytes());
    iv
}

struct Sender {
    socket: Arc<UdpSocket>,
    secret: [u8; 16],
    uuid: [u8; 16],
    counter: u64,
}

impl Sender {
    fn send(&mut self, kind: PacketType, body: Vec<u8>) {
        self.counter += 1;
        let packet = Packet { kind, body };
        if let Ok(wire) = encode_client(&self.secret, &self.uuid, &random_iv(self.counter), &packet)
        {
            let _ = self.socket.send(&wire);
        }
    }
}

/// Start the session thread. Any previous session must be stopped first
/// (shared.stop) by the caller.
pub fn start(shared: Arc<Shared>, info: SecretInfo, server_address: String) {
    shared.stop.store(false, Ordering::SeqCst);
    shared.set_status(Status::Connecting);
    std::thread::Builder::new()
        .name("starling-voice-udp".into())
        .spawn(move || run(shared, info, server_address))
        .ok();
}

fn run(shared: Arc<Shared>, info: SecretInfo, server_address: String) {
    let Some(target) = resolve_target(&info, &server_address) else {
        shared.set_status(Status::Failed("cannot resolve voice host".into()));
        return;
    };
    let socket = match UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        s.connect(target)?;
        s.set_read_timeout(Some(Duration::from_millis(50)))?;
        Ok(s)
    }) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            shared.set_status(Status::Failed(format!("udp: {e}")));
            return;
        }
    };
    log::info!("[starling_voice] voice UDP target {target}");
    let mut sender = Sender {
        socket: socket.clone(),
        secret: info.secret,
        uuid: info.player_uuid,
        counter: 0,
    };

    let mut authenticated = false;
    let mut connected = false;
    let mut last_handshake = Instant::now() - Duration::from_secs(1);
    let started = Instant::now();
    let mut last_rx = Instant::now();
    let mut decoders: HashMap<[u8; 16], rusty_opus::OpusDecoder> = HashMap::new();
    let mut last_seq: HashMap<[u8; 16], i64> = HashMap::new();
    let mut encoder: Option<rusty_opus::OpusEncoder> = None;
    let mut mic_sequence: i64 = 0;
    let mut buf = [0u8; 4096];

    while !shared.stop.load(Ordering::SeqCst) {
        // Handshake retries until connected (UDP may drop the first tries).
        if !connected && last_handshake.elapsed() >= Duration::from_millis(250) {
            last_handshake = Instant::now();
            if authenticated {
                sender.send(PacketType::ConnectionCheck, Vec::new());
            } else {
                sender.send(
                    PacketType::Authenticate,
                    authenticate_body(&info.player_uuid, &info.secret),
                );
            }
            if started.elapsed() > Duration::from_secs(15) {
                shared.set_status(Status::Failed(
                    "no answer on voice UDP port (closed on server?)".into(),
                ));
                return;
            }
        }

        match socket.recv(&mut buf) {
            Ok(n) => {
                let Ok(packet) = decode_server(&info.secret, &buf[..n]) else {
                    continue;
                };
                last_rx = Instant::now();
                match packet.kind {
                    PacketType::AuthenticateAck => authenticated = true,
                    PacketType::ConnectionCheckAck => {
                        if !connected {
                            connected = true;
                            shared.set_status(Status::Connected);
                            log::info!("[starling_voice] voice connected");
                        }
                    }
                    PacketType::KeepAlive => sender.send(PacketType::KeepAlive, Vec::new()),
                    PacketType::Ping => sender.send(PacketType::Ping, packet.body),
                    PacketType::PlayerSound
                    | PacketType::GroupSound
                    | PacketType::LocationSound => {
                        let with_loc = packet.kind == PacketType::LocationSound;
                        let Some(sound) = parse_sound(&packet.body, with_loc) else {
                            continue;
                        };
                        let decoder = decoders.entry(sound.sender).or_insert_with(|| {
                            rusty_opus::OpusDecoder::new(SAMPLE_RATE as i32, 1)
                                .expect("opus decoder")
                        });
                        // Packet-loss concealment for small sequence gaps.
                        if let Some(prev) = last_seq.get(&sound.sender) {
                            let gap = sound.sequence - prev - 1;
                            if (1..=3).contains(&gap) {
                                let mut plc = vec![0f32; FRAME_SAMPLES];
                                for _ in 0..gap {
                                    if decoder.decode(&[], FRAME_SAMPLES, &mut plc).is_ok() {
                                        push_pcm(&shared, sound.sender, &plc);
                                    }
                                }
                            }
                        }
                        last_seq.insert(sound.sender, sound.sequence);
                        let mut pcm = vec![0f32; FRAME_SAMPLES];
                        if decoder
                            .decode(&sound.opus, FRAME_SAMPLES, &mut pcm)
                            .is_ok()
                        {
                            let speaker = shared.speaker(sound.sender);
                            if sound.distance > 0.0 {
                                *speaker.range.lock().unwrap() = sound.distance;
                            }
                            *speaker.location.lock().unwrap() = sound.location;
                            push_pcm(&shared, sound.sender, &pcm);
                        }
                    }
                    _ => {}
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        if connected && last_rx.elapsed() > Duration::from_secs(15) {
            shared.set_status(Status::Failed("voice connection lost".into()));
            return;
        }

        // Transmit queued mic frames.
        if connected {
            let frames: Vec<[i16; FRAME_SAMPLES]> = {
                let mut q = shared.mic_queue.lock().unwrap();
                q.drain(..).collect()
            };
            if !frames.is_empty() {
                let enc = encoder.get_or_insert_with(|| {
                    let mut e = rusty_opus::OpusEncoder::new(
                        SAMPLE_RATE as i32,
                        1,
                        match info.codec {
                            1 => rusty_opus::Application::Audio,
                            2 => rusty_opus::Application::RestrictedLowDelay,
                            _ => rusty_opus::Application::Voip,
                        },
                    )
                    .expect("opus encoder");
                    e.bitrate_bps = 32_000;
                    e
                });
                for frame in frames {
                    let pcm: Vec<f32> = frame.iter().map(|s| *s as f32 / 32768.0).collect();
                    let mut out = [0u8; 1275];
                    if let Ok(len) = enc.encode(&pcm, FRAME_SAMPLES, &mut out) {
                        if len > 0 {
                            sender.send(
                                PacketType::Mic,
                                mic_body(&out[..len], mic_sequence, false),
                            );
                            mic_sequence += 1;
                        }
                    }
                }
            }
        }
    }
    shared.set_status(Status::Idle);
}

fn push_pcm(shared: &Shared, sender: [u8; 16], pcm_f32: &[f32]) {
    let pcm: Vec<i16> = pcm_f32
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
        .collect();
    shared.speaker(sender).push(&pcm);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_only_strips_port() {
        assert_eq!(host_only("play.example.org:25565"), "play.example.org");
        assert_eq!(host_only("play.example.org"), "play.example.org");
        assert_eq!(host_only("[::1]:25565"), "::1");
    }

    #[test]
    fn iv_unique_per_counter() {
        assert_ne!(random_iv(1), random_iv(2));
    }
}
