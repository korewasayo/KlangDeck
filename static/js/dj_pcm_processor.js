'use strict';

// ============================================================
// AudioWorkletProcessor — Low-latency stereo s16le PCM capture
// Buffers 128-sample Web Audio quanta into 256-sample (1024 B)
// VBAN-sized stereo PCM frames off the main thread.
// ============================================================

const SAMPLES_PER_PACKET = 256;

class PcmCaptureProcessor extends AudioWorkletProcessor {
    constructor() {
        super();
        this._buffer = new ArrayBuffer(SAMPLES_PER_PACKET * 4);
        this._view = new DataView(this._buffer);
        this._offset = 0;
        this._sumSquares = 0;
    }

    process(inputs) {
        const input = inputs[0];
        if (!input || input.length === 0) {
            return true;
        }

        const left = input[0];
        if (!left || left.length === 0) {
            return true;
        }
        const right = input.length > 1 && input[1] ? input[1] : left;

        for (let i = 0; i < left.length; i++) {
            const l = Math.max(-1, Math.min(1, left[i]));
            const r = Math.max(-1, Math.min(1, right[i]));
            const byteIdx = this._offset * 4;
            this._view.setInt16(byteIdx, l < 0 ? l * 0x8000 : l * 0x7FFF, true);
            this._view.setInt16(byteIdx + 2, r < 0 ? r * 0x8000 : r * 0x7FFF, true);
            this._sumSquares += l * l;
            this._offset++;

            if (this._offset === SAMPLES_PER_PACKET) {
                const rms = Math.sqrt(this._sumSquares / SAMPLES_PER_PACKET);
                const finished = this._buffer;
                this._buffer = new ArrayBuffer(SAMPLES_PER_PACKET * 4);
                this._view = new DataView(this._buffer);
                this._offset = 0;
                this._sumSquares = 0;
                this.port.postMessage({ buffer: finished, rms }, [finished]);
            }
        }

        return true;
    }
}

registerProcessor('pcm-capture-processor', PcmCaptureProcessor);
