// The two-hop body race, made deterministic: neither of Alice's computers serves a body while the
// second one's post crosses, so its headers reach Bob through A1 and his first dial-back for bytes
// must find nothing - and once they serve again Bob must still end up with the body, with no manual
// sync and no second post. (Lagging A1's body lane alone stopped opening the race once a follower
// fetched from any of the author's computers, 2026-12-29.)
//
//   RINGTOME_TEST_BODY_SWEEP_MS=3000 just scratch 1|2|3   (each; export what it prints)
import { session, signUp, sleep, SCRATCH } from './boot.mjs';
const J = { 'Content-Type': 'application/json' };
const settle = async (fn, tries = 160) => {
    for (let i = 0; i < tries; i++) {
        const got = await fn();
        if (got) return got;
        await sleep(250);
    }
    return null;
};

/// Refuse body fetches at a node, or let everything through again (test_endpoints.rs `/test/unplug`).
const bodies = (node, on) =>
    fetch(`${node}/test/${on ? 'plug-in' : 'unplug'}`, {
        method: 'POST',
        headers: J,
        body: on ? undefined : JSON.stringify({ alpns: ['blob'], direction: 'inbound' }),
    });

const a1 = session(SCRATCH[1]);
await signUp(a1, 'hop-senior');
const root = (await (await a1.fetch('/api/identity', { method: 'POST', headers: J })).json())
    .root_pubkey;

const a2 = session(SCRATCH[2]);
await signUp(a2, 'hop-device');
const request = await (
    await a2.fetch('/api/identity/adopt/begin', { method: 'POST', headers: J })
).json();
const grant = await (
    await a1.fetch(`/api/identity/${root}/nodes`, {
        method: 'POST',
        headers: J,
        body: JSON.stringify({ code: request.code }),
    })
).json();
await a2.fetch('/api/identity/adopt/complete', {
    method: 'POST',
    headers: J,
    body: JSON.stringify({ code: grant.code }),
});

const { toBase58 } = await import('../js/speakable.js');
const viaA1 = toBase58((await (await a1.fetch('/api/node')).json()).endpoint_id);
const bob = session(SCRATCH[3]);
await signUp(bob, 'hop-bob');
const bobRoot = (await (await bob.fetch('/api/identity', { method: 'POST', headers: J })).json())
    .root_pubkey;
const seen = await bob.fetch(`/api/id/${root}/profile?via=${viaA1}`);
console.log('RESULT bob found alice via A1:', seen.status);
await bob.fetch(`/api/identity/${bobRoot}/private/kv/contact:${root}/interest`, {
    method: 'PUT',
    headers: J,
    body: JSON.stringify({ value: 'high' }),
});
await settle(async () => {
    const f = await (await bob.fetch(`/api/identity/${bobRoot}/feed`)).json();
    return f.items !== undefined ? true : null;
});
await sleep(2000); // let the follow reach C's memo

await bodies(SCRATCH[1], false);
await bodies(SCRATCH[2], false);
// The post, from the SECOND device.
const d = await (
    await a2.fetch(`/api/identity/${root}/docs`, {
        method: 'POST',
        headers: J,
        body: JSON.stringify({
            title: 'Two Hops',
            body: 'written on the second device',
            format: 'plaintext',
        }),
    })
).json();
const pub = await a2.fetch(`/api/identity/${root}/docs/${d.doc_id}/publish`, {
    method: 'POST',
    headers: J,
    body: '{}',
});
const postId = JSON.parse(await pub.text()).post_id;

const row = await settle(async () => {
    const f = await (await bob.fetch(`/api/identity/${bobRoot}/feed`)).json();
    const items = (f.items || []).filter((i) => i.author === root);
    return items.length ? items : null;
});
console.log(
    'RESULT feed row on B:',
    row ? `${row.length} row(s), title ${JSON.stringify(row[0]?.title)}` : 'NONE',
);
const early = await bob.fetch(`/id/${root}/docs/${postId}/body`);
console.log('RESULT no body at journal time (the race):', early.status !== 200, early.status);
// Nothing after this but watching.
await bodies(SCRATCH[1], true);
await bodies(SCRATCH[2], true);

const body = await settle(async () => {
    const r = await bob.fetch(`/id/${root}/docs/${postId}/body`);
    return r.status === 200 ? await r.text() : null;
});
console.log('RESULT body eventually:', JSON.stringify(body));
process.exit(0);
