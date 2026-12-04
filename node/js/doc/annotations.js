// The annotations panel: a document's tags, description, and claimed display date - the
// things you can assert about a document without minting a version (NOTES_APP, Annotations).
// Title is a header field and lives in the editor; these are LWW private facts on a separate
// chain (`doc-meta`).
//
// Reads live from the mirror's docs row (which carries `tags` and `fields` - joined onto the
// summary at the stream boundary) and writes through the annotation HTTP routes. Writes echo
// back down the stream within a second or so; until they do, a local overlay keeps the UI
// from lagging its own clicks. Text/date fields are shadow buffers over the mirror value
// (local while dirty, adopt the mirror when clean); tags use an optimistic pending overlay.
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';
import { useLocation } from 'preact-iso';
import { api } from '../net.js';
import { useShadowValue } from '../shadow.js';
import { openMirror, optimisticDoc, useLive } from '../mirror.js';
import { withTagOps, tagOpsSettled } from '../pure/optimistic.js';
import { DISPLAY_DATE_FIELD, splitClaimed, joinClaimed } from '../pure/docdate.js';
import { t } from '../i18n.js';
import { useUnlocked } from '../unlocks.js';
import { MAX_TAG_CHARS, normalTag } from '../pure/annotations.js';
import { appForStyle, appTypeOf, bucketsForApp, RESERVED_STYLE } from '../pure/apps.js';
import { bucketHref, docPlacement } from '../pure/naming.js';
import { docHref } from '../links.js';
import { fileIntoTree, unfileFromTree } from './tree.js';
import { forgetLastDoc } from './docapp.js';
import { toast } from '../toasts.js';

const html = htm.bind(h);

const DESC_DEBOUNCE_MS = 1200;

// A named annotation field as a shadow buffer (shadow.js). An EMPTY value clears the field, since
// an absent value is how LWW says "no longer set" - so the save picks its own verb.
// Exported for the sound's own fields (doc/soundtags.js), whose names have spaces in them.
export function useField(root, docId, field, mirrorValue, { debounceMs } = {}) {
    const url = `/api/identity/${root}/docs/${docId}/annotations/fields/${encodeURIComponent(field)}`;
    return useShadowValue(mirrorValue, {
        debounceMs,
        key: docId,
        save: (value) =>
            value.trim() === ''
                ? api(url, { method: 'DELETE' })
                : api(url, { method: 'PUT', body: JSON.stringify({ value }) }),
    });
}

// The claimed display date is TWO controls over ONE stored field, so the shadow buffer holds the
// stored form and the controls split and rejoin it at the edges - which puts `joinClaimed`'s rule (a
// time without a date is meaningless and clears) in exactly one place. Saves immediately: a date
// picker has no keystrokes to debounce.
function useClaimedDate(root, docId, mirrorValue) {
    const url = `/api/identity/${root}/docs/${docId}/annotations/fields/${DISPLAY_DATE_FIELD}`;
    const shadow = useShadowValue(mirrorValue, {
        key: docId,
        save: (value) =>
            value === ''
                ? api(url, { method: 'DELETE' })
                : api(url, { method: 'PUT', body: JSON.stringify({ value }) }),
    });
    const parts = splitClaimed(shadow.value);
    return {
        date: parts.date,
        time: parts.time,
        onDate: (e) => shadow.set(joinClaimed(e.currentTarget.value, parts.time)),
        onTime: (e) => shadow.set(joinClaimed(parts.date, e.currentTarget.value)),
        flush: shadow.flush,
    };
}

// The panel's parts, each its own component (2026-10-11) so another place can lay them out its own
// way - a sound's list of fields wears the title and tags at its head and the description and date
// at its foot. Each reads the mirror's row itself.

