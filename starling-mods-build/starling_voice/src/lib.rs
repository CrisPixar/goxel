//! Starling Voice: clean-room Simple Voice Chat compatible client.
//!
//! Flow: on join, request the secret over `voicechat:request_secret`;
//! on `voicechat:secret`, start the UDP session (see session.rs).
//! Incoming voice is decoded per speaker into buffers and played through
//! mod audio streams placed at the speaker's entity (proximity) or flat
//! (group). The microphone is captured at 48 kHz mono, voice-activated,
//! Opus-encoded and sent as Mic packets. V toggles transmit.

mod protocol;
mod session;
mod wire;

use mod_api::{
    AudioStream, AudioStreamRef, ClientHost, ClientPacketEvent, ClientTickPostEvent,
    GuiLayerPlacement, Hooks, InputKeyEvent, KeyAction, MicRef, MicSpec, PayloadBytes, PayloadId,
    RegisterGuiLayersEvent, RegistrationContext, Registrar, SoundSource, StreamPlacement,
    StreamSpec,
};
use protocol::SecretInfo;
use session::{Shared, SpeakerBuffer, Status, FRAME_SAMPLES, SAMPLE_RATE};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn shared() -> Arc<Shared> {
    static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
    SHARED.get_or_init(Shared::new).clone()
}

#[derive(Default)]
struct Mod {
    /// Set on login; cleared on logout. Drives the secret request retry.
    joined_at: Mutex<Option<Instant>>,
    secret_requested_at: Mutex<Option<Instant>>,
    session_started: Mutex<bool>,
    mic: Mutex<Option<MicRef>>,
    mic_failed: Mutex<bool>,
    mic_accum: Mutex<Vec<i16>>,
    /// Voice-activation hangover deadline.
    talk_until: Mutex<Option<Instant>>,
    streams: Mutex<HashMap<[u8; 16], AudioStreamRef>>,
}

struct SpeakerStream(Arc<SpeakerBuffer>);

impl AudioStream for SpeakerStream {
    fn read(&mut self, pcm: &mut [i16]) -> usize {
        let mut queue = self.0.queue.lock().unwrap();
        let n = queue.len().min(pcm.len());
        for slot in pcm.iter_mut().take(n) {
            *slot = queue.pop_front().unwrap_or(0);
        }
        // Never signal EOF while the session lives: silence when empty.
        if n == 0 {
            pcm.len().min(FRAME_SAMPLES)
        } else {
            n
        }
    }
}

fn uuid_bytes(uuid: u128) -> [u8; 16] {
    uuid.to_be_bytes()
}

impl Mod {
    fn request_secret(&self, host: &mut dyn ClientHost) {
        let id = PayloadId(protocol::CHANNEL_REQUEST_SECRET.into());
        match host.send_payload_to_server(&id, PayloadBytes(protocol::request_secret_body())) {
            Ok(_) => {
                *self.secret_requested_at.lock().unwrap() = Some(Instant::now());
                shared().set_status(Status::WaitingSecret);
                log::info!("[starling_voice] requested voice secret");
            }
            Err(e) => log::warn!("[starling_voice] secret request refused: {e:?}"),
        }
    }

    fn on_secret(&self, host: &mut dyn ClientHost, info: SecretInfo) {
        if *self.session_started.lock().unwrap() {
            return;
        }
        let address = host
            .client_session()
            .client_server()
            .and_then(|s| s.address.map(|a| a.to_string()))
            .unwrap_or_default();
        log::info!(
            "[starling_voice] secret received: port {} distance {} codec {}",
            info.port,
            info.distance,
            info.codec
        );
        *self.session_started.lock().unwrap() = true;
        session::start(shared(), info, address);
    }

    fn stop_session(&self) {
        shared().stop.store(true, Ordering::SeqCst);
        *self.session_started.lock().unwrap() = false;
        *self.joined_at.lock().unwrap() = None;
        *self.secret_requested_at.lock().unwrap() = None;
        self.streams.lock().unwrap().clear();
        if let Some(mic) = self.mic.lock().unwrap().take() {
            mic.close();
        }
        shared().speakers.lock().unwrap().clear();
        shared().set_status(Status::Idle);
    }

