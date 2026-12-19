// File upload: the machinery behind the modal, and the capture hook every editing surface uses.
// Each captured File uploads to `POST /docs/binary` (raw bytes, title in the query; XHR because
// fetch has no upload progress), lands a `202 { doc_id, job_id }` - the doc exists
// version-less, quarantined for
// AVIF transcode - and then the modal follows the job through the server's ingest queue
// (`GET /ingest`, polled) to done or failed. While all that happens the file's NAME is
// editable (a PATCH on the queued job - the title is baked into the version at transcode, so
// the server reports honestly when a rename arrives too late) and its TAGS are editable
// immediately (annotations live on the doc-meta chain, version-independent). New docs file
// into the CURRENT bucket the moment their id exists. The in-document side - a placeholder at the
// cursor per file, swapped for the real file reference when the upload lands - is
// `useUploadCapture` at the bottom of this file, shared by the Editor's three doors (chip, drop,
// paste) and the journal's entry editor.
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';

import { api, xhrUpload } from '../net.js';
import { Modal } from '../modal.js';
import { Annotations } from './annotations.js';
import { takeDocDropSwap, SECTION_DRAG, DOC_DRAG } from './crosslink.js';
import { parse } from '@cube-drone/marquee-react-renderer';
import { t } from '../i18n.js';
import { overCapTargets, EMBED_CAP } from '../pure/embedcap.js';
import { Icons } from '../icons.js';
// The in-browser video pre-encoder (the video-ingest spike, now in service): the HOSTILE decode
// happens in the browser's hardened, licensed decoder, and the server only ever sees
// our-encoder bytes - AV1-in-WebM (happy lane) or 320p APNG + Ogg Opus (universal fallback).
import { ingestVideo } from '../../../video-ingest/src/index.js';
import { altLabel, bodyUrlFor, crushedReference, withAlt } from '../pure/mediakind.js';
import { caretThroughSwap } from '../pure/caret.js';
import { FILES_BUCKET } from '../pure/apps.js';
import { useUnlocked } from '../unlocks.js';
import { pooled } from '../pure/dropfiles.js';
import { droppedFiles, pickedFolder } from './dropfiles.js';

const html = htm.bind(h);

