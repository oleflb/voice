use sonora::{
    AudioProcessing, Config, StreamConfig,
    config::{
        EchoCanceller, GainController2, NoiseSuppression, NoiseSuppressionLevel,
        TransparentModeType,
    },
};

use sonora_agc2::vad_wrapper::VoiceActivityDetectorWrapper;
use voice_playback::{BLOCK, FRAME};

pub struct SpeechDetector(VoiceActivityDetectorWrapper);

impl SpeechDetector {
    pub fn new() -> Self {
        Self(VoiceActivityDetectorWrapper::new(
            sonora_simd::detect_backend(),
            48_000,
        ))
    }

    pub fn is_speech(&mut self, frame: &[f32; FRAME]) -> bool {
        // Analyze both 10 ms halves, in the 16-bit PCM units Sonora expects.
        let [a, b] = frame.as_chunks::<BLOCK>().0 else {
            unreachable!()
        };
        let first = self.0.analyze(&a.map(|x| x * 32768.0));
        let second = self.0.analyze(&b.map(|x| x * 32768.0));
        first.max(second) >= 0.5
    }
}

pub fn capture_processor(echo_cancellation: bool, adaptive_gain: bool) -> AudioProcessing {
    let format = StreamConfig::new(48_000, 1);
    AudioProcessing::builder()
        .capture_config(format)
        .render_config(format)
        .config(Config {
            echo_canceller: echo_cancellation.then(|| EchoCanceller {
                transparent_mode: TransparentModeType::Hmm,
                ..Default::default()
            }),
            noise_suppression: Some(NoiseSuppression {
                level: NoiseSuppressionLevel::Low,
                ..Default::default()
            }),
            gain_controller2: adaptive_gain.then(|| GainController2 {
                adaptive_digital: Some(Default::default()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .build()
}
