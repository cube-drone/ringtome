// The image picker (Curtis, 2026-09-27): a modal of every picture in the person's own media,
// newest first, with a title search, a notebook menu and a tag cloud to narrow it. Choosing one
// hands it to `onPick({ doc, format, width, height, title })`. The drawing puts a picture on a
// layer of its own (pure/drawing.js, `addImage`); the profile makes one its picture, and offers
// drawings too (`drawings`, with `DrawingThumb` passed in to show them - this module is the
// drawing's, and cannot import it back). The filtering is pure/imagepick.js.
//
// The video picker is this one, `videos` (Curtis, 2026-11-29: "in the same way that we have an
// image-picker, if we've enabled video encoding, we should have a video picker"): every video of
// yours - gifs that became silent loops too - for a post or a chat, wherever an image picker puts
// a picture into one (the editor and the chat composer; not the drawing, nor a profile's or a
// sound's picture). It has no upload button of its own: a video is encoded in the browser before
// it goes up, which the upload chip beside it already does, progress and all. "Play as a silent
// loop" turns any of them into a gif-like - looping, muted, autoplaying, no controls - for this
// one reference (pure/imagepick.js `playsAsLoop`).
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';

import { Modal } from '../modal.js';
import { openMirror, useLive } from '../mirror.js';
import { pickPictures, isPicture, isVideo, playsAsLoop } from '../pure/imagepick.js';
import { playLength } from '../pure/mediakind.js';
import { api } from '../net.js';
import { togglePick } from '../pure/facets.js';
import { TagFacetRow, narrowTitle } from '../facets.js';
import { useUnlocked } from '../unlocks.js';
import { t } from '../i18n.js';
import { Icons } from '../icons.js';
import { FILES_BUCKET, uploadBinary } from './upload.js';

const html = htm.bind(h);

/// How many pictures show before "show more": a collection in the thousands would otherwise ask
/// for every thumbnail at once.
const PAGE = 120;

