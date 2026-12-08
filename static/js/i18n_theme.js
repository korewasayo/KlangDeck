(function () {
    'use strict';

    const TRANSLATIONS = {
        en: {
            subtitle: 'Music Requests',
            admin_page: 'Admin Page',
            logout: 'Logout',
            login: 'Login',
            now_playing: 'Now Playing',
            paused: 'Paused',
            live_stream: 'LIVE STREAM',
            eyebrow: 'Request Library',
            hero_heading: 'Pick a track for the room',
            tab_request: 'Search & Request',
            tab_catalog: 'Browse Catalog',
            tab_upload: 'Upload Audio',
            tab_mine: 'My Requests',
            tab_favorites: 'Favorites',
            catalog_search_placeholder: 'Filter venue library by title or artist...',
            label_catalog_dedication: 'Optional dedication attached to catalog requests...',
            catalog_all_playlists: 'All Tracks',
            loading_catalog: 'Loading venue catalog...',
            catalog_empty: 'No matching tracks in the venue catalog.',
            catalog_disabled: 'Venue catalog browsing is currently disabled.',
            catalog_in_queue: 'In Queue',
            favorites_heading: 'Saved Favorites',
            loading_favorites: 'Loading your favorites...',
            favorites_empty: 'Tap ♡ on any song to save it to your favorites.',
            toast_fav_added: 'Saved to Favorites!',
            toast_fav_removed: 'Removed from Favorites.',
            btn_remove: 'Remove',
            label_song_query: 'Song Title, Search Query, or Link',
            placeholder_song_query: 'e.g. Darude Sandstorm, or YouTube/Spotify/SoundCloud URL',
            btn_search: '🔍 Search',
            searching: 'Searching...',
            label_artist: 'Artist (Optional)',
            placeholder_artist: 'Artist name',
            label_dedication: 'Dedication / Shout-out (Optional)',
            placeholder_dedication: 'e.g. Happy Birthday Alex!',
            btn_submit: 'Submit Request',
            submitting: 'Submitting...',
            label_track_title: 'Song Title',
            placeholder_track_title: 'Track title',
            drop_hint_main: 'Drag & Drop an audio file here or click to browse',
            drop_hint_size: 'MP3, FLAC, WAV, OGG, Opus, M4A, AAC (Max 50MB)',
            btn_upload: 'Upload & Request',
            uploading: 'Uploading...',
            my_requests_heading: 'My Requests',
            btn_refresh: 'Refresh',
            loading_mine: 'Loading your requests...',
            current_queue: 'Current Queue',
            live_badge: 'Live',
            loading_queue: 'Loading queue...',
            queue_empty: 'The queue is currently empty.',
            mine_empty: 'You have not submitted any requests yet.',
            search_empty: 'No matching tracks found.',
            search_too_short: 'Enter at least 2 characters to search.',
            search_failed: 'Search failed',
            btn_select: 'Select',
            btn_quick_request: 'Request',
            btn_cancel: 'Cancel',
            badge_yours: 'Yours',
            eta_up_next: 'Up next',
            your_song_next: 'Your song is up next!',
            reject_reason_label: 'Reason',
            toast_submitted: 'Request submitted successfully!',
            toast_submit_failed: 'Failed to submit request',
            toast_uploaded: 'File uploaded and requested successfully!',
            toast_upload_failed: 'Failed to upload file',
            toast_cancelled: 'Request cancelled.',
            file_too_large: 'File is larger than 50MB limit',
            network_error: 'Network error occurred',
            skip_to_main: 'Skip to main content',
            dj_console_subtitle: 'Broadcast DJ Console',
            dj_deck_heading: '💿 On-Air Deck',
            dj_remaining: 'Remaining',
            dj_up_next: 'Up Next',
            dj_mic_controls: '🎙️ Live Mic & Voice Chain',
            dj_input_device: 'Input Microphone',
            dj_soundboard_heading: '🔊 Soundboard',
            dj_soundboard_hint: 'Click a pad or press keys 1–9 to fire clips live over the broadcast.',
            dj_notes_heading: '📝 On-Air Cue Notes',
            dj_compact_btn: '📐 Compact',
            dj_program_cue: '🎧 Program Cue',
            dj_pending_tab: 'Pending',
            dj_voice_eq_label: 'Voice EQ Preset',
            dj_noise_gate: 'Noise Gate',
            dj_sfx_vol: 'SFX Vol',
            dj_tv_announce_heading: '📺 Live TV Banner',
            dj_tv_announce_placeholder: 'Push live announcement to venue TV ticker...',
            dj_push_btn: 'Push',
            dj_clear_btn: 'Clear',
            dj_custom_hotkeys: 'Custom Hotkeys',
            login_subtitle: 'Enter your access token or invite code to request music',
            login_token_label: 'Access Token or Invite Code',
            login_token_placeholder: 'e.g. ABC-123 or ACCESS-42',
            login_enter_btn: 'Enter',
            login_admin_link: 'Admin or DJ? Sign in here',
            admin_login_title: 'Admin & DJ Control',
            admin_login_subtitle: 'Sign in to manage requests, DJ console, and broadcast settings',
            admin_login_user: 'Username',
            admin_login_pass: 'Password',
            admin_login_btn: 'Sign In',
            admin_login_back: 'Back to guest access',
            cmd_placeholder: 'Jump to tab or run action (e.g. Queue, Icecast, Pause, DJ)...',
            cmd_empty: 'No matching tabs or actions.'
        },
        de: {
            subtitle: 'Musikwünsche',
            admin_page: 'Admin-Bereich',
            logout: 'Abmelden',
            login: 'Anmelden',
            now_playing: 'Läuft gerade',
            paused: 'Pausiert',
            live_stream: 'LIVESTREAM',
            eyebrow: 'Wunschbox',
            hero_heading: 'Wünsch dir einen Song für den Raum',
            tab_request: 'Suchen & Wünschen',
            tab_catalog: 'Katalog durchsuchen',
            tab_upload: 'Audio hochladen',
            tab_mine: 'Meine Wünsche',
            tab_favorites: 'Favoriten',
            catalog_search_placeholder: 'Bibliothek nach Titel oder Interpret filtern...',
            label_catalog_dedication: 'Optionale Widmung für Katalog-Wünsche...',
            catalog_all_playlists: 'Alle Titel',
            loading_catalog: 'Lade Katalog...',
            catalog_empty: 'Keine passenden Titel im Katalog gefunden.',
            catalog_disabled: 'Der Katalog ist derzeit deaktiviert.',
            catalog_in_queue: 'In Warteschlange',
            favorites_heading: 'Gespeicherte Favoriten',
            loading_favorites: 'Lade deine Favoriten...',
            favorites_empty: 'Tippe bei einem Song auf ♡, um ihn zu speichern.',
            toast_fav_added: 'Zu Favoriten hinzugefügt!',
            toast_fav_removed: 'Aus Favoriten entfernt.',
            btn_remove: 'Entfernen',
            label_song_query: 'Songtitel, Suchbegriff oder Link',
            placeholder_song_query: 'z. B. Darude Sandstorm oder YouTube-/Spotify-/SoundCloud-Link',
            btn_search: '🔍 Suchen',
            searching: 'Suche...',
            label_artist: 'Interpret (Optional)',
            placeholder_artist: 'Künstlername',
            label_dedication: 'Widmung / Gruß (Optional)',
            placeholder_dedication: 'z. B. Alles Gute zum Geburtstag Alex!',
            btn_submit: 'Wunsch absenden',
            submitting: 'Wird gesendet...',
            label_track_title: 'Songtitel',
            placeholder_track_title: 'Titel des Songs',
            drop_hint_main: 'Audiodatei hierher ziehen oder zum Auswählen klicken',
            drop_hint_size: 'MP3, FLAC, WAV, OGG, Opus, M4A, AAC (Max. 50 MB)',
            btn_upload: 'Hochladen & Wünschen',
            uploading: 'Lädt hoch...',
            my_requests_heading: 'Meine Wünsche',
            btn_refresh: 'Aktualisieren',
            loading_mine: 'Lade deine Wünsche...',
            current_queue: 'Aktuelle Warteschlange',
            live_badge: 'Live',
            loading_queue: 'Lade Warteschlange...',
            queue_empty: 'Die Warteschlange ist aktuell leer.',
            mine_empty: 'Du hast noch keine Songs gewünscht.',
            search_empty: 'Keine passenden Titel gefunden.',
            search_too_short: 'Bitte mindestens 2 Zeichen für die Suche eingeben.',
            search_failed: 'Suche fehlgeschlagen',
            btn_select: 'Auswählen',
            btn_quick_request: 'Wünschen',
            btn_cancel: 'Abbrechen',
            badge_yours: 'Deins',
            eta_up_next: 'Als Nächstes',
            your_song_next: 'Dein Song kommt als Nächstes!',
            reject_reason_label: 'Grund',
            toast_submitted: 'Musikwunsch erfolgreich gesendet!',
            toast_submit_failed: 'Musikwunsch konnte nicht gesendet werden',
            toast_uploaded: 'Datei hochgeladen und gewünscht!',
            toast_upload_failed: 'Upload fehlgeschlagen',
            toast_cancelled: 'Wunsch abgebrochen.',
            file_too_large: 'Datei überschreitet das 50-MB-Limit',
            network_error: 'Netzwerkfehler aufgetreten',
            skip_to_main: 'Zum Hauptinhalt springen',
            dj_console_subtitle: 'Live-DJ-Konsole',
            dj_deck_heading: '💿 On-Air-Deck',
            dj_remaining: 'Restzeit',
            dj_up_next: 'Als Nächstes',
            dj_mic_controls: '🎙️ Live-Mikrofon & Sprachkette',
            dj_input_device: 'Eingangsmikrofon',
            dj_soundboard_heading: '🔊 Soundboard',
            dj_soundboard_hint: 'Pad anklicken oder Tasten 1–9 drücken, um Clips live abzuspielen.',
            dj_notes_heading: '📝 Moderationsnotizen',
            dj_compact_btn: '📐 Kompakt',
            dj_program_cue: '🎧 Programm-Cue',
            dj_pending_tab: 'Ausstehend',
            dj_voice_eq_label: 'Stimm-EQ-Preset',
            dj_noise_gate: 'Noise Gate',
            dj_sfx_vol: 'SFX-Pegel',
            dj_tv_announce_heading: '📺 Live-TV-Banner',
            dj_tv_announce_placeholder: 'Live-Durchsage an den TV-Ticker senden...',
            dj_push_btn: 'Senden',
            dj_clear_btn: 'Leeren',
            dj_custom_hotkeys: 'Eigene Hotkeys',
            login_subtitle: 'Zugangstoken oder Einladungscode eingeben, um Songs zu wünschen',
            login_token_label: 'Zugangstoken oder Einladungscode',
            login_token_placeholder: 'z. B. ABC-123 oder ACCESS-42',
            login_enter_btn: 'Betreten',
            login_admin_link: 'Admin oder DJ? Hier anmelden',
            admin_login_title: 'Admin & DJ Login',
            admin_login_subtitle: 'Anmelden zur Verwaltung von Wünschen, DJ-Konsole & Broadcast',
            admin_login_user: 'Benutzername',
            admin_login_pass: 'Passwort',
            admin_login_btn: 'Anmelden',
            admin_login_back: 'Zurück zum Gästezugang',
            cmd_placeholder: 'Zu Tab springen oder Aktion ausführen (z. B. Queue, Icecast, Pause)...',
            cmd_empty: 'Keine passenden Tabs oder Aktionen.'
        }
    };

    const LANG_KEY = 'klangdeck_lang';
    const THEME_KEY = 'klangdeck_theme';
    const MOTION_KEY = 'klangdeck_motion';
    const VALID_THEMES = ['dark', 'midnight', 'neon', 'light'];
    const THEME_META_COLOR = {
        dark: '#0a0a0d',
        midnight: '#000000',
        neon: '#090617',
        light: '#f5f7fb'
    };
    const THEME_NEXT_LABEL = {
        dark: '🌑 Midnight',
        midnight: '🟣 Neon',
        neon: '☀️ Light',
        light: '🌙 Dark'
    };

    function detectLang() {
        try {
            const saved = localStorage.getItem(LANG_KEY);
            if (saved === 'de' || saved === 'en') return saved;
        } catch (_) {}
        const nav = (navigator.language || 'en').toLowerCase();
        return nav.startsWith('de') ? 'de' : 'en';
    }

    function detectTheme() {
        try {
            const saved = localStorage.getItem(THEME_KEY);
            if (VALID_THEMES.includes(saved)) return saved;
        } catch (_) {}
        if (window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches) {
            return 'light';
        }
        return 'dark';
    }

    function detectMotion() {
        try {
            const saved = localStorage.getItem(MOTION_KEY);
            if (saved === 'reduced' || saved === 'full') return saved;
        } catch (_) {}
        if (window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
            return 'reduced';
        }
        return 'full';
    }

    let currentLang = detectLang();
    let currentTheme = detectTheme();
    let currentMotion = detectMotion();
    let stationAccentHex = null;

    function translate(key, fallback) {
        const dict = TRANSLATIONS[currentLang] || TRANSLATIONS.en;
        return dict[key] || TRANSLATIONS.en[key] || fallback || key;
    }

    function applyLanguage(lang) {
        currentLang = lang === 'de' ? 'de' : 'en';
        document.documentElement.lang = currentLang;
        try {
            localStorage.setItem(LANG_KEY, currentLang);
        } catch (_) {}

        document.querySelectorAll('[data-i18n]').forEach(el => {
            const key = el.dataset.i18n;
            if (key) {
                el.textContent = translate(key, el.textContent);
            }
        });
        document.querySelectorAll('[data-i18n-placeholder]').forEach(el => {
            const key = el.dataset.i18nPlaceholder;
            if (key) {
                el.placeholder = translate(key, el.placeholder);
            }
        });

        const langBtn = document.getElementById('btn-lang-toggle');
        if (langBtn) {
            langBtn.textContent = currentLang === 'de' ? 'DE / EN' : 'EN / DE';
            langBtn.setAttribute(
                'aria-label',
                currentLang === 'de' ? 'Switch language to English' : 'Sprache auf Deutsch wechseln'
            );
        }
    }

    function applyTheme(theme) {
        currentTheme = VALID_THEMES.includes(theme) ? theme : 'dark';
        document.documentElement.setAttribute('data-theme', currentTheme);
        try {
            localStorage.setItem(THEME_KEY, currentTheme);
        } catch (_) {}

        const metaTheme = document.querySelector('meta[name="theme-color"]');
        if (metaTheme) {
            metaTheme.setAttribute('content', THEME_META_COLOR[currentTheme] || '#0a0a0d');
        }

        const themeBtn = document.getElementById('btn-theme-toggle');
        if (themeBtn) {
            themeBtn.textContent = THEME_NEXT_LABEL[currentTheme] || '☀️ Light';
            themeBtn.setAttribute('aria-label', `Current theme: ${currentTheme}. Click to cycle theme.`);
        }

        const themeSelect = document.getElementById('theme-preset-select');
        if (themeSelect && themeSelect.value !== currentTheme) {
            themeSelect.value = currentTheme;
        }

        if (currentTheme === 'light') {
            document.documentElement.style.removeProperty('--accent-green');
        } else if (stationAccentHex) {
            document.documentElement.style.setProperty('--accent-green', stationAccentHex);
        }
    }

    function applyMotion(motion) {
        currentMotion = motion === 'reduced' ? 'reduced' : 'full';
        document.documentElement.setAttribute('data-motion', currentMotion);
        try {
            localStorage.setItem(MOTION_KEY, currentMotion);
        } catch (_) {}

        const motionBtn = document.getElementById('btn-motion-toggle');
        if (motionBtn) {
            const reduced = currentMotion === 'reduced';
            motionBtn.textContent = reduced ? '✨ Motion: Low' : '✨ Motion: Full';
            motionBtn.setAttribute('aria-pressed', reduced ? 'true' : 'false');
        }
    }

    async function loadStationPublicBranding() {
        try {
            const res = await fetch('/api/public/theme');
            if (!res.ok) return;
            const data = await res.json();
            if (data && typeof data.venue_name === 'string' && data.venue_name.trim()) {
                const name = data.venue_name.trim();
                document.querySelectorAll('[data-venue-brand]').forEach(el => {
                    el.textContent = name;
                });
            }
            if (data && typeof data.accent_color === 'string' && /^#[0-9a-fA-F]{6}$/.test(data.accent_color)) {
                stationAccentHex = data.accent_color.toLowerCase();
                document.documentElement.style.setProperty('--brand-accent', stationAccentHex);
                if (currentTheme !== 'light') {
                    document.documentElement.style.setProperty('--accent-green', stationAccentHex);
                }
            }
        } catch (_) {}
    }

    window.KlangI18n = {
        t: translate,
        getLang: () => currentLang,
        setLang: applyLanguage,
        getTheme: () => currentTheme,
        setTheme: applyTheme,
        cycleTheme: () => {
            const idx = VALID_THEMES.indexOf(currentTheme);
            applyTheme(VALID_THEMES[(idx + 1) % VALID_THEMES.length]);
        },
        getMotion: () => currentMotion,
        setMotion: applyMotion
    };

    applyTheme(currentTheme);
    applyMotion(currentMotion);
    applyLanguage(currentLang);
    loadStationPublicBranding();

    const langBtn = document.getElementById('btn-lang-toggle');
    if (langBtn) {
        langBtn.addEventListener('click', () => {
            applyLanguage(currentLang === 'de' ? 'en' : 'de');
        });
    }

    const themeBtn = document.getElementById('btn-theme-toggle');
    if (themeBtn) {
        themeBtn.addEventListener('click', () => {
            window.KlangI18n.cycleTheme();
        });
    }

    const themeSelect = document.getElementById('theme-preset-select');
    if (themeSelect) {
        themeSelect.addEventListener('change', () => {
            applyTheme(themeSelect.value);
        });
    }

    const motionBtn = document.getElementById('btn-motion-toggle');
    if (motionBtn) {
        motionBtn.addEventListener('click', () => {
            applyMotion(currentMotion === 'reduced' ? 'full' : 'reduced');
        });
    }
})();
