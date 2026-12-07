(function () {
    'use strict';

    // ============================================================
    // DJ Live Mic — Browser-to-VBAN streaming via WebSocket
    // ============================================================

    const SAMPLE_RATE = parseInt(document.body.dataset.sampleRate || '48000', 10) || 48000;
    const WS_PATH = `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws/dj`;

    let ws = null;
    let audioCtx = null;
    let micStream = null;
    let captureNode = null;
    let analyser = null;
    let gainNode = null;
    let isStreaming = false;
    let startTime = 0;
    let durationTimer = null;
    let animFrameId = null;

    // ---- UI refs ----
    const btnGoLive = document.getElementById('btn-go-live');
    const statusPill = document.getElementById('status-pill');
    const levelFill = document.getElementById('level-fill');
    const levelDb = document.getElementById('level-db');
    const gainSlider = document.getElementById('gain-slider');
    const gainDisplay = document.getElementById('gain-display');
    const durationDisp = document.getElementById('duration-display');
    const errorBox = document.getElementById('error-box');
    const canvas = document.getElementById('visualizer');
    const canvasCtx = canvas ? canvas.getContext('2d') : null;

    if (btnGoLive) {
        btnGoLive.addEventListener('click', toggleStream);
    }

    if (gainSlider) {
        gainSlider.addEventListener('input', () => {
            const pct = parseInt(gainSlider.value, 10);
            gainDisplay.textContent = `${pct}%`;
            if (gainNode) {
                gainNode.gain.value = pct / 100;
            }
        });
    }

    async function toggleStream() {
        if (isStreaming) {
            stopStream();
        } else {
            await startStream();
        }
    }

    async function startStream() {
        hideError();
        try {
            // 1. Get mic permission
            micStream = await navigator.mediaDevices.getUserMedia({
                audio: {
                    channelCount: { ideal: 2 },
                    sampleRate: { ideal: SAMPLE_RATE },
                    echoCancellation: false,
                    noiseSuppression: false,
                    autoGainControl: false,
                }
            });

            // 2. Set up Web Audio pipeline
            const AudioCtx = window.AudioContext || window.webkitAudioContext;
            audioCtx = new AudioCtx({ sampleRate: SAMPLE_RATE });
            if (audioCtx.state === 'suspended') {
                await audioCtx.resume();
            }
            const source = audioCtx.createMediaStreamSource(micStream);

            // Gain
            gainNode = audioCtx.createGain();
            gainNode.gain.value = parseInt(gainSlider.value, 10) / 100;

            // Analyser for visualizer
            analyser = audioCtx.createAnalyser();
            analyser.fftSize = 256;

            // Capture raw stereo s16le PCM via AudioWorklet (with legacy ScriptProcessor fallback)
            if (audioCtx.audioWorklet && typeof AudioWorkletNode !== 'undefined') {
                await audioCtx.audioWorklet.addModule('/static/js/dj_pcm_processor.js');
                captureNode = new AudioWorkletNode(audioCtx, 'pcm-capture-processor', {
                    numberOfInputs: 1,
                    numberOfOutputs: 1,
                    channelCount: 2,
                    channelCountMode: 'explicit',
                });
                captureNode.port.onmessage = (event) => {
                    if (!isStreaming || !ws || ws.readyState !== WebSocket.OPEN) return;
                    const payload = event.data;
                    if (payload && payload.buffer) {
                        ws.send(payload.buffer);
                    }
                    if (payload && typeof payload.rms === 'number') {
                        updateLevelMeterFromRms(payload.rms);
                    }
                };
            } else {
                const createScriptProcessor = audioCtx.createScriptProcessor || audioCtx.createJavaScriptNode;
                if (!createScriptProcessor) {
                    throw new Error('Neither AudioWorklet nor ScriptProcessor is supported in this browser.');
                }
                captureNode = createScriptProcessor.call(audioCtx, 256, 2, 2);
                captureNode.onaudioprocess = onAudioProcess;
            }

            // Connect: source -> gain -> analyser -> captureNode -> muteNode -> destination
            const muteNode = audioCtx.createGain();
            muteNode.gain.value = 0;

            source.connect(gainNode);
            gainNode.connect(analyser);
            analyser.connect(captureNode);
            captureNode.connect(muteNode);
            muteNode.connect(audioCtx.destination);

            // 3. Open WebSocket
            ws = new WebSocket(WS_PATH);
            ws.binaryType = 'arraybuffer';

            ws.onopen = () => {
                isStreaming = true;
                startTime = Date.now();
                setUI(true);
                startDurationTimer();
                startVisualizer();
            };

            ws.onclose = (e) => {
                if (e.code === 4409) {
                    showError(e.reason || 'Another DJ is already live.');
                } else if (e.code === 4401) {
                    showError('Session expired. Please log in again.');
                }
                stopStream();
            };

            ws.onerror = () => {
                showError('WebSocket connection failed.');
                stopStream();
            };
        } catch (err) {
            if (err && err.name === 'NotAllowedError') {
                showError('Microphone permission denied. Please allow mic access and try again.');
            } else if (err && err.name === 'NotFoundError') {
                showError('No microphone found. Please connect a mic and try again.');
            } else {
                showError('Could not start stream: ' + (err ? err.message : String(err)));
            }
            stopStream();
        }
    }

    function onAudioProcess(e) {
        if (!isStreaming || !ws || ws.readyState !== WebSocket.OPEN) return;

        const left = e.inputBuffer.getChannelData(0);
        const right = e.inputBuffer.numberOfChannels > 1
            ? e.inputBuffer.getChannelData(1)
            : left;

        // Interleave L/R into s16le PCM
        const len = left.length;
        const buffer = new ArrayBuffer(len * 4);
        const view = new DataView(buffer);

        for (let i = 0; i < len; i++) {
            const l = Math.max(-1, Math.min(1, left[i]));
            const r = Math.max(-1, Math.min(1, right[i]));
            view.setInt16(i * 4, l < 0 ? l * 0x8000 : l * 0x7FFF, true);
            view.setInt16(i * 4 + 2, r < 0 ? r * 0x8000 : r * 0x7FFF, true);
        }

        ws.send(buffer);
        updateLevelMeter(left);
    }

    function stopStream() {
        isStreaming = false;

        if (ws) {
            ws.onclose = null;
            ws.onerror = null;
            if (ws.readyState <= WebSocket.OPEN) {
                ws.close();
            }
            ws = null;
        }

        if (captureNode) {
            if (captureNode.port) {
                captureNode.port.onmessage = null;
                captureNode.port.close();
            }
            if ('onaudioprocess' in captureNode) {
                captureNode.onaudioprocess = null;
            }
            captureNode.disconnect();
            captureNode = null;
        }
        if (gainNode) {
            gainNode.disconnect();
            gainNode = null;
        }
        if (analyser) {
            analyser.disconnect();
            analyser = null;
        }
        if (audioCtx) {
            audioCtx.close().catch(() => {});
            audioCtx = null;
        }
        if (micStream) {
            micStream.getTracks().forEach(t => t.stop());
            micStream = null;
        }

        clearInterval(durationTimer);
        durationTimer = null;
        cancelAnimationFrame(animFrameId);
        animFrameId = null;
        setUI(false);
    }

    function setUI(live) {
        if (live) {
            btnGoLive.textContent = '⏹️ Stop';
            btnGoLive.classList.add('dj-btn-stop');
            statusPill.textContent = 'LIVE';
            statusPill.className = 'pill dj-pill-on';
        } else {
            btnGoLive.textContent = '🎙️ Go Live';
            btnGoLive.classList.remove('dj-btn-stop');
            statusPill.textContent = 'OFFLINE';
            statusPill.className = 'pill dj-pill-off';
            levelFill.style.width = '0%';
            levelDb.textContent = '-∞ dB';
            durationDisp.textContent = '00:00';
            clearCanvas();
        }
    }

    function showError(msg) {
        errorBox.textContent = msg;
        errorBox.style.display = 'block';
    }

    function hideError() {
        errorBox.style.display = 'none';
    }

    function startDurationTimer() {
        durationTimer = setInterval(() => {
            const elapsed = Math.floor((Date.now() - startTime) / 1000);
            const m = String(Math.floor(elapsed / 60)).padStart(2, '0');
            const s = String(elapsed % 60).padStart(2, '0');
            durationDisp.textContent = `${m}:${s}`;
        }, 1000);
    }

    function updateLevelMeter(channelData) {
        let sum = 0;
        for (let i = 0; i < channelData.length; i++) {
            sum += channelData[i] * channelData[i];
        }
        updateLevelMeterFromRms(Math.sqrt(sum / channelData.length));
    }

    function updateLevelMeterFromRms(rms) {
        const db = 20 * Math.log10(Math.max(rms, 1e-10));
        const pct = Math.min(100, Math.max(0, ((db + 60) / 60) * 100));

        levelFill.style.width = `${pct}%`;
        levelDb.textContent = db > -60 ? `${db.toFixed(1)} dB` : '-∞ dB';

        if (pct > 85) {
            levelFill.style.background = 'var(--accent-red)';
        } else if (pct > 60) {
            levelFill.style.background = 'var(--accent-yellow)';
        } else {
            levelFill.style.background = 'var(--accent-green)';
        }
    }

    function startVisualizer() {
        function draw() {
            if (!analyser || !canvas || !canvasCtx) return;
            animFrameId = requestAnimationFrame(draw);

            const bufferLength = analyser.frequencyBinCount;
            const dataArray = new Uint8Array(bufferLength);
            analyser.getByteTimeDomainData(dataArray);

            canvas.width = canvas.parentElement.clientWidth;
            canvas.height = 120;

            canvasCtx.fillStyle = 'rgba(10, 10, 13, 0.85)';
            canvasCtx.fillRect(0, 0, canvas.width, canvas.height);

            canvasCtx.lineWidth = 2;
            canvasCtx.strokeStyle = '#1db954';
            canvasCtx.beginPath();

            const sliceWidth = canvas.width / bufferLength;
            let x = 0;

            for (let i = 0; i < bufferLength; i++) {
                const v = dataArray[i] / 128.0;
                const y = (v * canvas.height) / 2;

                if (i === 0) canvasCtx.moveTo(x, y);
                else canvasCtx.lineTo(x, y);

                x += sliceWidth;
            }

            canvasCtx.lineTo(canvas.width, canvas.height / 2);
            canvasCtx.stroke();
        }
        draw();
    }

    function clearCanvas() {
        if (!canvas || !canvasCtx) return;
        canvas.width = canvas.parentElement.clientWidth;
        canvas.height = 120;
        canvasCtx.fillStyle = 'rgba(10, 10, 13, 1)';
        canvasCtx.fillRect(0, 0, canvas.width, canvas.height);

        canvasCtx.strokeStyle = 'rgba(255,255,255,0.06)';
        canvasCtx.beginPath();
        canvasCtx.moveTo(0, canvas.height / 2);
        canvasCtx.lineTo(canvas.width, canvas.height / 2);
        canvasCtx.stroke();
    }

    window.addEventListener('load', () => {
        clearCanvas();
        loadDjSoundboard();
    });
    window.addEventListener('resize', () => {
        if (!isStreaming) clearCanvas();
    });

    // ---- Live DJ Soundboard Pads ----
    const djSoundboardEl = document.getElementById('dj-soundboard-pads');
    const btnDjStopSfx = document.getElementById('btn-dj-stop-sfx');

    async function loadDjSoundboard() {
        if (!djSoundboardEl) return;
        try {
            const res = await fetch('/api/soundboard');
            if (!res.ok) return;
            const clips = await res.json();
            if (!Array.isArray(clips) || clips.length === 0) {
                const msg = document.createElement('span');
                msg.style.color = 'var(--text-secondary)';
                msg.style.fontSize = '0.9rem';
                msg.textContent = 'No soundboard clips uploaded yet (upload them in Admin Dashboard → Soundboard).';
                djSoundboardEl.replaceChildren(msg);
                return;
            }
            const frag = document.createDocumentFragment();
            clips.forEach((clip) => {
                const btn = document.createElement('button');
                btn.type = 'button';
                btn.className = 'btn btn-secondary btn-sm';
                btn.dataset.clipId = String(clip.id);
                btn.textContent = `${clip.emoji || '🔊'} ${clip.name || 'Clip'}`;
                frag.appendChild(btn);
            });
            djSoundboardEl.replaceChildren(frag);
        } catch (_) {}
    }

    if (djSoundboardEl) {
        djSoundboardEl.addEventListener('click', async (e) => {
            const btn = e.target.closest('button[data-clip-id]');
            if (!btn) return;
            try {
                const res = await fetch(`/api/soundboard/${encodeURIComponent(btn.dataset.clipId)}/trigger`, {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: '{}'
                });
                if (!res.ok) {
                    const data = await res.json().catch(() => ({}));
                    showError(data.detail || 'Failed to trigger soundboard clip.');
                }
            } catch (_) {
                showError('Failed to trigger soundboard clip.');
            }
        });
    }

    if (btnDjStopSfx) {
        btnDjStopSfx.addEventListener('click', async () => {
            try {
                await fetch('/api/soundboard/stop', { method: 'POST' });
            } catch (_) {}
        });
    }
})();
