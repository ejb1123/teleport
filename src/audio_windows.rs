//! Windows client audio without GStreamer: the host's 10 ms Opus (or PCM)
//! packets are decoded with libopus and queued on an SDL playback device
//! (WASAPI); the microphone (G20) is captured through SDL and encoded with
//! libopus the way the GStreamer clients do (48 kHz mono, voice, in-band FEC).
//!
//! Playout keeps a short device queue instead of `audio.rs`'s clocked
//! timeline: lost packets are concealed (Opus FEC/PLC, or silence for PCM)
//! up to 100 ms, and a queue that grows past 100 ms is dropped so
//! sender clock drift cannot build delay. There is no echo cancellation.
use crate::protocol::{AudioFormat, AudioSettings};
use anyhow::{Context, Result, ensure};
use sdl2::sys as sdl;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

const RATE: i32 = 48_000;
/// Samples per channel in one 10 ms packet.
const PACKET_SAMPLES: usize = 480;
/// Longest gap concealed; longer gaps start over.
const MAX_CONCEALED: u64 = 10;

mod opus {
    use std::ffi::{c_char, c_int};

    pub const APPLICATION_VOIP: c_int = 2048;
    pub const SET_BITRATE: c_int = 4002;
    pub const SET_BANDWIDTH: c_int = 4008;
    pub const SET_INBAND_FEC: c_int = 4012;
    pub const SET_PACKET_LOSS_PERC: c_int = 4014;
    pub const SET_SIGNAL: c_int = 4024;
    pub const BANDWIDTH_FULLBAND: c_int = 1105;
    pub const SIGNAL_VOICE: c_int = 3001;

    #[repr(C)]
    pub struct Decoder {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct Encoder {
        _private: [u8; 0],
    }

    // Linked by build.rs (pkg-config opus).
    unsafe extern "C" {
        pub fn opus_multistream_decoder_create(
            rate: i32,
            channels: c_int,
            streams: c_int,
            coupled: c_int,
            mapping: *const u8,
            error: *mut c_int,
        ) -> *mut Decoder;
        pub fn opus_multistream_decode(
            decoder: *mut Decoder,
            data: *const u8,
            length: i32,
            pcm: *mut i16,
            frame_size: c_int,
            decode_fec: c_int,
        ) -> c_int;
        pub fn opus_multistream_decoder_destroy(decoder: *mut Decoder);
        pub fn opus_encoder_create(
            rate: i32,
            channels: c_int,
            application: c_int,
            error: *mut c_int,
        ) -> *mut Encoder;
        pub fn opus_encode(
            encoder: *mut Encoder,
            pcm: *const i16,
            frame_size: c_int,
            data: *mut u8,
            max_data_bytes: i32,
        ) -> i32;
        pub fn opus_encoder_ctl(encoder: *mut Encoder, request: c_int, ...) -> c_int;
        pub fn opus_encoder_destroy(encoder: *mut Encoder);
        pub fn opus_get_version_string() -> *const c_char;
    }
}

/// A libopus multistream decoder (stereo, 5.1 or 7.1 at 48 kHz).
struct OpusDecoder(*mut opus::Decoder, usize);
// SAFETY: libopus state has no thread affinity; access is serialized by
// the player's mutex.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    fn new(channels: u8) -> Result<Self> {
        // Map the host's Opus family 1 streams to SDL's interleaved
        // FL FR FC LFE RL RR [SL SR] order. Stereo is a single stream.
        let (streams, coupled, mapping): (i32, i32, &[u8]) = match channels {
            2 => (1, 1, &[0, 1]),
            6 => (4, 2, &[0, 1, 4, 5, 2, 3]),
            8 => (5, 3, &[0, 1, 6, 7, 4, 5, 2, 3]),
            _ => anyhow::bail!("unsupported audio layout"),
        };
        let mut error = 0;
        // SAFETY: one mapping entry per output channel. libopus copies
        // these entries on creation. The decoder is destroyed in Drop.
        let decoder = unsafe {
            opus::opus_multistream_decoder_create(
                RATE,
                channels.into(),
                streams,
                coupled,
                mapping.as_ptr(),
                &mut error,
            )
        };
        ensure!(!decoder.is_null(), "Opus decoder unavailable ({error})");
        Ok(Self(decoder, channels.into()))
    }

    /// Decode `packet` (`None`: conceal a lost one; `fec`: recover the
    /// packet before `packet` from its redundancy) into 10 ms of interleaved S16.
    fn decode(&mut self, packet: Option<&[u8]>, fec: bool) -> Result<Vec<i16>> {
        let mut pcm = vec![0i16; PACKET_SAMPLES * self.1];
        let (data, length) = packet.map_or((std::ptr::null(), 0), |p| (p.as_ptr(), p.len()));
        // SAFETY: `pcm` holds PACKET_SAMPLES frames per channel, as passed.
        let samples = unsafe {
            opus::opus_multistream_decode(
                self.0,
                data,
                length as i32,
                pcm.as_mut_ptr(),
                PACKET_SAMPLES as c_int,
                c_int::from(fec),
            )
        };
        ensure!(samples >= 0, "Opus decode failed ({samples})");
        pcm.truncate(samples as usize * self.1);
        Ok(pcm)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_multistream_decoder_create, destroyed once.
        unsafe { opus::opus_multistream_decoder_destroy(self.0) };
    }
}

