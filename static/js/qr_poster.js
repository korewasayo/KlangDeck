(function () {
    'use strict';

    const titleInput = document.getElementById('poster-title-input');
    const subtitleInput = document.getElementById('poster-subtitle-input');
    const titlePreview = document.getElementById('poster-title-preview');
    const subtitlePreview = document.getElementById('poster-subtitle-preview');
    const printBtn = document.getElementById('btn-print-poster');
    const copyBtn = document.getElementById('btn-copy-poster-url');
    const posterThemeBtn = document.getElementById('btn-poster-theme');
    const posterSheet = document.getElementById('poster-sheet');

    if (posterThemeBtn && posterSheet) {
        posterThemeBtn.addEventListener('click', () => {
            const isDark = posterSheet.classList.toggle('poster-dark');
            posterThemeBtn.textContent = isDark ? '☀️ Light Poster' : '🌙 Dark Poster';
        });
    }

    if (titleInput && titlePreview) {
        titleInput.addEventListener('input', () => {
            titlePreview.textContent = titleInput.value.trim() || 'Scan to Request Music';
        });
    }

    if (subtitleInput && subtitlePreview) {
        subtitleInput.addEventListener('input', () => {
            subtitlePreview.textContent = subtitleInput.value.trim() || 'Scan with your camera to request and vote!';
        });
    }

    if (printBtn) {
        printBtn.addEventListener('click', () => {
            window.print();
        });
    }

    if (copyBtn) {
        copyBtn.addEventListener('click', async () => {
            const url = copyBtn.dataset.url || '';
            if (!url) return;
            try {
                await navigator.clipboard.writeText(url);
                copyBtn.textContent = '✅ Copied';
                setTimeout(() => {
                    copyBtn.textContent = '📋 Copy Link';
                }, 2000);
            } catch (_) {
                copyBtn.textContent = 'Copy Failed';
            }
        });
    }
})();
