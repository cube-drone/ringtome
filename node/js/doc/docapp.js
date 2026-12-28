// What makes something a documents app: its documents, which one is open, where it resumes, and
// how you walk between them. Writer and Lost & Found (apps/notes.js)
// both ran this spine, in ~80 lines of plumbing that had drifted into two slightly different
// copies - one of them missing the unbucketed catch-all. The renders stay in the apps, which is
// the point: they are honestly different surfaces over the same skeleton.
//
// Two hooks, in that order, because the second needs what the first returns: an app computes its
// own document ORDER out of `docs` (the list's time order, or the tree read as a book), so the
// order cannot be an input to the spine - it is an output of the app.
import { useState, useEffect, useRef, useCallback } from 'preact/hooks';
import { useLocation } from 'preact-iso';

import { holdNewDoc, openMirror, useLive } from '../mirror.js';
import { bucketHolds } from '../pure/apps.js';
import { slugify } from '../pure/naming.js';
import { docHref, appHref } from '../links.js';

// The document each app last had open, keyed `${root}:${app.id}`. In-memory on purpose: a session
// convenience, like a scroll position, forgotten on reload - the same weight as the shell's
// last-open BUCKET memory and the editor's per-document caret.
const lastDocMemory = new Map();

/// Forget a document as anyone's last one - a move out of its notebook (doc/annotations.js) lands on
/// the list it left, which would otherwise restore it while the mirror still had it filed there.
export function forgetLastDoc(root, docId) {
    for (const [key, id] of lastDocMemory) {
        if (id === docId && key.startsWith(`${root}:`)) lastDocMemory.delete(key);
    }
}

/**
 * The spine. Returns the app's live documents, the open document and how to change it, and the
 * tree-reload bump.
 *
 * - `selected` lives in the URL - the document's own address, `/ringtome/user/<you>/doc/<id>`
 *   (2026-09-28), with `?bucket=` when it is filed in more than one notebook, so the address says
 *   which one it was opened in - not local state, so back/forward and deep links just work. The
 *   everything-view, which is no notebook's, keeps its own `/ringtome/<app>/<id>`.
 * - RESUME is a one-time, on-open jump: entering the app with nothing selected returns you to the
 *   document you last had open, if the current notebook still holds it. Deliberately going back to
 *   the list later never bounces you in again (the `restored` ref), and the redirect REPLACES
 *   history so Back still exits to the launcher. It waits for the mirror before deciding, by which
 *   point the shell has restored the remembered bucket - so membership is judged against the right
 *   notebook.
 * - `bumpTree` exists because deleting a document never touches the taxonomy roster, so the tree
 *   pane has no way to notice on its own.
 */
/// The documents as the app last read them, per persona (Curtis, 2026-11-12: a delete hid the list
/// for a second or two): a fresh mount of an app - from the launcher, from another app - shows these
/// until its own live query answers a moment later. Per tab, and never the truth for longer than
/// that moment.
const lastDocs = new Map();

/// This document's row in the last read, or null: a document's own route and the shell ask, so
/// neither says "looking that up…" over a list that was on screen a moment ago.
export const lastRow = (root, docId) =>
    (lastDocs.get(root) || []).find((d) => d.doc_id === docId) || null;

/// `holdNewDoc` for a document about to be opened: `lastRow` knows it too, so its address places it
/// at once - no live query has read it yet, and "looking that up…" would take the app down for it.
export async function holdDocToOpen(root, made, filing) {
    await holdNewDoc(root, made, filing);
    const row = await openMirror(root).docs.get(made.doc_id);
    const held = lastDocs.get(root);
    if (row && held) lastDocs.set(root, [...held.filter((d) => d.doc_id !== made.doc_id), row]);
}

