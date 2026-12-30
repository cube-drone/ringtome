// The composer wearing the real editor: the format, upload and delete chips behind its "file" and
// "edit" menus (it is a narrow column at any width), tags, date & description, and
// delete-clears-the-draft.
import { session, signUp, sleep, waitFor, SCRATCH } from './boot.mjs';
const J = { 'Content-Type': 'application/json' };
const s = session(SCRATCH[3]);
await signUp(s, 'composerful');
const root = (await (await s.fetch('/api/identity', { method: 'POST', headers: J })).json())
    .root_pubkey;
const dom = await s.boot('/ringtome/feed');
const doc = dom.window.document;
const click = (el) => el?.dispatchEvent(new dom.window.MouseEvent('click', { bubbles: true }));
for (
    let t = 0;
    t < 240 && !doc.querySelector('.feed-composer .cm-editor, .feed-composer textarea');
    t++
)
    await sleep(50);
const composer = doc.querySelector('.feed-composer');
// By the word each wears: a menu's chips are in the page whether or not it's open.
const chip = (word) =>
    [...composer.querySelectorAll('.chip-button')].find(
        (c) => c.querySelector('.chip-word')?.textContent.trim() === word,
    );
console.log('RESULT editor chrome present:', !!composer?.querySelector('.reader-chips'));
console.log(
    'RESULT format chip:',
    [...composer.querySelectorAll('[title]')].some((c) =>
        /convert this document to plaintext/.test(c.getAttribute('title')),
    ),
    '| upload chip:',
    !!chip('upload'),
    '| delete chip:',
    !!chip('delete'),
    '| meta chip:',
    !!chip('tags'),
);
// Open the meta dropdown: tags, description, and the date a post can be filed or scheduled by.
click(chip('tags'));
await sleep(400);
const meta = composer.querySelector('.editor-meta');
const placeholders = [...(meta?.querySelectorAll('input, textarea') || [])].map(
    (i) => i.getAttribute('placeholder') || '',
);
console.log(
    'RESULT meta panel:',
    !!meta,
    '| has tags:',
    placeholders.some((p) => p.includes('tag')),
    '| has description:',
    placeholders.some((p) => p.includes('description')),
    '| has a date field:',
    !!meta?.querySelector('input[type=date]'),
);
// Delete clears the draft, once the house modal is told yes: the one-draft rule mints a fresh page.
const before = await (await s.fetch(`/api/identity/${root}/docs`)).json();
const beforeIds = (Array.isArray(before) ? before : before.docs || []).map((d) => d.doc_id);
click(chip('delete'));
click(await waitFor(doc, () => doc.querySelector('.modal-ask-danger'), 'the question'));
await sleep(2500);
const after = await (await s.fetch(`/api/identity/${root}/docs`)).json();
const afterList = (Array.isArray(after) ? after : after.docs || []).filter((d) =>
    (d.buckets || []).includes('feed'),
);
console.log(
    'RESULT delete cleared and a fresh draft was minted:',
    afterList.length === 1 && !beforeIds.includes(afterList[0]?.doc_id),
);
process.exit(0);
