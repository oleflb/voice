use crate::call::Call;
use crate::dsp::capture_processor;
use anyhow::{Result, ensure};
use bytes::Bytes;
use crossbeam_queue::ArrayQueue;
use maudio::{
    audio::sample_rate::SampleRate,
    backend::Backend,
    context::{Context, ContextBuilder, ContextOps},
    device::device_builder::{DeviceBuilder, DeviceBuilderOps, DuplexDeviceBuilder},
    device::device_id::DeviceId,
};
use nostr_sdk::PublicKey;
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use voice_playback::{BLOCK, FRAME, Leveler, TALK_THRESHOLD, limit_mix, speech_probability, vad};

type Block = [f32; BLOCK];

struct RunningDevice(maudio::device::Device<f32>);
impl Drop for RunningDevice {
    fn drop(&mut self) {
        // Wake the backend data loop before uninitializing a disconnected PulseAudio stream.
        let _ = self.0.device_stop();
    }
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DeviceChoices {
    pub input: Option<String>,
    pub output: Option<String>,
}

#[derive(Clone, Copy)]
pub enum Port {
    Input,
    Output,
}

impl Port {
    pub fn label(self) -> &'static str {
        match self {
            Self::Input => "Microphone",
            Self::Output => "Speakers",
        }
    }
    pub fn choice(self, devices: &mut DeviceChoices) -> &mut Option<String> {
        match self {
            Self::Input => &mut devices.input,
            Self::Output => &mut devices.output,
        }
    }
    fn devices(self, context: &Context) -> Result<Vec<(String, DeviceId)>> {
        let mut list = Vec::new();
        context.with_devices(|outputs, inputs| {
            let devices = match self {
                Self::Input => inputs,
                Self::Output => outputs,
            };
            list.extend(
                devices
                    .iter()
                    .map(|d| (d.device_name().to_owned(), d.device_id())),
            );
        })?;
        Ok(list)
    }
    pub fn names(self) -> Result<Vec<String>> {
        Ok(self
            .devices(&device_context()?)?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }
    fn resolve(self, context: &Context, name: Option<&str>) -> Result<Option<DeviceId>> {
        let Some(name) = name else { return Ok(None) };
        let mut matches = self
            .devices(context)?
            .into_iter()
            .filter(|(n, _)| n == name);
        let Some((_, id)) = matches.next() else {
            anyhow::bail!("{} ‘{name}’ is unavailable", self.label())
        };
        ensure!(
            matches.next().is_none(),
            "Multiple devices named ‘{name}’; choose System default or rename the device"
        );
        Ok(Some(id))
    }
}

fn device_context() -> Result<Context> {
    Ok(ContextBuilder::new()
        .preferred_backends(
            Backend::all_supported_on_this_platform()
                .filter(|b| !matches!(b, Backend::Custom | Backend::Null)),
        )
        .build()?)
}

#[cfg(test)]
fn speaking(samples: &[f32]) -> bool {
    samples.iter().map(|x| x * x).sum::<f32>() > 0.0001 * samples.len() as f32
}

fn voice_encoder() -> Result<OpusEncoder> {
    let mut encoder = OpusEncoder::new(48_000, 1, Application::Voip)?;
    encoder.bitrate_bps = 24_000;
    Ok(encoder)
}

const PREROLL_FRAMES: usize = 5;
// The gate can release the entire lead-in plus the current frame at once.
// Allow two more frames for scheduling, without blocking capture on a peer.
pub const SEND_QUEUE_FRAMES: usize = PREROLL_FRAMES + 1 + 2;
pub const MAX_SEND_AGE: Duration =
    Duration::from_millis(((PREROLL_FRAMES + 1 + SEND_QUEUE_FRAMES) * 20) as u64);

const RESYNC_GAP: u64 = 8;
const CONCEAL_FRAMES: u8 = 3;

#[derive(Default)]
struct SendGate {
    tail: u8,
    pending: VecDeque<(Instant, [f32; FRAME])>,
}

impl SendGate {
    fn queue(&mut self, at: Instant, frame: [f32; FRAME], talking: bool) {
        self.pending.push_back((at, frame));
        if talking {
            self.tail = 11;
        } else {
            self.tail = self.tail.saturating_sub(1);
        }
        if self.tail == 0 && self.pending.len() > PREROLL_FRAMES {
            self.pending.pop_front();
        }
    }
}

struct Playout {
    buffered: VecDeque<f32>,
    decoder: OpusDecoder,
    leveler: Leveler,
    stream: Option<Arc<()>>,
}

#[derive(Default)]
pub struct Jitter {
    next: Option<u64>,
    missing: u8,
}

impl Playout {
    fn new() -> Result<Self> {
        let decoder = OpusDecoder::new(48_000, 1)?;
        Ok(Self {
            buffered: VecDeque::new(),
            decoder,
            leveler: Leveler::default(),
            stream: None,
        })
    }