/// Bytes as a short human label - "312 B", "4.7 KB", "12.3 MB". Lives here because the upload rows
/// are the only place in the app that shows a byte count.
export function fmtBytes(n) {
    if (!(n >= 0)) return '';
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
    return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

// The two upload lanes, both over net.js's `xhrUpload`: a single blob goes to the plain binary
// route, and the video fallback's frames+audio pair travels as multipart parts. Same progress, same
// 202, same error contract.
const titled = (root, path, title) =>
    `/api/identity/${root}/docs/${path}?title=${encodeURIComponent(title)}`;

export const uploadBinary = (root, file, title, onPct) =>
    xhrUpload(titled(root, 'binary', title), file, onPct);

function uploadVideoParts(root, videoBlob, audioBlob, title, onPct) {
    const parts = new FormData();
    parts.append('video', videoBlob, 'video');
    if (audioBlob) parts.append('audio', audioBlob, 'audio');
    return xhrUpload(titled(root, 'binary/video', title), parts, onPct);
}

/// The queue in human terms: "next up" beats "0 ahead of it".
const queueLabel = (r) =>
    r.queueStatus === 'pending' && r.queuePos != null
        ? r.queuePos === 0
            ? t('upload.next-up-in-the-queue', 'next up in the processing queue…')
            : t(
                  'upload.n-ahead-in-the-queue',
                  'waiting in the processing queue, {n} ahead of it…',
                  {
                      n: r.queuePos,
                  },
              )
        : r.queueStatus === 'pending'
          ? t('upload.waiting-in-the-queue', 'waiting in the processing queue…')
          : t('upload.processing', 'processing…');

/// The documents uploaded in this page's life, by id, from the moment the node hands one back - long
/// before its transcode lands and it reaches the document list. A page asked for one of these that
/// the list doesn't hold yet is an upload on its way, not a text document nobody can find
/// (doc/reader.js `RightColumn`, which shows `PendingUpload` for it).
const landing = new Set();
export const isLanding = (docId) => landing.has(docId);

/// A file's page while the file is still on its way (Curtis, 2026-10-08: opening the file whether or
/// not it has finished, and "if the file isn't ready yet, here would be a good place to show where it
/// is in the file processing queue, a loading spinner, or if all else fails: error text"). It follows
/// the same ingest queue the upload window does; when the transcode lands, the document reaches the
/// list and its page takes this one's place.
export const PendingUpload = ({ root, docId }) => {
    const [job, setJob] = useState(undefined); // undefined: not asked yet; null: not in the queue
    const [asking, setAsking] = useState(null); // why the queue couldn't be asked, if it couldn't
    const failed = !!(job && job.status === 'failed');
    useEffect(() => {
        if (failed) return undefined; // a failure is final: nothing more to ask
        let live = true;
        const ask = async () => {
            try {
                const jobs = await api(`/api/identity/${root}/ingest`);
                if (!live) return;
                setJob(jobs.find((j) => j.doc_id === docId) || null);
                setAsking(null);
            } catch (e) {
                if (live) setAsking(e.message || String(e));
            }
        };
        ask();
        const id = setInterval(ask, 1000);
        return () => {
            live = false;
            clearInterval(id);
        };
    }, [root, docId, failed]);
    const spin = (words) =>
        html`<div class="upload-status"><span class="status-spin"><${Icons.spinner} /></span> ${words}</div>`;
    let status;
    if (failed)
        status = html`<div class="upload-status upload-failed">
            ${job.error || t('doc.upload.processing-failed', 'processing failed')}
        </div>`;
    else if (asking && job === undefined)
        status = html`<div class="upload-status upload-failed">
            ${t('doc.upload.couldnt-ask-the-queue', "couldn't ask where this file is: {error}", { error: asking })}
        </div>`;
    else if (job === undefined) status = spin(t('doc.upload.looking-for-it', 'looking for it…'));
    // Not in the queue, or through it: the document is on its way to the list.
    else if (!job || job.status === 'done')
        status = spin(t('doc.upload.almost-there', 'processed and opening it…'));
    else if (job.status === 'processing')
        status = html`${spin(t('doc.upload.processing', 'processing…'))}
            ${
                job.progress != null &&
                html`<div class="upload-bar jag-line-2">
                <div class="upload-bar-fill" style=${`width: ${job.progress}%`}></div>
            </div>`
            }`;
    else status = spin(queueLabel({ queueStatus: job.status, queuePos: job.position ?? null }));
    return html`<div class="reader reader-empty">
        <div class="upload-pending">
            <span class="file-dropper-icon"><${Icons.upload} /></span>
            ${job && job.title && html`<p class="upload-pending-title">${job.title}</p>`}
            ${status}
        </div>
    </div>`;
};

/// What the description field asks for, by what the file is (Curtis, 2026-10-08: "please provide a
/// detailed description of the image").
const describePrompt = (file) => {
    const type = (file && file.type) || '';
    if (type.startsWith('video/'))
        return t('doc.upload.describe-video', 'please provide a detailed description of the video');
    if (type.startsWith('audio/'))
        return t('doc.upload.describe-audio', 'please provide a detailed description of the sound');
    return t('doc.upload.describe-image', 'please provide a detailed description of the image');
};

/// How many files send at once: enough to keep the line busy, few enough that each bar moves.
const SENDING_AT_ONCE = 3;

const UploadFlow = ({
    root,
    bucket,
    files,
    onClose,
    onUploaded,
    onFailed,
    onIngested,
    // Folded away (FileDropper, after OK): the uploads carry on, said in a line per file still
    // sending rather than in the window.
    hidden = false,
    // What OK does while anything is in flight, in words; the editor's default is below.
    okNote = null,
    // A file's description was saved: (index, docId, text) - the host's cue to respell its alt.
    onDescribed,
}) => {
    // Video is bought apart from pictures and sounds (plans/UNLOCKS.md: experimental, and said so).
    const video = useUnlocked(root, 'video-upload');
    // One row per file. `phase`: waiting -> uploading -> queued -> done | failed (or existing).
    const [rows, setRows] = useState(() =>
        files.map((f) => ({
            file: f,
            name: f.name,
            pct: 0,
            docId: null,
            jobId: null,
            phase: 'uploading',
            queueStatus: 'pending',
            error: null,
            // Its turn to send hasn't come (`SENDING_AT_ONCE`, below).
            waiting: true,
            // The name the server currently holds for this file. A rename is "pending" whenever
            // the input differs from this; it applies wherever the file is in its life - the
            // queued job while pending, the DOCUMENT record once a version exists.
            appliedName: f.name,
            // Its description - the alt text (`describeNow`, below) - as typed.
            description: '',
            tagsOpen: false,
            // Video pre-encode bookkeeping: which lane it took, when the encode began (for the
            // elapsed readout), the intermediary's size, and whether audio had to be dropped.
            lane: null,
            encStart: null,
            outBytes: null,
            audioDropped: false,
        })),
    );
    const patchRow = (i, up) => setRows((rs) => rs.map((r, j) => (j === i ? { ...r, ...up } : r)));
    // The names as they are RIGHT NOW (state is async; async completions need current values).
    const namesRef = useRef(files.map((f) => f.name));
    // The descriptions likewise, and what the node last saved of each.
    const descsRef = useRef(files.map(() => ''));
    const savedDescs = useRef(files.map(() => ''));

    // Save a file's description (Curtis, 2026-10-08): its `description` annotation, which search
    // reads, and - through `onDescribed` - the alt text of the reference its host already wrote.
    // Only once it has an id; typed before then, it is saved as the id arrives.
    const describeNow = async (i, docId) => {
        const text = descsRef.current[i].trim();
        if (!docId || text === savedDescs.current[i]) return;
        const url = `/api/identity/${root}/docs/${docId}/annotations/fields/description`;
        try {
            await (text
                ? api(url, { method: 'PUT', body: JSON.stringify({ value: text }) })
                : api(url, { method: 'DELETE' }));
            savedDescs.current[i] = text;
            onDescribed && onDescribed(i, docId, text);
        } catch (e) {
            patchRow(i, { descError: e.message || String(e) });
        }
    };

    // Apply the row's current name wherever the file is: the queued job (title lands at
    // transcode) or, once processed, the document record itself (the media-safe retitle route).
    // A rename that finds the job already claimed simply waits - the poll applies it on done.
    const renameNow = async (i, row) => {
        const title = namesRef.current[i];
        if (!title || title === row.appliedName) return;
        try {
            if ((row.phase === 'done' || row.phase === 'existing') && row.docId) {
                await api(`/api/identity/${root}/docs/${row.docId}/title`, {
                    method: 'PATCH',
                    body: JSON.stringify({ title }),
                });
                patchRow(i, { appliedName: title });
            } else if (row.jobId) {
                const res = await api(`/api/identity/${root}/ingest/${row.jobId}`, {
                    method: 'PATCH',
                    body: JSON.stringify({ title }),
                });
                if (res.applied) patchRow(i, { appliedName: title });
                // Not applied: the worker already claimed it - the done-transition below
                // retitles the finished document instead. Nothing is lost.
            }
        } catch {
            /* transient; the next blur (or the done transition) retries */
        }
    };

    // What the browser can honestly send: the crush pipeline speaks images, audio, and a few
    // video codecs. Anything else (a PDF, a zip) bounces HERE, kindly, before a byte moves -
    // not at the far end of a full upload.
    const accepted = (file) =>
        /^(image|audio|video)\//.test(file.type || '') ||
        // Some platforms hand over files with no type at all; let the server judge those.
        !file.type;

    // Every upload once, on mount, a few at a time (2026-10-11): a whole album's folder goes up
    // three tracks abreast, the rest waiting their turn, rather than thirty bars standing at nothing
    // behind the browser's own few connections.
    const started = useRef(false);
    useEffect(() => {
        if (started.current) return;
        started.current = true;
        pooled(files, SENDING_AT_ONCE, async (file, i) => {
            patchRow(i, { waiting: false });
            if (/^video\//.test(file.type || '') && !video) {
                patchRow(i, {
                    phase: 'failed',
                    error: t(
                        'doc.upload.video-is-in-the-market',
                        'uploading video is unlocked in the hrseBank™ market',
                    ),
                });
                onFailed && onFailed(i);
                return;
            }
            if (!accepted(file)) {
                patchRow(i, {
                    phase: 'failed',
                    error: `Horse Drawing Tycoon 2 can't store this kind of file yet - images, audio, and some video (this is ${file.type}).`,
                });
                onFailed && onFailed(i); // the host removes this file's in-document placeholder
                return;
            }
            try {
                let res;
                if (/^video\//.test(file.type || '')) {
                    // Video first re-encodes IN THE BROWSER (the video-ingest contract): the
                    // hostile decode happens in the browser's hardened decoder, and the server
                    // receives only the normalized intermediary it can decode in safe Rust.
                    patchRow(i, { phase: 'encoding', encStart: Date.now() });
                    const out = await ingestVideo(file, {
                        onProgress: (pct) => patchRow(i, { encPct: pct }),
                    });
                    patchRow(i, {
                        lane: out.lane,
                        outBytes: out.video.size + (out.audio ? out.audio.size : 0),
                        audioDropped: out.lane === 'frames' && !out.audio,
                        phase: 'uploading',
                    });
                    res =
                        out.lane === 'av1'
                            ? await uploadBinary(root, out.video, namesRef.current[i], (pct) =>
                                  patchRow(i, { pct }),
                              )
                            : await uploadVideoParts(
                                  root,
                                  out.video,
                                  out.audio,
                                  namesRef.current[i],
                                  (pct) => patchRow(i, { pct }),
                              );
                } else {
                    res = await uploadBinary(root, file, namesRef.current[i], (pct) =>
                        patchRow(i, { pct }),
                    );
                }
                // File it into the notebook you're in - membership is doc-meta, so it works the
                // moment the id exists, long before the transcode lands.
                const fileIt = () =>
                    bucket &&
                    api(
                        `/api/identity/${root}/docs/${res.doc_id}/buckets/${encodeURIComponent(bucket)}`,
                        { method: 'PUT' },
                    ).catch(() => {});
                // A file this persona already has (plans/DEDUP.md): the node answers with the
                // document it made of these bytes before, and makes no other. That document is the
                // upload - filed here, embedded where the file was dropped - under the title it
                // already has; a description typed while sending isn't written over its own.
                if (res.status === 'existing') {
                    namesRef.current[i] = res.title;
                    patchRow(i, {
                        docId: res.doc_id,
                        phase: 'existing',
                        name: res.title,
                        appliedName: res.title,
                        pct: 100,
                    });
                    onUploaded && onUploaded(i, file, res.doc_id, res.title);
                    fileIt();
                    if (onIngested) {
                        try {
                            onIngested(
                                i,
                                res.doc_id,
                                await api(`/api/identity/${root}/docs/${res.doc_id}`),
                            );
                        } catch {
                            /* the reference stays as written */
                        }
                    }
                    return;
                }
                landing.add(res.doc_id);
                patchRow(i, { docId: res.doc_id, jobId: res.job_id, phase: 'queued', pct: 100 });
                // The doc_id exists: the host swaps this file's in-document placeholder for
                // the real reference now (the body URL is stable; it self-describes while the
                // transcode is still running).
                onUploaded && onUploaded(i, file, res.doc_id, namesRef.current[i]);
                fileIt();
                // An upload is filed into the NOTEBOOK but never into the tree (Curtis,
                // 2026-09-05: "if we want a media item in the book we can put it in the
                // document"): a picture is not a page. Until then every upload joined the
                // tree as the root's last child, and a book's table of contents grew an
                // "Images" section nobody asked for.
                // A rename typed while the bytes were in flight: apply it to the queued job now.
                if (namesRef.current[i] !== file.name) {
                    renameNow(i, { phase: 'queued', jobId: res.job_id, appliedName: file.name });
                }
                // ...and a description typed while the bytes were in flight.
                describeNow(i, res.doc_id);
            } catch (e) {
                patchRow(i, { phase: 'failed', error: e.message });
                onFailed && onFailed(i); // remove the placeholder; nothing landed
            }
        });
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);

    // Follow the ingest queue while anything is in it. A row crossing to `done` with a rename
    // still unapplied (typed while the worker held the job) retitles the finished document.
    const waiting = rows.some((r) => r.phase === 'queued');
    useEffect(() => {
        if (!waiting) return;
        const id = setInterval(async () => {
            try {
                const jobs = await api(`/api/identity/${root}/ingest`);
                const settle = []; // [i, row] pairs that just finished with a pending rename
                const finished = []; // [i, docId] pairs that just crossed to done
                setRows((rs) =>
                    rs.map((r, i) => {
                        if (r.phase !== 'queued' || !r.jobId) return r;
                        const job = jobs.find((j) => j.job_id === r.jobId);
                        if (!job) return r;
                        if (job.status === 'done') {
                            const doneRow = { ...r, phase: 'done' };
                            if (namesRef.current[i] !== r.appliedName) settle.push([i, doneRow]);
                            if (r.docId) finished.push([i, r.docId]);
                            return doneRow;
                        }
                        if (job.status === 'failed') {
                            return {
                                ...r,
                                phase: 'failed',
                                error: job.error || 'processing failed',
                            };
                        }
                        return {
                            ...r,
                            queueStatus: job.status,
                            queuePos: job.position ?? null,
                            srvPct: job.progress ?? null,
                        };
                    }),
                );
                for (const [i, row] of settle) renameNow(i, row);
                // The crush has spoken: tell the host what the document really is, so the
                // reference it wrote from the MIME guess can be respelled (2026-09-03).
                for (const [i, docId] of finished) {
                    if (!onIngested) break;
                    try {
                        const doc = await api(`/api/identity/${root}/docs/${docId}`);
                        onIngested(i, docId, doc);
                    } catch {
                        /* the picker still knows the truth; the reference stays as written */
                    }
                }
            } catch {
                /* transient; the next tick retries */
            }
        }, 1000);
        return () => clearInterval(id);
        // One poller per waiting-set, deliberately: `renameNow` reads its inputs through refs
        // at call time (behaviorally stable), and listing it would tear down and recreate the
        // interval on every render for nothing.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [waiting, root]);

    // A once-a-second tick while anything is encoding, so the elapsed readout moves.
    const encoding = rows.some((r) => r.phase === 'encoding');
    const [, tickEnc] = useState(0);
    useEffect(() => {
        if (!encoding) return;
        const id = setInterval(() => tickEnc((t) => t + 1), 1000);
        return () => clearInterval(id);
    }, [encoding]);

    const anyInFlight = rows.some(
        (r) => r.phase === 'encoding' || r.phase === 'uploading' || r.phase === 'queued',
    );

    if (hidden) {
        // A line for each file not yet handed to the queue: once one is, its own page says where it
        // is (PendingUpload). A failure stays said here.
        const sending = rows.filter((r) => !r.docId);
        if (!sending.length) return null;
        return html`<div class="upload-inline">
            ${sending.map(
                (r, i) => html`<div class="upload-inline-row" key=${i}>
                    ${
                        r.phase === 'failed'
                            ? html`<div class="upload-status upload-failed">${r.name}: ${r.error}</div>`
                            : r.waiting
                              ? html`<div class="upload-status">${t('doc.upload.waiting-to-send-name', 'waiting to send {name}…', { name: r.name })}</div>`
                              : html`<div class="upload-status">
                                  <span class="status-spin"><${Icons.spinner} /></span>
                                  ${t('doc.upload.sending-name', 'sending {name}…', { name: r.name })}
                              </div>
                              <div class="upload-bar jag-line-2">
                                  <div class="upload-bar-fill" style=${`width: ${r.phase === 'encoding' ? r.encPct || 0 : r.pct}%`}></div>
                              </div>`
                    }
                </div>`,
            )}
        </div>`;
    }

    return html`<${Modal} title="File upload" onClose=${onClose}>
        <div class="upload-rows">
            ${rows.map(
                (r, i) => html`<div class="upload-row" key=${i}>
                    <div class="upload-row-top">
                        <input
                            class="upload-name jag-field"
                            value=${r.name}
                            disabled=${r.phase === 'failed'}
                            title="the file's name"
                            onInput=${(e) => {
                                namesRef.current[i] = e.currentTarget.value;
                                patchRow(i, { name: e.currentTarget.value });
                            }}
                            onBlur=${() => renameNow(i, r)}
                        />
                        <span class="upload-size">
                            ${fmtBytes(r.outBytes != null ? r.outBytes : r.file.size)}
                        </span>
                        <button
                            class="chip chip-button chip-worded"
                            title="tags"
                            disabled=${!r.docId}
                            onClick=${() => patchRow(i, { tagsOpen: !r.tagsOpen })}
                        ><${Icons.tag} /><span class="chip-word">${t('chips.tags', 'tags')}</span></button>
                    </div>
                    <label
                        class="upload-describe"
                        title=${t('doc.upload.describe-title', "read aloud in the picture's place for people who can't see it, and found by search")}
                    >
                        <span class="upload-describe-icon"><${Icons.altText} /></span>
                        <textarea
                            class="upload-describe-text jag-field"
                            rows="2"
                            value=${r.description}
                            disabled=${r.phase === 'failed'}
                            placeholder=${describePrompt(r.file)}
                            onInput=${(e) => {
                                descsRef.current[i] = e.currentTarget.value;
                                patchRow(i, {
                                    description: e.currentTarget.value,
                                    descError: null,
                                });
                            }}
                            onBlur=${() => describeNow(i, r.docId)}
                        ></textarea>
                    </label>
                    ${r.descError && html`<div class="upload-status upload-failed">${r.descError}</div>`}
                    ${
                        r.phase === 'encoding' &&
                        html`<div class="upload-status">
                        <span class="status-spin"><${Icons.spinner} /></span>
                        re-encoding in your browser…
                        ${' '}${Math.max(0, Math.round((Date.now() - r.encStart) / 1000))}s
                        <span class="upload-note">
                            (the encoder runs at about playback speed - a two-minute clip takes
                            about two minutes)
                        </span>
                    </div>
                    ${
                        r.encPct != null &&
                        html`<div class="upload-bar jag-line-2">
                        <div class="upload-bar-fill" style=${`width: ${r.encPct}%`}></div>
                    </div>`
                    }`
                    }
                    ${
                        r.phase === 'uploading' &&
                        (r.waiting
                            ? html`<div class="upload-status">${t('doc.upload.waiting-its-turn', 'waiting its turn…')}</div>`
                            : html`<div class="upload-bar jag-line-2">
                        <div class="upload-bar-fill" style=${`width: ${r.pct}%`}></div>
                    </div>`)
                    }
                    ${
                        r.phase === 'queued' &&
                        html`<div class="upload-status">
                        <span class="status-spin"><${Icons.spinner} /></span>
                        ${queueLabel(r)}
                    </div>
                    ${
                        r.queueStatus === 'processing' &&
                        r.srvPct != null &&
                        html`<div class="upload-bar jag-line-2">
                        <div class="upload-bar-fill" style=${`width: ${r.srvPct}%`}></div>
                    </div>`
                    }`
                    }
                    ${
                        r.phase === 'done' &&
                        html`<div class="upload-status upload-done">
                        <${Icons.done} /> processed and stored
                    </div>`
                    }
                    ${
                        r.phase === 'existing' &&
                        html`<div class="upload-status upload-done">
                        <${Icons.done} /> ${t('doc.upload.already-had-it', 'You already had this one: {title}.', { title: r.name })}
                    </div>`
                    }
                    ${
                        r.phase === 'failed' &&
                        html`<div class="upload-status upload-failed">${r.error}</div>`
                    }
                    ${
                        r.lane === 'frames' &&
                        r.phase !== 'failed' &&
                        html`<div class="upload-note">
                        this browser can't encode AV1, so the frame-by-frame fallback is doing
                        the work - a bigger upload, the same result.
                    </div>`
                    }
                    ${
                        r.audioDropped &&
                        html`<div class="upload-note">
                        the audio track couldn't be processed (an unusual codec - AC-3/DTS can't
                        be decoded in a browser), so this uploads video-only.
                    </div>`
                    }
                    ${
                        r.tagsOpen &&
                        r.docId &&
                        html`<div class="upload-tags">
                        <${Annotations}
                            root=${root}
                            docId=${r.docId}
                            features=${{ date: false, description: false }}
                        />
                    </div>`
                    }
                </div>`,
            )}
        </div>
        <div class="modal-actions">
            ${
                anyInFlight &&
                html`<span class="upload-note">
                ${
                    okNote ||
                    t(
                        'upload.ok-returns-to-the-document',
                        'OK returns to the document, and the upload keeps going and lands on its own.',
                    )
                }
            </span>`
            }
            <button class="modal-ok" onClick=${onClose}>${t('upload.ok', 'OK')}</button>
        </div>
    </${Modal}>`;
};

/**
 * The in-document reference for a landed upload - the text that replaces the placeholder.
 *
 * The extension is guessed from the INPUT kind (image -> avif, video -> webm, audio -> ogg, what
 * the crush emits): it is decorative, the served Content-Type is authoritative, and the renderer's
 * kind sniff is what actually needs it. An unknown kind degrades to a plain link rather than
 * guessing. Plaintext documents get a bare URL, since there is no markup to hang a label on.
 *
 * Pure, and exported for its vectors: this builds a URL out of user-supplied filenames, so the
 * label and slug scrubbing are the interesting part.
 */
/**
 * The extension-carrying byte URL for a media DOCUMENT - the form every copyable surface
 * should hand out. The marquee embed parser is pure and synchronous, so it classifies
 * `![](url)` by sniffing the URL's extension: the bare `/body` form serves the same bytes
 * but can never render when pasted back into a document (field-found 2026-07-31 - a
 * copied image address wouldn't re-embed). The name is decorative and ignored by the
 * server; the extension is what the sniff needs, derived from the document's own format
 * (what the crush actually emitted).
 */
export function decoratedBodyUrl(root, docId, format, title, animation = false) {
    return bodyUrlFor(root, docId, format, title, animation);
}

export function mediaReference({ root, format, mimeType, docId, name, alt }) {
    const base = `/api/identity/${root}/docs/${docId}/body`;
    const t = mimeType || '';
    const ext = t.startsWith('image/')
        ? 'avif'
        : t.startsWith('video/')
          ? 'webm'
          : t.startsWith('audio/')
            ? 'ogg'
            : null;
    const label = (name || 'file').replace(/[[\]()]/g, '');
    const slug = label.replace(/[^\w.-]+/g, '_').replace(/\.[^.]*$/, '') || 'file';
    if (format === 'plaintext') return ext ? `${base}/${slug}.${ext}` : base;
    return ext ? `![${altLabel(alt, name)}](${base}/${slug}.${ext})` : `[${label}](${base})`;
}

/**
 * The CAPTURE side of upload, shared by every editing surface (the Editor's three doors, the
 * journal's drop-and-paste): plants a placeholder at the cursor per file, opens the modal,
 * swaps the placeholder for the real reference when the upload lands - or removes it on
 * failure. Also receives dragged document rows (the crosslink drag): the surface's native drop
 * inserts the link markup at the pointer, and this hook dresses the id-form in its cozy
 * address. The host renders `extras` (the hidden file input + the modal) and wires
 * catchDrop/allowFileDrag/catchPaste onto its surface; `pickFiles` opens the file picker.
 *
 * @param bucket    where landed uploads FILE (may deliberately differ from the doc's own
 *                  bucket - the journal files media into Writer's home, never itself)
 * @param cursorPos () => offset in `body` where placeholders insert (null = append)
 */
export function useUploadCapture({
    root,
    bucket,
    format,
    body,
    setBody,
    touched,
    cursorPos,
    onRefused,
    // Where the host's caret should go, `(at, { focus })` (Curtis, 2026-09-27): right after what
    // went in - the placeholder, then the image it becomes - and back into the text, focused,
    // once the upload window closes. Optional.
    placeCursor,
    // Told each upload's document id the moment it exists, `(docId, file)` (2026-09-28): chat's
    // upload button sends each file as its own message once it is processed. Optional.
    onUploadedDoc,
}) {
    const [uploadFiles, setUploadFiles] = useState(null); // File[] | null
    const filePickRef = useRef(null);
    // Uploading is bought (plans/UNLOCKS.md, "File upload"): without it a file dropped or pasted
    // is refused where it landed, and `canUpload` tells the host to hide its upload buttons.
    // Crosslink drops - a note dragged in - are links, not uploads, and still land.
    const canUpload = useUnlocked(root, 'file-upload');
    const bodyNow = useRef('');
    bodyNow.current = body;
    const uploadTokens = useRef([]); // placeholder text per file index, for the open modal
    const insertedRefs = useRef([]); // the reference each placeholder became, for the respell
    // Each file's description - its alt text - and its name, the alt's fallback (2026-10-08).
    const descs = useRef([]);
    const labels = useRef([]);
    const captureFiles = (files) => {
        if (!files.length) return;
        if (!canUpload) {
            onRefused &&
                onRefused(
                    t(
                        'doc.upload.uploading-is-in-the-market',
                        'uploading files is unlocked in the hrseBank™ market',
                    ),
                );
            return;
        }
        // The embed cap, met at the GESTURE - the only place stopping costs nothing. Every
        // file here becomes a fresh embedded document, so the arithmetic is current distinct
        // embeds plus the handful in hand; refusing now means no upload, no placeholder, and
        // no autosave that can never succeed. Marquee only: plaintext derives no refs, and an
        // unparsable buffer gets the benefit of the doubt (the save-side rescue and the
        // server's own door still stand behind this).
        if (format === 'marquee') {
            let distinct = null;
            try {
                distinct = overCapTargets(parse(bodyNow.current), root, EMBED_CAP).distinct;
            } catch {
                // unparsable mid-edit: let the pipeline's later doors decide
            }
            if (distinct != null && distinct + files.length > EMBED_CAP) {
                onRefused &&
                    onRefused(
                        t(
                            'doc.upload.one-page-holds-embedded-files',
                            'this page already embeds {distinct} files and one page holds {cap}, so start another page for the rest',
                            {
                                distinct,
                                cap: EMBED_CAP,
                            },
                        ),
                    );
                return;
            }
        }
        const tokens = files.map(
            (f) => `[uploading "${f.name}" …${Math.random().toString(36).slice(2, 6)}]`,
        );
        uploadTokens.current = tokens;
        descs.current = [];
        labels.current = [];
        const at = cursorPos ? cursorPos() : null;
        const pos = Math.min(at == null ? bodyNow.current.length : at, bodyNow.current.length);
        setBody(bodyNow.current.slice(0, pos) + tokens.join('\n') + bodyNow.current.slice(pos));
        touched();
        // The caret after the placeholders: where the images will be, and where typing goes on.
        if (placeCursor) placeCursor(pos + tokens.join('\n').length);
        setUploadFiles(files);
    };
    const swapToken = (i, replacement) => {
        const tok = uploadTokens.current[i];
        if (!tok || !bodyNow.current.includes(tok)) return; // deleted by hand: their call
        const at = bodyNow.current.indexOf(tok);
        setBody(bodyNow.current.replace(tok, replacement));
        touched();
        // The caret keeps its place through the swap: after the placeholder, it is after the
        // image; further on, it moves by the difference; before it, it stays.
        const caret = cursorPos ? cursorPos() : null;
        if (placeCursor && caret != null && caret > at)
            placeCursor(caretThroughSwap(caret, at, tok.length, replacement.length));
    };
    const onUploaded = (i, file, uploadedId, name) => {
        labels.current[i] = name || file.name;
        const reference = mediaReference({
            root,
            format,
            mimeType: file.type,
            docId: uploadedId,
            name: name || file.name,
            alt: descs.current[i],
        });
        insertedRefs.current[i] = reference;
        swapToken(i, reference);
        if (onUploadedDoc) onUploadedDoc(uploadedId, file);
    };
    const onUploadFailed = (i) => swapToken(i, '');
    // A description saved in the upload window: the reference already written takes it as its alt.
    const onDescribed = (i, _docId, text) => {
        descs.current[i] = text;
        const before = insertedRefs.current[i];
        if (!before || !bodyNow.current.includes(before)) return;
        const after = withAlt(before, text, labels.current[i]);
        if (after === before) return;
        insertedRefs.current[i] = after;
        setBody(bodyNow.current.replace(before, after));
        touched();
    };
    // The crush has spoken (2026-09-03): the reference written at upload guessed from the
    // MIME type - `image/gif` said picture - and an animated gif comes out as a WebM or an
    // APNG, so the guess rendered as a broken image. Respell it from the document's real
    // format and animation fact, if the author has not already rewritten it by hand.
    const onIngested = (i, docId, doc) => {
        const before = insertedRefs.current[i];
        if (!before || !doc || !bodyNow.current.includes(before)) return;
        const after = crushedReference({
            root,
            docFormat: doc.format,
            docId,
            title: doc.title,
            animation: !!(doc.media && doc.media.animation),
            bodyFormat: format,
            alt: descs.current[i],
        });
        if (after === before) return;
        insertedRefs.current[i] = after;
        setBody(bodyNow.current.replace(before, after));
        touched();
    };
    const catchDrop = (e) => {
        const dt = e.dataTransfer;
        const files = Array.from((dt && dt.files) || []);
        if (files.length) {
            e.preventDefault();
            e.stopPropagation();
            // A folder opens to its media (doc/dropfiles.js), read while the drop is still running.
            droppedFiles(dt).then((all) => all.length && captureFiles(all));
            return;
        }
        const types = Array.from((dt && dt.types) || []);
        if (types.includes(SECTION_DRAG)) {
            // A SECTION row from the tree isn't text - block the surface's native drop from
            // inserting its raw taxonomy id.
            e.preventDefault();
            e.stopPropagation();
            return;
        }
        if (types.includes(DOC_DRAG)) {
            // A document row (list or tree): the editing surface's NATIVE drop inserts the
            // dragged link markup at the pointer - we deliberately don't preventDefault - and
            // then the id-form link dresses itself in the cozy address once it computes. The
            // insertion lands a beat after this handler, so the swap retries briefly.
            const idText = dt.getData('text/plain');
            const swap = takeDocDropSwap(idText);
            if (swap) {
                swap.then((cozyText) => {
                    if (!cozyText || cozyText === idText) return;
                    let tries = 0;
                    const attempt = () => {
                        if (bodyNow.current.includes(idText)) {
                            setBody(bodyNow.current.replace(idText, cozyText));
                            touched();
                        } else if (++tries < 12) {
                            setTimeout(attempt, 100);
                        }
                    };
                    attempt();
                });
            }
        }
    };
    const allowFileDrag = (e) => {
        const types = Array.from((e.dataTransfer && e.dataTransfer.types) || []);
        if (types.includes('Files')) e.preventDefault();
    };
    const catchPaste = (e) => {
        const files = Array.from((e.clipboardData && e.clipboardData.files) || []);
        if (!files.length) return; // ordinary text paste - let it through untouched
        e.preventDefault();
        captureFiles(files);
    };
    const extras = html`
        <input
            type="file"
            multiple
            hidden
            ref=${filePickRef}
            onChange=${(e) => {
                const files = Array.from(e.currentTarget.files || []);
                if (files.length) captureFiles(files);
                e.currentTarget.value = ''; // so picking the same file again re-fires
            }}
        />
        ${
            uploadFiles &&
            html`<${UploadFlow}
            root=${root}
            bucket=${bucket}
            files=${uploadFiles}
            onUploaded=${onUploaded}
            onFailed=${onUploadFailed}
            onIngested=${onIngested}
            onDescribed=${onDescribed}
            onClose=${() => {
                setUploadFiles(null);
                // Back to the text, where the caret was left - after the image.
                const caret = cursorPos ? cursorPos() : null;
                if (placeCursor && caret != null) placeCursor(caret, { focus: true });
            }}
        />`
        }
    `;
    // Text dropped in at the caret, the caret left after it - an image chosen from the picker
    // (Curtis, 2026-09-27), going in the way an upload's reference does.
    const insertText = (text) => {
        const at = cursorPos ? cursorPos() : null;
        const pos = Math.min(at == null ? bodyNow.current.length : at, bodyNow.current.length);
        setBody(bodyNow.current.slice(0, pos) + text + bodyNow.current.slice(pos));
        touched();
        if (placeCursor) placeCursor(pos + text.length, { focus: true });
    };
    return {
        catchDrop,
        allowFileDrag,
        catchPaste,
        pickFiles: () => filePickRef.current && filePickRef.current.click(),
        insertText,
        extras,
        canUpload,
    };
}

/// The notebook a file dropped on hrseFiles lands in (Curtis, 2026-09-27), kept beside the reserved
/// names (pure/apps.js). A bucket is only a name on the document, so it needs no setting up: it
/// exists once something is in it.
export { FILES_BUCKET };

/// hrseFiles's empty page (Curtis, 2026-09-27): a big file dropper - "drag a file here, or [upload
/// a file]" in a chunky dotted frame - in place of "pick something on the left". The usual upload
/// path, the same modal every surface uses: each file uploads, is processed, can be renamed and
/// tagged, and files into FILES_BUCKET.
///
/// OK on ONE file opens it (Curtis, 2026-10-08), finished or not: its page follows it through the
/// queue (`PendingUpload`), which is why the window no longer has to. Its bytes may still be going
/// up, with no document to open yet: the window folds to a line on this page, and the file opens
/// the moment it has an id. Several files stay here, each going on with its line until it lands.
///
/// hrseAmp's upload column is the same dropper (Curtis, 2026-11-22: "My friends were confused that
/// you have to go to hrseFiles to upload music for hrseAmp"): `frame` is the class of the box
/// around it there, `accept` what its file picker offers. The files land where they always did.
export const FileDropper = ({ root, onOpen, frame = 'reader reader-empty', accept = null }) => {
    const [files, setFiles] = useState(null); // File[] | null
    // Which pick this is: each one gets a window of its own (2026-10-10: the window reads its files
    // when it opens, so a second pick into one still open - folded, holding a failure - brought the
    // failure back and never sent the new file).
    const [pickNo, setPickNo] = useState(0);
    const [folded, setFolded] = useState(false); // OK pressed: the window folds to lines
    const [over, setOver] = useState(false);
    const pick = useRef(null);
    const pickDir = useRef(null);
    // Read by the upload's own callbacks, which are bound when it starts.
    const ids = useRef([]);
    const follow = useRef(false);
    const take = (list) => {
        const chosen = Array.from(list || []);
        if (!chosen.length) return;
        ids.current = [];
        follow.current = false;
        setFolded(false);
        setPickNo((n) => n + 1);
        setFiles(chosen);
    };
    const landed = (i, _file, docId) => {
        ids.current[i] = docId;
        if (follow.current && onOpen) onOpen(docId);
    };
    const ok = () => {
        if (files && files.length === 1 && onOpen) {
            if (ids.current[0]) return onOpen(ids.current[0]);
            follow.current = true; // still sending: open it when it has an id
        }
        setFolded(true);
    };
    const hasFiles = (e) =>
        Array.from((e.dataTransfer && e.dataTransfer.types) || []).includes('Files');
    return html`<div class=${frame}>
        <div
            class=${over ? 'file-dropper over' : 'file-dropper'}
            onDragEnter=${(e) => {
                if (!hasFiles(e)) return;
                e.preventDefault();
                setOver(true);
            }}
            onDragOver=${(e) => hasFiles(e) && e.preventDefault()}
            onDragLeave=${(e) => {
                // Only when leaving the frame itself, not moving between its children.
                if (!e.currentTarget.contains(e.relatedTarget)) setOver(false);
            }}
            onDrop=${(e) => {
                e.preventDefault();
                setOver(false);
                // A folder opens to its media - a whole album at once (2026-10-11).
                droppedFiles(e.dataTransfer).then(take);
            }}
        >
            <span class="file-dropper-icon"><${Icons.upload} /></span>
            <p class="file-dropper-words">${t('doc.upload.drag-files-or-a-folder-here-or', 'drag files or a folder here, or')}</p>
            <span class="file-dropper-buttons">
                <button class="file-dropper-upload" onClick=${() => pick.current && pick.current.click()}>
                    ${t('doc.upload.upload-a-file', 'upload a file')}
                </button>
                <button
                    class="file-dropper-upload"
                    onClick=${() => pickDir.current && pickDir.current.click()}
                >
                    ${t('doc.upload.upload-a-folder', 'upload a folder')}
                </button>
            </span>
            <input
                type="file"
                multiple
                hidden
                accept=${accept}
                ref=${pick}
                onChange=${(e) => {
                    take(e.currentTarget.files);
                    e.currentTarget.value = ''; // so picking the same file again re-fires
                }}
            />
            <input
                type="file"
                webkitdirectory
                hidden
                ref=${pickDir}
                onChange=${(e) => {
                    take(pickedFolder(e.currentTarget.files));
                    e.currentTarget.value = '';
                }}
            />
        </div>
        ${
            files &&
            html`<${UploadFlow}
                key=${pickNo}
                root=${root}
                bucket=${FILES_BUCKET}
                files=${files}
                hidden=${folded}
                onUploaded=${landed}
                onClose=${ok}
                okNote=${
                    files.length === 1 && onOpen
                        ? t(
                              'doc.upload.ok-opens-the-file',
                              'OK opens the file, and its page shows how it is getting on.',
                          )
                        : null
                }
            />`
        }
    </div>`;
};
