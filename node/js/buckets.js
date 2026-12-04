// Which notebook you are in, and how you move along the shelf.
//
// A documents app is a shelf of buckets ("notebooks" to the user), and exactly one is in view. The
// CHOICE is shell state, not app state - the header owns the switcher and every app reads the
// answer - so it lives here rather than in any one app, and the state machine that settles it is
// the fiddly part this module exists to hold:
//
//   - entering an app returns you to the bucket you last had open there (a session memory, like the
//     last-open document; forgotten on reload), or its home bucket when there is no memory;
//   - a COZY URL trumps the memory, because the address itself names the notebook - and resting on
//     one settles the memory too, so stepping back to an ordinary in-app route keeps you there
//     rather than bouncing home;
//   - switching buckets while resting on a cozy address first steps back to the app's own route, so
//     the URL stops overriding the choice;
//   - arriving on a deep document link, the in-memory choice is gone but the PAGE knows its
//     notebook, so once the mirror answers we correct the bucket to hold it - at most once per
//     document, so a deliberate later switch is never fought.
import { h, createContext } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';
import { useLocation } from 'preact-iso';

import { api } from './net.js';
import { openMirror, useLive } from './mirror.js';
import { appTypeOf, bucketsForApp, DEFAULT_STYLE, RESERVED_BUCKETS } from './pure/apps.js';
import { bucketHref } from './pure/naming.js';
import { Icons } from './icons.js';
import { t } from './i18n.js';
import { askText, askYes, followProgress } from './modal.js';
import { toast } from './toasts.js';
import { listViewKey, readPref, setPref } from './mirror/prefs.js';

const html = htm.bind(h);

// The bucket you last had open in each app, keyed `${root}:${app.id}`. In-memory on purpose: the
// same weight (and lifetime) as the last-open-document memory in doc/docapp.js.
const lastBucketMemory = new Map();

/**
 * The bucket in view, and the way to change it. See the module doc for the four rules it settles.
 *
 * @param appHere        the app the URL is showing, or null (persona/not-found routes have no bucket)
 * @param cozyBucketRow  the roster row a cozy first segment named, or null - the address naming a
 *                       notebook directly, which outranks the remembered pick
 * @param docSegment     the URL's document segment, if any: the deep-link correction's trigger
 */