    fn decode(&mut self, packet: &Bytes) -> Option<[f32; FRAME]> {
        let mut decoded = [0.0; FRAME];
        let count = self.decoder.decode(packet, FRAME, &mut decoded);
        matches!(count, Ok(FRAME)).then_some(decoded)
    }

    fn render(&mut self, packets: &[(Bytes, usize)]) -> Option<[f32; FRAME]> {
        if self.buffered.is_empty()
            && let [(packet, FRAME)] = packets
        {
            return self.decode(packet);
        }
        // WebRTC may negotiate Opus packets shorter or longer than the mixer's 20 ms.
        let mut decoded = [0.; 5760];
        for (packet, samples) in packets {
            if self.decoder.decode(packet, *samples, &mut decoded) != Ok(*samples) {
                decoded[..*samples].fill(0.);
            }
            self.buffered.extend(&decoded[..*samples]);
        }
        if self.buffered.is_empty() {
            return None;
        }
        Some(std::array::from_fn(|_| {
            self.buffered.pop_front().unwrap_or(0.)
        }))
    }
}

impl Jitter {
    fn packet(&mut self, packets: &mut BTreeMap<u64, Bytes>) -> Option<(Bytes, usize)> {
        if let Some(next) = self.next {
            packets.retain(|&sequence, _| sequence >= next);
        }
        let first = packets.keys().next().copied();
        let seq = match (self.next, first) {
            (Some(next), Some(first))
                if first.saturating_sub(next) >= RESYNC_GAP * FRAME as u64 =>
            {
                first
            }
            (Some(next), _) => next,
            (None, Some(first)) if packets.len() >= 2 => first,
            _ => return None,
        };
        let packet = packets.remove(&seq).unwrap_or_default();
        // An empty Opus packet conceals one missing frame without restarting playout.
        self.missing = if packet.is_empty() {
            self.missing.saturating_add(1)
        } else {
            0
        };
        if self.missing > CONCEAL_FRAMES {
            self.next = None;
            return None;
        }
        let samples = if let Some(&toc) = packet.first() {
            use rusty_opus::repacketizer::{nb_frames, samples_per_frame};
            let n = nb_frames(&packet).unwrap_or(0) * samples_per_frame(toc, 48000);
            if !(120..=5760).contains(&n) {
                self.next = None;
                return None;
            }
            n as usize
        } else {
            let gap = first.map_or(FRAME as u64, |t| t.saturating_sub(seq));
            // Conceal legal 2.5 ms quanta until the next packet's exact RTP timestamp.
            ((gap.min(FRAME as u64) as usize / 120).max(1)) * 120
        };
        self.next = seq.checked_add(samples as u64);
        Some((packet, samples))
    }
}

struct MixInput {
    id: PublicKey,
    stream: Arc<()>,
    volume: Option<f32>,
    packets: Vec<(Bytes, usize)>,
    speaking: bool,
}

fn decoder_for(voices: &mut BTreeMap<PublicKey, Playout>, id: PublicKey) -> Result<&mut Playout> {
    use std::collections::btree_map::Entry;

    match voices.entry(id) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => Ok(entry.insert(Playout::new()?)),
    }
}

fn duplex_device() -> DuplexDeviceBuilder<f32, f32> {
    let mut device = DeviceBuilder::duplex().new::<f32, f32>();
    // Keep miniaudio's fixed-size adapter: native periods need not be 480 frames.
    device
        .sample_rate(SampleRate::Sr48000)
        .capture_channels(1)
        .playback_channels(1)
        .period_size_frames(BLOCK as u32);
    device
}

#[derive(Clone, Copy)]
pub struct CaptureOptions {
    pub echo_cancellation: bool,
    pub sender_agc: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            echo_cancellation: true,
            sender_agc: true,
        }
    }
}

