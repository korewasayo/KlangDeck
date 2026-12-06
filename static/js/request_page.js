(function () {
    'use strict';

    // Tab Switching
    function switchTab(btn, tabId) {
        document.querySelectorAll('.tab-btn').forEach(b => b.classList.remove('active'));
        document.querySelectorAll('.tab-pane').forEach(pane => pane.classList.remove('active'));

        if (btn) {
            btn.classList.add('active');
        }
        const target = document.getElementById(`tab-${tabId}`);
        if (target) {
            target.classList.add('active');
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
        const prefix = type === 'success' ? '✅ ' : '❌ ';
        toast.textContent = prefix + String(message ?? '');
        container.appendChild(toast);

        setTimeout(() => {
            if (toast.parentNode) {
                toast.parentNode.removeChild(toast);
            }
        }, 5000);
    }

    // Text Request Submission
    const textForm = document.getElementById('text-request-form');
    if (textForm) {
        textForm.addEventListener('submit', async (e) => {
            e.preventDefault();
            const title = document.getElementById('title').value;
            const artist = document.getElementById('artist').value;
            const btn = textForm.querySelector('button[type="submit"]');

            try {
                btn.disabled = true;
                btn.textContent = 'Submitting...';

                const formData = new FormData();
                formData.append('title', title);
                formData.append('artist', artist);
                formData.append('type', 'text');

                const response = await fetch('/api/requests/submit', {
                    method: 'POST',
                    body: formData
                });

                if (response.ok) {
                    showToast('Request submitted successfully!');
                    textForm.reset();
                    fetchQueue();
                } else {
                    const data = await response.json().catch(() => ({}));
                    showToast(data.detail || 'Failed to submit request', 'error');
                }
            } catch (err) {
                showToast('Network error occurred', 'error');
            } finally {
                btn.disabled = false;
                btn.textContent = 'Submit Request';
            }
        });
    }

    // File Upload Logic
    let selectedFile = null;
    const dropZone = document.getElementById('drop-zone');
    const fileInput = document.getElementById('file_input');
    const uploadBtn = document.getElementById('upload-btn');
    const fileNameDisplay = document.getElementById('file-name-display');

    function handleFileSelect(files) {
        if (files && files.length > 0) {
            selectedFile = files[0];
            if (selectedFile.size > 50 * 1024 * 1024) {
                showToast('File is larger than 50MB limit', 'error');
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

            try {
                uploadBtn.disabled = true;
                uploadBtn.textContent = 'Uploading...';

                const formData = new FormData();
                formData.append('title', title);
                formData.append('artist', artist);
                formData.append('file', selectedFile);
                formData.append('type', 'upload');

                const response = await fetch('/api/requests/upload', {
                    method: 'POST',
                    body: formData
                });

                if (response.ok) {
                    showToast('File uploaded and requested successfully!');
                    uploadForm.reset();
                    if (fileNameDisplay) fileNameDisplay.textContent = '';
                    selectedFile = null;
                    fetchQueue();
                } else {
                    const data = await response.json().catch(() => ({}));
                    showToast(data.detail || 'Failed to upload file', 'error');
                }
            } catch (err) {
                showToast('Network error occurred during upload', 'error');
            } finally {
                uploadBtn.textContent = 'Upload & Request';
                uploadBtn.disabled = selectedFile == null;
            }
        });
    }

    // Queue Fetching (XSS-safe DOM rendering)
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

    async function fetchQueue() {
        try {
            const response = await fetch('/api/requests/queue');
            if (!response.ok) return;

            const queue = await response.json();
            const queueList = document.getElementById('queue-list');
            if (!queueList) return;

            if (!queue || queue.length === 0) {
                const empty = document.createElement('p');
                empty.style.color = 'var(--text-secondary)';
                empty.style.textAlign = 'center';
                empty.style.padding = '20px';
                empty.textContent = 'The queue is currently empty.';
                queueList.replaceChildren(empty);
                return;
            }

            const fragment = document.createDocumentFragment();
            queue.forEach((item, index) => {
                const status = String(item.status || '');
                const row = document.createElement('div');
                row.className = 'queue-item';

                const num = document.createElement('div');
                num.className = 'queue-number';
                num.textContent = String(index + 1);

                const details = document.createElement('div');
                details.className = 'queue-details';

                const titleEl = document.createElement('div');
                titleEl.className = 'queue-title';
                titleEl.style.color = status.toLowerCase() === 'playing'
                    ? 'var(--accent-green)'
                    : 'inherit';
                titleEl.textContent = item.title || 'Unknown Title';

                const artistEl = document.createElement('div');
                artistEl.className = 'queue-artist';
                artistEl.textContent = item.artist || 'Unknown Artist';

                details.appendChild(titleEl);
                details.appendChild(artistEl);

                const meta = document.createElement('div');
                meta.className = 'queue-meta';
                meta.style.display = 'flex';
                meta.style.gap = '8px';
                meta.style.alignItems = 'center';

                if (item.is_looping) {
                    const loopSpan = document.createElement('span');
                    loopSpan.title = 'This track will repeat';
                    loopSpan.style.fontSize = '1.1rem';
                    loopSpan.style.color = 'var(--accent-blue)';
                    loopSpan.textContent = '🔁';
                    meta.appendChild(loopSpan);
                }

                const badge = document.createElement('span');
                badge.className = `badge ${getBadgeClass(status)}`;
                badge.textContent = status;
                meta.appendChild(badge);

                row.appendChild(num);
                row.appendChild(details);
                row.appendChild(meta);
                fragment.appendChild(row);
            });

            queueList.replaceChildren(fragment);
        } catch (err) {
            console.error('Failed to fetch queue', err);
        }
    }

    fetchQueue();

    // Live updates via Server-Sent Events with a slow disconnected fallback
    let eventSource = null;
    if (typeof EventSource !== 'undefined') {
        eventSource = new EventSource('/api/events');
        eventSource.addEventListener('queue_updated', () => {
            fetchQueue();
        });
    }
    setInterval(() => {
        if (!eventSource || eventSource.readyState !== EventSource.OPEN) {
            fetchQueue();
        }
    }, 30000);
})();
