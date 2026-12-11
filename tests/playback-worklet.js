import { Playback } from "../web/playback.js";

// Offline rendering can outrun messages from the main thread. Deliver slider
// and disconnect events on the render thread at known sample boundaries.
class PlaybackFixture extends Playback {
  constructor(options) {
    super(options);
    const { volumes, reuseSlot } = options.processorOptions;
    this.reuseSlot = reuseSlot;
    volumes.forEach((volume, slot) => this.setVolume(slot, volume));
  }

  setVolume(slot, volume) {
    this.port.dispatchEvent(new MessageEvent("message", { data: { slot, volume } }));
  }

  process(inputs, outputs) {
    if (this.reuseSlot && currentFrame === 512) {
      this.setVolume(0, -1);
      this.setVolume(0, 2);
    }
    return super.process(inputs, outputs);
  }
}
registerProcessor("playback-fixture", PlaybackFixture);
