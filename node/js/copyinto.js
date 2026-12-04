// Copy into private notes (Curtis, 2026-09-08): any post - yours, anyone's, public, or one
// of your own private notes - becomes a fresh private note in a bucket you pick, or a new
// one. The node does the copying (`POST .../docs/copy`): title, words, format, the
// author's own tags, and the copy chain's provenance; this is the door. One modal for
// every surface - the card's copy button, the editor's and the reader's chips. A copy filed
// in "feed" opens the feed itself (Curtis, 2026-09-08): the feed's drafts have no page of
// their own.
import { h } from 'preact';
import { useState } from 'preact/hooks';
import htm from 'htm';

import { api } from './net.js';
import { t } from './i18n.js';
import { appTypeOf, DEFAULT_STYLE, RESERVED_BUCKETS } from './pure/apps.js';
import { Icons } from './icons.js';
import { Modal } from './modal.js';
import { openMirror, useLive } from './mirror.js';
import { bucketHref } from './pure/naming.js';
import { docHref } from './links.js';
import { fileIntoTree } from './doc/tree.js';

const html = htm.bind(h);

/// The modal: the bucket list, "+ new bucket", and the outcome. `source` is
/// `{ author, doc_id, private }`; `onDone(doc_id, bucket)` after a copy lands.
///
/// `copyWith(bucket, isNew)`, when given, IS the copy - it makes the new document and returns its
/// id - in place of the node's copy door: how a drawing copies into a notebook as a picture of
/// itself (doc/drawing.js) rather than as strokes. `heading` replaces the modal's title.
export const CopyIntoModal = ({ current, source, onClose, onDone, copyWith, heading }) => {
    const root = current.root;
    const roster = useLive(() => openMirror(root).buckets.toArray(), [root]);
    const [fresh, setFresh] = useState('');
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    const [done, setDone] = useState(null); // { doc_id, bucket }
    // Writing notebooks only (Curtis, 2026-09-27): a drawing notebook is Drawing's, and chat and
    // files are reserved for their apps - a copy is a note, and lands where notes live.
    const names = [...new Set((roster || []).map((b) => b.name).filter(Boolean))]
        .filter((n) => appTypeOf(n, roster) === DEFAULT_STYLE)
        .sort((a, b) => a.localeCompare(b));
    // A book copies whole into a FRESH notebook (Curtis, 2026-09-08): no existing bucket
    // is offered, only a name for the new one.
    const book = source.format === 'book';
    const copy = async (bucket, isNew) => {
        const name = (bucket || '').trim();
        if (!name || busy) return;
        // A reserved name is no notebook: a copy filed there could not be found from Writer.
        if (RESERVED_BUCKETS.has(name)) {
            setError(
                t(
                    'copyinto.name-is-reserved',
                    '"{name}" is kept for another app, so choose another name',
                    { name },
                ),
            );
            return;
        }
        setBusy(true);
        setError(null);
        try {
            const docId = copyWith
                ? await copyWith(name, !!isNew)
                : (
                      await api(`/api/identity/${root}/docs/copy`, {
                          method: 'POST',
                          body: JSON.stringify({
                              author: source.author,
                              doc_id: source.doc_id,
                              bucket: name,
                              new: !!isNew,
                              private: !!source.private,
                          }),
                      })
                  ).doc_id;
            // Into the notebook's tree as well as the notebook (2026-09-30), as a new note goes; a book
            // copies into a fresh notebook, whose tree it brings.
            if (!book) await fileIntoTree(root, name, docId).catch(() => {});
            setDone({ doc_id: docId, bucket: name });
            if (onDone) onDone(docId, name);
        } catch (e) {
            setError(e.message || String(e));
        }
        setBusy(false);
    };
    return html`<${Modal} title=${heading || t('copyinto.copy-into-private-notes', 'copy into private notes')} onClose=${onClose}>
        ${
            done
                ? html`<p class="copy-done">
                  ${t('copyinto.copied-into', 'copied into {bucket}', { bucket: done.bucket })}
                  ${' '}<a href=${book || done.bucket === 'feed' ? bucketHref(done.bucket) : docHref(current.root, done.doc_id)}>${t('copyinto.open-the-copy', 'open the copy')}</a>
              </p>`
                : html`<div class="copy-buckets">
                  ${book && html`<p class="null-sub">${t('copyinto.a-book-copies-whole-into', 'a book copies whole into a fresh notebook')}</p>`}
                  ${
                      !book &&
                      names.map(
                          (
                              name,
                          ) => html`<button key=${name} class="copy-bucket" disabled=${busy} onClick=${() => copy(name, false)}>
                          ${name}
                      </button>`,
                      )
                  }
                  <form
                      class="copy-new-bucket"
                      onSubmit=${(e) => {
                          e.preventDefault();
                          copy(fresh, book || !names.includes(fresh.trim()));
                      }}
                  >
                      <input
                          class="copy-new-input"
                          value=${fresh}
                          placeholder=${t('copyinto.plus-new-bucket', '+ new bucket')}
                          onInput=${(e) => setFresh(e.currentTarget.value)}
                      />
                      <button class="copy-bucket" disabled=${busy || !fresh.trim()}>${t('copyinto.copy', 'copy')}</button>
                  </form>
                  ${error && html`<p class="form-error">${error}</p>`}
              </div>`
        }
    <//>`;
};

/// The card's button: the copy icon, opening the modal for this post.
export const CopyButton = ({ item, current }) => {
    const [open, setOpen] = useState(false);
    return html`<button
            class="chip chip-button chip-worded"
            title=${t('copyinto.copy-this-into-your-private', 'copy this into your private notes')}
            onClick=${() => setOpen(true)}
        ><${Icons.copy} /><span class="chip-word">${t('chips.copy', 'copy')}</span></button>
        ${
            open &&
            html`<${CopyIntoModal}
            current=${current}
            source=${{ author: item.author, doc_id: item.doc_id, private: !!item.private_doc, format: item.format }}
            onClose=${() => setOpen(false)}
        />`
        }`;
};