fn sdl_error() -> String {
    // SAFETY: SDL_GetError returns a valid C string.
    unsafe { CStr::from_ptr(sdl::SDL_GetError()) }
        .to_string_lossy()
        .into_owned()
}

/// The SDL audio subsystem, held open by each device.
struct AudioSubsystem;

impl AudioSubsystem {
    fn init() -> Result<Self> {
        // SAFETY: reference-counted by SDL; balanced in Drop.
        ensure!(
            unsafe { sdl::SDL_InitSubSystem(sdl::SDL_INIT_AUDIO) } == 0,
            "SDL audio unavailable: {}",
            sdl_error()
        );
        Ok(Self)
    }
}

impl Drop for AudioSubsystem {
    fn drop(&mut self) {
        // SAFETY: balances SDL_InitSubSystem in init.
        unsafe { sdl::SDL_QuitSubSystem(sdl::SDL_INIT_AUDIO) };
    }
}

/// An open SDL device in queue mode (no callback): S16, 48 kHz.
struct Device {
    id: sdl::SDL_AudioDeviceID,
    _subsystem: AudioSubsystem,
}

impl Device {
    fn open(name: Option<&str>, capture: bool, channels: u8) -> Result<Self> {
        let subsystem = AudioSubsystem::init()?;
        let name = name.map(CString::new).transpose()?;
        // SAFETY: an all-zero SDL_AudioSpec is valid (no callback).
        let mut spec: sdl::SDL_AudioSpec = unsafe { std::mem::zeroed() };
        spec.freq = RATE;
        spec.format = sdl::AUDIO_S16LSB as u16;
        spec.channels = channels;
        spec.samples = PACKET_SAMPLES as u16;
        // SAFETY: valid spec; no changes allowed, so SDL converts to it.
        let id = unsafe {
            sdl::SDL_OpenAudioDevice(
                name.as_ref().map_or(std::ptr::null(), |name| name.as_ptr()),
                c_int::from(capture),
                &spec,
                std::ptr::null_mut(),
                0,
            )
        };
        ensure!(id != 0, "cannot open the audio device: {}", sdl_error());
        // SAFETY: a device opened above.
        unsafe { sdl::SDL_PauseAudioDevice(id, 0) };
        Ok(Self {
            id,
            _subsystem: subsystem,
        })
    }

    fn queued(&self) -> u32 {
        // SAFETY: an open device.
        unsafe { sdl::SDL_GetQueuedAudioSize(self.id) }
    }

    fn queue(&self, pcm: &[i16]) {
        // SAFETY: `pcm` is valid for its byte length; SDL copies it.
        unsafe {
            sdl::SDL_QueueAudio(
                self.id,
                pcm.as_ptr().cast::<c_void>(),
                std::mem::size_of_val(pcm) as u32,
            )
        };
    }

    fn clear(&self) {
        // SAFETY: an open device.
        unsafe { sdl::SDL_ClearQueuedAudio(self.id) };
    }

