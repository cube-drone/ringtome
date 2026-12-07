// A new note made from the tree tab lands right after the note open there (Curtis, 2026-12-07:
// "my expectation would actually be that the new note is created right after the current note"):
// in the open note's own section, the next row down. With nothing open, it goes first in the top
// level, as before.
//
//   just scratch 1   (prints the port)
//   PROBE_PORT=<port> node tree-new-after-probe.mjs
import { session, signUp, sleep, waitFor } from './boot.mjs';

const J = { 'Content-Type': 'application/json' };
const s = session(`http://localhost:${process.env.PROBE_PORT || 5299}`);
await signUp(s, 'treeafter');
const api = async (path, method = 'GET', body) =>
    (await s.fetch(path, { method, headers: J, body: body && JSON.stringify(body) })).json();
const root = (await api('/api/identity', 'POST')).root_pubkey;
const tax = (title) => api(`/api/identity/${root}/taxonomies`, 'POST', { title });
const place = (into, id) =>
    s.fetch(`/api/identity/${root}/taxonomies/${into}/members/${id}`, {
        method: 'PUT',
        headers: J,
        body: '{}',
    });
const note = async (title) => {
    const d = await api(`/api/identity/${root}/docs`, 'POST', {
        title,
        body: title,
        format: 'marquee',
    });
    await s.fetch(`/api/identity/${root}/docs/${d.doc_id}/buckets/default`, { method: 'PUT' });
    return d.doc_id;
};
// The notebook's tree: "Landscapes" holding mesa and butte, then "lake" at the top level.
const top = (await tax('wiki:default')).taxonomy_id;
const landscapes = (await tax('Landscapes')).taxonomy_id;
await place(top, landscapes);
const mesa = await note('mesa');
const butte = await note('butte');
const lake = await note('lake');
await place(landscapes, mesa);
await place(landscapes, butte);
await place(top, lake);

const dom = await s.boot('/ringtome/notes');
const { window } = dom;
const doc = window.document;
const click = (el) => el.dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
await waitFor(doc, () => doc.querySelector('button[aria-label="tree"]'), 'the tree tab');
click(doc.querySelector('button[aria-label="tree"]'));
const row = (title) =>
    [...doc.querySelectorAll('.tree-row')].find(
        (r) =>
            !r.closest('.tree-unfiled') &&
            r.querySelector('.tree-row-title')?.textContent.trim() === title,
    );
await waitFor(doc, () => row('butte'), 'the tree, with mesa and butte in Landscapes');

const titlesOf = async (taxId) => {
    const t = await api(`/api/identity/${root}/taxonomies/${taxId}`);
    return (t.members || []).map((m) => (m.taxonomy ? m.taxonomy.title : m.doc && m.doc.title));
};
const makeNew = async () => {
    click(doc.querySelector('.notes-tools .notes-tool'));
    await sleep(2500);
};

// Open mesa, make a new note: it lands between mesa and butte.
click(row('mesa').querySelector('.tree-row-title') || row('mesa'));
await sleep(800);
await makeNew();
const inSection = await titlesOf(landscapes);
console.log('DEBUG Landscapes:', inSection);
console.log(
    'RESULT a new note from mesa lands right after it, in Landscapes:',
    JSON.stringify(inSection) === JSON.stringify(['mesa', 'untitled', 'butte']),
);

// The new note is now open; another lands right after it, so two in a row keep their order. Both
// are "untitled", so they're told apart by id.
const idsOf = async (taxId) =>
    ((await api(`/api/identity/${root}/taxonomies/${taxId}`)).members || []).map((m) => m.doc_id);
const first = (await idsOf(landscapes))[1];
await makeNew();
const twice = await idsOf(landscapes);
console.log('DEBUG Landscapes:', await titlesOf(landscapes));
console.log(
    'RESULT a second one lands after the first:',
    twice.length === 4 && twice[0] === mesa && twice[1] === first && twice[3] === butte,
);

// Open lake, at the top level: the new note follows it there.
click(row('lake').querySelector('.tree-row-title') || row('lake'));
await sleep(800);
await makeNew();
const tops = await titlesOf(top);
console.log('DEBUG top level:', tops);
console.log(
    'RESULT a new note from lake lands right after it, at the top level:',
    JSON.stringify(tops) === JSON.stringify(['Landscapes', 'lake', 'untitled']),
);
process.exit(0);
