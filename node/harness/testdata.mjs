// Populate the currently-running nodes with a vibrant fake network.
//
//   just test-data [personas-per-node] [actions-per-persona] [seed]
//
// Finds every booted node (the dev ports), registers PERSONAS fresh accounts on each - one
// persona per account, named, credentialed - then has every persona perform ACTIONS actions
// drawn from a weighted hat: posting in public, following and trusting strangers across
// nodes, passing each other's posts along, keeping private notebooks, spreading onto other
// nodes. The point is a network worth testing against after a schema wipe, without rebuilding
// it by hand.
//
// EXTENDING IT is the design center, because "populating a vibrant fake network" is a
// permanent testing need, not this script's one-off shape. An action is one entry in ACTIONS:
//
//   { name: 'do-a-thing', weight: 10, run: async (ctx, p, rng) => { ... } }
//
//   - `weight` is its share of the hat - relative, not a percentage.
//   - `p` is the acting persona: { base, root, fetch, bases } (fetch carries their session).
//   - `ctx` is the world: { personas, nodes, rooms, groups, endpointOf(base), lorem(rng),
//     pick(rng, arr), picture, pictures, picturePosts, first, sound } (`rooms` is every chat
//     room opened this run, as { author, doc, base, trusted_only }; `groups` every group founded,
//     as this run knows it; `pictures` the pool post-a-picture draws from (pictures.mjs), and
//     `picturePosts` what it posted; `first` the run's first persona, always a moderator).
//   - Throwing is fine - a failed action is logged and the run continues, because one refused
//     dial must not cost the other twenty thousand actions.
//
// TODO, deliberately left on the surface: richer Marquee (headers, effects - the user span
// arrived with `mention-someone`). Posts with pictures arrived with `post-a-picture`
// (2026-09-08), and draw on a pool each run paints for itself (pictures.mjs, 2026-11-04).
//
// Reproducible: same seed, same network (modulo wall-clock timestamps). The seed prints at
// start; pass it back to replay. Credentials land in testdata-state.json beside this script,
// so any generated persona can be logged into by hand afterwards.
import fs from 'node:fs';
import { httpSession as session } from './http.mjs';
import { WORDS } from '../js/pure/words.js';
import { writeBody } from '../js/pure/drawing.js';
import { makePictures } from './pictures.mjs';

const J = { 'Content-Type': 'application/json' };
// Every generated account's password. Four characters is legal here because the dev nodes
// bind loopback, and the password floor is audience-aware (Config::password_min_len - 8
// facing the network, relaxed on loopback). A strict node refuses these registrations, which
// the birth loop reports rather than silently generating logins that never worked.
const PASSWORD = 'test';

// ---------------------------------------------------------------------------------------------
// The hat.

/// The document apps' STYLES - what a bucket's `app` field is matched against. Kept as a
/// literal rather than derived from js/pure/apps.js so this harness stays free of the UI's
/// module graph; if the app registry gains a style, add it here and the generator seeds it.
const BUCKET_STYLES = ['default'];

/// The labels the generator says about other people's posts - short and few on purpose, so
/// the same word lands on many posts and the display register's stops have distinct sets to
/// show ("everyone's labels" should look different from "people I follow").
/// `nsfw` rides along (2026-09-07) so a seeded feed has posts the default blur list
/// catches - one draw in nine, from anyone who tags.
const LABELS = ['goopy', 'mighty', 'saucy', 'gentle', 'loud', 'nice', 'odd', 'sharp', 'nsfw'];

/// The reaction picker's positive and negative rows (js/emoji.js `POLE_ROWS`; node/src/score.rs `POSITIVE`,
/// `NEGATIVE`) - what the "best" orders score by (2026-09-28). Literals, like BUCKET_STYLES, so this
/// harness stays out of the UI's module graph; a glyph that drifted from the rows would only be a
/// reaction that scores nothing.
const POSITIVE = [
    '\u2764\uFE0F',
    '\u{1F44D}',
    '\u{1F923}',
    '\u{1FAC2}',
    '\u{1F4AF}',
    '\u{1F434}',
    '\u{1F60D}',
    '\u{1F975}',
    '\u{1F60E}',
    '\u{1F446}',
];
const NEGATIVE = [
    '\u{1F44E}',
    '\u{1F4A9}',
    '\u{1F644}',
    '\u{1F92E}',
    '\u{1F922}',
    '\u{1F92C}',
    '\u{1FAE0}',
    '\u{1F976}',
    '\u{1F910}',
    '\u{1F9CC}',
];

/// React to somebody else's post from one of the picker's rows - sometimes twice, since a
/// double-like is a thing people do and the score counts it. Two tags to a person on anybody
/// else's post (the door refuses a third), so the persona's own tally of what it said decides.
async function react(ctx, p, rng, row) {
    p.labels = p.labels || [];
    const feed = await api(p, 'GET', `/api/identity/${p.root}/feed`);
    const said = (item) =>
        p.labels.filter((l) => l.author === item.author && l.doc_id === item.doc_id).length;
    const theirs = (feed.items || []).filter((i) => i.author !== p.root && said(i) < 2);
    const item = ctx.pick(rng, theirs);
    if (!item) return;
    const times = said(item) === 0 && rng() < 0.25 ? 2 : 1;
    const values = [];
    while (values.length < times) {
        const v = ctx.pick(rng, row);
        if (!values.includes(v)) values.push(v);
    }
    for (const value of values) await sayTag(p, item, value);
}

/// Tag a post the feed brought, by its own door: a public post's tag is a public statement, and a
/// group post's rides the group's lane (plans/GROUPS.md, section 7) - never the public chain, which
/// would name a group post in public. Remembered, so it can be taken back.
async function sayTag(p, item, value) {
    if (item.group) {
        await api(
            p,
            'POST',
            `/api/identity/${p.root}/groups/${item.group.id}/docs/${item.doc_id}/labels`,
            { value, present: true },
        );
    } else {
        await api(
            p,
            'PUT',
            `/api/identity/${p.root}/public-annotations/${item.author}/${item.doc_id}`,
            {
                key: 'tag',
                value,
            },
        );
    }
    p.labels.push({
        author: item.author,
        doc_id: item.doc_id,
        value,
        group: item.group ? item.group.id : null,
    });
}

