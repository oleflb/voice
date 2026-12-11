//! Native receive path. The network task hands off packets in arrival order;
//! only the audio worker owns and clocks NetEq. Browsers do this in WebRTC.
use neteq::{
    AudioFrame, Config, NetEq, OutputSpeechType, RtpHeader, RtpPacketInfo, SdpAudioFormat,
};
use std::{sync::Arc, time::Instant};
use str0m::media::MediaData;
use voice_playback::BLOCK;

pub struct ReceivedAudio {
    pub header: RtpHeader,
    pub arrived: Instant,
    pub data: Arc<[u8]>,
}

impl From<MediaData> for ReceivedAudio {
    fn from(m: MediaData) -> Self {
        Self {
            header: RtpHeader {
                payload_type: *m.pt,
                sequence_number: m.seq_range.start().as_u16(),
                timestamp: m.time.numer() as u32,
                marker_bit: m.audio_start_of_talk_spurt,
                // MediaData abstracts the SSRC. Each peer stream has a separate
                // NetEq instance, replaced on a new stream generation.
                ssrc: 1,
            },
            arrived: m.network_time,
            data: m.data,
        }
    }
}

pub(super) struct Receiver {
    neteq: NetEq,
    payload_type: Option<u8>,
    frame: AudioFrame,
}

impl Receiver {
    pub fn new() -> Self {
        Self {
            neteq: NetEq::builder(Config {
                enable_muted_state: true,
                ..Default::default()
            })
            .build(),
            payload_type: None,
            frame: AudioFrame::new(),
        }
    }

    pub fn insert(&mut self, packet: ReceivedAudio) {
        use neteq::api::clock::{Clock, SystemClock};
        let pt = packet.header.payload_type;
        if self.payload_type != Some(pt) {
            // RFC 7587 signals opus/48000/2 even for a mono decoder.
            self.neteq
                .register_payload_type(i32::from(pt), &SdpAudioFormat::new("opus", 48000, 2));
            self.payload_type = Some(pt);
        }
        let arrived = SystemClock.current_time_us() - packet.arrived.elapsed().as_micros() as i64;
        let info = RtpPacketInfo::new(&packet.header, Some(arrived));
        // A bad or duplicate packet must not stop other speakers or the device.
        let _ = self.neteq.insert_packet(&packet.header, &packet.data, info);
    }

    /// Always fill exactly one device block. Concealment is audible but must
    /// not count as new speech in the participants list.
    pub fn render(&mut self, out: &mut [f32]) -> bool {
        if self.neteq.get_audio(&mut self.frame, None).is_err()
            || self.frame.muted()
            || self.frame.data().len() != BLOCK
        {
            out.fill(0.);
            return false;
        }
        for (out, &sample) in out.iter_mut().zip(self.frame.data()) {
            *out = f32::from(sample) / 32768.;
        }
        self.frame.speech_type == OutputSpeechType::NormalSpeech
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voice_playback::FRAME;

    #[test]
    fn playout_adapts_to_recurring_late_packets_without_permanent_clean_link_delay()
    -> anyhow::Result<()> {
        let mut encoder = super::super::voice_encoder()?;
        let samples: [f32; FRAME] = std::array::from_fn(|i| (i as f32 * 0.04).sin() * 0.2);
        let mut encoded = [0; 1200];
        let size = encoder.encode(&samples, FRAME, &mut encoded)?;
        let payload = Arc::<[u8]>::from(&encoded[..size]);
        for jitter in [false, true] {
            let mut receiver = Receiver::new();
            // Start clean; then delay three 20 ms frames by 45 ms once per second.
            // Keep arrival order (including reordering) and clock playout independently.
            let mut arrivals: Vec<_> = (0..1000u32)
                .map(|i| {
                    let late = jitter && i >= 100 && (20..23).contains(&(i % 50));
                    (20 * i + if late { 45 } else { 0 }, i)
                })
                .collect();
            arrivals.sort_unstable();
            let mut arrivals = arrivals.into_iter().peekable();
            let mut at_warmup = 0;
            let mut clean_delay = 0;
            for tick in 0..2000 {
                while arrivals.peek().is_some_and(|(ms, _)| *ms <= tick * 10) {
                    let (_, i) = arrivals.next().unwrap();
                    receiver.insert(ReceivedAudio {
                        header: RtpHeader {
                            payload_type: 111,
                            sequence_number: i as u16,
                            timestamp: i * FRAME as u32,
                            ssrc: 1,
                            marker_bit: i == 0,
                        },
                        arrived: Instant::now(),
                        data: payload.clone(),
                    });
                }
                receiver.render(&mut [0.; BLOCK]);
                if tick == 199 {
                    clean_delay = receiver.neteq.target_delay_ms();
                }
                if tick == 799 {
                    at_warmup = receiver.neteq.lifetime_statistics().concealed_samples;
                }
            }
            let concealed = receiver.neteq.lifetime_statistics().concealed_samples - at_warmup;
            let target = receiver.neteq.target_delay_ms();
            eprintln!(
                "jitter={jitter}: concealed {concealed} samples in final 12 s; target {clean_delay} -> {target} ms"
            );
            assert!(arrivals.next().is_none());
            if jitter {
                assert!(concealed < FRAME as u64 * 3);
                assert!(target > clean_delay);
            } else {
                assert_eq!(concealed, 0);
                assert!(target <= clean_delay);
            }
        }
        Ok(())
    }
}
