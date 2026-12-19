/*
    Attention (2026-09-25): whenever a badge lights, the desktop app hears about it - through
    the node's attention watcher (node/src/attention.rs), read back here from its local-test
    recorder at /test/attention, which is exactly what the desktop shell would have shown.

    The properties, each one the badge's own rule restated as an alert:
      * a line somebody else says in a room I'm in alerts me, with the room and the words;
        my own line never does;
      * a line I have SEEN never alerts, however it arrives - and the next unseen one still does;
        a seen stamp never goes backwards, and a line is announced once however it moves;
      * a row that lights my bell alerts me, in the bell's words, pointing at the bell;
      * a picture said in a room is said as plain words, not markup, and rides along: its twin's
        path for a browser to fetch, and a PNG rendered for the desktop - in a sealed room too,
        opened as the member it is for (2026-09-27);
      * and a browser that asked for Web Push hears the same alert with no tab open: this file
        plays the browser AND its vendor's push service - an http server on loopback that
        receives each push, decrypts it with its own key per RFC 8291 using Node's crypto (an
        implementation independent of the node's), verifies the VAPID signature against the key
        the request carries, and answers 410 once to prove a dead subscription is let go.
*/
const assert = require('node:assert');
const crypto = require('node:crypto');
const http = require('node:http');
const dns = require('node:dns');
const WebSocket = require('ws');
dns.setDefaultResultOrder('ipv4first');

const { makeUserFetch, makePng, attentionPrimed } = require('./helpers.cjs');
const { beat, pullAndFold } = require('./beat.cjs');
const { HOST, HOST_B, makeFetch, sql } = require('./fetch.cjs');

const base58 = async (host) => {
    const { toBase58 } = await import('../../js/speakable.js');
    return toBase58((await (await host('api/node')).json()).endpoint_id);
};
const j = (who, path, body, method = 'POST') => who(path, { method, body: JSON.stringify(body) });
const wait = (ms) => new Promise((res) => setTimeout(res, ms));
// A room's address in the app (2026-09-28): the author in the short form.
const roomRoute = async (author, doc) =>
    `/ringtome/user/${(await import('../../js/speakable.js')).toBase58(author)}/room/${doc}`;