const ACTIONS = [
    {
        name: 'post-in-public',
        weight: 30,
        run: async (ctx, p, rng) => {
            const titled = rng() < 0.7; // untitled posts are a first-class case
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: titled ? ctx.lorem(rng, 1).slice(0, 48).replace(/\.$/, '') : '',
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 3)),
                format: 'marquee',
            });
            // Filed in the feed bucket BEFORE publishing, because that is what the real
            // composer does at mint - and since publish replicates the draft's
            // annotations (ANNOTATIONS.md), skipping it made generator posts publicly
            // bucketless while replies (whose action always filed) said "in: feed" -
            // half a shelf labelled, half not (Curtis, 2026-08-30).
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            const pub = await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`);
            // Remembered, so it can be edited or trashed later.
            if (pub.post_id) p.posts.push({ doc_id: d.doc_id, post_id: pub.post_id });
        },
    },
    {
        name: 'post-trusted-only',
        weight: 4,
        run: async (ctx, p, rng) => {
            // PROJECT_PLAN's Post visibility slice 2: the body goes only to readers this persona publishes
            // trust for; everyone else gets the title and the honest hollow line.
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: ctx.lorem(rng, 1).slice(0, 40).replace(/\.$/, ''),
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 2)),
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`, {
                trusted_only: true,
            });
        },
    },
    {
        name: 'post-settled',
        weight: 4,
        run: async (ctx, p, rng) => {
            // PROJECT_PLAN's Post visibility slice 1: rebroadcast and comment turned off - the share button
            // and reply box vanish everywhere, and the doors refuse with words.
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: ctx.lorem(rng, 1).slice(0, 40).replace(/\.$/, ''),
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 2)),
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`, {
                settled: true,
            });
        },
    },
    {
        name: 'follow-someone',
        weight: 20,
        run: async (ctx, p, rng) => {
            const them = ctx.pick(
                rng,
                ctx.personas.filter((o) => o.root !== p.root),
            );
            if (!them) return;
            // Follow the way a human does: from their page - which, for a persona on
            // another node, is also the fetch that makes the follow feed-capable.
            if (them.base !== p.base) {
                const via = await ctx.endpointOf(them.base);
                await api(p, 'GET', `/api/id/${them.root}/profile?via=${via}`);
            }
            const level = ctx.pick(rng, ['low', 'medium', 'high', 'max']);
            await api(
                p,
                'PUT',
                `/api/identity/${p.root}/private/kv/contact:${them.root}/interest`,
                {
                    value: level,
                },
            );
            // The second dial, drawn independently (person.js offers both): whether what they
            // PASS ALONG arrives too. Not every follow wants it, which is why it is its own
            // rung rather than a consequence of the first - but most of them here do, because
            // a network where nobody accepts rebroadcasts is one where `rebroadcast-something`
            // writes pointers that reach no feed and the feature looks broken in the data.
            if (rng() < 0.6) {
                await api(
                    p,
                    'PUT',
                    `/api/identity/${p.root}/private/kv/contact:${them.root}/interest_rebroadcasts`,
                    { value: ctx.pick(rng, ['low', 'medium', 'high', 'max']) },
                );
            }
        },
    },
    {
        name: 'unfollow-someone',
        weight: 4,
        run: async (ctx, p, rng) => {
            const them = ctx.pick(
                rng,
                ctx.personas.filter((o) => o.root !== p.root),
            );
            if (!them) return;
            // Both dials: an action named "unfollow" that leaves the rebroadcast rung standing
            // would seed a relationship no UI gesture makes, and the reader would go on
            // receiving this person's shares from a contact card that says they follow nobody.
            for (const key of ['interest', 'interest_rebroadcasts']) {
                await api(
                    p,
                    'PUT',
                    `/api/identity/${p.root}/private/kv/contact:${them.root}/${key}`,
                    { value: '' },
                );
            }
        },
    },
    {
        name: 'trust-someone',
        weight: 10,
        run: async (ctx, p, rng) => {
            const them = ctx.pick(
                rng,
                ctx.personas.filter((o) => o.root !== p.root),
            );
            if (!them) return;
            const stop = ctx.pick(rng, ['low', 'medium', 'high', 'max']);
            await api(p, 'PUT', `/api/identity/${p.root}/private/kv/contact:${them.root}/trust`, {
                value: stop,
            });
            if (rng() < 0.3) {
                // Some relationships are kept quiet - publication is the resting state, so
                // the interesting exercise is the withholding path, not the consenting one.
                await api(
                    p,
                    'PUT',
                    `/api/identity/${p.root}/private/kv/contact:${them.root}/edges_public`,
                    {
                        value: 'no',
                    },
                );
            }
        },
    },
    {
        name: 'untrust-someone',
        weight: 3,
        run: async (ctx, p, rng) => {
            const them = ctx.pick(
                rng,
                ctx.personas.filter((o) => o.root !== p.root),
            );
            if (!them) return;
            await api(p, 'PUT', `/api/identity/${p.root}/private/kv/contact:${them.root}/trust`, {
                value: '',
            });
        },
    },
    {
        // A bucket's app-type is its STYLE, not the app's id (js/pure/apps.js: `bucketsForApp`
        // filters on `app.style`). Registering `app: 'notes'` looked right and was invisible -
        // TurboNotes' style is 'default', so the bucket matched no app's rail and the notes
        // filed in it could not be opened from anywhere (Curtis, 2026-08-08, from the UI).
        // Drawing across the real styles also seeds every document app, not just one.
        name: 'keep-a-private-notebook',
        weight: 6,
        run: async (ctx, p, rng) => {
            const name = `${ctx.pick(rng, WORDS)}-${ctx.pick(rng, WORDS)}`;
            const app = ctx.pick(rng, BUCKET_STYLES);
            await api(p, 'POST', `/api/identity/${p.root}/buckets`, { name, app });
            p.buckets.push(name);
        },
    },
    {
        name: 'write-in-private',
        weight: 20,
        run: async (ctx, p, rng) => {
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: ctx.lorem(rng, 1).slice(0, 40),
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 4)),
                format: 'marquee',
            });
            if (p.buckets.length && rng() < 0.8) {
                const bucket = ctx.pick(rng, p.buckets);
                await api(
                    p,
                    'PUT',
                    `/api/identity/${p.root}/docs/${d.doc_id}/buckets/${encodeURIComponent(bucket)}`,
                );
            }
            // Remembered so it can be edited, tagged and filed later - the deep behaviours
            // only exist if a note outlives the round that wrote it.
            p.notes.push({ doc_id: d.doc_id, head: d.version });
        },
    },
    {
        // The commonest thing anyone does with a note: open it again and change it. Each
        // save is a new VERSION asserting its parent, so a persona's notes accumulate real
        // version DAGs rather than one entry apiece.
        name: 'edit-a-private-note',
        weight: 14,
        run: async (ctx, p, rng) => {
            const note = ctx.pick(rng, p.notes);
            if (!note) return;
            const saved = await api(p, 'PUT', `/api/identity/${p.root}/docs/${note.doc_id}`, {
                title: ctx.lorem(rng, 1).slice(0, 40),
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 5)),
                parents: [note.head],
                format: 'marquee',
            });
            note.head = saved.version; // the next edit forks from here, not from genesis
        },
    },
    {
        // A private fact about a document (PROJECT_PLAN, Annotations) - the doc-meta chain,
        // which nothing else in this set exercises.
        name: 'tag-a-private-note',
        weight: 10,
        run: async (ctx, p, rng) => {
            const note = ctx.pick(rng, p.notes);
            if (!note) return;
            // Mostly the wordlist (a long tail of tags), sometimes the short label set - so
            // an author's own published post can carry `nsfw` and the default blur has
            // something to catch (2026-09-07).
            const tag = rng() < 0.125 ? ctx.pick(rng, LABELS) : ctx.pick(rng, WORDS);
            await api(
                p,
                'PUT',
                `/api/identity/${p.root}/docs/${note.doc_id}/annotations/tags/${encodeURIComponent(tag)}`,
            );
        },
    },
    {
        // Taxonomies: ordered lists whose membership is per-element facts. Starts one if this
        // persona has none, so the action is useful from the first time it is drawn.
        name: 'file-a-note-in-a-list',
        weight: 8,
        run: async (ctx, p, rng) => {
            const note = ctx.pick(rng, p.notes);
            if (!note) return;
            if (!p.taxonomies.length || rng() < 0.25) {
                const made = await api(p, 'POST', `/api/identity/${p.root}/taxonomies`, {
                    title: `${ctx.pick(rng, WORDS)} ${ctx.pick(rng, WORDS)}`,
                });
                p.taxonomies.push(made.taxonomy_id);
            }
            const list = ctx.pick(rng, p.taxonomies);
            await api(
                p,
                'PUT',
                `/api/identity/${p.root}/taxonomies/${list}/members/${note.doc_id}`,
                {},
            );
        },
    },
    {
        // A picture into a private notebook. Deliberately the SMALLEST fixture we have
        // (its_webp.webp, ~11KB): this rides the ingest pipeline - quarantine, transcode to
        // canonical AVIF, thumbnail - which is the most expensive single act in the set, so
        // its weight is low and its bytes are few.
        name: 'upload-a-picture',
        weight: 4,
        run: async (ctx, p, rng) => {
            const title = ctx.lorem(rng, 1).slice(0, 32).replace(/\.$/, '');
            const made = await upload(
                p,
                `/api/identity/${p.root}/docs/binary` +
                    `?title=${encodeURIComponent(title)}&parents=`,
                ctx.picture,
            );
            if (!made.doc_id) return;
            if (p.buckets.length) {
                const bucket = ctx.pick(rng, p.buckets);
                await api(
                    p,
                    'PUT',
                    `/api/identity/${p.root}/docs/${made.doc_id}/buckets/${encodeURIComponent(bucket)}`,
                );
            }
        },
    },
    {
        // A picture in public (2026-09-08): upload the harness's picture, wait for the
        // ingest to crush it, write a post that embeds it in the picker's own spelling,
        // and publish riding the bake - the same road the composer takes, so a seeded
        // feed has cards with pictures, twins on the public shelf, and something for the
        // copy door to carry. Bounded waits: a slow ingest just costs one action.
        name: 'post-a-picture',
        weight: 6,
        run: async (ctx, p, rng) => {
            const pic = ctx.pick(
                rng,
                ctx.pictures.filter((x) => !x.retired),
            );
            if (pic) await postPicture(ctx, p, rng, pic);
        },
    },
    {
        // A little book (2026-09-08): a fresh notebook with three or four pages, two of
        // them nested under a part, its tree named for the notebook the way the wiki does,
        // switched to book mode and asked to roll out - the same road the notes app takes
        // (PROJECT_PLAN's Books). The rollout itself is the sweep's, on its own beat, so
        // the action returns at once rather than holding every persona's turn; a seeded
        // shelf has its books within a minute of the run.
        name: 'publish-a-little-book',
        weight: 3,
        run: async (ctx, p, rng) => {
            const book = await littleBook(ctx, p, rng);
            await api(
                p,
                'POST',
                `/api/identity/${p.root}/books/${encodeURIComponent(book.name)}/rollout`,
                {},
            );
            p.books.push(book);
        },
    },
    {
        // A little book into one of the persona's groups, for its members alone (plans/GROUPS.md,
        // 11b): every page the group's, part of the book, the book on the group's page.
        name: 'publish-a-book-into-a-group',
        weight: 2,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.members.has(p.root)),
            );
            if (!g) return;
            const book = await littleBook(ctx, p, rng);
            await api(
                p,
                'POST',
                `/api/identity/${p.root}/books/${encodeURIComponent(book.name)}/rollout`,
                { group: g.group },
            );
            p.books.push({ ...book, group: g.group });
        },
    },
    {
        // A little book in public as a public group (plans/PUBLIC_GROUPS.md): the public book, which
        // the group counts as its own.
        name: 'publish-a-book-as-a-public-group',
        weight: 2,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.public && x.members.has(p.root)),
            );
            if (!g) return;
            const book = await littleBook(ctx, p, rng);
            await api(
                p,
                'POST',
                `/api/identity/${p.root}/books/${encodeURIComponent(book.name)}/rollout`,
                { as_group: g.group },
            );
            p.books.push({ ...book, as_group: g.group });
        },
    },
    // Moderation (plans/MODERATION.md; Curtis, 2026-11-04): moderators to trust, reports to fill
    // their queues, and public lists to take - so the content control tabs and the server settings'
    // Moderation page have something to show. A development build's node allows reports
    // unless its operator says otherwise (reports.rs), and the run's first persona is always a
    // moderator (`moderate`, below the births).
    {
        name: 'become-a-moderator',
        weight: 2,
        run: async (ctx, p, rng) => {
            await moderate(p, { reach: rng() < 0.5 ? 2 : 1, strangers: rng() < 0.6 });
        },
    },
    {
        // Trust a moderator to moderate for you: their public lists apply to you, and your
        // reports go to them.
        name: 'follow-a-moderator',
        weight: 6,
        run: async (ctx, p, rng) => {
            const them = ctx.pick(
                rng,
                ctx.personas.filter(
                    (o) => o.moderator && o.root !== p.root && !p.moderators.includes(o.root),
                ),
            );
            if (them) await trustToModerate(ctx, p, them);
        },
    },
    {
        // Report to the moderators you trust. Mostly a post, the report form's road (report.js):
        // the post, its author, and why. Half of those are a picture posted on this persona's node;
        // else anything the feed brought, or any post from this node, which is already here to sign
        // over. The rest are what the server takes and no form sends yet, so the queue shows them
        // too: a person with no post named, and a node, with one of its posts when this persona's
        // own node can vouch for it. Someone with no moderator yet picks one first, as a person
        // would. Child-abuse reports are the run's last act (`The last act`, below).
        name: 'report-content',
        weight: 10,
        run: async (ctx, p, rng) => {
            if (!p.moderators.length) {
                const them = ctx.pick(
                    rng,
                    ctx.personas.filter((o) => o.moderator && o.root !== p.root),
                );
                if (!them) return;
                await trustToModerate(ctx, p, them);
            }
            const shape = rng();
            if (shape < 0.2) {
                const them = ctx.pick(
                    rng,
                    ctx.personas.filter((o) => o.root !== p.root),
                );
                if (them) await reportPerson(p, them.root, ctx.pick(rng, REPORT_REASONS));
                return;
            }
            if (shape < 0.4) {
                const base = ctx.pick(rng, nodes);
                const posts = ctx.personas
                    .filter((o) => base === p.base && o.base === base && o.root !== p.root)
                    .flatMap((o) => o.posts.map((x) => ({ author: o.root, doc_id: x.post_id })));
                const item = rng() < 0.5 ? ctx.pick(rng, posts) : undefined;
                await reportNode(p, base, ctx.pick(rng, REPORT_REASONS), item);
                return;
            }
            const pictures = picturesHere(ctx, p);
            if (pictures.length && rng() < 0.5) {
                const pic = ctx.pick(rng, pictures);
                await reportPicture(ctx, p, pic, ctx.pick(rng, REPORT_REASONS));
                return;
            }
            const feed = await api(p, 'GET', `/api/identity/${p.root}/feed`);
            const seen = (feed.items || [])
                .filter((i) => i.author !== p.root && !i.group && !i.feed)
                .map((i) => ({ author: i.author, doc_id: i.doc_id }));
            const here = ctx.personas
                .filter((o) => o.base === p.base && o.root !== p.root)
                .flatMap((o) => o.posts.map((x) => ({ author: o.root, doc_id: x.post_id })));
            const item = ctx.pick(rng, [...seen, ...here]);
            if (!item) return;
            await api(p, 'POST', `/api/identity/${p.root}/reports`, {
                kind: 'persona',
                target: item.author,
                reason: ctx.pick(rng, REPORT_REASONS),
                item,
            });
        },
    },
    {
        // Put something on your public list, as the block modal's Public Warning and Public Block
        // do (blockmodal.js), and the Blocklist tab's picture form: whoever trusts you to moderate
        // takes it. Half the time a picture posted on this node, else someone the feed brought -
        // mostly a warning, sometimes a block. A block from whoever the server's administrator
        // takes lists from is the server's too, so that picture's family is retired - and once
        // half the pool has gone that way they warn instead, so a run keeps pictures to look at.
        name: 'block-content',
        weight: 3,
        run: async (ctx, p, rng) => {
            const pictures = picturesHere(ctx, p);
            const asked = rng() < 0.7 ? 'warn' : 'block';
            if (pictures.length && rng() < 0.5) {
                const pic = ctx.pick(rng, pictures);
                const forServer = p === ctx.first || ctx.first.moderators.includes(p.root);
                const families = new Set(ctx.pictures.map((x) => x.family)).size;
                const gone = new Set(ctx.pictures.filter((x) => x.retired).map((x) => x.family));
                const level = forServer && gone.size * 2 >= families ? 'warn' : asked;
                if (forServer && level === 'block') retire(ctx, pic.family);
                await api(p, 'POST', `/api/identity/${p.root}/moderation/by-address`, {
                    address: `/ringtome/user/${pic.author}/doc/${pic.twin}/body`,
                    level,
                    reason: ctx.pick(rng, REPORT_REASONS),
                });
                return;
            }
            const feed = await api(p, 'GET', `/api/identity/${p.root}/feed`);
            const theirs = (feed.items || []).filter((i) => i.author !== p.root && !i.feed);
            const item = ctx.pick(rng, theirs);
            if (!item) return;
            await api(p, 'PUT', `/api/identity/${p.root}/moderation/persona/${item.author}`, {
                level: asked,
                reason: ctx.pick(rng, REPORT_REASONS),
            });
        },
    },
    {
        name: 'go-public',
        weight: 4,
        run: async (ctx, p) => {
            // Serve: consent to the anonymous shelf and the directory. Idempotent.
            await api(p, 'POST', `/api/identity/${p.root}/serve`);
            p.served = true; // visible now: a persona `mention-someone` may name
        },
    },
    {
        // A mention (2026-09-06): a post that names one VISIBLE person with a user card.
        // Inline when the sentence has words around it - `[user id=/id/...]Name[/user]`, the
        // shape the `@` picker fills mid-sentence - or the block card on a line of its own.
        // Publish restates the card as a mention statement and rings the named person's
        // bell by whichever road applies, so a seeded network has "mentioned you in" rows
        // and cards to look at. Only the served are named: a card naming a dark persona is
        // one nobody can dress, and no button reaches it. Early rounds find nobody public
        // and return silently, like the share action.
        name: 'mention-someone',
        weight: 8,
        run: async (ctx, p, rng) => {
            const them = ctx.pick(
                rng,
                ctx.personas.filter((o) => o.root !== p.root && o.served),
            );
            if (!them) return;
            // Meet them first when they live elsewhere, as the picker's directory implies
            // - so the card can dress itself with their name on this node.
            if (them.base !== p.base) {
                const via = await ctx.endpointOf(them.base);
                await api(p, 'GET', `/api/id/${them.root}/profile?via=${via}`);
            }
            const { speakable } = await import('../js/speakable.js');
            const address = speakable(them.root);
            const inline = rng() < 0.6;
            const card = inline
                ? `[user id=/id/${address}]${them.name}[/user]`
                : `:::user id=/id/${address}:::`;
            const body = inline
                ? `${ctx.lorem(rng, 1).replace(/\.$/, '')} ${card} ${ctx.lorem(rng, 1)}`
                : `${ctx.lorem(rng, 1)}\n\n${card}\n\n${ctx.lorem(rng, 1)}`;
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: rng() < 0.5 ? `For ${them.name}` : '',
                body,
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`);
        },
    },
    {
        // Pass someone else's post along. Drawn from the persona's OWN FEED rather than from
        // the roster, because that is the only honest source: you can share what has reached
        // you, and what has reached you is the product of follows, sync and time. A generator
        // that shared by picking a random stranger's doc_id would exercise a path no button
        // in the UI can reach.
        //
        // The version is deliberately omitted, which asks the node to endorse what it
        // currently holds - the handler's argument for that being the honest answer to "what
        // did the sharer see". Early rounds mostly find an empty feed and return silently;
        // the action gets interesting once posting and syncing have had a few rounds to run.
        name: 'rebroadcast-something',
        weight: 10,
        run: async (ctx, p, rng) => {
            const feed = await api(p, 'GET', `/api/identity/${p.root}/feed`);
            const theirs = (feed.items || [])
                .filter((i) => !i.trusted_only && !i.settled) // a sealed or settled post is not passed along (2026-09-08)
                .filter((i) => !i.group) // nor a group post: it stays in its group (GROUPS.md §7)
                .filter(
                    (i) =>
                        i.author !== p.root &&
                        !p.shares.some((s) => s.author === i.author && s.doc_id === i.doc_id),
                );
            // Half the time, prefer something that reached this persona BY a share. Uniform
            // draws make a network where every post is passed along at most once, so the
            // crowd behind a row - `via_count`, `via_others`, the whole "Sam and four others"
            // shape - is a coincidence that 240 actions never once produced. Re-sharing what
            // was passed to you is also just what virality IS, so the bias models the thing
            // rather than merely manufacturing the test case.
            const passed = theirs.filter((i) => i.via);
            const item = ctx.pick(rng, passed.length && rng() < 0.5 ? passed : theirs);
            if (!item) return;
            await api(p, 'POST', `/api/identity/${p.root}/rebroadcasts`, {
                author: item.author,
                doc_id: item.doc_id,
            });
            p.shares.push({ author: item.author, doc_id: item.doc_id });
        },
    },
    {
        // A reply is rebroadcast plus your own words (PROJECT_PLAN's Replies): answer something the
        // feed brought, the way the permalink's reply box does - the same three acts, so
        // the seeded network exercises the pins, the comment notices, the quote-cards, and
        // the thread pages all at once. Biased toward posts that are THEMSELVES replies
        // once those exist: a thread is the shape under test, and uniform draws make a
        // network of one-deep stubs where the nested case (root-copy, the second pin, the
        // root author's share murmur) never fires. Early rounds mostly find an empty feed
        // and return silently, like the share action above; a rare blind-reply 400 (a row
        // whose header left between journal and answer) is a logged failure and fine.
        name: 'reply-to-something',
        weight: 12,
        run: async (ctx, p, rng) => {
            const feed = await api(p, 'GET', `/api/identity/${p.root}/feed`);
            // Never a group post, which this action's public reply can't answer, never a room,
            // which is answered by saying something in it ("say it in the room instead"), and
            // never a post with comments off, which the app offers no reply on.
            const theirs = (feed.items || []).filter(
                (i) => i.author !== p.root && !i.group && i.format !== 'room' && !i.settled,
            );
            const inThread = theirs.filter((i) => i.reply_to);
            const item = ctx.pick(rng, inThread.length && rng() < 0.4 ? inThread : theirs);
            if (!item) return;
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: '',
                body: ctx.lorem(rng, 1),
                format: 'plaintext',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`, {
                reply_to: { author: item.author, doc_id: item.doc_id },
            });
        },
    },
    {
        // A public annotation of somebody else's post (ANNOTATIONS.md): a statement on THIS
        // persona's own chain naming their post - "goopy", says Mara - which reaches the
        // author and their followers by subscription, bylined with the annotator. Drawn
        // from the feed like a share or a reply, so only posts this persona can actually
        // see get labelled; a small vocabulary so the same tag lands on many posts and the
        // provenance ("— name") has something to distinguish. One in six retracts a label
        // this persona said earlier - the LWW tombstone path, exercised in the data.
        name: 'tag-someones-post',
        weight: 10,
        run: async (ctx, p, rng) => {
            p.labels = p.labels || [];
            if (p.labels.length && rng() < 1 / 6) {
                const said = ctx.pick(rng, p.labels);
                if (said.group)
                    await api(
                        p,
                        'POST',
                        `/api/identity/${p.root}/groups/${said.group}/docs/${said.doc_id}/labels`,
                        { value: said.value, present: false },
                    );
                else
                    await api(
                        p,
                        'DELETE',
                        `/api/identity/${p.root}/public-annotations/${said.author}/${said.doc_id}/tag/${encodeURIComponent(said.value)}`,
                    );
                p.labels = p.labels.filter((l) => l !== said);
                return;
            }
            const feed = await api(p, 'GET', `/api/identity/${p.root}/feed`);
            // Two tags to a person on anybody else's post - words and reactions alike.
            const said = (i) =>
                p.labels.filter((l) => l.author === i.author && l.doc_id === i.doc_id).length;
            const theirs = (feed.items || []).filter((i) => i.author !== p.root && said(i) < 2);
            const item = ctx.pick(rng, theirs);
            if (!item) return;
            await sayTag(p, item, ctx.pick(rng, LABELS));
        },
    },
    {
        // A positive reaction (2026-09-28): what gives the "best" orders something to rank, and the
        // chips their green. Commoner than a negative one - people like more than they dislike.
        name: 'react-positively',
        weight: 8,
        run: (ctx, p, rng) => react(ctx, p, rng, POSITIVE),
    },
    {
        // ...and a negative one: the red chips, and posts that sink.
        name: 'react-negatively',
        weight: 4,
        run: (ctx, p, rng) => react(ctx, p, rng, NEGATIVE),
    },
    {
        // Standing behind a post is a claim in the present tense, so somebody has to stop
        // making it. Rare on purpose - withdrawal is the unusual act - but not absent, because
        // it is the only thing that seeds a feed row whose lead sharer has to be recomputed
        // (and, when it was the only sharer, the orphaned row NEXT_STEPS is still chewing on).
        name: 'withdraw-a-share',
        weight: 2,
        run: async (ctx, p, rng) => {
            const held = ctx.pick(rng, p.shares);
            if (!held) return;
            await api(p, 'POST', `/api/identity/${p.root}/rebroadcasts`, {
                author: held.author,
                doc_id: held.doc_id,
                retract: true,
            });
            p.shares = p.shares.filter((s) => s !== held);
        },
    },
    {
        name: 'spread-to-another-node',
        weight: 2,
        run: async (ctx, p, rng) => {
            // The add-a-node ceremony, whole: a fresh account on the target node begins,
            // the persona's own session grants, the target completes. Afterwards the persona
            // lives on both - true MIGRATION (departing the old node) is a retirement flow,
            // and an extension for the day the hat wants it.
            const elsewhere = ctx.nodes.filter((base) => !p.bases.includes(base));
            const target = ctx.pick(rng, elsewhere);
            if (!target) return;
            const s = session(target);
            // The same login on the other node: hammer-lantern signs in wherever their
            // persona lives. The pair is usually free there; a rare clash gets a suffix.
            let username = p.username;
            let creds = JSON.stringify({ username, password: PASSWORD, agreed: true });
            let reg = await s.fetch('/api/auth/register', {
                method: 'POST',
                headers: J,
                body: creds,
            });
            if (reg.status >= 400) {
                username = `${p.username}-${1 + Math.floor(rng() * 98)}`;
                creds = JSON.stringify({ username, password: PASSWORD, agreed: true });
                reg = await s.fetch('/api/auth/register', {
                    method: 'POST',
                    headers: J,
                    body: creds,
                });
                if (reg.status >= 400) return;
            }
            await s.fetch('/api/auth/login', { method: 'POST', headers: J, body: creds });
            const begin = await (
                await s.fetch('/api/identity/adopt/begin', { method: 'POST', headers: J })
            ).json();
            const grant = await api(p, 'POST', `/api/identity/${p.root}/nodes`, {
                code: begin.code,
            });
            const done = await s.fetch('/api/identity/adopt/complete', {
                method: 'POST',
                headers: J,
                body: JSON.stringify({ code: grant.code }),
            });
            if (done.status === 200) p.bases.push(target);
        },
    },
    {
        // A chat room (CHAT.md): a post filed in the chat bucket and published as a room.
        // The room goes on the world's list so anyone may wander in later; one draw in six
        // seals it to the creator's trusted circle, so the seeded network has doors that
        // refuse as well as doors that open.
        name: 'open-a-chat-room',
        weight: 4,
        run: async (ctx, p, rng) => {
            const trusted_only = rng() < 1 / 6;
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: ctx.lorem(rng, 1).slice(0, 32).replace(/[.,]$/, ''),
                body: ctx.lorem(rng, 1),
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/chat`);
            const pub = await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`, {
                room: true,
                trusted_only,
            });
            ctx.rooms.push({ author: p.root, doc: pub.post_id, base: p.base, trusted_only });
        },
    },
    {
        // Talk: enter a room somebody opened and say three things in it. A room on another
        // node is reached the way a human reaches it - by the creator's page, which is the
        // fetch that brings the room's post here - and the door may take a moment to know
        // the room, so the knock retries briefly. Sealed rooms are left to their creators
        // (a refused knock would only be a logged failure).
        name: 'talk-in-a-chat-room',
        weight: 10,
        run: async (ctx, p, rng) => {
            const open = ctx.rooms.filter((r) => !r.trusted_only || r.author === p.root);
            const room = ctx.pick(rng, open);
            if (!room) return;
            if (room.author !== p.root && room.base !== p.base) {
                const via = await ctx.endpointOf(room.base);
                await api(p, 'GET', `/api/id/${room.author}/profile?via=${via}`);
            }
            let entered = false;
            for (let tries = 0; tries < 6 && !entered; tries++) {
                const knock = await p.fetch(
                    `/api/identity/${p.root}/rooms/${room.author}/${room.doc}`,
                );
                if (knock.status === 200) entered = true;
                else if (tries < 5) await new Promise((res) => setTimeout(res, 300));
                else
                    throw new Error(
                        `GET room ${room.doc} -> ${knock.status} ${(await knock.text()).slice(0, 120)}`,
                    );
            }
            for (let i = 0; i < 3; i++) {
                const words = ctx.lorem(rng, 1).split('. ')[0].slice(0, 120);
                await api(
                    p,
                    'POST',
                    `/api/identity/${p.root}/rooms/${room.author}/${room.doc}/messages`,
                    { words },
                );
            }
        },
    },
    // ---- Groups (plans/GROUPS.md). The world keeps what this run knows of each group - who
    // founded it, who's in, who's an owner, who's banned, who's waiting on an invite, and its
    // posts - refreshed from every roster a group route answers. It may lag the truth (a
    // senior's refusal, a member who left on another node), which costs a logged failure.
    {
        name: 'found-a-group',
        weight: 1.5,
        run: async (ctx, p, rng) => {
            const name = `the ${ctx.pick(rng, WORDS)} ${ctx.pick(rng, ['club', 'bunch', 'society', 'gang', 'circle', 'team'])}`;
            // About four in ten public (plans/PUBLIC_GROUPS.md): its roster for anyone to see, and
            // its members posting in public as it.
            const isPublic = rng() < 0.4;
            const made = await api(p, 'POST', `/api/identity/${p.root}/groups`, {
                name,
                public: isPublic,
            });
            const g = {
                group: made.group,
                name,
                public: isPublic,
                founder: p.root,
                members: new Set([p.root]),
                owners: new Set([p.root]),
                banned: new Set(),
                invites: new Map(),
                posts: [],
            };
            ctx.groups.push(g);
        },
    },
    {
        // An owner invites someone; the invite rings their bell through the notifications
        // pipeline, and `join-a-group` takes it up later, on the invitee's own turn. Someone on
        // another node is looked up first, as anyone inviting a person has.
        name: 'invite-someone-to-a-group',
        weight: 14,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.owners.has(p.root)),
            );
            if (!g) return;
            const r = await freshRoster(p, g);
            if (!r) return;
            const invited = new Set(r.invited || []);
            const them = ctx.pick(
                rng,
                ctx.personas.filter(
                    (o) =>
                        !g.members.has(o.root) &&
                        !g.banned.has(o.root) &&
                        !g.invites.has(o.root) &&
                        !invited.has(o.root),
                ),
            );
            if (!them) return;
            if (them.base !== p.base) {
                const via = await ctx.endpointOf(them.base);
                await api(p, 'GET', `/api/id/${them.root}/profile?via=${via}`);
            }
            const token = await groupAct(p, g, 'invites', { invitee: them.root });
            g.invites.set(them.root, token);
        },
    },
    {
        // Most invites are taken up, so this draws often: it costs nothing to a persona who
        // holds no invite.
        name: 'join-a-group',
        weight: 30,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.invites.has(p.root)),
            );
            if (!g) return;
            const token = g.invites.get(p.root);
            g.invites.delete(p.root);
            noteRoster(
                g,
                await groupAct(p, g, 'join', {
                    invite: token.invite,
                    founder: token.founder,
                    inviter: token.inviter,
                    via: token.via,
                }),
            );
            g.members.add(p.root);
            await groupAct(p, g, 'sync');
        },
    },
    {
        name: 'leave-a-group',
        weight: 2,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.members.has(p.root) && x.founder !== p.root),
            );
            if (!g) return;
            await groupAct(p, g, 'leave');
            g.members.delete(p.root);
            g.owners.delete(p.root);
        },
    },
    {
        name: 'make-someone-an-owner',
        weight: 4,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.owners.has(p.root)),
            );
            if (!g || !(await freshRoster(p, g))) return;
            const them = ctx.pick(
                rng,
                [...g.members].filter((r) => !g.owners.has(r)),
            );
            if (!them) return;
            noteRoster(g, await groupAct(p, g, 'appoint', { target: them }));
            g.owners.add(them);
        },
    },
    {
        // Removal, and one in three a ban: an owner's act against someone junior (`removable`).
        name: 'remove-someone-from-a-group',
        weight: 3,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.owners.has(p.root)),
            );
            if (!g || !(await freshRoster(p, g))) return;
            const them = ctx.pick(rng, removable(g, p));
            if (!them) return;
            const ban = rng() < 1 / 3;
            noteRoster(g, await groupAct(p, g, 'remove', { target: them, ban }));
            g.members.delete(them);
            g.owners.delete(them);
            if (ban) g.banned.add(them);
        },
    },
    {
        name: 'ban-someone-from-a-group',
        weight: 1.5,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.owners.has(p.root)),
            );
            if (!g || !(await freshRoster(p, g))) return;
            const them = ctx.pick(rng, removable(g, p));
            if (!them) return;
            noteRoster(g, await groupAct(p, g, 'remove', { target: them, ban: true }));
            g.members.delete(them);
            g.owners.delete(them);
            g.banned.add(them);
        },
    },
    {
        // A post to a group, as the feed's composer makes one: a draft, then the group's publish
        // door. Then a sync, so the other members' nodes have it soon.
        name: 'post-to-a-group',
        weight: 20,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.members.has(p.root)),
            );
            if (!g) return;
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: rng() < 0.6 ? ctx.lorem(rng, 1).slice(0, 40).replace(/\.$/, '') : '',
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 2)),
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            const made = await groupAct(p, g, 'publish', { doc: d.doc_id });
            if (made.post) g.posts.push({ post: made.post, author: p.root });
            await groupAct(p, g, 'sync');
        },
    },
    {
        // A post in public as a public group (plans/PUBLIC_GROUPS.md): the persona's own public post,
        // which their public lane claims for the group - so it reaches their followers, and the
        // group's, wearing its band.
        name: 'post-in-public-as-a-group',
        weight: 10,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.public && x.members.has(p.root)),
            );
            if (!g) return;
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: rng() < 0.6 ? ctx.lorem(rng, 1).slice(0, 40).replace(/\.$/, '') : '',
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 2)),
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            const made = await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`, {
                as_group: g.group,
            });
            if (made.post_id) p.posts.push({ doc_id: d.doc_id, post_id: made.post_id });
            await groupAct(p, g, 'sync');
        },
    },
    {
        // Someone outside a public group follows it (ruling 7): its public posts come to their feed
        // direct. The follow says where the group's page was answered and who's in it, as the
        // page's button does, for a node that holds none of it yet.
        name: 'follow-a-public-group',
        weight: 3,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.public && !x.members.has(p.root)),
            );
            if (!g) return;
            const founder = ctx.personas.find((q) => q.root === g.founder);
            if (!founder) return;
            const page = await api(founder, 'GET', `/api/groups/${g.group}/public`);
            await api(p, 'POST', `/api/identity/${p.root}/groups/${g.group}/follow`, {
                via: page.endpoint ? [page.endpoint] : [],
                members: [page.founder, ...(page.members || []).map((m) => m.root)],
            });
        },
    },
    {
        // An owner hides someone else's post; one in four is shown again later.
        name: 'hide-something-in-a-group',
        weight: 4,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter((x) => x.owners.has(p.root) && x.posts.length),
            );
            if (!g || !(await freshRoster(p, g))) return;
            const hidden = g.posts.filter((x) => x.hidden);
            if (hidden.length && rng() < 0.25) {
                const one = ctx.pick(rng, hidden);
                await groupAct(p, g, `docs/${one.post}/hide`, { hidden: false });
                one.hidden = false;
                return;
            }
            const one = ctx.pick(
                rng,
                g.posts.filter((x) => x.author !== p.root && !x.hidden),
            );
            if (!one) return;
            await groupAct(p, g, `docs/${one.post}/hide`, { hidden: true });
            one.hidden = true;
        },
    },
    {
        name: 'take-down-a-group-post',
        weight: 3,
        run: async (ctx, p, rng) => {
            const g = ctx.pick(
                rng,
                ctx.groups.filter(
                    (x) => x.members.has(p.root) && x.posts.some((y) => y.author === p.root),
                ),
            );
            if (!g) return;
            const one = ctx.pick(
                rng,
                g.posts.filter((y) => y.author === p.root),
            );
            await groupAct(p, g, `docs/${one.post}/retract`);
            g.posts = g.posts.filter((y) => y !== one);
        },
    },

    // ---- Your own posts, revisited.
    {
        // An edit to a public post: the draft's words change, and publishing again says them.
        name: 'edit-a-public-post',
        weight: 4,
        run: async (ctx, p, rng) => {
            const mine = ctx.pick(rng, p.posts);
            if (!mine) return;
            await rewrite(ctx, p, rng, mine.doc_id);
            await api(p, 'POST', `/api/identity/${p.root}/docs/${mine.doc_id}/publish`);
        },
    },
    {
        name: 'trash-a-public-post',
        weight: 2,
        run: async (ctx, p, rng) => {
            const mine = ctx.pick(rng, p.posts);
            if (!mine) return;
            await api(p, 'DELETE', `/api/identity/${p.root}/posts/${mine.post_id}`);
            p.posts = p.posts.filter((x) => x !== mine);
        },
    },
    {
        // A page of one of this persona's books, revised, and the book rolled out again - which
        // re-publishes the changed page.
        name: 'edit-a-book-page',
        weight: 2,
        run: async (ctx, p, rng) => {
            const book = ctx.pick(rng, p.books);
            if (!book) return;
            await rewrite(ctx, p, rng, ctx.pick(rng, book.pages));
            await api(
                p,
                'POST',
                `/api/identity/${p.root}/books/${encodeURIComponent(book.name)}/rollout`,
                {},
            );
        },
    },
    {
        // A post dated 1995 (PUBLISH.md's claimed date): the feed sorts it back there, and its
        // card says when it was really written.
        name: 'post-from-1995',
        weight: 3,
        run: async (ctx, p, rng) => {
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: ctx.lorem(rng, 1).slice(0, 40).replace(/\.$/, ''),
                body: ctx.lorem(rng, 1 + Math.floor(rng() * 2)),
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            await api(
                p,
                'PUT',
                `/api/identity/${p.root}/docs/${d.doc_id}/annotations/fields/display_date`,
                { value: dayIn1995(rng) },
            );
            const pub = await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`);
            if (pub.post_id) p.posts.push({ doc_id: d.doc_id, post_id: pub.post_id });
        },
    },
    {
        // A sound in public: the harness's smallest one (buck-cover.opus, ~16KB, already the
        // canonical codec), embedded and published riding the bake, as a picture is.
        name: 'post-a-sound',
        weight: 2,
        run: async (ctx, p, rng) => {
            const title = ctx.lorem(rng, 1).slice(0, 32).replace(/\.$/, '');
            const made = await upload(
                p,
                `/api/identity/${p.root}/docs/binary?title=${encodeURIComponent(title)}&parents=`,
                ctx.sound,
            );
            if (!made.doc_id) throw new Error('upload gave no doc_id');
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${made.doc_id}/buckets/feed`);
            await ingested(p, made.doc_id);
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: rng() < 0.6 ? title : '',
                body: `${ctx.lorem(rng, 1)}\n\n![${title}](/api/identity/${p.root}/docs/${made.doc_id}/body/sound.opus)`,
                format: 'marquee',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
            await publishBaking(p, d.doc_id);
        },
    },

    // ---- Drawings (DRAWING.md): strokes as a document, published as a picture.
    {
        name: 'make-a-drawing',
        weight: 4,
        run: async (ctx, p, rng) => {
            const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
                title: `a ${ctx.pick(rng, WORDS)} horse`,
                body: writeBody({ strokes: strokes(rng), undone: [] }),
                format: 'drawing',
            });
            await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/drawing`);
            p.drawings.push({ doc_id: d.doc_id, published: false });
        },
    },
    {
        // Publishing sends the page's flattened picture; the harness has no canvas, so it sends
        // its one picture, which the node launders as it would the real one. One in four is
        // dated 1995 first.
        name: 'publish-a-drawing',
        weight: 3,
        run: async (ctx, p, rng) => {
            const drawing = ctx.pick(
                rng,
                p.drawings.filter((x) => !x.published),
            );
            if (!drawing) return;
            if (rng() < 0.25)
                await api(
                    p,
                    'PUT',
                    `/api/identity/${p.root}/docs/${drawing.doc_id}/annotations/fields/display_date`,
                    { value: dayIn1995(rng) },
                );
            await upload(
                p,
                `/api/identity/${p.root}/docs/${drawing.doc_id}/publish/drawing?tz_offset_min=0`,
                ctx.picture,
            );
            drawing.published = true;
        },
    },
    {
        name: 'publish-a-drawing-from-1995',
        weight: 1,
        run: async (ctx, p, rng) => {
            const drawing = ctx.pick(
                rng,
                p.drawings.filter((x) => !x.published),
            );
            if (!drawing) return;
            await api(
                p,
                'PUT',
                `/api/identity/${p.root}/docs/${drawing.doc_id}/annotations/fields/display_date`,
                { value: dayIn1995(rng) },
            );
            await upload(
                p,
                `/api/identity/${p.root}/docs/${drawing.doc_id}/publish/drawing?tz_offset_min=0`,
                ctx.picture,
            );
            drawing.published = true;
        },
    },
];

// ---------------------------------------------------------------------------------------------
// Small machinery.

/// POST raw bytes (the binary-upload door: query-string metadata, body is the file). Its own
/// helper because `api` JSON-encodes everything it is handed, and an image is not JSON.
/// Why someone reports a post or lists a person - short, so a queue reads at a glance.
const REPORT_REASONS = [
    'spam, all of it',
    'this is not a horse',
    'rude in the replies',
    'posting the same thing over and over',
    'stolen art',
    'mean about ponies',
    '',
];

/// Post one of the pool's pictures, the whole road: see `post-a-picture`.
async function postPicture(ctx, p, rng, pic) {
    const title = ctx.lorem(rng, 1).slice(0, 32).replace(/\.$/, '');
    const made = await upload(
        p,
        `/api/identity/${p.root}/docs/binary` + `?title=${encodeURIComponent(title)}&parents=`,
        pic.bytes,
    );
    if (!made.doc_id)
        throw new Error(`upload gave no doc_id: ${JSON.stringify(made).slice(0, 120)}`);
    // File it at once, as the picker does: an unfiled, unreferenced media document
    // is the reaper's, and on a test node the reaper is quick (the bake found it
    // missing before the post that embeds it existed - 2026-09-08).
    await api(p, 'PUT', `/api/identity/${p.root}/docs/${made.doc_id}/buckets/feed`);
    // The body door answers 202 while the ingest is pending - only a 200 is the
    // picture (the `api` helper takes any 2xx as done, which embedded pictures that
    // had not landed and failed their bakes - found 2026-09-08).
    let landed = false;
    for (let i = 0; i < 60 && !landed; i++) {
        landed = (await p.fetch(`/api/identity/${p.root}/docs/${made.doc_id}/body`)).status === 200;
        if (!landed) await new Promise((r) => setTimeout(r, 500));
    }
    if (!landed) throw new Error('the picture never finished ingesting');
    const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
        title: rng() < 0.6 ? title : '',
        body: `${ctx.lorem(rng, 1)}\n\n![${title}](/api/identity/${p.root}/docs/${made.doc_id}/body/picture.avif)\n\n${ctx.lorem(rng, 1)}`,
        format: 'marquee',
    });
    await api(p, 'PUT', `/api/identity/${p.root}/docs/${d.doc_id}/buckets/feed`);
    for (let i = 0; i < 40; i++) {
        const r = await api(p, 'POST', `/api/identity/${p.root}/docs/${d.doc_id}/publish`, {});
        if (r && r.post_id) {
            // Remembered with its public picture: what moderation acts on.
            const post = await api(p, 'GET', `/api/id/${p.root}/posts/${r.post_id}`);
            const twin = (post.refs || [])[0];
            if (twin) {
                ctx.picturePosts.push({
                    author: p.root,
                    base: p.base,
                    post_id: r.post_id,
                    twin,
                    family: pic.family,
                });
            }
            return;
        }
        if (r && (r.baking || []).some((b) => b.status === 'failed'))
            throw new Error(`bake failed: ${JSON.stringify(r.baking).slice(0, 300)}`);
        await new Promise((res) => setTimeout(res, 500));
    }
    throw new Error('the publish never came to rest');
}

/// Report a picture's post to this persona's moderators.
async function reportPicture(ctx, p, pic, reason, child = false) {
    return api(p, 'POST', `/api/identity/${p.root}/reports`, {
        kind: 'persona',
        target: pic.author,
        reason,
        child_abuse: child,
        item: { author: pic.author, doc_id: pic.post_id },
    });
}

/// A report on a person, with no post named.
async function reportPerson(p, target, reason) {
    return api(p, 'POST', `/api/identity/${p.root}/reports`, { kind: 'persona', target, reason });
}

/// A report on a node, by its endpoint id, with one of its posts if there's one to name.
async function reportNode(p, base, reason, item) {
    const resident = personas.find((q) => q.base === base);
    const node = await (await resident.fetch('/api/node')).json();
    return api(p, 'POST', `/api/identity/${p.root}/reports`, {
        kind: 'node',
        target: node.endpoint_id,
        reason,
        item,
    });
}

/// The pictures someone else posted on this persona's own node, which it can vouch for and whose
/// addresses its node can read.
const picturesHere = (ctx, p) =>
    ctx.picturePosts.filter((x) => x.base === p.base && x.author !== p.root);

/// No more posts of this picture, or of its lookalike: the node would refuse them.
function retire(ctx, family) {
    for (const x of ctx.pictures) if (x.family === family) x.retired = true;
}

/// Trust `them` to moderate for `p`, from their page first when they live on another node - the
/// fetch that tells this node where to send reports.
async function trustToModerate(ctx, p, them) {
    if (them.base !== p.base) {
        const via = await ctx.endpointOf(them.base);
        await api(p, 'GET', `/api/id/${them.root}/profile?via=${via}`);
    }
    await api(p, 'PUT', `/api/identity/${p.root}/private/kv/contact:${them.root}/moderates`, {
        value: 'yes',
    });
    p.moderators.push(them.root);
}

/// Make a persona a moderator: Accept Reports on, reaching as far as asked, and served, so the
/// people on other nodes who'd trust them can find their page. Idempotent.
async function moderate(p, { reach, strangers }) {
    await api(p, 'PUT', `/api/identity/${p.root}/reports/settings`, {
        takes: true,
        reach,
        strangers,
    });
    if (!p.served) {
        await api(p, 'POST', `/api/identity/${p.root}/serve`);
        p.served = true;
    }
    p.moderator = true;
}

async function upload(p, path, bytes) {
    const resp = await p.fetch(path, {
        method: 'POST',
        headers: { 'content-type': 'application/octet-stream' },
        body: bytes,
    });
    if (resp.status >= 400) {
        throw new Error(`POST ${path} -> ${resp.status} ${(await resp.text()).slice(0, 120)}`);
    }
    try {
        return JSON.parse(await resp.text());
    } catch {
        return {};
    }
}

/// A little book's notebook (2026-09-08): three or four pages, two of them nested under a part, its
/// tree named for the notebook the way the wiki does, switched to book mode - ready to roll out,
/// wherever it goes. `{ name, pages }`.
async function littleBook(ctx, p, rng) {
    const name = `${ctx.pick(rng, WORDS)}-${ctx.pick(rng, WORDS)}`;
    await api(p, 'POST', `/api/identity/${p.root}/buckets`, { name, app: 'default' });
    p.buckets.push(name);
    const page = async (title) => {
        const d = await api(p, 'POST', `/api/identity/${p.root}/docs`, {
            title,
            body: ctx.lorem(rng, 1 + Math.floor(rng() * 2)),
            format: 'marquee',
        });
        await api(
            p,
            'PUT',
            `/api/identity/${p.root}/docs/${d.doc_id}/buckets/${encodeURIComponent(name)}`,
        );
        return d.doc_id;
    };
    const opening = await page(`on ${ctx.pick(rng, WORDS)}`);
    const chapters = [];
    for (let i = 0, n = 2 + Math.floor(rng() * 2); i < n; i++)
        chapters.push(await page(`chapter ${i + 1}`));
    const root = (
        await api(p, 'POST', `/api/identity/${p.root}/taxonomies`, {
            title: `wiki:${name}`,
        })
    ).taxonomy_id;
    const part = (await api(p, 'POST', `/api/identity/${p.root}/taxonomies`, { title: 'part one' }))
        .taxonomy_id;
    await api(p, 'PUT', `/api/identity/${p.root}/taxonomies/${root}/members/${opening}`, {});
    await api(p, 'PUT', `/api/identity/${p.root}/taxonomies/${root}/members/${part}`, {});
    for (const c of chapters)
        await api(p, 'PUT', `/api/identity/${p.root}/taxonomies/${part}/members/${c}`, {});
    await api(p, 'PUT', `/api/identity/${p.root}/private/kv/books/${encodeURIComponent(name)}`, {
        value: JSON.stringify({ mode: 'book' }),
    });
    return { name, pages: [opening, ...chapters] };
}

/// One of a group's routes, as `p`: `.../groups/{group}/{path}`.
const groupAct = (p, g, path, body = {}) =>
    api(p, 'POST', `/api/identity/${p.root}/groups/${g.group}/${path}`, body);

/// What a roster answer says about a group, over what this run remembered.
function noteRoster(g, r) {
    if (!r || !Array.isArray(r.members)) return;
    g.members = new Set(r.members.map((m) => m.root));
    g.owners = new Set(r.members.filter((m) => m.owner).map((m) => m.root));
    if (Array.isArray(r.banned)) g.banned = new Set(r.banned);
}

/// The group as `p`'s node holds it now, over what this run remembered, read before an owner's
/// act: the run's memory lags whatever reached the node by sync (an owner's removal or
/// demotion elsewhere), and an act chosen from it is one the node refuses. Answers the roster
/// when `p` still owns the group, else nothing.
async function freshRoster(p, g) {
    let r;
    try {
        r = await api(p, 'GET', `/api/identity/${p.root}/groups/${g.group}`);
    } catch (e) {
        // No longer theirs to read: removed, or banned, on another node.
        if (!/ -> 404 /.test(e.message)) throw e;
        g.members.delete(p.root);
        g.owners.delete(p.root);
        return null;
    }
    noteRoster(g, r);
    return g.owners.has(p.root) ? r : null;
}

/// Whom `p`, an owner, may remove: members who own nothing, and every owner too when `p` founded
/// the group. The roster doesn't say who's senior among owners, and the node refuses a junior's
/// act against a senior, so an owner `p` didn't found the group over is left alone.
const removable = (g, p) =>
    [...g.members].filter(
        (r) => r !== p.root && r !== g.founder && (p.root === g.founder || !g.owners.has(r)),
    );

/// Rewrite one of `p`'s documents at its current heads, as an edit in Writer saves.
async function rewrite(ctx, p, rng, docId) {
    const got = await api(p, 'GET', `/api/identity/${p.root}/docs/${docId}`);
    await api(p, 'PUT', `/api/identity/${p.root}/docs/${docId}`, {
        title: got.title,
        body: ctx.lorem(rng, 1 + Math.floor(rng() * 3)),
        parents: (got.heads || []).map((h) => h.version),
        format: got.format || 'marquee',
    });
}

/// Wait for an upload's ingest: the body door answers 202 until it has landed, then 200.
async function ingested(p, docId) {
    for (let i = 0; i < 60; i++) {
        if ((await p.fetch(`/api/identity/${p.root}/docs/${docId}/body`)).status === 200) return;
        await new Promise((r) => setTimeout(r, 500));
    }
    throw new Error('the upload never finished ingesting');
}

/// Publish a draft whose embeds bake, asking again until it comes to rest.
async function publishBaking(p, docId) {
    for (let i = 0; i < 40; i++) {
        const r = await api(p, 'POST', `/api/identity/${p.root}/docs/${docId}/publish`, {});
        if (r && r.post_id) return r;
        if (r && (r.baking || []).some((b) => b.status === 'failed'))
            throw new Error(`bake failed: ${JSON.stringify(r.baking).slice(0, 300)}`);
        await new Promise((res) => setTimeout(res, 500));
    }
    throw new Error('the publish never came to rest');
}

/// A day in 1995, as the date field takes one.
function dayIn1995(rng) {
    const two = (n) => String(n).padStart(2, '0');
    return `1995-${two(1 + Math.floor(rng() * 12))}-${two(1 + Math.floor(rng() * 28))}`;
}

/// A few brush strokes, as the drawing surface saves them (pure/drawing.js).
function strokes(rng) {
    const hex = () =>
        Array.from({ length: 16 }, () => '0123456789abcdef'[Math.floor(rng() * 16)]).join('');
    const colours = ['#8a4b1f', '#2f6f4f', '#c0392b', '#1f3a8a', '#e0a800'];
    return Array.from({ length: 2 + Math.floor(rng() * 5) }, (_, i) => ({
        id: hex(),
        t: i + 1,
        tool: 'brush',
        color: colours[Math.floor(rng() * colours.length)],
        size: 4 + Math.floor(rng() * 12),
        points: [
            Math.floor(rng() * 400),
            Math.floor(rng() * 300),
            ...Array.from({ length: 6 }, () => Math.floor(rng() * 40) - 20),
        ],
    }));
}

async function api(p, method, path, body) {
    const resp = await p.fetch(path, {
        method,
        headers: body ? J : undefined,
        body: body ? JSON.stringify(body) : undefined,
    });
    if (resp.status >= 400) {
        throw new Error(`${method} ${path} -> ${resp.status} ${(await resp.text()).slice(0, 120)}`);
    }
    const text = await resp.text();
    try {
        return JSON.parse(text);
    } catch {
        return {};
    }
}

// The upload fixture, read once: the smallest bitmap in sample_media (~11KB). Small on
// purpose - this exercises the ingest pipeline's SHAPE (quarantine, transcode, thumbnail),
// and a bigger file would only measure the transcoder.
const picture = fs.readFileSync(new URL('../../sample_media/its_webp.webp', import.meta.url));
// And the smallest sound (~16KB), already in the canonical codec, so a sound post costs little.
const sound = fs.readFileSync(new URL('../../sample_media/buck-cover.opus', import.meta.url));

// Deterministic RNG (mulberry32): same seed, same network.
function mulberry32(seed) {
    let a = seed >>> 0;
    return () => {
        a |= 0;
        a = (a + 0x6d2b79f5) | 0;
        let t = Math.imul(a ^ (a >>> 15), 1 | a);
        t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
}

// Names draw from the SAME pinned wordlist the speakable checksums use (pure/words.js, the
// EFF short list - 1296 words, so ~1.7M pairs): one vocabulary for the whole cozy register.
// The login IS the name: you sign in as `hammer-lantern` and meet persona "Hammer Lantern",
// so the roster this prints at the end is directly a list of people to walk around as.
const title = (w) => w.charAt(0).toUpperCase() + w.slice(1);
function namePair(rng) {
    const a = WORDS[Math.floor(rng() * WORDS.length)];
    let b = WORDS[Math.floor(rng() * WORDS.length)];
    if (b === a) b = WORDS[(WORDS.indexOf(a) + 1) % WORDS.length];
    return { username: `${a}-${b}`, display: `${title(a)} ${title(b)}` };
}

const LOREM = [
    'Lorem ipsum dolor sit amet, consectetur adipiscing elit.',
    'Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua.',
    'Ut enim ad minim veniam, quis nostrud exercitation ullamco.',
    'Duis aute irure dolor in reprehenderit in voluptate velit.',
    'Excepteur sint occaecat cupidatat non proident, sunt in culpa.',
    'At vero eos et accusamus et iusto odio dignissimos ducimus.',
    'Nam libero tempore, cum soluta nobis est eligendi optio.',
    'Temporibus autem quibusdam et aut officiis debitis aut rerum.',
];

function lorem(rng, paragraphs) {
    const para = () =>
        Array.from(
            { length: 1 + Math.floor(rng() * 4) },
            () => LOREM[Math.floor(rng() * LOREM.length)],
        ).join(' ');
    return Array.from({ length: paragraphs }, para).join('\n\n');
}

const pick = (rng, arr) => (arr.length ? arr[Math.floor(rng() * arr.length)] : undefined);

function drawAction(rng) {
    const total = ACTIONS.reduce((n, a) => n + a.weight, 0);
    let roll = rng() * total;
    for (const a of ACTIONS) {
        roll -= a.weight;
        if (roll <= 0) return a;
    }
    return ACTIONS[ACTIONS.length - 1];
}

// ---------------------------------------------------------------------------------------------
// The run.

// Defaults sized for "a vibrant town in under a minute" (settled 2026-08-05 after the 100x100
// original spent its evenings measuring the node instead of populating it - useful, but a
// seeding tool should seed). Scale up explicitly when you WANT a soak test: `just test-data 100 100`.
const PERSONAS = Number(process.argv[2]) || 15;
const PER = Number(process.argv[3]) || 15;
const SEED = Number(process.argv[4]) || Math.floor(Math.random() * 2 ** 31);
const rng = mulberry32(SEED);
const pictures = makePictures(rng);

const candidatePorts = (process.env.RINGTOME_TESTDATA_PORTS || '5281,5282,5283').split(',');
const nodes = [];
for (const port of candidatePorts) {
    const base = `http://localhost:${port.trim()}`;
    try {
        const r = await fetch(`${base}/health`, { signal: AbortSignal.timeout(1500) });
        if (r.ok) nodes.push(base);
    } catch {
        // not running - not part of this network
    }
}
if (!nodes.length) {
    console.error(
        'no nodes are up (tried ports ' + candidatePorts.join(', ') + ') - `just start` first',
    );
    process.exit(1);
}
console.log(
    `seed ${SEED} | nodes: ${nodes.join(', ')} | ${PERSONAS} personas x ${PER} actions each`,
);

