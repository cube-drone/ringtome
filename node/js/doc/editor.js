// The editor - where never-lose-words meets a keyboard. The four client obligations
// (NOTES_APP, The sync model), each with its mechanism here:
//
// 1. **Debounced autosave**: ~10s after the last keystroke, on blur, on tab-hide (keepalive),
//    and on doc switch. A clean buffer never saves; the node's no-op bounce is the floor
//    under us, not the plan.
// 2. **Check the head before saving**: the live mirror row is our lookout. If the head moves
//    while the buffer is CLEAN, the editor quietly reloads (fast-forward). If it moves while
//    dirty, we keep typing and the next save forks knowingly - the server keeps both, and the
//    conflict presents in-document on the next open. Never blind-save, never lose.
// 3. **Conflicts present in the document**: a diverged doc loads its synthesized tangle into
//    the buffer (markers, device labels). Editing it and saving - with every head as parents
//    - IS the resolution. The editor is the merge tool.
// 4. **The synthesized tangle starts clean, not dirty**: `dirty` arms only on real input, so
//    autosave can never commit a tangle the user hasn't touched.
//
// This buffer IS the shadow overlay (PROJECT_PLAN, The Browser Is a View): local state the
// stream must never repaint. The mirror is watched, never rendered into the textarea; the
// save response fast-forwards our parents without a refetch.
import { h } from 'preact';
import { useState, useEffect, useMemo, useRef } from 'preact/hooks';
import htm from 'htm';

import { readPref, setPref, viewModeKey, usePrefValue, VIM_KEY } from '../mirror/prefs.js';
import { Chip, NavChips, PublishChip, useChipMenu } from './chips.js';
import { Teleprompter } from './teleprompter.js';
import { t } from '../i18n.js';
import { PublishBar } from './publishbar.js';
import { FrontMatterBar, frontMatterOf } from '../frontmatter.js';
import { docStatus, publishedState } from '../pure/feed.js';
import { api, apiText } from '../net.js';
import { useNarrow } from '../panes.js';
import { sameWords } from '../pure/wordsdiff.js';
import { pageStanding } from '../pure/books.js';
import { MarqueeBody, marqueeApology, parseError } from './marqueebody.js';
import { useDocSession } from './session.js';
import { LiveMarquee } from './livemarquee.js';
import { useTurbolinks } from './turbolinks.js';
import { Annotations } from './annotations.js';
import { useUploadCapture, FILES_BUCKET } from './upload.js';
import { stripSelfOrigin, pastedPicture } from '../pure/portable.js';
import {
    blockCompletions,
    emojiCompletions,
    linkCompletions,
    mediaCompletions,
    mentionCompletions,
} from './completions.js';
import { userCardHtml, userSpanHtml, useUserCards } from './usercard.js';
import { CopyIntoModal } from '../copyinto.js';
import { featuresOf, editorModes } from '../pure/apps.js';
import { Icons } from '../icons.js';
import { ImagePickModal } from './imagepick.js';
import { TextHelpers } from './texthelpers.js';
import { applySpan, applyLink, applyBlock, applyEach } from '../pure/markuphelp.js';
import { smallestChange } from '../pure/caret.js';
import { pickedReference } from './pickref.js';
import { DrawingThumb } from './drawing.js';
import { CopyLinkChip, docHref, LAUNCHER } from '../links.js';
import { useLocation } from 'preact-iso';
import { useRelabel } from './relabel.js';
import { useGatedFeatures, useUnlocked } from '../unlocks.js';

const html = htm.bind(h);

// The view modes. Modes are a VIEW choice, format is a DOCUMENT property - they meet in
// modesFor: a Marquee doc offers all four, a plaintext doc only the two that make sense
// without a renderer. Defaults per format, chosen when the user hasn't picked.
const MODES = {
    interactive: 'interactive', // live preview: styling projected onto the source in place
    side: 'side by side', // source pane + rendered pane
    plain: 'plaintext', // the raw source in a plain textarea
    read: 'read only', // the rendered document, nothing editable
};
// (The availability computation itself lives in pure/apps.js `editorModes`, vectored - it
// carries the house rules: side-by-side hides the plain tab, an empty app list falls back.)
const defaultMode = (format) => (format === 'marquee' ? 'interactive' : 'plain');

// The mode tabs show icons, not words; the words (MODES) live in each tab's tooltip.
const MODE_ICONS = {
    interactive: Icons.modeInteractive,
    side: Icons.modeSide,
    plain: Icons.modePlain,
    read: Icons.modeRead,
};

// Where you were in each document - shared by every editing surface, so switching modes (or
// leaving and returning to a doc) lands the cursor where it last sat. Deliberately a module
// Map, NOT the mirror's prefs table: a cursor is incidental working state, not a choice -
// cross-tab storage would make two tabs on one doc clobber each other, and a stale cursor
// is noise. Per tab, per session, like scroll positions everywhere else on the web.
const cursorMemory = new Map();
const rememberCursor = (root, docId, start, end, ranges = null) =>
    cursorMemory.set(`${root}:${docId}`, { start, end, ranges });
