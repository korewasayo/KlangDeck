(function () {
    'use strict';

    const t = (key, fallback) => {
        if (window.KlangI18n && typeof window.KlangI18n.t === 'function') {
            return window.KlangI18n.t(key, fallback);
        }
        return fallback;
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

    function createNoteSvg() {
        const svgNS = 'http://www.w3.org/2000/svg';
        const svg = document.createElementNS(svgNS, 'svg');
        svg.setAttribute('width', '24');
        svg.setAttribute('height', '24');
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

    function buildThumbEl(url, className) {
        const wrap = document.createElement('div');
        wrap.className = className;
        if (isSafeHttpUrl(url)) {
            const img = document.createElement('img');
            img.src = url;
            img.alt = '';
            img.loading = 'lazy';
            img.referrerPolicy = 'no-referrer';
            img.addEventListener('error', () => {
                wrap.replaceChildren(createNoteSvg());
            });
            wrap.appendChild(img);
        } else {
            wrap.appendChild(createNoteSvg());
        }
        return wrap;
    }

    function formatDuration(secs) {
        const total = Math.max(0, Math.floor(Number(secs) || 0));
        const m = Math.floor(total / 60);
        const s = total % 60;
        return `${m}:${String(s).padStart(2, '0')}`;
    }

    function formatEta(waitSecs) {
        if (waitSecs === null || waitSecs === undefined) return '';
        const secs = Math.max(0, Math.round(Number(waitSecs) || 0));
        if (secs < 45) return t('eta_up_next', 'Up next');
        const mins = Math.round(secs / 60);
        if (mins < 60) return `~${mins} min`;
        const h = Math.floor(mins / 60);
        const rem = mins % 60;
        return `~${h}h ${rem}m`;
    }

    // Tab Switching
    function switchTab(btn, tabId) {
        document.querySelectorAll('.tab-btn').forEach(b => {
            b.classList.remove('active');
            b.setAttribute('aria-selected', 'false');
        });
        document.querySelectorAll('.tab-pane').forEach(pane => pane.classList.remove('active'));

        if (btn) {
            btn.classList.add('active');
            btn.setAttribute('aria-selected', 'true');
        }
        const target = document.getElementById(`tab-${tabId}`);
        if (target) {
            target.classList.add('active');
        }
        if (tabId === 'mine') {
            fetchMyRequests();
        }
        if (tabId === 'catalog') {
            fetchCatalogPlaylists().then(fetchCatalog);
        }
        if (tabId === 'favorites') {
            fetchFavorites();
        }
    }

    document.querySelectorAll('.tab-btn[data-tab]').forEach(btn => {
        btn.addEventListener('click', () => switchTab(btn, btn.dataset.tab));
    });

    // Toast Notifications (XSS-safe: textContent only)
    function showToast(message, type = 'success') {
        const container = document.getElementById('toast-container');
        if (!container) return;
        const toast = document.createElement('div');
        toast.className = `toast ${type}`;
        const prefix = type === 'success' ? '✅ ' : (type === 'info' ? '🎵 ' : '❌ ');
        toast.textContent = prefix + String(message ?? '');
        container.appendChild(toast);

        setTimeout(() => {
            if (toast.parentNode) {
                toast.parentNode.removeChild(toast);
            }
        }, 5000);
    }

    // ---- Live Now Playing ----
    let npElapsed = 0;
    let npDuration = 0;
    let npIsPlaying = false;
    let npIsPaused = false;
    let npIsLive = false;
    let npTrackId = null;

    const REACTION_KEYS = ['fire', 'heart', 'party', 'clap', 'dance', 'hands'];

    function updateReactionCountsUI(counts) {
        const src = counts || {};
        REACTION_KEYS.forEach((key) => {
            const el = document.getElementById(`rx-count-${key}`);
            if (el) el.textContent = String(Number(src[key]) || 0);
        });
    }

    function updateNowPlayingFavButton(isFav) {
        const btn = document.getElementById('btn-np-favorite');
        if (!btn) return;
        const active = Boolean(isFav);
        btn.classList.toggle('active', active);
        btn.setAttribute('aria-pressed', active ? 'true' : 'false');
        btn.textContent = active ? '♥' : '♡';
    }

    function renderNowPlayingTime() {
        const timeEl = document.getElementById('np-time');
        const fillEl = document.getElementById('np-progress-fill');
        if (!timeEl || !fillEl) return;
        if (npIsLive) {
            timeEl.textContent = t('live_stream', 'LIVE STREAM');
            fillEl.style.width = '100%';
            return;
        }
        timeEl.textContent = `${formatDuration(npElapsed)} / ${formatDuration(npDuration)}`;
        const pct = npDuration > 0 ? Math.min(100, (npElapsed / npDuration) * 100) : 0;
        fillEl.style.width = `${pct}%`;
    }

    async function fetchNowPlaying() {
        try {
            const res = await fetch('/api/requests/now-playing');
            if (!res.ok) return;
            const data = await res.json();
            const card = document.getElementById('now-playing-card');
            if (!card) return;

            const venueNameEl = document.getElementById('guest-venue-name');
            if (venueNameEl && data.venue_name) {
                venueNameEl.textContent = data.venue_name;
            }
            const catalogTabBtn = document.getElementById('tab-btn-catalog');
            if (catalogTabBtn && typeof data.public_guest_library_browse === 'boolean') {
                catalogTabBtn.style.display = data.public_guest_library_browse ? '' : 'none';
            }

            if (!data.track) {
                card.style.display = 'none';
                npIsPlaying = false;
                npTrackId = null;
                updateReactionCountsUI(null);
                updateNowPlayingFavButton(false);
                return;
            }

            card.style.display = '';
            npIsPlaying = Boolean(data.is_playing);
            npIsPaused = Boolean(data.is_paused);
            npIsLive = Boolean(data.is_live);
            npElapsed = Number(data.elapsed) || 0;
            npDuration = Number(data.duration) || 0;

            const djPill = document.getElementById('np-dj-pill');
            if (djPill) {
                if (data.dj_live) {
                    djPill.textContent = `🎙️ ON AIR: ${data.dj_live}`;
                    djPill.style.display = '';
                } else {
                    djPill.style.display = 'none';
                }
            }

            updateReactionCountsUI(data.reactions);
            updateNowPlayingFavButton(data.user_favorited);

            const pill = document.getElementById('np-status-pill');
            if (pill) {
                if (npIsPaused) {
                    pill.textContent = t('paused', 'Paused');
                } else if (npIsLive) {
                    pill.textContent = t('live_badge', 'Live');
                } else {
                    pill.textContent = t('now_playing', 'Now Playing');
                }
            }

            const titleEl = document.getElementById('np-title');
            const artistEl = document.getElementById('np-artist');
            const dedEl = document.getElementById('np-dedication');
            const artEl = document.getElementById('np-art');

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
            if (artEl && npTrackId !== data.track.id) {
                npTrackId = data.track.id;
                const thumb = buildThumbEl(data.track.thumbnail_url, 'np-art-inner');
                artEl.replaceChildren(thumb);
            }

            renderNowPlayingTime();

            const skipBtn = document.getElementById('btn-vote-skip');
            if (skipBtn) {
                const thr = Number(data.skip_threshold) || 0;
                if (thr > 0) {
                    const votes = Number(data.skip_votes) || 0;
                    const voted = Boolean(data.user_voted_skip);
                    skipBtn.style.display = '';
                    skipBtn.className = voted ? 'btn btn-warning btn-sm' : 'btn btn-secondary btn-sm';
                    skipBtn.textContent = `⏭️ Skip (${votes}/${thr})`;
                } else {
                    skipBtn.style.display = 'none';
                }
            }
        } catch (err) {
            console.error('Failed to fetch now playing', err);
        }
    }

    const npFavBtn = document.getElementById('btn-np-favorite');
    if (npFavBtn) {
        npFavBtn.addEventListener('click', async () => {
            if (!npTrackId) return;
            try {
                const res = await fetch('/api/requests/favorites/toggle', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ request_id: npTrackId })
                });
                const data = await res.json().catch(() => ({}));
                if (!res.ok) {
                    showToast(data.detail || 'Could not update favorite', 'error');
                    return;
                }
                updateNowPlayingFavButton(data.favorited);
                showToast(
                    data.favorited
                        ? t('toast_fav_added', 'Saved to Favorites!')
                        : t('toast_fav_removed', 'Removed from Favorites.'),
                    'info'
                );
                const favPane = document.getElementById('tab-favorites');
                if (favPane && favPane.classList.contains('active')) {
                    fetchFavorites();
                }
            } catch (_) {
                showToast(t('network_error', 'Network error occurred'), 'error');
            }
        });
    }

    const reactionsBar = document.getElementById('np-reactions-bar');
    if (reactionsBar) {
        reactionsBar.addEventListener('click', async (e) => {
            const btn = e.target.closest('[data-react]');
            if (!btn) return;
            const reaction = btn.dataset.react;
            try {
                const res = await fetch('/api/requests/now-playing/react', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ reaction })
                });
                const data = await res.json().catch(() => ({}));
                if (!res.ok) {
                    showToast(data.detail || 'Could not send reaction', 'error');
                    return;
                }
                updateReactionCountsUI(data.counts);
            } catch (_) {
                showToast(t('network_error', 'Network error occurred'), 'error');
            }
        });
    }

    const voteSkipBtn = document.getElementById('btn-vote-skip');
    if (voteSkipBtn) {
        voteSkipBtn.addEventListener('click', async () => {
            try {
                const res = await fetch('/api/requests/now-playing/skip-vote', { method: 'POST' });
                const data = await res.json().catch(() => ({}));
                if (!res.ok) {
                    showToast(data.detail || 'Could not cast skip vote', 'error');
                    return;
                }
                if (data.skipped) {
                    showToast('Track skipped by guest vote!');
                } else {
                    showToast(data.voted
                        ? `Skip vote recorded (${data.skip_votes}/${data.skip_threshold})`
                        : `Skip vote removed (${data.skip_votes}/${data.skip_threshold})`);
                }
                fetchNowPlaying();
            } catch (_) {
                showToast('Network error occurred', 'error');
            }
        });
    }

    setInterval(() => {
        if (npIsPlaying && !npIsPaused && !npIsLive && npDuration > 0) {
            npElapsed = Math.min(npDuration, npElapsed + 1);
            renderNowPlayingTime();
        }
    }, 1000);

    // ---- Search Preview ----
    const searchBtn = document.getElementById('btn-search-preview');
    const searchResultsEl = document.getElementById('search-results');

    async function runSearchPreview() {
        const titleInput = document.getElementById('title');
        if (!titleInput || !searchResultsEl) return;
        const query = titleInput.value.trim();
        if (query.length < 2) {
            showToast(t('search_too_short', 'Enter at least 2 characters to search.'), 'error');
            return;
        }

        try {
            if (searchBtn) {
                searchBtn.disabled = true;
                searchBtn.textContent = t('searching', 'Searching...');
            }
            const res = await fetch(`/api/requests/search?q=${encodeURIComponent(query)}&limit=5`);
            if (!res.ok) {
                const err = await res.json().catch(() => ({}));
                showToast(err.detail || t('search_failed', 'Search failed'), 'error');
                return;
            }
            const items = await res.json();
            renderSearchResults(items);
        } catch (_) {
            showToast(t('network_error', 'Network error occurred'), 'error');
        } finally {
            if (searchBtn) {
                searchBtn.disabled = false;
                searchBtn.textContent = t('btn_search', '🔍 Search');
            }
        }
    }

    function renderSearchResults(items) {
        if (!searchResultsEl) return;
        searchResultsEl.style.display = 'block';
        if (!items || items.length === 0) {
            const empty = document.createElement('div');
            empty.className = 'queue-empty';
            empty.textContent = t('search_empty', 'No matching tracks found.');
            searchResultsEl.replaceChildren(empty);
            return;
        }

        const fragment = document.createDocumentFragment();
        items.forEach(item => {
            const row = document.createElement('div');
            row.className = 'search-result-item';

            row.appendChild(buildThumbEl(item.thumbnail_url, 'queue-thumb'));

            const info = document.createElement('div');
            info.className = 'queue-details';

            const titleEl = document.createElement('div');
            titleEl.className = 'queue-title';
            titleEl.textContent = item.title || 'Unknown Title';

            const subEl = document.createElement('div');
            subEl.className = 'queue-artist';
            const dur = item.duration_seconds > 0 ? ` · ${formatDuration(item.duration_seconds)}` : '';
            subEl.textContent = `${item.artist || 'Unknown Artist'}${dur}`;

            info.append(titleEl, subEl);

            const actions = document.createElement('div');
            actions.className = 'search-result-actions';

            const pickBtn = document.createElement('button');
            pickBtn.type = 'button';
            pickBtn.className = 'btn btn-secondary btn-sm';
            pickBtn.textContent = t('btn_select', 'Select');
            pickBtn.dataset.pickUrl = item.url || '';
            pickBtn.dataset.pickArtist = item.artist || '';
            pickBtn.dataset.pickTitle = item.title || '';

            const quickBtn = document.createElement('button');
            quickBtn.type = 'button';
            quickBtn.className = 'btn btn-primary btn-sm';
            quickBtn.textContent = t('btn_quick_request', 'Request');
            quickBtn.dataset.quickUrl = item.url || '';
            quickBtn.dataset.quickArtist = item.artist || '';

            actions.append(pickBtn, quickBtn);
            row.append(info, actions);
            fragment.appendChild(row);
        });
        searchResultsEl.replaceChildren(fragment);
    }

    if (searchBtn) {
        searchBtn.addEventListener('click', runSearchPreview);
    }

    if (searchResultsEl) {
        searchResultsEl.addEventListener('click', async (e) => {
            const pick = e.target.closest('[data-pick-url]');
            if (pick) {
                const titleInput = document.getElementById('title');
                const artistInput = document.getElementById('artist');
                if (titleInput) titleInput.value = pick.dataset.pickUrl || '';
                if (artistInput) artistInput.value = pick.dataset.pickArtist || '';
                searchResultsEl.style.display = 'none';
                showToast(`Selected: ${pick.dataset.pickTitle || 'track'}`, 'info');
                return;
            }
            const quick = e.target.closest('[data-quick-url]');
            if (quick) {
                const ded = document.getElementById('dedication')?.value || '';
                await submitTextTrack(quick.dataset.quickUrl || '', quick.dataset.quickArtist || '', ded);
                searchResultsEl.style.display = 'none';
            }
        });
    }

    // ---- Text Request Submission ----
    async function submitTextTrack(title, artist, dedication) {
        const textForm = document.getElementById('text-request-form');
        const btn = textForm ? textForm.querySelector('button[type="submit"]') : null;
        try {
            if (btn) {
                btn.disabled = true;
                btn.textContent = t('submitting', 'Submitting...');
            }

            const formData = new FormData();
            formData.append('title', title);
            formData.append('artist', artist);
            if (dedication && dedication.trim()) {
                formData.append('dedication', dedication.trim());
            }
            formData.append('type', 'text');

            const response = await fetch('/api/requests/submit', {
                method: 'POST',
                body: formData
            });

            if (response.ok) {
                showToast(t('toast_submitted', 'Request submitted successfully!'));
                if (textForm) textForm.reset();
                if (searchResultsEl) searchResultsEl.style.display = 'none';
                fetchQueue();
                fetchMyRequests();
            } else {
                const data = await response.json().catch(() => ({}));
                showToast(data.detail || t('toast_submit_failed', 'Failed to submit request'), 'error');
            }
        } catch (_) {
            showToast(t('network_error', 'Network error occurred'), 'error');
        } finally {
            if (btn) {
                btn.disabled = false;
                btn.textContent = t('btn_submit', 'Submit Request');
            }
        }
    }

    const textForm = document.getElementById('text-request-form');
    if (textForm) {
        textForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const title = document.getElementById('title').value;
            const artist = document.getElementById('artist').value;
            const dedication = document.getElementById('dedication')?.value || '';
            await submitTextTrack(title, artist, dedication);
        });
    }

    // ---- File Upload Logic ----
    let selectedFile = null;
    const dropZone = document.getElementById('drop-zone');
    const fileInput = document.getElementById('file_input');
    const uploadBtn = document.getElementById('upload-btn');
    const fileNameDisplay = document.getElementById('file-name-display');

    function handleFileSelect(files) {
        if (files && files.length > 0) {
            selectedFile = files[0];
            if (selectedFile.size > 50 * 1024 * 1024) {
                showToast(t('file_too_large', 'File is larger than 50MB limit'), 'error');
                if (fileInput) fileInput.value = '';
                selectedFile = null;
                if (uploadBtn) uploadBtn.disabled = true;
                if (fileNameDisplay) fileNameDisplay.textContent = '';
                return;
            }
            if (fileNameDisplay) {
                fileNameDisplay.textContent = `Selected: ${selectedFile.name}`;
            }
            if (uploadBtn) uploadBtn.disabled = false;

            const upTitle = document.getElementById('up_title');
            if (upTitle && !upTitle.value) {
                upTitle.value = selectedFile.name.replace(/\.[^/.]+$/, '');
            }
        }
    }

    if (dropZone && fileInput) {
        dropZone.addEventListener('click', (e) => {
            if (e.target !== fileInput) {
                fileInput.click();
            }
        });

        dropZone.addEventListener('keydown', (e) => {
            if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                fileInput.click();
            }
        });

        dropZone.addEventListener('dragover', (e) => {
            e.preventDefault();
            dropZone.classList.add('dragover');
        });

        dropZone.addEventListener('dragleave', () => {
            dropZone.classList.remove('dragover');
        });

        dropZone.addEventListener('drop', (e) => {
            e.preventDefault();
            dropZone.classList.remove('dragover');
            if (e.dataTransfer && e.dataTransfer.files.length) {
                fileInput.files = e.dataTransfer.files;
                handleFileSelect(fileInput.files);
            }
        });

        fileInput.addEventListener('change', (e) => {
            handleFileSelect(e.target.files);
        });
    }

    const uploadForm = document.getElementById('upload-request-form');
    if (uploadForm) {
        uploadForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            if (!selectedFile) return;

            const title = document.getElementById('up_title').value;
            const artist = document.getElementById('up_artist').value;
            const dedication = document.getElementById('up_dedication')?.value || '';

            try {
                uploadBtn.disabled = true;
                uploadBtn.textContent = t('uploading', 'Uploading...');

                const formData = new FormData();
                formData.append('title', title);
                formData.append('artist', artist);
                if (dedication.trim()) {
                    formData.append('dedication', dedication.trim());
                }
                formData.append('file', selectedFile);
                formData.append('type', 'upload');

                const response = await fetch('/api/requests/upload', {
                    method: 'POST',
                    body: formData
                });

                if (response.ok) {
                    showToast(t('toast_uploaded', 'File uploaded and requested successfully!'));
                    uploadForm.reset();
                    if (fileNameDisplay) fileNameDisplay.textContent = '';
                    selectedFile = null;
                    fetchQueue();
                    fetchMyRequests();
                } else {
                    const data = await response.json().catch(() => ({}));
                    showToast(data.detail || t('toast_upload_failed', 'Failed to upload file'), 'error');
                }
            } catch (_) {
                showToast(t('network_error', 'Network error occurred during upload'), 'error');
            } finally {
                uploadBtn.textContent = t('btn_upload', 'Upload & Request');
                uploadBtn.disabled = selectedFile == null;
            }
        });
    }

    // ---- Shared Queue Helpers ----
    function getBadgeClass(status) {
        switch (String(status || '').toLowerCase()) {
            case 'pending': return 'badge-pending';
            case 'approved': return 'badge-approved';
            case 'playing': return 'badge-playing';
            case 'played': return 'badge-played';
            case 'rejected': return 'badge-rejected';
            default: return 'badge-played';
        }
    }

    // ---- Queue Fetching & Upvoting ----
    const notifiedNextIds = new Set();

    async function toggleVote(requestId) {
        try {
            const res = await fetch(`/api/requests/${encodeURIComponent(requestId)}/vote`, {
                method: 'POST'
            });
            if (!res.ok) {
                const data = await res.json().catch(() => ({}));
                showToast(data.detail || 'Could not toggle vote', 'error');
                return;
            }
            fetchQueue();
        } catch (_) {
            showToast(t('network_error', 'Network error occurred'), 'error');
        }
    }

    async function fetchQueue() {
        try {
            const response = await fetch('/api/requests/queue');
            if (!response.ok) return;

            const queue = await response.json();
            const queueList = document.getElementById('queue-list');
            if (!queueList) return;

            if (!queue || queue.length === 0) {
                const empty = document.createElement('p');
                empty.className = 'queue-empty';
                empty.textContent = t('queue_empty', 'The queue is currently empty.');
                queueList.replaceChildren(empty);
                return;
            }

            const fragment = document.createDocumentFragment();
            queue.forEach((item, index) => {
                const status = String(item.status || '').toLowerCase();

                if (item.is_mine && item.queue_position === 1 && !notifiedNextIds.has(item.id)) {
                    notifiedNextIds.add(item.id);
                    showToast(
                        `${t('your_song_next', 'Your song is up next!')} ${item.title || ''}`,
                        'info'
                    );
                }

                const row = document.createElement('div');
                row.className = 'queue-item';

                const num = document.createElement('div');
                num.className = 'queue-number';
                num.textContent = status === 'playing' ? '▶' : String(index + 1);

                const thumb = buildThumbEl(item.thumbnail_url, 'queue-thumb');

                const details = document.createElement('div');
                details.className = 'queue-details';

                const titleEl = document.createElement('div');
                titleEl.className = 'queue-title';
                titleEl.style.color = status === 'playing' ? 'var(--accent-green)' : 'inherit';
                titleEl.textContent = item.title || 'Unknown Title';

                const artistEl = document.createElement('div');
                artistEl.className = 'queue-artist';
                artistEl.textContent = item.artist || 'Unknown Artist';

                details.append(titleEl, artistEl);

                if (item.dedication) {
                    const dedEl = document.createElement('div');
                    dedEl.className = 'queue-dedication';
                    dedEl.textContent = `💬 "${item.dedication}"`;
                    details.appendChild(dedEl);
                }

                const meta = document.createElement('div');
                meta.className = 'queue-meta';

                if (item.is_mine) {
                    const minePill = document.createElement('span');
                    minePill.className = 'badge badge-approved';
                    minePill.textContent = t('badge_yours', 'Yours');
                    meta.appendChild(minePill);
                }

                if (status === 'approved' && item.estimated_wait_seconds !== null && item.estimated_wait_seconds !== undefined) {
                    const etaSpan = document.createElement('span');
                    etaSpan.className = 'eta-pill';
                    etaSpan.textContent = formatEta(item.estimated_wait_seconds);
                    meta.appendChild(etaSpan);
                }

                if (status === 'approved') {
                    const voteBtn = document.createElement('button');
                    voteBtn.type = 'button';
                    voteBtn.className = `vote-btn${item.user_voted ? ' voted' : ''}`;
                    voteBtn.dataset.voteId = String(item.id);
                    voteBtn.setAttribute('aria-pressed', item.user_voted ? 'true' : 'false');
                    voteBtn.setAttribute(
                        'aria-label',
                        `Upvote ${item.title || 'track'} (${item.vote_count || 0} votes)`
                    );
                    voteBtn.textContent = `▲ ${item.vote_count || 0}`;
                    meta.appendChild(voteBtn);
                }

                if (item.is_looping) {
                    const loopSpan = document.createElement('span');
                    loopSpan.title = 'This track will repeat';
                    loopSpan.style.fontSize = '1.05rem';
                    loopSpan.style.color = 'var(--accent-blue)';
                    loopSpan.textContent = '🔁';
                    meta.appendChild(loopSpan);
                }

                const badge = document.createElement('span');
                badge.className = `badge ${getBadgeClass(status)}`;
                badge.textContent = status;
                meta.appendChild(badge);

                row.append(num, thumb, details, meta);
                fragment.appendChild(row);
            });

            queueList.replaceChildren(fragment);
        } catch (err) {
            console.error('Failed to fetch queue', err);
        }
    }

    const queueListEl = document.getElementById('queue-list');
    if (queueListEl) {
        queueListEl.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-vote-id]');
            if (!btn) return;
            toggleVote(btn.dataset.voteId);
        });
    }

    // ---- My Requests Panel ----
    async function cancelMyRequest(requestId) {
        try {
            const res = await fetch(`/api/requests/${encodeURIComponent(requestId)}/cancel`, {
                method: 'DELETE'
            });
            if (!res.ok) {
                const data = await res.json().catch(() => ({}));
                showToast(data.detail || 'Could not cancel request', 'error');
                return;
            }
            showToast(t('toast_cancelled', 'Request cancelled.'));
            fetchMyRequests();
            fetchQueue();
        } catch (_) {
            showToast(t('network_error', 'Network error occurred'), 'error');
        }
    }

    async function fetchMyRequests() {
        const listEl = document.getElementById('my-requests-list');
        if (!listEl) return;
        try {
            const res = await fetch('/api/requests/mine');
            if (!res.ok) return;
            const rows = await res.json();
            if (!rows || rows.length === 0) {
                const empty = document.createElement('p');
                empty.className = 'queue-empty';
                empty.textContent = t('mine_empty', 'You have not submitted any requests yet.');
                listEl.replaceChildren(empty);
                return;
            }

            const fragment = document.createDocumentFragment();
            rows.forEach(item => {
                const status = String(item.status || '').toLowerCase();
                const row = document.createElement('div');
                row.className = 'queue-item';

                row.appendChild(buildThumbEl(item.thumbnail_url, 'queue-thumb'));

                const details = document.createElement('div');
                details.className = 'queue-details';

                const titleEl = document.createElement('div');
                titleEl.className = 'queue-title';
                titleEl.textContent = item.title || 'Unknown Title';

                const artistEl = document.createElement('div');
                artistEl.className = 'queue-artist';
                artistEl.textContent = item.artist || 'Unknown Artist';
                details.append(titleEl, artistEl);

                if (item.dedication) {
                    const ded = document.createElement('div');
                    ded.className = 'queue-dedication';
                    ded.textContent = `💬 "${item.dedication}"`;
                    details.appendChild(ded);
                }

                if (status === 'rejected' && item.reject_reason) {
                    const rej = document.createElement('div');
                    rej.className = 'queue-reject-reason';
                    rej.textContent = `${t('reject_reason_label', 'Reason')}: ${item.reject_reason}`;
                    details.appendChild(rej);
                }

                const meta = document.createElement('div');
                meta.className = 'queue-meta';

                if (status === 'approved' && item.queue_position) {
                    const pos = document.createElement('span');
                    pos.className = 'eta-pill';
                    const eta = formatEta(item.estimated_wait_seconds);
                    pos.textContent = `#${item.queue_position} · ${eta}`;
                    meta.appendChild(pos);
                }

                const badge = document.createElement('span');
                badge.className = `badge ${getBadgeClass(status)}`;
                badge.textContent = status;
                meta.appendChild(badge);

                if (item.can_cancel) {
                    const cancelBtn = document.createElement('button');
                    cancelBtn.type = 'button';
                    cancelBtn.className = 'btn btn-danger btn-sm';
                    cancelBtn.dataset.cancelId = String(item.id);
                    cancelBtn.textContent = t('btn_cancel', 'Cancel');
                    meta.appendChild(cancelBtn);
                }

                row.append(details, meta);
                fragment.appendChild(row);
            });
            listEl.replaceChildren(fragment);
        } catch (err) {
            console.error('Failed to load my requests', err);
        }
    }

    const myRequestsEl = document.getElementById('my-requests-list');
    if (myRequestsEl) {
        myRequestsEl.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-cancel-id]');
            if (!btn) return;
            cancelMyRequest(btn.dataset.cancelId);
        });
    }

    const refreshMineBtn = document.getElementById('btn-refresh-mine');
    if (refreshMineBtn) {
        refreshMineBtn.addEventListener('click', fetchMyRequests);
    }

    // ---- Browse Venue Catalog Panel ----
    let selectedCatalogPlaylistId = null;

    async function fetchCatalogPlaylists() {
        const wrap = document.getElementById('catalog-playlists');
        if (!wrap) return;
        try {
            const res = await fetch('/api/requests/catalog/playlists');
            if (!res.ok) {
                wrap.replaceChildren();
                return;
            }
            const data = await res.json();
            const playlists = Array.isArray(data.playlists) ? data.playlists : [];
            const frag = document.createDocumentFragment();

            const allBtn = document.createElement('button');
            allBtn.type = 'button';
            allBtn.className = `catalog-pill${selectedCatalogPlaylistId === null ? ' active' : ''}`;
            allBtn.dataset.catalogPlaylist = '';
            allBtn.textContent = t('catalog_all_playlists', 'All Tracks');
            frag.appendChild(allBtn);

            playlists.forEach((pl) => {
                const btn = document.createElement('button');
                btn.type = 'button';
                btn.className = `catalog-pill${selectedCatalogPlaylistId === pl.id ? ' active' : ''}`;
                btn.dataset.catalogPlaylist = String(pl.id);
                btn.textContent = `${pl.name} (${pl.track_count})`;
                frag.appendChild(btn);
            });
            wrap.replaceChildren(frag);
        } catch (_) {}
    }

    async function fetchCatalog() {
        const listEl = document.getElementById('catalog-list');
        if (!listEl) return;
        const searchEl = document.getElementById('catalog-search');
        const q = searchEl ? searchEl.value.trim() : '';
        const qs = new URLSearchParams();
        if (q) qs.set('q', q);
        if (selectedCatalogPlaylistId !== null) qs.set('playlist_id', String(selectedCatalogPlaylistId));
        qs.set('limit', '40');

        try {
            const res = await fetch(`/api/requests/catalog?${qs.toString()}`);
            if (res.status === 403) {
                const msg = document.createElement('p');
                msg.className = 'queue-empty';
                msg.textContent = t('catalog_disabled', 'Venue catalog browsing is currently disabled.');
                listEl.replaceChildren(msg);
                return;
            }
            if (!res.ok) return;
            const data = await res.json();
            const items = Array.isArray(data.items) ? data.items : [];
            if (items.length === 0) {
                const empty = document.createElement('p');
                empty.className = 'queue-empty';
                empty.textContent = t('catalog_empty', 'No matching tracks in the venue catalog.');
                listEl.replaceChildren(empty);
                return;
            }

            const frag = document.createDocumentFragment();
            items.forEach((item) => {
                const row = document.createElement('div');
                row.className = 'queue-item';

                row.appendChild(buildThumbEl(item.thumbnail_url, 'queue-thumb'));

                const details = document.createElement('div');
                details.className = 'queue-details';
                const titleEl = document.createElement('div');
                titleEl.className = 'queue-title';
                titleEl.textContent = item.title || 'Unknown Title';
                const artistEl = document.createElement('div');
                artistEl.className = 'queue-artist';
                const dur = item.duration_seconds > 0 ? ` · ${formatDuration(item.duration_seconds)}` : '';
                const plays = item.play_count > 0 ? ` · ${item.play_count}×` : '';
                artistEl.textContent = `${item.artist || 'Unknown Artist'}${dur}${plays}`;
                details.append(titleEl, artistEl);

                const meta = document.createElement('div');
                meta.className = 'queue-meta';

                const favBtn = document.createElement('button');
                favBtn.type = 'button';
                favBtn.className = `btn btn-secondary btn-sm fav-btn${item.is_favorite ? ' active' : ''}`;
                favBtn.dataset.catalogFavId = String(item.id);
                favBtn.setAttribute('aria-pressed', item.is_favorite ? 'true' : 'false');
                favBtn.textContent = item.is_favorite ? '♥' : '♡';
                meta.appendChild(favBtn);

                if (item.in_queue) {
                    const queuedBadge = document.createElement('span');
                    queuedBadge.className = 'badge badge-approved';
                    queuedBadge.textContent = t('catalog_in_queue', 'In Queue');
                    meta.appendChild(queuedBadge);
                } else {
                    const reqBtn = document.createElement('button');
                    reqBtn.type = 'button';
                    reqBtn.className = 'btn btn-primary btn-sm';
                    reqBtn.dataset.catalogReqId = String(item.id);
                    reqBtn.textContent = t('btn_quick_request', 'Request');
                    meta.appendChild(reqBtn);
                }

                row.append(details, meta);
                frag.appendChild(row);
            });
            listEl.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to load catalog', err);
        }
    }

    async function requestCatalogTrack(mediaId, fallbackQuery, fallbackArtist) {
        const dedEl = document.getElementById('catalog-dedication');
        const dedication = dedEl ? dedEl.value.trim() : '';
        try {
            const res = await fetch(`/api/requests/catalog/${encodeURIComponent(mediaId)}/request`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ dedication })
            });
            if (res.status === 403 && fallbackQuery) {
                await submitTextTrack(fallbackQuery, fallbackArtist || '', '');
                return;
            }
            const data = await res.json().catch(() => ({}));
            if (!res.ok) {
                showToast(data.detail || t('toast_submit_failed', 'Failed to submit request'), 'error');
                return;
            }
            showToast(t('toast_submitted', 'Request submitted successfully!'));
            if (dedEl) dedEl.value = '';
            fetchQueue();
            fetchCatalog();
        } catch (_) {
            showToast(t('network_error', 'Network error occurred'), 'error');
        }
    }

    const catalogPlaylistsEl = document.getElementById('catalog-playlists');
    if (catalogPlaylistsEl) {
        catalogPlaylistsEl.addEventListener('click', (e) => {
            const pill = e.target.closest('[data-catalog-playlist]');
            if (!pill) return;
            const raw = pill.dataset.catalogPlaylist;
            selectedCatalogPlaylistId = raw ? parseInt(raw, 10) : null;
            catalogPlaylistsEl.querySelectorAll('.catalog-pill').forEach(p => p.classList.remove('active'));
            pill.classList.add('active');
            fetchCatalog();
        });
    }

    const catalogSearchBtn = document.getElementById('btn-catalog-search');
    const catalogSearchInput = document.getElementById('catalog-search');
    if (catalogSearchBtn) {
        catalogSearchBtn.addEventListener('click', fetchCatalog);
    }
    if (catalogSearchInput) {
        let catalogSearchTimer = null;
        catalogSearchInput.addEventListener('input', () => {
            clearTimeout(catalogSearchTimer);
            catalogSearchTimer = setTimeout(fetchCatalog, 260);
        });
        catalogSearchInput.addEventListener('keydown', (e) => {
            if (e.key === 'Enter') {
                e.preventDefault();
                clearTimeout(catalogSearchTimer);
                fetchCatalog();
            }
        });
    }

    const catalogListEl = document.getElementById('catalog-list');
    if (catalogListEl) {
        catalogListEl.addEventListener('click', async (e) => {
            const reqBtn = e.target.closest('[data-catalog-req-id]');
            if (reqBtn) {
                reqBtn.disabled = true;
                await requestCatalogTrack(reqBtn.dataset.catalogReqId);
                reqBtn.disabled = false;
                return;
            }
            const favBtn = e.target.closest('[data-catalog-fav-id]');
            if (favBtn) {
                const libId = parseInt(favBtn.dataset.catalogFavId, 10);
                try {
                    const res = await fetch('/api/requests/favorites/toggle', {
                        method: 'POST',
                        headers: { 'Content-Type': 'application/json' },
                        body: JSON.stringify({ media_library_id: libId })
                    });
                    const data = await res.json().catch(() => ({}));
                    if (!res.ok) {
                        showToast(data.detail || 'Could not update favorite', 'error');
                        return;
                    }
                    favBtn.classList.toggle('active', Boolean(data.favorited));
                    favBtn.setAttribute('aria-pressed', data.favorited ? 'true' : 'false');
                    favBtn.textContent = data.favorited ? '♥' : '♡';
                    showToast(
                        data.favorited
                            ? t('toast_fav_added', 'Saved to Favorites!')
                            : t('toast_fav_removed', 'Removed from Favorites.'),
                        'info'
                    );
                } catch (_) {
                    showToast(t('network_error', 'Network error occurred'), 'error');
                }
            }
        });
    }

    // ---- Guest Favorites Panel ----
    async function fetchFavorites() {
        const listEl = document.getElementById('favorites-list');
        if (!listEl) return;
        try {
            const res = await fetch('/api/requests/favorites');
            if (!res.ok) return;
            const data = await res.json();
            const items = Array.isArray(data.items) ? data.items : [];
            if (items.length === 0) {
                const empty = document.createElement('p');
                empty.className = 'queue-empty';
                empty.textContent = t('favorites_empty', 'Tap ♡ on any song to save it to your favorites.');
                listEl.replaceChildren(empty);
                return;
            }

            const frag = document.createDocumentFragment();
            items.forEach((item) => {
                const row = document.createElement('div');
                row.className = 'queue-item';

                row.appendChild(buildThumbEl(item.thumbnail_url, 'queue-thumb'));

                const details = document.createElement('div');
                details.className = 'queue-details';
                const titleEl = document.createElement('div');
                titleEl.className = 'queue-title';
                titleEl.textContent = item.title || 'Unknown Title';
                const artistEl = document.createElement('div');
                artistEl.className = 'queue-artist';
                artistEl.textContent = item.artist || 'Unknown Artist';
                details.append(titleEl, artistEl);

                const meta = document.createElement('div');
                meta.className = 'queue-meta';

                const reqBtn = document.createElement('button');
                reqBtn.type = 'button';
                reqBtn.className = 'btn btn-primary btn-sm';
                reqBtn.textContent = t('btn_quick_request', 'Request');
                reqBtn.dataset.favQuery = item.source_url || `${item.title} ${item.artist}`.trim();
                reqBtn.dataset.favArtist = item.artist || '';
                if (item.can_instant_request && item.media_library_id) {
                    reqBtn.dataset.favInstantId = String(item.media_library_id);
                }
                meta.appendChild(reqBtn);

                const delBtn = document.createElement('button');
                delBtn.type = 'button';
                delBtn.className = 'btn btn-danger btn-sm';
                delBtn.dataset.favDeleteId = String(item.id);
                delBtn.textContent = t('btn_remove', 'Remove');
                meta.appendChild(delBtn);

                row.append(details, meta);
                frag.appendChild(row);
            });
            listEl.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to load favorites', err);
        }
    }

    const favoritesListEl = document.getElementById('favorites-list');
    if (favoritesListEl) {
        favoritesListEl.addEventListener('click', async (e) => {
            const instBtn = e.target.closest('[data-fav-instant-id]');
            if (instBtn) {
                instBtn.disabled = true;
                await requestCatalogTrack(
                    instBtn.dataset.favInstantId,
                    instBtn.dataset.favQuery || '',
                    instBtn.dataset.favArtist || ''
                );
                instBtn.disabled = false;
                return;
            }
            const qBtn = e.target.closest('[data-fav-query]');
            if (qBtn) {
                await submitTextTrack(qBtn.dataset.favQuery || '', qBtn.dataset.favArtist || '', '');
                return;
            }
            const delBtn = e.target.closest('[data-fav-delete-id]');
            if (delBtn) {
                try {
                    const res = await fetch(
                        `/api/requests/favorites/${encodeURIComponent(delBtn.dataset.favDeleteId)}`,
                        { method: 'DELETE' }
                    );
                    if (res.ok) {
                        showToast(t('toast_fav_removed', 'Removed from Favorites.'), 'info');
                        fetchFavorites();
                        fetchNowPlaying();
                    }
                } catch (_) {
                    showToast(t('network_error', 'Network error occurred'), 'error');
                }
            }
        });
    }

    const refreshFavoritesBtn = document.getElementById('btn-refresh-favorites');
    if (refreshFavoritesBtn) {
        refreshFavoritesBtn.addEventListener('click', fetchFavorites);
    }

    // ---- Opt-in HTTP Listen-Along Stream ----
    const listenToggleBtn = document.getElementById('btn-listen-along');
    const listenBar = document.getElementById('listen-along-bar');
    const listenAudio = document.getElementById('listen-along-audio');
    const listenStatus = document.getElementById('listen-along-status');
    const listenStopBtn = document.getElementById('btn-listen-stop');
    let isListeningAlong = false;

    function stopListenAlong() {
        isListeningAlong = false;
        if (listenAudio) {
            listenAudio.pause();
            listenAudio.removeAttribute('src');
            listenAudio.load();
        }
        if (listenBar) {
            listenBar.style.display = 'none';
        }
        if (listenToggleBtn) {
            listenToggleBtn.textContent = '🎧 Listen Along';
            listenToggleBtn.classList.remove('btn-primary');
            listenToggleBtn.classList.add('btn-secondary');
        }
    }

    function startListenAlong() {
        if (!listenAudio || !listenBar) return;
        isListeningAlong = true;
        listenBar.style.display = '';
        if (listenStatus) {
            listenStatus.textContent = 'Streaming live station audio (192 kbps MP3)';
        }
        if (listenToggleBtn) {
            listenToggleBtn.textContent = '🔇 Stop Listening';
            listenToggleBtn.classList.remove('btn-secondary');
            listenToggleBtn.classList.add('btn-primary');
        }
        listenAudio.src = `/api/stream/live.mp3?t=${Date.now()}`;
        const playPromise = listenAudio.play();
        if (playPromise && typeof playPromise.catch === 'function') {
            playPromise.catch(() => {
                if (listenStatus) {
                    listenStatus.textContent = 'Press Play on the audio bar to start listening.';
                }
            });
        }
    }

    if (listenToggleBtn) {
        listenToggleBtn.addEventListener('click', () => {
            if (isListeningAlong) {
                stopListenAlong();
            } else {
                startListenAlong();
            }
        });
    }
    if (listenStopBtn) {
        listenStopBtn.addEventListener('click', stopListenAlong);
    }
    if (listenAudio) {
        listenAudio.addEventListener('error', () => {
            if (isListeningAlong && listenStatus) {
                listenStatus.textContent = 'Live stream unavailable (check FFmpeg / connection).';
            }
        });
    }

    // ---- Initial Load & SSE Live Updates ----
    fetchQueue();
    fetchNowPlaying();

    let eventSource = null;
    if (typeof EventSource !== 'undefined') {
        eventSource = new EventSource('/api/events');
        eventSource.addEventListener('queue_updated', () => {
            fetchQueue();
            fetchNowPlaying();
            const minePane = document.getElementById('tab-mine');
            if (minePane && minePane.classList.contains('active')) {
                fetchMyRequests();
            }
        });
        eventSource.addEventListener('player_updated', () => {
            fetchNowPlaying();
        });
        eventSource.addEventListener('reaction_posted', () => {
            fetchNowPlaying();
        });
        eventSource.addEventListener('display_updated', () => {
            fetchNowPlaying();
        });
    }

    setInterval(() => {
        if (!eventSource || eventSource.readyState !== EventSource.OPEN) {
            fetchQueue();
            fetchNowPlaying();
        }
    }, 30000);
})();
