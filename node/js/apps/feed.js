// Feed: the app that writes in public.
//
// Every other documents app was built private-first, and publication was deliberately not
// bolted onto them (NOTES_APP: nobody authors in public, but neither should a private
// notebook grow a button that makes things public). Feed is the other way round: a draft
// here exists to be posted, and posting is the app's one verb.
//
// ONE OPEN DRAFT (reshaped 2026-08-03, after the first version put a "+ write something"
// button here). A button that mints a document looks broken for the second it takes the
// stream to come back - so it gets clicked again, and again, and seven untitled drafts
// arrive at once. There is no create button now: the app opens straight into the current
// draft, and if there isn't one it makes exactly one, silently. That is self-limiting by
// construction - a second visit finds the first visit's draft and makes nothing - so the
// failure mode isn't fixed, it's unrepresentable.
//
// TWO COLUMNS, the documents apps' layout (panes.js): the composer is a column on the left,
// draggable and tuckable like Notes' list or the wiki's tree, and the stream fills the main
// area. Writing and reading are then both always on screen - which is the arrangement the
// app's own name implies, and what the one-column version couldn't do once posts rendered
// their words rather than a link.
//
// The stack: what you have posted (sealed behind the deliberate unlock, Journal's gesture,
// because editing something already said should take a breath) and any older drafts, which
// stay visible rather than being hidden by the one-draft rule.
//
// What posting does (server side, NOTES_APP: Publication): the draft is a private note like
// any other, and Post MINTS a separate public artifact from its current text. Editing
// afterwards accumulates ordinary private versions; the next Post bakes all of them into ONE
// further public version. The public history is a history of publications, never of
// keystrokes - copy-don't-flip holding at every step rather than a rule to remember.
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';

import { openMirror, useLive } from '../mirror.js';
import { Icons } from '../icons.js';
import { useUnlocked } from '../unlocks.js';
import { useColWidths, useColTucks, PaneHead, Rail } from '../panes.js';
import { createdMs, DISPLAY_DATE_FIELD } from '../pure/docdate.js';
import {
    FEED_STYLE,
    publishedState,
    openDraftOf,
    isTextDoc,
    overlayPosted,
    PUBLISHED_AS,
} from '../pure/feed.js';
import { api } from '../net.js';
import { useDocDetail } from '../doc/detail.js';
import { MarqueeBody, bareSource } from '../doc/marqueebody.js';
import { anyPicks } from '../facets.js';
import { useTurbolinks } from '../doc/turbolinks.js';
import { useLocation } from 'preact-iso';
import { groupPostHref, postHref } from '../links.js';
import { t } from '../i18n.js';
import { askYes } from '../modal.js';
import { Composer, useOwnPostEditing, BakeModal } from '../postentry.js';
import { publishTo } from '../doc/publish.js';
import { tagCounts } from '../pure/contacttags.js';
import { choiceOfDraft, groupOfChoice, sealOfChoice } from '../pure/audience.js';
import { AudienceSelect } from '../audience.js';
import { SAVED_FEEDS, readSaved, sameFeed, savedValue } from '../pure/savedfeeds.js';
import { groupFeeds, groupFeedOn, groupPostItem } from '../pure/groups.js';
import { holdGroupPost } from '../groups.js';
import { formatWhen } from '../pure/when.js';
import { toast } from '../toasts.js';

import { FeedStream } from '../feedstream.js';
const html = htm.bind(h);

// A stack item's words, rendered. Journal's reader exactly (doc/detail.js, cache-first and
// patient about a body still in flight), and the BARE fallback for an unparsable document
// rather than the apology - a paragraph of explanation per card is noise in a stream.
//
// This renders YOUR copy of the document, not the public artifact it was minted into: they
// hold the same words until you edit again, and after that the honest thing to show in your
// own app is the draft you are actually working on. The link below says where the public one
// lives.
const PostBody = ({ doc }) => {
    const tlProfile = useTurbolinks(doc?.body ?? '', doc?.format);
    if (!doc) return html`<p class="null-sub">…</p>`;
    if (doc.body == null) {
        return html`<p class="null-sub">
            <span class="waiting-dot"></span> ${t('apps.feed.still-arriving-from-another-computer', 'still arriving from another computer.')}
        </p>`;
    }
    if (!doc.body.trim()) return null;
    return html`<div class="feed-item-body">
        ${
            doc.format === 'marquee'
                ? html`<${MarqueeBody} source=${doc.body} profile=${tlProfile} onUnparsable=${bareSource} />`
                : html`<pre class="reader-plain jag-line">${doc.body}</pre>`
        }
    </div>`;
};

