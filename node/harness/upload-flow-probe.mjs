// The actual gesture: DROP a file onto the editing surface, in a note and in the feed
// composer, and watch what the capture does - placeholder, modal, reference swap, render.
import { readFileSync } from 'node:fs';
import { session, signUp, sleep, waitFor, SCRATCH } from './boot.mjs';
const J = { 'Content-Type': 'application/json' };
const png = readFileSync(new URL('../../sample_media/bowie_comic.png', import.meta.url).pathname);
const s = session(SCRATCH[3]);
await signUp(s, 'dropper');
const root = (await (await s.fetch('/api/identity', { method: 'POST', headers: J })).json())
    .root_pubkey;

const drive = async (path, scope, label) => {
    const dom = await s.boot(path);
    const win = dom.window;
    const doc = win.document;
    // The editor itself, not the shell around it: the drop is caught once the words are loaded.
    await waitFor(doc, () => doc.querySelector(`${scope} .cm-editor`), `${label}'s editor`);
    const surface = doc.querySelector(`${scope} .reader`) || doc.querySelector(scope);
    console.log(
        `RESULT ${label}: drop target = ${surface ? surface.className.split(' ')[0] || surface.tagName : 'NONE'}`,
    );
    const file = new win.File([png], 'dropped-pic.png', { type: 'image/png' });
    const ev = new win.Event('drop', { bubbles: true, cancelable: true });
    ev.dataTransfer = { files: [file], types: ['Files'], getData: () => '' };
    surface.dispatchEvent(ev);
    await sleep(800);
    const modal = doc.querySelector('.modal-scrim, [class*=upload]');
    console.log(
        `RESULT ${label}: upload UI appeared = ${!!modal}`,
        modal ? `(${(modal.className || '').toString().split(' ')[0]})` : '',
    );
    // The upload starts by itself. The editor draws the picture in place of its reference, so the
    // reference having landed is a picture whose address is a document's body.
    const landed = () =>
        [...doc.querySelectorAll(`${scope} img`)].find((i) =>
            /\/docs\/[0-9a-f]{32}\/body/.test(i.getAttribute('src') || ''),
        );
    for (let t = 0; t < 150 && !landed(); t++) await sleep(200);
    console.log(
        `RESULT ${label}: the picture is in the words, and drawn = ${!!landed()}`,
        landed()
            ?.getAttribute('src')
            .replace(/[0-9a-f]{64}/, '…'),
    );
};
const note = await (
    await s.fetch(`/api/identity/${root}/docs`, {
        method: 'POST',
        headers: J,
        body: JSON.stringify({ title: 'a note', body: 'words', format: 'marquee' }),
    })
).json();
await s.fetch(`/api/identity/${root}/docs/${note.doc_id}/buckets/default`, { method: 'PUT' });
await drive(`/ringtome/notes/${note.doc_id}`, '.notes', 'note');
await drive('/ringtome/feed', '.feed-compose', 'feed');
process.exit(0);