(HOST_B ? describe : describe.skip)(
    'attention: every badge that lights, said out loud',
    function () {
        this.timeout(600000);

        let ada, adaRoot, bea, beaRoot, kitchen;

        const alertsFor = async (root) =>
            (await (await makeFetch(HOST)(`test/attention?root=${root}`)).json()) || [];
        const say = (who, root, words) =>
            j(who, `api/identity/${root}/rooms/${adaRoot}/${kitchen}/messages`, { words });
        const history = async () =>
            (
                await (
                    await ada(`api/identity/${adaRoot}/rooms/${adaRoot}/${kitchen}/messages`)
                ).json()
            ).items || [];
        // Ada's node: sync the room and fold bea's chain until the line is held.
        const heldOnAda = async (words) => {
            for (let i = 0; i < 30; i++) {
                await ada(`api/identity/${adaRoot}/rooms/${adaRoot}/${kitchen}/sync`, {
                    method: 'POST',
                });
                await beat(HOST, 'fold', beaRoot);
                if ((await history()).some((m) => m.words === words)) return true;
                await wait(400);
            }
            return false;
        };
        // The watcher wakes on a nudge or a guarded one-second tick: bounded polling, every round
        // a real read of what the desktop would have been told.
        const alertWith = async (pred) => {
            for (let i = 0; i < 30; i++) {
                const found = (await alertsFor(adaRoot)).find(pred);
                if (found) return found;
                await wait(300);
            }
            return null;
        };

        before(async function () {
            ada = await makeUserFetch({ prefix: 'attnada' });
            adaRoot = (await (await ada('api/identity', { method: 'POST' })).json()).root_pubkey;
            await ada(`api/identity/${adaRoot}/serve`, { method: 'POST' });
            bea = await makeUserFetch({ prefix: 'attnbea', host: HOST_B });
            beaRoot = (await (await bea('api/identity', { method: 'POST' })).json()).root_pubkey;
            await bea(`api/identity/${beaRoot}/serve`, { method: 'POST' });
            if ((await bea(`api/id/${adaRoot}/profile?via=${await base58(ada)}`)).status !== 200)
                this.skip();
            await j(
                bea,
                `api/identity/${beaRoot}/private/kv/contact:${adaRoot}/interest`,
                { value: 'high' },
                'PUT',
            );
            await ada(`api/id/${beaRoot}/profile?via=${await base58(bea)}`);
            await j(
                ada,
                `api/identity/${adaRoot}/private/kv/contact:${beaRoot}/trust`,
                { value: 'high' },
                'PUT',
            );
            await j(
                ada,
                `api/identity/${adaRoot}/private/kv/contact:${beaRoot}/interest`,
                { value: 'high' },
                'PUT',
            );
            await beat(HOST, 'mint', adaRoot);
            await pullAndFold(HOST, beaRoot);

            const d = await (
                await j(ada, `api/identity/${adaRoot}/docs`, {
                    title: 'the kitchen',
                    body: 'bread talk',
                    format: 'marquee',
                })
            ).json();
            await ada(`api/identity/${adaRoot}/docs/${d.doc_id}/buckets/chat`, { method: 'PUT' });
            const pub = await j(ada, `api/identity/${adaRoot}/docs/${d.doc_id}/publish`, {
                room: true,
            });
            const text = await pub.text();
            assert.equal(pub.status, 200, text);
            kitchen = JSON.parse(text).post_id;
            await pullAndFold(HOST_B, adaRoot);
            let entered = false;
            for (let i = 0; i < 30 && !entered; i++) {
                entered =
                    (await bea(`api/identity/${beaRoot}/rooms/${adaRoot}/${kitchen}`)).status ===
                    200;
                if (!entered) await wait(400);
            }
            assert.ok(entered, 'bea is in the kitchen');
            // Nothing said yet: the watcher's silent first look at ada is done, so every line
            // below is news (helpers.cjs `attentionPrimed`).
            await attentionPrimed(HOST, adaRoot);
        });

        it('a line somebody else says alerts me with the room and the words; my own never does', async () => {
            assert.equal((await say(bea, beaRoot, 'is the oven on')).status, 200);
            assert.ok(await heldOnAda('is the oven on'), "ada's node holds bea's line");
            const alert = await alertWith((a) => a.body === 'is the oven on');
            assert.ok(alert, `the line alerted ada: ${JSON.stringify(await alertsFor(adaRoot))}`);
            assert.match(
                alert.title,
                / in # the kitchen$/,
                'the alert names the room, marked as one',
            );
            assert.equal(alert.route, await roomRoute(adaRoot, kitchen), 'and points into it');

            assert.equal((await say(ada, adaRoot, 'it is now')).status, 200);
            await beat(HOST, 'fold', adaRoot);
            await wait(1500); // two guarded ticks: the watcher has looked
            assert.ok(
                !(await alertsFor(adaRoot)).some((a) => a.body === 'it is now'),
                "ada's own line never alerts ada",
            );
        });

        it('a line I have seen never alerts, and the next unseen one still does', async () => {
            // Ada looks at the room: the room view's own write, the rooms_seen register.
            const latest = Math.max(...(await history()).map((m) => m.said_ms));
            const put = await j(
                ada,
                `api/identity/${adaRoot}/private/kv/rooms_seen/${adaRoot}:${kitchen}`,
                { value: String(latest) },
                'PUT',
            );
            assert.ok(put.status < 300, await put.text());
            const before = (await alertsFor(adaRoot)).length;

            assert.equal((await say(bea, beaRoot, "bread's done")).status, 200);
            assert.ok(await heldOnAda("bread's done"), "ada's node holds the next line");
            const alert = await alertWith((a) => a.body === "bread's done");
            assert.ok(alert, 'the next unseen line alerted');
            const after = await alertsFor(adaRoot);
            assert.equal(
                after.filter((a) => a.body === 'is the oven on').length,
                1,
                'the seen line was announced once, when it was news, and never again',
            );
            assert.equal(
                after.length,
                before + 1,
                'exactly one new alert for exactly one new line',
            );
        });

        it('a line read stays read: a seen stamp written from an older page never takes it back, nor re-announces it (2026-10-31)', async () => {
            const lines = await history();
            const latest = Math.max(...lines.map((m) => m.said_ms));
            const done = lines.find((m) => m.words === "bread's done");
            assert.ok(done, 'the line from the claim before');
            const seenAt = (ms) =>
                j(
                    ada,
                    `api/identity/${adaRoot}/private/kv/rooms_seen/${adaRoot}:${kitchen}`,
                    { value: String(ms) },
                    'PUT',
                );
            assert.ok((await seenAt(latest)).status < 300, 'ada reads the room');
            await wait(1500); // two guarded ticks: the watcher has looked
            // A room page opening on the history it kept from before "bread's done" was said.
            assert.ok((await seenAt(done.said_ms - 1)).status < 300);
            await wait(1500);
            assert.equal(
                (await alertsFor(adaRoot)).filter((a) => a.body === "bread's done").length,
                1,
                'announced once, when it was news',
            );
            const held = (
                await (await ada(`api/identity/${adaRoot}/private/kv/rooms_seen`)).json()
            ).values.find((r) => r.key === `${adaRoot}:${kitchen}`);
            assert.equal(held && held.value, String(latest), 'the stamp did not go backwards');
        });

        it("the bell's watermark only goes forward too, so a page with an older list can't unread what another computer marked (POLISH_AUDIT, 2026-12-19)", async () => {
            const mark = (ms) =>
                j(
                    ada,
                    `api/identity/${adaRoot}/private/kv/notifications_seen/watermark`,
                    { value: String(ms) },
                    'PUT',
                );
            const now = Date.now();
            assert.ok((await mark(now)).status < 300, 'read here');
            assert.ok((await mark(now - 60_000)).status < 300, 'an older page marks what it holds');
            const held = (
                await (await ada(`api/identity/${adaRoot}/private/kv/notifications_seen`)).json()
            ).values.find((r) => r.key === 'watermark');
            assert.equal(held && held.value, String(now), 'the watermark did not go backwards');
        });

        it('an open page hears the alert down its live stream, and opening it replays nothing (plans/TOASTS.md)', async () => {
            // The page's own session: the socket's upgrade needs the cookie itself.
            const login = await fetch(`http://${HOST}/api/auth/login`, {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ username: ada.username, password: ada.password }),
            });
            assert.equal(login.status, 200);
            const cookie = login.headers.get('set-cookie').split(';')[0];
            const ws = new WebSocket(`ws://${HOST}/api/identity/${adaRoot}/stream`, {
                headers: { Cookie: cookie },
            });
            const heard = [];
            ws.on('message', (data) => heard.push(...(JSON.parse(data.toString()).alerts || [])));
            await new Promise((resolve, reject) => {
                ws.on('open', resolve);
                ws.on('error', reject);
            });
            try {
                assert.equal((await say(bea, beaRoot, 'anyone for toast')).status, 200);
                assert.ok(await heldOnAda('anyone for toast'), "ada's node holds the line");
                for (let i = 0; i < 40 && !heard.some((a) => a.body === 'anyone for toast'); i++) {
                    await wait(250);
                }
                const alert = heard.find((a) => a.body === 'anyone for toast');
                assert.ok(alert, `the stream carried the alert: ${JSON.stringify(heard)}`);
                assert.match(alert.title, / in # the kitchen$/, 'in the words the desktop shows');
                assert.equal(
                    alert.route,
                    await roomRoute(adaRoot, kitchen),
                    'pointing at the room',
                );
                assert.ok(
                    !heard.some((a) => a.body === 'is the oven on' || a.body === "bread's done"),
                    `what was announced before the page opened stays said: ${JSON.stringify(heard)}`,
                );
            } finally {
                ws.close();
            }
        });

        it("a picture said in a room arrives as words and a picture - the twin's path, and a PNG for the desktop", async () => {
            const upload = async (title) => {
                const pic = await (
                    await bea(`api/identity/${beaRoot}/docs/binary?title=${title}`, {
                        method: 'POST',
                        body: makePng(24, 24),
                        file: true,
                    })
                ).json();
                assert.ok(pic.doc_id, `the upload minted a document: ${JSON.stringify(pic)}`);
                let landed = false;
                for (let i = 0; i < 60 && !landed; i++) {
                    landed =
                        (await bea(`api/identity/${beaRoot}/docs/${pic.doc_id}/body`)).status ===
                        200;
                    if (!landed) await wait(300);
                }
                assert.ok(landed, 'the picture finished ingesting');
                return pic.doc_id;
            };
            // A baked picture's address (2026-09-28: the `/ringtome/` spelling, the root in short form).
            const beaShort = (await import('../../js/speakable.js')).toBase58(beaRoot);
            const twinPath = new RegExp(
                `^/ringtome/user/${beaShort}/doc/[0-9a-f]{32}/body/media\\.avif$`,
            );

            const horse = await upload('horse');
            const said = await say(
                bea,
                beaRoot,
                `look at **this** horse\n\n![horse](/api/identity/${beaRoot}/docs/${horse}/body/horse.avif)`,
            );
            assert.equal(said.status, 200, await said.text());
            const alert = await alertWith((a) => a.body === 'look at this horse\n(picture)');
            assert.ok(
                alert,
                `the words came plain, the picture named: ${JSON.stringify(await alertsFor(adaRoot))}`,
            );
            assert.match(alert.picture || '', twinPath, "the alert carries the twin's path");
            assert.ok(
                alert.picture_png_bytes > 0,
                `and the desktop's PNG, rendered from it: ${JSON.stringify(alert)}`,
            );

            // A sealed room: the twin is sealed under the room's key, and the picture is read as
            // the member it is for.
            const d = await (
                await j(ada, `api/identity/${adaRoot}/docs`, {
                    title: 'the pantry',
                    body: 'sealed',
                    format: 'marquee',
                })
            ).json();
            await ada(`api/identity/${adaRoot}/docs/${d.doc_id}/buckets/chat`, { method: 'PUT' });
            const pub = await j(ada, `api/identity/${adaRoot}/docs/${d.doc_id}/publish`, {
                room: true,
                trusted_only: true,
            });
            assert.equal(pub.status, 200, await pub.clone().text());
            const pantry = (await pub.json()).post_id;
            await pullAndFold(HOST_B, adaRoot);
            let entered = false;
            for (let i = 0; i < 30 && !entered; i++) {
                entered =
                    (await bea(`api/identity/${beaRoot}/rooms/${adaRoot}/${pantry}`)).status ===
                    200;
                if (!entered) await wait(400);
            }
            assert.ok(entered, 'bea is in the pantry');
            const jar = await upload('jar');
            const sealedSay = await j(
                bea,
                `api/identity/${beaRoot}/rooms/${adaRoot}/${pantry}/messages`,
                {
                    words: `![jar](/api/identity/${beaRoot}/docs/${jar}/body/jar.avif)`,
                },
            );
            assert.equal(sealedSay.status, 200, await sealedSay.text());
            let sealed = null;
            for (let i = 0; i < 30 && !sealed; i++) {
                await ada(`api/identity/${adaRoot}/rooms/${adaRoot}/${pantry}/sync`, {
                    method: 'POST',
                });
                await beat(HOST, 'fold', beaRoot);
                const pantryRoute = await roomRoute(adaRoot, pantry);
                sealed = (await alertsFor(adaRoot)).find((a) => a.route === pantryRoute);
                if (!sealed) await wait(400);
            }
            assert.ok(
                sealed,
                `the sealed line alerted ada: ${JSON.stringify(await alertsFor(adaRoot))}`,
            );
            assert.equal(sealed.body, 'sent a picture', 'a line that is only a picture says so');
            assert.match(sealed.picture || '', twinPath);
            assert.ok(
                sealed.picture_png_bytes > 0,
                `the sealed twin opened for its member and rendered: ${JSON.stringify(sealed)}`,
            );
        });

        it("a row that lights my bell alerts me in the bell's words", async () => {
            // Bea replies to one of ada's posts: a comment, the bell's first-class kind.
            const own = await (
                await j(ada, `api/identity/${adaRoot}/docs`, {
                    title: 'sourdough notes',
                    body: 'day one',
                    format: 'plaintext',
                })
            ).json();
            const ownPub = await j(ada, `api/identity/${adaRoot}/docs/${own.doc_id}/publish`, {});
            const post = JSON.parse(await ownPub.text()).post_id;
            await pullAndFold(HOST_B, adaRoot);
            const r = await (
                await j(bea, `api/identity/${beaRoot}/docs`, {
                    title: '',
                    body: 'looks great',
                    format: 'plaintext',
                })
            ).json();
            const reply = await j(bea, `api/identity/${beaRoot}/docs/${r.doc_id}/publish`, {
                reply_to: { author: adaRoot, doc_id: post },
            });
            assert.equal(reply.status, 200, await reply.text());

            // The premise: ada's bell lights for it.
            let lit = null;
            for (let i = 0; i < 30 && !lit; i++) {
                await pullAndFold(HOST, beaRoot);
                const bell = await (await ada(`api/identity/${adaRoot}/notifications`)).json();
                lit = (bell.items || []).find(
                    (x) => !x.seen && x.author === beaRoot && x.kind === 'comment',
                );
                if (!lit) await wait(400);
            }
            assert.ok(lit, "ada's bell lit for bea's reply");

            const alert = await alertWith(
                (a) => a.route === '/ringtome/notifications' && /replied/.test(a.body),
            );
            assert.ok(alert, `the bell's row alerted: ${JSON.stringify(await alertsFor(adaRoot))}`);
            assert.match(alert.body, /sourdough notes/, "naming the post, as the bell's card does");
        });

        /// The receiving half of RFC 8291, independently: what a browser does with a push.
        const decryptPush = (body, ua, auth) => {
            const salt = body.subarray(0, 16);
            const idlen = body[20];
            const asPublic = body.subarray(21, 21 + idlen);
            const sealed = body.subarray(21 + idlen);
            const shared = ua.computeSecret(asPublic);
            const keyInfo = Buffer.concat([
                Buffer.from('WebPush: info\0'),
                ua.getPublicKey(),
                asPublic,
            ]);
            const ikm = Buffer.from(crypto.hkdfSync('sha256', shared, auth, keyInfo, 32));
            const cek = Buffer.from(
                crypto.hkdfSync(
                    'sha256',
                    ikm,
                    salt,
                    Buffer.from('Content-Encoding: aes128gcm\0'),
                    16,
                ),
            );
            const nonce = Buffer.from(
                crypto.hkdfSync('sha256', ikm, salt, Buffer.from('Content-Encoding: nonce\0'), 12),
            );
            const decipher = crypto.createDecipheriv('aes-128-gcm', cek, nonce);
            decipher.setAuthTag(sealed.subarray(sealed.length - 16));
            const record = Buffer.concat([
                decipher.update(sealed.subarray(0, sealed.length - 16)),
                decipher.final(),
            ]);
            let end = record.length - 1;
            while (end >= 0 && record[end] === 0) end--; // padding
            assert.equal(record[end], 2, 'the last record ends in the 0x02 delimiter');
            return JSON.parse(record.subarray(0, end).toString('utf8'));
        };

        /// RFC 8292: the token verifies against the key the header carries, for this origin.
        const verifyVapid = (header, audience) => {
            const m = /^vapid t=([^,]+), k=(.+)$/.exec(header || '');
            assert.ok(m, `a VAPID authorization header: ${header}`);
            const [, token, k] = m;
            const [h, c, sig] = token.split('.');
            const raw = Buffer.from(k, 'base64url');
            const key = crypto.createPublicKey({
                key: {
                    kty: 'EC',
                    crv: 'P-256',
                    x: raw.subarray(1, 33).toString('base64url'),
                    y: raw.subarray(33, 65).toString('base64url'),
                },
                format: 'jwk',
            });
            const ok = crypto.verify(
                'sha256',
                Buffer.from(`${h}.${c}`),
                { key, dsaEncoding: 'ieee-p1363' },
                Buffer.from(sig, 'base64url'),
            );
            assert.ok(ok, 'the VAPID signature verifies against its own key');
            const claims = JSON.parse(Buffer.from(c, 'base64url').toString('utf8'));
            assert.equal(claims.aud, audience, "the audience is the push service's origin");
            assert.ok(claims.exp > Date.now() / 1000, 'and it has not expired');
            assert.match(claims.sub, /^https:|^mailto:/, 'and it says who is pushing');
            return k;
        };

        it('Web Push: a subscribed browser hears the alert, encrypted to it and signed by the node', async () => {
            // The fake push service: records every push, answers as told.
            const pushes = [];
            let answer = 201;
            const server = http.createServer((req, res) => {
                const chunks = [];
                req.on('data', (c) => chunks.push(c));
                req.on('end', () => {
                    pushes.push({
                        path: req.url,
                        headers: req.headers,
                        body: Buffer.concat(chunks),
                    });
                    res.writeHead(answer);
                    res.end();
                });
            });
            await new Promise((r) => server.listen(0, '127.0.0.1', r));
            const origin = `http://127.0.0.1:${server.address().port}`;
            try {
                // The browser: its own keypair and secret, as PushManager.subscribe() would mint.
                const ua = crypto.createECDH('prime256v1');
                ua.generateKeys();
                const auth = crypto.randomBytes(16);
                const key = await (await ada(`api/identity/${adaRoot}/push`)).json();
                assert.equal(
                    Buffer.from(key.public_key, 'base64url').length,
                    65,
                    "the node's key is an uncompressed P-256 point",
                );

                // A subscription the node cannot use is refused at the door.
                const bad = await j(ada, `api/identity/${adaRoot}/push`, {
                    endpoint: 'not a url',
                    keys: { p256dh: 'x', auth: 'y' },
                });
                assert.equal(bad.status, 400, await bad.text());

                const sub = await j(ada, `api/identity/${adaRoot}/push`, {
                    endpoint: `${origin}/push/ada-browser`,
                    keys: {
                        p256dh: ua.getPublicKey().toString('base64url'),
                        auth: auth.toString('base64url'),
                    },
                });
                assert.equal(sub.status, 200, await sub.text());

                assert.equal((await say(bea, beaRoot, 'anyone for toast')).status, 200);
                assert.ok(await heldOnAda('anyone for toast'), "ada's node holds bea's line");
                let got = null;
                for (let i = 0; i < 40 && !got; i++) {
                    got = pushes.find((p) => p.path === '/push/ada-browser');
                    if (!got) await wait(250);
                }
                assert.ok(got, "the node pushed to the browser's endpoint");
                assert.equal(got.headers['content-encoding'], 'aes128gcm');
                assert.ok(Number(got.headers.ttl) > 0, 'with a TTL');
                const signedWith = verifyVapid(got.headers.authorization, origin);
                assert.equal(
                    signedWith,
                    key.public_key,
                    'signed by the key the browser subscribed against',
                );
                const alert = decryptPush(got.body, ua, auth);
                assert.equal(alert.body, 'anyone for toast', 'the browser reads the words');
                assert.match(alert.title, /the kitchen/);
                assert.equal(
                    alert.route,
                    await roomRoute(adaRoot, kitchen),
                    'and knows where the click lands',
                );

                // The diagnostic: a test push, now, reported per service - and marked to show even
                // over a focused tab, since that is where the button is.
                const test = await (await j(ada, `api/identity/${adaRoot}/push/test`, {})).json();
                assert.deepEqual(
                    test.deliveries.map((d) => d.outcome),
                    ['delivered'],
                    JSON.stringify(test),
                );
                assert.equal(test.deliveries[0].service, '127.0.0.1');
                const tested = decryptPush(pushes[pushes.length - 1].body, ua, auth);
                assert.equal(tested.always, true, 'a test push shows even over a focused tab');
                assert.ok(!alert.always, 'an ordinary alert does not');

                // The browser let go (410): the next push forgets the subscription.
                answer = 410;
                const before = pushes.length;
                assert.equal((await say(bea, beaRoot, 'last call for toast')).status, 200);
                assert.ok(await heldOnAda('last call for toast'));
                for (let i = 0; i < 40 && pushes.length === before; i++) await wait(250);
                assert.ok(pushes.length > before, 'the next alert was pushed, and refused');
                let rows = [1];
                for (let i = 0; i < 20 && rows.length; i++) {
                    rows = (
                        await sql(
                            `SELECT 1 AS n FROM push_subscriptions WHERE root_pubkey = '${adaRoot}'`,
                            HOST,
                        )
                    ).rows;
                    if (rows.length) await wait(250);
                }
                assert.equal(rows.length, 0, 'a 410 deletes the subscription');
            } finally {
                server.close();
            }
        });

        it("Web Push: a persona keeps its ten newest browsers, and a refusal is its status, never the far side's words (2026-10-21)", async () => {
            // The far side answers 500 with a page of its own - a router's, in the attack - and the
            // newest browser's endpoint redirects, as the way past the https-only check did.
            const asked = [];
            const server = http.createServer((req, res) => {
                asked.push(req.url);
                req.resume();
                req.on('end', () => {
                    if (req.url === '/push/browser-11') {
                        res.writeHead(302, { location: '/followed' });
                        return res.end();
                    }
                    res.writeHead(500, { 'content-type': 'text/html' });
                    res.end('<title>RT-AC68U admin</title> firmware 3.0.0.4');
                });
            });
            await new Promise((r) => server.listen(0, '127.0.0.1', r));
            const origin = `http://127.0.0.1:${server.address().port}`;
            const subscribe = (n) => {
                const ua = crypto.createECDH('prime256v1');
                ua.generateKeys();
                return j(ada, `api/identity/${adaRoot}/push`, {
                    endpoint: `${origin}/push/browser-${n}`,
                    keys: {
                        p256dh: ua.getPublicKey().toString('base64url'),
                        auth: crypto.randomBytes(16).toString('base64url'),
                    },
                });
            };
            try {
                for (let n = 0; n < 12; n++) {
                    assert.equal((await subscribe(n)).status, 200);
                    await wait(5); // a millisecond apart at least: newest is by time
                }
                const kept = (
                    await sql(
                        `SELECT endpoint FROM push_subscriptions WHERE root_pubkey = '${adaRoot}' ORDER BY endpoint`,
                        HOST,
                    )
                ).rows.map((r) => r.endpoint.replace(`${origin}/push/`, ''));
                assert.equal(kept.length, 10, JSON.stringify(kept));
                assert.ok(
                    !kept.includes('browser-0') && !kept.includes('browser-1'),
                    `the two oldest let go: ${kept}`,
                );

                const test = await (await j(ada, `api/identity/${adaRoot}/push/test`, {})).json();
                assert.equal(test.deliveries.length, 10, 'one push per browser kept');
                const outcomes = test.deliveries.map((d) => d.outcome).sort();
                assert.deepEqual(outcomes, ['refused 302', ...Array(9).fill('refused 500')]);
                assert.doesNotMatch(JSON.stringify(test), /RT-AC68U|firmware/);
                assert.ok(!asked.includes('/followed'), `a redirect is not followed: ${asked}`);
            } finally {
                server.close();
                await sql(`DELETE FROM push_subscriptions WHERE root_pubkey = '${adaRoot}'`, HOST);
            }
        });
    },
);