/// Upload from this computer (Curtis, 2026-09-29: setting a profile picture on a new site meant
/// uploading somewhere else first). The picture goes up as any upload does, is filed in "files",
/// and - once the node has taken it in - is handed to `onPick` exactly as if it had been clicked
/// in the picker's grid. The picker's button and paste use it, and so does a paste onto a drawing
/// (doc/drawing.js). `upload`: null, or { phase: 'sending' | 'preparing' | 'failed', pct, doc,
/// job, error }; `note` says it in words. A new upload is bought (plans/UNLOCKS.md): `canUpload`.
export function usePictureUpload(root, onPick) {
    const canUpload = useUnlocked(root, 'file-upload');
    const [upload, setUpload] = useState(null);
    const sendFile = async (file) => {
        if (!file) return;
        setUpload({ phase: 'sending', pct: 0 });
        try {
            const res = await uploadBinary(root, file, file.name, (pct) =>
                setUpload((u) => (u ? { ...u, pct } : u)),
            );
            await api(
                `/api/identity/${root}/docs/${res.doc_id}/buckets/${encodeURIComponent(FILES_BUCKET)}`,
                { method: 'PUT' },
            ).catch(() => {});
            setUpload({ phase: 'preparing', doc: res.doc_id, job: res.job_id, title: file.name });
        } catch (e) {
            setUpload({ phase: 'failed', error: e.message });
        }
    };
    // Taken in: the finished picture arrives in the mirror, and it is the pick.
    const waiting = upload && upload.phase === 'preparing' ? upload.doc : null;
    const row = useLive(
        () => (waiting ? openMirror(root).docs.get(waiting) : null),
        [root, waiting],
    );
    useEffect(() => {
        if (!waiting || !row || !row.media) return;
        if (!isPicture(row)) {
            setUpload({
                phase: 'failed',
                error: t(
                    'doc.imagepick.not-a-still',
                    "that isn't a still picture. An animation becomes a video, and this wants a picture",
                ),
            });
            return;
        }
        const title = upload.title;
        setUpload(null);
        onPick({
            doc: row.doc_id,
            format: row.format,
            width: row.media.width,
            height: row.media.height,
            animation: !!row.media.animation,
            title: row.title || title || '',
            description: (row.fields || {}).description || '',
        });
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [row, waiting]);
    // ...or refused: the ingest queue says why.
    useEffect(() => {
        if (!upload || upload.phase !== 'preparing' || !upload.job) return undefined;
        const id = setInterval(async () => {
            const jobs = await api(`/api/identity/${root}/ingest`).catch(() => []);
            const job = (jobs || []).find((j) => j.job_id === upload.job);
            if (job && job.status === 'failed')
                setUpload({
                    phase: 'failed',
                    error:
                        job.error ||
                        t(
                            'doc.imagepick.could-not-take-it-in',
                            "that picture couldn't be taken in",
                        ),
                });
        }, 1500);
        return () => clearInterval(id);
    }, [upload, root]);

    const note = !upload
        ? null
        : upload.phase === 'sending'
          ? t('doc.imagepick.uploading', 'uploading… {pct}%', { pct: upload.pct || 0 })
          : upload.phase === 'preparing'
            ? t('doc.imagepick.preparing', 'preparing the picture…')
            : upload.error;
    const busy = !!upload && upload.phase !== 'failed';
    return { upload, sendFile, busy, note, canUpload, clear: () => setUpload(null) };
}

/// A picture pasted anywhere on the page, while `on`, handed to `take(file)`. Caught on the way
/// down, so the editor or chat beneath never pastes it too; a paste holding no picture - text
/// into a search - passes by untouched.
export function usePastedPicture(on, take) {
    const latest = useRef(take);
    latest.current = take;
    useEffect(() => {
        if (!on) return undefined;
        const onPaste = (e) => {
            const files = (e.clipboardData && e.clipboardData.files) || [];
            const file = Array.from(files).find((f) => f.type.startsWith('image/'));
            if (!file) return;
            e.preventDefault();
            e.stopPropagation();
            latest.current(file);
        };
        window.addEventListener('paste', onPaste, true);
        return () => window.removeEventListener('paste', onPaste, true);
    }, [on]);
}

export const ImagePickModal = ({
    root,
    onPick,
    onClose,
    drawings = false,
    DrawingThumb = null,
    heading = null,
    videos = false,
}) => {
    const docs = useLive(() => openMirror(root).docs.toArray(), [root]);
    const [query, setQuery] = useState('');
    const [bucket, setBucket] = useState('');
    const [tags, setTags] = useState([]);
    const [shown, setShown] = useState(PAGE);
    const [asLoop, setAsLoop] = useState(false);
    const {
        pictures,
        tags: cloud,
        buckets: holding,
    } = pickPictures(docs || [], { query, bucket: bucket || null, tags, drawings, videos });
    // "files" always second, after "every notebook" (Curtis, 2026-09-27) - where uploads land, so the
    // first place to look - wearing a disk rather than a book; then the notebooks holding anything.
    const buckets = [FILES_BUCKET, ...holding.filter((b) => b !== FILES_BUCKET)];
    const narrow = (fn) => (value) => {
        fn(value);
        setShown(PAGE);
    };

    const fileRef = useRef(null);
    const pictureUpload = usePictureUpload(root, onPick);
    const { upload, sendFile, busy, note: uploadNote } = pictureUpload;
    const canUpload = pictureUpload.canUpload && !videos;
    const fileChosen = (e) => {
        const input = e.currentTarget;
        sendFile(input.files && input.files[0]);
        input.value = null; // the same file chosen again is a fresh choice
    };
    // Pasted (Curtis, 2026-10-19): a picture on the clipboard, pasted anywhere while the picker is
    // open, goes up as if it had been chosen.
    usePastedPicture(canUpload && !busy, sendFile);
    const title =
        heading ||
        (videos
            ? t('doc.imagepick.add-a-video', 'add a video')
            : t('doc.imagepick.add-an-image', 'add an image'));
    const noneMatch = videos
        ? t('doc.imagepick.no-videos-match', 'no videos match.')
        : t('doc.imagepick.no-pictures-match', 'no pictures match.');
    const noneYet = videos
        ? t(
              'doc.imagepick.no-videos-yet',
              'there are no videos yet. Upload one with the upload button and it will be here.',
          )
        : t(
              'doc.imagepick.no-pictures-yet',
              'there are no pictures yet. Upload one in any notebook and it will be here.',
          );
    return html`<${Modal} wide=${true} title=${title} onClose=${onClose}>
        <div class="imagepick">
            <div class="imagepick-filters">
                ${
                    canUpload &&
                    html`<button
                    class="imagepick-upload"
                    type="button"
                    disabled=${busy}
                    onClick=${() => fileRef.current && fileRef.current.click()}
                ><${Icons.upload} /> ${t('doc.imagepick.upload-from-this-computer', 'upload from this computer')}</button>`
                }
                <input
                    ref=${fileRef}
                    type="file"
                    accept="image/png,image/jpeg,image/gif,image/webp,image/avif,image/apng,image/bmp,image/tiff"
                    hidden
                    onChange=${fileChosen}
                />
                <input
                    class="imagepick-search"
                    type="search"
                    value=${query}
                    placeholder=${t('doc.imagepick.search-titles', 'search titles')}
                    aria-label=${t('doc.imagepick.search-titles', 'search titles')}
                    onInput=${(e) => narrow(setQuery)(e.currentTarget.value)}
                />
                ${
                    videos &&
                    html`<label class="imagepick-loop">
                    <input
                        type="checkbox"
                        checked=${asLoop}
                        onChange=${(e) => setAsLoop(e.currentTarget.checked)}
                    />
                    ${t('doc.imagepick.play-as-a-silent-loop', 'play as a silent loop')}
                </label>`
                }
            </div>
            ${
                upload &&
                html`<p class=${upload.phase === 'failed' ? 'form-error' : 'null-sub'}>
                ${uploadNote}
            </p>`
            }
                        ${
                            /* The notebooks - sketchbooks too, now that drawings have them (Curtis, 2026-09-27) -
                as a row of their own above the tags: one at a time, or every one. */ ''
                        }
            ${
                buckets.length > 0 &&
                html`<div class="imagepick-buckets" role="group" aria-label=${t('doc.imagepick.notebook', 'notebook')}>
                <button
                    class=${bucket ? 'imagepick-bucket' : 'imagepick-bucket active'}
                    onClick=${() => narrow(setBucket)('')}
                ><${Icons.notebook} /> ${t('doc.imagepick.every-notebook', 'every notebook')}</button>
                ${buckets.map(
                    (b) => html`<button
                        key=${b}
                        class=${bucket === b ? 'imagepick-bucket active' : 'imagepick-bucket'}
                        onClick=${() => narrow(setBucket)(bucket === b ? '' : b)}
                    ><${b === FILES_BUCKET ? Icons.filesBucket : Icons.notebook} /> ${b}</button>`,
                )}
            </div>`
            }
            ${
                /* One line of the commonest, then "more" (facets.js, 2026-10-02): every tag at once
                took the whole picker once an import brought some 250. */ ''
            }
            ${
                cloud.length > 0 &&
                html`<${TagFacetRow}
                label=${t('doc.imagepick.tagged', 'tagged')}
                items=${cloud.map(([value, count]) => ({ value, count }))}
                picked=${tags}
                out=${[]}
                onToggle=${(tag) => narrow(setTags)(togglePick(tags, tag))}
                titleOf=${narrowTitle}
            />`
            }
            ${
                pictures.length === 0
                    ? html`<p class="null-sub">
                      ${(docs || []).some(videos ? isVideo : () => true) ? noneMatch : noneYet}
                  </p>`
                    : html`<ul class="imagepick-grid">
                      ${pictures.slice(0, shown).map(
                          (doc) => html`<li key=${doc.doc_id}>
                              <button
                                  class="imagepick-item"
                                  title=${doc.title || ''}
                                  onClick=${() =>
                                      onPick({
                                          doc: doc.doc_id,
                                          format: doc.format,
                                          width: doc.media ? doc.media.width : null,
                                          height: doc.media ? doc.media.height : null,
                                          animation: videos
                                              ? playsAsLoop(doc, asLoop)
                                              : !!(doc.media && doc.media.animation),
                                          title: doc.title || '',
                                          description: (doc.fields || {}).description || '',
                                      })}
                              >
                                  <span class="imagepick-thumb drawing-floor">
                                      ${
                                          doc.format === 'drawing'
                                              ? DrawingThumb &&
                                                html`<${DrawingThumb} root=${root} doc=${doc} big=${true} />`
                                              : doc.media.has_thumb &&
                                                html`<img src=${`/api/identity/${root}/docs/${doc.doc_id}/thumb?v=${doc.head}`} alt="" loading="lazy" />`
                                      }
                                  </span>
                                  <span class="imagepick-title">${doc.title || t('doc.imagepick.untitled', 'untitled')}</span>
                                  ${
                                      videos &&
                                      html`<span class="imagepick-length">
                                          <${Icons.mediaVideo} />
                                          ${
                                              playsAsLoop(doc, asLoop)
                                                  ? t('doc.imagepick.loop', 'loop')
                                                  : playLength(doc.media.duration_ms)
                                          }
                                      </span>`
                                  }
                              </button>
                          </li>`,
                      )}
                  </ul>`
            }
            ${
                pictures.length > shown &&
                html`<button class="imagepick-more" onClick=${() => setShown((n) => n + PAGE)}>
                ${t('doc.imagepick.show-more', 'show more ({left} left)', { left: pictures.length - shown })}
            </button>`
            }
        </div>
    </${Modal}>`;
};
