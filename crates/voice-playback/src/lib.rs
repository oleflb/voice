pub const BLOCK: usize = 480;
pub const FRAME: usize = BLOCK * 2;

/// Add a decoded participant at the listener's chosen linear gain. Leave headroom
/// decisions to the final limiter: overlapping samples may sum above full scale.
pub fn mix_voice(mix: &mut [f32; FRAME], voice: &[f32; FRAME], volume: f32) {
    for (out, sample) in mix.iter_mut().zip(voice) {
        *out += sample * volume;
    }
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0_f32, |p, x| p.max(x.abs()))
}

pub fn limit_mix(mix: &mut [f32; FRAME], master: f32, gain: &mut f32) {
    // Use the buffered frame as lookahead. Attenuate the mix instead of clipping peaks.
    // Leave half a dB for peaks between samples on playback.
    let safe = 0.944 / (peak(mix) * master).max(0.944);
    let start = gain.min(safe);
    *gain = start + (safe - start) * 0.1;
    for (i, x) in mix.iter_mut().enumerate() {
        *x *= master * (start + (*gain - start) * ((i + 1) as f32 / FRAME as f32));
    }
}

#[cfg(target_arch = "wasm32")]
mod worklet;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn participant_gain_is_linear_and_additive() {
        for volume in [0., 0.5, 1., 2.] {
            let mut mix = [0.125; FRAME];
            mix_voice(&mut mix, &[-0.75; FRAME], volume);
            assert_eq!(mix, [0.125 - 0.75 * volume; FRAME]);
        }
    }

    #[test]
    fn overlapping_peaks_are_attenuated_without_flattening() {
        let mut mix = [0.5; FRAME];
        mix[0] = -2.0;
        let mut gain = 1.0;
        limit_mix(&mut mix, 2.0, &mut gain);
        assert_eq!((mix[0], mix[1]), (-0.944, 0.236));
        limit_mix(&mut [0.; FRAME], 2., &mut gain);
        assert!(gain > 0.25 && gain < 1.0);
    }
}