const endpoints = new Map();
const endpointOf = async (base) => {
    if (!endpoints.has(base)) {
        // Any resident's session will do - /api/node answers members, not the anonymous.
        const resident = personas.find((q) => q.base === base);
        const { toBase58 } = await import('../js/speakable.js');
        const node = await (await resident.fetch('/api/node')).json();
        endpoints.set(base, toBase58(node.endpoint_id));
    }
    return endpoints.get(base);
};

// Births: one account + one named persona per slot, on each node.
const personas = [];
const t0 = Date.now();
for (const base of nodes) {
    for (let i = 0; i < PERSONAS; i++) {
        const s = session(base);
        // Draw until a free pair lands: a collision (same seed re-run, or 1.7M-to-one luck)
        // just draws again, still deterministically - the rng sequence carries on.
        let who = null;
        for (let tries = 0; tries < 8 && !who; tries++) {
            const pair = namePair(rng);
            const creds = JSON.stringify({
                username: pair.username,
                password: PASSWORD,
                agreed: true,
            });
            const reg = await s.fetch('/api/auth/register', {
                method: 'POST',
                headers: J,
                body: creds,
            });
            if (reg.status < 400) {
                who = pair;
            } else {
                const why = (await reg.text()).slice(0, 120);
                if (!why.includes('taken')) {
                    console.error(
                        `registration refused on ${base}: ${why}` +
                            (why.includes('password')
                                ? ' (a network-facing node keeps the 8-char password floor)'
                                : ''),
                    );
                    process.exit(1);
                }
            }
        }
        if (!who) {
            console.error(`could not find a free name on ${base} after 8 draws - wipe or reseed`);
            process.exit(1);
        }
        await s.fetch('/api/auth/login', {
            method: 'POST',
            headers: J,
            body: JSON.stringify({ username: who.username, password: PASSWORD }),
        });
        const made = await (await s.fetch('/api/identity', { method: 'POST', headers: J })).json();
        const p = {
            base,
            bases: [base],
            root: made.root_pubkey,
            username: who.username,
            fetch: s.fetch,
            buckets: [],
            name: who.display,
            served: false, // born dark; `go-public` flips it
            // What this persona has made, so the actions below have something to revisit:
            // private notes as { doc_id, head } (head is the parent an edit asserts), the
            // taxonomies they have started, and what they currently pass along. A life needs
            // a history to act on.
            //
            // `shares` is this process's memory, not the chain's: it exists so a persona can
            // withdraw something later and so re-sharing what they already share does not eat
            // draws. The authoritative list is `GET /rebroadcasts`, and it is not consulted -
            // a generator that re-read it every round would spend its time asking rather than
            // seeding, and nothing else here writes shares for these personas.
            notes: [],
            taxonomies: [],
            shares: [],
            // Their public posts as { doc_id, post_id }, books as { name, pages }, and drawings
            // as { doc_id, published } - to edit, trash, revise and publish later.
            posts: [],
            books: [],
            drawings: [],
            // Whom this persona trusts to moderate for it (`follow-a-moderator`), and whether it
            // moderates itself (`become-a-moderator`).
            moderators: [],
            moderator: false,
            trusts: [],
        };
        await api(p, 'POST', `/api/identity/${p.root}/profile`, { field: 'name', value: p.name });
        personas.push(p);
    }
    console.log(`  ${base}: ${PERSONAS} personas born (${((Date.now() - t0) / 1000).toFixed(0)}s)`);
}