    fn dequeue(&self, buffer: &mut [u8]) -> usize {
        // SAFETY: `buffer` is writable for its length.
        unsafe {
            sdl::SDL_DequeueAudio(self.id, buffer.as_mut_ptr().cast(), buffer.len() as u32) as usize
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: opened in `open`, closed once.
        unsafe { sdl::SDL_CloseAudioDevice(self.id) };
    }
}

/// Where decoded audio goes.
enum Output {
    Device(Device),
    /// Headless runs: count decoded packets, play nothing.
    Count(Arc<AtomicU64>),
}

struct Player {
    settings: AudioSettings,
    decoder: Option<OpusDecoder>,
    output: Output,
    /// Sequence of the last packet played.
    last: Option<u64>,
}

// SAFETY: the SDL device id and libopus state are used under this mutex
// only; SDL's queue functions may be called from any thread.
unsafe impl Send for Player {}

impl Player {
    fn play(&mut self, pcm: &[i16], muted: bool) {
        match &self.output {
            Output::Count(count) => {
                if !pcm.is_empty() {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
            Output::Device(device) if muted => device.clear(),
            Output::Device(device) => {
                let queued = device.queued();
                let frame_bytes = self.settings.pcm_frame_bytes();
                if queued == 0 || queued as usize > 10 * frame_bytes {
                    device.clear();
                    // Queue 20 ms of silence initially and after underruns.
                    device.queue(&vec![0; frame_bytes]);
                }
                device.queue(pcm);
            }
        }
    }

    fn packet(&mut self, sequence: u64, bytes: &[u8], muted: bool) -> Result<()> {
        if self.last.is_some_and(|last| sequence <= last) {
            return Ok(());
        }
        let missing = self.last.map_or(0, |last| sequence - last - 1);
        self.last = Some(sequence);
        if (1..=MAX_CONCEALED).contains(&missing) {
            for lost in 0..missing {
                let pcm = match &mut self.decoder {
                    // The packet just before this one is in its FEC data.
                    Some(decoder) => decoder
                        .decode((lost + 1 == missing).then_some(bytes), lost + 1 == missing)?,
                    None => vec![0; self.settings.pcm_frame_bytes() / 2],
                };
                self.play(&pcm, muted);
            }
        }
        let pcm = match &mut self.decoder {
            Some(decoder) => decoder.decode(Some(bytes), false)?,
            None => bytes
                .chunks_exact(2)
                .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
                .collect(),
        };
        self.play(&pcm, muted);
        Ok(())
    }
}

struct Shared {
    player: Mutex<Player>,
    muted: AtomicBool,
}

/// The desktop audio player's handle for the session (mute, errors).
pub struct Pipeline(Arc<Shared>);

impl Pipeline {
    pub fn set_audio_muted(&self, muted: bool) -> Result<()> {
        self.0.muted.store(muted, Ordering::Relaxed);
        Ok(())
    }

    pub fn error(&self) -> Result<()> {
        Ok(())
    }
}

/// Where `receive` delivers packets.
#[derive(Clone)]
pub struct AppSrc(Arc<Shared>);

fn player(settings: AudioSettings, output: Output) -> Result<(Pipeline, AppSrc)> {
    settings.validate()?;
    let decoder = match settings.format {
        AudioFormat::Opus => Some(OpusDecoder::new(settings.channels)?),
        AudioFormat::Pcm => None,
    };
    let shared = Arc::new(Shared {
        player: Mutex::new(Player {
            settings,
            decoder,
            output,
            last: None,
        }),
        muted: AtomicBool::new(false),
    });
    Ok((Pipeline(shared.clone()), AppSrc(shared)))
}

/// The desktop audio player on the default output device. There is no echo
/// probe on Windows (`echo_probe` is ignored).
pub fn decoder(_echo_probe: bool, settings: AudioSettings) -> Result<(Pipeline, AppSrc)> {
    settings.validate()?;
    player(
        settings,
        Output::Device(Device::open(None, false, settings.channels)?),
    )
}

/// Decode without opening the client's audio device, while proving PCM delivery.
pub fn decoder_for_headless(settings: AudioSettings) -> Result<(Pipeline, AppSrc, Arc<AtomicU64>)> {
    let counter = Arc::new(AtomicU64::new(0));
    let (pipeline, source) = player(settings, Output::Count(counter.clone()))?;
    Ok((pipeline, source, counter))
}

pub async fn receive(
    mut track: moq_net::track::Subscriber,
    source: AppSrc,
    settings: AudioSettings,
) -> Result<()> {
    let limit = match settings.format {
        AudioFormat::Pcm => settings.pcm_frame_bytes(),
        AudioFormat::Opus => 4096,
    };
    let mut sequence = None;
    let mut current: Option<moq_net::group::Consumer> = None;
    loop {
        match crate::media::next_media_event(&mut track, &mut current, sequence, limit).await? {
            crate::media::MediaEvent::Group(next) => {
                sequence = Some(next.sequence);
                current = Some(next);
            }
            crate::media::MediaEvent::Frame(packet) => {
                current = None;
                let (Ok(Some((_, _, bytes))), Some(sequence)) = (packet, sequence) else {
                    continue;
                };
                // A malformed PCM frame is dropped and concealed like a lost one.
                if settings.format == AudioFormat::Pcm && bytes.len() != settings.pcm_frame_bytes()
                {
                    continue;
                }
                let muted = source.0.muted.load(Ordering::Relaxed);
                let mut player = source.0.player.lock().unwrap();
                debug_assert_eq!(player.settings, settings);
                player.packet(sequence, &bytes, muted)?;
            }
        }
    }
}

/// `--mic-device`: an SDL capture device name (`teleport doctor` lists
/// them), or `test` (a tone).
pub fn parse_mic_device(value: &str) -> Result<String, String> {
    if !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control) {
        Ok(value.to_owned())
    } else {
        Err("expected a recording device name (teleport doctor lists them) or test".into())
    }
}

/// A libopus encoder for the microphone (mono, 48 kHz, voice, in-band FEC).
struct OpusEncoder(*mut opus::Encoder);
// SAFETY: used by the microphone thread only.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    fn voice() -> Result<Self> {
        let mut error = 0;
        // SAFETY: valid arguments; destroyed in Drop.
        let encoder =
            unsafe { opus::opus_encoder_create(RATE, 1, opus::APPLICATION_VOIP, &mut error) };
        ensure!(!encoder.is_null(), "Opus encoder unavailable ({error})");
        let encoder = Self(encoder);
        for (request, value) in [
            (opus::SET_BITRATE, 48_000),
            (opus::SET_SIGNAL, opus::SIGNAL_VOICE),
            (opus::SET_BANDWIDTH, opus::BANDWIDTH_FULLBAND),
            (opus::SET_INBAND_FEC, 1),
            (opus::SET_PACKET_LOSS_PERC, 2),
        ] {
            // SAFETY: each request takes one opus_int32 argument.
            let result = unsafe { opus::opus_encoder_ctl(encoder.0, request, value) };
            ensure!(
                result == 0,
                "Opus encoder setting {request} failed ({result})"
            );
        }
        Ok(encoder)
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<bytes::Bytes> {
        let mut packet = vec![0u8; 1500];
        // SAFETY: `pcm` holds one 10 ms mono frame; `packet` is writable.
        let length = unsafe {
            opus::opus_encode(
                self.0,
                pcm.as_ptr(),
                pcm.len() as c_int,
                packet.as_mut_ptr(),
                packet.len() as i32,
            )
        };
        ensure!(length > 0, "Opus encode failed ({length})");
        packet.truncate(length as usize);
        Ok(packet.into())
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_encoder_create, destroyed once.
        unsafe { opus::opus_encoder_destroy(self.0) };
    }
}

/// This client's microphone, captured and sent on `protocol::MICROPHONE_TRACK`.
pub struct Microphone {
    muted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Where the microphone's samples come from.
enum Source {
    Device(Device),
    /// `--mic-device test`: a 330 Hz tone.
    Tone(u64),
}

impl Source {
    /// The next 10 ms of mono samples, if captured yet.
    fn read(&mut self, pending: &mut Vec<u8>) -> Option<Vec<i16>> {
        const FRAME: usize = PACKET_SAMPLES * 2;
        match self {
            Source::Device(device) => {
                let mut buffer = [0u8; FRAME];
                let read = device.dequeue(&mut buffer);
                pending.extend_from_slice(&buffer[..read]);
                if pending.len() < FRAME {
                    return None;
                }
                let frame = pending.drain(..FRAME).collect::<Vec<_>>();
                Some(
                    frame
                        .chunks_exact(2)
                        .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
                        .collect(),
                )
            }
            Source::Tone(sample) => {
                let start = *sample;
                *sample += PACKET_SAMPLES as u64;
                Some(
                    (start..*sample)
                        .map(|n| {
                            let phase = n as f64 * 330.0 / f64::from(RATE);
                            ((phase * std::f64::consts::TAU).sin() * 6000.0) as i16
                        })
                        .collect(),
                )
            }
        }
    }
}

impl Microphone {
    /// Capture `device` (the default input when `None`) and send 10 ms
    /// voice-tuned Opus packets. Echo cancellation is unavailable here.
    pub fn start(
        device: Option<&str>,
        _echo_cancel: bool,
        muted: bool,
        mut track: moq_net::track::Producer,
    ) -> Result<Self> {
        let mut source = match device {
            Some("test") => Source::Tone(0),
            name => Source::Device(Device::open(name, true, 1).context("microphone unavailable")?),
        };
        let mut encoder = OpusEncoder::voice()?;
        let muted = Arc::new(AtomicBool::new(muted));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let thread = {
            let (muted, stop, error) = (muted.clone(), stop.clone(), error.clone());
            std::thread::Builder::new()
                .name("microphone".into())
                .spawn(move || {
                    let mut pending = Vec::new();
                    let mut next = std::time::Instant::now();
                    let result = (|| -> Result<()> {
                        while !stop.load(Ordering::Relaxed) {
                            // Capture devices deliver in their own period;
                            // the tone keeps real time.
                            next += Duration::from_millis(if matches!(source, Source::Tone(_)) {
                                10
                            } else {
                                2
                            });
                            std::thread::sleep(
                                next.saturating_duration_since(std::time::Instant::now()),
                            );
                            while let Some(frame) = source.read(&mut pending) {
                                let packet = encoder.encode(&frame)?;
                                if !muted.load(Ordering::Relaxed) {
                                    let mut group = track.append_group()?;
                                    group.write_frame(moq_net::Timestamp::now(), packet)?;
                                    group.finish()?;
                                }
                                if matches!(source, Source::Tone(_)) {
                                    break;
                                }
                            }
                        }
                        Ok(())
                    })();
                    if let Err(failure) = result {
                        *error.lock().unwrap() = Some(format!("{failure:#}"));
                    }
                })?
        };
        Ok(Self {
            muted,
            stop,
            error,
            thread: Some(thread),
        })
    }

