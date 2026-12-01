(() => {
    if (location.origin !== 'https://www.youtube.com' || location.pathname !== '/watch') return;

    const originalVideo = new URLSearchParams(location.search).get('v');
    const post = data => window.webkit.messageHandlers.yutube.postMessage(JSON.stringify(data));
    let currentPlayer, currentParent, currentBar, lastRect, lastState, lastShown, lastTick = 0;
    let ready = false, routeReported = false;
    let layoutFrame = 0;
    const sizeObserver = new ResizeObserver(updateLayout);
    const barObserver = new MutationObserver(scheduleLayout);
    let fullscreen = false;
    let playerSize, viewportSize;

    function setPlayerFullscreen(player) {
        // Keep YouTube's own fullscreen controls and let GTK resize the only
        // viewport. DOM fullscreen can keep a second, watch-sized surface.
        try { player?.setFauxFullscreen?.(fullscreen); } catch (_) {}
    }

    window.__yutubeFullscreen = on => {
        fullscreen = on;
        setPlayerFullscreen(currentPlayer);
        scheduleLayout();
    };

    document.addEventListener('click', event => {
        if (!event.target.closest?.('#movie_player .ytp-fullscreen-button')) return;
        event.preventDefault();
        event.stopImmediatePropagation();
        post({ev:'watch-fullscreen'});
    }, true);
    document.addEventListener('dblclick', event => {
        if (!event.target.closest?.('#movie_player .html5-video-container')) return;
        event.preventDefault();
        event.stopImmediatePropagation();
        post({ev:'watch-fullscreen'});
    }, true);

    function scheduleLayout() {
        if (!layoutFrame) {
            layoutFrame = requestAnimationFrame(() => {
                layoutFrame = 0;
                updateLayout();
            });
        }
    }

    function playerVideo(player) {
        return player?.querySelector('video.html5-main-video') || player?.querySelector('video');
    }

    function updateLayout() {
        const player = currentPlayer;
        const video = playerVideo(player);
        if (!video || !player.isConnected) return;
        const bounds = player.getBoundingClientRect();
        const width = Math.round(bounds.width);
        const height = Math.round(bounds.height);
        const size = width + ',' + height;
        const bar = player.querySelector('.ytp-chrome-bottom');
        if (bar !== currentBar) {
            barObserver.disconnect();
            currentBar = bar;
            if (bar) barObserver.observe(bar, {attributes:true, attributeFilter:['style']});
        }
        const fits = () => {
            const barWidth = bar?.getBoundingClientRect().width || 0;
            return barWidth > 0 && barWidth >= width - 72 && barWidth <= width + 2;
        };
        if (width > 0 && height > 0 && size !== playerSize) {
            // CSS fills the WebView, but YouTube caches a separate control-bar size.
            playerSize = size;
            try { player.setSize?.(width, height); } catch (_) {}
        }
        const aligned = width > 0 && height > 0 && fits();
        const drawable = aligned && video.videoWidth > 0;
        // Suppress bootstrap controls only. YouTube controls visibility after
        // the first video layout, including throughout a fullscreen resize.
        if (drawable) player.setAttribute('data-yutube-ready', '');
        const rect = drawable
            ? [bounds.x, bounds.y, width, height].map(Math.round).join(',')
            : '0,0,0,0';
        if (rect !== lastRect) {
            post({ev:'vrect', r:rect, barWidth:bar?.getBoundingClientRect().width || 0});
            lastRect = rect;
        }
    }

    function fitPlayer(player) {
        if (currentPlayer === player && currentParent === player.parentElement) return;
        currentPlayer?.removeEventListener('loadedmetadata', scheduleLayout, true);
        currentPlayer = player;
        currentParent = player.parentElement;
        playerSize = undefined;
        sizeObserver.disconnect();
        sizeObserver.observe(player);
        player.addEventListener('loadedmetadata', scheduleLayout, true);
        if (fullscreen) setPlayerFullscreen(player);
        for (const wrapper of document.querySelectorAll('[data-yutube-player-path]')) {
            wrapper.removeAttribute('data-yutube-player-path');
        }
        for (let wrapper = player.parentElement; wrapper && wrapper !== document.documentElement; wrapper = wrapper.parentElement) {
            wrapper.setAttribute('data-yutube-player-path', '');
        }
        updateLayout();
    }

    function focusPlayer() {
        const active = document.activeElement;
        if (active === document.body || active === document.documentElement) {
            document.getElementById('movie_player')?.focus({preventScroll: true});
        }
    }
    window.addEventListener('focus', focusPlayer);
    document.addEventListener('fullscreenchange', scheduleLayout);
    window.addEventListener('resize', scheduleLayout);

    setInterval(() => {
        const nextVideo = new URLSearchParams(location.search).get('v');
        if (location.pathname !== '/watch' || nextVideo !== originalVideo) {
            if (!routeReported) post({ev: 'watch-route', id: nextVideo});
            routeReported = true;
            return;
        }

        const player = document.getElementById('movie_player');
        const video = playerVideo(player);
        if (!video) return;
        fitPlayer(player);

        const bar = player.querySelector('.ytp-chrome-bottom');
        const viewport = innerWidth + ',' + innerHeight;
        if (bar !== currentBar || lastRect === '0,0,0,0' || viewport !== viewportSize) {
            viewportSize = viewport;
            updateLayout();
        }
        if (!bar) return;
        if (!ready) {
            ready = true;
            post({ev: 'ready'});
            if (document.hasFocus()) focusPlayer();
        }

        const shown = !player.classList.contains('ytp-autohide');
        if (shown !== lastShown) {
            post({ev: 'osd', shown, bar: true});
            lastShown = shown;
        }
        const state = player.getPlayerState?.() ?? (video.ended ? 0 : video.paused ? 2 : 1);
        if (state !== lastState) {
            lastState = state;
            post({ev: 'state', state, t: video.currentTime});
        }

        const now = performance.now();
        if (now - lastTick >= 1000) {
            lastTick = now;
            post({
                ev: 'tick', state, t: video.currentTime, duration: video.duration,
                muted: video.muted, volume: video.volume * 100, rate: video.playbackRate,
                rates: player.getAvailablePlaybackRates?.(),
                cc: player.querySelector('.ytp-subtitles-button')?.getAttribute('aria-pressed') === 'true'
            });
        }
    }, 200);
})();
