// Reblock Web Audio's render quanta into the same 20 ms mono frames as the TUI.
export class Playback extends AudioWorkletProcessor {
  constructor({ processorOptions: { module }, numberOfInputs }) {
    super();
    this.dsp = new WebAssembly.Instance(module).exports;
    const frame = this.dsp.frame_size();
    this.pcm = new Float32Array(this.dsp.memory.buffer, this.dsp.pcm(), frame);
    this.frames = Array.from({ length: numberOfInputs }, () => new Float32Array(frame));
    this.mix = new Float32Array(frame);
    this.volumes = new Float32Array(numberOfInputs).fill(-1);
    this.cursor = 0;
    this.port.onmessage = ({ data: { slot, volume } }) => {
      if (volume < 0) {
        this.frames[slot].fill(0);
      }
      this.volumes[slot] = volume;
    };
  }

  process(inputs, [output]) {
    const out = output[0];
    for (let i = 0; i < out.length; i++) {
      out[i] = this.mix[this.cursor];
      for (let s = 0; s < inputs.length; s++) {
        if (this.volumes[s] >= 0) this.frames[s][this.cursor] = inputs[s][0]?.[i] ?? 0;
      }
      if (++this.cursor === this.mix.length) {
        this.cursor = 0;
        for (let s = 0; s < inputs.length; s++) {
          if (this.volumes[s] < 0) continue;
          this.pcm.set(this.frames[s]);
          this.dsp.add_voice(this.volumes[s]);
        }
        this.dsp.finish_mix();
        this.mix.set(this.pcm);
      }
    }
    return true;
  }
}
registerProcessor("voice-playback", Playback);
