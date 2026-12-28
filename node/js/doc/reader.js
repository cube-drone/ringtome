// The right-hand column of every documents app: one document, shown or edited.
//
// Text opens the Editor (the reader half lives inside it - a clean document is just an editor you
// haven't typed in); media and unknown formats stay read-only in the Reader below, so an uploaded
// image or video renders instead of landing in a text editor that cannot hold it.
//
// The Reader's own read-only-ness is about the BYTES. The record around them is still editable: the
// title (via the media-safe retitle route, a new version reusing the head's blobs) and the
// annotations (tags, date, description - version-independent by design).
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';

import { api } from '../net.js';
import { openMirror, useLive, optimisticDoc } from '../mirror.js';
import { useDocDetail } from './detail.js';
import { lastRow } from './docapp.js';
import { Chip, NavChips, useChipMenu } from './chips.js';
import { MarqueeBody } from './marqueebody.js';
import { decoratedBodyUrl, FileDropper, PendingUpload, isLanding } from './upload.js';
import { Editor } from './editor.js';
import { Annotations } from './annotations.js';
import { SoundTags } from './soundtags.js';
import { useTurbolinks } from './turbolinks.js';
import { docHref, shareUrl, writeClipboard } from '../links.js';
import { featuresOf } from '../pure/apps.js';
import { Icons } from '../icons.js';
import { t } from '../i18n.js';
import { askYes } from '../modal.js';
import { CopyIntoModal } from '../copyinto.js';
import { DrawingSurface } from './drawing.js';
import { useStorage } from '../storage.js';
import { useGatedFeatures, useOwns } from '../unlocks.js';
import { FilePlayer } from '../player.js';
import { ownRow } from '../pure/amp.js';
import { sizeLabel } from '../pure/backups.js';
import { toast } from '../toasts.js';

const html = htm.bind(h);