// The run's first persona is always a moderator (Curtis, 2026-11-04): an administrator of
// their node where a development build allows asking (Developer Options' door), taking
// everyone's reports, strangers' included - so `report-content` has somewhere to go from the
// first round. They trust a few people, who trust them back to moderate, so a queue shows every
// standing, and a child-abuse report can seal at the door (the last act, below the lives).
const first = personas[0];
{
    const made = await first.fetch('/api/auth/dev/node-admin', { method: 'POST' });
    if (made.status >= 400) {
        console.log(
            `  ${first.username} isn't an administrator: ${made.status} (not a development build?)`,
        );
    }
    await moderate(first, { reach: 2, strangers: true });
    for (const them of personas.filter((o) => o !== first).slice(0, 3)) {
        await api(
            first,
            'PUT',
            `/api/identity/${first.root}/private/kv/contact:${them.root}/trust`,
            {
                value: 'high',
            },
        );
        first.trusts.push(them.root);
        await trustToModerate({ endpointOf }, them, first);
    }
    console.log(
        `  ${first.username} moderates, and takes everyone's reports; ${pictures.length} pictures painted`,
    );
}

// The chat rooms opened this run (CHAT.md), for anyone to wander into later.
const rooms = [];
// The groups founded this run (plans/GROUPS.md), as far as it knows them.
const groups = [];
// The pictures posted this run, as { author, base, post_id, twin, family }, for moderation.
const picturePosts = [];
const world = {
    personas,
    nodes,
    rooms,
    groups,
    endpointOf,
    lorem,
    pick,
    picture,
    pictures,
    picturePosts,
    first,
    sound,
};