export function useDocApp(root, app, docId, bucket, { resume = true } = {}) {
    const loc = useLocation();
    const live = useLive(() => openMirror(root).docs.toArray(), [root]);
    useEffect(() => {
        if (live) lastDocs.set(root, live);
    }, [root, live]);
    const docs = live || lastDocs.get(root);

    const selected = docId || null;
    // Where a document, or the list, lives: the document's own address in a notebook app; the
    // everything-view's own address in Lost & Found (one document shows there beside every other,
    // and its link must keep meaning "the everything-view"); the notebook's list for no document.
    const listHref =
        app.everything || !bucket || bucket === app.style
            ? appHref(app.id)
            : `${appHref(app.id)}/notebook/${slugify(bucket)}`;
    const hrefOf = (id) => {
        if (!id) return listHref;
        if (app.everything) return `${appHref(app.id)}/${id}`;
        const row = (docs || []).find((d) => d.doc_id === id) || null;
        return docHref(root, id, { row, bucket });
    };
    // Stable across renders (2026-10-08): the list's rows are memoized (apps/notes.js `NoteRow`),
    // and a fresh `select` each render would re-render every one of them. The latest `hrefOf` rides
    // a ref.
    const hrefNow = useRef(hrefOf);
    hrefNow.current = hrefOf;
    const select = useCallback((id) => loc.route(hrefNow.current(id)), [loc]);

    const restored = useRef(false);
    useEffect(() => {
        if (selected) lastDocMemory.set(`${root}:${app.id}`, selected);
    }, [selected, root, app.id]);
    useEffect(() => {
        if (restored.current || !docs) return; // wait for the mirror, then decide exactly once
        restored.current = true;
        if (selected) return; // already on a document - nothing to restore
        // An address whose document isn't there stays put, saying so (2026-10-03) - never
        // bounced into whatever was open last.
        if (!resume) return;
        const last = lastDocMemory.get(`${root}:${app.id}`);
        if (last && docs.some((d) => d.doc_id === last && bucketHolds(d, app, bucket))) {
            loc.route(hrefOf(last), true);
        }
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [docs, selected]);

    // A deleted document is nobody's last one (Curtis, 2026-10-01: a drawing deleted while open
    // went back to "looking that up…" - the list it landed on restored the document it had just
    // deleted, which the mirror still held for a moment, and then lost it for good).
    const forget = (id) => {
        const key = `${root}:${app.id}`;
        if (lastDocMemory.get(key) === id) lastDocMemory.delete(key);
        // Nor does the list the next mount starts from still hold it.
        const held = lastDocs.get(root);
        if (held)
            lastDocs.set(
                root,
                held.filter((d) => d.doc_id !== id),
            );
    };

    const [treeReload, setTreeReload] = useState(0);
    return {
        docs,
        selected,
        select,
        forget,
        treeReload,
        bumpTree: () => setTreeReload((k) => k + 1),
    };
}

/**
 * Walking between documents: the prev/next pair the chips render, plus the arrow keys. Null when
 * there is nowhere to go - fewer than two documents, or the open one isn't in this order.
 *
 * @param order  the doc_ids to walk, in reading order (the list's time order, or the tree as a book)
 * @param tips   `{ prev, next }` tooltips - what "previous" MEANS differs per order, so the app says
 */
export function useDocNav(order, selected, select, tips = {}) {
    const ids = order || [];
    const at = selected ? ids.indexOf(selected) : -1;
    const nav =
        at !== -1 && ids.length > 1
            ? {
                  prev: at > 0 ? ids[at - 1] : null,
                  next: at < ids.length - 1 ? ids[at + 1] : null,
                  go: select,
                  prevTip: tips.prev || 'the previous document',
                  nextTip: tips.next || 'the next document',
              }
            : null;
    useArrowNav(nav, ids, selected, select);
    return nav;
}

/// Left/right ARROW KEYS walk the prev/next order - but only while the keyboard is FREE: no input,
/// textarea, select, or editor focused, no modifier held, no modal up. While typing, arrows move
/// the caret, never the page. With no document selected, right opens the order's first document
/// and left its last - the book falls open at either cover.
export function useArrowNav(nav, order, selected, select) {
    useEffect(() => {
        const onKey = (e) => {
            if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
            if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
            const t = e.target;
            const tag = t && t.tagName;
            if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
            if (t && t.closest && t.closest('.cm-editor, [contenteditable="true"]')) return;
            // Not under a modal, either, as amp and notes already weren't (POLISH_AUDIT item 14,
            // 2026-12-17): with Writer's delete confirm up, an arrow moved the document behind it,
            // and the confirm then deleted the one navigated to.
            if (document.querySelector('.modal-scrim')) return;
            if (selected) {
                if (!nav) return;
                const to = e.key === 'ArrowLeft' ? nav.prev : nav.next;
                if (to) {
                    e.preventDefault();
                    nav.go(to);
                }
            } else if (order && order.length) {
                e.preventDefault();
                select(e.key === 'ArrowRight' ? order[0] : order[order.length - 1]);
            }
        };
        document.addEventListener('keydown', onKey);
        return () => document.removeEventListener('keydown', onKey);
    }, [nav, order, selected, select]);
}
