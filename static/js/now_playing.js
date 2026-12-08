(function () {
    'use strict';

    const mode = document.body.dataset.mode || 'tv';
    const params = new URLSearchParams(window.location.search);

    const artEl = document.getElementById('np-display-art');
    const badgeEl = document.getElementById('np-display-badge');
    const titleEl = document.getElementById('np-display-title');
    const artistEl = document.getElementById('np-display-artist');
    const dedEl = document.getElementById('np-display-dedication');
    const fillEl = document.getElementById('np-display-fill');
    const elapsedEl = document.getElementById('np-display-elapsed');
    const durationEl = document.getElementById('np-display-duration');
    const upNextEl = document.getElementById('np-display-upnext');

    // TV-specific elements
    const backdropEl = document.getElementById('tv-backdrop');
    const venueNameEl = document.getElementById('tv-venue-name');
    const djBannerEl = document.getElementById('tv-dj-banner');
    const clockEl = document.getElementById('tv-clock');
    const reactionPillsEl = document.getElementById('tv-reaction-pills');
    const reactionsStageEl = document.getElementById('tv-reactions-stage');
    const visualizerEl = document.getElementById('tv-visualizer');
    const qrCardEl = document.getElementById('tv-qr-card');
    const qrImgEl = document.getElementById('tv-qr-img');
    const tickerWrapEl = document.getElementById('tv-ticker-wrap');
    const tickerTextEl = document.getElementById('tv-ticker-text');

    // OBS-specific elements
    const obsCard = document.getElementById('obs-card');
    const obsDjPill = document.getElementById('obs-dj-pill');
    const obsUpNextLine = document.getElementById('obs-upnext-line');

    const REACTION_EMOJI = {
        fire: '🔥',
        heart: '❤️',
        party: '🎉',
        clap: '👏',
        dance: '💃',
        hands: '🙌'
    };

    function parseHexColor(raw) {
        if (!raw || typeof raw !== 'string') return null;
        const trimmed = raw.trim();
        const withHash = trimmed.startsWith('#') ? trimmed : `#${trimmed}`;
        return /^#[0-9a-fA-F]{6}$/.test(withHash) ? withHash.toLowerCase() : null;
    }

    // OBS query parameter options
    const obsAccentOverride = mode === 'obs' ? parseHexColor(params.get('accent')) : null;
    const obsShowUpNext = mode === 'obs' && params.get('upnext') === '1';
    const obsHideIdle = mode === 'obs' ? params.get('hide_idle') !== '0' : false;

    if (mode === 'obs' && obsCard) {
        const pos = (params.get('pos') || 'bottom-left').toLowerCase();
        if (['bottom-right', 'top-left', 'top-right'].includes(pos)) {
            obsCard.classList.add(`pos-${pos}`);
        }
        const layout = (params.get('layout') || 'card').toLowerCase();
        if (layout === 'compact' || layout === 'bar') {
            obsCard.classList.add(`layout-${layout}`);
        }
        const rawScale = parseFloat(params.get('scale') || '');
        if (Number.isFinite(rawScale) && rawScale >= 0.5 && rawScale <= 2.0 && rawScale !== 1.0) {
            obsCard.style.zoom = String(rawScale);
        }
        if (obsAccentOverride) {
            document.documentElement.style.setProperty('--obs-accent', obsAccentOverride);
        }
    }

    let state = {
        trackId: null,
        isPlaying: false,
        isPaused: false,
        isLive: false,
        elapsed: 0,
        duration: 0,
        showVisualizer: true,
        showReactions: true,
        lastReactionSeq: 0,
        qrLoaded: false
    };

    // Build 24 audio-reactive visualizer bars for TV mode
    const visBars = [];
    const VIS_BAR_COUNT = 24;
    if (mode === 'tv' && visualizerEl) {
        const frag = document.createDocumentFragment();
        for (let i = 0; i < VIS_BAR_COUNT; i++) {
            const bar = document.createElement('div');
            bar.className = 'tv-vis-bar';
            visBars.push(bar);
            frag.appendChild(bar);
        }
        visualizerEl.replaceChildren(frag);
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

    function createNoteSvg(size) {
        const svgNS = 'http://www.w3.org/2000/svg';
        const svg = document.createElementNS(svgNS, 'svg');
        svg.setAttribute('width', String(size));
        svg.setAttribute('height', String(size));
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

    function updateClock() {
        if (!clockEl) return;
        const now = new Date();
        const hh = String(now.getHours()).padStart(2, '0');
        const mm = String(now.getMinutes()).padStart(2, '0');
        clockEl.textContent = `${hh}:${mm}`;
    }

    function renderArt(url) {
        if (!artEl) return;
        const iconSize = mode === 'obs' ? 32 : 96;
        if (isSafeHttpUrl(url)) {
            const img = document.createElement('img');
            img.src = url;
            img.alt = '';
            img.referrerPolicy = 'no-referrer';
            img.addEventListener('error', () => {
                artEl.replaceChildren(createNoteSvg(iconSize));
                if (backdropEl) {
                    backdropEl.classList.remove('visible');
                    backdropEl.replaceChildren();
                }
            });
            artEl.replaceChildren(img);

            if (mode === 'tv' && backdropEl) {
                const bgImg = document.createElement('img');
                bgImg.src = url;
                bgImg.alt = '';
                bgImg.referrerPolicy = 'no-referrer';
                backdropEl.replaceChildren(bgImg);
                backdropEl.classList.add('visible');
            }
        } else {
            artEl.replaceChildren(createNoteSvg(iconSize));
            if (backdropEl) {
                backdropEl.classList.remove('visible');
                backdropEl.replaceChildren();
            }
        }
    }

    function renderProgress() {
        if (state.isLive) {
            if (fillEl) fillEl.style.width = '100%';
            if (elapsedEl) elapsedEl.textContent = 'LIVE';
            if (durationEl) durationEl.textContent = 'LIVE';
            return;
        }
        const pct = state.duration > 0 ? Math.min(100, (state.elapsed / state.duration) * 100) : 0;
        if (fillEl) fillEl.style.width = `${pct}%`;
        if (mode === 'obs') {
            if (elapsedEl) {
                elapsedEl.textContent = state.duration > 0
                    ? `${formatTime(state.elapsed)} / ${formatTime(state.duration)}`
                    : formatTime(state.elapsed);
            }
        } else {
            if (elapsedEl) elapsedEl.textContent = formatTime(state.elapsed);
            if (durationEl) durationEl.textContent = formatTime(state.duration);
        }
    }

    function renderUpNext(items) {
        if (mode === 'obs' && obsUpNextLine) {
            if (obsShowUpNext && items && items.length > 0) {
                const first = items[0];
                const artist = first.artist ? ` — ${first.artist}` : '';
                obsUpNextLine.textContent = `Up Next: ${first.title || 'Unknown'}${artist}`;
                obsUpNextLine.style.display = '';
            } else {
                obsUpNextLine.style.display = 'none';
            }
        }

        if (!upNextEl) return;
        if (!items || items.length === 0) {
            const empty = document.createElement('span');
            empty.style.color = '#8b93a7';
            empty.textContent = 'Queue is empty';
            upNextEl.replaceChildren(empty);
            return;
        }

        const fragment = document.createDocumentFragment();
        items.forEach((item, idx) => {
            const chip = document.createElement('div');
            chip.className = 'tv-upnext-chip';
            const strong = document.createElement('strong');
            strong.textContent = `${idx + 1}. ${item.title || 'Unknown'}`;
            const span = document.createElement('span');
            span.textContent = item.artist ? ` — ${item.artist}` : '';
            chip.append(strong, span);
            if (Number(item.vote_count) > 0) {
                const votes = document.createElement('span');
                votes.className = 'tv-upnext-votes';
                votes.textContent = `▲ ${item.vote_count}`;
                chip.appendChild(votes);
            }
            fragment.appendChild(chip);
        });
        upNextEl.replaceChildren(fragment);
    }

    function renderReactionPills(counts) {
        if (!reactionPillsEl) return;
        if (!state.showReactions || !counts || !counts.total) {
            reactionPillsEl.style.display = 'none';
            reactionPillsEl.replaceChildren();
            return;
        }
        const frag = document.createDocumentFragment();
        Object.keys(REACTION_EMOJI).forEach((key) => {
            const val = Number(counts[key]) || 0;
            if (val <= 0) return;
            const pill = document.createElement('span');
            pill.className = 'tv-reaction-pill';
            pill.textContent = `${REACTION_EMOJI[key]} ${val}`;
            frag.appendChild(pill);
        });
        reactionPillsEl.replaceChildren(frag);
        reactionPillsEl.style.display = frag.childNodes.length > 0 ? '' : 'none';
    }

    function spawnFloatingReaction(reactionKey) {
        if (mode !== 'tv' || !state.showReactions || !reactionsStageEl) return;
        const emoji = REACTION_EMOJI[reactionKey];
        if (!emoji) return;
        const node = document.createElement('div');
        node.className = 'tv-reaction-float';
        node.textContent = emoji;
        const leftPct = 14 + Math.random() * 72;
        node.style.left = `${leftPct.toFixed(1)}%`;
        reactionsStageEl.appendChild(node);
        setTimeout(() => {
            if (node.parentNode) node.parentNode.removeChild(node);
        }, 3400);
    }

    function applyDisplayConfig(display, bustQrCache) {
        if (!display) return;
        const accent = parseHexColor(display.accent_color);
        if (mode === 'tv' && accent) {
            document.documentElement.style.setProperty('--tv-accent', accent);
        } else if (mode === 'obs' && !obsAccentOverride && accent) {
            document.documentElement.style.setProperty('--obs-accent', accent);
        }

        if (venueNameEl && display.venue_name) {
            venueNameEl.textContent = display.venue_name;
            document.title = `${display.venue_name} — Now Playing`;
        }

        state.showVisualizer = display.show_visualizer !== false;
        if (visualizerEl) {
            visualizerEl.style.display = state.showVisualizer ? '' : 'none';
        }

        state.showReactions = display.show_reactions_on_tv !== false;
        if (!state.showReactions && reactionPillsEl) {
            reactionPillsEl.style.display = 'none';
        }

        if (tickerWrapEl && tickerTextEl) {
            const txt = (display.ticker_text || '').trim();
            if (txt) {
                tickerTextEl.textContent = txt;
                tickerWrapEl.style.display = '';
            } else {
                tickerWrapEl.style.display = 'none';
            }
        }

        if (qrCardEl && qrImgEl) {
            if (display.show_qr_on_tv && display.has_public_qr) {
                qrCardEl.style.display = '';
                if (!state.qrLoaded || bustQrCache) {
                    qrImgEl.src = `/api/public/tv-qr.svg?v=${Date.now()}`;
                    state.qrLoaded = true;
                }
            } else {
                qrCardEl.style.display = 'none';
            }
        }
    }

    function applyDjLive(djName) {
        if (djBannerEl) {
            if (djName) {
                djBannerEl.textContent = `🎙️ ON AIR: ${djName}`;
                djBannerEl.style.display = '';
            } else {
                djBannerEl.style.display = 'none';
            }
        }
        if (obsDjPill) {
            if (djName) {
                obsDjPill.textContent = `🎙️ ${djName}`;
                obsDjPill.style.display = '';
            } else {
                obsDjPill.style.display = 'none';
            }
        }
    }

    async function pollNowPlaying(bustQrCache = false) {
        try {
            const res = await fetch('/api/public/now-playing');
            if (!res.ok) return;
            const data = await res.json();

            applyDisplayConfig(data.display, bustQrCache);
            applyDjLive(data.dj_live);

            state.isPlaying = Boolean(data.is_playing);
            state.isPaused = Boolean(data.is_paused);
            state.isLive = Boolean(data.is_live);
            state.elapsed = Number(data.elapsed) || 0;
            state.duration = Number(data.duration) || 0;

            if (!data.track) {
                state.trackId = null;
                if (obsCard) {
                    if (obsHideIdle) obsCard.classList.add('hidden');
                    else obsCard.classList.remove('hidden');
                }
                if (badgeEl) badgeEl.textContent = 'Standby';
                if (titleEl) titleEl.textContent = 'Waiting for music...';
                if (artistEl) artistEl.textContent = 'Submit a request to get the room started';
                if (dedEl) dedEl.style.display = 'none';
                renderReactionPills(null);
                renderArt('');
                renderProgress();
                renderUpNext(data.up_next);
                return;
            }

            if (obsCard) obsCard.classList.remove('hidden');
            if (badgeEl) {
                badgeEl.textContent = state.isPaused
                    ? 'Paused'
                    : (state.isLive ? 'Live Stream' : 'Now Playing');
            }
            if (titleEl) titleEl.textContent = data.track.title || 'Unknown Title';
            if (artistEl) artistEl.textContent = data.track.artist || 'Unknown Artist';
            if (dedEl) {
                if (data.track.dedication) {
                    dedEl.textContent = `💬 "${data.track.dedication}"`;
                    dedEl.style.display = '';
                } else {
                    dedEl.style.display = 'none';
                }
            }
            if (state.trackId !== data.track.id) {
                state.trackId = data.track.id;
                renderArt(data.track.thumbnail_url || '');
            }
            renderReactionPills(data.reactions);
            renderProgress();
            renderUpNext(data.up_next);
        } catch (err) {
            console.error('Public now-playing poll failed', err);
        }
    }

    async function pollReactions(spawnAnimations) {
        if (mode !== 'tv' || !state.showReactions) return;
        try {
            const res = await fetch(`/api/public/reactions?since=${state.lastReactionSeq}`);
            if (!res.ok) return;
            const data = await res.json();
            if (typeof data.latest_seq === 'number') {
                state.lastReactionSeq = Math.max(state.lastReactionSeq, data.latest_seq);
            }
            renderReactionPills(data.counts);
            if (spawnAnimations && Array.isArray(data.recent)) {
                data.recent.slice(-12).forEach((ev, idx) => {
                    setTimeout(() => spawnFloatingReaction(ev.reaction), idx * 140);
                });
            }
        } catch (_) {}
    }

    let visPhase = 0;
    async function pollVisualizerMeters() {
        if (mode !== 'tv' || !state.showVisualizer || visBars.length === 0) return;
        if (document.visibilityState !== 'visible') return;
        try {
            const res = await fetch('/api/public/meters');
            if (!res.ok) return;
            const m = await res.json();
            visPhase += 0.55;
            const left = m.active ? Math.max(0, Math.min(1, Number(m.left_level) || 0)) : 0;
            const right = m.active ? Math.max(0, Math.min(1, Number(m.right_level) || 0)) : 0;
            const half = visBars.length / 2;
            visBars.forEach((bar, idx) => {
                const isLeft = idx < half;
                const base = isLeft ? left : right;
                const distFromCenter = Math.abs(idx - (half - 0.5)) / half;
                const envelope = 1.0 - distFromCenter * 0.52;
                const ripple = 0.72 + 0.28 * Math.sin(visPhase + idx * 0.75);
                const pct = m.active ? Math.max(8, Math.min(100, base * envelope * ripple * 100)) : 8;
                bar.style.height = `${pct.toFixed(1)}%`;
            });
        } catch (_) {}
    }

    // Real-time public SSE stream for instant updates
    let publicSse = null;
    if (typeof EventSource !== 'undefined') {
        publicSse = new EventSource('/api/public/events');
        publicSse.addEventListener('now_playing_updated', () => {
            pollNowPlaying(false);
        });
        publicSse.addEventListener('display_updated', () => {
            pollNowPlaying(true);
        });
        publicSse.addEventListener('reaction_posted', () => {
            pollReactions(true);
        });
    }

    renderArt('');
    updateClock();
    pollNowPlaying(false);
    pollReactions(false);

    setInterval(updateClock, 1000);
    setInterval(() => {
        if (state.isPlaying && !state.isPaused && !state.isLive && state.duration > 0) {
            state.elapsed = Math.min(state.duration, state.elapsed + 1);
            renderProgress();
        }
    }, 1000);

    // Light fallback sync when SSE is open; faster fallback when disconnected
    setInterval(() => {
        if (!publicSse || publicSse.readyState !== EventSource.OPEN) {
            pollNowPlaying(false);
            pollReactions(true);
        }
    }, 5000);
    setInterval(() => {
        pollNowPlaying(false);
    }, 15000);

    if (mode === 'tv') {
        setInterval(pollVisualizerMeters, 220);
    }
})();