    /// Open streams for speakers that have audio but no stream yet, and
    /// drop streams of speakers silent for a while.
    fn sync_streams(&self, host: &mut dyn ClientHost) {
        let speakers: Vec<([u8; 16], Arc<SpeakerBuffer>)> = shared()
            .speakers
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        let mut streams = self.streams.lock().unwrap();
        for (uuid, buffer) in &speakers {
            let silent_for = buffer.last_heard.lock().unwrap().elapsed();
            if silent_for > Duration::from_secs(10) {
                streams.remove(uuid);
                continue;
            }
            if streams.contains_key(uuid) {
                continue;
            }
            let range = *buffer.range.lock().unwrap();
            let location = *buffer.location.lock().unwrap();
            let placement = if let Some(at) = location {
                StreamPlacement::At(at)
            } else if range > 0.0 {
                match host.player(u128::from_be_bytes(*uuid)) {
                    Some(player) => StreamPlacement::Entity(player.entity()),
                    None => StreamPlacement::Flat,
                }
            } else {
                StreamPlacement::Flat
            };
            let spec = StreamSpec::new(SoundSource::Voice, 1, SAMPLE_RATE)
                .with_placement(placement)
                .with_range(if range > 0.0 { range } else { 48.0 });
            match host.open_audio_stream(&spec, Box::new(SpeakerStream(buffer.clone()))) {
                Ok(stream) => {
                    streams.insert(*uuid, stream);
                }
                Err(e) => log::warn!("[starling_voice] audio stream refused: {e:?}"),
            }
        }
    }

    /// Capture mic PCM, voice-activate, queue 20 ms frames for transmit.
    fn pump_mic(&self, host: &mut dyn ClientHost) {
        if !matches!(*shared().status.lock().unwrap(), Status::Connected) {
            return;
        }
        if !shared().mic_enabled.load(Ordering::SeqCst) {
            shared().talking.store(false, Ordering::SeqCst);
            return;
        }
        let mut mic_slot = self.mic.lock().unwrap();
        if mic_slot.is_none() && !*self.mic_failed.lock().unwrap() {
            match host.open_microphone(&MicSpec::new(1, SAMPLE_RATE)) {
                Ok(mic) => {
                    log::info!("[starling_voice] microphone open");
                    *mic_slot = Some(mic);
                }
                Err(e) => {
                    log::warn!("[starling_voice] microphone refused: {e:?}");
                    *self.mic_failed.lock().unwrap() = true;
                    shared().set_status(Status::Failed(format!("microphone: {e:?}")));
                }
            }
        }
        let Some(mic) = mic_slot.as_ref() else { return };
        if !mic.is_open() {
            *mic_slot = None;
            *self.mic_failed.lock().unwrap() = true;
            return;
        }
        let mut chunk = [0i16; 4096];
        let frames = mic.read(&mut chunk) as usize;
        if frames == 0 {
            return;
        }
        let mut accum = self.mic_accum.lock().unwrap();
        accum.extend_from_slice(&chunk[..frames]);
        while accum.len() >= FRAME_SAMPLES {
            let frame: Vec<i16> = accum.drain(..FRAME_SAMPLES).collect();
            // Voice activation: RMS threshold with 300 ms hangover.
            let rms = (frame.iter().map(|s| (*s as f64).powi(2)).sum::<f64>()
                / FRAME_SAMPLES as f64)
                .sqrt();
            let now = Instant::now();
            if rms > 350.0 {
                *self.talk_until.lock().unwrap() = Some(now + Duration::from_millis(300));
            }
            let talking = self
                .talk_until
                .lock()
                .unwrap()
                .map(|until| now < until)
                .unwrap_or(false);
            shared().talking.store(talking, Ordering::SeqCst);
            if talking {
                let shared = shared();
                let mut queue = shared.mic_queue.lock().unwrap();
                if queue.len() < 25 {
                    queue.push_back(frame.try_into().unwrap());
                }
            }
        }
    }
}

