// Media this browser can't play: a stand-in where the empty box would be (Curtis, 2026-11-28).
//
// It began with a post's video blank in Safari on an M1: every video a node keeps is AV1, and
// Safari plays AV1 only on Apple chips with an AV1 decoder (an A17 Pro or later, an M3 or later) -
// so on most Apple devices in use, including the iOS app, every video was an empty box, with no
// word of why. Two answers, one watcher for the whole page (posts are drawn as markup, so there is
// no one component to put this in - rights.js watches the same way):
//
//   - **A node's own video, in a browser that can't play AV1**: the page plays it itself, with
//     the decoder in js/av1play.js drawing frames to a canvas and Web Audio playing the sound.
//     Decided before anything loads, from what the browser says it can play.
//   - **Anything that fails to play** - a video or a sound, ours or a link's, for any reason: a
//     note saying this browser can't play it, and a link to download it. Decided by the element's
//     own `error`, so it covers what nobody predicted.
//
// The `<video>`/`<audio>` stays where the renderer put it (Preact owns it and may re-render it),
// hidden, with the stand-in beside it; a stand-in whose element leaves the page leaves with it.
//
// To try the page's player in a browser that doesn't need it: `localStorage.softVideo = 'on'`
// in the console, then reload.

import { h, render } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import htm from 'htm';

import { Av1Video, decodeSound, loadAv1play } from './av1play.js';
import { isNodeVideo, NODE_VIDEO_TYPE } from './pure/softvideo.js';
import { playLength } from './pure/mediakind.js';
import { Icons } from './icons.js';
import { uncarriedAnswer } from './rights.js';
import { apiBytes } from './net.js';
import { t } from './i18n.js';

const html = htm.bind(h);

/// Whether this browser plays a node's videos itself - or has been told to pretend it can't.
function playsNodeVideo() {
    try {
        if (localStorage.getItem('softVideo') === 'on') return false;
    } catch {
        /* no storage: ask the browser */
    }
    const probe = document.createElement('video');
    return typeof probe.canPlayType === 'function' && probe.canPlayType(NODE_VIDEO_TYPE) !== '';
}

/// The elements with a stand-in, each to its stand-in's container.
const standing = new Map();

/// Put `why` in place of `el`: 'play' for the page's own player, 'failed' for the note.
function standIn(el, why) {
    const before = standing.get(el);
    if (before) {
        // A player that failed becomes the note; anything else is already said.
        if (why !== 'failed' || before.why === 'failed') return;
        removeStandIn(el);
    }
    // A player let go of the element's source (below), so a note after one takes the player's.
    const src = before?.src || el.currentSrc || el.getAttribute('src') || '';
    const container = document.createElement('div');
    container.className = 'mediafallback';
    const entry = { container, src, why };
    standing.set(el, entry);
    el.classList.add('mediafallback-hidden');
    // A video the page will play itself needn't be fetched twice, nor fail: let go of its source.
    // Preact sets `src` again only if the post's markup changes it, which the watcher sees.
    if (why === 'play') {
        el.removeAttribute('src');
        el.load();
    }
    el.after(container);
    const props = {
        src,
        kind: el.tagName === 'AUDIO' ? 'audio' : 'video',
        label: el.getAttribute('aria-label') || '',
        className: el.className.replace('mediafallback-hidden', '').trim(),
        loop: el.loop || el.autoplay,
        onFail: () => standIn(el, 'failed'),
    };
    render(
        why === 'play' ? html`<${SoftVideo} ...${props} />` : html`<${Unplayable} ...${props} />`,
        container,
    );
}

function removeStandIn(el) {
    const entry = standing.get(el);
    if (!entry) return;
    standing.delete(el);
    render(null, entry.container);
    entry.container.remove();
    el.classList.remove('mediafallback-hidden');
}

/// Watch the page: a node's videos played by the page itself where the browser can't, and a note
/// for any video or sound that fails. Once, at startup (index.js).
export function watchUnplayable() {
    if (typeof document === 'undefined') return;
    const ownPlayer = !playsNodeVideo() && typeof WebAssembly === 'object';
    const consider = (el) => {
        if (el.tagName === 'VIDEO' && ownPlayer && isNodeVideo(el.getAttribute('src'))) {
            standIn(el, 'play');
        }
    };
    if (ownPlayer) document.querySelectorAll('video').forEach(consider);

    new MutationObserver((records) => {
        for (const record of records) {
            if (record.type === 'attributes') {
                // A re-rendered element with a new source is a new video.
                const el = record.target;
                if (!el.getAttribute('src')) continue;
                removeStandIn(el);
                consider(el);
                continue;
            }
            if (!ownPlayer) continue;
            for (const node of record.addedNodes) {
                if (node.nodeType !== 1) continue;
                if (node.tagName === 'VIDEO') consider(node);
                else node.querySelectorAll?.('video').forEach(consider);
            }
        }
        // A stand-in whose element is gone goes too.
        for (const el of [...standing.keys()]) if (!el.isConnected) removeStandIn(el);
    }).observe(document.documentElement, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ['src'],
    });

    document.addEventListener(
        'error',
        (e) => {
            const el = e.target;
            if (!el || (el.tagName !== 'VIDEO' && el.tagName !== 'AUDIO')) return;
            // A source let go of on purpose (above) isn't a failure; neither is no source at all.
            if (!el.getAttribute('src')) return;
            // A song this server won't carry has its own note (rights.js, whose listener runs
            // first and asks): only a song it would carry is called unplayable.
            const asked = el.tagName === 'AUDIO' && uncarriedAnswer(el);
            if (asked) asked.then((uncarried) => uncarried || standIn(el, 'failed'));
            else standIn(el, 'failed');
        },
        true,
    );
}