// One item in the stack below the composer: something posted, or an older draft.
//
// EDITING HAPPENS HERE, in place - the same interactive editor the composer runs, mounted
// where the words already are. The first version made the title a link instead, which was
// wrong twice over: an untitled post has no title to click, so the unlock ceremony completed
// and nothing whatsoever happened; and the link led to `/home/feed/<id>`, an address this app
// doesn't answer, so it fell through to the documents-app rendering of a feed post - the
// "clicking one carried me into essentially the notes app" from the day this app was built.
//
// The editor mounts on demand rather than whenever an item is unlocked: a stack of leftover
// drafts would otherwise raise a live CodeMirror each on first paint.
const StackItem = ({ root, row, onPost, posting }) => {
    const [open, setOpen] = useState(false);
    const state = publishedState(row);
    // A draft opens freely; a post once published is Public post editing's (plans/UNLOCKS.md).
    const ownsEditing = useUnlocked(root, 'post-editing');
    // The body read, hoisted from PostBody so the stack can judge emptiness (Curtis,
    // 2026-08-28): an unposted draft with no title and no words is a blank page - most
    // often a reply box opened and walked away from - and listing it is noise. Hidden
    // only once the body has ARRIVED and is known empty; while it loads, the row shows as
    // before, so nothing flashes. The document itself stays (the GC in NEXT_STEPS is the
    // road for reclaiming it); this is a display judgment, not a deletion.
    const { doc } = useDocDetail(root, row.doc_id);
    const blank =
        !state.published &&
        !open &&
        !(row.title || '').trim() &&
        doc &&
        typeof doc.body === 'string' &&
        !doc.body.trim();
    // Discard an unposted draft (Curtis, 2026-08-28: the stack had no way to delete one).
    // The same reversible tombstone the editor's own delete chip mints - the doc leaves
    // every list, its history stays - behind the app's native confirm idiom. The mirror's
    // live rows drop it from the stack on their own; nothing here needs to.
    const discard = async () => {
        if (
            !(await askYes({
                title: t('apps.feed.discard-title', 'discard the draft'),
                body: t(
                    'apps.feed.discard-this-draft',
                    'Whoa there, discard this draft? It leaves the list right away.',
                ),
                yes: t('apps.feed.discard-it', 'discard it'),
                danger: true,
            }))
        )
            return;
        try {
            await api(`/api/identity/${root}/docs/${row.doc_id}`, { method: 'DELETE' });
        } catch (e) {
            toast(
                t('apps.feed.couldnt-discard-it', "couldn't discard it: {message}", {
                    message: e.message,
                }),
                { kind: 'error' },
            );
        }
    };
    const when = formatWhen(createdMs(row));
    const refusedPlan = ((row.fields && row.fields.publish_refused) || '').trim();
    if (blank) return null;
    return html`
        <article class=${state.published ? 'feed-item feed-item-posted' : 'feed-item'}>
            <header class="feed-item-head">
                <span class="feed-item-when">${when}</span>
                <span class="feed-item-state">${open ? t('apps.feed.editing', 'editing') : state.label}</span>
                ${
                    !open &&
                    html`${
                        /* Writer's chips (Curtis, 2026-09-27), trash leftmost: discard, then edit -
                    at once, posted or not (2026-10-02: no lock, no window). */ ''
                    }
                    ${
                        !state.published &&
                        html`<button
                        class="chip chip-button chip-worded chip-delete"
                        title=${t('apps.feed.discard-this-draft-title', 'discard this draft')}
                        aria-label=${t('apps.feed.discard-this-draft-title', 'discard this draft')}
                        onClick=${discard}
                    ><${Icons.trash} /><span class="chip-word">${t('chips.discard', 'discard')}</span></button>`
                    }
                    ${
                        (!state.published || ownsEditing) &&
                        html`<button
                        class="chip chip-button chip-worded"
                        title=${t('apps.feed.open-this-for-editing', 'open this for editing')}
                        aria-label=${t('apps.feed.open-this-for-editing', 'open this for editing')}
                        onClick=${() => setOpen(true)}
                    ><${Icons.rename} /><span class="chip-word">${t('chips.edit', 'edit')}</span></button>`
                    }`
                }
            </header>
            ${
                /* No title, no heading. A post that was never given one is untitled in the
                ordinary sense of the word - the app inventing the LABEL "untitled" and
                setting it in heading type says the author called it that. */ ''
            }
            ${!open && !!row.title && html`<h2 class="feed-item-title">${row.title}</h2>`}
            ${
                /* A plan its day refused (plans/ONE_PUBLISH.md, ruling 3): the draft says why,
                until it's posted or scheduled again. */ ''
            }
            ${
                !state.published &&
                refusedPlan &&
                html`<p class="form-error">
                    ${t('doc.editor.not-posted-on-its-day', 'not posted on its day: {why}', { why: refusedPlan })}
                </p>`
            }
            ${
                open
                    ? html`<${Composer}
                      root=${root}
                      docId=${row.doc_id}
                      published=${state.published}
                      onPost=${async () => {
                          await onPost(row.doc_id);
                          setOpen(false); // said again, and sealed again
                      }}
                      posting=${posting}
                      onDeleted=${() => setOpen(false)}
                  />`
                    : html`<${PostBody} doc=${doc} />`
            }
            ${
                state.published &&
                html`<p class="feed-item-link">
                <a data-settles href=${`/id/${root}/docs/${state.postId}/body`}>${t('apps.feed.the-public-copy', 'the public copy')}</a>
            </p>`
            }
        </article>
    `;
};