// The reader: read-only display of one document's resolved current state. `body` arrives
// synthesized by the node (single head, clean merge, or the conflict presented inline - the
// editor-is-the-merge-tool doctrine means a reader just... shows it).
const Reader = ({ root, docId, onDeleted, nav, features }) => {
    const feat = useGatedFeatures(root, features || featuresOf());
    const [copying, setCopying] = useState(false); // copy into private notes (2026-09-08)
    // The shared read-only loader (doc/detail.js). Write failures below get their own state; the
    // header shows whichever error is live.
    const { doc, error: loadError } = useDocDetail(root, docId);
    // What this file takes, beside its format (Curtis, 2026-10-02): the persona's storage answer,
    // shared with the files browser (storage.js).
    const storage = useStorage(root);
    const bytes = storage && storage.docs ? storage.docs[docId] : 0;
    const [writeError, setWriteError] = useState(null);
    const error = loadError || writeError;
    // The record around a read-only BODY is still editable: the title (via the media-safe
    // retitle route - a new version reusing the head's blobs) and the annotations (tags, date,
    // description - version-independent by design). "Read-only" is about the bytes, not the
    // filing.
    const [title, setTitle] = useState('');
    const hydrated = useRef(false); // the body-retry loop refetches; hydrate the input ONCE
    const [showMeta, setShowMeta] = useState(false);
    const [linkCopied, setLinkCopied] = useState(false);
    // A narrow window's chips sit behind one menu chip, as the editor's and the drawing's do (Curtis,
    // 2026-10-08: the file page's row was the same crowd); doc/chips.js `useChipMenu`.
    const menu = useChipMenu();
    // For a MEDIA document the useful link is the file itself: the decorated byte URL pastes
    // straight into `![](…)` and renders (the cozy document address never can - the embed
    // sniff needs the extension). A text document copies its address (2026-09-28): a
    // `/ringtome/…/doc/` link, which unfolds wherever it is pasted in the app.
    const isMedia = doc && doc.format !== 'marquee' && doc.format !== 'plaintext';
    const copyLink = async () => {
        const p = isMedia
            ? decoratedBodyUrl(
                  root,
                  docId,
                  doc.format,
                  doc.title,
                  !!(doc.media && doc.media.animation),
              )
            : await shareUrl(docHref(root, docId));
        if (!p) return;
        try {
            await writeClipboard(p);
        } catch {
            return;
        }
        setLinkCopied(true);
        setTimeout(() => setLinkCopied(false), 1600);
    };
    const saveTitle = async () => {
        if (!doc || doc.builtin || title === (doc.title || '')) return;
        try {
            // Every list says the new title at once (pure/optimistic.js).
            await optimisticDoc(
                root,
                docId,
                (r) => r && { ...r, title },
                (r) => !!r && r.title === title,
                () =>
                    api(`/api/identity/${root}/docs/${docId}/title`, {
                        method: 'PATCH',
                        body: JSON.stringify({ title }),
                    }),
            );
        } catch (e) {
            setWriteError(e.message);
        }
    };
    useEffect(() => {
        if (doc && !hydrated.current) {
            hydrated.current = true;
            setTitle(doc.title || '');
        }
    }, [doc]);
    const tlProfile = useTurbolinks(doc?.body ?? '', doc?.format);
    // Pin state rides the mirror row (not the doc detail), so read it live from there.
    const row = useLive(() => (docId ? openMirror(root).docs.get(docId) : null), [root, docId]);
    const pinned = !!(row && row.pinned);
    // With hrseAmp unlocked, a sound plays in its player, the one the whole app shares.
    const hasAmp = useOwns('music');

    const togglePin = async () => {
        try {
            await optimisticDoc(
                root,
                docId,
                (r) => r && { ...r, pinned: !pinned },
                (r) => !!r && !!r.pinned === !pinned,
                () =>
                    api(`/api/identity/${root}/docs/${docId}/pin`, {
                        method: pinned ? 'DELETE' : 'PUT',
                    }),
            );
        } catch (e) {
            setWriteError(e.message);
        }
    };

    const remove = async () => {
        if (
            !(await askYes({
                title: t('doc.delete-title', 'delete the document'),
                body: t(
                    'doc.delete-this-document',
                    'Whoa there, delete this document? It leaves the list right away.',
                ),
                yes: t('amp.delete-it', 'delete it'),
                danger: true,
            }))
        )
            return;
        // Leave at once, as the editor does (doc/session.js): a refusal comes back said out loud,
        // with the document in the list again.
        const going = optimisticDoc(
            root,
            docId,
            () => null,
            (r) => !r,
            () => api(`/api/identity/${root}/docs/${docId}`, { method: 'DELETE' }),
        );
        onDeleted && onDeleted();
        try {
            await going;
        } catch (e) {
            toast(
                t('buckets.couldnt-delete-it', "couldn't delete it: {message}", {
                    message: e.message,
                }),
                { kind: 'error' },
            );
        }
    };

    // A fresh document: re-hydrate the title input from the new detail and close the meta panel.
    useEffect(() => {
        hydrated.current = false;
        setTitle('');
        setShowMeta(false);
        setWriteError(null);
    }, [root, docId]);

    if (!docId) {
        return html`<div class="reader reader-empty">
            <p class="null-sub">${t('doc.reader.pick-something-on-the-left', 'pick something on the left, or make something new.')}</p>
        </div>`;
    }
    if (error) return html`<div class="reader"><p class="form-error">${error}</p></div>`;
    if (!doc)
        return html`<div class="reader"><p class="null-sub">${t('doc.reader.opening', 'opening…')}</p></div>`;

    // The DECORATED byte URL, not the bare /body: right-click -> "copy image address" on the
    // rendered media must yield a URL that re-embeds when pasted into a document, and the
    // embed sniff reads the extension (upload.js, decoratedBodyUrl).
    const mediaUrl = decoratedBodyUrl(
        root,
        docId,
        doc.format,
        doc.title,
        !!(doc.media && doc.media.animation),
    );
    let body;
    if (doc.format === 'plaintext') {
        body = html`<pre class="reader-plain jag-line">${doc.body ?? t('doc.reader.body-not-on-this-computer', '(body not on this computer yet)')}</pre>`;
    } else if (doc.format === 'marquee') {
        body =
            doc.body == null
                ? html`<p class="null-sub">${t('doc.reader.body-not-on-this-computer', '(body not on this computer yet)')}</p>`
                : html`<${MarqueeBody} source=${doc.body} profile=${tlProfile} />`;
    } else if (doc.format === 'avif' || doc.format === 'apng') {
        body = html`<img class="reader-media" src=${mediaUrl} alt=${doc.title} />`;
    } else if (doc.format === 'webm') {
        body = html`<video class="reader-media" controls src=${mediaUrl}></video>`;
    } else if (doc.format === 'opus') {
        // The player the whole width, for the most room to seek in; under it, the sound's own
        // fields (Curtis, 2026-10-11).
        body = html`<div class="reader-sound">
            ${
                hasAmp && row
                    ? html`<${FilePlayer} row=${ownRow(row, root)} />`
                    : html`<audio class="reader-sound-player" controls src=${mediaUrl}></audio>`
            }
            <hr class="reader-sound-rule" />
            <${SoundTags} root=${root} docId=${docId} readOnly=${!!doc.builtin} />
        </div>`;
    } else {
        body = html`<p class="null-sub">${t('doc.reader.a-document---no-reader', "(there's no reader for {format} documents yet)", { format: doc.format })}</p>`;
    }

    // The row of chips: in the header on a wide window, behind the menu chip on a narrow one.
    const deck = html`
                    ${/* Trash is always the leftmost chip, on every row (Curtis, 2026-09-27). */ ''}
                    ${
                        onDeleted &&
                        !doc.builtin &&
                        html`<${Chip}
                        icon=${Icons.trash} word=${t('chips.delete', 'delete')}
                        modifier="chip-delete"
                        title=${t('doc.reader.delete-removes-this-document-from', 'delete')}
                        onClick=${remove}
                    />`
                    }
                    ${
                        !doc.builtin &&
                        html`<${Chip}
                        icon=${Icons.copy} word=${t('chips.copy', 'copy')}
                        title=${t('doc.editor.copy-into-private-notes', 'copy this note into another bucket')}
                        onClick=${() => setCopying(true)}
                    />`
                    }
                    ${
                        doc.diverged &&
                        (doc.resolution === t('doc.reader.conflict-2', 'conflict')
                            ? html`<${Chip} modifier="chip-diverged" title=${t('doc.reader.edited-in-the-same-place', 'edited on two computers at once. Both versions are below.')}>${t('doc.reader.conflict', 'conflict')}</${Chip}>`
                            : html`<${Chip} modifier="chip-merged" title=${t('doc.reader.changes-from-two-computers-woven', 'merged from two computers')}>${t('doc.reader.merged', 'merged')}</${Chip}>`)
                    }
                    <${Chip}>${doc.format}</${Chip}>
                    ${
                        bytes > 0 &&
                        html`<${Chip} title=${t('doc.reader.size-title', 'what this file takes: every version of it')}>${sizeLabel(bytes)}</${Chip}>`
                    }
                    ${/* The app's own pictures (builtin.rs, 2026-09-29): nobody's to delete or rename. */ ''}
                    ${doc.builtin && html`<${Chip} title=${t('doc.reader.builtin-title', 'this picture comes with the app, so anyone can use it and nobody can delete it')}>${t('doc.reader.builtin', 'comes with the app')}</${Chip}>`}
                    <${Chip}>${t('doc.reader.read-only', 'read-only')}</${Chip}>
                    <${Chip}
                        icon=${Icons.link}
                        on=${linkCopied}
                        modifier="chip-keeps-menu"
                        word=${linkCopied ? t('chips.copied', 'copied') : t('chips.link', 'link')}
                        title=${
                            linkCopied
                                ? t('doc.reader.copied', 'Copied!')
                                : isMedia
                                  ? t(
                                        'doc.reader.copy-the-files-address-paste',
                                        "copy the file's address",
                                    )
                                  : t(
                                        'doc.reader.copy-a-link-to-this',
                                        'Copy a link to this document (paste it into another document to crosslink)',
                                    )
                        }
                        onClick=${copyLink}
                    />
                    <${Chip}
                        icon=${Icons.tag} word=${t('chips.tags', 'tags')}
                        on=${showMeta}
                        title=${t('doc.drawing.tags', 'tags, date & description')}
                        onClick=${() => setShowMeta((v) => !v)}
                    />
                    ${
                        feat.pin &&
                        html`<${Chip}
                        icon=${Icons.pin}
                        modifier=${pinned ? 'chip-pinned' : null}
                        title=${
                            pinned
                                ? t(
                                      'doc.reader.pinned-click-to-unpin-it',
                                      'Pinned. Click to unpin it from the top of the list',
                                  )
                                : t(
                                      'doc.reader.not-pinned-click-to-pin',
                                      'Not pinned. Click to pin it to the top of the list',
                                  )
                        }
                        onClick=${togglePin}
                    />`
                    }
                    <${NavChips} nav=${nav} />
    `;

    return html`
        <div class="reader reader-file">
            <header class="reader-head">
                <input
                    class="editor-title"
                    value=${title}
                    placeholder=${t('doc.reader.untitled', 'untitled')}
                    readOnly=${!!doc.builtin}
                    onInput=${(e) => setTitle(e.currentTarget.value)}
                    onBlur=${saveTitle}
                />
                <span class="reader-chips">${menu.narrow ? menu.chip : deck}</span>
                ${
                    /* Open, the deck is a full-width line of the header, under the title, as in the
                    editor (doc/editor.js). */ ''
                }
                ${menu.panel(deck)}
                ${
                    copying &&
                    html`<${CopyIntoModal}
                    current=${{ root }}
                    source=${{ author: root, doc_id: docId, private: true }}
                    onClose=${() => setCopying(false)}
                />`
                }
                ${
                    showMeta &&
                    html`<div class="editor-meta jag-line">
                    <${Annotations} root=${root} docId=${docId} />
                </div>`
                }
            </header>
            <div class="reader-scroll">${body}</div>
        </div>
    `;
};