// Before anyone's first turn, the whole pool goes up, by the personas in turn and in public (Curtis,
// 2026-11-04), so every run has every picture to report and block, however short it is.
for (const [i, pic] of pictures.entries()) {
    const p = personas[(i + 1) % personas.length];
    try {
        if (!p.served) {
            await api(p, 'POST', `/api/identity/${p.root}/serve`);
            p.served = true;
        }
        await postPicture(world, p, rng, pic);
    } catch (e) {
        console.error(`  [posting ${pic.name}] ${e.message}`);
    }
}
console.log(
    `  ${picturePosts.length} of ${pictures.length} pictures posted (${((Date.now() - t0) / 1000).toFixed(0)}s)`,
);

// Two groups full of people before anyone's first turn (Curtis, 2026-12-07): the hat alone founds
// a few groups late and fills them slowly, one invite per owner's turn, so a run never had a
// crowded one to look at. One public and one private, founded on different nodes, with most of the
// network in each and members from every node. The founder brings in a deputy from their own node
// (whose node then knows the join it appoints over) and makes them an owner, and the deputy brings
// in half the rest: a branch for a branch ban to cut. The rounds then fill both with posts, labels,
// hides and churn.
async function seedGroup(founder, isPublic, share) {
    const kind = isPublic ? 'public' : 'private';
    const name = `the ${pick(rng, WORDS)} ${isPublic ? 'society' : 'circle'}`;
    const made = await api(founder, 'POST', `/api/identity/${founder.root}/groups`, {
        name,
        public: isPublic,
    });
    const g = {
        group: made.group,
        name,
        public: isPublic,
        founder: founder.root,
        members: new Set([founder.root]),
        owners: new Set([founder.root]),
        banned: new Set(),
        invites: new Map(),
        posts: [],
    };
    groups.push(g);
    let failed = 0;
    // An invite from `by`, taken up at once by `them`, as `invite-someone-to-a-group` and
    // `join-a-group` do it across two turns.
    const bring = async (by, them) => {
        try {
            if (them.base !== by.base) {
                const via = await endpointOf(them.base);
                await api(by, 'GET', `/api/id/${them.root}/profile?via=${via}`);
            }
            const token = await groupAct(by, g, 'invites', { invitee: them.root });
            noteRoster(
                g,
                await groupAct(them, g, 'join', {
                    invite: token.invite,
                    founder: token.founder,
                    inviter: token.inviter,
                    via: token.via,
                }),
            );
            g.members.add(them.root);
            await groupAct(them, g, 'sync');
            return true;
        } catch (e) {
            if (++failed <= 3) console.error(`  [seeding ${kind} group] ${e.message}`);
            return false;
        }
    };
    const deputy = pick(
        rng,
        personas.filter((o) => o !== founder && o.base === founder.base),
    );
    if (deputy && (await bring(founder, deputy))) {
        try {
            noteRoster(g, await groupAct(founder, g, 'appoint', { target: deputy.root }));
            g.owners.add(deputy.root);
        } catch (e) {
            console.error(`  [seeding ${kind} group] ${e.message}`);
        }
    }
    const rest = personas.filter((o) => o !== founder && o !== deputy && rng() < share);
    for (const [i, them] of rest.entries()) {
        const by = i % 2 && g.owners.has(deputy?.root) ? deputy : founder;
        await bring(by, them);
    }
    console.log(
        `  ${name} (${kind}): ${g.members.size} members from ${new Set(personas.filter((o) => g.members.has(o.root)).map((o) => o.base)).size} nodes, ${g.owners.size} owners`,
    );
}
if (personas.length > 2) {
    const publicFounder = pick(rng, personas);
    const privateFounder =
        pick(
            rng,
            personas.filter((o) => o.base !== publicFounder.base),
        ) ??
        pick(
            rng,
            personas.filter((o) => o !== publicFounder),
        );
    for (const [founder, isPublic, share] of [
        [publicFounder, true, 0.75],
        [privateFounder, false, 0.55],
    ]) {
        try {
            await seedGroup(founder, isPublic, share);
        } catch (e) {
            console.error(`  [seeding a group] ${e.message}`);
        }
    }
}

