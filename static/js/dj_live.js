(function () {
    'use strict';

    // ============================================================
    // KlangDeck Broadcast DJ Console
    // Live Mic (Opus/PCM WS) · Voice FX · Cough/PTT · Talkover ·
    // On-Air Deck & Outro Countdown · Soundboard Hotkeys (1–9/0)
    // ============================================================

    const SAMPLE_RATE = parseInt(document.body.dataset.sampleRate || '48000', 10) || 48000;
    const WS_PATH = `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws/dj`;
    const PREFS_KEY = 'klangdeck_dj_prefs_v1';
    const NOTES_KEY = 'klangdeck_dj_notes_v1';

    let ws = null;
    let audioCtx = null;
    let micStream = null;
    let hpfNode = null;
    let compNode = null;
    let gainNode = null;
    let muteGainNode = null;
    let analyser = null;
    let monitorGainNode = null;
    let captureNode = null;
    let opusRecorder = null;
    let opusDestNode = null;
    let opusSendChain = Promise.resolve();

    let activeCodec = 'pcm';
    let isConnecting = false;
    let isStreaming = false;
    let isLiveOnAir = false;
    let isQueued = false;
    let isPreviewing = false;
    let isMicMuted = false;
    let isPttHeld = false;
    let isTalkoverActive = false;
    let startTime = 0;
    let durationTimer = null;
    let animFrameId = null;

    // Deck state
    let deckState = {
        trackId: null,
        isPlaying: false,
        isPaused: false,
        isLive: false,
        elapsed: 0,
        duration: 0
    };
    let isDraggingMusicVol = false;
    let musicVolDebounce = null;
    let soundboardClips = [];

    // ---- UI refs ----
    const btnGoLive = document.getElementById('btn-go-live');
    const btnMicPreview = document.getElementById('btn-mic-preview');
    const btnMicMute = document.getElementById('btn-mic-mute');
    const btnTalkover = document.getElementById('btn-talkover');
    const btnPassMic = document.getElementById('btn-pass-mic');
    const micDeviceSelect = document.getElementById('mic-device-select');
    const btnRefreshMics = document.getElementById('btn-refresh-mics');
    const chkVoiceHpf = document.getElementById('chk-voice-hpf');
    const chkVoiceComp = document.getElementById('chk-voice-comp');
    const chkVoiceNs = document.getElementById('chk-voice-ns');
    const chkVoiceAec = document.getElementById('chk-voice-aec');
    const chkPttMode = document.getElementById('chk-ptt-mode');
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

    // Master VU & telemetry refs
    const djMasterLFill = document.getElementById('dj-master-l-fill');
    const djMasterLDb = document.getElementById('dj-master-l-db');
    const djMasterRFill = document.getElementById('dj-master-r-fill');
    const djMasterRDb = document.getElementById('dj-master-r-db');
    const djLimiterGr = document.getElementById('dj-limiter-gr');
    const djDuckBadge = document.getElementById('dj-duck-badge');
    const djListenersPill = document.getElementById('dj-listeners-pill');
    const djIcecastPill = document.getElementById('dj-icecast-pill');

    // Deck refs
    const djDeckStatusPill = document.getElementById('dj-deck-status-pill');
    const djDeckArt = document.getElementById('dj-deck-art');
    const djDeckTitle = document.getElementById('dj-deck-title');
    const djDeckArtist = document.getElementById('dj-deck-artist');
    const djDeckDedication = document.getElementById('dj-deck-dedication');
    const djDeckFill = document.getElementById('dj-deck-fill');
    const djDeckElapsed = document.getElementById('dj-deck-elapsed');
    const djDeckDuration = document.getElementById('dj-deck-duration');
    const djDeckRemaining = document.getElementById('dj-deck-remaining');
    const btnDjPause = document.getElementById('btn-dj-pause');
    const btnDjNext = document.getElementById('btn-dj-next');
    const djMusicVolume = document.getElementById('dj-music-volume');
    const djMusicVolumeVal = document.getElementById('dj-music-volume-val');
    const djUpNextList = document.getElementById('dj-upnext-list');

    // Soundboard & Notes refs
    const djSoundboardEl = document.getElementById('dj-soundboard-pads');
    const btnDjStopSfx = document.getElementById('btn-dj-stop-sfx');
    const djNotesEl = document.getElementById('dj-notes');
    const btnDjClearNotes = document.getElementById('btn-dj-clear-notes');

    // ---- Utilities ----
    function showToast(message, type = 'info') {
        const container = document.getElementById('toast-container');
        if (!container) return;
        const toast = document.createElement('div');
        toast.className = `toast ${type}`;
        const prefix = type === 'success' ? '✅ ' : (type === 'error' ? '❌ ' : '🎛️ ');
        toast.textContent = prefix + String(message ?? '');
        container.appendChild(toast);
        setTimeout(() => {
            if (toast.parentNode) toast.parentNode.removeChild(toast);
        }, 3500);
    }

    function isSafeHttpUrl(raw) {
        if (!raw || typeof raw !== 'string') return false;
        try {
            const parsed = new URL(raw, window.location.origin);
            return parsed.protocol === 'https:' || parsed.protocol === 'http:';
        } catch (_) {
            return false;
        }
    }

    function createNoteSvg() {
        const svgNS = 'http://www.w3.org/2000/svg';
        const svg = document.createElementNS(svgNS, 'svg');
        svg.setAttribute('width', '28');
        svg.setAttribute('height', '28');
        svg.setAttribute('viewBox', '0 0 24 24');
        svg.setAttribute('fill', 'currentColor');
        const path = document.createElementNS(svgNS, 'path');
        path.setAttribute(
            'd',
            'M12 3v10.55c-.59-.34-1.27-.55-2-.55-2.21 0-4 1.79-4 4s1.79 4 4 4 4-1.79 4-4V7h4V3h-6z'
        );
        svg.appendChild(path);
        return svg;
    }

    function formatTime(secs) {
        const total = Math.max(0, Math.floor(Number(secs) || 0));
        const m = Math.floor(total / 60);
        const s = total % 60;
        return `${m}:${String(s).padStart(2, '0')}`;
    }

    // ---- Persistent Preferences & Cue Notes ----
    function loadPrefs() {
        try {
            const raw = localStorage.getItem(PREFS_KEY);
            return raw ? JSON.parse(raw) : {};
        } catch (_) {
            return {};
        }
    }

    function savePrefs() {
        try {
            const prefs = {
                micDeviceId: micDeviceSelect ? micDeviceSelect.value : '',
                codec: codecSelect ? codecSelect.value : 'opus',
                gain: gainSlider ? parseInt(gainSlider.value, 10) : 100,
                monitorEnabled: Boolean(chkMicMonitor && chkMicMonitor.checked),
                monitorLevel: monitorSlider ? parseInt(monitorSlider.value, 10) : 50,
                voiceHpf: Boolean(chkVoiceHpf && chkVoiceHpf.checked),
                voiceComp: Boolean(chkVoiceComp && chkVoiceComp.checked),
                voiceNs: Boolean(chkVoiceNs && chkVoiceNs.checked),
                voiceAec: Boolean(chkVoiceAec && chkVoiceAec.checked),
                pttMode: Boolean(chkPttMode && chkPttMode.checked)
            };
            localStorage.setItem(PREFS_KEY, JSON.stringify(prefs));
        } catch (_) {}
    }

    const initialPrefs = loadPrefs();
    if (gainSlider && typeof initialPrefs.gain === 'number') {
        gainSlider.value = String(Math.max(0, Math.min(200, initialPrefs.gain)));
        if (gainDisplay) gainDisplay.textContent = `${gainSlider.value}%`;
    }
    if (chkMicMonitor && typeof initialPrefs.monitorEnabled === 'boolean') {
        chkMicMonitor.checked = initialPrefs.monitorEnabled;
    }
    if (monitorSlider && typeof initialPrefs.monitorLevel === 'number') {
        monitorSlider.value = String(Math.max(0, Math.min(100, initialPrefs.monitorLevel)));
    }
    if (chkVoiceHpf && typeof initialPrefs.voiceHpf === 'boolean') chkVoiceHpf.checked = initialPrefs.voiceHpf;
    if (chkVoiceComp && typeof initialPrefs.voiceComp === 'boolean') chkVoiceComp.checked = initialPrefs.voiceComp;
    if (chkVoiceNs && typeof initialPrefs.voiceNs === 'boolean') chkVoiceNs.checked = initialPrefs.voiceNs;
    if (chkVoiceAec && typeof initialPrefs.voiceAec === 'boolean') chkVoiceAec.checked = initialPrefs.voiceAec;
    if (chkPttMode && typeof initialPrefs.pttMode === 'boolean') chkPttMode.checked = initialPrefs.pttMode;

    if (djNotesEl) {
        try {
            djNotesEl.value = localStorage.getItem(NOTES_KEY) || '';
        } catch (_) {}
        djNotesEl.addEventListener('input', () => {
            try { localStorage.setItem(NOTES_KEY, djNotesEl.value); } catch (_) {}
        });
    }
    if (btnDjClearNotes && djNotesEl) {
        btnDjClearNotes.addEventListener('click', () => {
            djNotesEl.value = '';
            try { localStorage.removeItem(NOTES_KEY); } catch (_) {}
            showToast('On-Air notes cleared');
        });
    }

    // ---- Microphone Device Picker ----
    async function refreshMicDevices(preferredId) {
        if (!micDeviceSelect || !navigator.mediaDevices || !navigator.mediaDevices.enumerateDevices) {
            return;
        }
        const keepId = preferredId !== undefined
            ? preferredId
            : (micDeviceSelect.value || initialPrefs.micDeviceId || '');
        try {
            const devices = await navigator.mediaDevices.enumerateDevices();
            const inputs = devices.filter(d => d.kind === 'audioinput');
            const frag = document.createDocumentFragment();
            const defOpt = document.createElement('option');
            defOpt.value = '';
            defOpt.textContent = 'System Default Microphone';
            frag.appendChild(defOpt);

            inputs.forEach((dev, idx) => {
                if (!dev.deviceId || dev.deviceId === 'default') return;
                const opt = document.createElement('option');
                opt.value = dev.deviceId;
                opt.textContent = dev.label || `Microphone ${idx + 1}`;
                frag.appendChild(opt);
            });
            micDeviceSelect.replaceChildren(frag);
            if (keepId && Array.from(micDeviceSelect.options).some(o => o.value === keepId)) {
                micDeviceSelect.value = keepId;
            }
        } catch (_) {}
    }

    if (btnRefreshMics) {
        btnRefreshMics.addEventListener('click', () => refreshMicDevices());
    }
    if (micDeviceSelect) {
        micDeviceSelect.addEventListener('change', savePrefs);
    }

    // ---- Codec Setup ----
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
        if (initialPrefs.codec === 'pcm' || initialPrefs.codec === 'opus') {
            codecSelect.value = initialPrefs.codec;
        }
        if (!browserSupportsOpusRecorder()) {
            codecSelect.value = 'pcm';
            const opusOpt = codecSelect.querySelector('option[value="opus"]');
            if (opusOpt) opusOpt.disabled = true;
        }
        refreshFormatLabel();
        codecSelect.addEventListener('change', () => {
            refreshFormatLabel();
            savePrefs();
        });
    }

    // ---- Mic Mute (Cough Switch), PTT & Voice FX ----
    function isPttModeEnabled() {
        return Boolean(chkPttMode && chkPttMode.checked);
    }

    function isEffectivelyMuted() {
        if (isMicMuted) return true;
        if (isPttModeEnabled() && !isPttHeld) return true;
        return false;
    }

    function applyMuteGainAndUI() {
        const muted = isEffectivelyMuted();
        if (muteGainNode && audioCtx) {
            muteGainNode.gain.setTargetAtTime(muted ? 0 : 1, audioCtx.currentTime, 0.008);
        }
        if (btnMicMute) {
            btnMicMute.classList.toggle('dj-btn-active-mute', muted);
            btnMicMute.setAttribute('aria-pressed', muted ? 'true' : 'false');
            const label = isMicMuted
                ? '🔴 Muted '
                : (isPttModeEnabled() ? (isPttHeld ? '🟢 PTT Live ' : '⏸️ PTT Idle ') : '🔇 Mute ');
            btnMicMute.replaceChildren(document.createTextNode(label));
            const kbd = document.createElement('kbd');
            kbd.className = 'dj-kbd';
            kbd.textContent = 'M';
            btnMicMute.appendChild(kbd);
        }
    }

    function applyVoiceFxNodes() {
        if (hpfNode) {
            const on = Boolean(chkVoiceHpf && chkVoiceHpf.checked);
            hpfNode.type = on ? 'highpass' : 'allpass';
            hpfNode.frequency.value = on ? 80 : 20;
            hpfNode.Q.value = 0.707;
        }
        if (compNode) {
            const on = Boolean(chkVoiceComp && chkVoiceComp.checked);
            compNode.threshold.value = on ? -20 : 0;
            compNode.knee.value = on ? 18 : 0;
            compNode.ratio.value = on ? 4 : 1;
            compNode.attack.value = 0.005;
            compNode.release.value = 0.15;
        }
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

    function updateTalkoverUI(active) {
        isTalkoverActive = Boolean(active);
        if (btnTalkover) {
            btnTalkover.classList.toggle('dj-btn-active-talkover', isTalkoverActive);
            btnTalkover.setAttribute('aria-pressed', isTalkoverActive ? 'true' : 'false');
            btnTalkover.replaceChildren(
                document.createTextNode(isTalkoverActive ? '🗣️ Talkover ON ' : '🗣️ Talkover ')
            );
            const kbd = document.createElement('kbd');
            kbd.className = 'dj-kbd';
            kbd.textContent = 'T';
            btnTalkover.appendChild(kbd);
        }
    }

    async function setTalkover(nextActive) {
        const desired = Boolean(nextActive);
        if (isLiveOnAir && ws && ws.readyState === WebSocket.OPEN) {
            ws.send(JSON.stringify({ type: 'talkover', active: desired }));
            updateTalkoverUI(desired);
            return;
        }
        try {
            const res = await fetch('/api/dj/talkover', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ active: desired })
            });
            const data = await res.json().catch(() => ({}));
            if (!res.ok) {
                showToast(data.detail || 'Could not toggle Talkover', 'error');
                return;
            }
            updateTalkoverUI(Boolean(data.talkover_active));
        } catch (_) {
            showToast('Network error toggling Talkover', 'error');
        }
    }

    if (btnGoLive) btnGoLive.addEventListener('click', toggleStream);
    if (btnMicPreview) btnMicPreview.addEventListener('click', togglePreview);
    if (btnPassMic) btnPassMic.addEventListener('click', passMicToNext);
    if (btnMicMute) {
        btnMicMute.addEventListener('click', () => {
            isMicMuted = !isMicMuted;
            applyMuteGainAndUI();
        });
    }
    if (btnTalkover) {
        btnTalkover.addEventListener('click', () => setTalkover(!isTalkoverActive));
    }

    if (chkMicMonitor) {
        chkMicMonitor.addEventListener('change', () => {
            applyMonitorGain();
            savePrefs();
        });
    }
    if (monitorSlider) {
        monitorSlider.addEventListener('input', () => {
            applyMonitorGain();
            savePrefs();
        });
    }
    if (gainSlider) {
        gainSlider.addEventListener('input', () => {
            const pct = parseInt(gainSlider.value, 10);
            if (gainDisplay) gainDisplay.textContent = `${pct}%`;
            if (gainNode) gainNode.gain.value = pct / 100;
            savePrefs();
        });
    }
    [chkVoiceHpf, chkVoiceComp].forEach((el) => {
        if (el) {
            el.addEventListener('change', () => {
                applyVoiceFxNodes();
                savePrefs();
            });
        }
    });
    [chkVoiceNs, chkVoiceAec].forEach((el) => {
        if (el) {
            el.addEventListener('change', () => {
                savePrefs();
                if (isStreaming || isPreviewing) {
                    showToast('Stop & restart mic to apply browser noise/echo capture change');
                }
            });
        }
    });
    if (chkPttMode) {
        chkPttMode.addEventListener('change', () => {
            isPttHeld = false;
            applyMuteGainAndUI();
            savePrefs();
        });
    }

    // ---- Web Audio Capture & Streaming Pipeline ----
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
                statusPill.className = 'pill dj-pill-warn';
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
        const audioConstraints = {
            channelCount: { ideal: 2 },
            sampleRate: { ideal: SAMPLE_RATE },
            echoCancellation: Boolean(chkVoiceAec && chkVoiceAec.checked),
            noiseSuppression: Boolean(chkVoiceNs && chkVoiceNs.checked),
            autoGainControl: false
        };
        const chosenMic = micDeviceSelect ? micDeviceSelect.value : '';
        if (chosenMic) {
            audioConstraints.deviceId = { ideal: chosenMic };
        }

        micStream = await navigator.mediaDevices.getUserMedia({ audio: audioConstraints });
        refreshMicDevices(chosenMic);

        const AudioCtx = window.AudioContext || window.webkitAudioContext;
        audioCtx = new AudioCtx({ sampleRate: SAMPLE_RATE });
        if (audioCtx.state === 'suspended') {
            await audioCtx.resume();
        }
        const source = audioCtx.createMediaStreamSource(micStream);

        hpfNode = audioCtx.createBiquadFilter();
        compNode = audioCtx.createDynamicsCompressor();
        applyVoiceFxNodes();

        gainNode = audioCtx.createGain();
        gainNode.gain.value = (gainSlider ? parseInt(gainSlider.value, 10) : 100) / 100;

        muteGainNode = audioCtx.createGain();
        muteGainNode.gain.value = isEffectivelyMuted() ? 0 : 1;

        analyser = audioCtx.createAnalyser();
        analyser.fftSize = 256;

        monitorGainNode = audioCtx.createGain();
        applyMonitorGain();

        source.connect(hpfNode);
        hpfNode.connect(compNode);
        compNode.connect(gainNode);
        gainNode.connect(muteGainNode);
        muteGainNode.connect(analyser);
        muteGainNode.connect(monitorGainNode);
        monitorGainNode.connect(audioCtx.destination);
        applyMuteGainAndUI();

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
                        channelCountMode: 'explicit'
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

                const muteSink = audioCtx.createGain();
                muteSink.gain.value = 0;
                analyser.connect(captureNode);
                captureNode.connect(muteSink);
                muteSink.connect(audioCtx.destination);
            }
        }
    }

    function startOpusRecorderIfNeeded() {
        if (activeCodec !== 'opus' || !opusDestNode || opusRecorder) return;
        const currentWs = ws;
        opusSendChain = Promise.resolve();
        opusRecorder = new MediaRecorder(opusDestNode.stream, {
            mimeType: 'audio/webm;codecs=opus',
            audioBitsPerSecond: 96000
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
            if (typeof data.talkover_active === 'boolean') {
                updateTalkoverUI(data.talkover_active);
            }
            if (djListenersPill) {
                const count = Number(data.listeners) || 0;
                djListenersPill.textContent = `🎧 ${count}`;
            }
            if (djIcecastPill) {
                const ic = String(data.icecast_state || 'disabled');
                if (ic === 'disabled') {
                    djIcecastPill.style.display = 'none';
                } else {
                    djIcecastPill.style.display = '';
                    djIcecastPill.textContent = `📡 Relay: ${ic.toUpperCase()}`;
                    djIcecastPill.className = ic === 'streaming'
                        ? 'pill dj-pill-on'
                        : (ic === 'connecting' ? 'pill dj-pill-warn' : 'pill dj-pill-off');
                }
            }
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
            if (micDeviceSelect) micDeviceSelect.disabled = true;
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
                if (msg.type === 'talkover_state') {
                    updateTalkoverUI(Boolean(msg.active));
                    return;
                }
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
        isPttHeld = false;
        opusSendChain = Promise.resolve();
        if (btnGoLive) btnGoLive.disabled = false;
        if (codecSelect) codecSelect.disabled = false;
        if (micDeviceSelect) micDeviceSelect.disabled = false;
        if (btnMicPreview) btnMicPreview.textContent = '🎧 Test Mic (Off-Air)';
        if (btnPassMic) btnPassMic.style.display = 'none';
        updateTalkoverUI(false);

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
        [monitorGainNode, muteGainNode, gainNode, compNode, hpfNode, analyser].forEach((node) => {
            if (node) {
                try { node.disconnect(); } catch (_) {}
            }
        });
        monitorGainNode = null;
        muteGainNode = null;
        gainNode = null;
        compNode = null;
        hpfNode = null;
        analyser = null;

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
        applyMuteGainAndUI();
    }

    function setUI(mode, queuePos) {
        if (mode === 'live') {
            if (btnGoLive) {
                btnGoLive.textContent = '⏹️ Stop';
                btnGoLive.classList.add('dj-btn-stop');
            }
            if (statusPill) {
                statusPill.textContent = 'LIVE';
                statusPill.className = 'pill dj-pill-on';
            }
        } else if (mode === 'queued') {
            if (btnGoLive) {
                btnGoLive.textContent = '⏹️ Leave Queue';
                btnGoLive.classList.add('dj-btn-stop');
            }
            if (statusPill) {
                statusPill.textContent = `QUEUED #${queuePos || 1}`;
                statusPill.className = 'pill dj-pill-warn';
            }
        } else {
            if (btnGoLive) {
                btnGoLive.textContent = '🎙️ Go Live';
                btnGoLive.classList.remove('dj-btn-stop');
            }
            if (statusPill) {
                statusPill.textContent = 'OFFLINE';
                statusPill.className = 'pill dj-pill-off';
            }
            if (levelFill) levelFill.style.width = '0%';
            if (levelDb) levelDb.textContent = '-∞ dB';
            if (durationDisp) durationDisp.textContent = '00:00';
            clearCanvas();
        }
    }

    function showError(msg) {
        if (!errorBox) return;
        errorBox.textContent = msg;
        errorBox.style.display = 'block';
    }

    function hideError() {
        if (errorBox) errorBox.style.display = 'none';
    }

    function startDurationTimer() {
        clearInterval(durationTimer);
        durationTimer = setInterval(() => {
            const elapsed = Math.floor((Date.now() - startTime) / 1000);
            const m = String(Math.floor(elapsed / 60)).padStart(2, '0');
            const s = String(elapsed % 60).padStart(2, '0');
            if (durationDisp) durationDisp.textContent = `${m}:${s}`;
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
        if (!levelFill || !levelDb) return;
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
            canvas.height = 112;

            canvasCtx.fillStyle = 'rgba(10, 10, 13, 0.85)';
            canvasCtx.fillRect(0, 0, canvas.width, canvas.height);

            canvasCtx.lineWidth = 2;
            canvasCtx.strokeStyle = isEffectivelyMuted() ? '#f15b5b' : '#1db954';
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
        canvas.height = 112;
        canvasCtx.fillStyle = 'rgba(10, 10, 13, 1)';
        canvasCtx.fillRect(0, 0, canvas.width, canvas.height);

        canvasCtx.strokeStyle = 'rgba(255,255,255,0.06)';
        canvasCtx.beginPath();
        canvasCtx.moveTo(0, canvas.height / 2);
        canvasCtx.lineTo(canvas.width, canvas.height / 2);
        canvasCtx.stroke();
    }

    // ---- Master Broadcast Output Meters & Telemetry ----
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
        if (document.visibilityState !== 'visible') return;
        try {
            const res = await fetch('/admin/api/audio/meters');
            if (!res.ok) return;
            const m = await res.json();
            applyMasterMeter(djMasterLFill, djMasterLDb, m.left_rms_db, m.left_peak_db);
            applyMasterMeter(djMasterRFill, djMasterRDb, m.right_rms_db, m.right_peak_db);

            if (djLimiterGr) {
                const gr = Number(m.limiter_gr_db) || 0;
                if (gr < -0.2) {
                    djLimiterGr.textContent = `Limiter: ${gr.toFixed(1)} dB`;
                    djLimiterGr.className = 'pill dj-pill-warn';
                } else {
                    djLimiterGr.textContent = 'Limiter: 0.0 dB';
                    djLimiterGr.className = 'pill dj-pill-off';
                }
            }
            if (djDuckBadge) {
                if (m.manual_talkover) {
                    djDuckBadge.textContent = 'Talkover Active';
                    djDuckBadge.className = 'pill dj-pill-warn';
                } else if (m.ducking_active) {
                    const duckDb = Number(m.duck_gain_db) || 0;
                    djDuckBadge.textContent = `Ducking: ${duckDb.toFixed(1)} dB`;
                    djDuckBadge.className = 'pill dj-pill-warn';
                } else {
                    djDuckBadge.textContent = 'Ducking: Idle';
                    djDuckBadge.className = 'pill dj-pill-off';
                }
            }
            if (typeof m.manual_talkover === 'boolean' && m.manual_talkover !== isTalkoverActive) {
                updateTalkoverUI(m.manual_talkover);
            }
        } catch (_) {}
    }

    // ---- On-Air Broadcast Deck & Up Next ----
    function renderDeckArt(url) {
        if (!djDeckArt) return;
        if (isSafeHttpUrl(url)) {
            const img = document.createElement('img');
            img.src = url;
            img.alt = '';
            img.referrerPolicy = 'no-referrer';
            img.addEventListener('error', () => {
                djDeckArt.replaceChildren(createNoteSvg());
            });
            djDeckArt.replaceChildren(img);
        } else {
            djDeckArt.replaceChildren(createNoteSvg());
        }
    }

    function renderDeckProgress() {
        if (deckState.isLive) {
            if (djDeckFill) djDeckFill.style.width = '100%';
            if (djDeckElapsed) djDeckElapsed.textContent = 'LIVE';
            if (djDeckDuration) djDeckDuration.textContent = 'LIVE';
            if (djDeckRemaining) {
                djDeckRemaining.textContent = 'LIVE';
                djDeckRemaining.className = 'dj-countdown-value';
            }
            return;
        }
        const pct = deckState.duration > 0
            ? Math.min(100, (deckState.elapsed / deckState.duration) * 100)
            : 0;
        if (djDeckFill) djDeckFill.style.width = `${pct}%`;
        if (djDeckElapsed) djDeckElapsed.textContent = formatTime(deckState.elapsed);
        if (djDeckDuration) djDeckDuration.textContent = formatTime(deckState.duration);

        if (djDeckRemaining) {
            if (!deckState.trackId || deckState.duration <= 0) {
                djDeckRemaining.textContent = '--:--';
                djDeckRemaining.className = 'dj-countdown-value';
            } else {
                const rem = Math.max(0, Math.ceil(deckState.duration - deckState.elapsed));
                djDeckRemaining.textContent = `-${formatTime(rem)}`;
                if (rem <= 15 && deckState.isPlaying && !deckState.isPaused) {
                    djDeckRemaining.className = 'dj-countdown-value dj-countdown-crit';
                } else if (rem <= 30 && deckState.isPlaying && !deckState.isPaused) {
                    djDeckRemaining.className = 'dj-countdown-value dj-countdown-warn';
                } else {
                    djDeckRemaining.className = 'dj-countdown-value';
                }
            }
        }
    }

    async function fetchDeckStatus() {
        try {
            const [npRes, stRes, qRes] = await Promise.all([
                fetch('/api/requests/now-playing'),
                fetch('/admin/api/player/status'),
                fetch('/api/requests/queue')
            ]);

            if (npRes.ok) {
                const data = await npRes.json();
                deckState.isPlaying = Boolean(data.is_playing);
                deckState.isPaused = Boolean(data.is_paused);
                deckState.isLive = Boolean(data.is_live);
                deckState.elapsed = Number(data.elapsed) || 0;
                deckState.duration = Number(data.duration) || 0;

                if (!data.track) {
                    deckState.trackId = null;
                    if (djDeckStatusPill) {
                        djDeckStatusPill.textContent = 'STANDBY';
                        djDeckStatusPill.className = 'pill dj-pill-off';
                    }
                    if (djDeckTitle) djDeckTitle.textContent = 'Waiting for track...';
                    if (djDeckArtist) djDeckArtist.textContent = 'Queue is currently idle';
                    if (djDeckDedication) djDeckDedication.style.display = 'none';
                    renderDeckArt('');
                } else {
                    if (djDeckStatusPill) {
                        djDeckStatusPill.textContent = deckState.isPaused
                            ? 'PAUSED'
                            : (deckState.isLive ? 'LIVE STREAM' : 'PLAYING');
                        djDeckStatusPill.className = deckState.isPaused
                            ? 'pill dj-pill-warn'
                            : 'pill dj-pill-on';
                    }
                    if (djDeckTitle) djDeckTitle.textContent = data.track.title || 'Unknown Title';
                    if (djDeckArtist) djDeckArtist.textContent = data.track.artist || 'Unknown Artist';
                    if (djDeckDedication) {
                        if (data.track.dedication) {
                            djDeckDedication.textContent = `💬 "${data.track.dedication}"`;
                            djDeckDedication.style.display = '';
                        } else {
                            djDeckDedication.style.display = 'none';
                        }
                    }
                    if (deckState.trackId !== data.track.id) {
                        deckState.trackId = data.track.id;
                        renderDeckArt(data.track.thumbnail_url || '');
                    }
                }
                if (btnDjPause) {
                    btnDjPause.textContent = deckState.isPaused ? '▶️ Resume' : '⏯️ Pause';
                }
                renderDeckProgress();
            }

            if (stRes.ok && !isDraggingMusicVol) {
                const st = await stRes.json();
                const pct = Math.round(Math.max(0, Math.min(1, Number(st.volume) || 0)) * 100);
                if (djMusicVolume) djMusicVolume.value = String(pct);
                if (djMusicVolumeVal) djMusicVolumeVal.textContent = `${pct}%`;
            }

            if (qRes.ok && djUpNextList) {
                const queue = await qRes.json();
                const upcoming = Array.isArray(queue)
                    ? queue.filter(item => String(item.status || '').toLowerCase() === 'approved').slice(0, 5)
                    : [];
                if (upcoming.length === 0) {
                    const empty = document.createElement('div');
                    empty.className = 'dj-upnext-empty';
                    empty.textContent = 'No upcoming approved tracks.';
                    djUpNextList.replaceChildren(empty);
                } else {
                    const frag = document.createDocumentFragment();
                    upcoming.forEach((item, idx) => {
                        const row = document.createElement('div');
                        row.className = 'dj-upnext-row';
                        const text = document.createElement('div');
                        text.className = 'dj-upnext-row-text';
                        const ded = item.dedication ? ` · 💬 ${item.dedication}` : '';
                        text.textContent = `${idx + 1}. ${item.title || 'Unknown'} — ${item.artist || 'Unknown'}${ded}`;
                        row.appendChild(text);
                        if (Number(item.vote_count) > 0) {
                            const votes = document.createElement('span');
                            votes.className = 'badge badge-approved';
                            votes.textContent = `▲ ${item.vote_count}`;
                            row.appendChild(votes);
                        }
                        frag.appendChild(row);
                    });
                    djUpNextList.replaceChildren(frag);
                }
            }
        } catch (_) {}
    }

    if (btnDjPause) {
        btnDjPause.addEventListener('click', async () => {
            try {
                const res = await fetch('/admin/api/player/pause', { method: 'POST' });
                if (!res.ok) showToast('Could not toggle pause', 'error');
                fetchDeckStatus();
            } catch (_) {}
        });
    }

    if (btnDjNext) {
        btnDjNext.addEventListener('click', async () => {
            try {
                const res = await fetch('/admin/api/player/advance', { method: 'POST' });
                if (!res.ok) {
                    const data = await res.json().catch(() => ({}));
                    showToast(data.detail || 'No next track to advance to', 'error');
                }
                fetchDeckStatus();
            } catch (_) {}
        });
    }

    if (djMusicVolume) {
        djMusicVolume.addEventListener('pointerdown', () => { isDraggingMusicVol = true; });
        djMusicVolume.addEventListener('pointerup', () => { isDraggingMusicVol = false; });
        djMusicVolume.addEventListener('input', () => {
            const pct = parseInt(djMusicVolume.value, 10);
            if (djMusicVolumeVal) djMusicVolumeVal.textContent = `${pct}%`;
            clearTimeout(musicVolDebounce);
            musicVolDebounce = setTimeout(async () => {
                try {
                    await fetch('/admin/api/player/volume', {
                        method: 'POST',
                        headers: { 'Content-Type': 'application/json' },
                        body: JSON.stringify({ volume: pct / 100 })
                    });
                } catch (_) {}
            }, 110);
        });
    }

    // ---- Live DJ Soundboard Pads + 1–9 / 0 Hotkeys ----
    async function triggerSoundboardClip(clipId, padEl) {
        if (padEl) {
            padEl.classList.add('fired');
            setTimeout(() => padEl.classList.remove('fired'), 260);
        }
        try {
            const res = await fetch(`/api/soundboard/${encodeURIComponent(clipId)}/trigger`, {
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
    }

    async function stopAllSoundboard() {
        try {
            await fetch('/api/soundboard/stop', { method: 'POST' });
        } catch (_) {}
    }

    async function loadDjSoundboard() {
        if (!djSoundboardEl) return;
        try {
            const res = await fetch('/api/soundboard');
            if (!res.ok) return;
            const clips = await res.json();
            soundboardClips = Array.isArray(clips) ? clips : [];
            if (soundboardClips.length === 0) {
                const msg = document.createElement('span');
                msg.style.color = 'var(--text-secondary)';
                msg.style.fontSize = '0.9rem';
                msg.textContent = 'No soundboard clips uploaded yet (upload them in Admin Dashboard → Soundboard).';
                djSoundboardEl.replaceChildren(msg);
                return;
            }
            const frag = document.createDocumentFragment();
            soundboardClips.forEach((clip, idx) => {
                const btn = document.createElement('button');
                btn.type = 'button';
                btn.className = 'btn btn-secondary btn-sm dj-sfx-pad';
                btn.dataset.clipId = String(clip.id);
                btn.dataset.padIndex = String(idx);

                const label = document.createElement('span');
                label.textContent = `${clip.emoji || '🔊'} ${clip.name || 'Clip'}`;
                btn.appendChild(label);

                if (idx < 9) {
                    const kbd = document.createElement('kbd');
                    kbd.className = 'dj-kbd';
                    kbd.textContent = String(idx + 1);
                    btn.appendChild(kbd);
                }
                frag.appendChild(btn);
            });
            djSoundboardEl.replaceChildren(frag);
        } catch (_) {}
    }

    if (djSoundboardEl) {
        djSoundboardEl.addEventListener('click', (e) => {
            const btn = e.target.closest('button[data-clip-id]');
            if (!btn) return;
            triggerSoundboardClip(btn.dataset.clipId, btn);
        });
    }
    if (btnDjStopSfx) {
        btnDjStopSfx.addEventListener('click', stopAllSoundboard);
    }

    // ---- Studio Keyboard Hotkeys ----
    function isEditableTarget(el) {
        if (!el) return false;
        const tag = (el.tagName || '').toUpperCase();
        return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || el.isContentEditable;
    }

    document.addEventListener('keydown', (e) => {
        if (e.ctrlKey || e.metaKey || e.altKey || isEditableTarget(e.target)) return;

        if (e.code === 'Space' && isPttModeEnabled()) {
            e.preventDefault();
            if (!e.repeat && !isPttHeld) {
                isPttHeld = true;
                applyMuteGainAndUI();
                if (isLiveOnAir) setTalkover(true);
            }
            return;
        }

        if (e.repeat) return;
        const k = (e.key || '').toLowerCase();
        if (k === 'm') {
            isMicMuted = !isMicMuted;
            applyMuteGainAndUI();
        } else if (k === 't') {
            setTalkover(!isTalkoverActive);
        } else if (k === '0' || e.key === 'Escape') {
            stopAllSoundboard();
        } else if (k >= '1' && k <= '9') {
            const idx = parseInt(k, 10) - 1;
            const clip = soundboardClips[idx];
            if (clip) {
                const padEl = djSoundboardEl
                    ? djSoundboardEl.querySelector(`button[data-pad-index="${idx}"]`)
                    : null;
                triggerSoundboardClip(clip.id, padEl);
            }
        }
    });

    document.addEventListener('keyup', (e) => {
        if (e.code === 'Space' && isPttHeld) {
            isPttHeld = false;
            applyMuteGainAndUI();
            if (isLiveOnAir) setTalkover(false);
        }
    });

    window.addEventListener('blur', () => {
        if (isPttHeld) {
            isPttHeld = false;
            applyMuteGainAndUI();
            if (isLiveOnAir) setTalkover(false);
        }
    });

    // ---- Startup, SSE Deck Sync & Polling ----
    window.addEventListener('load', () => {
        clearCanvas();
        renderDeckArt('');
        applyMonitorGain();
        applyMuteGainAndUI();
        updateTalkoverUI(false);
        refreshMicDevices(initialPrefs.micDeviceId);
        loadDjSoundboard();
        fetchDjStatus();
        fetchDeckStatus();

        if (typeof EventSource !== 'undefined') {
            const es = new EventSource('/api/events');
            es.addEventListener('queue_updated', () => { fetchDeckStatus(); });
            es.addEventListener('player_updated', () => {
                fetchDeckStatus();
                fetchDjStatus();
            });
        }

        setInterval(() => {
            if (deckState.isPlaying && !deckState.isPaused && !deckState.isLive && deckState.duration > 0) {
                deckState.elapsed = Math.min(deckState.duration, deckState.elapsed + 1);
                renderDeckProgress();
            }
        }, 1000);

        setInterval(fetchDjStatus, 5000);
        setInterval(fetchDeckStatus, 15000);
        setInterval(pollMasterOutputMeters, 300);
    });

    window.addEventListener('resize', () => {
        if (!isStreaming && !isPreviewing) clearCanvas();
    });
})();