/// The draft's schedule (PUBLISH.md): `{at, by, ...}` parsed off its private meta, or null.
export function scheduledPlan(doc) {
    const raw = doc && doc.fields && doc.fields.publish_plan;
    if (!raw) return null;
    try {
        const plan = JSON.parse(raw);
        return plan && typeof plan.at === 'number' ? plan : null;
    } catch {
        return null;
    }
}

export const FeedApp = ({ current, searchQuery, onSearch }) => {
    const loc = useLocation();
    const root = current && current.root;
    const [posting, setPosting] = useState(false);
    const [error, setError] = useState(null);
    const minting = useRef(false);
    // The draft we just made, held locally until the stream brings its row back. Minting is a
    // round trip and the echo is another, so without this the app sits on a placeholder for
    // seconds while a document that already exists makes its way home. Same overlay the
    // contact ledger and the tags use: local hint over the mirror, cleared the moment the
    // mirror agrees (PROJECT_PLAN, The Browser Is a View - the view may run ahead of the
    // stream as long as it never disagrees with it).
    const [minted, setMinted] = useState(null);
    // Publications this app performed, by doc id, ahead of the stream (pure/feed.js's
    // `overlayPosted` yields once the mirror carries the annotation, so these go inert rather
    // than needing to be cleared).
    const [postedAs, setPostedAs] = useState({});
    // The shared edit wiring (postentry.js): resolves a public post to your private twin so
    // the stream's own items carry the unlock-and-edit ceremony. Decorated with the local
    // publication overlay, so a post made seconds ago is editable before the stream echoes.
    const editingFor = useOwnPostEditing(current, (r) => overlayPosted(r, postedAs[r.doc_id]));
    // Column chrome, shared with the documents apps (panes.js): the composer is a column you
    // can widen or tuck away to a rail, and the choice settles into this browser's prefs.
    const { tucked, toggleTuck, openCol, tab, main, settle } = useColTucks(root, 'feed');
    // Saved feeds (Curtis, 2026-10-11), read off the persona's private registers: the Feeds column,
    // the feed on screen (to know one of them), and the one asked for.
    const [saved, setSaved] = useState([]);
    const [settingsNow, setSettingsNow] = useState(null);
    const [applied, setApplied] = useState(null);
    const loadSaved = () =>
        root &&
        api(`/api/identity/${root}/private/kv/${SAVED_FEEDS}`)
            .then((r) => setSaved(readSaved(r && r.values)))
            .catch(() => {});
    useEffect(() => {
        setSaved([]);
        loadSaved();
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [root]);
    // A feed for every group you're in (plans/GROUPS.md, section 7), made from your groups rather
    // than kept: it comes with joining and goes with leaving.
    const [ofGroups, setOfGroups] = useState([]);
    // The drafts posted in a group: out of the stack below the composer, as a draft posted in public
    // is by its `published_as`. Said here at once on a group publish, ahead of the next list.
    const [inGroups, setInGroups] = useState(() => new Set());
    useEffect(() => {
        setOfGroups([]);
        setInGroups(new Set());
        if (!root) return undefined;
        let live = true;
        api(`/api/identity/${root}/groups`)
            .then((rows) => {
                if (!live) return;
                setOfGroups(groupFeeds(rows));
                setInGroups(new Set((rows || []).flatMap((g) => g.drafts || [])));
            })
            .catch(() => {});
        return () => {
            live = false;
        };
    }, [root]);
    // The saved feed last chosen, by id: "save" puts the feed back into it (Curtis, 2026-10-12).
    const [loadedId, setLoadedId] = useState(null);
    const loaded = saved.find((f) => f.id === loadedId) || null;
    const saveFeed = async (name, settings, into = null) => {
        let id = into;
        if (!id) {
            const bytes = new Uint8Array(8);
            crypto.getRandomValues(bytes);
            id = [...bytes].map((b) => b.toString(16).padStart(2, '0')).join('');
        }
        await api(`/api/identity/${root}/private/kv/${SAVED_FEEDS}/${id}`, {
            method: 'PUT',
            body: JSON.stringify({ value: savedValue(name, settings) }),
        });
        setLoadedId(id);
        await loadSaved();
    };
    const forgetFeed = async (feed) => {
        if (
            !(await askYes({
                title: t('apps.feed.forget-feed-title', 'forget the feed'),
                body: t('apps.feed.forget-saved-feed', 'Forget the feed "{name}"?', {
                    name: feed.name,
                }),
                yes: t('apps.feed.forget-it', 'forget it'),
                danger: true,
            }))
        )
            return;
        try {
            // A register emptied is one deleted (pure/savedfeeds.js).
            await api(`/api/identity/${root}/private/kv/${SAVED_FEEDS}/${feed.id}`, {
                method: 'PUT',
                body: JSON.stringify({ value: '' }),
            });
            setSaved((have) => have.filter((f) => f.id !== feed.id));
            if (loadedId === feed.id) setLoadedId(null);
        } catch (e) {
            toast(
                t('apps.feed.couldnt-forget-it', "couldn't forget it: {message}", {
                    message: e.message,
                }),
                { kind: 'error' },
            );
        }
    };
    // The composer's floor is 260px: below that the editor's chrome crushes even in its
    // narrow mode (panes.js applies the floor to drags AND to previously-stored widths).
    // The composer's column has no ceiling (Curtis, 2026-09-29).
    const { resizer, colStyle } = useColWidths(
        root,
        'feed',
        ['compose', 'feeds'],
        { compose: 260 },
        ['compose'],
    );

    const rows = useLive(() => (root ? openMirror(root).docs.toArray() : []), [root]);
    // Your ledger, for the rendering dials: interest shapes an item's size, never its place.
    const contactRows = useLive(() => (root ? openMirror(root).contacts.toArray() : []), [root]);
    const mine = (rows || [])
        .filter((d) => (d.buckets || []).includes(FEED_STYLE))
        // By when it was WRITTEN, not when it was last touched: editing a post is not saying
        // it again, and a stream that reshuffles because you fixed a typo has stopped being a
        // record of when things happened.
        .sort((a, b) => createdMs(b) - createdMs(a));
    const draft = openDraftOf(mine);
    // The overlay leads: a just-minted draft is the open one even before its row lands.
    const draftId = minted || (draft && draft.doc_id) || null;
    const onDraft = draft && draft.doc_id === draftId ? draft : null;

    useEffect(() => {
        if (minted && draft && draft.doc_id === minted) setMinted(null); // the stream caught up
    }, [minted, draft]);

    // Mint the one draft. The guard is a ref rather than state because the mirror takes a
    // moment to show the new row, and a second render must not mint a second draft in that
    // window - which is the whole bug this shape exists to prevent.
    const mintDraft = async () => {
        if (minting.current) return;
        minting.current = true;
        try {
            // Create, then file: minting a document and placing it in a notebook are two
            // acts (a document's membership is an annotation, not a header).
            const made = await api(`/api/identity/${root}/docs`, {
                method: 'POST',
                body: JSON.stringify({ title: '', body: '', format: 'marquee' }),
            });
            setMinted(made.doc_id); // on screen now, not when the stream says so
            await api(
                `/api/identity/${root}/docs/${made.doc_id}/buckets/${encodeURIComponent(FEED_STYLE)}`,
                { method: 'PUT' },
            );
        } catch (e) {
            setError(e.message);
            minting.current = false; // a failed mint may be retried; a successful one never
        }
    };

    useEffect(() => {
        if (!root || !rows || draftId) return;
        mintDraft();
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [root, rows, draftId]);

    // Posting used to be a queue of round trips: save, then publish, then create the next
    // page, then file it - four chain appends end to end, and the words sat in the composer
    // for all of them. Only the first two have to happen in that order. The next page is
    // minted ALONGSIDE the publish, and the composer hands over the moment that document
    // exists, so what you wrote joins the stream while the publish is still in flight.
    // The freshly-published post, handed to the stream the moment the server confirms:
    // "seeing the thing I just posted" is the feedback that says it really happened. It goes
    // in AT ITS CHRONOLOGICAL PLACE, which is the top - a public post is minted at publish,
    // parentless, stamped now; the private draft's editing history never enters the public
    // date (copy-don't-flip). No pinning needed: chronology already guarantees the top slot
    // for a first publication, and the prepend just beats the journal's round trip.
    const [fresh, setFresh] = useState(null);
    // The "preparing media for the network" modal's items, while a post's embeds bake.
    const [baking, setBaking] = useState(null);
    // The settled wish for the NEXT post (PROJECT_PLAN's Post visibility): rides the publish request, set
    // per post and cleared after - not a standing preference.
    const [settleNext, setSettleNext] = useState(false);
    // Trusted-readers-only for the NEXT post (PROJECT_PLAN's Post visibility slice 2), same discipline.
    // Who the NEXT post is for (PROJECT_PLAN's Post visibility slice 2; Contact tags, ruling
    // 4): one distribution list - '' is everyone (an open post), 'trusted' is everyone I
    // trust (the seal's default list), 'tag:<tag>' is a contact tag - "family" - narrower
    // than trust (Curtis, 2026-09-12: one control, "people I trust" as the default list).
    const [audienceNext, setAudienceNext] = useState('');
    // Choosing who a post is for is Sealed posts & audiences' (plans/UNLOCKS.md); a copy of a
    // sealed post keeps its own seal wish either way (below).
    const sealing = useUnlocked(root, 'sealing');
    // A group is a place, not a seal (plans/GROUPS.md, section 7): 'group:<id>' posts there. Every
    // other choice but everyone is a seal (pure/audience.js says what each means).
    const groupNext = groupOfChoice(audienceNext);
    // Sent here from a group's page (its "new post" - links.js `groupComposeHref`): the group's posts,
    // as its entry in the Feeds column shows them, with the composer open and "only show to" on the
    // group. Once, when the groups have landed; then the address is the feed's own again.
    const askedGroup = (loc.query && loc.query.group) || null;
    useEffect(() => {
        if (!askedGroup) return;
        const feed = ofGroups.find((g) => g.group === askedGroup);
        if (!feed) return;
        setApplied({ settings: feed, at: Date.now() });
        setLoadedId(null);
        setAudienceNext(`group:${askedGroup}`);
        openCol('compose');
        loc.route(loc.path, true);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [askedGroup, ofGroups]);
    // Sent from a public group's "new post" (links.js `publicComposeHref`): the composer open, on
    // "in public, as" the group, over the feed as it was - its posts are in the feed itself.
    const askedAsGroup = (loc.query && loc.query.as_group) || null;
    useEffect(() => {
        if (!askedAsGroup) return;
        if (!ofGroups.some((g) => g.group === askedAsGroup && g.public)) return;
        setAudienceNext(`as-group:${askedAsGroup}`);
        openCol('compose');
        loc.route(loc.path, true);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [askedAsGroup, ofGroups]);
    // Sent from a draft's recent tile (plans/RECENTS.md, Curtis 2026-10-31: "take us to the regular
    // feed window with the Writer column opened"): the feed as it was, the composer open on the draft.
    const askedCompose = !!(loc.query && loc.query.compose);
    useEffect(() => {
        if (!askedCompose) return;
        openCol('compose');
        loc.route(loc.path, true);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [askedCompose]);
    const audienceTags = tagCounts(contactRows || []).map((c) => c.value);

    const post = async (docId) => {
        const posted = docId || draftId;
        if (!posted) return;
        // The wishes this post rides out with, caught before the checkboxes reset: the
        // fresh card wears them from the first second (a headless drive on 2026-09-03
        // showed the "trusted only" chip arriving only with the reload).
        // A draft's own seal wish (a copy of a sealed post, copyinto.js) or the list its last
        // publish named holds unless the select picks otherwise - the select is the composer's,
        // fresh for every post, so "everyone" there is nothing picked, not a word for this draft.
        let fields = null;
        try {
            const row = await openMirror(root).docs.get(posted);
            fields = (row && row.fields) || null;
        } catch {
            /* no mirror row: no wish */
        }
        const choice = audienceNext || choiceOfDraft(fields);
        // The list too (Curtis, 2026-09-14: a fresh card read "trusted only" until the
        // reload): chosen now, or standing on the draft from its last publish.
        const seal = sealOfChoice(choice);
        const wishes = {
            settled: settleNext,
            trusted_only: !!seal,
            audience: (seal && seal.audience) || undefined,
        };
        setPosting(true);
        setError(null);
        // Only the open draft moves the slot along. Re-posting something already in the stack
        // says the same document again - there is no next page to make, and minting one would
        // hand you a blank composer for pressing a button on an old post.
        if (posted === draftId) {
            minting.current = false;
            mintDraft(); // deliberately not awaited - it carries its own error path
        }
        // One publish (doc/publish.js `publishTo`), wherever the choice says.
        const sent = { choice, fields, settled: settleNext, onBaking: setBaking };
        if (groupNext) {
            try {
                const made = await publishTo(root, posted, { words: true }, sent);
                setSettleNext(false);
                setAudienceNext('');
                setPosting(false);
                settle();
                // Scheduled, it waits on the draft's plan; posted, to its own page, inside its group -
                // drawn there at once from what this composer knows, until the node's card answers.
                if (made.post_id) {
                    setInGroups((held) => new Set(held).add(posted));
                    const draft = await openMirror(root)
                        .docs.get(posted)
                        .catch(() => null);
                    const into = ofGroups.find((g) => g.group === groupNext) || {
                        group: groupNext,
                        name: '',
                    };
                    holdGroupPost(
                        groupPostItem({
                            root,
                            post: made.post_id,
                            draft,
                            group: into,
                            settled: settleNext,
                            now: Date.now(),
                        }),
                    );
                    loc.route(groupPostHref(groupNext, made.post_id));
                }
            } catch (e) {
                setError(e.message);
                setPosting(false);
            }
            return;
        }
        try {
            const made = await publishTo(root, posted, { words: true }, sent);
            setSettleNext(false);
            setAudienceNext('');
            if (!made.post_id) {
                // Scheduled (PUBLISH.md): nothing public yet. The mirror row's plan puts it
                // at the top of the stream with its badge; nothing more to say here.
                setPosting(false);
                return;
            }
            // Say it here rather than waiting for the stream to say it back: the label and the
            // public link are true the moment the server answers.
            setPostedAs((p) => ({ ...p, [posted]: made.post_id }));
            const row = (rows || []).find((d) => d.doc_id === posted);
            // The labels ride the overlay too (Curtis, 2026-08-30: tags didn't show until
            // a refresh): the synthesized item is what the stream shows until the poll,
            // and the dedupe deliberately swallows the dressed journal row - so the
            // overlay must carry what the mirror already knows. Same exclusions as the
            // server's mint: `published_as` is bookkeeping, and the default bucket is
            // quiet at render anyway.
            const overlayLabels = [];
            for (const tag of (row && row.tags) || []) {
                overlayLabels.push({ annotator: root, key: 'tag', value: tag });
            }
            for (const [field, value] of Object.entries((row && row.fields) || {})) {
                // Bookkeeping never becomes a chip: where the draft went public, the key
                // it sealed under, and a schedule this very mint just spent.
                if (
                    field === PUBLISHED_AS ||
                    field === 'trusted_key' ||
                    field === 'publish_plan' ||
                    field === 'publish_refused'
                )
                    continue;
                if (field === 'seal' || field === 'audience') continue; // the wishes wear their own chip
                if (field === DISPLAY_DATE_FIELD) continue; // rides the header as the post's date
                if (!(value || '').trim()) continue;
                overlayLabels.push({ annotator: root, key: field, value });
            }
            for (const bucket of (row && row.buckets) || []) {
                overlayLabels.push({ annotator: root, key: 'bucket', value: bucket });
            }
            // Posted: on a phone the composer closes onto the stream, where the post now leads.
            // Here rather than on the button, since a refusal is said inside the composer.
            settle();
            setFresh({
                author: root,
                doc_id: made.post_id,
                title: (row && row.title) || '',
                format: 'marquee',
                // The stamp the server minted under - a backdated post wears its claimed
                // date from the first second - while `fresh` keeps the card at the top.
                published_ms: made.published_ms || Date.now(),
                dated_ms: made.dated_ms == null ? null : made.dated_ms,
                minted_ms: Date.now(),
                fresh: true,
                settled: wishes.settled,
                trusted_only: wishes.trusted_only,
                // Onward is the header's word, not an audience (Contact tags, ruling 7).
                onward: wishes.audience === '@onward',
                audience: wishes.audience === '@onward' ? undefined : wishes.audience,
                updated_ms: Date.now(),
                arrived_ms: Date.now(),
                annotations: overlayLabels,
                mine: true,
            });
            // And go to it (Curtis, 2026-10-02): the post's own page is the one place it is sure to
            // be. The stream's top is only where it lands when nothing narrows the feed - a chip
            // picked, a best or hot order, the dial - and a post that vanished on "post" read as one
            // that hadn't gone. Minted on this node, so its page answers at once; the card above
            // still waits in the stream for the way back.
            loc.route(postHref(root, made.post_id));
        } catch (e) {
            // The handover already happened, so a refused publish leaves the words in the
            // stream as what they still are - a draft - with the reason above them.
            setError(e.message);
        }
        setPosting(false);
    };

    // Older UNPOSTED drafts keep a home under the composer; posted items now live in the
    // feed itself, where your own posts read like anyone else's ("as if the user themself had
    // written them" - which they did). The in-place unlock-and-edit for a posted item moved
    // with them out of the main area; editing your history is the persona page's business now,
    // and re-posting a draft still works right here.
    const drafts = mine.filter(
        (d) =>
            d.doc_id !== draftId &&
            isTextDoc(d) && // an uploaded image in the feed bucket is media, never a draft
            !publishedState(overlayPosted(d, postedAs[d.doc_id])).published &&
            !inGroups.has(d.doc_id) &&
            !scheduledPlan(d), // a scheduled draft lives in the stream, badged, not down here
    );
    // Every scheduled draft of this persona - any bucket, since Writer publishes too -
    // dressed as a stream item for the top of the feed.
    const scheduledItems = (rows || [])
        .filter(
            (d) =>
                scheduledPlan(d) && !publishedState(overlayPosted(d, postedAs[d.doc_id])).published,
        )
        .map((d) => {
            const plan = scheduledPlan(d);
            return {
                author: root,
                doc_id: d.doc_id,
                title: d.title || '',
                format: 'marquee',
                published_ms: plan.at,
                updated_ms: plan.at,
                arrived_ms: plan.at,
                mine: true,
                scheduled: true,
                private_doc: true,
            };
        })
        .sort((a, b) => b.published_ms - a.published_ms);
    return html`
        <div class="feed-app">
            <${BakeModal} items=${baking} />
            <div class="feed-columns panes" style=${colStyle}>
                ${main(Icons.feed, t('apps.feed.main-tab', 'feed'))}
                ${
                    tucked.has('compose')
                        ? html`<${Rail}
                          icon=${Icons.notes}
                          label=${t('apps.feed.write', 'write')}
                          onClick=${() => toggleTuck('compose')}
                      />`
                        : html`${tab('compose', Icons.notes, t('apps.feed.write', 'write'))}<aside class="feed-compose">
                              <${PaneHead} icon=${Icons.notes} label=${t('apps.feed.write-2', 'write')} onTuck=${() => toggleTuck('compose')} />
                              ${
                                  draftId
                                      ? html`<${Composer}
                                        root=${root}
                                        docId=${draftId}
                                        published=${!!onDraft && publishedState(onDraft).published}
                                        onPost=${() => post()}
                                        posting=${posting}
                                        onDeleted=${() => {
                                            /* the one-draft rule mints the next page; the
                                               overlay must not resurrect the dead one */
                                            setMinted(null);
                                            minting.current = false;
                                        }}
                                    />
                                    <label
                                        class="feed-settle"
                                        title=${t('apps.feed.settled-means-no-replies', 'turn off comments')}
                                    >
                                        <input
                                            type="checkbox"
                                            checked=${settleNext}
                                            onChange=${(e) => setSettleNext(e.currentTarget.checked)}
                                        />
                                        ${t('apps.feed.settled-no-replies-no', 'turn off comments')}
                                    </label>
                                    ${
                                        (sealing || ofGroups.length > 0) &&
                                        html`<label
                                        class="feed-settle"
                                        title=${t('apps.feed.trusted-only-means', 'only the people you choose can read it')}
                                    >
                                        ${t('apps.feed.only-show-to', 'only show to')}
                                        <${AudienceSelect}
                                            className="feed-audience jag-field"
                                            value=${audienceNext}
                                            onChange=${setAudienceNext}
                                            sealing=${sealing}
                                            tags=${audienceTags}
                                            groups=${ofGroups}
                                        />
                                    </label>`
                                    }`
                                      : html`<p class="null-sub">${t('apps.feed.opening-a-fresh-page', 'opening a fresh page…')}</p>`
                              }
                              ${
                                  /* Beside the button that caused it. This used to sit above the
                                  columns, where a failed post reported itself a long way from
                                  the post. */ ''
                              }
                              ${error && html`<p class="form-error">${error}</p>`}
                              ${
                                  drafts.length > 0 &&
                                  html`<div class="feed-drafts">
                                  <p class="feed-drafts-head">${t('apps.feed.older-drafts', 'older drafts')}</p>
                                  ${drafts.map(
                                      (row) => html`<${StackItem}
                                          key=${row.doc_id}
                                          root=${root}
                                          row=${overlayPosted(row, postedAs[row.doc_id])}
                                          onPost=${post}
                                          posting=${posting}
                                      />`,
                                  )}
                              </div>`
                              }
                          </aside>
                          ${resizer('compose')}`
                }
                ${
                    /* Feeds (Curtis, 2026-10-11): the saved piles of filters, after the composer
                    (Curtis, 2026-10-16: write first, feeds second) - there only while one is
                    saved. A press puts the feed back as it was saved; the one on screen is lit. */ ''
                }
                ${
                    (saved.length > 0 || ofGroups.length > 0) &&
                    (tucked.has('feeds')
                        ? html`<${Rail}
                          icon=${Icons.filter}
                          label=${t('apps.feed.feeds', 'feeds')}
                          onClick=${() => toggleTuck('feeds')}
                      />`
                        : html`${tab('feeds', Icons.filter, t('apps.feed.feeds', 'feeds'))}<aside class="feed-saved">
                          <${PaneHead} icon=${Icons.filter} label=${t('apps.feed.feeds', 'feeds')} onTuck=${() => toggleTuck('feeds')} />
                          ${
                              /* "all" heads the list (Curtis, 2026-10-11): the feed unpicked, as "clear
                              all" leaves it - lit while nothing is picked. Nobody's to forget, so a
                              blank where the trash would be keeps the names in line. */ ''
                          }
                          <div class=${settingsNow && !anyPicks(settingsNow.picks) && !settingsNow.q ? 'feed-saved-row active' : 'feed-saved-row'}>
                              <span class="feed-saved-forget feed-saved-spacer" aria-hidden="true"><${Icons.trash} /></span>
                              <button
                                  class="feed-saved-name"
                                  title=${t('apps.feed.clear-all-title', 'show everything again and set every type and tag back to unpicked')}
                                  onClick=${() => {
                                      setApplied({ all: true, at: Date.now() });
                                      setLoadedId(null);
                                      settle();
                                  }}
                              >${t('apps.feed.all', 'all')}</button>
                          </div>
                          ${ofGroups.map(
                              (feed) => html`<div
                                  key=${feed.id}
                                  class=${groupFeedOn(feed, settingsNow) ? 'feed-saved-row active' : 'feed-saved-row'}
                              >
                                  <span class="feed-saved-forget feed-saved-group" title=${t('apps.feed.a-group-youre-in', "a group you're in")}><${Icons.group} /></span>
                                  <button
                                      class="feed-saved-name"
                                      onClick=${() => {
                                          setApplied({ settings: feed, at: Date.now() });
                                          setLoadedId(null);
                                          settle();
                                      }}
                                  >${feed.name}</button>
                              </div>`,
                          )}
                          ${saved.map(
                              (feed) => html`<div
                                  key=${feed.id}
                                  class=${sameFeed(feed, settingsNow) ? 'feed-saved-row active' : 'feed-saved-row'}
                              >
                                  <button
                                      class="feed-saved-forget"
                                      title=${t('apps.feed.forget-this-feed', 'forget this feed')}
                                      aria-label=${t('apps.feed.forget-this-feed', 'forget this feed')}
                                      onClick=${() => forgetFeed(feed)}
                                  ><${Icons.trash} /></button>
                                  <button
                                      class="feed-saved-name"
                                      onClick=${() => {
                                          setApplied({ settings: feed, at: Date.now() });
                                          setLoadedId(feed.id);
                                          settle();
                                      }}
                                  >${feed.name}</button>
                              </div>`,
                          )}
                      </aside>
                      ${resizer('feeds')}`)
                }
                <${FeedStream}
                    root=${root}
                    current=${current}
                    contacts=${contactRows}
                    fresh=${fresh}
                    scheduled=${scheduledItems}
                    editingFor=${editingFor}
                    searchQuery=${searchQuery}
                    onSearch=${onSearch}
                    onSave=${saveFeed}
                    applied=${applied}
                    groups=${ofGroups}
                    loaded=${loaded}
                    onSettings=${setSettingsNow}
                />
            </div>
        </div>
    `;
};