    pub fn error(&self) -> Result<()> {
        match self.error.lock().unwrap().as_ref() {
            Some(error) => anyhow::bail!("microphone stopped: {error}"),
            None => Ok(()),
        }
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Muted, the microphone keeps running but sends nothing.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn echo_cancel(&self) -> bool {
        false
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `teleport doctor`: libopus, then SDL's audio driver and devices.
pub fn doctor() -> Result<()> {
    // SAFETY: a static C string.
    let version = unsafe { CStr::from_ptr(opus::opus_get_version_string()) };
    println!("Opus: {}", version.to_string_lossy());
    OpusDecoder::new(2)?;
    OpusEncoder::voice()?;
    match AudioSubsystem::init() {
        Ok(_subsystem) => {
            let name = |pointer: *const c_char| {
                if pointer.is_null() {
                    "unknown".to_owned()
                } else {
                    // SAFETY: SDL returns valid C strings.
                    unsafe { CStr::from_ptr(pointer) }
                        .to_string_lossy()
                        .into_owned()
                }
            };
            // SAFETY: the audio subsystem is initialized.
            println!(
                "SDL audio driver: {}",
                name(unsafe { sdl::SDL_GetCurrentAudioDriver() })
            );
            for (capture, kind) in [(0, "Playback"), (1, "Recording")] {
                // SAFETY: as above.
                let count = unsafe { sdl::SDL_GetNumAudioDevices(capture) };
                for index in 0..count.max(0) {
                    // SAFETY: an index below the count.
                    let device = name(unsafe { sdl::SDL_GetAudioDeviceName(index, capture) });
                    println!("{kind} device: {device}");
                }
                if count <= 0 {
                    println!("{kind} device: none found (optional)");
                }
            }
        }
        Err(error) => println!("SDL audio: unavailable (optional): {error:#}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_loss_concealment_preserves_speaker_count() -> Result<()> {
        for channels in [2, 6, 8] {
            let pcm = OpusDecoder::new(channels)?.decode(None, false)?;
            assert_eq!(pcm.len(), PACKET_SAMPLES * usize::from(channels));
        }
        Ok(())
    }

    #[test]
    fn opus_round_trip_and_concealment() -> Result<()> {
        let counter = Arc::new(AtomicU64::new(0));
        let mut player = Player {
            settings: AudioSettings::default(),
            decoder: Some(OpusDecoder::new(2)?),
            output: Output::Count(counter.clone()),
            last: None,
        };
        let mut encoder = OpusEncoder::voice()?;
        // A mono packet decodes in a stereo decoder too.
        let packet = encoder.encode(&[0; PACKET_SAMPLES])?;
        player.packet(1, &packet, false)?;
        player.packet(1, &packet, false)?; // a duplicate is dropped
        player.packet(4, &packet, false)?; // two lost, concealed
        assert_eq!(counter.load(Ordering::Relaxed), 4);
        Ok(())
    }
}
