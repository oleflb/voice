use super::{FRAME, limit_mix, mix_voice};
use std::cell::RefCell;

// Each call has its own WASM instance on the audio thread. Only this PCM frame crosses into JS.
thread_local! {
    static PCM: RefCell<[f32; FRAME]> = const { RefCell::new([0.; FRAME]) };
    static MIX: RefCell<[f32; FRAME]> = const { RefCell::new([0.; FRAME]) };
    static GAIN: RefCell<f32> = const { RefCell::new(1.) };
}

#[unsafe(no_mangle)]
pub extern "C" fn frame_size() -> usize {
    FRAME
}

#[unsafe(no_mangle)]
pub extern "C" fn pcm() -> *mut f32 {
    PCM.with(|frame| frame.as_ptr().cast())
}

#[unsafe(no_mangle)]
pub extern "C" fn add_voice(volume: f32) {
    PCM.with_borrow(|frame| MIX.with_borrow_mut(|mix| mix_voice(mix, frame, volume)));
}

#[unsafe(no_mangle)]
pub extern "C" fn finish_mix() {
    MIX.with_borrow_mut(|mix| {
        GAIN.with_borrow_mut(|gain| limit_mix(mix, 1., gain));
        PCM.with_borrow_mut(|frame| frame.copy_from_slice(mix));
        mix.fill(0.);
    });
}