const recallCursor = (root, docId) => cursorMemory.get(`${root}:${docId}`) || null;

export const Editor = ({
    root,
    docId,
    features,
    onDeleted,
    nav,
    bucket,
    foot,
    book,
    uploadBucket = FILES_BUCKET,
    // A new note in this notebook, as the list's "+ new" makes one - vim's `:enew`. Optional.
    onNew,
    // Open the note of this title in this notebook, or make it - vim's `:e Title`. Optional.
    onOpen,
}) => {
    const loc = useLocation();
    const feat = useGatedFeatures(root, features || featuresOf());
    // Vim keys, where the app has them and this browser turned them on (application settings).
    const vimPref = usePrefValue(root, VIM_KEY);
    const vim = feat.vim && vimPref === 'on';
    // The save engine - loading, the buffer, autosave, divergence lookout - is the shared
    // document session; the Editor just composes chrome around it.
    const {
        loaded,
        status,
        error,
        title,
        setTitle,
        body,
        setBody,
        format,
        setFormat,
        save,
        touched,
        togglePin,
        remove,
        row,
    } = useDocSession(root, docId, { onDeleted });

    // Links to it wearing its old title follow a new one, once the title lets go (doc/relabel.js).
    const relabel = useRelabel(root, docId, loaded, title);

    const [chosenMode, setChosenMode] = useState(null); // null = follow the format's default
    const [showMeta, setShowMeta] = useState(false);
    // Click-out dismisses the panel (Curtis, 2026-08-29): a mousedown anywhere outside
    // the panel and its chip closes it - the chip's own click keeps toggling. Mousedown,
    // not click, so the description's blur-flush (its debounce's last chance) still
    // fires on the way out.
    const metaChipRef = useRef(null);
    const metaPanelRef = useRef(null);
    // A narrow window folds the header's chips behind "file", the writing tools behind "edit", and
    // the publish bar behind "publish" (Curtis, 2026-10-10) - one set, like tabs: opening one shuts
    // the others, and pressing the open one shuts it. `folded` is which is open, or null.
    const [folded, setFolded] = useState(null);
    const opens = (which) => (on) => setFolded((now) => (on ? which : now === which ? null : now));
    const menu = useChipMenu({
        word: t('chips.file', 'file'),
        title: t('doc.editor.file-title', 'this document: delete, copy, its link and pins'),
        icon: Icons.page,
        open: folded === 'file',
        setOpen: opens('file'),
        always: feat.foldChips,
    });
    const editMenu = useChipMenu({
        word: t('chips.edit', 'edit'),
        title: t('doc.editor.edit-title', 'writing tools: upload, pictures, the format, help'),
        icon: Icons.rename,
        open: folded === 'edit',
        setOpen: opens('edit'),
        always: feat.foldChips,
    });
    // `narrow` is the window's; `fold` is whether the chips fold, which an app whose writing column
    // is narrow on any window asks for at every width (`foldChips`: the feed's, Curtis, 2026-10-11).
    const narrow = useNarrow();
    const fold = menu.narrow;
    const publishOpen = folded === 'publish';
    const setPublishOpen = (next) =>
        opens('publish')(typeof next === 'function' ? next(publishOpen) : next);
    const social = useUnlocked(root, 'social');
    // The publish bar (doc/publishbar.js, shared with the drawing surface): Writer brings its door
    // (publishTo, after a save - the door publishes what is SAVED) and its answer to "do
    // these words differ from the public ones?" - the public words, re-read after every publish.
    // `standing` and `postId` are read here too: the trash chip hides while a document is live.
    const standing = docStatus(row);
    const postId = publishedState(row).postId;
    const [publicWords, setPublicWords] = useState(null); // { title, body }
    const [headPoll, setHeadPoll] = useState(0);
    useEffect(() => {
        if (standing !== 'public' || !postId) {
            setPublicWords(null);
            return undefined;
        }
        let live = true;
        Promise.all([
            api(`/api/id/${root}/posts/${postId}`).catch(() => null),
            apiText(`/id/${root}/docs/${postId}/body`).catch(() => null),
        ]).then(([head, text]) => {
            if (live) setPublicWords({ title: head ? head.title : null, body: text });
        });
        return () => {
            live = false;
        };
    }, [root, postId, standing, headPoll]);
    const differs =
        standing === 'public' &&
        publicWords !== null &&
        (publicWords.body === null ||
            !sameWords(body, publicWords.body) ||
            (publicWords.title !== null && publicWords.title !== title));
    // What the publish bar sends (doc/publish.js `publishTo`): the saved words - the door
    // publishes what is SAVED - to wherever the bar's choice says.
    const prepare = async () => {
        await save();
        return { words: true };
    };
    useEffect(() => {
        if (!showMeta) return undefined;
        const onDown = (e) => {
            const inChip = metaChipRef.current && metaChipRef.current.contains(e.target);
            const inPanel = metaPanelRef.current && metaPanelRef.current.contains(e.target);
            if (!inChip && !inPanel) setShowMeta(false);
        };
        document.addEventListener('mousedown', onDown);
        return () => document.removeEventListener('mousedown', onDown);
    }, [showMeta]); // the tags/date/description dropdown

    // File upload + crosslink drops: the shared capture hook (doc/upload.js) - placeholders at the
    // cursor, the modal, the reference swap, and the dragged-document cozy dressing. The chip
    // opens the picker; drop and paste land on the surface handlers below.
    // A refused upload gesture says so HERE, where the gesture happened, and clears itself:
    // it is advice about what just didn't happen, not a state of the document.
    const [uploadNote, setUploadNote] = useState(null);
    const uploadNoteTimer = useRef(null);
    const refuseUpload = (message) => {
        setUploadNote(message);
        if (uploadNoteTimer.current) clearTimeout(uploadNoteTimer.current);
        uploadNoteTimer.current = setTimeout(() => setUploadNote(null), 8000);
    };

    // A caret asked for from outside the text - an upload's (doc/upload.js placeCursor): noted for
    // this document, then set on whichever surface is showing, focused only when asked.
    const [caret, setCaret] = useState(null); // { at, head, focus, seq }
    const placeCursor = (at, { focus = false, head = at } = {}) => {
        rememberCursor(root, docId, at, head);
        setCaret((c) => ({ at, head, focus, seq: (c ? c.seq : 0) + 1 }));
    };

    const {
        catchDrop,
        allowFileDrag,
        catchPaste,
        pickFiles,
        insertText,
        extras: uploadExtras,
        canUpload,
    } = useUploadCapture({
        placeCursor,
        root,
        // A file put into a note lives in "files" (Curtis, 2026-09-27), not in the note's notebook:
        // it is found in hrseFiles and the image picker, and the notebook holds pages. Publishing
        // never needed it there - a post, or a book page by page, carries the media its body
        // EMBEDS, wherever that is filed (record/bake.rs media_refs; books.rs takes a notebook's
        // pages by membership and leaves its media to ride with them). A host with a home of its
        // own for uploads says so (the feed composer: `feed`).
        bucket: uploadBucket,
        format,
        body,
        setBody,
        touched,
        onRefused: refuseUpload,
        cursorPos: () => {
            const c = recallCursor(root, docId);
            return c ? (typeof c.end === 'number' ? c.end : c.start) || 0 : null;
        },
    });

    // The image picker (Curtis, 2026-09-27): a picture or a drawing of yours, dropped in at the caret
    // as an upload's reference would be - a drawing copied in flat first (doc/pickref.js).
    // And the video picker beside it (2026-11-29), once video upload is unlocked: a video of yours,
    // dropped in the same way.
    const [picking, setPicking] = useState(false);
    const [pickingVideo, setPickingVideo] = useState(false);
    const videos = useUnlocked(root, 'video-upload');
    const insertPicked = async (pick) => {
        setPicking(false);
        setPickingVideo(false);
        try {
            insertText(await pickedReference(root, pick, format));
        } catch (e) {
            refuseUpload(e.message || String(e));
        }
    };

    // The remembered view mode: hydrate this doc's last pick from prefs, then let the local
    // buffer own it. READ once rather than watched, deliberately - the functional set means a
    // click that beats the read wins, so hydration never clobbers a human. A remembered mode the
    // current format can't offer just sits clamped (the effective-mode rule below) and resurfaces
    // if the doc converts back.
    useEffect(() => {
        let alive = true;
        readPref(root, viewModeKey(docId)).then((value) => {
            if (alive && value && MODES[value]) setChosenMode((cur) => cur ?? value);
        });
        return () => {
            alive = false;
        };
    }, [root, docId]);

    const pickMode = (m) => {
        setChosenMode(m);
        setPref(root, viewModeKey(docId), m);
    };

    // Every hook stays ABOVE the two early returns below - hooks are counted by call order,
    // and a hook list that grows once `loaded` flips is correct only by accident (field-found
    // by the lint gate, 2026-07-30). Guards inside each hook carry the not-yet-loaded case.

    // Turbolink cards for whatever the buffer holds - resolves via the node's unfurl
    // endpoint; the profile's identity changes as cards land, re-rendering every surface.
    const tlProfile = useTurbolinks(body, format);
    // The live preview's profile wears the user card's string hook (doc/usercard.js); the
    // side-by-side and read-only previews get the person's row through MarqueeBody itself.
    // The faces generation rides the profile object so a landed name is a fresh identity,
    // which is what makes the compartment repaint (the turbolink pattern).
    const facesGen = useUserCards(body, format);
    const liveProfile = useMemo(
        () => ({ ...tlProfile, directive: userCardHtml, span: userSpanHtml, faces: facesGen }),
        [tlProfile, facesGen],
    );
    // One picker instance per editor: it caches the roster it fetched on the first `@`.
    const mentionSource = useMemo(() => mentionCompletions(root), [root]);
    // Copy into private notes (2026-09-08): this note, into another bucket.
    const [copying, setCopying] = useState(false);

    // The scroll-sync/caret ref quartet (their story is with the sync closures, below).
    const previewRef = useRef(null); // MarqueeHandle
    const sourceRef = useRef(null); // the side-by-side textarea
    const markedRef = useRef(null); // the currently-outlined preview element
    const echoRef = useRef(false);

    // The effective mode: the user's pick if the format still offers it, else the format's
    // default (a marquee doc opens interactive; converting it to plaintext clamps an
    // interactive/side pick back to the plain textarea). The app narrows the offered modes
    // (the Feed drops the read tab); if its list leaves nothing for this format, fall back
    // to the format's full set rather than trapping the doc.
    const available = editorModes(format, feat.modes);
    // A narrow window (under 900px) edits in one mode - the interactive surface, or plain for
    // plaintext - with no mode tabs (Curtis, 2026-10-08: hiding side-by-side and read-only was
    // meant for the whole narrow mode, but a 400px container query hid them only in a band of
    // window widths). The pick is kept for a wider window.
    const narrowMode =
        narrow &&
        (available.includes('interactive')
            ? 'interactive'
            : available.includes('plain')
              ? 'plain'
              : null);
    const mode =
        narrowMode ||
        (chosenMode && available.includes(chosenMode)
            ? chosenMode
            : available.includes(defaultMode(format))
              ? defaultMode(format)
              : available[0]);

    // Caret restoration for the textarea surfaces: when one (re)appears - a mode switch, or
    // a return to this doc - put the caret back where it last sat in this document, clamped
    // to the current body, focused so it's visibly home. (The interactive surface does the
    // same itself, via LiveMarquee's initialSelection.)
    useEffect(() => {
        if (mode !== 'plain' && mode !== 'side') return;
        const ta = sourceRef.current;
        const at = recallCursor(root, docId);
        if (!ta || !at || !loaded) return;
        const len = ta.value.length;
        // Selection BEFORE focus: browsers scroll a focused textarea to its caret, so this
        // order gets "back where I was" to also mean scrolled there.
        ta.setSelectionRange(Math.min(at.start, len), Math.min(at.end, len));
        ta.focus();
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [mode, loaded && docId]);

    // The textarea surfaces take an asked-for caret too (the interactive one takes it as `caret`).
    useEffect(() => {
        if (!caret || (mode !== 'plain' && mode !== 'side')) return;
        const ta = sourceRef.current;
        if (!ta) return;
        const at = Math.min(caret.at, ta.value.length);
        ta.setSelectionRange(at, Math.min(caret.head ?? at, ta.value.length));
        if (caret.focus) ta.focus();
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [caret && caret.seq]);

    if (status === 'opening' && !loaded) {
        return html`<div class="reader"><p class="null-sub">opening…</p></div>`;
    }
    if (status === 'error' && !loaded) {
        return html`<div class="reader"><p class="form-error">${error}</p></div>`;
    }

    const statusTip = {
        clean: 'Saved — every change is stored',
        dirty: 'Unsaved — your edits will save on their own in a moment',
        saving: 'Saving…',
        error: 'Not saved — the last save failed; it will keep retrying',
        waiting: 'On its way — some words are still arriving from another computer',
        opening: 'Opening…',
    }[status];

    // Side-by-side scroll sync, both directions - the pattern from marquee-react-renderer's
    // own demo ("the honest prototype of the editor we're heading toward"). Forward: the
    // textarea cursor centers the nearest rendered node and outlines it. Reverse: clicking
    // a rendered node puts the cursor on its source span. The echo guard is load-bearing:
    // setSelectionRange fires `select`, which would run the forward sync and yank the very
    // node you clicked out from under you; cleared on a timeout so a `select` that never
    // arrives can't leave it stuck.
    const syncToCursor = () => {
        const handle = previewRef.current;
        const ta = sourceRef.current;
        if (!handle || !ta || echoRef.current) return;
        if (markedRef.current) markedRef.current.classList.remove('editor-cursor-node');
        markedRef.current = null;
        // NEAREST, not "containing": a cursor on the blank line between two paragraphs is
        // contained only by the document, and centering *that* is a trip to nowhere.
        const el = handle.elementNear(ta.selectionStart);
        if (!el) return;
        handle.scrollToSource(ta.selectionStart);
        el.classList.add('editor-cursor-node');
        markedRef.current = el;
    };
    const syncToNode = (_node, span) => {
        const ta = sourceRef.current;
        if (!ta || !span) return;
        echoRef.current = true;
        ta.focus();
        ta.setSelectionRange(span.start, span.end);
        setTimeout(() => {
            echoRef.current = false;
        }, 0);
        if (markedRef.current) markedRef.current.classList.remove('editor-cursor-node');
        markedRef.current = null;
        rememberCursor(root, docId, span.start, span.end);
    };

    // Every caret movement in the textarea is noted (and forwards to the scroll sync);
    // restoration happens when a textarea surface (re)appears - a mode switch or a return
    // to this doc - clamped to the current body, focused so the caret is visibly home.
    const noteCaret = (e) => {
        rememberCursor(root, docId, e.currentTarget.selectionStart, e.currentTarget.selectionEnd);
        syncToCursor();
    };

    // The rendered document, shared by side-by-side and read-only (doc/marqueebody.js owns the
    // parse gate). The side pane wants the parse ERROR - you are editing, so the reason is the
    // useful thing - while read-only degrades to the source with an apology.
    const rendered =
        format === 'marquee' && (mode === 'side' || mode === 'read')
            ? html`<${MarqueeBody}
                  source=${body}
                  profile=${tlProfile}
                  handle=${previewRef}
                  onNodeClick=${syncToNode}
                  onUnparsable=${mode === 'read' ? marqueeApology : parseError}
              />`
            : null;

    const sourcePane = html`<textarea
        class="editor-body jag-field"
        ref=${sourceRef}
        value=${body}
        onInput=${(e) => {
            setBody(e.currentTarget.value);
            touched();
        }}
        onPaste=${(e) => {
            // Pasted absolute self-URLs land in their portable relative form (the interactive
            // surface does the same via CodeMirror's clipboard filter). Text only, and only
            // when the transform changes something - file pastes and ordinary text fall
            // through untouched, so the upload capture upstream still gets its turn.
            const text = e.clipboardData && e.clipboardData.getData('text/plain');
            if (!text) return;
            const fixed =
                pastedPicture(text, window.location.origin) ||
                stripSelfOrigin(text, window.location.origin);
            if (fixed === text) return;
            e.preventDefault();
            const ta = e.currentTarget;
            ta.setRangeText(fixed, ta.selectionStart, ta.selectionEnd, 'end');
            setBody(ta.value);
            touched();
        }}
        onBlur=${save}
        onSelect=${noteCaret}
        onClick=${noteCaret}
        onKeyUp=${noteCaret}
        spellcheck="true"
    ></textarea>`;

    // Which surface you write on. Five cases, read as five early returns rather than a nested
    // ternary: the waiting room preempts everything (there are no words to edit yet), then the
    // mode, and a mode the format cannot honour falls through to the plain textarea. That last
    // fall-through is why this is not a switch - `interactive` and `side` are marquee-only, and
    // clamping them here means the mode tabs never have to.
    const writingSurface = () => {
        if (status === 'waiting') {
            return html`<div class="editor-waiting">
                <p class="null-sub">
                    <span class="waiting-dot"></span> Some of this document's words are still on
                    their way from another computer. They'll appear here on their own - nothing is
                    lost.
                </p>
            </div>`;
        }
        if (mode === 'read') {
            return format === 'marquee'
                ? rendered
                : html`<pre class="reader-plain jag-line">${body}</pre>`;
        }
        if (mode === 'interactive' && format === 'marquee') {
            return html`<${LiveMarquee}
                body=${body}
                profile=${liveProfile}
                completions=${[
                    emojiCompletions,
                    linkCompletions(root, bucket),
                    mediaCompletions(root, bucket),
                    mentionSource,
                    blockCompletions,
                ]}
                initialSelection=${recallCursor(root, docId)}
                caret=${caret}
                vim=${vim}
                onCursor=${(start, end, ranges) => rememberCursor(root, docId, start, end, ranges)}
                onInput=${(text) => {
                    setBody(text);
                    touched();
                }}
                onBlur=${save}
                vimCommands=${{
                    save,
                    quit: async () => {
                        await save();
                        loc.route(LAUNCHER);
                    },
                    rename: (params) => {
                        const name = (params && params.argString ? params.argString : '').trim();
                        if (!name) return;
                        setTitle(name);
                        touched();
                        relabel(name);
                    },
                    newNote: onNew,
                    open: (params) => {
                        const name = (params && params.argString ? params.argString : '').trim();
                        // `:e!` (reload, discarding) arrives as `:e` with a "!" - left out, not a
                        // note called "!".
                        if (name && !name.startsWith('!') && onOpen) onOpen(name);
                    },
                    side: available.includes('side') ? () => pickMode('side') : undefined,
                    next: nav && nav.next ? () => nav.go(nav.next) : undefined,
                    prev: nav && nav.prev ? () => nav.go(nav.prev) : undefined,
                }}
            />`;
        }
        if (mode === 'side' && format === 'marquee') {
            return html`<div class="editor-side">
                <div class="editor-side-source">${sourcePane}</div>
                <div class="editor-side-preview jag-line"><div class="editor-side-scroll">${rendered}</div></div>
            </div>`;
        }
        return sourcePane;
    };

    // Whether there is a publish bar at all (see PublishBar: nothing for a private document without
    // Social), so a narrow window offers its chip only when it summons something.
    // A note that is this server's additions to its terms (frontmatter.js) has its own bar instead.
    const frontKind = frontMatterOf(row);
    const hasPublishBar =
        feat.publish && (!!book || !!frontKind || standing !== 'private' || social);

    // The text helpers (doc/texthelpers.js, plans/TEXT_HELPERS.md): a rule of pure/markuphelp.js
    // applied to the words and the selection, the answer written back to whichever surface shows
    // as ONE edit the surface's own undo takes back - the interactive one through the body it syncs
    // as a change of its own; a textarea through `insertText`, which the browser's undo records
    // (a value set outright would wipe it) - and the styled words left selected.
    const helpWith = (rule) => {
        const sel = recallCursor(root, docId) || { start: body.length, end: body.length };
        // Several selections (a vim visual block, a row each): the rule on each, as one change.
        const many =
            mode === 'interactive' && sel.ranges && sel.ranges.length > 1 ? sel.ranges : null;
        if (many) {
            const out = applyEach(body, many, rule);
            if (out.source === body) return;
            setBody(out.source);
            touched();
            const [first] = out.ranges;
            setCaret((c) => ({
                at: first.from,
                head: first.to,
                ranges: out.ranges,
                focus: true,
                seq: (c ? c.seq : 0) + 1,
            }));
            return;
        }
        const from = Math.min(sel.start, sel.end);
        const to = Math.max(sel.start, sel.end);
        const out = rule(body, Math.min(from, body.length), Math.min(to, body.length));
        if (out.source === body && out.from === from && out.to === to) return;
        const ta = mode === 'plain' || mode === 'side' ? sourceRef.current : null;
        if (ta) {
            ta.focus();
            const change = smallestChange(ta.value, out.source);
            ta.setSelectionRange(change.from, change.to);
            const typed =
                document.execCommand && document.execCommand('insertText', false, change.insert);
            if (!typed || ta.value !== out.source) ta.value = out.source;
            setBody(out.source);
            touched();
            ta.setSelectionRange(out.from, out.to);
            rememberCursor(root, docId, out.from, out.to);
            return;
        }
        setBody(out.source);
        touched();
        placeCursor(out.from, { head: out.to, focus: true });
    };

    // The writing tools (Curtis, 2026-10-10): a row of their own, right of the mode tabs, out of the
    // header's deck - upload, a picture, the format, and help with Marquee. They are rich text's, so
    // a plaintext document has only the way back to Marquee, and read-only - nothing to edit - none.
    const marquee = format === 'marquee';
    const formatChip =
        feat.format &&
        html`<${Chip}
            icon=${marquee ? Icons.formatPlain : Icons.formatMarquee}
            word=${marquee ? t('chips.to-plain', 'plain') : t('chips.to-marquee', 'marquee')}
            title=${
                marquee
                    ? t('doc.editor.convert-to-plaintext', 'convert this document to plaintext')
                    : t('doc.editor.convert-to-marquee', 'convert this document to Marquee')
            }
            onClick=${() => {
                setFormat(marquee ? 'plaintext' : 'marquee');
                touched();
            }}
        />`;
    const tools =
        mode === 'read'
            ? html`<${Teleprompter} key=${docId} root=${root} />`
            : !marquee
              ? formatChip
              : html`
                  ${
                      canUpload &&
                      html`<${Chip}
                          icon=${Icons.upload}
                          word=${t('chips.upload', 'upload')}
                          title=${t('doc.editor.upload-a-file', 'upload a file into this document (dropping or pasting one works too)')}
                          onClick=${pickFiles}
                      />`
                  }
                  <${Chip}
                      icon=${Icons.addImage}
                      word=${t('chips.image', 'image')}
                      title=${t('doc.editor.insert-an-image', 'insert an image from your pictures and drawings')}
                      onClick=${() => setPicking(true)}
                  />
                  ${
                      videos &&
                      html`<${Chip}
                          icon=${Icons.mediaVideo}
                          word=${t('chips.video', 'video')}
                          title=${t('doc.editor.insert-a-video', 'insert one of your videos')}
                          onClick=${() => setPickingVideo(true)}
                      />`
                  }
                  <${TextHelpers}
                      onSpan=${(open) => helpWith((s, a, b) => applySpan(s, a, b, open))}
                      onLink=${(address) => helpWith((s, a, b) => applyLink(s, a, b, address))}
                      onBlock=${(block) => helpWith((s, a, b) => applyBlock(s, a, b, block))}
                  />
                  ${formatChip}
                  <${Chip}
                      icon=${Icons.help}
                      word=${t('chips.help', 'help')}
                      title=${t('doc.editor.marquee-help', "Marquee's own guide: links, pictures, tables and the rest")}
                      href="https://marquee.cube-drone.com/"
                  />
              `;
    const showTabs = available.length > 1 && !narrow;

    // Tags, date & description. In the deck on a wide window; folded, a chip of its own beside
    // "file" and "edit" rather than inside "file" (Curtis, 2026-11-25: "I think tags deserves to be
    // a top-level thing, here").
    const tagsChip = html`<span class="editor-meta-anchor" ref=${metaChipRef}>
        <${Chip}
            icon=${Icons.tag} word=${t('chips.tags', 'tags')}
            on=${showMeta}
            title="tags, date & description"
            onClick=${() => setShowMeta((v) => !v)}
        />
    </span>`;

    // The chips, the whole deck (Curtis, 2026-10-08): a row on a wide window, and behind one
    // menu chip on a narrow one, where the row never fit (below).
    const deck = html`
                    ${/* Trash is always the leftmost chip, on every row (Curtis, 2026-09-27). */ ''}
                    ${
                        onDeleted &&
                        standing !== 'public' &&
                        html`<${Chip}
                        icon=${Icons.trash} word=${t('chips.delete', 'delete')}
                        modifier="chip-delete"
                        title=${t('editor.delete-title', 'This removes the document from every list, but its history is kept.')}
                        onClick=${remove}
                    />`
                    }
                    <${Chip}
                        icon=${Icons.copy} word=${t('chips.copy', 'copy')}
                        title=${t('doc.editor.copy-into-private-notes', 'copy this note into another bucket')}
                        onClick=${() => setCopying(true)}
                    />
                    ${
                        loaded.diverged &&
                        (loaded.resolution === 'conflict'
                            ? html`<${Chip}
                              icon=${Icons.conflict} word=${t('chips.conflict', 'conflict')}
                              modifier="chip-diverged"
                              title="Conflict — edited in the same place on two computers; tidy the versions below and save to settle it"
                          />`
                            : html`<${Chip}
                              icon=${Icons.merged} word=${t('chips.merged', 'merged')}
                              modifier="chip-merged"
                              title="Merged — changes from two computers woven together cleanly; your next save seals the weave"
                          />`)
                    }
                    ${
                        /* The document's address (2026-09-28): a `/ringtome/…/doc/` link - pasted into
                        another document it unfolds as this one for you, and says "private" to anyone
                        else until it is published. */ ''
                    }
                    <${CopyLinkChip} path=${docHref(root, docId)} />
                    <${Chip}
                        modifier=${status === 'error' ? 'chip-diverged' : null}
                        title=${statusTip}
                        word=${status === 'clean' ? t('chips.saved', 'saved') : status === 'error' ? t('chips.not-saved', 'unsaved') : t('chips.saving', 'saving')}
                    >
                        ${
                            status === 'clean'
                                ? html`<${Icons.saved} />`
                                : status === 'error'
                                  ? html`<${Icons.warn} />`
                                  : html`<span class="status-spin"><${Icons.spinner} /></span>`
                        }
                    </${Chip}>
                    ${fold ? null : tagsChip}

                    ${
                        feat.pin &&
                        html`<${Chip}
                        icon=${Icons.pin}
                        word=${row && row.pinned ? t('chips.unpin', 'unpin') : t('chips.pin', 'pin')}
                        modifier=${row && row.pinned ? 'chip-pinned' : null}
                        title=${
                            row && row.pinned
                                ? 'Pinned — click to unpin it from the top of the list'
                                : 'Not pinned — click to pin it to the top of the list'
                        }
                        onClick=${() => togglePin(row && row.pinned)}
                    />`
                    }
                    <${NavChips} nav=${nav} />
    `;

    return html`
        <div class=${fold && !narrow ? 'reader reader-folded' : 'reader'} onDrop=${catchDrop} onDragOver=${allowFileDrag} onPaste=${catchPaste}>
            <header class="reader-head">
                ${
                    mode === 'read'
                        ? html`<span class="editor-title editor-title-read">${title || 'untitled'}</span>`
                        : html`<input
                          class="editor-title"
                          value=${title}
                          onInput=${(e) => {
                              setTitle(e.currentTarget.value);
                              touched();
                          }}
                          onBlur=${() => {
                              save();
                              relabel();
                          }}
                          placeholder="untitled"
                      />`
                }
                <span class="reader-chips">
                    ${
                        /* The publish bar's chip (Curtis, 2026-10-08: "it can sit next to the
                        'options' button, but it summons the publication options"): wearing the
                        document's standing - private, live, scheduled - as the bar does. Only
                        where there is a bar to summon: PublishBar draws nothing for a private
                        document without Social. */ ''
                    }
                    ${
                        narrow &&
                        hasPublishBar &&
                        html`<${PublishChip}
                            standing=${standing}
                            open=${publishOpen}
                            onClick=${() => setPublishOpen((v) => !v)}
                        />`
                    }
                    ${fold ? menu.chip : deck}
                    ${fold && tools && editMenu.chip}
                    ${fold && tagsChip}
                </span>
                ${
                    /* Open, the deck is a full-width line of the header, under the title: within the
                    editor's own column, so nothing beside it - a narrow window's tab strip - can lie
                    over it (2026-10-08: dropped from the chip, it spread under the tabs). */ ''
                }
                ${menu.panel(deck)}
                ${tools && editMenu.panel(tools)}
                ${
                    copying &&
                    html`<${CopyIntoModal}
                    current=${{ root }}
                    source=${{ author: root, doc_id: docId, private: true }}
                    onClose=${() => setCopying(false)}
                />`
                }
                ${
                    picking &&
                    html`<${ImagePickModal}
                    root=${root}
                    drawings=${true}
                    DrawingThumb=${DrawingThumb}
                    heading=${t('doc.editor.insert-an-image-heading', 'insert an image')}
                    onPick=${insertPicked}
                    onClose=${() => setPicking(false)}
                />`
                }
                ${
                    pickingVideo &&
                    html`<${ImagePickModal}
                    root=${root}
                    videos=${true}
                    heading=${t('doc.editor.insert-a-video-heading', 'insert a video')}
                    onPick=${insertPicked}
                    onClose=${() => setPickingVideo(false)}
                />`
                }
                ${
                    showMeta &&
                    html`<div class="editor-meta jag-line" ref=${metaPanelRef}>
                    <${Annotations} root=${root} docId=${docId} features=${feat} />
                </div>`
                }
            </header>
            ${
                feat.publish &&
                book &&
                (!narrow || publishOpen) &&
                (() => {
                    // Inside a book (PROJECT_PLAN's Books, ruling 6) the bar speaks for the page's standing
                    // against the last rollout, not its own publication.
                    const page = pageStanding(row, book.hiddenDocs, book.hidden);
                    const hiddenHere = book.hidden.has(`doc:${docId}`);
                    return html`<div class=${page === 'hidden' ? 'publish-bar publish-bar-private' : page === 'current' ? 'publish-bar publish-bar-public' : 'publish-bar publish-bar-scheduled'}>
                    <span class="publish-bar-standing">
                        <${Icons.book} />
                        ${t('doc.editor.part-of-the-book', 'part of the book {bucket}', { bucket: book.bucket })}
                        ${' - '}
                        ${
                            page === 'hidden'
                                ? t('doc.editor.hidden-from-it', 'hidden from it')
                                : page === 'new'
                                  ? t(
                                        'doc.tree.new-since-the-last-rollout',
                                        'new since the last rollout',
                                    )
                                  : page === 'changed'
                                    ? t(
                                          'doc.tree.changed-since-the-last-rollout',
                                          'changed since the last rollout',
                                      )
                                    : t('doc.editor.as-published', 'as published')
                        }
                    </span>
                    <span class="publish-bar-acts">
                        <label class="publish-bar-wish" title=${t('doc.editor.a-hidden-page-never-publishes', "hidden pages aren't published with the book")}>
                            <input type="checkbox" checked=${hiddenHere} onChange=${(e) => book.mark(`doc:${docId}`, e.currentTarget.checked)} />
                            ${t('doc.editor.hide-from-the-book', 'hide from the book')}
                        </label>
                        <button class="publish-bar-update jag-line" disabled=${true} title=${t('doc.editor.the-book-rolls-out-from', 'publish from the Publish column')}>
                            <${Icons.update} /> ${t('doc.editor.publish-the-changes', 'publish the changes')}
                        </button>
                    </span>
                </div>`;
                })()
            }
            ${
                feat.publish &&
                !book &&
                frontKind &&
                (!narrow || publishOpen) &&
                html`<${FrontMatterBar} root=${root} docId=${docId} kind=${frontKind} prepare=${prepare} />`
            }
            ${
                feat.publish &&
                !book &&
                !frontKind &&
                (!narrow || publishOpen) &&
                html`<${PublishBar}
                root=${root}
                docId=${docId}
                row=${row}
                prepare=${prepare}
                differs=${differs}
                diffHref=${`${docHref(root, docId)}/diff`}
                onPublished=${() => setHeadPoll((n) => n + 1)}
                mentions=${true}
            />`
            }
            ${
                (showTabs || (tools && !fold)) &&
                html`<div class="editor-tabs">
                ${
                    showTabs &&
                    available.map(
                        (m) => html`<button
                        key=${m}
                        class=${mode === m ? 'tab jag-line-top active' : 'tab jag-line-top'}
                        title=${MODES[m]}
                        onClick=${() => pickMode(m)}
                    ><${MODE_ICONS[m]} /></button>`,
                    )
                }
                ${tools && !fold && html`<span class="editor-tools">${tools}</span>`}
            </div>`
            }
            ${status === 'error' && html`<p class="form-error">${error}</p>`}
            ${uploadNote && html`<p class="form-error">${uploadNote}</p>`}
            ${writingSurface()}
            ${
                /* A host's own footer (the Feed composer's Post button): a render-prop so the
                host can flush the save and take the confirmed words - the editor owns the
                session, the host owns what happens at the end. */ ''
            }
            ${foot && foot({ save, status, body, title })}
            ${uploadExtras}
        </div>
    `;
};