// Text opens in the editor (the reader half lives inside it - a clean doc is just an editor
// you haven't typed in); media and unknown formats stay read-only in the Reader.
// Exported: the wiki mounts this too, so a media page there opens the Reader, not a text editor.
export const RightColumn = ({
    root,
    docId,
    docs,
    features,
    onDeleted,
    nav,
    bucket,
    book,
    dropper = false,
    missing = false,
    onNew,
    onOpen,
    onSelect,
}) => {
    // The document the address named isn't there (2026-10-03): said here, in its notebook, with the
    // list beside it - not on a page of its own.
    if (!docId && missing)
        return html`<div class="reader reader-empty">
            <p class="null-sub">${t('index.not-here', "that isn't here, because it was deleted or hasn't reached this computer yet.")}</p>
        </div>`;
    // Nothing open: hrseFiles offers a place to drop files (`dropper`); the rest say to pick one.
    if (!docId)
        return dropper
            ? html`<${FileDropper} root=${root} onOpen=${onSelect} />`
            : html`<${Reader} root=${root} docId=${null} />`;
    // One just made is in the last read before it is in the list (doc/docapp.js `holdDocToOpen`): a
    // new drawing opens on its canvas, never on a text editor first.
    const row = (docs || []).find((d) => d.doc_id === docId) || lastRow(root, docId);
    // An upload still on its way (doc/upload.js `PendingUpload`): not in the list until its transcode
    // lands, and not the text document the fallback below would open an editor on.
    if (!row && isLanding(docId))
        return html`<${PendingUpload} root=${root} docId=${docId} key=${docId} />`;
    const format = row ? row.format : 'plaintext';
    // A drawing opens on its canvas (DRAWING.md), wherever it is listed - the Drawing app, or Lost &
    // Found - and brings its own tools column.
    if (format === 'drawing') {
        return html`<${DrawingSurface} root=${root} docId=${docId} key=${docId} nav=${nav} onDeleted=${onDeleted} />`;
    }
    if (format === 'plaintext' || format === 'marquee') {
        return html`<${Editor}
            root=${root}
            docId=${docId}
            key=${docId}
            nav=${nav}
            bucket=${bucket}
            book=${book}
            features=${features}
            onDeleted=${onDeleted}
            onNew=${onNew}
            onOpen=${onOpen}
        />`;
    }
    return html`<${Reader}
        root=${root}
        docId=${docId}
        key=${docId}
        nav=${nav}
        bucket=${bucket}
        features=${features}
        onDeleted=${onDeleted}
    />`;
};