export function useBucketChoice({ root, appHere, roster, cozyBucketRow, docSegment }) {
    const loc = useLocation();
    const [bucketPick, setBucketPick] = useState(null);

    // `made` is the roster row of a notebook too new for the roster - just created or renamed,
    // its row still on its way down the stream - so its address is its app's, not the default's.
    const switchBucket = (name, made = null) => {
        setBucketPick(name);
        if (root && appHere) lastBucketMemory.set(`${root}:${appHere.id}`, name);
        // The notebook is in the address (2026-09-28): switching goes to its list - the app's own
        // for its home notebook, `…/notebook/<slug>` for any other.
        loc.route(bucketHref(name, made ? [...(roster || []), made] : roster));
    };

    useEffect(() => {
        setBucketPick((root && appHere && lastBucketMemory.get(`${root}:${appHere.id}`)) || null);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [appHere && appHere.id]);

    useEffect(() => {
        if (cozyBucketRow && appHere) {
            setBucketPick(cozyBucketRow.name);
            if (root) lastBucketMemory.set(`${root}:${appHere.id}`, cozyBucketRow.name);
        }
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [cozyBucketRow && cozyBucketRow.name, appHere && appHere.id]);

    // The everything-view owns no notebook; its stray write paths (an editor drop while
    // browsing) land in the default app's home rather than minting a nameless bucket.
    const bucket =
        (cozyBucketRow && cozyBucketRow.name) ||
        bucketPick ||
        (appHere && (appHere.style || (appHere.everything && DEFAULT_STYLE))) ||
        '';

    const deepDoc = (appHere && appHere.style && docSegment) || null;
    // The deep link's one row, and only until it has been judged (2026-10-08, the frontend audit):
    // this hook lives in the shell, and it used to read the WHOLE docs table - which every autosave
    // writes - re-rendering the shell and the open app every few seconds while anyone typed. A
    // keyed read wakes only for its own row, and once the link is judged there's nothing to read:
    // the open document is the one being saved.
    const [judged, setJudged] = useState(null);
    const pending = deepDoc && judged !== deepDoc ? deepDoc : null;
    const deepRow = useLive(
        () =>
            root && pending
                ? openMirror(root)
                      .docs.get(pending)
                      .then((r) => r || null)
                : null,
        [root, pending],
    );
    useEffect(() => {
        if (!pending || !roster) return; // wait for the roster before judging membership
        const row = deepRow && deepRow.doc_id === pending ? deepRow : null;
        if (!row) return; // not mirrored (yet) - leave the bucket alone
        setJudged(pending);
        const names = row.buckets || [];
        if (names.includes(bucket)) return; // the current bucket already holds it
        if (!names.length) return; // unbucketed: only the everything-view holds it; no notebook to switch to
        const target = names.find((n) => appTypeOf(n, roster) === appHere.style);
        if (target) switchBucket(target);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [pending, deepRow, roster, bucket, appHere && appHere.id]);

    return { bucket, switchBucket };
}

/// The shelf, handed from the shell (index.js) to the app that shows the switcher: the roster of
/// notebooks and the way to move along it.
export const BucketShelf = createContext(null);

// The bucket switcher: a doc-app is a shelf of notebooks (buckets), and this is how you move
// along the shelf. It heads the app's list column, above "+ new" (Curtis, 2026-09-30 - it sat in
// the app header, not an ideal spot): one button, the open folder and the current bucket's name -
// press it for the whole shelf: a new notebook first, then every one of them, and the current one's
// delete last (Curtis, 2026-10-08: the plus and the paging arrows beside it were "a little
// complicated, and even more complicated on mobile, where its buttons are too small to hit").
// Deleting is the heavy hammer: every document inside is tombstoned, then the bucket itself is
// undefined - hence the BIG confirm. The home bucket (the eponymous one) can't be deleted.
export const BucketSwitcher = ({ root, app, roster, bucket, onSwitch }) => {
    const [menu, setMenu] = useState(false);
    const boxRef = useRef(null);

    // The menu closes on any press outside it (the usual dropdown contract).
    useEffect(() => {
        if (!menu) return;
        const onDown = (e) => {
            if (boxRef.current && !boxRef.current.contains(e.target)) setMenu(false);
        };
        document.addEventListener('pointerdown', onDown);
        return () => document.removeEventListener('pointerdown', onDown);
    }, [menu]);

    const names = bucketsForApp(app, roster);
    const isHome = bucket === app.style;
    const membersOf = (name) => {
        const row = (roster || []).find((b) => b.name === name);
        return row ? row.members : 0;
    };

    const create = async () => {
        const name =
            (await askText({
                title: t('buckets.new-title', 'a new {noun}', { noun: app.bucketNoun }),
                label: t('buckets.new-name', 'A name for the new {noun}:', {
                    noun: app.bucketNoun,
                }),
                ok: t('buckets.make-it', 'make it'),
            })) || '';
        if (!name) return;
        // A reserved name would vanish from every switcher the moment it was made.
        if (RESERVED_BUCKETS.has(name)) {
            toast(
                t(
                    'buckets.name-is-reserved',
                    '"{name}" is kept for another app, so choose another name',
                    { name },
                ),
                { kind: 'error' },
            );
            return;
        }
        try {
            await api(`/api/identity/${root}/buckets`, {
                method: 'POST',
                body: JSON.stringify({ name, app: app.style }),
            });
            onSwitch(name, { name, app: app.style }); // it exists empty right away; the roster row follows via the stream
        } catch (e) {
            toast(
                t('buckets.couldnt-create-it', "couldn't create it: {message}", {
                    message: e.message,
                }),
                { kind: 'error' },
            );
        }
    };

    // Renaming moves the notebook whole on the server - its documents, its tree, its book - and
    // the list's tree-or-list pick, which is ours, follows it here once it's done.
    const rename = async () => {
        setMenu(false);
        const name = (
            (await askText({
                title: t('buckets.rename-title', 'rename the {noun}', { noun: app.bucketNoun }),
                label: t('buckets.rename-label', 'A new name for “{name}”:', { name: bucket }),
                initial: bucket,
                ok: t('buckets.rename-it', 'rename it'),
            })) || ''
        ).trim();
        if (!name || name === bucket) return;
        if (RESERVED_BUCKETS.has(name)) {
            toast(
                t(
                    'buckets.name-is-reserved',
                    '"{name}" is kept for another app, so choose another name',
                    { name },
                ),
                { kind: 'error' },
            );
            return;
        }
        const path = `/api/identity/${root}/buckets/${encodeURIComponent(bucket)}/rename`;
        try {
            await api(path, { method: 'POST', body: JSON.stringify({ name }) });
            // The node moves it in the background, two writes a note: a large notebook takes a
            // while, and the bar says how far it has got.
            const end = await followProgress({
                title: t('buckets.renaming-title', 'renaming the {noun}', { noun: app.bucketNoun }),
                body: t(
                    'buckets.renaming-body',
                    'Moving everything in “{from}” to “{name}”. Closing this doesn’t stop it.',
                    { from: bucket, name },
                ),
                poll: async () => {
                    const r = await api(path);
                    if (r.status === 'failed') throw new Error(r.error || r.status);
                    return { ...r, running: r.status === 'renaming' };
                },
            });
            const view = await readPref(root, listViewKey(app.id, bucket));
            if (view) setPref(root, listViewKey(app.id, name), view);
            // Hidden, they may have gone elsewhere since: the shelf has it, and they find it there.
            if (!end.hidden) onSwitch(name, { name, app: app.style });
        } catch (e) {
            toast(
                t('buckets.couldnt-rename-it', "couldn't rename it: {message}", {
                    message: e.message,
                }),
                { kind: 'error' },
            );
        }
    };

    const destroy = async () => {
        // Count from the mirror, not the roster row - same docs the view shows.
        const docs = await openMirror(root).docs.toArray();
        // The app's own pictures (builtin.rs) only leave the notebook - nobody can delete them.
        const members = docs.filter((d) => !d.builtin && (d.buckets || []).includes(bucket));
        const inside =
            members.length === 0
                ? t('buckets.delete-empty', 'It is empty, so nothing else is lost.')
                : members.length === 1
                  ? t(
                        'buckets.delete-one-inside',
                        'EVERY DOCUMENT INSIDE IT - all 1 of it - GOES TOO.',
                    )
                  : t(
                        'buckets.delete-n-inside',
                        'EVERY DOCUMENT INSIDE IT (all {n} of them) GOES TOO.',
                        {
                            n: members.length,
                        },
                    );
        if (
            !(await askYes({
                title: t('buckets.delete-title', 'delete the {noun}', { noun: app.bucketNoun }),
                body: `${t('buckets.delete-whoa', 'WHOA THERE. DELETE THE {noun} “{name}”?', {
                    noun: app.bucketNoun.toUpperCase(),
                    name: bucket,
                })}\n\n${inside}\n\n${t('buckets.delete-big-one', 'This is the big one. Are you sure?')}`,
                yes: t('buckets.delete-it-all', 'delete it all'),
                danger: true,
            }))
        )
            return;
        setMenu(false);
        try {
            for (const d of members) {
                await api(`/api/identity/${root}/docs/${d.doc_id}`, { method: 'DELETE' });
            }
            await api(`/api/identity/${root}/buckets/${encodeURIComponent(bucket)}`, {
                method: 'DELETE',
            });
            onSwitch(app.style); // land back on the shelf's home notebook
        } catch (e) {
            toast(
                t('buckets.couldnt-delete-it', "couldn't delete it: {message}", {
                    message: e.message,
                }),
                { kind: 'error' },
            );
        }
    };

    return html`
        <span class="bucket-switch" ref=${boxRef}>
            <button
                class="bucket-name"
                title="all of your notebooks"
                onClick=${() => setMenu((m) => !m)}
            ><${Icons.bucketOpen} /><span class="bucket-name-text">${bucket}</span></button>
            ${
                menu &&
                html`<div class="bucket-menu">
                <button
                    class="bucket-menu-item bucket-menu-new"
                    onClick=${() => {
                        setMenu(false);
                        create();
                    }}
                ><span><${Icons.plus} /> ${t('buckets.new', 'New {bucketNoun}', { bucketNoun: app.bucketNoun })}</span></button>
                ${names.map(
                    (name) => html`<button
                        key=${name}
                        class=${name === bucket ? 'bucket-menu-item current' : 'bucket-menu-item'}
                        onClick=${() => {
                            onSwitch(name);
                            setMenu(false);
                        }}
                    >
                        <span>${name}</span>
                        <span class="bucket-menu-count">${membersOf(name)}</span>
                    </button>`,
                )}
                ${
                    !isHome &&
                    html`<button class="bucket-menu-item bucket-menu-rename" onClick=${rename}>
                    ${t('buckets.rename-this', 'Rename this {bucketNoun}…', { bucketNoun: app.bucketNoun })}
                </button>`
                }
                ${
                    !isHome &&
                    html`<button class="bucket-menu-item bucket-menu-delete" onClick=${destroy}>
                    ${t('buckets.delete-this', 'Delete this {bucketNoun}…', { bucketNoun: app.bucketNoun })}
                </button>`
                }
            </div>`
            }
        </span>
    `;
};
