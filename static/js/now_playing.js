(function () {
    'use strict';

    const mode = document.body.dataset.mode || 'tv';
    const artEl = document.getElementById('np-display-art');
    const badgeEl = document.getElementById('np-display-badge');
    const titleEl = document.getElementById('np-display-title');
    const artistEl = document.getElementById('np-display-artist');
    const dedEl = document.getElementById('np-display-dedication');
    const fillEl = document.getElementById('np-display-fill');
    const elapsedEl = document.getElementById('np-display-elapsed');
    const durationEl = document.getElementById('np-display-duration');
    const upNextEl = document.getElementById('np-display-upnext');
    const obsCard = document.getElementById('obs-card');

    let state = {
        trackId: null,
        isPlaying: false,
        isPaused: false,
        isLive: false,
        elapsed: 0,
        duration: 0
    };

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
            });
            artEl.replaceChildren(img);
        } else {
            artEl.replaceChildren(createNoteSvg(iconSize));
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
            fragment.appendChild(chip);
        });
        upNextEl.replaceChildren(fragment);
    }

    async function pollNowPlaying() {
        try {
            const res = await fetch('/api/public/now-playing');
            if (!res.ok) return;
            const data = await res.json();

            state.isPlaying = Boolean(data.is_playing);
            state.isPaused = Boolean(data.is_paused);
            state.isLive = Boolean(data.is_live);
            state.elapsed = Number(data.elapsed) || 0;
            state.duration = Number(data.duration) || 0;

            if (!data.track) {
                state.trackId = null;
                if (obsCard) obsCard.classList.add('hidden');
                if (badgeEl) badgeEl.textContent = 'Standby';
                if (titleEl) titleEl.textContent = 'Waiting for music...';
                if (artistEl) artistEl.textContent = 'Submit a request to get the room started';
                if (dedEl) dedEl.style.display = 'none';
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
            renderProgress();
            renderUpNext(data.up_next);
        } catch (err) {
            console.error('Public now-playing poll failed', err);
        }
    }

    renderArt('');
    pollNowPlaying();
    setInterval(pollNowPlaying, 3000);
    setInterval(() => {
        if (state.isPlaying && !state.isPaused && !state.isLive && state.duration > 0) {
            state.elapsed = Math.min(state.duration, state.elapsed + 1);
            renderProgress();
        }
    }, 1000);
})();