// Lives: interleaved rounds, one action per persona per round, order shuffled per round -
// the network grows the way a real one does, everyone at once, rather than one biography
// completing before the next begins.
let done = 0;
let failed = 0;
const failures = new Map();
let lastReport = Date.now(); // per-decade rate, so the log can't read as "each step slower"
for (let round = 0; round < PER; round++) {
    const order = personas.slice().sort(() => rng() - 0.5);
    for (const p of order) {
        const action = drawAction(rng);
        try {
            await action.run(world, p, rng);
        } catch (e) {
            failed++;
            failures.set(action.name, (failures.get(action.name) || 0) + 1);
            if (failed <= 5) console.error(`  [${action.name}] ${e.message}`);
        }
        done++;
    }
    if ((round + 1) % 10 === 0 || round === PER - 1) {
        // Both clocks, labeled: the DELTA is the health signal (a rising ms/action means the
        // node is slowing), the total is just how long you've waited. An earlier version
        // printed only elapsed-since-start, which read as "every round is slower than the
        // last" even when the rate was flat.
        const now = Date.now();
        const batch = personas.length * 10;
        const rate = ((now - lastReport) / Math.min(batch, done || 1)).toFixed(0);
        lastReport = now;
        console.log(
            `  round ${round + 1}/${PER}: ${done} actions, ${failed} failed` +
                ` (${rate}ms/action this stretch, ${((now - t0) / 1000).toFixed(0)}s total)`,
        );
    }
}

