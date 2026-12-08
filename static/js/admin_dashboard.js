(function () {
    'use strict';

    let currentQueue = [];
    const selectedRequestIds = new Set();
    let draggedApprovedId = null;
    let initialPendingSeeded = false;
    const seenPendingIds = new Set();
    let desktopAlertsEnabled = false;
    try {
        desktopAlertsEnabled = localStorage.getItem('klangdeck_admin_alerts') === '1';
    } catch (_) {
        desktopAlertsEnabled = false;
    }

    function updateDesktopAlertsBtn() {
        const btn = document.getElementById('btn-desktop-alerts');
        if (!btn) return;
        const granted = typeof Notification !== 'undefined' && Notification.permission === 'granted';
        const active = desktopAlertsEnabled && granted;
        btn.textContent = active ? '🔔 Alerts On' : '🔕 Alerts Off';
    }

    const alertsBtn = document.getElementById('btn-desktop-alerts');
    if (alertsBtn) {
        updateDesktopAlertsBtn();
        alertsBtn.addEventListener('click', async () => {
            if (typeof Notification === 'undefined') {
                showToast('Browser notifications are not supported here.', 'error');
                return;
            }
            if (!desktopAlertsEnabled) {
                const perm = Notification.permission === 'granted'
                    ? 'granted'
                    : await Notification.requestPermission();
                if (perm !== 'granted') {
                    showToast('Notification permission denied.', 'error');
                    return;
                }
                desktopAlertsEnabled = true;
            } else {
                desktopAlertsEnabled = false;
            }
            try {
                localStorage.setItem('klangdeck_admin_alerts', desktopAlertsEnabled ? '1' : '0');
            } catch (_) {}
            updateDesktopAlertsBtn();
            showToast(desktopAlertsEnabled ? 'Desktop alerts enabled' : 'Desktop alerts disabled');
        });
    }

    function notifyNewPendingRequests(items) {
        const pending = (items || []).filter(i => String(i.status || '').toLowerCase() === 'pending');
        if (!initialPendingSeeded) {
            pending.forEach(i => seenPendingIds.add(i.id));
            initialPendingSeeded = true;
            return;
        }
        const newlyAdded = pending.filter(i => !seenPendingIds.has(i.id));
        pending.forEach(i => seenPendingIds.add(i.id));
        if (
            newlyAdded.length > 0 &&
            desktopAlertsEnabled &&
            typeof Notification !== 'undefined' &&
            Notification.permission === 'granted'
        ) {
            const first = newlyAdded[0];
            const title = newlyAdded.length === 1
                ? 'New KlangDeck Request'
                : `${newlyAdded.length} New KlangDeck Requests`;
            const body = `${first.title || 'Untitled'} — ${first.artist || 'Unknown'} (${first.requested_by || 'Guest'})`;
            try {
                new Notification(title, { body });
            } catch (_) {}
        }
    }

    // ---- Helpers ----
    function isSafeHttpUrl(raw) {
        if (!raw || typeof raw !== 'string') return false;
        try {
            const parsed = new URL(raw, window.location.origin);
            return parsed.protocol === 'https:' || parsed.protocol === 'http:';
        } catch (_) {
            return false;
        }
    }

    function createEmptyRow(colSpan, text) {
        const tr = document.createElement('tr');
        const td = document.createElement('td');
        td.colSpan = colSpan;
        td.className = 'text-center';
        td.textContent = text;
        tr.appendChild(td);
        return tr;
    }

    function createDefaultArtSvg() {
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

    function createButton(className, label, dataset) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = className;
        btn.textContent = label;
        if (dataset) {
            Object.entries(dataset).forEach(([k, v]) => {
                btn.dataset[k] = String(v);
            });
        }
        return btn;
    }

    function formatDate(raw) {
        if (!raw) return '-';
        let normalized = String(raw).trim();
        if (/^\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(\.\d+)?$/.test(normalized)) {
            normalized = normalized.replace(' ', 'T') + 'Z';
        }
        const d = new Date(normalized);
        return Number.isNaN(d.getTime()) ? String(raw) : d.toLocaleString();
    }

    function showToast(message, type = 'success') {
        const container = document.getElementById('toast-container');
        if (!container) return;
        const toast = document.createElement('div');
        toast.className = `toast ${type}`;
        toast.textContent = (type === 'success' ? '✅ ' : '❌ ') + String(message ?? '');
        container.appendChild(toast);
        setTimeout(() => {
            if (toast.parentNode) toast.parentNode.removeChild(toast);
        }, 5000);
    }

    function getBadgeClass(status) {
        if (!status) return 'badge-played';
        switch (String(status).toLowerCase()) {
            case 'pending': return 'badge-pending';
            case 'approved': return 'badge-approved';
            case 'playing': return 'badge-playing';
            case 'played': return 'badge-played';
            case 'rejected': return 'badge-rejected';
            case 'active': return 'badge-approved';
            case 'used': return 'badge-played';
            case 'expired': return 'badge-rejected';
            default: return 'badge-played';
        }
    }

    async function fetchAPI(url, method = 'GET', body = null) {
        const options = { method, headers: {} };
        if (body !== null) {
            options.headers['Content-Type'] = 'application/json';
            options.body = JSON.stringify(body);
        }
        const res = await fetch(url, options);
        if (!res.ok) {
            const data = await res.json().catch(() => ({}));
            throw new Error(data.detail || 'API Error');
        }
        return await res.json();
    }

    // ---- Tab Management ----
    function switchAdminTab(btn, tabId) {
        document.querySelectorAll('.tab-btn').forEach(b => b.classList.remove('active'));
        document.querySelectorAll('.tab-pane').forEach(pane => pane.classList.remove('active'));
        if (btn) btn.classList.add('active');
        const target = document.getElementById(`tab-${tabId}`);
        if (target) target.classList.add('active');

        if (tabId === 'queue') {
            fetchQueue();
            fetchPlaylists().then(fetchStationRules);
        }
        if (tabId === 'library') {
            fetchPlaylists().then(fetchLibrary);
        }
        if (tabId === 'soundboard') fetchSoundboard();
        if (tabId === 'automation') fetchAutomationTab();
        if (tabId === 'channels') {
            fetchChannels();
            fetchIcecastSettings();
        }
        if (tabId === 'links') {
            fetchLinks();
            fetchDisplaySettings();
        }
        if (tabId === 'invite') fetchInviteCodes();
        if (tabId === 'users') fetchUsers();
        if (tabId === 'bans') fetchBans();
        if (tabId === 'audit') fetchAudit();
        if (tabId === 'system') fetchSystemInsights();
    }

    document.querySelectorAll('.tab-btn[data-tab]').forEach(btn => {
        btn.addEventListener('click', () => switchAdminTab(btn, btn.dataset.tab));
    });

    // ---- Queue Management ----
    function isBulkSelectableStatus(status) {
        return status === 'pending' || status === 'approved';
    }

    function updateBulkBarUI() {
        const countEl = document.getElementById('bulk-selected-count');
        const approveBtn = document.getElementById('btn-bulk-approve');
        const rejectBtn = document.getElementById('btn-bulk-reject');
        const clearBtn = document.getElementById('btn-bulk-clear');
        const selectAllEl = document.getElementById('queue-select-all');

        const count = selectedRequestIds.size;
        if (countEl) countEl.textContent = `${count} selected`;
        if (approveBtn) approveBtn.disabled = count === 0;
        if (rejectBtn) rejectBtn.disabled = count === 0;
        if (clearBtn) clearBtn.disabled = count === 0;

        if (selectAllEl) {
            const selectableIds = currentQueue
                .filter(i => isBulkSelectableStatus(String(i.status || '').toLowerCase()))
                .map(i => i.id);
            selectAllEl.checked = selectableIds.length > 0
                && selectableIds.every(id => selectedRequestIds.has(id));
            selectAllEl.indeterminate = count > 0 && !selectAllEl.checked;
        }
    }

    async function fetchQueue() {
        try {
            const data = await fetchAPI('/admin/api/requests');
            const tbody = document.getElementById('queue-tbody');
            if (!tbody) return;
            if (!data || data.length === 0) {
                currentQueue = [];
                selectedRequestIds.clear();
                updateBulkBarUI();
                tbody.replaceChildren(createEmptyRow(9, 'No requests found.'));
                updatePlayerBar(null);
                return;
            }

            let playingItem = null;
            currentQueue = data;
            notifyNewPendingRequests(data);
            const selectableIdSet = new Set(
                data
                    .filter(i => isBulkSelectableStatus(String(i.status || '').toLowerCase()))
                    .map(i => i.id)
            );
            Array.from(selectedRequestIds).forEach(id => {
                if (!selectableIdSet.has(id)) selectedRequestIds.delete(id);
            });

            const fragment = document.createDocumentFragment();

            data.forEach(item => {
                const status = String(item.status || '').toLowerCase();
                if (status === 'playing') {
                    playingItem = item;
                }

                const tr = document.createElement('tr');
                tr.style.transition = 'all 0.2s';
                tr.style.background = status === 'playing' ? 'rgba(29, 185, 84, 0.1)' : 'transparent';
                if (status === 'approved') {
                    tr.draggable = true;
                    tr.dataset.dragId = String(item.id);
                    tr.style.cursor = 'grab';
                }

                const tdSelect = document.createElement('td');
                tdSelect.style.textAlign = 'center';
                const cb = document.createElement('input');
                cb.type = 'checkbox';
                cb.className = 'queue-row-select';
                cb.dataset.selectId = String(item.id);
                cb.ariaLabel = `Select request ${item.id}`;
                if (isBulkSelectableStatus(status)) {
                    cb.checked = selectedRequestIds.has(item.id);
                } else {
                    cb.disabled = true;
                }
                tdSelect.appendChild(cb);

                const tdId = document.createElement('td');
                tdId.style.color = 'var(--text-secondary)';
                tdId.style.width = '56px';
                tdId.style.textAlign = 'center';
                tdId.textContent = status === 'approved' ? `⠿ ${item.id}` : String(item.id);
                if (status === 'approved') {
                    tdId.title = 'Drag row to reorder approved queue';
                }

                const tdTitle = document.createElement('td');
                tdTitle.style.fontWeight = '600';
                tdTitle.style.color = status === 'playing' ? 'var(--accent-green)' : 'var(--text-primary)';
                tdTitle.style.cursor = 'pointer';
                tdTitle.title = 'Click to play';
                tdTitle.dataset.action = 'play';
                tdTitle.dataset.reqId = String(item.id);
                const titleLine = document.createElement('div');
                titleLine.textContent = item.title || '-';
                if (Number(item.priority) > 0) {
                    const prioBadge = document.createElement('span');
                    prioBadge.className = 'badge badge-pending';
                    prioBadge.style.marginLeft = '6px';
                    prioBadge.style.fontSize = '0.72em';
                    prioBadge.textContent = '⚡ Priority';
                    titleLine.appendChild(prioBadge);
                }
                tdTitle.appendChild(titleLine);
                if (item.dedication) {
                    const dedSub = document.createElement('div');
                    dedSub.style.fontSize = '0.8em';
                    dedSub.style.fontWeight = '400';
                    dedSub.style.color = 'var(--accent-yellow)';
                    dedSub.textContent = `💬 "${item.dedication}"`;
                    tdTitle.appendChild(dedSub);
                }
                if (item.vote_count > 0) {
                    const voteSub = document.createElement('div');
                    voteSub.style.fontSize = '0.78em';
                    voteSub.style.fontWeight = '500';
                    voteSub.style.color = 'var(--accent-green)';
                    voteSub.textContent = `▲ ${item.vote_count} vote${item.vote_count === 1 ? '' : 's'}`;
                    tdTitle.appendChild(voteSub);
                }

                const tdArtist = document.createElement('td');
                tdArtist.style.color = 'var(--text-secondary)';
                tdArtist.style.cursor = 'pointer';
                tdArtist.title = 'Click to play';
                tdArtist.dataset.action = 'play';
                tdArtist.dataset.reqId = String(item.id);
                tdArtist.textContent = item.artist || '-';

                const tdType = document.createElement('td');
                tdType.style.color = 'var(--text-secondary)';
                tdType.style.fontSize = '0.9em';
                tdType.textContent = item.source_url ? 'Live stream' : (item.source_type || '-');

                const tdStatus = document.createElement('td');
                const badge = document.createElement('span');
                badge.className = `badge ${getBadgeClass(item.status)}`;
                badge.textContent = item.status || '-';
                tdStatus.appendChild(badge);

                const tdBy = document.createElement('td');
                tdBy.style.color = 'var(--text-secondary)';
                tdBy.style.fontSize = '0.9em';
                tdBy.textContent = item.requested_by || 'Unknown';

                const tdTime = document.createElement('td');
                tdTime.style.color = 'var(--text-secondary)';
                tdTime.style.fontSize = '0.85em';
                tdTime.textContent = formatDate(item.created_at);

                const tdActions = document.createElement('td');
                tdActions.appendChild(buildQueueActions(item));

                tr.append(tdSelect, tdId, tdTitle, tdArtist, tdType, tdStatus, tdBy, tdTime, tdActions);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
            const resetOrderBtn = document.getElementById('btn-reset-queue-order');
            if (resetOrderBtn) {
                const hasCustomOrder = data.some(
                    i => String(i.status || '').toLowerCase() === 'approved' && i.queue_position !== null && i.queue_position !== undefined
                );
                resetOrderBtn.disabled = !hasCustomOrder;
            }
            updateBulkBarUI();
            updatePlayerBar(playingItem);
        } catch (e) {
            console.error(e);
        }
    }

    function buildQueueActions(item) {
        const wrap = document.createElement('div');
        wrap.style.display = 'flex';
        wrap.style.gap = '4px';
        wrap.style.flexWrap = 'wrap';

        const status = String(item.status || '').toLowerCase();
        const isLooping = item.is_looping === 1;
        const loopStyle = isLooping ? 'btn-info active' : 'btn-outline-info';
        const loopText = isLooping ? '🔁 Looping' : '🔁 Loop';
        const reqId = String(item.id);

        if (status === 'pending') {
            wrap.appendChild(createButton('btn btn-success btn-sm', '✅', { action: 'approve', reqId }));
            wrap.appendChild(createButton('btn btn-primary btn-sm', '⬆️ Next', { action: 'play_next', reqId }));
            wrap.appendChild(createButton('btn btn-warning btn-sm', '❌', { action: 'reject', reqId }));
            wrap.appendChild(createButton('btn btn-danger btn-sm', '🗑️', { action: 'delete', reqId }));
        } else if (status === 'approved' || status === 'playing') {
            if (status === 'approved') {
                wrap.appendChild(createButton('btn btn-primary btn-sm', '▶️ Play', { action: 'play', reqId }));
                wrap.appendChild(createButton('btn btn-secondary btn-sm', '⬆️ Next', { action: 'play_next', reqId }));
                wrap.appendChild(createButton('btn btn-secondary btn-sm', '↑', { action: 'move_up', reqId }));
                wrap.appendChild(createButton('btn btn-secondary btn-sm', '↓', { action: 'move_down', reqId }));
            } else {
                wrap.appendChild(createButton('btn btn-secondary btn-sm', '⏹️ Stop', { action: 'stop', reqId }));
            }
            wrap.appendChild(createButton(`btn ${loopStyle} btn-sm`, loopText, { action: 'toggle_loop', reqId }));
            wrap.appendChild(createButton('btn btn-danger btn-sm', '🗑️', { action: 'delete', reqId }));
        } else {
            wrap.appendChild(createButton('btn btn-primary btn-sm', '▶️ Replay', { action: 'play', reqId }));
            wrap.appendChild(createButton(`btn ${loopStyle} btn-sm`, loopText, { action: 'toggle_loop', reqId }));
            wrap.appendChild(createButton('btn btn-danger btn-sm', '🗑️', { action: 'delete', reqId }));
        }
        return wrap;
    }

    async function playNextReq(id) {
        try {
            await fetchAPI(`/admin/api/requests/${encodeURIComponent(id)}/play-next`, 'POST');
            showToast('Moved track to Play Next');
            fetchQueue();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function runBulkModeration(action) {
        const ids = Array.from(selectedRequestIds);
        if (ids.length === 0) return;
        let reason = undefined;
        if (action === 'reject') {
            const prompted = prompt(`Reason for rejecting ${ids.length} selected request(s):`);
            if (prompted === null) return;
            reason = prompted;
        }
        try {
            const res = await fetchAPI('/admin/api/requests/bulk', 'POST', { action, ids, reason });
            selectedRequestIds.clear();
            updateBulkBarUI();
            showToast(`Updated ${res.updated ?? ids.length} request(s)`);
            fetchQueue();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function toggleLoop(id) {
        try {
            await fetchAPI(`/admin/api/requests/${encodeURIComponent(id)}/toggle_loop`, 'POST');
            fetchQueue();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function updateReq(id, action, silent = false) {
        try {
            await fetchAPI(`/admin/api/requests/${encodeURIComponent(id)}/${encodeURIComponent(action)}`, 'POST');
            if (!silent) showToast(`Request ${action}d successfully`);
            fetchQueue();
        } catch (e) {
            if (!silent) showToast(e.message, 'error');
        }
    }

    async function rejectReq(id) {
        const reason = prompt('Reason for rejection:');
        if (reason === null) return;
        try {
            await fetchAPI(`/admin/api/requests/${encodeURIComponent(id)}/reject`, 'POST', { reason });
            showToast('Request rejected');
            fetchQueue();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function deleteReq(id) {
        if (!confirm('Are you sure you want to delete this request?')) return;
        try {
            await fetchAPI(`/admin/api/requests/${encodeURIComponent(id)}`, 'DELETE');
            showToast('Request deleted');
            fetchQueue();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function persistApprovedOrder(orderedIds) {
        if (!Array.isArray(orderedIds) || orderedIds.length === 0) return;
        try {
            await fetchAPI('/admin/api/requests/reorder', 'POST', { ids: orderedIds });
            showToast('Queue order updated');
            fetchQueue();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    function moveApprovedItem(reqId, delta) {
        const approvedIds = currentQueue
            .filter(i => String(i.status || '').toLowerCase() === 'approved')
            .map(i => Number(i.id));
        const idx = approvedIds.indexOf(Number(reqId));
        if (idx < 0) return;
        const targetIdx = idx + delta;
        if (targetIdx < 0 || targetIdx >= approvedIds.length) return;
        const [moved] = approvedIds.splice(idx, 1);
        approvedIds.splice(targetIdx, 0, moved);
        persistApprovedOrder(approvedIds);
    }

    const queueTbody = document.getElementById('queue-tbody');
    if (queueTbody) {
        queueTbody.addEventListener('dragstart', (e) => {
            const row = e.target.closest('tr[data-drag-id]');
            if (!row) return;
            draggedApprovedId = Number(row.dataset.dragId);
            row.style.opacity = '0.45';
            if (e.dataTransfer) {
                e.dataTransfer.effectAllowed = 'move';
                e.dataTransfer.setData('text/plain', String(draggedApprovedId));
            }
        });
        queueTbody.addEventListener('dragover', (e) => {
            const row = e.target.closest('tr[data-drag-id]');
            if (!row || draggedApprovedId === null) return;
            e.preventDefault();
            if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
            queueTbody.querySelectorAll('tr[data-drag-id]').forEach(r => {
                r.style.borderTop = '';
            });
            if (Number(row.dataset.dragId) !== draggedApprovedId) {
                row.style.borderTop = '2px solid var(--accent-green)';
            }
        });
        queueTbody.addEventListener('dragleave', (e) => {
            const row = e.target.closest('tr[data-drag-id]');
            if (row) row.style.borderTop = '';
        });
        queueTbody.addEventListener('dragend', () => {
            draggedApprovedId = null;
            queueTbody.querySelectorAll('tr[data-drag-id]').forEach(r => {
                r.style.opacity = '';
                r.style.borderTop = '';
            });
        });
        queueTbody.addEventListener('drop', (e) => {
            const targetRow = e.target.closest('tr[data-drag-id]');
            if (!targetRow || draggedApprovedId === null) return;
            e.preventDefault();
            const targetId = Number(targetRow.dataset.dragId);
            const sourceId = draggedApprovedId;
            draggedApprovedId = null;
            targetRow.style.borderTop = '';
            if (sourceId === targetId) return;

            const approvedIds = currentQueue
                .filter(i => String(i.status || '').toLowerCase() === 'approved')
                .map(i => Number(i.id));
            const fromIdx = approvedIds.indexOf(sourceId);
            const toIdx = approvedIds.indexOf(targetId);
            if (fromIdx < 0 || toIdx < 0) return;
            const [moved] = approvedIds.splice(fromIdx, 1);
            approvedIds.splice(toIdx, 0, moved);
            persistApprovedOrder(approvedIds);
        });
        queueTbody.addEventListener('click', (e) => {
            const target = e.target.closest('[data-action][data-req-id]');
            if (!target) return;
            const action = target.dataset.action;
            const id = target.dataset.reqId;
            if (action === 'approve' || action === 'play' || action === 'stop') {
                updateReq(id, action);
            } else if (action === 'play_next') {
                playNextReq(id);
            } else if (action === 'move_up') {
                moveApprovedItem(id, -1);
            } else if (action === 'move_down') {
                moveApprovedItem(id, 1);
            } else if (action === 'reject') {
                rejectReq(id);
            } else if (action === 'delete') {
                deleteReq(id);
            } else if (action === 'toggle_loop') {
                toggleLoop(id);
            }
        });
        queueTbody.addEventListener('change', (e) => {
            const cb = e.target.closest('.queue-row-select');
            if (!cb) return;
            const id = parseInt(cb.dataset.selectId, 10);
            if (Number.isNaN(id)) return;
            if (cb.checked) {
                selectedRequestIds.add(id);
            } else {
                selectedRequestIds.delete(id);
            }
            updateBulkBarUI();
        });
    }

    const selectAllCheckbox = document.getElementById('queue-select-all');
    if (selectAllCheckbox) {
        selectAllCheckbox.addEventListener('change', () => {
            const check = selectAllCheckbox.checked;
            selectedRequestIds.clear();
            if (check) {
                currentQueue.forEach(item => {
                    if (isBulkSelectableStatus(String(item.status || '').toLowerCase())) {
                        selectedRequestIds.add(item.id);
                    }
                });
            }
            document.querySelectorAll('.queue-row-select:not(:disabled)').forEach(cb => {
                cb.checked = check;
            });
            updateBulkBarUI();
        });
    }

    const resetOrderBtn = document.getElementById('btn-reset-queue-order');
    if (resetOrderBtn) {
        resetOrderBtn.addEventListener('click', async () => {
            try {
                await fetchAPI('/admin/api/requests/reorder', 'DELETE');
                showToast('Restored automatic fair queue ordering');
                fetchQueue();
            } catch (e) {
                showToast(e.message, 'error');
            }
        });
    }

    const bulkApproveBtn = document.getElementById('btn-bulk-approve');
    if (bulkApproveBtn) {
        bulkApproveBtn.addEventListener('click', () => runBulkModeration('approve'));
    }
    const bulkRejectBtn = document.getElementById('btn-bulk-reject');
    if (bulkRejectBtn) {
        bulkRejectBtn.addEventListener('click', () => runBulkModeration('reject'));
    }
    const bulkClearBtn = document.getElementById('btn-bulk-clear');
    if (bulkClearBtn) {
        bulkClearBtn.addEventListener('click', () => {
            selectedRequestIds.clear();
            document.querySelectorAll('.queue-row-select').forEach(cb => {
                cb.checked = false;
            });
            updateBulkBarUI();
        });
    }

    const refreshQueueBtn = document.getElementById('btn-refresh-queue');
    if (refreshQueueBtn) {
        refreshQueueBtn.addEventListener('click', fetchQueue);
    }

    // ---- Station Rules & Content Filters ----
    let cachedPlaylists = [];

    function syncPlaylistDropdowns(selectedAutoDjPlaylistId) {
        const list = Array.isArray(cachedPlaylists) ? cachedPlaylists : [];

        const ruleSelect = document.getElementById('rule-auto-dj-playlist');
        if (ruleSelect) {
            const currentVal = selectedAutoDjPlaylistId !== undefined
                ? (selectedAutoDjPlaylistId ? String(selectedAutoDjPlaylistId) : '')
                : ruleSelect.value;
            const frag = document.createDocumentFragment();
            const allOpt = document.createElement('option');
            allOpt.value = '';
            allOpt.textContent = 'All Media Library';
            frag.appendChild(allOpt);
            list.forEach(pl => {
                const opt = document.createElement('option');
                opt.value = String(pl.id);
                opt.textContent = `${pl.name} (${pl.track_count || 0})`;
                frag.appendChild(opt);
            });
            ruleSelect.replaceChildren(frag);
            ruleSelect.value = currentVal;
        }

        const libFilter = document.getElementById('library-playlist-filter');
        if (libFilter) {
            const prev = libFilter.value;
            const frag = document.createDocumentFragment();
            const allOpt = document.createElement('option');
            allOpt.value = '';
            allOpt.textContent = 'All Playlists';
            frag.appendChild(allOpt);
            list.forEach(pl => {
                const opt = document.createElement('option');
                opt.value = String(pl.id);
                opt.textContent = `${pl.name} (${pl.track_count || 0})`;
                frag.appendChild(opt);
            });
            libFilter.replaceChildren(frag);
            if (prev && list.some(p => String(p.id) === prev)) {
                libFilter.value = prev;
            }
        }

        const schedSelect = document.getElementById('sched-playlist');
        if (schedSelect) {
            const prev = schedSelect.value;
            const frag = document.createDocumentFragment();
            if (list.length === 0) {
                const emptyOpt = document.createElement('option');
                emptyOpt.value = '';
                emptyOpt.textContent = 'Create a playlist in Media Library first';
                frag.appendChild(emptyOpt);
            } else {
                list.forEach(pl => {
                    const opt = document.createElement('option');
                    opt.value = String(pl.id);
                    opt.textContent = `${pl.name} (${pl.track_count || 0})`;
                    frag.appendChild(opt);
                });
            }
            schedSelect.replaceChildren(frag);
            if (prev && list.some(p => String(p.id) === prev)) {
                schedSelect.value = prev;
            }
        }
    }

    function renderPlaylistsBar() {
        const bar = document.getElementById('library-playlists-bar');
        if (!bar) return;
        if (!cachedPlaylists.length) {
            const msg = document.createElement('span');
            msg.style.fontSize = '0.85rem';
            msg.style.color = 'var(--text-secondary)';
            msg.textContent = 'No playlists yet. Create one above to organize Auto-DJ moods.';
            bar.replaceChildren(msg);
            return;
        }
        const libFilter = document.getElementById('library-playlist-filter');
        const activeFilter = libFilter ? libFilter.value : '';
        const frag = document.createDocumentFragment();
        cachedPlaylists.forEach(pl => {
            const wrap = document.createElement('span');
            wrap.style.display = 'inline-flex';
            wrap.style.alignItems = 'center';
            wrap.style.gap = '4px';
            wrap.style.padding = '3px 8px';
            wrap.style.borderRadius = '999px';
            wrap.style.fontSize = '0.82rem';
            wrap.style.border = activeFilter === String(pl.id)
                ? '1px solid var(--accent-green)'
                : '1px solid var(--border-color)';
            wrap.style.background = activeFilter === String(pl.id)
                ? 'rgba(29, 185, 84, 0.16)'
                : 'var(--bg-main)';

            const filterBtn = createButton('btn btn-secondary btn-sm', `${pl.name} (${pl.track_count || 0})`, {
                playlistChipFilter: pl.id
            });
            filterBtn.style.background = 'transparent';
            filterBtn.style.border = 'none';
            filterBtn.style.padding = '0 4px';
            if (pl.description) filterBtn.title = pl.description;

            const delBtn = createButton('btn btn-danger btn-sm', '×', {
                playlistChipDelete: pl.id,
                playlistName: pl.name
            });
            delBtn.style.padding = '0 6px';
            delBtn.title = `Delete playlist ${pl.name}`;

            wrap.append(filterBtn, delBtn);
            frag.appendChild(wrap);
        });
        bar.replaceChildren(frag);
    }

    async function fetchPlaylists() {
        try {
            const data = await fetchAPI('/admin/api/playlists');
            cachedPlaylists = Array.isArray(data.playlists) ? data.playlists : [];
            syncPlaylistDropdowns(data.default_playlist_id);
            renderPlaylistsBar();
            return data;
        } catch (err) {
            console.error('Failed to fetch playlists', err);
            return null;
        }
    }

    async function fetchStationRules() {
        try {
            const rules = await fetchAPI('/admin/api/station/rules');
            const autoApproveEl = document.getElementById('rule-auto-approve');
            const autoDjEl = document.getElementById('rule-auto-dj');
            const maxDurEl = document.getElementById('rule-max-duration');
            const dupWinEl = document.getElementById('rule-dup-window');
            const artistCdEl = document.getElementById('rule-artist-cooldown');
            const autoDjPlEl = document.getElementById('rule-auto-dj-playlist');
            const libQuotaEl = document.getElementById('rule-library-max-mb');
            const skipThrEl = document.getElementById('rule-skip-threshold');
            const kwEl = document.getElementById('rule-blocked-keywords');

            if (autoApproveEl) autoApproveEl.checked = Boolean(rules.auto_approve);
            if (autoDjEl) autoDjEl.checked = Boolean(rules.auto_dj_enabled);
            if (maxDurEl) maxDurEl.value = String(rules.max_duration_secs ?? 0);
            if (dupWinEl) dupWinEl.value = String(rules.duplicate_window_minutes ?? 0);
            if (artistCdEl) artistCdEl.value = String(rules.artist_cooldown_minutes ?? 0);
            if (autoDjPlEl) {
                autoDjPlEl.value = rules.auto_dj_playlist_id ? String(rules.auto_dj_playlist_id) : '';
            }
            if (libQuotaEl) libQuotaEl.value = String(rules.library_max_mb ?? 0);
            if (skipThrEl) skipThrEl.value = String(rules.skip_vote_threshold ?? 0);
            if (kwEl) kwEl.value = Array.isArray(rules.blocked_keywords) ? rules.blocked_keywords.join(', ') : '';
        } catch (e) {
            console.error('Failed to load station rules', e);
        }
    }

    const stationRulesForm = document.getElementById('station-rules-form');
    if (stationRulesForm) {
        stationRulesForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            try {
                const rawKw = document.getElementById('rule-blocked-keywords').value || '';
                const blockedKeywords = rawKw
                    .split(/[,\n]/)
                    .map(s => s.trim())
                    .filter(Boolean);
                const plSelect = document.getElementById('rule-auto-dj-playlist');
                const parsedPlaylistId = plSelect && plSelect.value
                    ? parseInt(plSelect.value, 10)
                    : null;
                const payload = {
                    auto_approve: document.getElementById('rule-auto-approve').checked,
                    auto_dj_enabled: document.getElementById('rule-auto-dj').checked,
                    max_duration_secs: parseInt(document.getElementById('rule-max-duration').value || '0', 10),
                    duplicate_window_minutes: parseInt(document.getElementById('rule-dup-window').value || '0', 10),
                    artist_cooldown_minutes: parseInt((document.getElementById('rule-artist-cooldown') || {}).value || '0', 10),
                    auto_dj_playlist_id: parsedPlaylistId,
                    library_max_mb: parseInt((document.getElementById('rule-library-max-mb') || {}).value || '0', 10),
                    skip_vote_threshold: parseInt((document.getElementById('rule-skip-threshold') || {}).value || '0', 10),
                    blocked_keywords: blockedKeywords
                };
                const saved = await fetchAPI('/admin/api/station/rules', 'PATCH', payload);
                const kwEl = document.getElementById('rule-blocked-keywords');
                if (kwEl && Array.isArray(saved.blocked_keywords)) {
                    kwEl.value = saved.blocked_keywords.join(', ');
                }
                showToast('Station rules saved');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Media Library ----
    function formatLibraryDuration(secs) {
        const s = Math.max(0, Math.floor(Number(secs) || 0));
        if (s === 0) return '-';
        const m = Math.floor(s / 60);
        const rem = s % 60;
        return `${m}:${String(rem).padStart(2, '0')}`;
    }

    function formatFileSize(bytes) {
        const b = Number(bytes) || 0;
        if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
        if (b >= 1024) return `${(b / 1024).toFixed(0)} KB`;
        return `${b} B`;
    }

    async function fetchLibrary() {
        try {
            const searchEl = document.getElementById('library-search-input');
            const filterEl = document.getElementById('library-playlist-filter');
            const q = searchEl ? searchEl.value.trim() : '';
            const pid = filterEl ? filterEl.value : '';
            const params = new URLSearchParams({ limit: '200' });
            if (q) params.set('q', q);
            if (pid) params.set('playlist_id', pid);
            const data = await fetchAPI(`/admin/api/library?${params.toString()}`);

            const badge = document.getElementById('library-usage-badge');
            if (badge) {
                const usedMb = ((Number(data.total_bytes) || 0) / (1024 * 1024)).toFixed(1);
                const quotaText = Number(data.quota_mb) > 0 ? ` / ${data.quota_mb} MB` : '';
                badge.textContent = `${data.total_tracks || 0} tracks · ${usedMb} MB${quotaText}`;
            }

            const tbody = document.getElementById('library-tbody');
            if (!tbody) return;
            const items = Array.isArray(data.items) ? data.items : [];
            if (items.length === 0) {
                tbody.replaceChildren(createEmptyRow(8, 'No tracks match this Media Library filter.'));
                return;
            }

            const plMap = new Map(cachedPlaylists.map(p => [p.id, p.name]));
            const frag = document.createDocumentFragment();
            items.forEach(item => {
                const tr = document.createElement('tr');

                const tdTitle = document.createElement('td');
                tdTitle.style.fontWeight = '600';
                tdTitle.textContent = item.title || '-';

                const tdArtist = document.createElement('td');
                tdArtist.style.color = 'var(--text-secondary)';
                tdArtist.textContent = item.artist || '-';

                const tdDur = document.createElement('td');
                tdDur.textContent = formatLibraryDuration(item.duration_seconds);

                const tdSize = document.createElement('td');
                tdSize.textContent = formatFileSize(item.file_size_bytes);

                const tdPlays = document.createElement('td');
                tdPlays.textContent = String(item.play_count || 0);

                const tdPlaylists = document.createElement('td');
                const plWrap = document.createElement('div');
                plWrap.style.display = 'flex';
                plWrap.style.flexWrap = 'wrap';
                plWrap.style.gap = '4px';
                plWrap.style.alignItems = 'center';
                const memberIds = Array.isArray(item.playlist_ids) ? item.playlist_ids : [];
                memberIds.forEach(mid => {
                    const plName = plMap.get(mid);
                    if (!plName) return;
                    const chip = createButton('badge badge-approved', `${plName} ×`, {
                        libAction: 'remove-playlist',
                        libId: item.id,
                        playlistId: mid
                    });
                    chip.style.border = 'none';
                    chip.style.cursor = 'pointer';
                    chip.title = `Remove from ${plName}`;
                    plWrap.appendChild(chip);
                });
                const unassigned = cachedPlaylists.filter(p => !memberIds.includes(p.id));
                if (unassigned.length > 0) {
                    const addSel = document.createElement('select');
                    addSel.className = 'form-control';
                    addSel.style.width = 'auto';
                    addSel.style.maxWidth = '135px';
                    addSel.style.padding = '2px 6px';
                    addSel.style.fontSize = '0.78rem';
                    addSel.dataset.libAssignPlaylist = String(item.id);
                    const defOpt = document.createElement('option');
                    defOpt.value = '';
                    defOpt.textContent = '+ Playlist';
                    addSel.appendChild(defOpt);
                    unassigned.forEach(p => {
                        const o = document.createElement('option');
                        o.value = String(p.id);
                        o.textContent = p.name;
                        addSel.appendChild(o);
                    });
                    plWrap.appendChild(addSel);
                } else if (memberIds.length === 0) {
                    const noneSpan = document.createElement('span');
                    noneSpan.style.fontSize = '0.8rem';
                    noneSpan.style.color = 'var(--text-secondary)';
                    noneSpan.textContent = '-';
                    plWrap.appendChild(noneSpan);
                }
                tdPlaylists.appendChild(plWrap);

                const tdSrc = document.createElement('td');
                const badgeEl = document.createElement('span');
                badgeEl.className = 'badge badge-played';
                badgeEl.textContent = item.source_type || 'download';
                tdSrc.appendChild(badgeEl);

                const tdActions = document.createElement('td');
                tdActions.style.display = 'flex';
                tdActions.style.gap = '6px';
                tdActions.style.flexWrap = 'wrap';
                tdActions.appendChild(createButton('btn btn-success btn-sm', '➕ Queue', {
                    libAction: 'queue',
                    libId: item.id
                }));
                tdActions.appendChild(createButton('btn btn-primary btn-sm', '⚡ Play Next', {
                    libAction: 'play-next',
                    libId: item.id
                }));
                tdActions.appendChild(createButton('btn btn-danger btn-sm', '🗑️ Delete', {
                    libAction: 'delete',
                    libId: item.id
                }));

                tr.append(tdTitle, tdArtist, tdDur, tdSize, tdPlays, tdPlaylists, tdSrc, tdActions);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to fetch media library', err);
        }
    }

    const createPlaylistForm = document.getElementById('create-playlist-form');
    if (createPlaylistForm) {
        createPlaylistForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const nameEl = document.getElementById('new-playlist-name');
            const descEl = document.getElementById('new-playlist-desc');
            if (!nameEl || !nameEl.value.trim()) return;
            try {
                await fetchAPI('/admin/api/playlists', 'POST', {
                    name: nameEl.value.trim(),
                    description: descEl ? descEl.value.trim() : ''
                });
                createPlaylistForm.reset();
                showToast('Playlist created');
                await fetchPlaylists();
                fetchLibrary();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const playlistsBarEl = document.getElementById('library-playlists-bar');
    if (playlistsBarEl) {
        playlistsBarEl.addEventListener('click', async (e) => {
            const filterBtn = e.target.closest('[data-playlist-chip-filter]');
            if (filterBtn) {
                const filterSel = document.getElementById('library-playlist-filter');
                if (filterSel) {
                    const target = filterBtn.dataset.playlistChipFilter;
                    filterSel.value = filterSel.value === target ? '' : target;
                    renderPlaylistsBar();
                    fetchLibrary();
                }
                return;
            }
            const delBtn = e.target.closest('[data-playlist-chip-delete]');
            if (delBtn) {
                const pid = delBtn.dataset.playlistChipDelete;
                const pname = delBtn.dataset.playlistName || 'this playlist';
                if (!confirm(`Delete playlist "${pname}"? Tracks stay in the Media Library.`)) return;
                try {
                    await fetchAPI(`/admin/api/playlists/${encodeURIComponent(pid)}`, 'DELETE');
                    showToast('Playlist deleted');
                    await fetchPlaylists();
                    fetchLibrary();
                } catch (err) {
                    showToast(err.message, 'error');
                }
            }
        });
    }

    const libraryPlaylistFilter = document.getElementById('library-playlist-filter');
    if (libraryPlaylistFilter) {
        libraryPlaylistFilter.addEventListener('change', () => {
            renderPlaylistsBar();
            fetchLibrary();
        });
    }

    const libraryRefreshBtn = document.getElementById('btn-refresh-library');
    if (libraryRefreshBtn) {
        libraryRefreshBtn.addEventListener('click', () => {
            fetchPlaylists().then(fetchLibrary);
        });
    }

    const playlistImportForm = document.getElementById('playlist-import-form');
    if (playlistImportForm) {
        playlistImportForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const urlEl = document.getElementById('pl-url');
            const maxEl = document.getElementById('pl-max-tracks');
            const autoEl = document.getElementById('pl-auto-approve');
            const submitBtn = document.getElementById('btn-import-playlist');
            if (!urlEl || !urlEl.value.trim()) return;
            if (submitBtn) {
                submitBtn.disabled = true;
                submitBtn.textContent = '⏳ Importing...';
            }
            try {
                const res = await fetchAPI('/admin/api/playlists/import', 'POST', {
                    url: urlEl.value.trim(),
                    max_tracks: parseInt((maxEl && maxEl.value) || '15', 10),
                    auto_approve: Boolean(autoEl && autoEl.checked)
                });
                urlEl.value = '';
                showToast(`Queued ${res.queued} tracks (${res.reused_from_library} from library, ${res.skipped_filtered} filtered)`);
                fetchQueue();
            } catch (err) {
                showToast(err.message, 'error');
            } finally {
                if (submitBtn) {
                    submitBtn.disabled = false;
                    submitBtn.textContent = '📥 Import Playlist';
                }
            }
        });
    }

    const librarySearchInput = document.getElementById('library-search-input');
    if (librarySearchInput) {
        let libSearchTimer = null;
        librarySearchInput.addEventListener('input', () => {
            clearTimeout(libSearchTimer);
            libSearchTimer = setTimeout(fetchLibrary, 250);
        });
    }

    const libraryTbody = document.getElementById('library-tbody');
    if (libraryTbody) {
        libraryTbody.addEventListener('click', async (e) => {
            const btn = e.target.closest('button[data-lib-action]');
            if (!btn) return;
            const id = btn.dataset.libId;
            const action = btn.dataset.libAction;
            try {
                if (action === 'queue' || action === 'play-next') {
                    await fetchAPI(`/admin/api/library/${id}/queue`, 'POST', {
                        play_next: action === 'play-next'
                    });
                    showToast(action === 'play-next' ? 'Queued as Play Next' : 'Added to queue from library');
                    fetchQueue();
                } else if (action === 'remove-playlist') {
                    const pid = btn.dataset.playlistId;
                    await fetchAPI(`/admin/api/playlists/${encodeURIComponent(pid)}/tracks/${encodeURIComponent(id)}`, 'DELETE');
                    showToast('Removed track from playlist');
                    await fetchPlaylists();
                    fetchLibrary();
                } else if (action === 'delete') {
                    if (!confirm('Delete this track from the Media Library?')) return;
                    await fetchAPI(`/admin/api/library/${id}`, 'DELETE');
                    showToast('Deleted from Media Library');
                    await fetchPlaylists();
                    fetchLibrary();
                }
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
        libraryTbody.addEventListener('change', async (e) => {
            const sel = e.target.closest('select[data-lib-assign-playlist]');
            if (!sel || !sel.value) return;
            const libId = parseInt(sel.dataset.libAssignPlaylist, 10);
            const pid = sel.value;
            try {
                await fetchAPI(`/admin/api/playlists/${encodeURIComponent(pid)}/tracks`, 'POST', {
                    library_id: libId
                });
                showToast('Added track to playlist');
                await fetchPlaylists();
                fetchLibrary();
            } catch (err) {
                showToast(err.message, 'error');
                sel.value = '';
            }
        });
    }

    // ---- Soundboard & Jingles ----
    async function fetchSoundboard() {
        const grid = document.getElementById('soundboard-pads');
        if (!grid) return;
        try {
            const clips = await fetchAPI('/api/soundboard');
            if (!Array.isArray(clips) || clips.length === 0) {
                const empty = document.createElement('p');
                empty.style.color = 'var(--text-secondary)';
                empty.textContent = 'No soundboard clips uploaded yet. Upload a short MP3 jingle above.';
                grid.replaceChildren(empty);
                return;
            }
            const frag = document.createDocumentFragment();
            clips.forEach(clip => {
                const card = document.createElement('div');
                card.className = 'card';
                card.style.backgroundColor = 'var(--bg-element)';
                card.style.padding = '12px';
                card.style.margin = '0';
                card.style.display = 'flex';
                card.style.flexDirection = 'column';
                card.style.gap = '8px';

                const triggerBtn = document.createElement('button');
                triggerBtn.type = 'button';
                triggerBtn.className = 'btn btn-primary';
                triggerBtn.style.width = '100%';
                triggerBtn.dataset.sbAction = 'trigger';
                triggerBtn.dataset.sbId = String(clip.id);
                triggerBtn.textContent = `${clip.emoji || '🔊'} ${clip.name || 'Clip'}`;

                const footer = document.createElement('div');
                footer.style.display = 'flex';
                footer.style.justifyContent = 'space-between';
                footer.style.alignItems = 'center';
                footer.style.fontSize = '0.8rem';
                footer.style.color = 'var(--text-secondary)';

                const metaSpan = document.createElement('span');
                const dur = Number(clip.duration_seconds) > 0 ? `${Number(clip.duration_seconds).toFixed(1)}s` : '-';
                metaSpan.textContent = `${dur} · ${Math.round((Number(clip.gain) || 1) * 100)}%`;

                const delBtn = createButton('btn btn-danger btn-sm', '🗑️', {
                    sbAction: 'delete',
                    sbId: clip.id
                });
                footer.append(metaSpan, delBtn);

                card.append(triggerBtn, footer);
                frag.appendChild(card);
            });
            grid.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to load soundboard', err);
        }
    }

    const sbForm = document.getElementById('soundboard-upload-form');
    if (sbForm) {
        sbForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const fileInput = document.getElementById('sb-file');
            if (!fileInput || !fileInput.files || !fileInput.files[0]) {
                showToast('Select an MP3 file first', 'error');
                return;
            }
            const fd = new FormData();
            fd.append('name', document.getElementById('sb-name').value.trim());
            fd.append('emoji', document.getElementById('sb-emoji').value.trim());
            fd.append('gain', document.getElementById('sb-gain').value);
            fd.append('file', fileInput.files[0]);
            try {
                const res = await fetch('/api/soundboard', { method: 'POST', body: fd });
                if (!res.ok) {
                    const errData = await res.json().catch(() => ({}));
                    throw new Error(errData.detail || 'Upload failed');
                }
                sbForm.reset();
                showToast('Soundboard clip uploaded');
                fetchSoundboard();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const sbRefreshBtn = document.getElementById('btn-refresh-soundboard');
    if (sbRefreshBtn) sbRefreshBtn.addEventListener('click', fetchSoundboard);

    const sbStopBtn = document.getElementById('btn-stop-soundboard');
    if (sbStopBtn) {
        sbStopBtn.addEventListener('click', async () => {
            try {
                await fetchAPI('/api/soundboard/stop', 'POST');
                showToast('Stopped all soundboard SFX');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const sbGrid = document.getElementById('soundboard-pads');
    if (sbGrid) {
        sbGrid.addEventListener('click', async (e) => {
            const btn = e.target.closest('button[data-sb-action]');
            if (!btn) return;
            const id = btn.dataset.sbId;
            const action = btn.dataset.sbAction;
            try {
                if (action === 'trigger') {
                    await fetchAPI(`/api/soundboard/${encodeURIComponent(id)}/trigger`, 'POST', {});
                } else if (action === 'delete') {
                    if (!confirm('Delete this soundboard clip?')) return;
                    await fetchAPI(`/api/soundboard/${encodeURIComponent(id)}`, 'DELETE');
                    showToast('Soundboard clip deleted');
                    fetchSoundboard();
                }
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Station Automation & Play History Recap ----
    function formatRuntimeSummary(totalSecs) {
        const s = Math.max(0, Math.floor(Number(totalSecs) || 0));
        const hours = Math.floor(s / 3600);
        const mins = Math.floor((s % 3600) / 60);
        if (hours > 0) return `${hours}h ${mins}m`;
        return `${mins}m`;
    }

    function renderRankedList(elId, rows, emptyLabel) {
        const list = document.getElementById(elId);
        if (!list) return;
        if (!Array.isArray(rows) || rows.length === 0) {
            const li = document.createElement('li');
            li.style.listStyle = 'none';
            li.style.color = 'var(--text-secondary)';
            li.textContent = emptyLabel;
            list.replaceChildren(li);
            return;
        }
        const frag = document.createDocumentFragment();
        rows.slice(0, 5).forEach(r => {
            const li = document.createElement('li');
            li.style.marginBottom = '4px';
            const title = r.secondary ? `${r.label} — ${r.secondary}` : r.label;
            li.textContent = `${title} (${r.count})`;
            frag.appendChild(li);
        });
        list.replaceChildren(frag);
    }

    function updateHistoryExportLinks() {
        const hoursEl = document.getElementById('recap-hours');
        const hours = hoursEl ? hoursEl.value : '24';
        const m3u = document.getElementById('btn-export-m3u');
        const csv = document.getElementById('btn-export-csv');
        const jsonLink = document.getElementById('btn-export-json');
        if (m3u) m3u.href = `/admin/api/play-history/export?format=m3u&hours=${encodeURIComponent(hours)}`;
        if (csv) csv.href = `/admin/api/play-history/export?format=csv&hours=${encodeURIComponent(hours)}`;
        if (jsonLink) jsonLink.href = `/admin/api/play-history/export?format=json&hours=${encodeURIComponent(hours)}`;
    }

    async function fetchSchedules() {
        try {
            const data = await fetchAPI('/admin/api/automation/schedules');
            const badge = document.getElementById('auto-dj-active-badge');
            const timeEl = document.getElementById('automation-server-time');
            if (timeEl && data.server_local_time) {
                timeEl.textContent = `Server local time: ${data.server_local_time}`;
            }
            if (badge && data.active_source) {
                const src = data.active_source;
                if (!data.auto_dj_enabled) {
                    badge.className = 'badge badge-played';
                    badge.textContent = 'Auto-DJ: Off (enable in Station Rules)';
                } else if (src.mode === 'scheduled') {
                    badge.className = 'badge badge-playing';
                    badge.textContent = `Auto-DJ Scheduled: ${src.schedule_name} → ${src.playlist_name}`;
                } else if (src.mode === 'default_playlist') {
                    badge.className = 'badge badge-approved';
                    badge.textContent = `Auto-DJ Playlist: ${src.playlist_name}`;
                } else {
                    badge.className = 'badge badge-approved';
                    badge.textContent = 'Auto-DJ: All Media Library';
                }
            }

            const tbody = document.getElementById('schedules-tbody');
            if (!tbody) return;
            const rows = Array.isArray(data.schedules) ? data.schedules : [];
            if (rows.length === 0) {
                tbody.replaceChildren(createEmptyRow(7, 'No Auto-DJ time-slot schedules configured.'));
                return;
            }
            const activeSchedId = data.active_source ? data.active_source.schedule_id : null;
            const frag = document.createDocumentFragment();
            rows.forEach(s => {
                const tr = document.createElement('tr');
                if (activeSchedId && s.id === activeSchedId) {
                    tr.style.background = 'rgba(29, 185, 84, 0.1)';
                }
                const tdName = document.createElement('td');
                tdName.style.fontWeight = '600';
                tdName.textContent = s.name || '-';

                const tdPl = document.createElement('td');
                tdPl.textContent = s.playlist_name || '-';

                const tdDays = document.createElement('td');
                tdDays.textContent = String(s.days_of_week || '').toUpperCase().replace(/,/g, ', ');

                const tdWin = document.createElement('td');
                tdWin.textContent = `${s.start_time} – ${s.end_time}`;

                const tdPrio = document.createElement('td');
                tdPrio.textContent = String(s.priority ?? 0);

                const tdStatus = document.createElement('td');
                const stBadge = document.createElement('span');
                const isActiveNow = activeSchedId && s.id === activeSchedId;
                stBadge.className = isActiveNow
                    ? 'badge badge-playing'
                    : (s.enabled ? 'badge badge-approved' : 'badge badge-played');
                stBadge.textContent = isActiveNow ? 'ACTIVE NOW' : (s.enabled ? 'Enabled' : 'Paused');
                tdStatus.appendChild(stBadge);

                const tdAct = document.createElement('td');
                tdAct.style.display = 'flex';
                tdAct.style.gap = '6px';
                tdAct.appendChild(createButton('btn btn-secondary btn-sm', s.enabled ? 'Pause' : 'Enable', {
                    schedAction: 'toggle',
                    schedId: s.id,
                    schedEnabled: s.enabled ? '1' : '0'
                }));
                tdAct.appendChild(createButton('btn btn-danger btn-sm', '🗑️', {
                    schedAction: 'delete',
                    schedId: s.id
                }));

                tr.append(tdName, tdPl, tdDays, tdWin, tdPrio, tdStatus, tdAct);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to fetch Auto-DJ schedules', err);
        }
    }

    async function fetchJingles() {
        try {
            const [jingles, clips] = await Promise.all([
                fetchAPI('/admin/api/automation/jingles'),
                fetchAPI('/api/soundboard').catch(() => [])
            ]);

            const clipSel = document.getElementById('jingle-clip');
            if (clipSel) {
                const prev = clipSel.value;
                const frag = document.createDocumentFragment();
                if (!Array.isArray(clips) || clips.length === 0) {
                    const o = document.createElement('option');
                    o.value = '';
                    o.textContent = 'Upload a soundboard clip first';
                    frag.appendChild(o);
                } else {
                    clips.forEach(c => {
                        const o = document.createElement('option');
                        o.value = String(c.id);
                        o.textContent = `${c.emoji || '🔊'} ${c.name} (${Number(c.duration_seconds || 0).toFixed(1)}s)`;
                        frag.appendChild(o);
                    });
                }
                clipSel.replaceChildren(frag);
                if (prev && Array.isArray(clips) && clips.some(c => String(c.id) === prev)) {
                    clipSel.value = prev;
                }
            }

            const tbody = document.getElementById('jingles-tbody');
            if (!tbody) return;
            if (!Array.isArray(jingles) || jingles.length === 0) {
                tbody.replaceChildren(createEmptyRow(7, 'No scheduled jingles configured.'));
                return;
            }
            const frag = document.createDocumentFragment();
            jingles.forEach(j => {
                const tr = document.createElement('tr');

                const tdName = document.createElement('td');
                tdName.style.fontWeight = '600';
                tdName.textContent = j.name || '-';

                const tdClip = document.createElement('td');
                tdClip.textContent = `${j.clip_emoji || '🔊'} ${j.clip_name || '-'}`;

                const tdCadence = document.createElement('td');
                const parts = [];
                if (j.every_n_tracks > 0) {
                    parts.push(`Every ${j.every_n_tracks} tracks (${j.tracks_since_trigger}/${j.every_n_tracks})`);
                }
                if (j.every_n_minutes > 0) {
                    parts.push(`Every ${j.every_n_minutes} min`);
                }
                tdCadence.textContent = parts.join(' · ') || '-';

                const tdGain = document.createElement('td');
                tdGain.textContent = `${Math.round((Number(j.gain) || 1) * 100)}%`;

                const tdLast = document.createElement('td');
                tdLast.textContent = j.last_triggered_at ? formatDate(j.last_triggered_at) : 'Never';

                const tdStatus = document.createElement('td');
                const badge = document.createElement('span');
                badge.className = j.enabled ? 'badge badge-approved' : 'badge badge-played';
                badge.textContent = j.enabled ? 'Enabled' : 'Paused';
                tdStatus.appendChild(badge);

                const tdAct = document.createElement('td');
                tdAct.style.display = 'flex';
                tdAct.style.gap = '6px';
                tdAct.appendChild(createButton('btn btn-primary btn-sm', '▶ Test', {
                    jingleAction: 'trigger',
                    jingleId: j.id
                }));
                tdAct.appendChild(createButton('btn btn-secondary btn-sm', j.enabled ? 'Pause' : 'Enable', {
                    jingleAction: 'toggle',
                    jingleId: j.id,
                    jingleEnabled: j.enabled ? '1' : '0'
                }));
                tdAct.appendChild(createButton('btn btn-danger btn-sm', '🗑️', {
                    jingleAction: 'delete',
                    jingleId: j.id
                }));

                tr.append(tdName, tdClip, tdCadence, tdGain, tdLast, tdStatus, tdAct);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to fetch jingle schedules', err);
        }
    }

    async function fetchPlayHistoryAndRecap() {
        try {
            updateHistoryExportLinks();
            const hoursEl = document.getElementById('recap-hours');
            const searchEl = document.getElementById('history-search-input');
            const hours = hoursEl ? hoursEl.value : '24';
            const q = searchEl ? searchEl.value.trim() : '';

            const histParams = new URLSearchParams({ hours, limit: '150' });
            if (q) histParams.set('q', q);

            const [recap, history] = await Promise.all([
                fetchAPI(`/admin/api/play-history/recap?hours=${encodeURIComponent(hours)}`),
                fetchAPI(`/admin/api/play-history?${histParams.toString()}`)
            ]);

            const totalPlaysEl = document.getElementById('recap-total-plays');
            const uniqueSubEl = document.getElementById('recap-unique-sub');
            const runtimeEl = document.getElementById('recap-runtime');
            const splitEl = document.getElementById('recap-origin-split');
            const skippedEl = document.getElementById('recap-skipped');

            if (totalPlaysEl) totalPlaysEl.textContent = String(recap.total_plays || 0);
            if (uniqueSubEl) {
                uniqueSubEl.textContent = `${recap.unique_tracks || 0} unique tracks · ${recap.unique_artists || 0} artists`;
            }
            if (runtimeEl) runtimeEl.textContent = formatRuntimeSummary(recap.total_duration_seconds);
            if (splitEl) splitEl.textContent = `${recap.guest_plays || 0} / ${recap.auto_dj_plays || 0}`;
            if (skippedEl) skippedEl.textContent = String(recap.skipped_count || 0);

            renderRankedList('recap-top-tracks', recap.top_tracks, 'No plays yet');
            renderRankedList('recap-top-artists', recap.top_artists, 'No artists yet');
            renderRankedList('recap-top-requesters', recap.top_requesters, 'No guest requests yet');

            const tbody = document.getElementById('play-history-tbody');
            if (!tbody) return;
            if (!Array.isArray(history) || history.length === 0) {
                tbody.replaceChildren(createEmptyRow(7, 'No play history recorded in this timeframe.'));
                return;
            }
            const frag = document.createDocumentFragment();
            history.forEach(item => {
                const tr = document.createElement('tr');

                const tdTime = document.createElement('td');
                tdTime.textContent = formatDate(item.played_at);

                const tdTitle = document.createElement('td');
                tdTitle.style.fontWeight = '600';
                tdTitle.textContent = item.title || '-';

                const tdArtist = document.createElement('td');
                tdArtist.style.color = 'var(--text-secondary)';
                tdArtist.textContent = item.artist || '-';

                const tdDur = document.createElement('td');
                tdDur.textContent = formatLibraryDuration(item.duration_seconds);

                const tdOrigin = document.createElement('td');
                const originBadge = document.createElement('span');
                originBadge.className = item.play_origin === 'auto_dj'
                    ? 'badge badge-approved'
                    : 'badge badge-played';
                originBadge.textContent = item.playlist_name
                    ? `${item.play_origin} · ${item.playlist_name}`
                    : (item.play_origin || 'queue');
                tdOrigin.appendChild(originBadge);

                const tdReqBy = document.createElement('td');
                tdReqBy.textContent = item.requested_by || (item.play_origin === 'auto_dj' ? 'Auto-DJ' : '-');

                const tdResult = document.createElement('td');
                const resBadge = document.createElement('span');
                resBadge.className = item.skipped ? 'badge badge-rejected' : 'badge badge-playing';
                resBadge.textContent = item.skipped ? 'Skipped' : 'Played';
                tdResult.appendChild(resBadge);

                tr.append(tdTime, tdTitle, tdArtist, tdDur, tdOrigin, tdReqBy, tdResult);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (err) {
            console.error('Failed to fetch play history and recap', err);
        }
    }

    async function fetchAutomationTab() {
        await fetchPlaylists();
        await Promise.all([
            fetchSchedules(),
            fetchJingles(),
            fetchPlayHistoryAndRecap()
        ]);
    }

    const refreshAutomationBtn = document.getElementById('btn-refresh-automation');
    if (refreshAutomationBtn) {
        refreshAutomationBtn.addEventListener('click', fetchAutomationTab);
    }

    const createScheduleForm = document.getElementById('create-schedule-form');
    if (createScheduleForm) {
        createScheduleForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const days = Array.from(document.querySelectorAll('.sched-day-cb:checked'))
                .map(cb => cb.value)
                .join(',');
            const playlistVal = document.getElementById('sched-playlist').value;
            if (!playlistVal) {
                showToast('Create a Media Library playlist first.', 'error');
                return;
            }
            try {
                await fetchAPI('/admin/api/automation/schedules', 'POST', {
                    name: document.getElementById('sched-name').value.trim(),
                    playlist_id: parseInt(playlistVal, 10),
                    days_of_week: days,
                    start_time: document.getElementById('sched-start').value,
                    end_time: document.getElementById('sched-end').value,
                    priority: parseInt(document.getElementById('sched-priority').value || '0', 10),
                    enabled: true
                });
                document.getElementById('sched-name').value = '';
                showToast('Auto-DJ schedule added');
                fetchSchedules();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const schedulesTbody = document.getElementById('schedules-tbody');
    if (schedulesTbody) {
        schedulesTbody.addEventListener('click', async (e) => {
            const btn = e.target.closest('button[data-sched-action]');
            if (!btn) return;
            const id = btn.dataset.schedId;
            const action = btn.dataset.schedAction;
            try {
                if (action === 'toggle') {
                    const currentlyEnabled = btn.dataset.schedEnabled === '1';
                    await fetchAPI(`/admin/api/automation/schedules/${encodeURIComponent(id)}`, 'PATCH', {
                        enabled: !currentlyEnabled
                    });
                    showToast(currentlyEnabled ? 'Schedule paused' : 'Schedule enabled');
                    fetchSchedules();
                } else if (action === 'delete') {
                    if (!confirm('Delete this Auto-DJ schedule?')) return;
                    await fetchAPI(`/admin/api/automation/schedules/${encodeURIComponent(id)}`, 'DELETE');
                    showToast('Schedule deleted');
                    fetchSchedules();
                }
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const createJingleForm = document.getElementById('create-jingle-form');
    if (createJingleForm) {
        createJingleForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const clipVal = document.getElementById('jingle-clip').value;
            if (!clipVal) {
                showToast('Upload a Soundboard clip first.', 'error');
                return;
            }
            try {
                await fetchAPI('/admin/api/automation/jingles', 'POST', {
                    name: document.getElementById('jingle-name').value.trim(),
                    clip_id: parseInt(clipVal, 10),
                    every_n_tracks: parseInt(document.getElementById('jingle-tracks').value || '0', 10),
                    every_n_minutes: parseInt(document.getElementById('jingle-minutes').value || '0', 10),
                    gain: parseFloat(document.getElementById('jingle-gain').value || '1.0'),
                    enabled: true
                });
                document.getElementById('jingle-name').value = '';
                showToast('Scheduled jingle created');
                fetchJingles();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const jinglesTbody = document.getElementById('jingles-tbody');
    if (jinglesTbody) {
        jinglesTbody.addEventListener('click', async (e) => {
            const btn = e.target.closest('button[data-jingle-action]');
            if (!btn) return;
            const id = btn.dataset.jingleId;
            const action = btn.dataset.jingleAction;
            try {
                if (action === 'trigger') {
                    await fetchAPI(`/admin/api/automation/jingles/${encodeURIComponent(id)}/trigger`, 'POST', {});
                    showToast('Jingle triggered with auto-ducking');
                    fetchJingles();
                } else if (action === 'toggle') {
                    const currentlyEnabled = btn.dataset.jingleEnabled === '1';
                    await fetchAPI(`/admin/api/automation/jingles/${encodeURIComponent(id)}`, 'PATCH', {
                        enabled: !currentlyEnabled
                    });
                    showToast(currentlyEnabled ? 'Jingle schedule paused' : 'Jingle schedule enabled');
                    fetchJingles();
                } else if (action === 'delete') {
                    if (!confirm('Delete this scheduled jingle?')) return;
                    await fetchAPI(`/admin/api/automation/jingles/${encodeURIComponent(id)}`, 'DELETE');
                    showToast('Jingle schedule deleted');
                    fetchJingles();
                }
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const recapHoursSelect = document.getElementById('recap-hours');
    if (recapHoursSelect) {
        recapHoursSelect.addEventListener('change', fetchPlayHistoryAndRecap);
    }

    const historySearchInput = document.getElementById('history-search-input');
    if (historySearchInput) {
        let histSearchTimer = null;
        historySearchInput.addEventListener('input', () => {
            clearTimeout(histSearchTimer);
            histSearchTimer = setTimeout(fetchPlayHistoryAndRecap, 250);
        });
    }

    // ---- Audio Quality & Broadcast DSP Settings ----
    function dbfsToMeterPercent(db) {
        if (!Number.isFinite(db) || db <= -60) return 0;
        return Math.max(0, Math.min(100, ((db + 60) / 60) * 100));
    }

    function applyVuBar(fillId, dbId, rmsDb, peakDb) {
        const fill = document.getElementById(fillId);
        const label = document.getElementById(dbId);
        const pct = dbfsToMeterPercent(peakDb);
        if (fill) {
            fill.style.width = `${pct}%`;
            if (peakDb >= -2.0) {
                fill.style.background = 'var(--accent-red)';
            } else if (peakDb >= -10.0) {
                fill.style.background = 'var(--accent-yellow)';
            } else {
                fill.style.background = 'var(--accent-green)';
            }
        }
        if (label) {
            label.textContent = rmsDb <= -60 ? '-∞ dB' : `${peakDb.toFixed(1)} dB`;
        }
    }

    function updateLimiterIndicator(grDb) {
        const el = document.getElementById('audio-limiter-gr-indicator');
        if (!el) return;
        const val = Number.isFinite(grDb) ? grDb : 0;
        if (val < -0.2) {
            el.className = 'badge badge-pending';
            el.textContent = `Limiter GR: ${val.toFixed(1)} dB`;
        } else {
            el.className = 'badge badge-played';
            el.textContent = 'Limiter: 0.0 dB';
        }
    }

    function updateEqValueLabels() {
        const low = document.getElementById('audio-eq-low');
        const mid = document.getElementById('audio-eq-mid');
        const high = document.getElementById('audio-eq-high');
        const lowVal = document.getElementById('audio-eq-low-val');
        const midVal = document.getElementById('audio-eq-mid-val');
        const highVal = document.getElementById('audio-eq-high-val');
        if (low && lowVal) lowVal.textContent = Number(low.value).toFixed(1);
        if (mid && midVal) midVal.textContent = Number(mid.value).toFixed(1);
        if (high && highVal) highVal.textContent = Number(high.value).toFixed(1);
    }

    ['audio-eq-low', 'audio-eq-mid', 'audio-eq-high'].forEach(id => {
        const el = document.getElementById(id);
        if (el) el.addEventListener('input', updateEqValueLabels);
    });

    const btnEqFlat = document.getElementById('btn-eq-flat');
    if (btnEqFlat) {
        btnEqFlat.addEventListener('click', () => {
            ['audio-eq-low', 'audio-eq-mid', 'audio-eq-high'].forEach(id => {
                const el = document.getElementById(id);
                if (el) el.value = '0';
            });
            updateEqValueLabels();
        });
    }

    function updateDuckIndicator(duckingActive, duckGain) {
        const el = document.getElementById('audio-duck-indicator');
        if (!el) return;
        if (duckingActive) {
            const db = 20 * Math.log10(Math.max(duckGain || 0.01, 1e-4));
            el.className = 'badge badge-pending';
            el.textContent = `Ducking: Active (${db.toFixed(1)} dB)`;
        } else {
            el.className = 'badge badge-played';
            el.textContent = 'Ducking: Idle';
        }
    }

    async function pollAudioMeters() {
        if (document.visibilityState !== 'visible') return;
        const activePane = document.querySelector('.tab-pane.active');
        if (!activePane || activePane.id !== 'tab-queue') return;
        try {
            const m = await fetchAPI('/admin/api/audio/meters');
            applyVuBar('vu-left-fill', 'vu-left-db', m.left_rms_db, m.left_peak_db);
            applyVuBar('vu-right-fill', 'vu-right-db', m.right_rms_db, m.right_peak_db);
            updateLimiterIndicator(m.limiter_gr_db);
            if (typeof m.ducking_active === 'boolean') {
                const linearDuck = Math.pow(10, (Number(m.duck_gain_db) || 0) / 20);
                updateDuckIndicator(m.ducking_active, linearDuck);
            }
        } catch (_) {}
    }

    async function fetchAudioSettings() {
        try {
            const cfg = await fetchAPI('/admin/api/audio/settings');
            const loudnormEl = document.getElementById('audio-loudnorm');
            const lufsEl = document.getElementById('audio-target-lufs');
            const xfadeEl = document.getElementById('audio-crossfade');
            const duckEl = document.getElementById('audio-auto-duck');
            const duckDbEl = document.getElementById('audio-duck-db');
            const djMixEl = document.getElementById('audio-dj-mix');
            const eqEnEl = document.getElementById('audio-eq-enabled');
            const eqLowEl = document.getElementById('audio-eq-low');
            const eqMidEl = document.getElementById('audio-eq-mid');
            const eqHighEl = document.getElementById('audio-eq-high');
            const limEnEl = document.getElementById('audio-limiter-enabled');
            const limCeilEl = document.getElementById('audio-limiter-ceiling');
            const silEnEl = document.getElementById('audio-silence-enabled');
            const silThrEl = document.getElementById('audio-silence-threshold');
            const silTimeEl = document.getElementById('audio-silence-timeout');

            if (loudnormEl) loudnormEl.checked = Boolean(cfg.loudness_normalize);
            if (lufsEl) lufsEl.value = String(cfg.loudness_target_lufs);
            if (xfadeEl) xfadeEl.value = String(cfg.crossfade_secs);
            if (duckEl) duckEl.checked = Boolean(cfg.auto_duck_enabled);
            if (duckDbEl) duckDbEl.value = String(cfg.auto_duck_db);
            if (djMixEl) djMixEl.checked = Boolean(cfg.dj_mix_into_music);
            if (eqEnEl) eqEnEl.checked = Boolean(cfg.eq_enabled);
            if (eqLowEl) eqLowEl.value = String(cfg.eq_low_db ?? 0);
            if (eqMidEl) eqMidEl.value = String(cfg.eq_mid_db ?? 0);
            if (eqHighEl) eqHighEl.value = String(cfg.eq_high_db ?? 0);
            if (limEnEl) limEnEl.checked = Boolean(cfg.limiter_enabled);
            if (limCeilEl) limCeilEl.value = String(cfg.limiter_ceiling_db ?? -0.5);
            if (silEnEl) silEnEl.checked = Boolean(cfg.silence_detect_enabled);
            if (silThrEl) silThrEl.value = String(cfg.silence_threshold_db ?? -55);
            if (silTimeEl) silTimeEl.value = String(cfg.silence_timeout_secs ?? 15);
            updateEqValueLabels();
            updateDuckIndicator(Boolean(cfg.ducking_active), cfg.duck_gain);
        } catch (e) {
            console.error('Failed to load audio settings', e);
        }
    }

    const audioSettingsForm = document.getElementById('audio-settings-form');
    if (audioSettingsForm) {
        audioSettingsForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            try {
                const payload = {
                    loudness_normalize: document.getElementById('audio-loudnorm').checked,
                    loudness_target_lufs: parseFloat(document.getElementById('audio-target-lufs').value),
                    crossfade_secs: parseFloat(document.getElementById('audio-crossfade').value),
                    auto_duck_enabled: document.getElementById('audio-auto-duck').checked,
                    auto_duck_db: parseFloat(document.getElementById('audio-duck-db').value),
                    dj_mix_into_music: document.getElementById('audio-dj-mix').checked,
                    eq_enabled: Boolean((document.getElementById('audio-eq-enabled') || {}).checked),
                    eq_low_db: parseFloat((document.getElementById('audio-eq-low') || {}).value || '0'),
                    eq_mid_db: parseFloat((document.getElementById('audio-eq-mid') || {}).value || '0'),
                    eq_high_db: parseFloat((document.getElementById('audio-eq-high') || {}).value || '0'),
                    limiter_enabled: Boolean((document.getElementById('audio-limiter-enabled') || {}).checked),
                    limiter_ceiling_db: parseFloat((document.getElementById('audio-limiter-ceiling') || {}).value || '-0.5'),
                    silence_detect_enabled: Boolean((document.getElementById('audio-silence-enabled') || {}).checked),
                    silence_threshold_db: parseFloat((document.getElementById('audio-silence-threshold') || {}).value || '-55'),
                    silence_timeout_secs: parseInt((document.getElementById('audio-silence-timeout') || {}).value || '15', 10)
                };
                const saved = await fetchAPI('/admin/api/audio/settings', 'PATCH', payload);
                updateDuckIndicator(Boolean(saved.ducking_active), saved.duck_gain);
                showToast('Audio & DSP settings updated');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Icecast2 / Shoutcast Source Relay ----
    function renderIcecastStatus(config, status) {
        const badge = document.getElementById('icecast-status-badge');
        const urlEl = document.getElementById('icecast-listen-url');
        const errEl = document.getElementById('icecast-error-line');
        const st = (status && status.state) || 'disabled';
        if (badge) {
            badge.textContent = st.toUpperCase();
            if (st === 'streaming') badge.className = 'badge badge-playing';
            else if (st === 'connecting') badge.className = 'badge badge-pending';
            else if (st === 'error') badge.className = 'badge badge-rejected';
            else badge.className = 'badge badge-played';
        }
        if (urlEl) {
            const parts = [];
            if (config && config.public_listen_url) {
                parts.push(`Mount URL: ${config.public_listen_url}`);
            } else {
                parts.push('Relay the live post-mixer broadcast feed to an external Icecast2 mountpoint.');
            }
            if (status && status.reconnect_count > 0) {
                parts.push(`Reconnects: ${status.reconnect_count}`);
            }
            urlEl.textContent = parts.join(' · ');
        }
        if (errEl) {
            if (status && status.last_error) {
                errEl.style.display = '';
                errEl.textContent = `Last error: ${status.last_error}`;
            } else {
                errEl.style.display = 'none';
                errEl.textContent = '';
            }
        }
    }

    async function fetchIcecastSettings() {
        try {
            const data = await fetchAPI('/admin/api/icecast');
            const cfg = data.config || {};
            const setVal = (id, v) => {
                const el = document.getElementById(id);
                if (el && v !== undefined && v !== null) el.value = String(v);
            };
            const setChk = (id, v) => {
                const el = document.getElementById(id);
                if (el) el.checked = Boolean(v);
            };
            setChk('ice-enabled', cfg.enabled);
            setVal('ice-host', cfg.host || '');
            setVal('ice-port', cfg.port || 8000);
            setVal('ice-mount', cfg.mount || '/klangdeck.mp3');
            setVal('ice-format', cfg.format || 'mp3');
            setVal('ice-bitrate', cfg.bitrate_kbps || 192);
            setVal('ice-username', cfg.username || 'source');
            setVal('ice-stream-name', cfg.stream_name || 'KlangDeck Radio');
            setVal('ice-stream-genre', cfg.stream_genre || 'Various');
            setVal('ice-stream-desc', cfg.stream_description || 'Live broadcast powered by KlangDeck');
            setChk('ice-public', cfg.public);
            const pwEl = document.getElementById('ice-password');
            if (pwEl) {
                pwEl.value = '';
                pwEl.placeholder = cfg.password_configured
                    ? 'Password configured (leave blank to keep)'
                    : 'Enter Icecast source password';
            }
            renderIcecastStatus(cfg, data.status);
        } catch (err) {
            console.error('Failed to fetch Icecast settings', err);
        }
    }

    async function pollIcecastStatus() {
        if (document.visibilityState !== 'visible') return;
        try {
            const data = await fetchAPI('/admin/api/icecast');
            renderIcecastStatus(data.config || {}, data.status);
        } catch (_) {}
    }

    const icecastForm = document.getElementById('icecast-form');
    if (icecastForm) {
        icecastForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            try {
                const payload = {
                    enabled: document.getElementById('ice-enabled').checked,
                    host: document.getElementById('ice-host').value.trim(),
                    port: parseInt(document.getElementById('ice-port').value || '8000', 10),
                    mount: document.getElementById('ice-mount').value.trim(),
                    format: document.getElementById('ice-format').value,
                    bitrate_kbps: parseInt(document.getElementById('ice-bitrate').value || '192', 10),
                    username: document.getElementById('ice-username').value.trim(),
                    stream_name: document.getElementById('ice-stream-name').value.trim(),
                    stream_genre: document.getElementById('ice-stream-genre').value.trim(),
                    stream_description: document.getElementById('ice-stream-desc').value.trim(),
                    public: document.getElementById('ice-public').checked
                };
                const pwEl = document.getElementById('ice-password');
                const pw = pwEl ? pwEl.value : '';
                if (pw) payload.password = pw;
                const saved = await fetchAPI('/admin/api/icecast', 'PATCH', payload);
                if (pwEl) {
                    pwEl.value = '';
                    pwEl.placeholder = (saved.config && saved.config.password_configured)
                        ? 'Password configured (leave blank to keep)'
                        : 'Enter Icecast source password';
                }
                renderIcecastStatus(saved.config, saved.status);
                showToast('Icecast relay settings saved');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const icecastReconnectBtn = document.getElementById('btn-icecast-reconnect');
    if (icecastReconnectBtn) {
        icecastReconnectBtn.addEventListener('click', async () => {
            try {
                await fetchAPI('/admin/api/icecast/reconnect', 'POST', {});
                showToast('Icecast relay reconnecting...');
                setTimeout(fetchIcecastSettings, 800);
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Audio Channels (VBAN) ----
    function renderDiscoveredStreams(streams) {
        const tbody = document.getElementById('discovered-tbody');
        if (!tbody) return;
        if (!streams || streams.length === 0) {
            tbody.replaceChildren(createEmptyRow(5, 'No unrouted VBAN streams detected.'));
            return;
        }
        const fragment = document.createDocumentFragment();
        streams.forEach(s => {
            const tr = document.createElement('tr');

            const tdName = document.createElement('td');
            tdName.style.fontWeight = '600';
            tdName.textContent = s.stream_name || '-';

            const tdSrc = document.createElement('td');
            tdSrc.textContent = s.source_ip || '-';

            const tdFmt = document.createElement('td');
            const srKhz = s.sample_rate ? `${(s.sample_rate / 1000).toFixed(1)} kHz` : '-';
            tdFmt.textContent = `${srKhz} / ${s.channels || 0}ch`;

            const tdRate = document.createElement('td');
            tdRate.textContent = `${Number(s.packets_per_sec || 0).toFixed(1)} pps`;

            const tdAct = document.createElement('td');
            tdAct.appendChild(
                createButton('btn btn-primary btn-sm', 'Use in Form', {
                    discoverFill: '1',
                    sourceIp: s.source_ip || '',
                    streamName: s.stream_name || ''
                })
            );

            tr.append(tdName, tdSrc, tdFmt, tdRate, tdAct);
            fragment.appendChild(tr);
        });
        tbody.replaceChildren(fragment);
    }

    async function fetchChannels() {
        const tbody = document.getElementById('channels-tbody');
        if (!tbody) return;
        try {
            const [data, discovered] = await Promise.all([
                fetchAPI('/api/vban/status'),
                fetchAPI('/api/vban/discovered').catch(() => [])
            ]);
            renderDiscoveredStreams(discovered);

            if (!data || data.length === 0) {
                tbody.replaceChildren(createEmptyRow(7, 'No routes configured.'));
                return;
            }

            const fragment = document.createDocumentFragment();
            data.forEach(item => {
                const tr = document.createElement('tr');

                const tdStream = document.createElement('td');
                const renameSuffix = item.new_name && item.new_name !== item.stream_name
                    ? ` → ${item.new_name}`
                    : '';
                tdStream.textContent = `${item.stream_name || '-'}${renameSuffix}`;

                const tdSrc = document.createElement('td');
                tdSrc.textContent = item.source_ip || '-';

                const tdDst = document.createElement('td');
                tdDst.textContent = item.dest_ip || '-';

                const tdStats = document.createElement('td');
                const onlineBadge = document.createElement('span');
                onlineBadge.className = `badge ${item.online ? 'badge-playing' : 'badge-played'}`;
                onlineBadge.textContent = item.online ? 'ONLINE' : 'IDLE';
                tdStats.appendChild(onlineBadge);

                const statsLine = document.createElement('div');
                statsLine.style.fontSize = '0.8em';
                statsLine.style.color = 'var(--text-secondary)';
                statsLine.style.marginTop = '4px';
                const srText = item.sample_rate ? `${(item.sample_rate / 1000).toFixed(1)}kHz` : '-';
                statsLine.textContent = `${Number(item.packets_per_sec || 0).toFixed(0)} pps · ${srText}`;
                tdStats.appendChild(statsLine);

                const meterBg = document.createElement('div');
                meterBg.style.height = '4px';
                meterBg.style.width = '90px';
                meterBg.style.marginTop = '4px';
                meterBg.style.background = 'rgba(255,255,255,0.12)';
                meterBg.style.borderRadius = '2px';
                meterBg.style.overflow = 'hidden';
                const meterFill = document.createElement('div');
                const rmsDb = typeof item.rms_db === 'number' ? item.rms_db : -120;
                const meterPct = item.online ? Math.max(0, Math.min(100, ((rmsDb + 60) / 60) * 100)) : 0;
                meterFill.style.height = '100%';
                meterFill.style.width = `${meterPct}%`;
                meterFill.style.background = meterPct > 85 ? 'var(--accent-red)' : 'var(--accent-green)';
                meterBg.appendChild(meterFill);
                tdStats.appendChild(meterBg);

                const routeData = {
                    sourceIp: item.source_ip,
                    streamName: item.stream_name,
                    destIp: item.dest_ip
                };

                const tdGain = document.createElement('td');
                const gainWrap = document.createElement('div');
                gainWrap.style.display = 'flex';
                gainWrap.style.alignItems = 'center';
                gainWrap.style.gap = '6px';
                const gainPct = Math.round((typeof item.gain === 'number' ? item.gain : 1.0) * 100);
                const slider = document.createElement('input');
                slider.type = 'range';
                slider.min = '0';
                slider.max = '200';
                slider.step = '5';
                slider.value = String(gainPct);
                slider.style.width = '80px';
                slider.dataset.routeGain = '1';
                slider.dataset.sourceIp = item.source_ip;
                slider.dataset.streamName = item.stream_name;
                slider.dataset.destIp = item.dest_ip;

                const gainLabel = document.createElement('span');
                gainLabel.style.fontSize = '0.8em';
                gainLabel.style.minWidth = '38px';
                gainLabel.textContent = `${gainPct}%`;

                const isMuted = Boolean(item.muted);
                const muteBtn = createButton(
                    `btn ${isMuted ? 'btn-danger' : 'btn-secondary'} btn-sm`,
                    isMuted ? '🔇' : '🔊',
                    { ...routeData, routeAction: 'mute', muted: isMuted ? '1' : '0' }
                );
                muteBtn.title = isMuted ? 'Unmute route' : 'Mute route';

                gainWrap.append(slider, gainLabel, muteBtn);
                tdGain.appendChild(gainWrap);

                const tdStatus = document.createElement('td');
                const badge = document.createElement('span');
                badge.className = `badge ${item.active ? 'badge-approved' : 'badge-played'}`;
                badge.textContent = item.active ? 'ON' : 'OFF';
                tdStatus.appendChild(badge);

                const tdActions = document.createElement('td');
                tdActions.style.display = 'flex';
                tdActions.style.gap = '6px';
                tdActions.appendChild(
                    createButton('btn btn-secondary btn-sm', 'Toggle', { ...routeData, routeAction: 'toggle' })
                );
                tdActions.appendChild(
                    createButton('btn btn-danger btn-sm', '🗑️', { ...routeData, routeAction: 'delete' })
                );

                tr.append(tdStream, tdSrc, tdDst, tdStats, tdGain, tdStatus, tdActions);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
        } catch (e) {
            tbody.replaceChildren(createEmptyRow(7, 'Failed to load channels'));
        }
    }

    async function updateRouteGain(sourceIp, streamName, destIp, payload) {
        try {
            await fetchAPI(
                `/api/vban/route/${encodeURIComponent(sourceIp)}/${encodeURIComponent(streamName)}/${encodeURIComponent(destIp)}/gain`,
                'PATCH',
                payload
            );
            fetchChannels();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function toggleRoute(sourceIp, streamName, destIp) {
        try {
            await fetchAPI(
                `/api/vban/toggle/${encodeURIComponent(sourceIp)}/${encodeURIComponent(streamName)}/${encodeURIComponent(destIp)}`,
                'POST'
            );
            showToast('Route toggled');
            fetchChannels();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    async function deleteRoute(sourceIp, streamName, destIp) {
        if (!confirm('Are you sure you want to delete this route?')) return;
        try {
            await fetchAPI(
                `/api/vban/delete/${encodeURIComponent(sourceIp)}/${encodeURIComponent(streamName)}/${encodeURIComponent(destIp)}`,
                'DELETE'
            );
            showToast('Route deleted');
            fetchChannels();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    let isDraggingRouteGain = false;
    const channelsTbody = document.getElementById('channels-tbody');
    if (channelsTbody) {
        const markRouteGainDragStart = (e) => {
            if (e.target.closest('[data-route-gain]')) {
                isDraggingRouteGain = true;
            }
        };
        const markRouteGainDragEnd = () => {
            isDraggingRouteGain = false;
        };
        channelsTbody.addEventListener('pointerdown', markRouteGainDragStart);
        channelsTbody.addEventListener('mousedown', markRouteGainDragStart);
        window.addEventListener('pointerup', markRouteGainDragEnd);
        window.addEventListener('pointercancel', markRouteGainDragEnd);
        window.addEventListener('mouseup', markRouteGainDragEnd);
        window.addEventListener('blur', markRouteGainDragEnd);

        channelsTbody.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-route-action]');
            if (!btn) return;
            const { routeAction, sourceIp, streamName, destIp, muted } = btn.dataset;
            if (routeAction === 'toggle') {
                toggleRoute(sourceIp, streamName, destIp);
            } else if (routeAction === 'delete') {
                deleteRoute(sourceIp, streamName, destIp);
            } else if (routeAction === 'mute') {
                updateRouteGain(sourceIp, streamName, destIp, { muted: muted !== '1' });
            }
        });
        channelsTbody.addEventListener('input', (e) => {
            const slider = e.target.closest('[data-route-gain]');
            if (!slider) return;
            isDraggingRouteGain = true;
            const label = slider.nextElementSibling;
            if (label) label.textContent = `${slider.value}%`;
        });
        channelsTbody.addEventListener('change', (e) => {
            const slider = e.target.closest('[data-route-gain]');
            if (!slider) return;
            isDraggingRouteGain = false;
            const { sourceIp, streamName, destIp } = slider.dataset;
            const gain = parseFloat(slider.value) / 100.0;
            updateRouteGain(sourceIp, streamName, destIp, { gain });
        });
    }

    const discoveredTbody = document.getElementById('discovered-tbody');
    if (discoveredTbody) {
        discoveredTbody.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-discover-fill]');
            if (!btn) return;
            const streamInput = document.getElementById('route_stream');
            const srcInput = document.getElementById('route_src_ip');
            const dstInput = document.getElementById('route_dest_ip');
            if (streamInput) streamInput.value = btn.dataset.streamName || '';
            if (srcInput) srcInput.value = btn.dataset.sourceIp || '';
            if (dstInput) dstInput.focus();
            showToast(`Loaded discovered stream "${btn.dataset.streamName}" into route form`);
        });
    }

    const refreshChannelsBtn = document.getElementById('btn-refresh-channels');
    if (refreshChannelsBtn) {
        refreshChannelsBtn.addEventListener('click', fetchChannels);
    }

    // ---- Venue Display & OBS Overlay Manager ----
    function buildObsOverlayUrl() {
        const pos = (document.getElementById('obs-pos') || {}).value || 'bottom-left';
        const layout = (document.getElementById('obs-layout') || {}).value || 'card';
        const scale = (document.getElementById('obs-scale') || {}).value || '1';
        const upnext = Boolean((document.getElementById('obs-upnext') || {}).checked);
        const hideIdle = Boolean((document.getElementById('obs-hide-idle') || {}).checked);
        const accentHex = ((document.getElementById('disp-accent-hex') || {}).value || '').trim().replace(/^#/, '');

        const qs = new URLSearchParams();
        if (pos !== 'bottom-left') qs.set('pos', pos);
        if (layout !== 'card') qs.set('layout', layout);
        if (scale !== '1') qs.set('scale', scale);
        if (upnext) qs.set('upnext', '1');
        if (!hideIdle) qs.set('hide_idle', '0');
        if (/^[0-9a-fA-F]{6}$/.test(accentHex)) qs.set('accent', accentHex.toLowerCase());

        const queryStr = qs.toString();
        return `${window.location.origin}/overlay/obs${queryStr ? '?' + queryStr : ''}`;
    }

    function updateObsBuilderUrl() {
        const url = buildObsOverlayUrl();
        const outEl = document.getElementById('obs-url-output');
        const previewEl = document.getElementById('btn-open-obs-preview');
        if (outEl) outEl.value = url;
        if (previewEl) previewEl.href = url;
    }

    function renderDisplayConfigUI(data) {
        const cfg = (data && data.config) || {};
        const setVal = (id, v) => {
            const el = document.getElementById(id);
            if (el && v !== undefined && v !== null) el.value = String(v);
        };
        const setChk = (id, v) => {
            const el = document.getElementById(id);
            if (el) el.checked = Boolean(v);
        };

        setVal('disp-venue-name', cfg.venue_name || 'KlangDeck');
        const color = /^#[0-9a-fA-F]{6}$/.test(cfg.accent_color || '') ? cfg.accent_color.toLowerCase() : '#1db954';
        setVal('disp-accent-color', color);
        setVal('disp-accent-hex', color);
        setVal('disp-ticker-text', cfg.ticker_text || '');
        setChk('disp-show-qr', cfg.show_qr_on_tv !== false);
        setChk('disp-show-visualizer', cfg.show_visualizer !== false);
        setChk('disp-show-reactions', cfg.show_reactions_on_tv !== false);
        setChk('disp-show-dj-banner', cfg.show_dj_banner !== false);
        setChk('disp-guest-catalog', cfg.public_guest_library_browse !== false);

        const sel = document.getElementById('disp-qr-link-id');
        if (sel) {
            const frag = document.createDocumentFragment();
            const autoOpt = document.createElement('option');
            autoOpt.value = '';
            autoOpt.textContent = 'Auto (Latest Active Public Link)';
            frag.appendChild(autoOpt);
            const links = Array.isArray(data && data.public_links) ? data.public_links : [];
            links.forEach((lk) => {
                const opt = document.createElement('option');
                opt.value = String(lk.id);
                opt.textContent = `#${lk.id} · ${lk.purpose} (expires ${lk.expires_at})`;
                frag.appendChild(opt);
            });
            sel.replaceChildren(frag);
            sel.value = cfg.qr_link_id ? String(cfg.qr_link_id) : '';
        }

        const badge = document.getElementById('display-qr-status-badge');
        if (badge) {
            if (data && data.has_public_qr) {
                badge.className = 'badge badge-playing';
                badge.textContent = `TV QR: ACTIVE (#${data.public_qr_link_id})`;
            } else if (cfg.show_qr_on_tv === false) {
                badge.className = 'badge badge-played';
                badge.textContent = 'TV QR: HIDDEN';
            } else {
                badge.className = 'badge badge-pending';
                badge.textContent = 'TV QR: NO PUBLIC LINK';
            }
        }
        updateObsBuilderUrl();
    }

    async function fetchDisplaySettings() {
        try {
            const data = await fetchAPI('/admin/api/display');
            renderDisplayConfigUI(data);
        } catch (err) {
            console.error('Failed to fetch display settings', err);
        }
    }

    const dispColorPicker = document.getElementById('disp-accent-color');
    const dispColorHex = document.getElementById('disp-accent-hex');
    if (dispColorPicker && dispColorHex) {
        dispColorPicker.addEventListener('input', () => {
            dispColorHex.value = dispColorPicker.value.toLowerCase();
            updateObsBuilderUrl();
        });
        dispColorHex.addEventListener('input', () => {
            const v = dispColorHex.value.trim();
            if (/^#[0-9a-fA-F]{6}$/.test(v)) {
                dispColorPicker.value = v.toLowerCase();
                updateObsBuilderUrl();
            }
        });
    }

    ['obs-pos', 'obs-layout', 'obs-scale', 'obs-upnext', 'obs-hide-idle'].forEach((id) => {
        const el = document.getElementById(id);
        if (el) el.addEventListener('change', updateObsBuilderUrl);
    });

    const btnCopyObsUrl = document.getElementById('btn-copy-obs-url');
    if (btnCopyObsUrl) {
        btnCopyObsUrl.addEventListener('click', async () => {
            const out = document.getElementById('obs-url-output');
            const val = out ? out.value : buildObsOverlayUrl();
            try {
                await navigator.clipboard.writeText(val);
                showToast('OBS overlay URL copied to clipboard');
            } catch (_) {
                showToast(val, 'info');
            }
        });
    }

    const displaySettingsForm = document.getElementById('display-settings-form');
    if (displaySettingsForm) {
        displaySettingsForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            try {
                const rawLinkId = (document.getElementById('disp-qr-link-id') || {}).value || '';
                const payload = {
                    venue_name: document.getElementById('disp-venue-name').value.trim(),
                    accent_color: document.getElementById('disp-accent-hex').value.trim(),
                    ticker_text: document.getElementById('disp-ticker-text').value.trim(),
                    show_qr_on_tv: document.getElementById('disp-show-qr').checked,
                    qr_link_id: rawLinkId ? parseInt(rawLinkId, 10) : null,
                    show_visualizer: document.getElementById('disp-show-visualizer').checked,
                    show_reactions_on_tv: document.getElementById('disp-show-reactions').checked,
                    show_dj_banner: document.getElementById('disp-show-dj-banner').checked,
                    public_guest_library_browse: document.getElementById('disp-guest-catalog').checked
                };
                const saved = await fetchAPI('/admin/api/display', 'PATCH', payload);
                renderDisplayConfigUI(saved);
                showToast('Venue display settings saved');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }
    updateObsBuilderUrl();

    // ---- Access Links ----
    async function fetchLinks() {
        try {
            const data = await fetchAPI('/admin/api/links');
            const tbody = document.getElementById('links-tbody');
            if (!tbody) return;
            if (!data || data.length === 0) {
                tbody.replaceChildren(createEmptyRow(6, 'No links found.'));
                return;
            }

            const fragment = document.createDocumentFragment();
            data.forEach(item => {
                const tr = document.createElement('tr');

                const tdTok = document.createElement('td');
                const code = document.createElement('code');
                code.style.background = 'var(--bg-main)';
                code.style.padding = '2px 6px';
                code.style.borderRadius = '4px';
                code.textContent = item.token || '';
                tdTok.appendChild(code);

                const tdStatus = document.createElement('td');
                const badge = document.createElement('span');
                badge.className = `badge ${getBadgeClass(item.status)}`;
                badge.textContent = item.status || '';
                tdStatus.appendChild(badge);

                const tdBy = document.createElement('td');
                tdBy.textContent = item.created_by || 'System';

                const tdCreated = document.createElement('td');
                tdCreated.textContent = formatDate(item.created_at);

                const tdUsed = document.createElement('td');
                tdUsed.textContent = item.used_at ? formatDate(item.used_at) : '-';

                const tdActions = document.createElement('td');
                const stack = document.createElement('div');
                stack.style.display = 'flex';
                stack.style.flexDirection = 'column';
                stack.style.gap = '4px';

                const caps = [
                    item.can_request ? 'Requests' : '',
                    item.can_upload ? 'Uploads' : ''
                ].filter(Boolean).join(' + ') || item.purpose || 'all';

                const s1 = document.createElement('small');
                s1.textContent = `${caps} · max ${item.max_uses || 1}`;
                const s2 = document.createElement('small');
                s2.textContent = `user ${item.per_user_limit || 1} · cooldown ${item.cooldown_minutes || 0}m`;
                const s3 = document.createElement('small');
                s3.textContent = `${item.max_uploads_per_window || 1}/${item.upload_window_minutes || 60}m`;

                stack.append(s1, s2, s3);
                if (item.status === 'active') {
                    const btnRow = document.createElement('div');
                    btnRow.style.display = 'flex';
                    btnRow.style.gap = '6px';
                    btnRow.style.flexWrap = 'wrap';

                    const qrLink = document.createElement('a');
                    qrLink.href = `/admin/poster?link_id=${encodeURIComponent(item.id)}`;
                    qrLink.target = '_blank';
                    qrLink.rel = 'noopener noreferrer';
                    qrLink.className = 'btn btn-primary btn-sm';
                    qrLink.textContent = '🖨️ QR Poster';
                    btnRow.appendChild(qrLink);

                    btnRow.appendChild(
                        createButton('btn btn-warning btn-sm', 'Revoke', { revokeLinkId: item.id })
                    );
                    stack.appendChild(btnRow);
                }
                tdActions.appendChild(stack);

                tr.append(tdTok, tdStatus, tdBy, tdCreated, tdUsed, tdActions);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
        } catch (e) {
            console.error(e);
        }
    }

    async function revokeLink(id) {
        try {
            await fetchAPI(`/admin/api/links/${encodeURIComponent(id)}`, 'DELETE');
            showToast('Link revoked');
            fetchLinks();
            fetchDisplaySettings();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    const linksTbody = document.getElementById('links-tbody');
    if (linksTbody) {
        linksTbody.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-revoke-link-id]');
            if (btn) revokeLink(btn.dataset.revokeLinkId);
        });
    }

    const generateLinksForm = document.getElementById('generate-links-form');
    if (generateLinksForm) {
        generateLinksForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const count = document.getElementById('link_count').value;
            const hours = document.getElementById('link_expiry').value;
            const canRequest = document.getElementById('link_can_request').checked;
            const canUpload = document.getElementById('link_can_upload').checked;
            const maxUses = document.getElementById('link_max_uses').value;
            const perUserLimit = document.getElementById('link_per_user_limit').value;
            const cooldownMinutes = document.getElementById('link_cooldown').value;
            const maxUploads = document.getElementById('link_max_uploads').value;
            const windowMinutes = document.getElementById('link_window').value;

            const parsedMaxUses = Math.max(1, parseInt(maxUses, 10) || 1);

            try {
                const res = await fetchAPI('/admin/api/links/generate', 'POST', {
                    count: parseInt(count, 10),
                    expiry_minutes: parseInt(hours, 10) * 60,
                    can_request: canRequest,
                    can_upload: canUpload,
                    max_uses: parsedMaxUses,
                    per_user_limit: parseInt(perUserLimit, 10),
                    cooldown_minutes: parseInt(cooldownMinutes, 10),
                    max_uploads_per_window: parseInt(maxUploads, 10),
                    upload_window_minutes: parseInt(windowMinutes, 10),
                    per_ip_limit: parsedMaxUses,
                    per_user_agent_limit: parsedMaxUses,
                    quota_window_minutes: parseInt(windowMinutes, 10),
                    is_public: true
                });

                const resultDiv = document.getElementById('generated-links-result');
                if (resultDiv) {
                    const frag = document.createDocumentFragment();
                    (res.urls || []).forEach(url => {
                        const row = document.createElement('div');
                        if (isSafeHttpUrl(url)) {
                            const a = document.createElement('a');
                            a.href = url;
                            a.target = '_blank';
                            a.rel = 'noopener noreferrer';
                            a.style.color = 'inherit';
                            a.textContent = url;
                            row.appendChild(a);
                        } else {
                            row.textContent = String(url);
                        }
                        frag.appendChild(row);
                    });
                    resultDiv.replaceChildren(frag);
                    resultDiv.style.display = 'block';
                }
                showToast(`${(res.urls || []).length} links generated`);
                fetchLinks();
                fetchDisplaySettings();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Invite Codes ----
    async function fetchInviteCodes() {
        try {
            const data = await fetchAPI('/admin/api/invite-codes');
            const tbody = document.getElementById('invite-codes-tbody');
            if (!tbody) return;
            if (!data || data.length === 0) {
                tbody.replaceChildren(createEmptyRow(6, 'No invite codes found.'));
                return;
            }

            const fragment = document.createDocumentFragment();
            data.forEach(item => {
                const tr = document.createElement('tr');

                const tdCode = document.createElement('td');
                const codeEl = document.createElement('code');
                codeEl.style.background = 'var(--bg-main)';
                codeEl.style.padding = '2px 6px';
                codeEl.style.borderRadius = '4px';
                codeEl.textContent = item.code || '';
                tdCode.appendChild(codeEl);

                const tdRole = document.createElement('td');
                const badge = document.createElement('span');
                badge.className = 'badge badge-played';
                badge.textContent = item.role || 'guest';
                tdRole.appendChild(badge);

                const tdUses = document.createElement('td');
                tdUses.textContent = `${item.used_count || 0}/${item.max_uses || 1}`;

                const tdExp = document.createElement('td');
                tdExp.textContent = item.expires_at ? formatDate(item.expires_at) : '-';

                const tdPerms = document.createElement('td');
                const perms = [
                    Number(item.allow_uploads) ? 'Upload' : '',
                    Number(item.allow_urls) ? 'URL' : ''
                ].filter(Boolean).join(' · ') || 'None';
                tdPerms.textContent = perms;

                const tdCreated = document.createElement('td');
                tdCreated.textContent = item.created_at ? formatDate(item.created_at) : '-';

                tr.append(tdCode, tdRole, tdUses, tdExp, tdPerms, tdCreated);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
        } catch (e) {
            console.error(e);
        }
    }

    const generateInviteForm = document.getElementById('generate-invite-form');
    if (generateInviteForm) {
        generateInviteForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const body = {
                code: document.getElementById('invite_code').value.trim(),
                role: document.getElementById('invite_role').value,
                expires_minutes: parseInt(document.getElementById('invite_expiry').value || '60', 10),
                max_uses: parseInt(document.getElementById('invite_max_uses').value || '1', 10),
                allow_uploads: document.getElementById('invite_allow_uploads').checked,
                allow_urls: document.getElementById('invite_allow_urls').checked
            };
            try {
                const res = await fetchAPI('/admin/api/invite-codes/generate', 'POST', body);
                const resultDiv = document.getElementById('generated-invite-result');
                if (resultDiv) {
                    const line1 = document.createElement('div');
                    const strong = document.createElement('strong');
                    strong.textContent = 'Invite Code: ';
                    const code = document.createElement('code');
                    code.textContent = res.code || '';
                    line1.append(strong, code);

                    const line2 = document.createElement('div');
                    line2.textContent = `Role: ${res.role} · ${res.max_uses} uses · ${res.expires_minutes} min`;

                    resultDiv.replaceChildren(line1, line2);
                    resultDiv.style.display = 'block';
                }
                showToast('Invite code generated');
                fetchInviteCodes();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Users ----
    async function fetchUsers() {
        try {
            const data = await fetchAPI('/admin/api/users');
            const tbody = document.getElementById('users-tbody');
            if (!tbody) return;
            if (!data || data.length === 0) {
                tbody.replaceChildren(createEmptyRow(5, 'No users found.'));
                return;
            }

            const fragment = document.createDocumentFragment();
            data.forEach(item => {
                const tr = document.createElement('tr');

                const tdUser = document.createElement('td');
                tdUser.textContent = item.username || '';

                const tdRole = document.createElement('td');
                const roleBadge = document.createElement('span');
                roleBadge.className = 'badge badge-played';
                roleBadge.textContent = item.role || '';
                tdRole.appendChild(roleBadge);

                const tdActive = document.createElement('td');
                const activeBadge = document.createElement('span');
                activeBadge.className = `badge ${item.is_active ? 'badge-approved' : 'badge-rejected'}`;
                activeBadge.textContent = item.is_active ? 'Active' : 'Inactive';
                tdActive.appendChild(activeBadge);

                const tdCreated = document.createElement('td');
                tdCreated.textContent = formatDate(item.created_at);

                const tdActions = document.createElement('td');
                if (item.is_active) {
                    tdActions.appendChild(
                        createButton('btn btn-danger btn-sm', 'Deactivate', { deactivateUserId: item.id })
                    );
                }

                tr.append(tdUser, tdRole, tdActive, tdCreated, tdActions);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
        } catch (e) {
            console.error(e);
        }
    }

    async function deactivateUser(id) {
        if (!confirm('Deactivate this user?')) return;
        try {
            await fetchAPI(`/admin/api/users/${encodeURIComponent(id)}`, 'DELETE');
            showToast('User deactivated');
            fetchUsers();
        } catch (e) {
            showToast(e.message, 'error');
        }
    }

    const usersTbody = document.getElementById('users-tbody');
    if (usersTbody) {
        usersTbody.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-deactivate-user-id]');
            if (btn) deactivateUser(btn.dataset.deactivateUserId);
        });
    }

    const createUserForm = document.getElementById('create-user-form');
    if (createUserForm) {
        createUserForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const body = {
                username: document.getElementById('new_username').value,
                password: document.getElementById('new_password').value,
                role: document.getElementById('new_role').value
            };
            try {
                await fetchAPI('/admin/api/users', 'POST', body);
                showToast('User created');
                createUserForm.reset();
                fetchUsers();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Bans ----
    async function fetchBans() {
        try {
            const data = await fetchAPI('/admin/api/bans');
            const tbody = document.getElementById('bans-tbody');
            if (!tbody) return;
            if (!data || data.length === 0) {
                tbody.replaceChildren(createEmptyRow(5, 'No active bans.'));
                return;
            }

            const fragment = document.createDocumentFragment();
            data.forEach(item => {
                const tr = document.createElement('tr');

                const tdUser = document.createElement('td');
                tdUser.textContent = String(item.username || item.user_id || 'Unknown');

                const tdIp = document.createElement('td');
                tdIp.textContent = item.ip_address || '-';

                const tdReason = document.createElement('td');
                tdReason.textContent = item.reason || 'security_violation';

                const tdUntil = document.createElement('td');
                tdUntil.textContent = item.banned_until ? formatDate(item.banned_until) : '-';

                const tdStatus = document.createElement('td');
                const badge = document.createElement('span');
                badge.className = `badge ${item.is_active ? 'badge-approved' : 'badge-rejected'}`;
                badge.textContent = item.is_active ? 'Active' : 'Expired';
                tdStatus.appendChild(badge);

                tr.append(tdUser, tdIp, tdReason, tdUntil, tdStatus);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
        } catch (e) {
            console.error(e);
        }
    }

    const refreshBansBtn = document.getElementById('btn-refresh-bans');
    if (refreshBansBtn) {
        refreshBansBtn.addEventListener('click', fetchBans);
    }

    // ---- Audit Log ----
    async function fetchAudit() {
        try {
            const filters = new URLSearchParams({
                category: document.getElementById('audit-category').value,
                search: document.getElementById('audit-search').value,
                limit: '200'
            });
            const data = await fetchAPI(`/admin/api/audit-log?${filters.toString()}`);
            const tbody = document.getElementById('audit-tbody');
            if (!tbody) return;
            if (!data || data.length === 0) {
                tbody.replaceChildren(createEmptyRow(8, 'No matching audit events.'));
                return;
            }

            const fragment = document.createDocumentFragment();
            data.forEach(item => {
                const tr = document.createElement('tr');

                const tdTime = document.createElement('td');
                tdTime.textContent = formatDate(item.timestamp);

                const tdCat = document.createElement('td');
                tdCat.textContent = item.category || 'system';

                const tdUser = document.createElement('td');
                tdUser.textContent = item.username || 'System';

                const tdAction = document.createElement('td');
                const strong = document.createElement('strong');
                strong.textContent = item.action || '-';
                tdAction.appendChild(strong);

                const tdDetails = document.createElement('td');
                tdDetails.textContent = item.details || '-';

                const tdIp = document.createElement('td');
                tdIp.textContent = item.ip_address || '-';

                const tdReq = document.createElement('td');
                tdReq.textContent = `${item.request_method || ''} ${item.request_path || ''}`.trim() || '-';

                const tdUa = document.createElement('td');
                tdUa.title = item.user_agent || '';
                tdUa.textContent = (item.user_agent || '-').slice(0, 48);

                tr.append(tdTime, tdCat, tdUser, tdAction, tdDetails, tdIp, tdReq, tdUa);
                fragment.appendChild(tr);
            });

            tbody.replaceChildren(fragment);
        } catch (e) {
            console.error(e);
        }
    }

    const filterAuditBtn = document.getElementById('btn-filter-audit');
    if (filterAuditBtn) {
        filterAuditBtn.addEventListener('click', fetchAudit);
    }

    // ---- System & Insights ----
    async function fetchAdminStats() {
        try {
            const stats = await fetchAPI('/admin/api/stats');
            const req = stats.requests || {};
            const users = stats.users || {};

            const totalEl = document.getElementById('stat-req-total');
            const breakdownEl = document.getElementById('stat-req-breakdown');
            const votesEl = document.getElementById('stat-total-votes');
            const usersTotalEl = document.getElementById('stat-users-total');
            const usersSummaryEl = document.getElementById('stat-users-summary');
            const sessionsEl = document.getElementById('stat-active-sessions');

            if (totalEl) totalEl.textContent = String(req.total ?? 0);
            if (breakdownEl) {
                breakdownEl.textContent = `${req.pending ?? 0} pending · ${req.approved ?? 0} queued · ${req.played ?? 0} played`;
            }
            if (votesEl) votesEl.textContent = String(stats.total_votes ?? 0);
            if (usersTotalEl) usersTotalEl.textContent = String(users.total ?? 0);
            if (usersSummaryEl) {
                usersSummaryEl.textContent = `${users.active ?? 0} active (${users.guests ?? 0} guests)`;
            }
            if (sessionsEl) sessionsEl.textContent = String(stats.active_sessions ?? 0);

            const tbody = document.getElementById('top-songs-tbody');
            if (!tbody) return;
            const songs = stats.top_songs || [];
            if (songs.length === 0) {
                tbody.replaceChildren(createEmptyRow(4, 'No song requests recorded yet.'));
                return;
            }
            const frag = document.createDocumentFragment();
            songs.forEach((song, idx) => {
                const tr = document.createElement('tr');
                const tdRank = document.createElement('td');
                tdRank.textContent = String(idx + 1);
                const tdTitle = document.createElement('td');
                tdTitle.style.fontWeight = '600';
                tdTitle.textContent = song.title || '-';
                const tdArtist = document.createElement('td');
                tdArtist.textContent = song.artist || '-';
                const tdCount = document.createElement('td');
                tdCount.textContent = String(song.count ?? 0);
                tr.append(tdRank, tdTitle, tdArtist, tdCount);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (e) {
            console.error('Failed to load admin stats', e);
        }
    }

    async function fetchSystemHealth() {
        const summaryEl = document.getElementById('health-summary');
        const tbody = document.getElementById('health-binaries-tbody');
        try {
            const health = await fetchAPI('/admin/api/system/health');
            if (summaryEl) {
                const dbText = health.db_ok ? 'DB OK' : 'DB Degraded';
                summaryEl.textContent = `${dbText} · UDP :${health.udp_port} · VBAN Dest :${health.vban_dest_port} · ${health.route_groups} route group(s)`;
            }
            if (!tbody) return;
            const bins = health.binaries || {};
            const entries = [
                ['ffmpeg', bins.ffmpeg],
                ['ffprobe', bins.ffprobe],
                ['yt-dlp', bins.yt_dlp],
                ['spotdl', bins.spotdl],
                ['cloudflared', bins.cloudflared]
            ];
            const frag = document.createDocumentFragment();
            entries.forEach(([name, info]) => {
                const tr = document.createElement('tr');
                const tdName = document.createElement('td');
                tdName.style.fontWeight = '600';
                tdName.textContent = name;

                const tdStatus = document.createElement('td');
                const badge = document.createElement('span');
                const ok = Boolean(info && info.available);
                badge.className = `badge ${ok ? 'badge-approved' : 'badge-rejected'}`;
                badge.textContent = ok ? 'Available' : 'Missing';
                tdStatus.appendChild(badge);

                const tdDetails = document.createElement('td');
                tdDetails.style.fontSize = '0.85em';
                tdDetails.style.color = 'var(--text-secondary)';
                tdDetails.textContent = ok
                    ? (info.version || 'OK')
                    : ((info && info.error) || 'Unavailable');

                tr.append(tdName, tdStatus, tdDetails);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (e) {
            if (summaryEl) summaryEl.textContent = 'Health check failed';
            if (tbody) tbody.replaceChildren(createEmptyRow(3, 'Unable to load system health.'));
        }
    }

    async function fetchActiveSessions() {
        const tbody = document.getElementById('sessions-tbody');
        if (!tbody) return;
        try {
            const sessions = await fetchAPI('/admin/api/sessions');
            if (!sessions || sessions.length === 0) {
                tbody.replaceChildren(createEmptyRow(6, 'No active sessions found.'));
                return;
            }
            const frag = document.createDocumentFragment();
            sessions.forEach(s => {
                const tr = document.createElement('tr');

                const tdUser = document.createElement('td');
                tdUser.textContent = s.username || '-';
                if (s.is_current) {
                    const curBadge = document.createElement('span');
                    curBadge.className = 'badge badge-playing';
                    curBadge.style.marginLeft = '6px';
                    curBadge.textContent = 'Current';
                    tdUser.appendChild(curBadge);
                }

                const tdRole = document.createElement('td');
                const roleBadge = document.createElement('span');
                roleBadge.className = 'badge badge-played';
                roleBadge.textContent = s.role || '-';
                tdRole.appendChild(roleBadge);

                const tdIp = document.createElement('td');
                tdIp.textContent = s.ip_address || '-';

                const tdCreated = document.createElement('td');
                tdCreated.textContent = formatDate(s.created_at);

                const tdExpires = document.createElement('td');
                tdExpires.textContent = formatDate(s.expires_at);

                const tdAction = document.createElement('td');
                if (s.is_current) {
                    const span = document.createElement('span');
                    span.style.color = 'var(--text-secondary)';
                    span.style.fontSize = '0.85em';
                    span.textContent = 'This browser';
                    tdAction.appendChild(span);
                } else {
                    tdAction.appendChild(
                        createButton('btn btn-danger btn-sm', 'Revoke', { revokeSessionId: s.id })
                    );
                }

                tr.append(tdUser, tdRole, tdIp, tdCreated, tdExpires, tdAction);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (e) {
            tbody.replaceChildren(createEmptyRow(6, e.message || 'Unable to load active sessions.'));
        }
    }

    async function fetchWebhooksConfig() {
        try {
            const cfg = await fetchAPI('/admin/api/webhooks');
            const dEn = document.getElementById('wh-discord-enabled');
            const dUrl = document.getElementById('wh-discord-url');
            const dStat = document.getElementById('wh-discord-status');
            const tEn = document.getElementById('wh-telegram-enabled');
            const tTok = document.getElementById('wh-telegram-token');
            const tChat = document.getElementById('wh-telegram-chat-id');
            const tStat = document.getElementById('wh-telegram-status');
            const evtReq = document.getElementById('wh-evt-request');
            const evtDj = document.getElementById('wh-evt-dj');
            const evtSkip = document.getElementById('wh-evt-skip');

            if (dEn) dEn.checked = Boolean(cfg.discord_enabled);
            if (dUrl) dUrl.value = '';
            if (dStat) {
                dStat.textContent = cfg.discord_configured
                    ? `Configured (${cfg.discord_webhook_masked}) — leave blank to keep`
                    : 'Not configured';
            }
            if (tEn) tEn.checked = Boolean(cfg.telegram_enabled);
            if (tTok) tTok.value = '';
            if (tChat) tChat.value = cfg.telegram_chat_id || '';
            if (tStat) {
                tStat.textContent = cfg.telegram_configured
                    ? `Token saved (${cfg.telegram_bot_token_masked}) — leave blank to keep`
                    : 'Not configured';
            }
            if (evtReq) evtReq.checked = Boolean(cfg.notify_on_new_request);
            if (evtDj) evtDj.checked = Boolean(cfg.notify_on_dj_live);
            if (evtSkip) evtSkip.checked = Boolean(cfg.notify_on_skip);
            const evtSilence = document.getElementById('wh-evt-silence');
            if (evtSilence) evtSilence.checked = cfg.notify_on_silence !== false;
        } catch (err) {
            console.error('Failed to load webhook settings', err);
        }
    }

    const webhooksForm = document.getElementById('webhooks-form');
    if (webhooksForm) {
        webhooksForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            try {
                const payload = {
                    discord_enabled: document.getElementById('wh-discord-enabled').checked,
                    discord_webhook_url: document.getElementById('wh-discord-url').value.trim(),
                    telegram_enabled: document.getElementById('wh-telegram-enabled').checked,
                    telegram_bot_token: document.getElementById('wh-telegram-token').value.trim(),
                    telegram_chat_id: document.getElementById('wh-telegram-chat-id').value.trim(),
                    notify_on_new_request: document.getElementById('wh-evt-request').checked,
                    notify_on_dj_live: document.getElementById('wh-evt-dj').checked,
                    notify_on_skip: document.getElementById('wh-evt-skip').checked,
                    notify_on_silence: Boolean((document.getElementById('wh-evt-silence') || {}).checked)
                };
                await fetchAPI('/admin/api/webhooks', 'PATCH', payload);
                showToast('Webhook settings saved');
                fetchWebhooksConfig();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const testWebhooksBtn = document.getElementById('btn-test-webhooks');
    if (testWebhooksBtn) {
        testWebhooksBtn.addEventListener('click', async () => {
            try {
                const res = await fetchAPI('/admin/api/webhooks/test', 'POST');
                const parts = [];
                if (res.discord) parts.push(`Discord: ${res.discord.ok ? 'OK' : res.discord.detail}`);
                if (res.telegram) parts.push(`Telegram: ${res.telegram.ok ? 'OK' : res.telegram.detail}`);
                const allOk = (!res.discord || res.discord.ok) && (!res.telegram || res.telegram.ok);
                showToast(parts.join(' · ') || 'No channels enabled', allOk ? 'success' : 'error');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Two-Factor Authentication (TOTP 2FA) ----
    async function fetch2faStatus() {
        try {
            const st = await fetchAPI('/admin/api/auth/2fa/status');
            const badge = document.getElementById('totp-status-badge');
            const disPanel = document.getElementById('totp-disabled-panel');
            const enPanel = document.getElementById('totp-enabled-panel');
            const setupBox = document.getElementById('totp-setup-box');

            if (badge) {
                badge.className = st.enabled ? 'badge badge-approved' : 'badge badge-played';
                badge.textContent = st.enabled ? 'Enabled' : 'Disabled';
            }
            if (disPanel) disPanel.style.display = st.enabled ? 'none' : '';
            if (enPanel) enPanel.style.display = st.enabled ? '' : 'none';
            if (setupBox && st.enabled) setupBox.style.display = 'none';
        } catch (err) {
            console.error('Failed to fetch 2FA status', err);
        }
    }

    const setup2faBtn = document.getElementById('btn-setup-2fa');
    if (setup2faBtn) {
        setup2faBtn.addEventListener('click', async () => {
            try {
                const res = await fetchAPI('/admin/api/auth/2fa/setup', 'POST');
                const secretEl = document.getElementById('totp-secret-text');
                const imgEl = document.getElementById('totp-qr-img');
                const setupBox = document.getElementById('totp-setup-box');
                if (secretEl) secretEl.textContent = res.secret || '';
                if (imgEl) imgEl.src = `/admin/api/auth/2fa/qr.svg?t=${Date.now()}`;
                if (setupBox) setupBox.style.display = '';
                showToast('Scan QR code with your authenticator app and enter the 6-digit code');
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const enable2faForm = document.getElementById('totp-enable-form');
    if (enable2faForm) {
        enable2faForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const codeEl = document.getElementById('totp-enable-code');
            try {
                await fetchAPI('/admin/api/auth/2fa/enable', 'POST', { code: codeEl.value.trim() });
                codeEl.value = '';
                showToast('2FA enabled successfully!');
                fetch2faStatus();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const disable2faForm = document.getElementById('totp-disable-form');
    if (disable2faForm) {
        disable2faForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const codeEl = document.getElementById('totp-disable-code');
            try {
                await fetchAPI('/admin/api/auth/2fa/disable', 'POST', { code: codeEl.value.trim() });
                codeEl.value = '';
                showToast('2FA disabled');
                fetch2faStatus();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Runtime Settings, Backup/Restore & yt-dlp Self-Update ----
    async function fetchRuntimeSettings() {
        try {
            const st = await fetchAPI('/admin/api/settings');
            const rl = document.getElementById('rt-rate-limit');
            const sess = document.getElementById('rt-session-timeout');
            const link = document.getElementById('rt-link-expiry');
            const dj = document.getElementById('rt-dj-stream');
            const mus = document.getElementById('rt-music-stream');
            if (rl) rl.value = String(st.max_requests_per_minute ?? 60);
            if (sess) sess.value = String(st.session_timeout_minutes ?? 30);
            if (link) link.value = String(st.link_expiry_minutes ?? 10);
            if (dj) dj.value = st.dj_stream_name || 'DJLive';
            if (mus) mus.value = st.music_stream_name || 'CableAS1';
        } catch (err) {
            console.error('Failed to fetch runtime settings', err);
        }
    }

    const rtForm = document.getElementById('runtime-settings-form');
    if (rtForm) {
        rtForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            try {
                await fetchAPI('/admin/api/settings', 'PATCH', {
                    max_requests_per_minute: parseInt(document.getElementById('rt-rate-limit').value || '60', 10),
                    session_timeout_minutes: parseInt(document.getElementById('rt-session-timeout').value || '30', 10),
                    link_expiry_minutes: parseInt(document.getElementById('rt-link-expiry').value || '10', 10),
                    dj_stream_name: document.getElementById('rt-dj-stream').value.trim(),
                    music_stream_name: document.getElementById('rt-music-stream').value.trim()
                });
                showToast('Runtime settings saved');
                fetchRuntimeSettings();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const restoreForm = document.getElementById('backup-restore-form');
    if (restoreForm) {
        restoreForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const fileEl = document.getElementById('backup-file-input');
            if (!fileEl || !fileEl.files || !fileEl.files[0]) {
                showToast('Choose a backup JSON file first', 'error');
                return;
            }
            if (!confirm('Restore settings and VBAN routes from this backup? Existing VBAN routes will be replaced.')) {
                return;
            }
            try {
                const text = await fileEl.files[0].text();
                const parsed = JSON.parse(text);
                const res = await fetchAPI('/admin/api/backup/restore', 'POST', parsed);
                fileEl.value = '';
                showToast(`Restored ${res.settings_restored} settings & ${res.routes_restored} VBAN routes`);
                fetchSystemInsights();
                fetchStationRules();
                fetchAudioSettings();
            } catch (err) {
                showToast(err.message || 'Invalid backup JSON', 'error');
            }
        });
    }

    const updateYtdlpBtn = document.getElementById('btn-update-ytdlp');
    if (updateYtdlpBtn) {
        updateYtdlpBtn.addEventListener('click', async () => {
            updateYtdlpBtn.disabled = true;
            updateYtdlpBtn.textContent = '⏳ Updating...';
            try {
                const res = await fetchAPI('/admin/api/system/update-ytdlp', 'POST');
                const summary = (res.output || '').split('\n')[0] || res.status;
                showToast(`yt-dlp: ${summary}`, res.status === 'success' ? 'success' : 'error');
                fetchSystemHealth();
            } catch (err) {
                showToast(err.message, 'error');
            } finally {
                updateYtdlpBtn.disabled = false;
                updateYtdlpBtn.textContent = '🔄 Update yt-dlp';
            }
        });
    }

    // ---- Scoped Bearer API Keys ----
    async function fetchApiKeys() {
        const tbody = document.getElementById('api-keys-tbody');
        if (!tbody) return;
        try {
            const keys = await fetchAPI('/admin/api/api-keys');
            if (!Array.isArray(keys) || keys.length === 0) {
                tbody.replaceChildren(createEmptyRow(8, 'No API keys created yet.'));
                return;
            }
            const frag = document.createDocumentFragment();
            keys.forEach((k) => {
                const tr = document.createElement('tr');
                const tdName = document.createElement('td');
                tdName.textContent = k.name;

                const tdPrefix = document.createElement('td');
                const code = document.createElement('code');
                code.textContent = `${k.key_prefix}…`;
                tdPrefix.appendChild(code);

                const tdRole = document.createElement('td');
                const roleBadge = document.createElement('span');
                roleBadge.className = 'badge badge-approved';
                roleBadge.textContent = k.role;
                tdRole.appendChild(roleBadge);

                const tdOwner = document.createElement('td');
                tdOwner.textContent = k.owner_username || `#${k.user_id}`;

                const tdUsed = document.createElement('td');
                tdUsed.textContent = k.last_used_at ? formatDate(k.last_used_at) : 'Never';

                const tdExp = document.createElement('td');
                tdExp.textContent = k.expires_at ? formatDate(k.expires_at) : 'Never';

                const tdStatus = document.createElement('td');
                const stBadge = document.createElement('span');
                stBadge.className = k.is_active ? 'badge badge-approved' : 'badge badge-rejected';
                stBadge.textContent = k.is_active ? 'Active' : 'Revoked';
                tdStatus.appendChild(stBadge);

                const tdAct = document.createElement('td');
                if (k.is_active) {
                    const revBtn = createButton('btn btn-danger btn-sm', 'Revoke', { revokeApiKey: k.id });
                    tdAct.appendChild(revBtn);
                } else {
                    tdAct.textContent = '-';
                }

                tr.append(tdName, tdPrefix, tdRole, tdOwner, tdUsed, tdExp, tdStatus, tdAct);
                frag.appendChild(tr);
            });
            tbody.replaceChildren(frag);
        } catch (err) {
            tbody.replaceChildren(createEmptyRow(8, 'API key management requires admin access.'));
        }
    }

    const createApiKeyForm = document.getElementById('create-api-key-form');
    if (createApiKeyForm) {
        createApiKeyForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const nameEl = document.getElementById('api-key-name');
            const roleEl = document.getElementById('api-key-role');
            const expEl = document.getElementById('api-key-expiry');
            const days = parseInt(expEl ? expEl.value : '0', 10);
            try {
                const res = await fetchAPI('/admin/api/api-keys', 'POST', {
                    name: nameEl ? nameEl.value.trim() : '',
                    role: roleEl ? roleEl.value : 'moderator',
                    expires_days: Number.isFinite(days) && days > 0 ? days : null
                });
                if (nameEl) nameEl.value = '';
                const revealBox = document.getElementById('api-key-reveal-box');
                const plainEl = document.getElementById('api-key-plaintext');
                if (revealBox && plainEl && res.plaintext_key) {
                    plainEl.textContent = res.plaintext_key;
                    revealBox.style.display = '';
                }
                showToast('API key created — copy it now');
                fetchApiKeys();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const copyApiKeyBtn = document.getElementById('btn-copy-api-key');
    if (copyApiKeyBtn) {
        copyApiKeyBtn.addEventListener('click', async () => {
            const plainEl = document.getElementById('api-key-plaintext');
            const text = plainEl ? plainEl.textContent : '';
            if (!text) return;
            try {
                await navigator.clipboard.writeText(text);
                showToast('API key copied to clipboard');
            } catch (_) {
                showToast('Could not access clipboard; copy manually', 'error');
            }
        });
    }

    const apiKeysTbody = document.getElementById('api-keys-tbody');
    if (apiKeysTbody) {
        apiKeysTbody.addEventListener('click', async (e) => {
            const btn = e.target.closest('[data-revoke-api-key]');
            if (!btn) return;
            if (!confirm('Revoke this API key immediately?')) return;
            try {
                await fetchAPI(`/admin/api/api-keys/${encodeURIComponent(btn.dataset.revokeApiKey)}`, 'DELETE');
                showToast('API key revoked');
                fetchApiKeys();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    async function fetchSystemInsights() {
        await Promise.all([
            fetchAdminStats(),
            fetchSystemHealth(),
            fetchWebhooksConfig(),
            fetchRuntimeSettings(),
            fetch2faStatus(),
            fetchApiKeys(),
            fetchActiveSessions()
        ]);
    }

    const refreshSystemBtn = document.getElementById('btn-refresh-system');
    if (refreshSystemBtn) {
        refreshSystemBtn.addEventListener('click', fetchSystemInsights);
    }

    const sessionsTbody = document.getElementById('sessions-tbody');
    if (sessionsTbody) {
        sessionsTbody.addEventListener('click', async (e) => {
            const btn = e.target.closest('[data-revoke-session-id]');
            if (!btn) return;
            if (!confirm('Revoke this active session?')) return;
            try {
                await fetchAPI(`/admin/api/sessions/${encodeURIComponent(btn.dataset.revokeSessionId)}`, 'DELETE');
                showToast('Session revoked');
                fetchSystemInsights();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    const revokeOtherSessionsBtn = document.getElementById('btn-revoke-other-sessions');
    if (revokeOtherSessionsBtn) {
        revokeOtherSessionsBtn.addEventListener('click', async () => {
            if (!confirm('Log out all other active sessions? Your current session will remain logged in.')) return;
            try {
                const res = await fetchAPI('/admin/api/sessions/revoke-others', 'POST', {});
                showToast(`Revoked ${res.revoked ?? 0} session(s)`);
                fetchSystemInsights();
            } catch (err) {
                showToast(err.message, 'error');
            }
        });
    }

    // ---- Player Bar State ----
    let _playerElapsedInterval = null;
    let _playerElapsedSeconds = 0;
    let _playerCurrentId = null;
    let _playerDuration = 0;
    let _playerIsLive = false;
    let _playHistoryIds = [];
    let _navigatingPrev = false;
    let _playerStatusInterval = null;
    let _wasPlaying = false;
    let _monitorEnabled = false;
    let _isPausedState = false;
    let isDraggingVolume = false;
    let isDraggingProgress = false;

    const _monitorAudio = document.getElementById('local-monitor-audio');

    function formatTime(totalSeconds) {
        const m = Math.floor(totalSeconds / 60);
        const s = totalSeconds % 60;
        return `${m}:${s < 10 ? '0' : ''}${s}`;
    }

    async function fetchPlayerStatus() {
        try {
            const res = await fetchAPI('/admin/api/player/status');
            _playerDuration = res.duration || 0;
            _playerIsLive = Boolean(res.is_live);
            document.getElementById('player-duration').textContent = res.is_live
                ? 'LIVE'
                : formatTime(Math.floor(_playerDuration));

            if (res.elapsed !== undefined) {
                if (!isDraggingProgress) {
                    _playerElapsedSeconds = Math.floor(res.elapsed);
                    document.getElementById('player-elapsed').textContent = formatTime(_playerElapsedSeconds);
                    if (_playerDuration > 0) {
                        const pct = Math.min(100, (_playerElapsedSeconds / _playerDuration) * 100);
                        document.getElementById('player-progress-fill').style.width = `${pct}%`;
                    }
                }

                if (_monitorEnabled && res.is_playing && _monitorAudio && _monitorAudio.readyState >= 1) {
                    if (!res.is_live && Math.abs(_monitorAudio.currentTime - res.elapsed) > 2.0) {
                        try {
                            _monitorAudio.currentTime = res.elapsed;
                        } catch (_) {}
                    }
                }
            }

            if (res.volume !== undefined && !isDraggingVolume) {
                const volumeFillEl = document.querySelector('.sc-volume-fill');
                if (volumeFillEl) {
                    volumeFillEl.style.width = `${res.volume * 100}%`;
                }
                _monitorAudio.volume = res.volume;
            }
            if (typeof res.ducking_active === 'boolean') {
                updateDuckIndicator(res.ducking_active, res.duck_gain);
            }

            if (_wasPlaying && !res.is_playing && _playerCurrentId) {
                // Server-side station owns auto-advance; simply refresh the UI queue state.
                fetchQueue();
            }
            _wasPlaying = res.is_playing;

            const pauseIcon = document.getElementById('pause-icon');
            const playIcon = document.getElementById('play-icon');
            _isPausedState = res.is_paused;
            if (_isPausedState || !res.is_playing) {
                pauseIcon.style.display = 'none';
                playIcon.style.display = '';
                if (_monitorEnabled) _monitorAudio.pause();
            } else {
                pauseIcon.style.display = '';
                playIcon.style.display = 'none';
                if (_monitorEnabled && _monitorAudio.paused) {
                    _monitorAudio.play().catch(e => console.log(e));
                }
            }
        } catch (err) {
            console.error('Status fetch error', err);
        }
    }

    function updatePlayerBar(item) {
        const bar = document.getElementById('player-bar');
        if (!bar) return;
        if (!item) {
            bar.style.display = 'none';
            if (_playerElapsedInterval) {
                clearInterval(_playerElapsedInterval);
                _playerElapsedInterval = null;
            }
            if (_playerStatusInterval) {
                clearInterval(_playerStatusInterval);
                _playerStatusInterval = null;
            }
            if (_monitorAudio) {
                _monitorAudio.pause();
                _monitorAudio.removeAttribute('src');
                _monitorAudio.load();
            }
            _playerCurrentId = null;
            _playerElapsedSeconds = 0;
            _playerDuration = 0;
            _playerIsLive = false;
            return;
        }

        bar.style.display = '';
        document.getElementById('player-repeat-btn').classList.toggle('active', item.is_looping === 1);

        if (_playerCurrentId !== item.id) {
            if (_playerCurrentId !== null && !_navigatingPrev) {
                if (_playHistoryIds[_playHistoryIds.length - 1] !== _playerCurrentId) {
                    _playHistoryIds.push(_playerCurrentId);
                    if (_playHistoryIds.length > 50) _playHistoryIds.shift();
                }
            }
            _navigatingPrev = false;
            _playerCurrentId = item.id;
            _playerIsLive = false;
            document.getElementById('player-title').textContent = item.title || 'Unknown Title';
            document.getElementById('player-artist').textContent = item.artist || 'Unknown Artist';

            const artEl = document.getElementById('player-art');
            if (isSafeHttpUrl(item.thumbnail_url)) {
                const img = document.createElement('img');
                img.src = item.thumbnail_url;
                img.referrerPolicy = 'no-referrer';
                img.alt = 'Cover Art';
                img.style.width = '100%';
                img.style.height = '100%';
                img.style.objectFit = 'cover';
                img.style.borderRadius = 'inherit';
                img.addEventListener('error', () => {
                    artEl.replaceChildren(createDefaultArtSvg());
                });
                artEl.replaceChildren(img);
            } else {
                artEl.replaceChildren(createDefaultArtSvg());
            }

            _monitorAudio.src = `/admin/api/requests/${encodeURIComponent(item.id)}/audio`;
            if (_monitorEnabled && !_isPausedState) {
                _monitorAudio.play().catch(e => console.log(e));
            }
            _playerElapsedSeconds = 0;
            _playerDuration = 0;
            document.getElementById('player-elapsed').textContent = '0:00';
            document.getElementById('player-progress-fill').style.width = '0%';

            _isPausedState = false;
            document.getElementById('pause-icon').style.display = '';
            document.getElementById('play-icon').style.display = 'none';

            fetchPlayerStatus();

            if (_playerElapsedInterval) clearInterval(_playerElapsedInterval);
            if (_playerStatusInterval) clearInterval(_playerStatusInterval);

            _playerStatusInterval = setInterval(() => {
                if (!eventSource || eventSource.readyState !== EventSource.OPEN) {
                    fetchPlayerStatus();
                }
            }, 30000);

            _playerElapsedInterval = setInterval(() => {
                if (!_isPausedState && !isDraggingProgress) {
                    _playerElapsedSeconds++;
                    document.getElementById('player-elapsed').textContent = formatTime(_playerElapsedSeconds);
                    if (_playerDuration > 0) {
                        const pct = Math.min(100, (_playerElapsedSeconds / _playerDuration) * 100);
                        document.getElementById('player-progress-fill').style.width = `${pct}%`;
                    }
                }
            }, 1000);
        }
    }

    document.getElementById('player-stop-btn').addEventListener('click', () => {
        if (_playerCurrentId !== null) {
            updateReq(_playerCurrentId, 'stop');
        }
    });

    document.getElementById('monitor-btn').addEventListener('click', () => {
        _monitorEnabled = !_monitorEnabled;
        const btn = document.getElementById('monitor-btn');
        btn.style.color = _monitorEnabled ? 'var(--accent-blue)' : 'var(--text-secondary)';

        if (_monitorEnabled && !_isPausedState && _playerCurrentId && _monitorAudio) {
            const syncMonitorPosition = () => {
                if (
                    _monitorEnabled
                    && !_playerIsLive
                    && Number.isFinite(_playerElapsedSeconds)
                    && _playerElapsedSeconds > 0
                ) {
                    try {
                        _monitorAudio.currentTime = _playerElapsedSeconds;
                    } catch (_) {}
                }
            };
            if (_monitorAudio.readyState >= 1) {
                syncMonitorPosition();
            } else {
                _monitorAudio.addEventListener('loadedmetadata', syncMonitorPosition, { once: true });
            }
            _monitorAudio.play().then(() => {
                fetchPlayerStatus();
            }).catch(e => {
                console.log('Autoplay blocked', e);
                _monitorEnabled = false;
                btn.style.color = 'var(--text-secondary)';
                showToast('Playback blocked by browser. Please interact with the page first.', 'error');
            });
        } else if (_monitorAudio) {
            _monitorAudio.pause();
        }
    });

    document.getElementById('player-repeat-btn').addEventListener('click', () => {
        if (_playerCurrentId !== null) {
            toggleLoop(_playerCurrentId);
        }
    });

    document.getElementById('player-prev-btn').addEventListener('click', async () => {
        if (!currentQueue.length) return;
        const isPlayable = (item) => Boolean(item && (item.mp3_path || item.source_url));
        let prevItem = null;
        while (_playHistoryIds.length > 0) {
            const histId = _playHistoryIds.pop();
            if (histId === _playerCurrentId) continue;
            const found = currentQueue.find(i => i.id === histId && isPlayable(i));
            if (found) {
                prevItem = found;
                break;
            }
        }
        if (!prevItem) {
            const playedCandidates = currentQueue
                .filter(i =>
                    String(i.status || '').toLowerCase() === 'played'
                    && i.id !== _playerCurrentId
                    && isPlayable(i)
                )
                .sort((a, b) => Number(b.id) - Number(a.id));
            prevItem = playedCandidates[0] || null;
        }
        if (prevItem) {
            _navigatingPrev = true;
            _playerElapsedSeconds = 0;
            await updateReq(prevItem.id, 'play', false);
        } else if (_playerCurrentId !== null && !_playerIsLive) {
            _playerElapsedSeconds = 0;
            if (_monitorEnabled && _monitorAudio) {
                try {
                    _monitorAudio.currentTime = 0;
                } catch (_) {}
            }
            try {
                await fetchAPI('/admin/api/player/seek', 'POST', { time: 0 });
            } catch (err) {
                console.error('Restart track error', err);
                showToast(err.message, 'error');
            }
        }
    });

    document.getElementById('player-next-btn').addEventListener('click', async () => {
        if (!currentQueue.length) return;
        try {
            await fetchAPI('/admin/api/player/advance', 'POST');
            fetchQueue();
        } catch (err) {
            console.error('Advance error', err);
            showToast(err.message, 'error');
        }
    });

    document.getElementById('player-pause-btn').addEventListener('click', async () => {
        try {
            const res = await fetchAPI('/admin/api/player/pause', 'POST');
            _isPausedState = res.is_paused;
            const pauseIcon = document.getElementById('pause-icon');
            const playIcon = document.getElementById('play-icon');
            if (_isPausedState) {
                pauseIcon.style.display = 'none';
                playIcon.style.display = '';
                if (_monitorAudio) _monitorAudio.pause();
            } else {
                pauseIcon.style.display = '';
                playIcon.style.display = 'none';
                if (_monitorEnabled && _monitorAudio && _monitorAudio.paused) {
                    _monitorAudio.play().catch(e => console.log(e));
                }
            }
        } catch (err) {
            console.error(err);
            showToast(err.message, 'error');
        }
    });

    // Volume bar
    const volumeBar = document.querySelector('.sc-volume-bar');
    const volumeFill = document.querySelector('.sc-volume-fill');

    function updateVolumeUI(e) {
        const rect = volumeBar.getBoundingClientRect();
        let p = (e.clientX - rect.left) / rect.width;
        p = Math.max(0, Math.min(1, p));
        volumeFill.style.width = `${p * 100}%`;
        return p;
    }

    if (volumeBar) {
        volumeBar.addEventListener('mousedown', (e) => {
            isDraggingVolume = true;
            updateVolumeUI(e);
        });
    }

    window.addEventListener('mousemove', (e) => {
        if (isDraggingVolume) {
            updateVolumeUI(e);
        }
    });

    window.addEventListener('mouseup', async (e) => {
        if (isDraggingVolume) {
            isDraggingVolume = false;
            const p = updateVolumeUI(e);
            try {
                await fetchAPI('/admin/api/player/volume', 'POST', { volume: p });
            } catch (err) {
                console.error('Volume error', err);
                showToast(err.message, 'error');
            }
        }
    });

    // Progress bar
    const progressBar = document.querySelector('.sc-progress-bar');

    function updateProgressUI(e) {
        if (!_playerDuration) return 0;
        const rect = progressBar.getBoundingClientRect();
        let p = (e.clientX - rect.left) / rect.width;
        p = Math.max(0, Math.min(1, p));

        document.getElementById('player-progress-fill').style.width = `${p * 100}%`;
        _playerElapsedSeconds = Math.floor(p * _playerDuration);
        document.getElementById('player-elapsed').textContent = formatTime(_playerElapsedSeconds);
        return p;
    }

    if (progressBar) {
        progressBar.addEventListener('mousedown', (e) => {
            isDraggingProgress = true;
            progressBar.classList.add('dragging');
            updateProgressUI(e);
        });
    }

    window.addEventListener('mousemove', (e) => {
        if (isDraggingProgress) {
            updateProgressUI(e);
        }
    });

    window.addEventListener('mouseup', async (e) => {
        if (isDraggingProgress) {
            isDraggingProgress = false;
            progressBar.classList.remove('dragging');
            if (!_playerDuration) return;
            const p = updateProgressUI(e);
            const targetTime = p * _playerDuration;
            if (_monitorEnabled && _monitorAudio) {
                _monitorAudio.currentTime = targetTime;
            }
            try {
                await fetchAPI('/admin/api/player/seek', 'POST', { time: targetTime });
            } catch (err) {
                console.error('Seek error', err);
                showToast(err.message, 'error');
            }
        }
    });

    // Live updates via Server-Sent Events with a slow disconnected fallback
    let eventSource = null;
    if (typeof EventSource !== 'undefined') {
        eventSource = new EventSource('/api/events');
        eventSource.addEventListener('queue_updated', () => {
            fetchQueue();
        });
        eventSource.addEventListener('player_updated', () => {
            fetchPlayerStatus();
        });
        eventSource.addEventListener('routes_updated', () => {
            const activePane = document.querySelector('.tab-pane.active');
            if (activePane && activePane.id === 'tab-channels' && !isDraggingRouteGain) {
                fetchChannels();
            }
        });
    }

    // ---- Command Palette (Ctrl+K) & Admin Keyboard Shortcuts ----
    const cmdBackdrop = document.getElementById('cmd-palette-backdrop');
    const cmdInput = document.getElementById('cmd-palette-input');
    const cmdList = document.getElementById('cmd-palette-list');
    const btnCmdOpen = document.getElementById('btn-cmd-palette');
    const btnCmdClose = document.getElementById('btn-cmd-close');
    let cmdFiltered = [];
    let cmdSelectedIdx = 0;

    function switchTabById(tabId) {
        const btn = document.querySelector(`.tab-btn[data-tab="${tabId}"]`);
        switchAdminTab(btn, tabId);
    }

    const CMD_ITEMS = [
        { label: 'Music Queue & Broadcast DSP', keywords: 'queue eq limiter vu silence requests', tag: 'Tab', run: () => switchTabById('queue') },
        { label: 'Media Library & Playlists', keywords: 'library tracks import cache mp3', tag: 'Tab', run: () => switchTabById('library') },
        { label: 'Soundboard Clips', keywords: 'soundboard sfx jingles pads', tag: 'Tab', run: () => switchTabById('soundboard') },
        { label: 'Automation, Schedules & Play History', keywords: 'automation auto dj schedules jingles recap history export', tag: 'Tab', run: () => switchTabById('automation') },
        { label: 'Audio Channels (VBAN) & Icecast2 Relay', keywords: 'vban channels routes icecast shoutcast relay stream', tag: 'Tab', run: () => switchTabById('channels') },
        { label: 'Access Links, Venue Display & OBS Builder', keywords: 'links qr tv display obs branding venue ticker', tag: 'Tab', run: () => switchTabById('links') },
        { label: 'Invite Codes', keywords: 'invite codes guests', tag: 'Tab', run: () => switchTabById('invite') },
        { label: 'Users & Roles', keywords: 'users accounts roles password', tag: 'Tab', run: () => switchTabById('users') },
        { label: 'Bans & Moderation', keywords: 'bans block unblock ip', tag: 'Tab', run: () => switchTabById('bans') },
        { label: 'Audit Log', keywords: 'audit security logs', tag: 'Tab', run: () => switchTabById('audit') },
        { label: 'System, Webhooks, 2FA, API Keys & Backup', keywords: 'system webhooks discord telegram 2fa totp api keys backup restore ytdlp', tag: 'Tab', run: () => switchTabById('system') },
        { label: '⏯️ Pause / Resume Playback', keywords: 'pause play resume music deck', tag: 'Action', run: () => { const b = document.getElementById('player-pause-btn'); if (b) b.click(); } },
        { label: '⏭️ Skip / Advance Next Track', keywords: 'next skip advance track', tag: 'Action', run: () => { const b = document.getElementById('player-next-btn'); if (b) b.click(); } },
        { label: '🎙️ Open Broadcast DJ Console', keywords: 'dj mic live console', tag: 'Link', run: () => { window.location.href = '/dj'; } },
        { label: '📺 Open Venue TV Display', keywords: 'tv now playing display screen', tag: 'Link', run: () => { window.open('/now-playing', '_blank', 'noopener,noreferrer'); } },
        { label: '🎬 Open OBS Overlay', keywords: 'obs overlay stream', tag: 'Link', run: () => { window.open('/overlay/obs', '_blank', 'noopener,noreferrer'); } },
        { label: '🖨️ Open Printable QR Poster', keywords: 'qr poster print', tag: 'Link', run: () => { window.open('/admin/poster', '_blank', 'noopener,noreferrer'); } },
        { label: '🎨 Cycle Color Theme (Dark / Midnight / Neon / Light)', keywords: 'theme dark light midnight neon color', tag: 'UX', run: () => { if (window.KlangI18n && window.KlangI18n.cycleTheme) window.KlangI18n.cycleTheme(); } },
        { label: '✨ Toggle Reduced Motion Accessibility', keywords: 'motion accessibility animation', tag: 'UX', run: () => { const b = document.getElementById('btn-motion-toggle'); if (b) b.click(); } },
        { label: '🔔 Toggle Desktop Alerts', keywords: 'alerts notifications sound', tag: 'UX', run: () => { const b = document.getElementById('btn-desktop-alerts'); if (b) b.click(); } },
        { label: '🔄 Refresh Music Queue', keywords: 'refresh reload queue', tag: 'Action', run: () => fetchQueue() }
    ];

    function renderCmdPaletteList() {
        if (!cmdList) return;
        const q = (cmdInput ? cmdInput.value : '').trim().toLowerCase();
        cmdFiltered = !q
            ? CMD_ITEMS.slice()
            : CMD_ITEMS.filter(item =>
                item.label.toLowerCase().includes(q)
                || item.keywords.includes(q)
                || item.tag.toLowerCase().includes(q)
            );
        if (cmdSelectedIdx >= cmdFiltered.length) cmdSelectedIdx = 0;

        if (cmdFiltered.length === 0) {
            const empty = document.createElement('div');
            empty.style.padding = '16px';
            empty.style.textAlign = 'center';
            empty.style.color = 'var(--text-secondary)';
            empty.textContent = (window.KlangI18n && window.KlangI18n.t('cmd_empty', 'No matching tabs or actions.'))
                || 'No matching tabs or actions.';
            cmdList.replaceChildren(empty);
            return;
        }

        const frag = document.createDocumentFragment();
        cmdFiltered.forEach((item, idx) => {
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.className = `cmd-palette-item${idx === cmdSelectedIdx ? ' active' : ''}`;
            btn.dataset.cmdIdx = String(idx);

            const labelSpan = document.createElement('span');
            labelSpan.textContent = item.label;
            const tagSpan = document.createElement('span');
            tagSpan.className = 'cmd-palette-tag';
            tagSpan.textContent = item.tag;

            btn.append(labelSpan, tagSpan);
            frag.appendChild(btn);
        });
        cmdList.replaceChildren(frag);
    }

    function openCmdPalette() {
        if (!cmdBackdrop) return;
        cmdBackdrop.style.display = 'flex';
        if (cmdInput) {
            cmdInput.value = '';
            cmdSelectedIdx = 0;
            renderCmdPaletteList();
            setTimeout(() => cmdInput.focus(), 10);
        }
    }

    function closeCmdPalette() {
        if (cmdBackdrop) cmdBackdrop.style.display = 'none';
    }

    function executeCmdItem(idx) {
        const item = cmdFiltered[idx];
        closeCmdPalette();
        if (item && typeof item.run === 'function') {
            item.run();
        }
    }

    if (btnCmdOpen) btnCmdOpen.addEventListener('click', openCmdPalette);
    if (btnCmdClose) btnCmdClose.addEventListener('click', closeCmdPalette);
    if (cmdBackdrop) {
        cmdBackdrop.addEventListener('click', (e) => {
            if (e.target === cmdBackdrop) closeCmdPalette();
        });
    }
    if (cmdInput) {
        cmdInput.addEventListener('input', () => {
            cmdSelectedIdx = 0;
            renderCmdPaletteList();
        });
        cmdInput.addEventListener('keydown', (e) => {
            if (e.key === 'Escape') {
                e.preventDefault();
                closeCmdPalette();
            } else if (e.key === 'ArrowDown') {
                e.preventDefault();
                if (cmdFiltered.length > 0) {
                    cmdSelectedIdx = (cmdSelectedIdx + 1) % cmdFiltered.length;
                    renderCmdPaletteList();
                }
            } else if (e.key === 'ArrowUp') {
                e.preventDefault();
                if (cmdFiltered.length > 0) {
                    cmdSelectedIdx = (cmdSelectedIdx - 1 + cmdFiltered.length) % cmdFiltered.length;
                    renderCmdPaletteList();
                }
            } else if (e.key === 'Enter') {
                e.preventDefault();
                if (cmdFiltered.length > 0) executeCmdItem(cmdSelectedIdx);
            }
        });
    }
    if (cmdList) {
        cmdList.addEventListener('click', (e) => {
            const btn = e.target.closest('[data-cmd-idx]');
            if (!btn) return;
            executeCmdItem(parseInt(btn.dataset.cmdIdx, 10));
        });
    }

    document.addEventListener('keydown', (e) => {
        if ((e.ctrlKey || e.metaKey) && (e.key || '').toLowerCase() === 'k') {
            e.preventDefault();
            if (cmdBackdrop && cmdBackdrop.style.display !== 'none') closeCmdPalette();
            else openCmdPalette();
            return;
        }
        if (cmdBackdrop && cmdBackdrop.style.display !== 'none') {
            if (e.key === 'Escape') closeCmdPalette();
            return;
        }
        const tag = (e.target && e.target.tagName || '').toUpperCase();
        if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target && e.target.isContentEditable)) {
            return;
        }
        if (e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey) {
            const k = (e.key || '').toLowerCase();
            if (k === 'p') {
                e.preventDefault();
                const b = document.getElementById('player-pause-btn');
                if (b) b.click();
            } else if (k === 'n') {
                e.preventDefault();
                const b = document.getElementById('player-next-btn');
                if (b) b.click();
            }
        }
    });

    // Init
    fetchQueue();
    fetchAudioSettings();
    fetchPlaylists().then(fetchStationRules);
    setInterval(pollAudioMeters, 250);
    setInterval(() => {
        if (document.visibilityState !== 'visible') return;
        const activePane = document.querySelector('.tab-pane.active');
        if (activePane && activePane.id === 'tab-channels' && !isDraggingRouteGain) {
            fetchChannels();
        }
    }, 8000);
    setInterval(() => {
        if (document.visibilityState !== 'visible') return;
        const activePane = document.querySelector('.tab-pane.active');
        if (activePane && activePane.id === 'tab-channels') {
            pollIcecastStatus();
        }
    }, 12000);
    setInterval(() => {
        if (!eventSource || eventSource.readyState !== EventSource.OPEN) {
            const activePane = document.querySelector('.tab-pane.active');
            if (activePane && activePane.id === 'tab-queue') {
                fetchQueue();
            }
        }
    }, 30000);
})();
