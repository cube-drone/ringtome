// The teleprompter (Curtis, 2026-12-11): in read-only mode, where the writing tools would be, one
// chip that scrolls the document on its own - a play/pause and a speed slider beside it while it's
// open. It scrolls whatever is scrolling the page around it (edgescroll.js `scrollerOf`), so a
// wheel or a finger still moves the text while it plays, and it stops by itself at the end.
import { h } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import htm from 'htm';

import { Icons } from '../icons.js';
import { t } from '../i18n.js';
import { Chip } from './chips.js';
import { scrollerOf } from '../edgescroll.js';
import { usePref, TELEPROMPTER_SPEED_KEY } from '../mirror/prefs.js';

const html = htm.bind(h);

/// Pixels a second, from a crawl to a skim (Curtis, 2026-12-11: 200 at the top was "faster than I
/// can follow, and I'm a pretty fast reader" even halfway, so it's 100).
const SLOWEST = 5;
const FASTEST = 100;
const SPEED = 40;

export const Teleprompter = ({ root }) => {
    const anchor = useRef(null);
    const [open, setOpen] = useState(false);
    const [playing, setPlaying] = useState(false);
    const [stored, setStored] = usePref(root, TELEPROMPTER_SPEED_KEY, String(SPEED));
    const speed = Math.min(FASTEST, Math.max(SLOWEST, Number(stored) || SPEED));
    // The speed the running loop reads, so dragging the slider changes it without a restart.
    const pace = useRef(speed);
    pace.current = speed;

    useEffect(() => {
        if (!playing || !anchor.current) return undefined;
        const scroller =
            scrollerOf(anchor.current.closest('.reader') || anchor.current) ||
            document.documentElement;
        let last = null;
        // A scroll lands on whole pixels in some browsers: the fraction is carried to the next frame.
        let carry = 0;
        let frame = requestAnimationFrame(function step(now) {
            if (last !== null) {
                carry += (pace.current * (now - last)) / 1000;
                const whole = Math.floor(carry);
                if (whole >= 1) {
                    carry -= whole;
                    scroller.scrollTop += whole;
                }
                if (scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 1) {
                    setPlaying(false);
                    return;
                }
            }
            last = now;
            frame = requestAnimationFrame(step);
        });
        // The chip scrolls away with the page, and a fast page outruns the pointer (Curtis,
        // 2026-12-11: "stuck scrollin' forever"): a press anywhere else, Escape or the space bar
        // stops it. A press on its own controls is theirs - pause, or the speed.
        const stop = () => setPlaying(false);
        const onDown = (e) => {
            if (!(anchor.current && anchor.current.contains(e.target))) stop();
        };
        const onKey = (e) => {
            if (e.key !== 'Escape' && e.key !== ' ') return;
            e.preventDefault();
            stop();
        };
        document.addEventListener('pointerdown', onDown, true);
        document.addEventListener('keydown', onKey, true);
        return () => {
            cancelAnimationFrame(frame);
            document.removeEventListener('pointerdown', onDown, true);
            document.removeEventListener('keydown', onKey, true);
        };
    }, [playing]);

    return html`<span class="teleprompter" ref=${anchor}>
        <${Chip}
            icon=${Icons.teleprompter}
            word=${t('doc.teleprompter.teleprompter', 'teleprompter')}
            title=${t('doc.teleprompter.teleprompter', 'teleprompter')}
            on=${open}
            onClick=${() => {
                if (open) setPlaying(false);
                setOpen(!open);
            }}
        />
        ${
            open &&
            html`<${Chip}
                    icon=${playing ? Icons.pause : Icons.play}
                    title=${
                        playing
                            ? t(
                                  'doc.teleprompter.pause-anywhere',
                                  'Pause. Clicking anywhere on the page, Escape or the space bar pauses it too.',
                              )
                            : t('doc.teleprompter.play', 'play')
                    }
                    onClick=${() => setPlaying(!playing)}
                />
                <input
                    class="teleprompter-speed"
                    type="range"
                    min=${SLOWEST}
                    max=${FASTEST}
                    value=${speed}
                    title=${t('doc.teleprompter.speed', 'speed')}
                    aria-label=${t('doc.teleprompter.speed', 'speed')}
                    onInput=${(e) => setStored(e.currentTarget.value)}
                />`
        }
    </span>`;
};