// The last act: the people the first moderator trusts each report a picture, so the queue always
// has a trusted report with a picture in it - and the first two as a child being abused, which from
// someone trusted seals at the door, so the server settings' quarantine list has seals and reporters to
// show. Last, because a seal refuses that picture and anything like it from then on. Then one
// report on a person and one on a node, so the queue always has those as well.
let lastAct = 0;
for (const [i, root] of first.trusts.entries()) {
    const p = personas.find((o) => o.root === root);
    const pic = picturesHere(world, p).filter((x) => x.author !== first.root)[i];
    if (!pic) continue;
    try {
        await reportPicture(world, p, pic, i < 2 ? '' : pick(rng, REPORT_REASONS), i < 2);
        lastAct++;
    } catch (e) {
        console.error(`  [the last act] ${e.message}`);
    }
}
const reporter = personas.find((o) => o.root === first.trusts[0]);
if (reporter) {
    const them = personas.find((o) => o.root !== reporter.root && o.root !== first.root);
    const node = nodes.find((base) => base !== reporter.base) ?? reporter.base;
    try {
        await reportPerson(reporter, them.root, pick(rng, REPORT_REASONS));
        lastAct++;
        await reportNode(reporter, node, pick(rng, REPORT_REASONS));
        lastAct++;
    } catch (e) {
        console.error(`  [the last act] ${e.message}`);
    }
}
console.log(`  ${lastAct} reports from people ${first.username} trusts`);