#[mod_api::sunrise_mod]
impl Hooks for Mod {
    fn register(&self, registrar: &mut dyn Registrar, _: &RegistrationContext) {
        let mut payloads = registrar.payload_handlers();
        let mut view = payloads.registrar("1");
        // Raw channels, announced to the server like the original mod.
        // Incoming secret arrives via client_packet; play_raw's handler is
        // the server side, so None here.
        view.play_raw(PayloadId(protocol::CHANNEL_REQUEST_SECRET.into()), None);
        view.play_raw(PayloadId(protocol::CHANNEL_SECRET.into()), None);
        for channel in protocol::CHANNELS_ANNOUNCE {
            view.play_raw(PayloadId(channel.into()), None);
        }
    }

    fn client_player_logging_in(
        &self,
        _host: &mut dyn ClientHost,
        _event: &mut mod_api::ClientPlayerLoggingInEvent,
    ) {
        *self.joined_at.lock().unwrap() = Some(Instant::now());
        *self.mic_failed.lock().unwrap() = false;
    }

    fn client_player_logging_out(
        &self,
        _host: &mut dyn ClientHost,
        _event: &mut mod_api::ClientPlayerLoggingOutEvent,
    ) {
        self.stop_session();
    }

    fn client_packet(&self, host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
        if let Some(payload) = &event.packet.custom_payload {
            if payload.channel == protocol::CHANNEL_SECRET {
                if let Some(info) = protocol::parse_secret(payload.data) {
                    self.on_secret(host, info);
                } else {
                    log::warn!("[starling_voice] unparseable secret packet");
                }
            }
        }
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _: &mut ClientTickPostEvent) {
        // Request the secret shortly after join, retry a few times: the
        // server only answers once it has seen our channel announcement.
        let joined = *self.joined_at.lock().unwrap();
        if let Some(joined) = joined {
            if !*self.session_started.lock().unwrap() && joined.elapsed() > Duration::from_secs(1)
            {
                let last = *self.secret_requested_at.lock().unwrap();
                let due = last.map(|t| t.elapsed() > Duration::from_secs(5)).unwrap_or(true);
                if due && joined.elapsed() < Duration::from_secs(60) {
                    self.request_secret(host);
                }
            }
        }
        self.sync_streams(host);
        self.pump_mic(host);
    }

    fn input_key(&self, _host: &mut dyn ClientHost, event: &mut InputKeyEvent<'_>) {
        if event.action == KeyAction::Press && event.key == "key.keyboard.v" {
            let now = !shared().mic_enabled.load(Ordering::SeqCst);
            shared().mic_enabled.store(now, Ordering::SeqCst);
            log::info!("[starling_voice] transmit {}", if now { "on" } else { "off" });
        }
    }

    fn register_gui_layers(&self, _: &RegistrationContext, event: &mut RegisterGuiLayersEvent<'_>) {
        event.layers.register(
            "starling_voice:status".into(),
            GuiLayerPlacement::Above("minecraft:hotbar".into()),
            Box::new(|_host, draw| {
                let status = shared().status.lock().unwrap().clone();
                if matches!(status, Status::Idle) {
                    return;
                }
                let mut label = status.label();
                if matches!(status, Status::Connected) {
                    if !shared().mic_enabled.load(Ordering::SeqCst) {
                        label.push_str(" (mic off, V)");
                    } else if shared().talking.load(Ordering::SeqCst) {
                        label.push_str(" (talking)");
                    }
                }
                let color = match status {
                    Status::Connected => 0xFF55_FF55,
                    Status::Failed(_) => 0xFFFF_5555,
                    _ => 0xFFFF_FF55,
                };
                draw.text_scaled(&label, [8.0, 8.0], 0.75, color, true);
            }),
        );
    }
}

// Keep uuid_bytes referenced for future player-state handling.
#[allow(dead_code)]
fn _unused(uuid: u128) -> [u8; 16] {
    uuid_bytes(uuid)
}