// ---- the note ----

/// "This browser can't play this", and the file to take elsewhere.
const Unplayable = ({
    src,
    kind,
    className,
}) => html`<div class=${`mediafallback-note ${className}`}>
    <${kind === 'audio' ? Icons.speakerOff : Icons.fileVideo} />
    <span>
        ${
            kind === 'audio'
                ? t('mediafallback.cant-play-sound', "this browser can't play this sound")
                : t('mediafallback.cant-play-video', "this browser can't play this video")
        }
    </span>
    ${
        src &&
        html`<a class="mediafallback-download" href=${src} download>
            <${Icons.download} /> ${t('mediafallback.download', 'download it')}
        </a>`
    }
</div>`;

// ---- the page's own player ----

/// A video's poster: the document's thumbnail, beside its body (`.../body/<name>` ->
/// `.../thumb`). Null where the address isn't a document's.
function posterOf(src) {
    const at = src.indexOf('/body');
    return at > 0 ? `${src.slice(0, at)}/thumb` : null;
}

/// A node's video, played by the page: frames to a canvas, sound through Web Audio. A video with
/// sound waits to be pressed play, as a `<video controls>` does; a silent loop (a gif that became
/// a video) plays itself while it's on screen, as the renderer's looping `<video>` does.
const SoftVideo = ({ src, label, className, loop, onFail }) => {
    const canvas = useRef(null);
    const screen = useRef(null);
    const seekbar = useRef(null);
    const clock = useRef(null);
    const engine = useRef(null);
    const sound = useRef(null); // the AudioContext, made at the first press
    const [state, setState] = useState('idle'); // idle, loading, playing, paused, ended
    const [hasPoster, setHasPoster] = useState(!loop && !!posterOf(src));

    const ensureEngine = async () => {
        if (engine.current) return engine.current;
        const made = await makeEngine(src, canvas.current, loop, {
            onEnd: () => setState('ended'),
            onTick: (ms, duration) => {
                if (seekbar.current) seekbar.current.value = String(ms);
                if (clock.current)
                    clock.current.textContent = `${playLength(ms)} / ${playLength(duration)}`;
            },
        });
        engine.current = made;
        if (seekbar.current) seekbar.current.max = String(made.durationMs);
        return made;
    };

    const play = async () => {
        // The sound's context, made inside the press: a phone allows sound only from one.
        if (!loop && !sound.current) sound.current = newAudioContext();
        if (!engine.current) setState('loading');
        try {
            const made = await ensureEngine();
            setHasPoster(false);
            await made.play(sound.current);
            setState('playing');
        } catch (e) {
            console.warn('the page could not play this video:', e);
            onFail();
        }
    };
    const pause = () => {
        engine.current?.pause();
        setState('paused');
    };

    // A silent loop plays itself while on screen, and rests while it isn't. Through a ref, so the
    // observer made once calls this render's `play`.
    const latest = useRef(null);
    latest.current = { play, pause };
    useEffect(() => {
        if (!loop || !screen.current) return undefined;
        const seen = new IntersectionObserver(([entry]) => {
            if (entry.isIntersecting) latest.current.play();
            else if (engine.current) latest.current.pause();
        });
        seen.observe(screen.current);
        return () => seen.disconnect();
    }, [loop]);

    // The slider's position is the engine's to set, every frame: left out of the markup, since
    // Preact puts a `value` it's given back on every render, and the slider would jump to it.
    useEffect(() => {
        if (seekbar.current) seekbar.current.value = '0';
        return () => engine.current?.close();
    }, []);

    const poster = hasPoster && posterOf(src);
    const playing = state === 'playing' || state === 'loading';
    return html`<div class=${`mediafallback-player ${className}`}>
        <div ref=${screen} class="mediafallback-screen">
            <canvas
                ref=${canvas}
                class="mediafallback-canvas"
                role="img"
                aria-label=${label}
                width="320"
                height="180"
                hidden=${!!poster}
            ></canvas>
            ${poster && html`<img class="mediafallback-poster" src=${poster} alt=${label} onError=${() => setHasPoster(false)} />`}
            ${state === 'loading' && html`<span class="mediafallback-loading">${t('mediafallback.loading', 'loading…')}</span>`}
        </div>
        ${
            !loop &&
            html`<div class="mediafallback-controls">
                <button
                    class="mediafallback-button"
                    type="button"
                    aria-label=${playing ? t('mediafallback.pause', 'pause') : t('mediafallback.play', 'play')}
                    disabled=${state === 'loading'}
                    onClick=${playing ? pause : play}
                >
                    <${playing ? Icons.pause : Icons.play} />
                </button>
                <input
                    ref=${seekbar}
                    class="mediafallback-seek"
                    type="range"
                    min="0"
                    max="1"
                    step="any"
                    aria-label=${t('mediafallback.position', 'position')}
                    disabled=${!engine.current}
                    onInput=${(e) => engine.current?.seek(Number(e.currentTarget.value))}
                />
                <span ref=${clock} class="mediafallback-clock"></span>
            </div>`
        }
    </div>`;
};

