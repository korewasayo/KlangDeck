(function () {
    'use strict';

    // ============================================================
    // KlangDeck Broadcast DJ Console
    // Live Mic (Opus/PCM WS) · 3-Band Voice EQ & Pre-Gate RMS Gate ·
    // Cough/PTT · Talkover · Seekable On-Air Deck & Loop · Program Cue ·
    // Up Next & Pending Queue Moderation · TV Banner · Custom Hotkeys
    // ============================================================

    const SAMPLE_RATE = parseInt(document.body.dataset.sampleRate || '48000', 10) || 48000;
    const WS_PATH = `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws/dj`;
    const PREFS_KEY = 'klangdeck_dj_prefs_v1';
    const NOTES_KEY = 'klangdeck_dj_notes_v1';

    const DEFAULT_HOTKEYS = {
        mute: 'm',
        talkover: 't',
        pause: 'p',
        next: 'n'
    };

    const VOICE_EQ_PRESETS = {
        flat: { low: 0.0, mid: 0.0, high: 0.0 },
        warm: { low: 3.0, mid: 1.5, high: 1.0 },
        crisp: { low: -1.5, mid: 3.5, high: 3.0 },
        radio: { low: 4.0, mid: 3.0, high: 2.5 }
    };

    let ws = null;
    let audioCtx = null;
    let micStream = null;
    let hpfNode = null;
    let eqLowNode = null;
    let eqMidNode = null;
    let eqHighNode = null;
    let compNode = null;
    let preGateAnalyser = null;
    let gateGainNode = null;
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
    let isProgramCueOn = false;
    let gateLastOpenTs = 0;
    let gateIsOpen = true;
    let gateLedState = '';
    let gateTimeBuf = null;
    let gateTimer = null;
    let startTime = 0;
    let durationTimer = null;
    let animFrameId = null;

    let hotkeys = { ...DEFAULT_HOTKEYS };

    // Deck state
    let deckState = {
        trackId: null,
        isPlaying: false,
        isPaused: false,
        isLive: false,
        isLooping: false,
        elapsed: 0,
        duration: 0
    };
    let isDraggingMusicVol = false;
    let musicVolDebounce = null;
    let soundboardClips = [];

    // ---- UI refs ----
    const btnDjCompact = document.getElementById('btn-dj-compact');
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
    const voiceEqPreset = document.getElementById('voice-eq-preset');
    const chkVoiceGate = document.getElementById('chk-voice-gate');
    const voiceGateThreshold = document.getElementById('voice-gate-threshold');
    const voiceGateVal = document.getElementById('voice-gate-val');
    const voiceGateLed = document.getElementById('voice-gate-led');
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

    // Deck & Queue refs
    const djDeckStatusPill = document.getElementById('dj-deck-status-pill');
    const djDeckArt = document.getElementById('dj-deck-art');
    const djDeckTitle = document.getElementById('dj-deck-title');
    const djDeckArtist = document.getElementById('dj-deck-artist');
    const djDeckDedication = document.getElementById('dj-deck-dedication');
    const djDeckProgressTrack = document.getElementById('dj-deck-progress-track');
    const djDeckFill = document.getElementById('dj-deck-fill');
    const djDeckElapsed = document.getElementById('dj-deck-elapsed');
    const djDeckDuration = document.getElementById('dj-deck-duration');
    const djDeckRemaining = document.getElementById('dj-deck-remaining');
    const btnDjPause = document.getElementById('btn-dj-pause');
    const btnDjNext = document.getElementById('btn-dj-next');
    const btnDjLoop = document.getElementById('btn-dj-loop');
    const djMusicVolume = document.getElementById('dj-music-volume');
    const djMusicVolumeVal = document.getElementById('dj-music-volume-val');
    const btnDjProgramCue = document.getElementById('btn-dj-program-cue');
    const djProgramVol = document.getElementById('dj-program-vol');
    const djProgramVolVal = document.getElementById('dj-program-vol-val');
    const djProgramAudio = document.getElementById('dj-program-audio');
    const btnDjTabUpnext = document.getElementById('btn-dj-tab-upnext');
    const btnDjTabPending = document.getElementById('btn-dj-tab-pending');
    const djPendingCount = document.getElementById('dj-pending-count');
    const djUpNextList = document.getElementById('dj-upnext-list');
    const djPendingList = document.getElementById('dj-pending-list');

    // Soundboard, TV Banner, Notes & Hotkeys refs
    const djSoundboardEl = document.getElementById('dj-soundboard-pads');
    const btnDjStopSfx = document.getElementById('btn-dj-stop-sfx');
    const djSfxGain = document.getElementById('dj-sfx-gain');
    const djSfxGainVal = document.getElementById('dj-sfx-gain-val');
    const djAnnounceForm = document.getElementById('dj-announce-form');
    const djAnnounceInput = document.getElementById('dj-announce-input');
    const btnDjAnnounceClear = document.getElementById('btn-dj-announce-clear');
    const djNotesEl = document.getElementById('dj-notes');
    const btnDjClearNotes = document.getElementById('btn-dj-clear-notes');
    const hotkeyMuteInput = document.getElementById('dj-hotkey-mute');
    const hotkeyTalkoverInput = document.getElementById('dj-hotkey-talkover');
    const hotkeyPauseInput = document.getElementById('dj-hotkey-pause');
    const hotkeyNextInput = document.getElementById('dj-hotkey-next');
    const btnDjResetHotkeys = document.getElementById('btn-dj-reset-hotkeys');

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

    function sanitizeHotkey(raw, fallback) {
        const ch = String(raw || '').trim().toLowerCase().slice(0, 1);
        if (/^[a-z]$/.test(ch)) return ch;
        return fallback;
    }

    // ---- Persistent Preferences, Compact Mode, Hotkeys & Cue Notes ----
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
                voiceEqPreset: voiceEqPreset ? voiceEqPreset.value : 'warm',
                voiceGate: Boolean(chkVoiceGate && chkVoiceGate.checked),
                voiceGateThreshold: voiceGateThreshold ? parseInt(voiceGateThreshold.value, 10) : -45,
                pttMode: Boolean(chkPttMode && chkPttMode.checked),
                sfxGain: djSfxGain ? parseInt(djSfxGain.value, 10) : 100,
                programVol: djProgramVol ? parseInt(djProgramVol.value, 10) : 70,
                compact: document.body.classList.contains('dj-compact'),
                hotkeys: { ...hotkeys }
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
    if (voiceEqPreset && typeof initialPrefs.voiceEqPreset === 'string' && VOICE_EQ_PRESETS[initialPrefs.voiceEqPreset]) {
        voiceEqPreset.value = initialPrefs.voiceEqPreset;
    }
    if (chkVoiceGate && typeof initialPrefs.voiceGate === 'boolean') chkVoiceGate.checked = initialPrefs.voiceGate;
    if (voiceGateThreshold && typeof initialPrefs.voiceGateThreshold === 'number') {
        voiceGateThreshold.value = String(Math.max(-60, Math.min(-20, initialPrefs.voiceGateThreshold)));
    }
    if (chkPttMode && typeof initialPrefs.pttMode === 'boolean') chkPttMode.checked = initialPrefs.pttMode;
    if (djSfxGain && typeof initialPrefs.sfxGain === 'number') {
        djSfxGain.value = String(Math.max(10, Math.min(150, initialPrefs.sfxGain)));
        if (djSfxGainVal) djSfxGainVal.textContent = `${djSfxGain.value}%`;
    }
    if (djProgramVol && typeof initialPrefs.programVol === 'number') {
        djProgramVol.value = String(Math.max(0, Math.min(100, initialPrefs.programVol)));
    }
    if (initialPrefs.hotkeys && typeof initialPrefs.hotkeys === 'object') {
        hotkeys.mute = sanitizeHotkey(initialPrefs.hotkeys.mute, DEFAULT_HOTKEYS.mute);
        hotkeys.talkover = sanitizeHotkey(initialPrefs.hotkeys.talkover, DEFAULT_HOTKEYS.talkover);
        hotkeys.pause = sanitizeHotkey(initialPrefs.hotkeys.pause, DEFAULT_HOTKEYS.pause);
        hotkeys.next = sanitizeHotkey(initialPrefs.hotkeys.next, DEFAULT_HOTKEYS.next);
    }

    function applyCompactMode(enabled) {
        document.body.classList.toggle('dj-compact', Boolean(enabled));
        if (btnDjCompact) {
            btnDjCompact.setAttribute('aria-pressed', enabled ? 'true' : 'false');
            btnDjCompact.classList.toggle('btn-primary', Boolean(enabled));
            btnDjCompact.classList.toggle('btn-secondary', !enabled);
        }
    }
    applyCompactMode(Boolean(initialPrefs.compact));
    if (btnDjCompact) {
        btnDjCompact.addEventListener('click', () => {
            applyCompactMode(!document.body.classList.contains('dj-compact'));
            savePrefs();
        });
    }

    function syncHotkeyInputsAndBadges() {
        if (hotkeyMuteInput) hotkeyMuteInput.value = hotkeys.mute.toUpperCase();
        if (hotkeyTalkoverInput) hotkeyTalkoverInput.value = hotkeys.talkover.toUpperCase();
        if (hotkeyPauseInput) hotkeyPauseInput.value = hotkeys.pause.toUpperCase();
        if (hotkeyNextInput) hotkeyNextInput.value = hotkeys.next.toUpperCase();
        const kbdMute = document.getElementById('kbd-mute');
        const kbdTalk = document.getElementById('kbd-talkover');
        if (kbdMute) kbdMute.textContent = hotkeys.mute.toUpperCase();
        if (kbdTalk) kbdTalk.textContent = hotkeys.talkover.toUpperCase();
    }

    [
        [hotkeyMuteInput, 'mute'],
        [hotkeyTalkoverInput, 'talkover'],
        [hotkeyPauseInput, 'pause'],
        [hotkeyNextInput, 'next']
    ].forEach(([el, keyName]) => {
        if (!el) return;
        el.addEventListener('input', () => {
            const clean = sanitizeHotkey(el.value, hotkeys[keyName]);
            hotkeys[keyName] = clean;
            syncHotkeyInputsAndBadges();
            applyMuteGainAndUI();
            updateTalkoverUI(isTalkoverActive);
            savePrefs();
        });
    });

    if (btnDjResetHotkeys) {
        btnDjResetHotkeys.addEventListener('click', () => {
            hotkeys = { ...DEFAULT_HOTKEYS };
            syncHotkeyInputsAndBadges();
            applyMuteGainAndUI();
            updateTalkoverUI(isTalkoverActive);
            savePrefs();
            showToast('Hotkeys reset to defaults');
        });
    }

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

    if (btnRefreshMics) btnRefreshMics.addEventListener('click', () => refreshMicDevices());
    if (micDeviceSelect) micDeviceSelect.addEventListener('change', savePrefs);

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

    // ---- Mic Mute (Cough Switch), PTT, Studio Voice EQ & Noise Gate ----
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
            kbd.id = 'kbd-mute';
            kbd.textContent = hotkeys.mute.toUpperCase();
            btnMicMute.appendChild(kbd);
        }
    }

    function updateGateControlsUI() {
        const enabled = Boolean(chkVoiceGate && chkVoiceGate.checked);
        const thr = voiceGateThreshold ? parseInt(voiceGateThreshold.value, 10) : -45;
        if (voiceGateThreshold) voiceGateThreshold.disabled = !enabled;
        if (voiceGateVal) voiceGateVal.textContent = `${thr} dB`;
        if (!enabled) {
            gateIsOpen = true;
            gateLedState = 'bypass';
            if (gateGainNode && audioCtx) {
                gateGainNode.gain.setTargetAtTime(1.0, audioCtx.currentTime, 0.015);
            }
            if (voiceGateLed) {
                voiceGateLed.textContent = 'BYPASS';
                voiceGateLed.className = 'dj-gate-led';
            }
        }
    }

    function applyVoiceFxNodes() {
        if (hpfNode) {
            const on = Boolean(chkVoiceHpf && chkVoiceHpf.checked);
            hpfNode.type = on ? 'highpass' : 'allpass';
            hpfNode.frequency.value = on ? 80 : 20;
            hpfNode.Q.value = 0.707;
        }
        const presetKey = (voiceEqPreset && VOICE_EQ_PRESETS[voiceEqPreset.value]) ? voiceEqPreset.value : 'flat';
        const preset = VOICE_EQ_PRESETS[presetKey];
        if (eqLowNode) {
            eqLowNode.type = 'lowshelf';
            eqLowNode.frequency.value = 180;
            eqLowNode.gain.value = preset.low;
        }
        if (eqMidNode) {
            eqMidNode.type = 'peaking';
            eqMidNode.frequency.value = 2800;
            eqMidNode.Q.value = 1.1;
            eqMidNode.gain.value = preset.mid;
        }
        if (eqHighNode) {
            eqHighNode.type = 'highshelf';
            eqHighNode.frequency.value = 8000;
            eqHighNode.gain.value = preset.high;
        }
        if (compNode) {
            const on = Boolean(chkVoiceComp && chkVoiceComp.checked);
            compNode.threshold.value = on ? -20 : 0;
            compNode.knee.value = on ? 18 : 0;
            compNode.ratio.value = on ? 4 : 1;
            compNode.attack.value = 0.005;
            compNode.release.value = 0.15;
        }
        updateGateControlsUI();
    }

    function evaluateNoiseGateFrame() {
        if (!preGateAnalyser || !gateGainNode || !audioCtx) return;
        const enabled = Boolean(chkVoiceGate && chkVoiceGate.checked);
        if (!enabled) return;

        const len = preGateAnalyser.frequencyBinCount;
        if (!gateTimeBuf || gateTimeBuf.length !== len) {
            gateTimeBuf = new Uint8Array(len);
        }
        preGateAnalyser.getByteTimeDomainData(gateTimeBuf);
        let sumSq = 0;
        for (let i = 0; i < len; i++) {
            const norm = (gateTimeBuf[i] - 128) / 128;
            sumSq += norm * norm;
        }
        const rms = Math.sqrt(sumSq / len);
        const db = 20 * Math.log10(Math.max(rms, 1e-6));
        const thr = voiceGateThreshold ? parseInt(voiceGateThreshold.value, 10) : -45;
        const now = performance.now();

        if (db >= thr) {
            gateLastOpenTs = now;
            if (!gateIsOpen) {
                gateIsOpen = true;
                gateGainNode.gain.setTargetAtTime(1.0, audioCtx.currentTime, 0.01);
            }
        } else if (gateIsOpen && (now - gateLastOpenTs) > 180) {
            gateIsOpen = false;
            gateGainNode.gain.setTargetAtTime(0.001, audioCtx.currentTime, 0.045);
        }

        const nextLed = gateIsOpen ? 'open' : 'closed';
        if (voiceGateLed && gateLedState !== nextLed && document.visibilityState === 'visible') {
            gateLedState = nextLed;
            voiceGateLed.textContent = gateIsOpen ? 'OPEN' : 'CLOSED';
            voiceGateLed.className = gateIsOpen ? 'dj-gate-led open' : 'dj-gate-led closed';
        }
    }

    function startNoiseGateLoop() {
        stopNoiseGateLoop();
        // Run on a timer (not requestAnimationFrame) so the noise gate keeps operating
        // smoothly even when the DJ switches to another browser tab while live on air.
        gateTimer = setInterval(evaluateNoiseGateFrame, 25);
    }

    function stopNoiseGateLoop() {
        if (gateTimer !== null) {
            clearInterval(gateTimer);
            gateTimer = null;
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
            kbd.id = 'kbd-talkover';
            kbd.textContent = hotkeys.talkover.toUpperCase();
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
    [chkVoiceHpf, chkVoiceComp, voiceEqPreset, chkVoiceGate].forEach((el) => {
        if (el) {
            el.addEventListener('change', () => {
                applyVoiceFxNodes();
                savePrefs();
            });
        }
    });
    if (voiceGateThreshold) {
        voiceGateThreshold.addEventListener('input', () => {
            updateGateControlsUI();
            savePrefs();
        });
    }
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
        eqLowNode = audioCtx.createBiquadFilter();
        eqMidNode = audioCtx.createBiquadFilter();
        eqHighNode = audioCtx.createBiquadFilter();
        compNode = audioCtx.createDynamicsCompressor();
        preGateAnalyser = audioCtx.createAnalyser();
        preGateAnalyser.fftSize = 256;
        gateGainNode = audioCtx.createGain();
        gateGainNode.gain.value = 1.0;
        gateIsOpen = true;
        gateLastOpenTs = performance.now();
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
        hpfNode.connect(eqLowNode);
        eqLowNode.connect(eqMidNode);
        eqMidNode.connect(eqHighNode);
        eqHighNode.connect(compNode);
        compNode.connect(preGateAnalyser);
        preGateAnalyser.connect(gateGainNode);
        gateGainNode.connect(gainNode);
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
            if (djAnnounceInput && document.activeElement !== djAnnounceInput && typeof data.ticker_text === 'string') {
                djAnnounceInput.value = data.ticker_text;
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
        [
            monitorGainNode, muteGainNode, gainNode, gateGainNode,
            preGateAnalyser, compNode, eqHighNode, eqMidNode, eqLowNode,
            hpfNode, analyser
        ].forEach((node) => {
            if (node) {
                try { node.disconnect(); } catch (_) {}
            }
        });
        monitorGainNode = null;
        muteGainNode = null;
        gainNode = null;
        gateGainNode = null;
        preGateAnalyser = null;
        compNode = null;
        eqHighNode = null;
        eqMidNode = null;
        eqLowNode = null;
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
        stopNoiseGateLoop();
        gateLedState = '';
        cancelAnimationFrame(animFrameId);
        animFrameId = null;
        setUI('off');
        applyMuteGainAndUI();
        updateGateControlsUI();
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
        startNoiseGateLoop();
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
            canvasCtx.strokeStyle = isEffectivelyMuted()
                ? '#f15b5b'
                : (!gateIsOpen && chkVoiceGate && chkVoiceGate.checked ? '#f7b731' : '#1db954');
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

    // ---- On-Air Broadcast Deck, Scrubbing, Loop, Program Cue & Queue Moderation ----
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
            if (djDeckProgressTrack) djDeckProgressTrack.setAttribute('aria-valuenow', '100');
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
        if (djDeckProgressTrack) djDeckProgressTrack.setAttribute('aria-valuenow', String(Math.round(pct)));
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

    async function seekDeckTo(targetSeconds) {
        if (!deckState.trackId || deckState.isLive || deckState.duration <= 0) return;
        const clamped = Math.max(0, Math.min(deckState.duration - 0.5, targetSeconds));
        try {
            const res = await fetch('/admin/api/player/seek', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ time: clamped })
            });
            if (res.ok) {
                deckState.elapsed = clamped;
                renderDeckProgress();
            }
        } catch (_) {}
    }

    if (djDeckProgressTrack) {
        djDeckProgressTrack.addEventListener('click', (e) => {
            if (!deckState.trackId || deckState.isLive || deckState.duration <= 0) return;
            const rect = djDeckProgressTrack.getBoundingClientRect();
            const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, rect.width)));
            seekDeckTo(ratio * deckState.duration);
        });
        djDeckProgressTrack.addEventListener('keydown', (e) => {
            if (e.key === 'ArrowRight') {
                e.preventDefault();
                seekDeckTo(deckState.elapsed + 5);
            } else if (e.key === 'ArrowLeft') {
                e.preventDefault();
                seekDeckTo(deckState.elapsed - 5);
            }
        });
    }

    function updateLoopButtonUI(looping) {
        deckState.isLooping = Boolean(looping);
        if (!btnDjLoop) return;
        btnDjLoop.setAttribute('aria-pressed', deckState.isLooping ? 'true' : 'false');
        btnDjLoop.classList.toggle('btn-primary', deckState.isLooping);
        btnDjLoop.classList.toggle('btn-secondary', !deckState.isLooping);
        btnDjLoop.textContent = deckState.isLooping ? '🔁 Looping' : '🔁 Loop';
    }

    function switchQueueMiniTab(tab) {
        const isPending = tab === 'pending';
        if (btnDjTabUpnext) btnDjTabUpnext.classList.toggle('active', !isPending);
        if (btnDjTabPending) btnDjTabPending.classList.toggle('active', isPending);
        if (djUpNextList) djUpNextList.style.display = isPending ? 'none' : '';
        if (djPendingList) djPendingList.style.display = isPending ? '' : 'none';
    }
    if (btnDjTabUpnext) btnDjTabUpnext.addEventListener('click', () => switchQueueMiniTab('upnext'));
    if (btnDjTabPending) btnDjTabPending.addEventListener('click', () => switchQueueMiniTab('pending'));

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
                    updateLoopButtonUI(false);
                    if (djDeckStatusPill) {
                        djDeckStatusPill.textContent = 'STANDBY';
                        djDeckStatusPill.className = 'pill dj-pill-off';
                    }
                    if (djDeckTitle) djDeckTitle.textContent = 'Waiting for track...';
                    if (djDeckArtist) djDeckArtist.textContent = 'Queue is currently idle';
                    if (djDeckDedication) djDeckDedication.style.display = 'none';
                    renderDeckArt('');
                } else {
                    updateLoopButtonUI(Boolean(data.track.is_looping));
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

            if (qRes.ok) {
                const queue = await qRes.json();
                const allItems = Array.isArray(queue) ? queue : [];
                const upcoming = allItems
                    .filter(item => String(item.status || '').toLowerCase() === 'approved')
                    .slice(0, 6);
                const pending = allItems
                    .filter(item => String(item.status || '').toLowerCase() === 'pending')
                    .slice(0, 8);

                if (djPendingCount) {
                    if (pending.length > 0) {
                        djPendingCount.textContent = String(pending.length);
                        djPendingCount.style.display = '';
                    } else {
                        djPendingCount.style.display = 'none';
                    }
                }

                if (djUpNextList) {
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

                            const actions = document.createElement('div');
                            actions.className = 'dj-upnext-actions';
                            if (Number(item.vote_count) > 0) {
                                const votes = document.createElement('span');
                                votes.className = 'badge badge-approved';
                                votes.textContent = `▲ ${item.vote_count}`;
                                actions.appendChild(votes);
                            }
                            if (idx > 0) {
                                const nextBtn = document.createElement('button');
                                nextBtn.type = 'button';
                                nextBtn.className = 'dj-mini-btn';
                                nextBtn.dataset.djPlayNext = String(item.id);
                                nextBtn.title = 'Promote to Play Next';
                                nextBtn.textContent = '⏫';
                                actions.appendChild(nextBtn);
                            }
                            row.appendChild(actions);
                            frag.appendChild(row);
                        });
                        djUpNextList.replaceChildren(frag);
                    }
                }

                if (djPendingList) {
                    if (pending.length === 0) {
                        const empty = document.createElement('div');
                        empty.className = 'dj-upnext-empty';
                        empty.textContent = 'No pending guest requests.';
                        djPendingList.replaceChildren(empty);
                    } else {
                        const frag = document.createDocumentFragment();
                        pending.forEach((item) => {
                            const row = document.createElement('div');
                            row.className = 'dj-upnext-row';
                            const text = document.createElement('div');
                            text.className = 'dj-upnext-row-text';
                            text.textContent = `${item.title || 'Unknown'} — ${item.artist || 'Unknown'}`;
                            row.appendChild(text);

                            const actions = document.createElement('div');
                            actions.className = 'dj-upnext-actions';
                            const okBtn = document.createElement('button');
                            okBtn.type = 'button';
                            okBtn.className = 'dj-mini-btn';
                            okBtn.dataset.djApprove = String(item.id);
                            okBtn.title = 'Approve';
                            okBtn.textContent = '✅';

                            const rejBtn = document.createElement('button');
                            rejBtn.type = 'button';
                            rejBtn.className = 'dj-mini-btn dj-mini-btn-danger';
                            rejBtn.dataset.djReject = String(item.id);
                            rejBtn.title = 'Reject';
                            rejBtn.textContent = '✖';

                            actions.append(okBtn, rejBtn);
                            row.appendChild(actions);
                            frag.appendChild(row);
                        });
                        djPendingList.replaceChildren(frag);
                    }
                }
            }
        } catch (_) {}
    }

    if (djUpNextList) {
        djUpNextList.addEventListener('click', async (e) => {
            const btn = e.target.closest('[data-dj-play-next]');
            if (!btn) return;
            try {
                const res = await fetch(
                    `/admin/api/requests/${encodeURIComponent(btn.dataset.djPlayNext)}/play-next`,
                    { method: 'POST' }
                );
                if (res.ok) {
                    showToast('Track promoted to Play Next', 'success');
                    fetchDeckStatus();
                }
            } catch (_) {}
        });
    }

    if (djPendingList) {
        djPendingList.addEventListener('click', async (e) => {
            const approveBtn = e.target.closest('[data-dj-approve]');
            if (approveBtn) {
                try {
                    const res = await fetch(
                        `/admin/api/requests/${encodeURIComponent(approveBtn.dataset.djApprove)}/approve`,
                        { method: 'POST' }
                    );
                    if (res.ok) {
                        showToast('Request approved', 'success');
                        fetchDeckStatus();
                    }
                } catch (_) {}
                return;
            }
            const rejectBtn = e.target.closest('[data-dj-reject]');
            if (rejectBtn) {
                try {
                    const res = await fetch(
                        `/admin/api/requests/${encodeURIComponent(rejectBtn.dataset.djReject)}/reject`,
                        {
                            method: 'POST',
                            headers: { 'Content-Type': 'application/json' },
                            body: JSON.stringify({ reason: 'Declined from DJ Console' })
                        }
                    );
                    if (res.ok) {
                        showToast('Request rejected');
                        fetchDeckStatus();
                    }
                } catch (_) {}
            }
        });
    }

    async function toggleDeckPause() {
        try {
            const res = await fetch('/admin/api/player/pause', { method: 'POST' });
            if (!res.ok) showToast('Could not toggle pause', 'error');
            fetchDeckStatus();
        } catch (_) {}
    }

    async function advanceDeckNext() {
        try {
            const res = await fetch('/admin/api/player/advance', { method: 'POST' });
            if (!res.ok) {
                const data = await res.json().catch(() => ({}));
                showToast(data.detail || 'No next track to advance to', 'error');
            }
            fetchDeckStatus();
        } catch (_) {}
    }

    if (btnDjPause) btnDjPause.addEventListener('click', toggleDeckPause);
    if (btnDjNext) btnDjNext.addEventListener('click', advanceDeckNext);
    if (btnDjLoop) {
        btnDjLoop.addEventListener('click', async () => {
            if (!deckState.trackId) return;
            try {
                const res = await fetch(
                    `/admin/api/requests/${encodeURIComponent(deckState.trackId)}/toggle_loop`,
                    { method: 'POST' }
                );
                if (res.ok) {
                    const data = await res.json().catch(() => ({}));
                    updateLoopButtonUI(Boolean(data.is_looping));
                    showToast(data.is_looping ? 'Track loop enabled' : 'Track loop disabled');
                }
            } catch (_) {}
        });
    }

    if (djMusicVolume) {
        const endMusicVolDrag = () => { isDraggingMusicVol = false; };
        djMusicVolume.addEventListener('pointerdown', () => { isDraggingMusicVol = true; });
        djMusicVolume.addEventListener('mousedown', () => { isDraggingMusicVol = true; });
        window.addEventListener('pointerup', endMusicVolDrag);
        window.addEventListener('pointercancel', endMusicVolDrag);
        window.addEventListener('mouseup', endMusicVolDrag);
        window.addEventListener('blur', endMusicVolDrag);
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

    // ---- Program Feed Cue Monitor (/api/stream/live.mp3) ----
    function stopProgramCue() {
        isProgramCueOn = false;
        if (djProgramAudio) {
            djProgramAudio.pause();
            djProgramAudio.removeAttribute('src');
            djProgramAudio.load();
        }
        if (djProgramVol) djProgramVol.disabled = true;
        if (djProgramVolVal) djProgramVolVal.textContent = 'Off';
        if (btnDjProgramCue) {
            btnDjProgramCue.setAttribute('aria-pressed', 'false');
            btnDjProgramCue.classList.remove('btn-primary');
            btnDjProgramCue.classList.add('btn-secondary');
        }
    }

    function startProgramCue() {
        if (!djProgramAudio) return;
        isProgramCueOn = true;
        const pct = djProgramVol ? parseInt(djProgramVol.value, 10) : 70;
        djProgramAudio.volume = Math.max(0, Math.min(1, pct / 100));
        if (djProgramVol) djProgramVol.disabled = false;
        if (djProgramVolVal) djProgramVolVal.textContent = `${pct}%`;
        if (btnDjProgramCue) {
            btnDjProgramCue.setAttribute('aria-pressed', 'true');
            btnDjProgramCue.classList.remove('btn-secondary');
            btnDjProgramCue.classList.add('btn-primary');
        }
        djProgramAudio.src = `/api/stream/live.mp3?t=${Date.now()}`;
        const p = djProgramAudio.play();
        if (p && typeof p.catch === 'function') {
            p.catch(() => {
                showToast('Could not autoplay Program Cue stream', 'error');
                stopProgramCue();
            });
        }
    }

    if (btnDjProgramCue) {
        btnDjProgramCue.addEventListener('click', () => {
            if (isProgramCueOn) stopProgramCue();
            else startProgramCue();
        });
    }
    if (djProgramVol) {
        djProgramVol.addEventListener('input', () => {
            const pct = parseInt(djProgramVol.value, 10);
            if (djProgramVolVal) djProgramVolVal.textContent = `${pct}%`;
            if (djProgramAudio) djProgramAudio.volume = Math.max(0, Math.min(1, pct / 100));
            savePrefs();
        });
    }

    // ---- Live TV Banner Announcement Push ----
    async function pushTvAnnouncement(message) {
        try {
            const res = await fetch('/api/dj/announcement', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ message })
            });
            const data = await res.json().catch(() => ({}));
            if (!res.ok) {
                showToast(data.detail || 'Could not update TV banner', 'error');
                return;
            }
            if (djAnnounceInput) djAnnounceInput.value = data.ticker_text || '';
            showToast(
                data.ticker_text ? 'TV announcement updated!' : 'TV announcement cleared',
                'success'
            );
        } catch (_) {
            showToast('Network error updating TV banner', 'error');
        }
    }

    if (djAnnounceForm) {
        djAnnounceForm.addEventListener('submit', (e) => {
            e.preventDefault();
            pushTvAnnouncement(djAnnounceInput ? djAnnounceInput.value.trim() : '');
        });
    }
    if (btnDjAnnounceClear) {
        btnDjAnnounceClear.addEventListener('click', () => pushTvAnnouncement(''));
    }

    // ---- Live DJ Soundboard Pads + SFX Gain + 1–9 / 0 Hotkeys ----
    if (djSfxGain) {
        djSfxGain.addEventListener('input', () => {
            if (djSfxGainVal) djSfxGainVal.textContent = `${djSfxGain.value}%`;
            savePrefs();
        });
    }

    async function triggerSoundboardClip(clipId, padEl) {
        if (padEl) {
            padEl.classList.add('fired');
            setTimeout(() => padEl.classList.remove('fired'), 260);
        }
        const sfxPct = djSfxGain ? parseInt(djSfxGain.value, 10) : 100;
        const gainVal = Math.max(0.1, Math.min(2.0, sfxPct / 100));
        try {
            const res = await fetch(`/api/soundboard/${encodeURIComponent(clipId)}/trigger`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ gain: gainVal })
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
    if (btnDjStopSfx) btnDjStopSfx.addEventListener('click', stopAllSoundboard);

    // ---- Studio Keyboard Hotkeys (Customizable) ----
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
        if (k === hotkeys.mute) {
            isMicMuted = !isMicMuted;
            applyMuteGainAndUI();
        } else if (k === hotkeys.talkover) {
            setTalkover(!isTalkoverActive);
        } else if (k === hotkeys.pause) {
            toggleDeckPause();
        } else if (k === hotkeys.next) {
            advanceDeckNext();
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
        syncHotkeyInputsAndBadges();
        applyMonitorGain();
        applyMuteGainAndUI();
        updateGateControlsUI();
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
            es.addEventListener('display_updated', () => {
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
