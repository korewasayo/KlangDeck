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
    let monitorGainNode = null;
    let opusRecorder = null;
    let opusDestNode = null;
    let opusSendChain = Promise.resolve();
    let activeCodec = 'pcm';
    let isConnecting = false;
    let isStreaming = false;
    let isLiveOnAir = false;
    let isQueued = false;
    let isPreviewing = false;
    let startTime = 0;
    let durationTimer = null;
    let animFrameId = null;

    // ---- UI refs ----
    const btnGoLive = document.getElementById('btn-go-live');
    const btnMicPreview = document.getElementById('btn-mic-preview');
    const btnPassMic = document.getElementById('btn-pass-mic');
    const chkMicMonitor = document.getElementById('chk-mic-monitor');
    const monitorSlider = document.getElementById('monitor-slider');
    const monitorDisplay = document.getElementById('monitor-display');
    const djOnAirLine = document.getElementById('dj-on-air-line');
    const djQueueLine = document.getElementById('dj-queue-line');
    const codecSelect = document.getElementById('codec-select');
    const formatDisplay = document.getElementById('format-display');
    const statusPill = document.getElementById('status-pill');
    const levelFill = document.getElementById('level-fill');
    const levelDb = document.getElementById('level-db');
    const gainSlider = document.getElementById('gain-slider');
    const gainDisplay = document.getElementById('gain-display');
    const durationDisp = document.getElementById('duration-display');
    const errorBox = document.getElementById('error-box');
    const canvas = document.getElementById('visualizer');
    const canvasCtx = canvas ? canvas.getContext('2d') : null;

    function browserSupportsOpusRecorder() {
        return typeof MediaRecorder !== 'undefined'
            && typeof MediaRecorder.isTypeSupported === 'function'
            && MediaRecorder.isTypeSupported('audio/webm;codecs=opus');
    }

    function refreshFormatLabel() {
        const chosen = codecSelect ? codecSelect.value : 'pcm';
        if (formatDisplay) {
            formatDisplay.textContent = chosen === 'opus'
                ? 'Opus WebM · ~96 kbps'
                : 'PCM s16le · Stereo';
        }
    }

    if (codecSelect) {
        if (!browserSupportsOpusRecorder()) {
            codecSelect.value = 'pcm';
            const opusOpt = codecSelect.querySelector('option[value="opus"]');
            if (opusOpt) opusOpt.disabled = true;
        }
        refreshFormatLabel();
        codecSelect.addEventListener('change', refreshFormatLabel);
    }

    if (btnGoLive) {
        btnGoLive.addEventListener('click', toggleStream);
    }
    if (btnMicPreview) {
        btnMicPreview.addEventListener('click', togglePreview);
    }
    if (btnPassMic) {
        btnPassMic.addEventListener('click', passMicToNext);
    }

    function applyMonitorGain() {
        const enabled = Boolean(chkMicMonitor && chkMicMonitor.checked);
        const pct = monitorSlider ? parseInt(monitorSlider.value, 10) : 50;
        if (monitorSlider) monitorSlider.disabled = !enabled;
        if (monitorDisplay) monitorDisplay.textContent = enabled ? `${pct}%` : 'Off';
        if (monitorGainNode) {
            monitorGainNode.gain.value = enabled ? pct / 100 : 0;
        }
    }

    if (chkMicMonitor) {
        chkMicMonitor.addEventListener('change', applyMonitorGain);
    }
    if (monitorSlider) {
        monitorSlider.addEventListener('input', applyMonitorGain);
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
        if (isConnecting) return;
        if (isStreaming || isQueued) {
            stopStream();
        } else {
            if (isPreviewing) stopStream();
            await startStream();
        }
    }

    async function togglePreview() {
        if (isConnecting) return;
        if (isPreviewing) {
            stopStream();
            return;
        }
        if (isStreaming || isQueued) return;
        isConnecting = true;
        hideError();
        try {
            await initMicPipeline(false);
            isConnecting = false;
            isPreviewing = true;
            if (btnMicPreview) btnMicPreview.textContent = '⏹️ Stop Preview';
            if (statusPill) {
                statusPill.textContent = 'PREVIEW';
                statusPill.className = 'pill dj-pill-off';
            }
            startVisualizer();
        } catch (err) {
            handleMicError(err);
            stopStream();
        }
    }

    function passMicToNext() {
        if (ws && ws.readyState === WebSocket.OPEN && isLiveOnAir) {
            ws.send(JSON.stringify({ type: 'pass_mic' }));
        }
    }

    async function initMicPipeline(enableCapture) {
        micStream = await navigator.mediaDevices.getUserMedia({
            audio: {
                channelCount: { ideal: 2 },
                sampleRate: { ideal: SAMPLE_RATE },
                echoCancellation: false,
                noiseSuppression: false,
                autoGainControl: false,
            }
        });

        const AudioCtx = window.AudioContext || window.webkitAudioContext;
        audioCtx = new AudioCtx({ sampleRate: SAMPLE_RATE });
        if (audioCtx.state === 'suspended') {
            await audioCtx.resume();
        }
        const source = audioCtx.createMediaStreamSource(micStream);

        gainNode = audioCtx.createGain();
        gainNode.gain.value = parseInt(gainSlider.value, 10) / 100;

        analyser = audioCtx.createAnalyser();
        analyser.fftSize = 256;

        monitorGainNode = audioCtx.createGain();
        applyMonitorGain();

        source.connect(gainNode);
        gainNode.connect(analyser);
        gainNode.connect(monitorGainNode);
        monitorGainNode.connect(audioCtx.destination);

        if (enableCapture) {
            if (activeCodec === 'opus' && browserSupportsOpusRecorder()) {
                opusDestNode = audioCtx.createMediaStreamDestination();
                analyser.connect(opusDestNode);
            } else {
                activeCodec = 'pcm';
                if (audioCtx.audioWorklet && typeof AudioWorkletNode !== 'undefined') {
                    await audioCtx.audioWorklet.addModule('/static/js/dj_pcm_processor.js');
                    captureNode = new AudioWorkletNode(audioCtx, 'pcm-capture-processor', {
                        numberOfInputs: 1,
                        numberOfOutputs: 1,
                        channelCount: 2,
                        channelCountMode: 'explicit',
                    });
                    captureNode.port.onmessage = (event) => {
                        const payload = event.data;
                        if (payload && typeof payload.rms === 'number') {
                            updateLevelMeterFromRms(payload.rms);
                        }
                        if (!isLiveOnAir || !ws || ws.readyState !== WebSocket.OPEN) return;
                        if (payload && payload.buffer) {
                            ws.send(payload.buffer);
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

                const muteNode = audioCtx.createGain();
                muteNode.gain.value = 0;
                analyser.connect(captureNode);
                captureNode.connect(muteNode);
                muteNode.connect(audioCtx.destination);
            }
        }
    }

    function startOpusRecorderIfNeeded() {
        if (activeCodec !== 'opus' || !opusDestNode || opusRecorder) return;
        const currentWs = ws;
        opusSendChain = Promise.resolve();
        opusRecorder = new MediaRecorder(opusDestNode.stream, {
            mimeType: 'audio/webm;codecs=opus',
            audioBitsPerSecond: 96000,
        });
        opusRecorder.ondataavailable = (ev) => {
            if (!isLiveOnAir || !ws || ws !== currentWs || ws.readyState !== WebSocket.OPEN) return;
            const blob = ev.data;
            if (blob && blob.size > 0) {
                opusSendChain = opusSendChain
                    .then(() => blob.arrayBuffer())
                    .then((buf) => {
                        if (isLiveOnAir && ws === currentWs && ws.readyState === WebSocket.OPEN) {
                            ws.send(buf);
                        }
                    })
                    .catch(() => {});
            }
        };
        opusRecorder.start(40);
    }

    function handleMicError(err) {
        if (err && err.name === 'NotAllowedError') {
            showError('Microphone permission denied. Please allow mic access and try again.');
        } else if (err && err.name === 'NotFoundError') {
            showError('No microphone found. Please connect a mic and try again.');
        } else {
            showError('Could not start mic: ' + (err ? err.message : String(err)));
        }
    }

    function updateHandoverPanel(liveName, queueList) {
        if (djOnAirLine) {
            djOnAirLine.textContent = liveName ? `On Air: 🎙️ ${liveName}` : 'On Air: Nobody';
        }
        const q = Array.isArray(queueList) ? queueList : [];
        if (djQueueLine) {
            djQueueLine.textContent = q.length > 0
                ? `Handover Queue (${q.length}): ${q.map((u, idx) => `#${idx + 1} ${u.username}`).join(', ')}`
                : 'Handover Queue: Empty';
        }
        if (btnPassMic) {
            btnPassMic.style.display = (isLiveOnAir && q.length > 0) ? '' : 'none';
        }
    }

    async function fetchDjStatus() {
        try {
            const res = await fetch('/api/dj/status');
            if (!res.ok) return;
            const data = await res.json();
            updateHandoverPanel(data.is_live ? data.dj_username : null, data.queue);
        } catch (_) {}
    }

    async function startStream() {
        if (isConnecting) return;
        isConnecting = true;
        if (btnGoLive) btnGoLive.disabled = true;
        hideError();
        try {
            activeCodec = (codecSelect && codecSelect.value === 'opus' && browserSupportsOpusRecorder())
                ? 'opus'
                : 'pcm';
            if (codecSelect) codecSelect.disabled = true;
            await initMicPipeline(true);

            ws = new WebSocket(`${WS_PATH}?codec=${encodeURIComponent(activeCodec)}`);
            ws.binaryType = 'arraybuffer';

            ws.onopen = () => {
                isConnecting = false;
                isStreaming = true;
                if (btnGoLive) btnGoLive.disabled = false;
                startVisualizer();
            };

            ws.onmessage = (event) => {
                if (typeof event.data !== 'string') return;
                let msg = null;
                try {
                    msg = JSON.parse(event.data);
                } catch (_) {
                    return;
                }
                if (!msg) return;
                if (msg.type === 'codec_fallback') {
                    showError(msg.reason || 'Server fell back to PCM; switch codec to Raw PCM and reconnect.');
                    if (codecSelect) codecSelect.value = 'pcm';
                    refreshFormatLabel();
                    stopStream();
                    return;
                }
                if (msg.type !== 'dj_state') return;

                if (msg.state === 'live') {
                    const wasLive = isLiveOnAir;
                    isLiveOnAir = true;
                    isQueued = false;
                    if (!wasLive) {
                        startTime = Date.now();
                        startDurationTimer();
                        startOpusRecorderIfNeeded();
                    }
                    setUI('live');
                } else if (msg.state === 'queued') {
                    isLiveOnAir = false;
                    isQueued = true;
                    setUI('queued', msg.position || 1);
                }
                updateHandoverPanel(msg.live_dj, msg.queue);
            };

            ws.onclose = (e) => {
                if (e.code === 4409) {
                    showError(e.reason || 'Another DJ session is already active.');
                } else if (e.code === 4401) {
                    showError('Session expired. Please log in again.');
                } else if (e.code === 1000 && e.reason) {
                    showError(e.reason);
                }
                stopStream();
                fetchDjStatus();
            };

            ws.onerror = () => {
                showError('WebSocket connection failed.');
                stopStream();
            };
        } catch (err) {
            handleMicError(err);
            stopStream();
        }
    }

    function onAudioProcess(e) {
        const left = e.inputBuffer.getChannelData(0);
        updateLevelMeter(left);
        if (!isLiveOnAir || !ws || ws.readyState !== WebSocket.OPEN) return;

        const right = e.inputBuffer.numberOfChannels > 1
            ? e.inputBuffer.getChannelData(1)
            : left;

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
    }

    function stopStream() {
        isConnecting = false;
        isStreaming = false;
        isLiveOnAir = false;
        isQueued = false;
        isPreviewing = false;
        opusSendChain = Promise.resolve();
        if (btnGoLive) btnGoLive.disabled = false;
        if (codecSelect) codecSelect.disabled = false;
        if (btnMicPreview) btnMicPreview.textContent = '🎧 Test Mic (Off-Air)';
        if (btnPassMic) btnPassMic.style.display = 'none';

        if (opusRecorder) {
            opusRecorder.ondataavailable = null;
            if (opusRecorder.state !== 'inactive') {
                try { opusRecorder.stop(); } catch (_) {}
            }
            opusRecorder = null;
        }
        opusDestNode = null;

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
        if (monitorGainNode) {
            monitorGainNode.disconnect();
            monitorGainNode = null;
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
        setUI('off');
    }

    function setUI(mode, queuePos) {
        if (mode === 'live') {
            btnGoLive.textContent = '⏹️ Stop';
            btnGoLive.classList.add('dj-btn-stop');
            statusPill.textContent = 'LIVE';
            statusPill.className = 'pill dj-pill-on';
        } else if (mode === 'queued') {
            btnGoLive.textContent = '⏹️ Leave Queue';
            btnGoLive.classList.add('dj-btn-stop');
            statusPill.textContent = `QUEUED #${queuePos || 1}`;
            statusPill.className = 'pill dj-pill-off';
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

            if (activeCodec === 'opus' || isPreviewing) {
                let sumSq = 0;
                for (let i = 0; i < bufferLength; i++) {
                    const norm = (dataArray[i] - 128) / 128;
                    sumSq += norm * norm;
                }
                updateLevelMeterFromRms(Math.sqrt(sumSq / bufferLength));
            }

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

    const djMasterLFill = document.getElementById('dj-master-l-fill');
    const djMasterLDb = document.getElementById('dj-master-l-db');
    const djMasterRFill = document.getElementById('dj-master-r-fill');
    const djMasterRDb = document.getElementById('dj-master-r-db');

    function applyMasterMeter(fillEl, dbEl, rmsDb, peakDb) {
        const pct = (!Number.isFinite(peakDb) || peakDb <= -60)
            ? 0
            : Math.max(0, Math.min(100, ((peakDb + 60) / 60) * 100));
        if (fillEl) {
            fillEl.style.width = `${pct}%`;
            if (peakDb >= -2.0) fillEl.style.background = 'var(--accent-red)';
            else if (peakDb >= -10.0) fillEl.style.background = 'var(--accent-yellow)';
            else fillEl.style.background = 'var(--accent-green)';
        }
        if (dbEl) {
            dbEl.textContent = rmsDb <= -60 ? '-∞ dB' : `${peakDb.toFixed(1)} dB`;
        }
    }

    async function pollMasterOutputMeters() {
        if (document.visibilityState !== 'visible' || (!djMasterLFill && !djMasterRFill)) return;
        try {
            const res = await fetch('/admin/api/audio/meters');
            if (!res.ok) return;
            const m = await res.json();
            applyMasterMeter(djMasterLFill, djMasterLDb, m.left_rms_db, m.left_peak_db);
            applyMasterMeter(djMasterRFill, djMasterRDb, m.right_rms_db, m.right_peak_db);
        } catch (_) {}
    }

    window.addEventListener('load', () => {
        clearCanvas();
        loadDjSoundboard();
        fetchDjStatus();
        setInterval(() => {
            if (!isStreaming) fetchDjStatus();
        }, 5000);
        setInterval(pollMasterOutputMeters, 350);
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