const statePath = new URL('./testdata-state.json', import.meta.url).pathname;
fs.writeFileSync(
    statePath,
    JSON.stringify(
        {
            seed: SEED,
            password: PASSWORD,
            generated_at: new Date().toISOString(),
            personas: personas.map((p) => ({
                username: p.username,
                name: p.name,
                root: p.root,
                nodes: p.bases,
            })),
            // The chat rooms the run opened (2026-11-28): the App Store screenshots open one
            // (desktop/tools/ios-store-shots.sh), and a hand can find one to look at.
            rooms: rooms.map((r) => ({
                author: r.author,
                doc: r.doc,
                trusted_only: r.trusted_only,
            })),
            // The groups, as far as the run knows them (2026-12-07): the two seeded crowds
            // first, then whatever the rounds founded.
            groups: groups.map((g) => ({
                group: g.group,
                name: g.name,
                public: g.public,
                founder: g.founder,
                members: g.members.size,
            })),
        },
        null,
        2,
    ),
);
console.log(
    `done: ${done} actions (${failed} failed` +
        (failures.size ? `: ${[...failures].map(([k, v]) => `${k} x${v}`).join(', ')}` : '') +
        `) in ${((Date.now() - t0) / 1000).toFixed(0)}s`,
);

// The roster: who you can walk around as. The login is the name.
console.log(`\nlog in as any of these (password for everyone: ${PASSWORD}):`);
const shown = personas.slice(0, 24);
for (const p of shown) {
    const ports = p.bases.map((b) => ':' + new URL(b).port).join(',');
    console.log(
        `  ${p.username.padEnd(22)} ${ports.padEnd(14)} "${p.name}"${p.moderator ? ' (moderator)' : ''}`,
    );
}
if (personas.length > shown.length) {
    console.log(`  ...and ${personas.length - shown.length} more in testdata-state.json`);
}
console.log(`credentials -> ${statePath}`);
process.exit(0);