/// The title: a header field, so every save mints a version - saved when the field is left.
export const TitleInput = ({ root, docId }) => {
    const row = useLive(() => openMirror(root).docs.get(docId), [root, docId]);
    // The title as typed, held until it is left (blur or Enter): every save mints a version, so
    // it saves once per edit, never per keystroke. `null` shows the mirror's.
    const mirrorTitle = (row && row.title) || '';
    const [titleDraft, setTitleDraft] = useState(null);
    useEffect(() => setTitleDraft(null), [docId]);
    const saveTitle = async () => {
        const title = titleDraft;
        if (title === null) return;
        setTitleDraft(null);
        if (title === mirrorTitle) return;
        try {
            // Every list says the new title at once (pure/optimistic.js), as the reader's does.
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
        } catch {
            setTitleDraft(title); // kept, so leaving the field again retries
        }
    };

    return html`<input
        class="annot-title jag-field"
        value=${titleDraft ?? mirrorTitle}
        placeholder=${t('doc.annotations.untitled', 'untitled')}
        onInput=${(e) => setTitleDraft(e.currentTarget.value)}
        onBlur=${saveTitle}
        onKeyDown=${(e) => e.key === 'Enter' && e.currentTarget.blur()}
    />`;
};

/// The tags, the media's implicit ones among them unless `showImplicit` is false.
export const TagEditor = ({ root, docId, showImplicit = true }) => {
    // Tagging is bought (plans/UNLOCKS.md, "Reactions, tags & filters"): without it the tags
    // already there show, and none can be added or taken off.
    const tagging = useUnlocked(root, 'tags');
    const row = useLive(() => openMirror(root).docs.get(docId), [root, docId]);
    const mirrorTags = (row && row.tags) || [];
    // "image", "video", "audio": the doc carries them for what it holds, not because anyone
    // said so (Curtis, 2026-10-01) - shown with the others, with nothing to remove.
    const implicitTags = (row && row.implicit) || [];
    const hiddenImplicit = showImplicit ? [] : implicitTags;
    // Tags: render the mirror set, overlaid with in-flight optimistic changes so a click shows
    // immediately. A pending entry clears once the mirror reflects it (echo arrived).
    const [pending, setPending] = useState({}); // tag -> 'adding' | 'removing'
    const [tagInput, setTagInput] = useState('');
    const [tagRefused, setTagRefused] = useState(null);
    const mirrorTagsKey = mirrorTags.join(' ');
    useEffect(() => {
        setPending((p) => {
            let changed = false;
            const next = {};
            for (const [tag, op] of Object.entries(p)) {
                const present = mirrorTags.includes(tag);
                const settled = (op === 'adding' && present) || (op === 'removing' && !present);
                if (settled) changed = true;
                else next[tag] = op;
            }
            return changed ? next : p;
        });
        // Keyed on the joined VALUE, not the array: the mirror hands back a fresh array
        // identity every poll, and re-running this settle pass on identical contents would
        // still be harmless - the key just spares the churn. `mirrorTags` itself is
        // deliberately not a dep for exactly that identity-churn reason.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [mirrorTagsKey]);

    // Insertion order: the mirror already delivers tags oldest-first (the server sorts by LWW
    // stamp), and optimistic adds append at the end - so a new tag lands where you'd expect it,
    // not alphabetically reshuffled.
    const shownTags = [
        ...mirrorTags.filter((t) => pending[t] !== 'removing' && !hiddenImplicit.includes(t)),
        ...Object.entries(pending)
            .filter(([t, op]) => op === 'adding' && !mirrorTags.includes(t))
            .map(([t]) => t),
    ];

    const tagUrl = (tag) =>
        `/api/identity/${root}/docs/${docId}/annotations/tags/${encodeURIComponent(tag)}`;

    // The mirror's row too, not only this panel (Curtis, 2026-10-02: a tag took a while to show in
    // the list and the tag column): every edit in flight laid over the doc's row at once
    // (pure/optimistic.js), so each reader of the mirror sees it. `ops` holds them all - a second
    // quick tag must not lay its row without the first - and an op leaves only when the SERVER's
    // row says it (in `settled`, which the stream calls with that row), never on the overlay's own
    // echo.
    const ops = useRef({});
    const tagsHeld = (op, tag) => {
        ops.current = { ...ops.current, [tag]: op };
        return optimisticDoc(
            root,
            docId,
            (server) => server && { ...server, tags: withTagOps(server.tags, ops.current) },
            (server) => {
                const have = (server && server.tags) || [];
                const left = {};
                for (const [t, o] of Object.entries(ops.current)) {
                    if (!(o === 'adding' ? have.includes(t) : !have.includes(t))) left[t] = o;
                }
                ops.current = left;
                return tagOpsSettled(have, left);
            },
            () => api(tagUrl(tag), { method: op === 'adding' ? 'PUT' : 'DELETE' }),
        ).catch((e) => {
            const { [tag]: _, ...rest } = ops.current;
            ops.current = rest;
            throw e;
        });
    };

    const addTag = async (raw) => {
        // Trimmed, lowercased and cut at the public tag's cap, so a draft never carries a tag
        // publish would leave behind; an emoji refused in words, so it is not mistaken for a slip
        // (pure/annotations.js `normalTag`, which bulk tagging keeps too).
        const { tag, refused } = normalTag(raw);
        setTagInput('');
        if (refused === 'empty' || shownTags.includes(tag)) return;
        if (refused === 'emoji') {
            setTagRefused(
                t(
                    'doc.annotations.no-reacting-to-your-own',
                    "a reaction is for somebody else's post",
                ),
            );
            return;
        }
        setTagRefused(null);
        setPending((p) => ({ ...p, [tag]: 'adding' }));
        try {
            await tagsHeld('adding', tag);
        } catch {
            setPending((p) => {
                const { [tag]: _, ...rest } = p;
                return rest;
            });
        }
    };
    const removeTag = async (tag) => {
        setPending((p) => ({ ...p, [tag]: 'removing' }));
        try {
            await tagsHeld('removing', tag);
        } catch {
            setPending((p) => {
                const { [tag]: _, ...rest } = p;
                return rest;
            });
        }
    };

    return html`<${TagField}
        tags=${shownTags}
        implicit=${implicitTags}
        editable=${tagging}
        draft=${tagInput}
        onDraft=${(value) => {
            setTagInput(value);
            setTagRefused(null);
        }}
        onAdd=${addTag}
        onRemove=${removeTag}
        refused=${tagRefused}
    />`;
};

/// The tags as every tag editor draws them: chips, each with its × while `editable`, the implicit
/// ones plain, and a "+ tag" box that adds on Enter, a comma or leaving it. Only the drawing - what
/// a tag is and where it goes are the caller's (`TagEditor` writes a document's; the new-chat form
/// holds a room's until the room exists, Curtis 2026-10-23: "different from every other tag
/// interface in our application").
export const TagField = ({
    tags,
    implicit = [],
    editable,
    draft,
    onDraft,
    onAdd,
    onRemove,
    refused,
}) => html`<div class="annot-tags">
    ${
        /* `tag`, never `t`: the map's parameter once shadowed the i18n t(), so the
        remove button's title called the TAG STRING as a function and the whole
        panel threw the moment a tag existed - a new tag never "confirmed"
        (Curtis, 2026-08-29; the strings migration wrapped the literal without
        seeing the shadow). */ ''
    }
    ${tags.map((tag) =>
        implicit.includes(tag)
            ? html`<span
                  class="annot-tag annot-tag-implicit jag-line"
                  key=${tag}
                  title=${t('doc.annotations.tagged-for-what-it-holds', 'tagged for what it holds, so the tag comes and goes with the media')}
              >${tag}</span>`
            : html`<span class="annot-tag jag-line" key=${tag}>
                  ${tag}
                  ${
                      editable &&
                      html`<button
                          type="button"
                          class="annot-tag-x"
                          title=${t('doc.annotations.remove-tag', 'remove tag')}
                          onClick=${() => onRemove(tag)}
                      >×</button>`
                  }
              </span>`,
    )}
    ${
        editable &&
        html`<input
            class="annot-tag-input"
            maxlength=${MAX_TAG_CHARS}
            placeholder=${t('doc.annotations.tag', '+ tag')}
            value=${draft}
            onInput=${(e) => onDraft(e.currentTarget.value)}
            onKeyDown=${(e) => {
                if (e.key === 'Enter' || e.key === ',') {
                    e.preventDefault();
                    onAdd(draft);
                }
            }}
            onBlur=${() => onAdd(draft)}
        />`
    }
    ${refused && html`<span class="annot-tag-refused">${refused}</span>`}
</div>`;

/// The description: a field, saved a beat after the typing stops.
export const DescInput = ({ root, docId }) => {
    const row = useLive(() => openMirror(root).docs.get(docId), [root, docId]);
    const mirrorDesc = (row && row.fields && row.fields.description) || '';
    const desc = useField(root, docId, 'description', mirrorDesc, {
        debounceMs: DESC_DEBOUNCE_MS,
    });
    return html`<textarea
        class="annot-desc jag-field"
        placeholder=${t('doc.annotations.a-short-description-optional', 'a short description (optional)')}
        value=${desc.value}
        onInput=${desc.onInput}
        onBlur=${desc.flush}
        rows="2"
    ></textarea>`;
};

/// The claimed date and its optional time.
export const DateInputs = ({ root, docId }) => {
    const row = useLive(() => openMirror(root).docs.get(docId), [root, docId]);
    const mirrorDate = (row && row.fields && row.fields[DISPLAY_DATE_FIELD]) || '';
    const claimed = useClaimedDate(root, docId, mirrorDate);
    return html`<input
            class="annot-date jag-field"
            type="date"
            value=${claimed.date}
            onInput=${claimed.onDate}
            onBlur=${claimed.flush}
        />
        <input
            class="annot-time jag-field"
            type="time"
            value=${claimed.time}
            onInput=${claimed.onTime}
            onBlur=${claimed.flush}
            disabled=${!claimed.date}
            title=${claimed.date ? t('doc.annotations.time-optional', 'time (optional)') : t('doc.annotations.set-a-date-first', 'set a date first')}
        />`;
};

/// What the date means, for its label's title.
export const dateMeaning = () =>
    t(
        'doc.annotations.the-date-and-time-this',
        'the date and time this document is filed and sorted under. It is your claim, and it is authoritative over the real save date. If you publish it with a future date, nothing goes out until then',
    );

/// The notebook a document is filed in, and a button to move it to another (Curtis, 2026-10-11).
/// A move is between the notebooks of one app - a note to another writing notebook, a drawing to
/// another drawing one - and out of the notebook in view only: a document filed in two keeps the
/// other. Into the new notebook first, then out of the old, so it is never filed nowhere; its
/// tree goes with it. The shell follows on its own, since a document's notebook is read off its
/// row (index.js). Nothing shows for a document in no notebook, or in a reserved one (chat, files),
/// or with nowhere to go.
const NotebookMove = ({ root, docId }) => {
    const loc = useLocation();
    const row = useLive(() => openMirror(root).docs.get(docId), [root, docId]);
    const roster = useLive(() => openMirror(root).buckets.toArray(), [root]);
    const [open, setOpen] = useState(false);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    if (!row || !roster) return null;
    const from = docPlacement(row, roster, loc.query && loc.query.bucket).bucket;
    if (!from || appTypeOf(from, roster) === RESERVED_STYLE) return null;
    const app = appForStyle(appTypeOf(from, roster));
    const held = row.buckets || [];
    const choices = bucketsForApp(app, roster).filter((n) => !held.includes(n));
    if (!choices.length) return null;
    const move = async (to) => {
        setBusy(true);
        setError(null);
        try {
            await api(`/api/identity/${root}/docs/${docId}/buckets/${encodeURIComponent(to)}`, {
                method: 'PUT',
            });
            await api(`/api/identity/${root}/docs/${docId}/buckets/${encodeURIComponent(from)}`, {
                method: 'DELETE',
            });
            // The trees are tidying, not the move: a failure there leaves the document moved.
            await fileIntoTree(root, to, docId).catch(() => {});
            await unfileFromTree(root, from, docId).catch(() => {});
            // You stay where you were (Curtis, 2026-10-11: moving a batch, following each one would
            // wear): a toast says where it went and offers to follow (plans/TOASTS.md).
            // A document open at its own address would follow on its own - the shell reads its
            // notebook off the row (index.js) - so that page goes back to the list it left, with the
            // document forgotten as the list's last one, or the list would open it again.
            toast(t('doc.annotations.moved-to', 'moved to {bucket}', { bucket: to }), {
                action: {
                    label: t('doc.annotations.open-it', 'open it'),
                    href: docHref(root, docId),
                },
            });
            if (loc.path === docHref(root, docId).split('?')[0]) {
                forgetLastDoc(root, docId);
                loc.route(bucketHref(from, roster));
            }
            setOpen(false);
        } catch (e) {
            setError(e.message || String(e));
        }
        setBusy(false);
    };
    // The choices open in the panel itself, not a modal: the panel closes on any press outside it
    // (editor.js, drawing.js), and a modal is rendered at the body - outside - so the press on a
    // notebook closed the panel and took the button away before its click landed.
    return html`<div class="annot-row">
            <label class="annot-label">${t('doc.annotations.notebook', 'notebook')}</label>
            <span class="annot-notebook">${from}</span>
            <button class="annot-move" onClick=${() => setOpen((v) => !v)}>
                ${t('doc.annotations.move', 'move…')}
            </button>
        </div>
        ${
            open &&
            html`<div class="copy-buckets">
                ${choices.map(
                    (name) =>
                        html`<button key=${name} class="copy-bucket" disabled=${busy} onClick=${() => move(name)}>
                            ${name}
                        </button>`,
                )}
                ${error && html`<p class="form-error">${error}</p>`}
            </div>`
        }`;
};

export const Annotations = ({ root, docId, features }) => {
    // Which annotations this app surfaces; absent = show them all (the default app).
    const showDate = !features || features.date !== false;
    const showDesc = !features || features.description !== false;
    // The implicit chips, unless the place says they mean nothing there (a book's title page: the
    // book carries none of them).
    const showImplicit = !features || features.implicit !== false;
    // The title, only where asked (a book's title page, in the Publish column): elsewhere the
    // editor holds it, since a title is a header field and changing it mints a version.
    const showTitle = !!(features && features.title);
    // The notebook and its move, unless the place says otherwise (a book's title page: the page
    // IS the book's, and moving it would leave the book without one).
    const showNotebook = !features || features.notebook !== false;
    return html`
        <div class="annotations">
            ${
                showTitle &&
                html`<div class="annot-row">
                <label class="annot-label">${t('doc.annotations.title', 'title')}</label>
                <${TitleInput} root=${root} docId=${docId} />
            </div>`
            }
            ${
                showDate &&
                html`<div class="annot-row">
                <label class="annot-label" title=${dateMeaning()}>${t('doc.annotations.date', 'date')}</label>
                <${DateInputs} root=${root} docId=${docId} />
            </div>`
            }
            <${TagEditor} root=${root} docId=${docId} showImplicit=${showImplicit} />
            ${showDesc && html`<${DescInput} root=${root} docId=${docId} />`}
            ${showNotebook && html`<${NotebookMove} root=${root} docId=${docId} />`}
        </div>
    `;
};