/// An AudioContext, where the browser has one. Made inside a press (see `play`); on an iPhone,
/// sound through Web Audio also obeys the silent switch unless the page says it's playback.
function newAudioContext() {
    const Context = window.AudioContext || window.webkitAudioContext;
    if (!Context) return null;
    try {
        if (navigator.audioSession) navigator.audioSession.type = 'playback';
    } catch {
        /* an older Safari: the silent switch decides */
    }
    try {
        return new Context();
    } catch {
        return null;
    }
}

/// The player's machinery for one video: fetch it, open it, and keep a clock that frames are drawn
/// against - the sound's own clock when there is sound, so they never drift apart.
async function makeEngine(src, canvas, loop, { onEnd, onTick }) {
    const [lib, file] = await Promise.all([loadAv1play(), apiBytes(src)]);
    const bytes = new Uint8Array(file);
    const video = new Av1Video(lib, bytes);
    const sound = loop ? null : video.sound();
    canvas.width = video.width;
    canvas.height = video.height;
    const paint = canvas.getContext('2d');
    const draw = (frame) =>
        frame && paint.putImageData(new ImageData(frame.rgba, frame.width, frame.height), 0, 0);

    let audio = null; // { context, buffer, source }
    let held = video.next(); // the next frame, waiting for its time
    draw(held);
    let offset = 0; // the position, in ms, when the clock last started
    let startedAt = null; // the clock's reading then; null while paused
    let raf = 0;

    const now = () => (audio ? audio.context.currentTime * 1000 : performance.now());
    const position = () => (startedAt === null ? offset : offset + (now() - startedAt));

    const startSound = () => {
        if (!audio || !audio.buffer) return;
        const source = audio.context.createBufferSource();
        source.buffer = audio.buffer;
        source.connect(audio.context.destination);
        source.start(0, Math.min(offset / 1000, audio.buffer.duration));
        audio.source = source;
    };
    const stopSound = () => {
        try {
            audio?.source?.stop();
        } catch {
            /* never started */
        }
        if (audio) audio.source = null;
    };

    const tick = () => {
        raf = 0;
        if (startedAt === null) return;
        const at = position();
        // Draw the latest frame that's due; a frame missed while the tab slept is skipped over.
        let due = null;
        while (held && held.ms <= at) {
            due = held;
            held = video.next();
        }
        draw(due);
        onTick(Math.min(at, video.durationMs), video.durationMs);
        if (!held && at >= video.durationMs) {
            if (loop) {
                seek(0); // which starts the clock, and the next tick, again
                return;
            } else {
                pause();
                offset = 0;
                held = video.seek(0);
                onEnd();
                return;
            }
        }
        raf = requestAnimationFrame(tick);
    };

    const pause = () => {
        if (startedAt === null) return;
        offset = position();
        startedAt = null;
        stopSound();
        if (raf) cancelAnimationFrame(raf);
        raf = 0;
    };

    const seek = (ms) => {
        const playing = startedAt !== null;
        if (playing) pause();
        offset = Math.max(0, Math.min(ms, video.durationMs));
        const frame = video.seek(offset);
        draw(frame);
        held = video.next();
        onTick(offset, video.durationMs);
        if (playing) start();
    };

    const start = () => {
        startedAt = now();
        startSound();
        if (!raf) raf = requestAnimationFrame(tick);
    };

    return {
        durationMs: video.durationMs,
        async play(context) {
            if (startedAt !== null) return; // already playing
            if (context && sound && !audio) {
                // Decoded once, at the first press; a browser with no way to decode Opus plays
                // the pictures alone rather than nothing.
                await context.resume?.();
                const buffer = await decodeSound(context, sound, bytes);
                audio = { context, buffer, source: null };
                if (!buffer) console.warn("the page could not decode this video's sound");
            }
            if (audio?.context.state === 'suspended') await audio.context.resume();
            start();
        },
        pause,
        seek,
        close() {
            pause();
            video.close();
            audio?.context.close?.();
        },
    };
}