pub fn run(
    call: &Call,
    options: CaptureOptions,
    mic_enabled: bool,
    devices: &DeviceChoices,
    stop: &AtomicBool,
) -> Result<()> {
    let capture = Arc::new(ArrayQueue::new(4));
    let playback = Arc::new(ArrayQueue::<Block>::new(4));
    let (input_queue, output_queue) = (capture.clone(), playback.clone());
    let worker = thread::current();
    let callback = move |output: &mut [f32], input: &[f32]| {
        output.fill(0.0);
        let (Ok(mic), Ok(render)) = (<&Block>::try_from(input), <&mut Block>::try_from(output))
        else {
            return;
        };
        if let Some(block) = output_queue.pop() {
            *render = block;
        }
        input_queue.force_push((Instant::now(), *mic, *render));
        worker.unpark();
    };
    // A null backend would report a working microphone on a machine with no audio.
    let context = device_context()?;
    let output = Port::Output.resolve(&context, devices.output.as_deref())?;
    let mut device = if mic_enabled {
        let mut builder = duplex_device();
        if let Some(id) = Port::Input.resolve(&context, devices.input.as_deref())? {
            builder.capture_device_id(&id);
        }
        if let Some(id) = &output {
            builder.playback_device_id(id);
        }
        builder
            .context(&context)
            .state_notifier()
            .with_callback(move |_, out, input| callback(out, input))?
    } else {
        let mut builder = DeviceBuilder::playback().f32();
        if let Some(id) = &output {
            builder.playback_device_id(id);
        }
        builder
            .context(&context)
            .state_notifier()
            .sample_rate(SampleRate::Sr48000)
            .playback_channels(1)
            .period_size_frames(BLOCK as u32)
            .with_callback(move |_, out| callback(out, &[0.; BLOCK]))?
    };
    let mut encoder = voice_encoder()?;
    let mut processor = capture_processor(options.echo_cancellation, options.sender_agc);
    let mut boost = 1.0;
    let mut voices = BTreeMap::<_, Playout>::new();
    let mut limiter_gain = 1.0;
    let mut inputs = Vec::new();
    let mut mic_frame = [0.0; FRAME];
    let mut have_first_half = false;
    let mut frame_started = Instant::now();
    let mut seq = (call.started.elapsed().as_secs_f64() * 50.) as u64;
    let mut mic_vad = vad();
    let mut gate = SendGate::default();
    device.device_start()?;
    let notifications = device.get_state_notifier();
    let _device = RunningDevice(device);
    let mut last_callback = Instant::now();
    // Some backends move a disconnected stream without notifying us. Enumerating
    // devices may block, so check pinned routes outside the processing thread.
    let (_watch, cancel) = std::sync::mpsc::channel::<()>();
    let mut monitor =
        (devices.output.is_some() || (mic_enabled && devices.input.is_some())).then(|| {
            let devices = devices.clone();
            thread::spawn(move || -> Result<()> {
                while matches!(
                    cancel.recv_timeout(Duration::from_secs(2)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    if mic_enabled {
                        Port::Input.resolve(&context, devices.input.as_deref())?;
                    }
                    Port::Output.resolve(&context, devices.output.as_deref())?;
                }
                Ok(())
            })
        });
    {
        let mut state = call.state.lock();
        if stop.load(Ordering::Acquire) || state.closed {
            return Ok(());
        }
        state.audio_available = true;
        state.redraw = true;
        state.set_mic(mic_enabled);
    }

    loop {
        if stop.load(Ordering::Acquire) || call.state.lock().closed {
            return Ok(());
        }
        ensure!(
            !notifications.as_ref().is_some_and(|n| n.stopped()
                || n.interruption_began()
                || (mic_enabled && devices.input.is_some() && n.rerouted())),
            "Audio device disconnected or rerouted"
        );
        if let Some(job) = monitor.take_if(|job| job.is_finished()) {
            return job
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Device monitor stopped")));
        }
        let Some((captured_at, mic, render)) = capture.pop() else {
            ensure!(
                last_callback.elapsed() < Duration::from_secs(3),
                "Audio device stopped responding"
            );
            thread::park_timeout(Duration::from_millis(50));
            continue;
        };
        last_callback = Instant::now();
        let state = call.state.lock();
        if state.peers.is_empty() {
            voices.clear();
            gate.pending.clear();
            gate.tail = 0;
            have_first_half = false;
            continue;
        }
        let input = state.levels.input;
        drop(state);
        if options.sender_agc && input.max(1.) != boost {
            boost = input.max(1.);
            processor.set_capture_fixed_post_gain(20. * boost.log10());
        }
        let mut clean = mic;
        if options.echo_cancellation {
            processor.process_render_f32(&[&render], &mut [&mut [0.0; BLOCK]])?;
        }
        if mic_enabled {
            processor.process_capture_f32(&[&mic], &mut [&mut clean])?;
        }
        let mut state = call.state.lock();
        if !have_first_half {
            frame_started = captured_at - Duration::from_millis(10);
        }
        let offset = if have_first_half { BLOCK } else { 0 };
        let muted = *state.muted.borrow();
        for (dest, sample) in mic_frame[offset..].iter_mut().zip(clean) {
            *dest = if muted {
                0.0
            } else {
                (sample * (input / boost)).clamp(-1., 1.)
            };
        }
        have_first_half = !have_first_half;
        if have_first_half {
            continue;
        }
        let master = state.levels.output;
        voices.retain(|id, voice| {
            state.peers.get(id).is_some_and(|p| {
                voice
                    .stream
                    .as_ref()
                    .is_some_and(|s| Arc::ptr_eq(s, &p.audio_stream))
            })
        });
        inputs.clear();
        for (id, peer) in &mut state.peers {
            if !peer.muted {
                let mut available = voices.get(id).map_or(0, |v| v.buffered.len());
                let mut packets = Vec::new();
                while available < FRAME {
                    let Some(part) = peer.jitter.packet(&mut peer.packets) else {
                        break;
                    };
                    available += part.1;
                    packets.push(part);
                }
                if available == 0 {
                    continue;
                }
                inputs.push(MixInput {
                    id: *id,
                    stream: peer.audio_stream.clone(),
                    volume: (!peer.local_mute).then_some(peer.volume),
                    packets,
                    speaking: false,
                });
            }
        }
        drop(state);
        let mut mix = [0.0; FRAME];
        for input in &mut inputs {
            let voice = decoder_for(&mut voices, input.id)?;
            voice.stream.get_or_insert_with(|| input.stream.clone());
            if let Some(mut decoded) = voice.render(&input.packets) {
                let probability = if !input.packets.is_empty()
                    && input.packets.iter().all(|(p, _)| p.is_empty())
                {
                    0.0
                } else {
                    speech_probability(&mut voice.leveler.vad, &decoded)
                };
                input.speaking = probability >= TALK_THRESHOLD;
                voice
                    .leveler
                    .level(&mut decoded, probability, input.volume.unwrap_or(0.0));
                if input.volume.is_some() {
                    for (out, sample) in mix.iter_mut().zip(decoded) {
                        *out += sample;
                    }
                }
            }
        }
        limit_mix(&mut mix, master, &mut limiter_gain);
        // Discard a stale mix rather than queue audio after a mute or reconnect.
        let mut state = call.state.lock();
        let mut current = !state.closed && master == state.levels.output;
        for input in &inputs {
            let Some(peer) = state
                .peers
                .get_mut(&input.id)
                .filter(|p| Arc::ptr_eq(&input.stream, &p.audio_stream) && !p.muted)
            else {
                current = false;
                continue;
            };
            current &= input.volume == (!peer.local_mute).then_some(peer.volume);
            if input.speaking {
                peer.last_speech = Some(Instant::now());
            }
        }
        if current {
            for block in mix.as_chunks::<BLOCK>().0 {
                playback.force_push(*block);
            }
        }
        // Never send buffered samples from before an unmute.
        seq += 1;
        if *state.muted.borrow()
            || state.closed
            || state.mic_changed_at.is_some_and(|t| frame_started < t)
        {
            gate.pending.clear();
            gate.tail = 0;
            continue;
        }
        drop(state);
        let talking = speech_probability(&mut mic_vad, &mic_frame) >= TALK_THRESHOLD;
        gate.queue(frame_started, mic_frame, talking);
        if gate.tail == 0 {
            continue;
        }
        let first = seq + 1 - gate.pending.len() as u64;
        for (i, (at, frame)) in gate.pending.drain(..).enumerate() {
            let mut packet = [0; 1200];
            let size = encoder.encode(&frame, FRAME, &mut packet)?;
            let mut state = call.state.lock();
            if *state.muted.borrow() || state.closed || state.mic_changed_at.is_some_and(|t| at < t)
            {
                continue;
            }
            if talking {
                state.last_speech = Some(Instant::now());
            }
            state.send_audio(
                at,
                (first + i as u64) * FRAME as u64,
                Arc::from(&packet[..size]),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn voice_gate_keeps_lead_in_and_releases_after_a_pause() {
        let mut gate = SendGate::default();
        let at = Instant::now();
        for i in 0..20 {
            gate.queue(at, [i as f32; FRAME], false);
            assert_eq!(gate.tail, 0);
        }
        gate.queue(at, [20.0; FRAME], true);
        assert_eq!(
            gate.pending
                .drain(..)
                .map(|(_, f)| f[0])
                .collect::<Vec<_>>(),
            [15., 16., 17., 18., 19., 20.]
        );
        for _ in 0..10 {
            gate.queue(at, [0.; FRAME], false);
            assert_ne!(gate.tail, 0);
            gate.pending.clear();
        }
        gate.queue(at, [0.; FRAME], false);
        assert_eq!(gate.tail, 0);
    }

    #[test]
    fn stalled_link_preserves_all_onset_frames_and_counts_overflow() {
        use crate::call::{Peer, State, Status};
        let mut state = State::default();
        let key = nostr_sdk::Keys::generate().public_key();
        let member = voice_core::Member {
            identity: key,
            session: key,
            name: "Listener".into(),
            video: false,
        };
        let mut peer = Peer::new(member, &state.levels);
        let (tx, mut rx) = tokio::sync::mpsc::channel(SEND_QUEUE_FRAMES);
        peer.status = Status::Connected;
        peer.audio = Some(tx);
        state.peers.insert(key, peer);
        let at = Instant::now();
        let mut gate = SendGate::default();
        for i in 0..PREROLL_FRAMES {
            gate.queue(at, [i as f32; FRAME], false);
        }
        gate.queue(at, [PREROLL_FRAMES as f32; FRAME], true);
        for (_, frame) in gate.pending.drain(..) {
            state.send_audio(at, frame[0] as u64 * FRAME as u64, Arc::from([]));
        }
        for i in PREROLL_FRAMES + 1..SEND_QUEUE_FRAMES {
            state.send_audio(at, (i * FRAME) as u64, Arc::from([]));
        }
        assert_eq!(state.peers[&key].audio_send_drops, 0);
        state.send_audio(at, 99999, Arc::from([]));
        assert_eq!(state.peers[&key].audio_send_drops, 1);
        for i in 0..SEND_QUEUE_FRAMES {
            assert_eq!(rx.try_recv().unwrap().1, (i * FRAME) as u64);
        }
    }

    #[test]
    fn timestamp_gap_does_not_discard_first_resumed_frame() {
        let first = Bytes::from_static(b"\xf8a");
        let mut jitter = Jitter {
            next: Some(101),
            ..Default::default()
        };
        let mut packets = BTreeMap::new();
        for _ in 0..CONCEAL_FRAMES {
            assert_eq!(jitter.packet(&mut packets), Some((Bytes::new(), FRAME)));
        }
        packets.insert(
            101 + (RESYNC_GAP + u64::from(CONCEAL_FRAMES)) * FRAME as u64,
            first.clone(),
        );
        assert_eq!(jitter.packet(&mut packets), Some((first, FRAME)));
    }
    fn phrase(scale: f32) -> impl Iterator<Item = [f32; FRAME]> {
        let pcm = include_bytes!("audio/fixtures/first-phrase.s16le");
        pcm.as_chunks::<{ FRAME / 3 * 2 }>()
            .0
            .iter()
            .map(move |bytes| {
                std::array::from_fn(|i| {
                    let i = i / 3 * 2;
                    (f32::from(i16::from_le_bytes([bytes[i], bytes[i + 1]])) * scale / 32768.)
                        .clamp(-1., 1.)
                })
            })
    }

    #[test]
    fn sustained_quiet_speech_recovers_after_a_loud_sound() -> Result<()> {
        for agc in [false, true] {
            let mut capture = capture_processor(false, agc);
            let mut encoder = voice_encoder()?;
            let mut voice = Playout::new()?;
            let mut limiter = 1.;
            let mut energy = [[0.; 2]; 3];
            for (pass, scale) in [0.06, 1.2, 0.06].into_iter().enumerate() {
                let repeats = if pass == 1 { 1 } else { 20 };
                for (repeat, raw) in (0..repeats).flat_map(|r| phrase(scale).map(move |f| (r, f))) {
                    let mut clean = [0.; FRAME];
                    for (src, dst) in raw
                        .as_chunks::<BLOCK>()
                        .0
                        .iter()
                        .zip(clean.as_chunks_mut::<BLOCK>().0)
                    {
                        capture.process_capture_f32(&[src], &mut [dst])?;
                    }
                    let mut packet = [0; 1192];
                    let n = encoder.encode(&clean, FRAME, &mut packet)?;
                    let mut decoded = voice.decode(&Bytes::copy_from_slice(&packet[..n])).unwrap();
                    if repeat + 1 == repeats {
                        energy[pass][0] += decoded.iter().map(|x| x * x).sum::<f32>();
                    }
                    let p = speech_probability(&mut voice.leveler.vad, &decoded);
                    voice
                        .leveler
                        .level(&mut decoded, p, crate::config::DEFAULT_PEER_VOLUME);
                    limit_mix(&mut decoded, 1., &mut limiter);
                    if repeat + 1 == repeats {
                        energy[pass][1] += decoded.iter().map(|x| x * x).sum::<f32>();
                    }
                }
            }
            let delta = |i: usize| 10. * (energy[2][i] / energy[0][i]).log10();
            eprintln!(
                "agc={agc}, decoded {:.1} dB, playback {:.1} dB",
                delta(0),
                delta(1)
            );
            assert!(delta(1).abs() <= 3.);
        }
        Ok(())
    }

    #[test]
    fn quiet_first_phrase_is_leveled_after_opus_at_both_slider_positions() -> Result<()> {
        let mut encoder = voice_encoder()?;
        let mut detector = vad();
        let mut gate = SendGate::default();
        let began = Instant::now();
        let mut first_sent = None;
        let mut listeners = [Playout::new()?, Playout::new()?];
        let mut limiters = [1.; 2];
        let mut energy = [0.; 3];
        for (i, frame) in phrase(0.08).take(40).enumerate() {
            let at = began + Duration::from_millis(i as u64 * 20);
            let talking = speech_probability(&mut detector, &frame) >= TALK_THRESHOLD;
            gate.queue(at, frame, talking);
            if gate.tail == 0 {
                continue;
            }
            for (at, frame) in gate.pending.drain(..) {
                first_sent.get_or_insert(at);
                let mut packet = [0; 1192];
                let n = encoder.encode(&frame, FRAME, &mut packet)?;
                let packet = Bytes::copy_from_slice(&packet[..n]);
                for (i, listener) in listeners.iter_mut().enumerate() {
                    let mut decoded = listener.decode(&packet).unwrap();
                    if i == 0 {
                        energy[0] += decoded.iter().map(|x| x * x).sum::<f32>();
                    }
                    let p = speech_probability(&mut listener.leveler.vad, &decoded);
                    listener.leveler.level(&mut decoded, p, [0.5, 1.0][i]);
                    limit_mix(&mut decoded, 1., &mut limiters[i]);
                    assert!(decoded.iter().all(|x| x.abs() <= 1.000001));
                    energy[i + 1] += decoded.iter().map(|x| x * x).sum::<f32>();
                }
            }
        }
        assert_eq!(
            first_sent,
            Some(began),
            "gate lost the onset of the quiet phrase"
        );
        let auto_db = 10. * (energy[1] / energy[0]).log10();
        let slider_db = 10. * (energy[2] / energy[1]).log10();
        assert!(
            auto_db > 9. && slider_db > 4.,
            "auto: {auto_db:.1} dB, slider: {slider_db:.1} dB"
        );
        Ok(())
    }

    #[test]
    fn backend_periods_are_reblocked_without_losing_samples() -> Result<()> {
        use maudio::{
            MaResult,
            backend::{
                Backend,
                custom_backend::CustomBackend,
                custom_context::{BackendDeviceConfig, DeviceDescriptor},
            },
            device::{
                DeviceOps,
                custom_device::BackendDeviceHandle,
                device_info::{DeviceInfo, DeviceInfoBuilder},
                device_type::DeviceType,
            },
            logging::LogRef,
        };
        struct Period512;
        impl CustomBackend for Period512 {
            type Context = ();
            type Device<'a> = std::sync::atomic::AtomicBool;
            fn init_context(_: Option<&LogRef>) -> MaResult<()> {
                Ok(())
            }
            fn init_device<'a>(
                _: BackendDeviceHandle<'a, Self>,
                _: BackendDeviceConfig,
                playback: Option<&mut DeviceDescriptor>,
                capture: Option<&mut DeviceDescriptor>,
                _: Option<&LogRef>,
            ) -> MaResult<Self::Device<'a>> {
                for descriptor in [playback, capture].into_iter().flatten() {
                    descriptor.period_size_frames = 512;
                    descriptor.period_count = 2;
                    descriptor.channels = Some(1);
                    descriptor.sample_rate = Some(SampleRate::Sr48000);
                }
                Ok(false.into())
            }
            fn device_start(
                device: &BackendDeviceHandle<'_, Self>,
                _: Option<&LogRef>,
            ) -> MaResult<()> {
                device
                    .backend_device()
                    .unwrap()
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            // The test calls get_info after startup to drive the backend synchronously.
            fn device_get_info<'a>(
                device: BackendDeviceHandle<'a, Self>,
                _: &'a (),
                _: DeviceType,
                _: Option<&LogRef>,
            ) -> MaResult<DeviceInfo> {
                let info = DeviceInfoBuilder::from_name("period-512")?.build();
                if !device.backend_device().is_some_and(|started| {
                    started.swap(false, std::sync::atomic::Ordering::Relaxed)
                }) {
                    return Ok(info);
                }
                for period in 0..15 {
                    let input = std::array::from_fn::<_, 512, _>(|i| {
                        (period * 512 + i + 1) as f32 / 8192.0
                    });
                    device.handle_backend_data_callback::<f32, f32>(
                        Some(&mut [0.0; 512]),
                        Some(&input),
                    )?;
                }
                // Flush any ramp samples still buffered by the duplex adapter.
                for _ in 0..4 {
                    device.handle_backend_data_callback::<f32, f32>(
                        Some(&mut [0.0; 512]),
                        Some(&[0.0; 512]),
                    )?;
                }
                Ok(info)
            }
            fn device_stop(_: &BackendDeviceHandle<'_, Self>, _: Option<&LogRef>) -> MaResult<()> {
                Ok(())
            }
        }
        let (send, recv) = std::sync::mpsc::channel();
        let mut device = duplex_device()
            .custom_backend::<Period512>([Backend::Custom])
            .with_callback(move |_, output, input| {
                output.fill(0.0);
                send.send(input.to_vec()).unwrap();
            })?;
        device.device_start()?;
        device.get_info(DeviceType::Playback)?;
        let mut samples = Vec::new();
        for block in recv.try_iter() {
            assert_eq!(block.len(), BLOCK);
            samples.extend(block);
        }
        // Ignore startup and drain silence; a gap within the ramp must fail.
        assert!(
            samples
                .into_iter()
                .skip_while(|x| *x == 0.0)
                .take_while(|x| *x != 0.0)
                .eq((1..=15 * 512).map(|i| i as f32 / 8192.0))
        );
        Ok(())
    }
    #[test]
    fn rendered_speech_reduces_delayed_echo() -> Result<()> {
        let mut aec = capture_processor(true, false);
        let mut baseline = capture_processor(false, false);
        let speech: Vec<_> = phrase(0.6).flatten().collect();
        let mut energy = [0.0; 2];
        for block in 0..600 {
            let render: Block = std::array::from_fn(|i| speech[(block * BLOCK + i) % speech.len()]);
            let mic: Block = std::array::from_fn(|i| {
                if block < 4 {
                    0.
                } else {
                    0.45 * speech[((block - 4) * BLOCK + i) % speech.len()]
                }
            });
            aec.process_render_f32(&[&render], &mut [&mut [0.; BLOCK]])?;
            for (processor, sum) in [&mut aec, &mut baseline].into_iter().zip(&mut energy) {
                let mut clean = [0.; BLOCK];
                processor.process_capture_f32(&[&mic], &mut [&mut clean])?;
                if block >= 400 {
                    *sum += clean.iter().map(|x| x * x).sum::<f32>();
                }
            }
        }
        assert!(
            energy[0] < energy[1] * 0.25,
            "residual echo energy: {energy:?}"
        );
        Ok(())
    }
    #[test]
    fn mixed_opus_durations_follow_the_rtp_clock() -> Result<()> {
        let mut packets = BTreeMap::new();
        let mut encoder = voice_encoder()?;
        let mut at = 23_009; // RTP time need not be aligned to a mixer frame.
        for count in [480, 480, 1920] {
            let mut data = [0; 1200];
            let sine: Vec<_> = (0..count).map(|i| (i as f32 * 0.04).sin() * 0.2).collect();
            let n = encoder.encode(&sine, count, &mut data)?;
            packets.insert(at, Bytes::copy_from_slice(&data[..n]));
            at += count as u64;
        }
        let mut jitter = Jitter::default();
        let mut voice = Playout::new()?;
        for _ in 0..3 {
            let mut parts = Vec::new();
            let mut samples = voice.buffered.len();
            while samples < FRAME {
                let part = jitter.packet(&mut packets).expect("complete packet");
                assert!(!part.0.is_empty(), "unexpected packet loss");
                samples += part.1;
                parts.push(part);
            }
            assert!(speaking(&voice.render(&parts).expect("20 ms of speech")));
        }
        assert!(voice.buffered.is_empty() && packets.is_empty());
        assert_eq!(jitter.next, Some(at));
        Ok(())
    }
    #[test]
    fn a_single_late_packet_does_not_restart_playout() -> Result<()> {
        let samples = std::array::from_fn::<_, FRAME, _>(|i| (i as f32 * 0.11).sin() * 0.2);
        let mut encoder = OpusEncoder::new(48_000, 1, Application::Voip)?;
        let mut buffer = [0; 1192];
        let mut encoded = Vec::new();
        for _ in 0..5 {
            let size = encoder.encode(&samples, FRAME, &mut buffer)?;
            encoded.push(Bytes::copy_from_slice(&buffer[..size]));
        }
        let mut packets = BTreeMap::from([(0, encoded[0].clone()), (960, encoded[1].clone())]);
        let mut voice = Playout::new()?;
        let mut jitter = Jitter::default();
        let mut frame = |packets: &mut _| voice.render(&[jitter.packet(packets)?]);
        assert!(frame(&mut packets).is_some());
        assert!(frame(&mut packets).is_some());
        assert!(speaking(
            &frame(&mut packets).expect("packet loss concealment")
        ));
        packets.insert(1920, encoded[2].clone()); // too late; never replay it
        packets.insert(2880, encoded[3].clone());
        assert!(frame(&mut packets).is_some());
        assert!(packets.is_empty());
        for _ in 0..3 {
            assert!(frame(&mut packets).is_some());
        }
        assert!(frame(&mut packets).is_none());
        Ok(())
    }

    #[test]
    fn rtc_delivers_opus_after_a_gap_in_time_for_playout() -> Result<()> {
        use anyhow::Context;
        use str0m::{
            Candidate, Event, Input, Output, Rtc,
            media::{Direction, MediaKind},
            net::Receive,
            rtp::RtpWrite,
        };

        let mut packets = BTreeMap::new();
        let mut advance = |sender: &mut Rtc, receiver: &mut Rtc, now| -> Result<()> {
            sender.handle_input(Input::Timeout(now))?;
            receiver.handle_input(Input::Timeout(now))?;
            let mut transfer = |from: &mut Rtc, to: &mut Rtc| -> Result<()> {
                loop {
                    match from.poll_output()? {
                        Output::Timeout(_) => return Ok(()),
                        Output::Transmit(tx) => {
                            let packet =
                                Receive::new(tx.proto, tx.source, tx.destination, &tx.contents)?;
                            to.handle_input(Input::Receive(now, packet))?;
                        }
                        Output::Event(Event::MediaData(data)) => {
                            packets.insert(data.time.numer(), Bytes::from_owner(data.data));
                        }
                        _ => {}
                    }
                }
            };
            transfer(sender, receiver)?;
            transfer(receiver, sender)
        };

        let mut now = Instant::now();
        let (mut sender, mut receiver) = (crate::peer::new_rtc(now), crate::peer::new_rtc(now));
        for (rtc, port) in [(&mut sender, 10000), (&mut receiver, 10001)] {
            rtc.add_local_candidate(Candidate::host(([127, 0, 0, 1], port).into(), "udp")?)
                .context("invalid test candidate")?;
        }
        let mut offer = sender.sdp_api();
        let mid = offer.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let (offer, pending) = offer.apply().context("missing audio offer")?;
        let answer = receiver.sdp_api().accept_offer(offer)?;
        sender.sdp_api().accept_answer(pending, answer)?;
        for _ in 0..300 {
            if sender.is_connected() && receiver.is_connected() {
                break;
            }
            now += Duration::from_millis(10);
            advance(&mut sender, &mut receiver, now)?;
        }
        assert!(sender.is_connected() && receiver.is_connected());

        let pt = sender
            .writer(mid)
            .context("missing audio stream")?
            .payload_params()
            .next()
            .context("missing Opus")?
            .pt();
        // Skip an RTP sequence number to simulate one lost 20 ms packet.
        for index in [0u32, 1, 3] {
            sender
                .direct_api()
                .stream_tx_by_mid(mid, None)
                .context("missing RTP stream")?
                .write_rtp(RtpWrite::new(
                    pt,
                    u64::from(10 + index).into(),
                    index * FRAME as u32,
                    now,
                    [0xf8, 0xff, 0xfe],
                ));
            for _ in 0..20 {
                now += Duration::from_millis(1);
                advance(&mut sender, &mut receiver, now)?;
            }
        }

        let first = *packets.keys().next().context("no Opus received")?;
        assert!(
            packets.contains_key(&(first + 3 * FRAME as u64)),
            "str0m held audio after a single lost packet: {:?}",
            packets.keys().collect::<Vec<_>>()
        );
        let mut jitter = Jitter::default();
        let mut playout = Playout::new()?;
        for concealed in [false, false, true, false] {
            let part = jitter
                .packet(&mut packets)
                .context("missing playout frame")?;
            assert_eq!(part.0.is_empty(), concealed);
            assert!(playout.render(&[part]).is_some());
        }
        Ok(())
    }

    #[test]
    fn speech_survives_opus_round_trip() {
        let samples = std::array::from_fn::<_, FRAME, _>(|i| (i as f32 * 0.11).sin() * 0.2);
        let mut encoder = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        let mut decoder = Playout::new().unwrap().decoder;
        let mut packet = [0; 1192];
        let size = encoder.encode(&samples, FRAME, &mut packet).unwrap();
        let mut decoded = [0.0; FRAME];
        assert_eq!(
            decoder
                .decode(&packet[..size], FRAME, &mut decoded)
                .unwrap(),
            FRAME
        );
        assert!(speaking(&decoded));
    }
}
