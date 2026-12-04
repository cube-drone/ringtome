// The /id lens page: what a logged-in member sees at /id/<address> (the anonymous visitor
// never reaches this code - the server hands them the static face instead; idface.rs). The
// same shapes as the face, dressed for the console: a mangled address refuses with "did you
// mean", a hosted persona renders its profile - plus the two things only a member can be
// told: whether this persona is *them*, and a FOREIGN persona fetched at request time
// through the address's own ?via= hints (idface.rs does the reaching; the page just passes
// the hints through). Only when nothing answers does the warm tombstone show.
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';
import { useLocation } from 'preact-iso';

import { api } from './net.js';
import { siteSeg, useSlugOf } from './links.js';
import { openMirror, useLive } from './mirror.js';
import { parseSpeakable, speakable } from './speakable.js';
import { personaHue } from './pure/person.js';
import { agoUnit, agoWords } from './pure/ago.js';
import { Icons } from './icons.js';
import { PersonCard, PersonChip } from './person.js';
import { usePageColorway } from './colorway.js';
import { PersonaMenu, bannerStyle } from './persona.js';
import { PublicPosts } from './posts.js';
import { AccountLink } from './account.js';
import { t, tNodes } from './i18n.js';
import { useModeration } from './moderation.js';
import { BlockedCard } from './blockmodal.js';
import { blockState } from './pure/moderation.js';

const html = htm.bind(h);

// The card every shape renders into - the persona-page look, reused.
const Card = ({ children }) => html`<div class="persona-page id-page">${children}</div>`;

// Where this page's words came from, and whether newer ones are on the way.
//
// Only for a persona this node does NOT host: one it hosts has no "last synced" - its words are
// written here, and a timestamp would be answering a question nobody asked. For a foreign one it
// is the honest caption on everything above it, because what is shown is what this node holds,
// which is what it last managed to fetch.
const SyncLine = ({ syncedMs, refreshing, peek }) => {
    // Re-render on a slow beat so "a minute ago" doesn't sit there being wrong for an hour.
    const [, tick] = useState(0);
    useEffect(() => {
        const t = setInterval(() => tick((n) => n + 1), 30_000);
        return () => clearInterval(t);
    }, []);

    const ago = agoUnit(syncedMs, Date.now());
    // The reader's machine turns the count into their language; we only chose the unit.
    const when = !syncedMs ? null : ago ? agoWords(ago.value, ago.unit) : 'just now';
    if (!when && !refreshing) return null;
    return html`<p class="id-sync">
        ${when && html`<span title=${new Date(syncedMs).toLocaleString()}>${t('idpage.synced', 'synced {when}', { when })}</span>`}
        ${
            refreshing &&
            html`<span class="id-sync-now">
            <span class="status-spin"><${Icons.spinner} /></span> ${
                peek
                    ? t('idpage.fetching-their-newest-posts', 'fetching their newest posts…')
                    : t('idpage.checking-for-anything-newer', 'checking for anything newer')
            }
        </span>`
        }
    </p>`;
};

/// Your own reach, on your own page (2026-09-28, Curtis: "how many users do I know (or think) are
/// publicly subscribed to me"): a pill beside your picture - public follows / fetches - each number
/// saying on hover what it is. Yours alone; nobody else is shown them.
const ReachPill = ({ root }) => {
    const [n, setN] = useState(null);
    useEffect(() => {
        let live = true;
        api(`/api/identity/${root}/followers`)
            .then((r) => live && setN(r))
            .catch(() => live && setN(null));
        return () => {
            live = false;
        };
    }, [root]);
    if (!n) return null;
    const follows = n.follow_you + n.told_you;
    return html`<span class="person-reach" title=${t('idpage.reach-title', 'only you see this')}>
        <${Icons.stats} />
        <span
            class="person-reach-n"
            title=${t(
                'idpage.reach-follows-title',
                "{n} public follows: {exact} from people this computer keeps up with ({known} of them people you know), and about {told} more who told you they follow you. If one of them unfollows you, you won't hear about it.",
                {
                    n: follows,
                    exact: n.follow_you,
                    known: n.you_know,
                    told: n.told_you,
                },
            )}
        >${follows}</span>
        /
        <span
            class="person-reach-n"
            title=${t('idpage.reach-fetches-title', '{n} computers, not counting your own devices, fetched your posts this week. Private followers are among them, since a private follow leaves no other trace', { n: n.computers })}
        >${n.computers}</span>
    </span>`;
};

/// Someone else's page (2026-09-28): who among the people YOU know trusts them, and who follows them
/// without trusting - small user widgets, never a count of strangers, so a crowd of bots adds
/// nothing. Trust is said first, as the weightier claim; nothing at all when you know none of them.
const KnownBy = ({ viewer, subject, current }) => {
    const [known, setKnown] = useState(null);
    useEffect(() => {
        let live = true;
        api(`/api/identity/${viewer}/known-followers/${subject}`)
            .then((r) => live && setKnown(r))
            .catch(() => live && setKnown(null));
        return () => {
            live = false;
        };
    }, [viewer, subject]);
    if (!known) return null;
    const row = (group, words, more) =>
        group && group.count > 0
            ? html`<p class="person-known-by">
                  <span class="person-known-by-words">${words}</span>
                  ${group.people.map((root) => html`<${PersonChip} key=${root} root=${root} current=${current} size="small" />`)}
                  ${
                      group.count > group.people.length &&
                      html`<span class="person-known-by-more">${more(group.count - group.people.length)}</span>`
                  }
              </p>`
            : null;
    return html`${row(known.trusted, t('idpage.trusted-by', 'trusted by'), (n) => t('idpage.and-n-more-you-know', 'and {n} more you know', { n }))}
    ${row(known.followed, t('idpage.followed-by', 'followed by'), (n) => t('idpage.and-n-more-you-know', 'and {n} more you know', { n }))}`;
};

/// `hidden`: kept alive under a post opened from it (keptpage.js) - the header band is the post's
/// then, so the page claims it only in view, and again on coming back.
export const IdPage = ({
    seg,
    current,
    persona,
    session,
    onTitle,
    searchQuery,
    hidden = false,
    folder = null,
}) => {
    const loc = useLocation();
    const parsed = parseSpeakable(decodeURIComponent(seg || ''));
    // profile: undefined = loading, null = unreachable, object = served (local or fetched)
    const [profile, setProfile] = useState(undefined);
    // Bumped to look again: when a block that kept them unreachable is lifted (below).
    const [retry, setRetry] = useState(0);
    const root = parsed && parsed.ok ? parsed.root : null;
    // The address's own reachability hints ride through to the node, which uses them to
    // fetch an off-shelf persona at request time (idface.rs) - the URL carries exactly the
    // keys the fetch wants.
    const via = (loc.query && loc.query.via) || '';
    const viewer = current ? current.root : '';

    // The profile, and then the profile again if the node is still fetching it.
    //
    // A foreign persona is served from what this node already holds, with a re-sync running
    // BEHIND the answer (idface.rs's stale-while-revalidate): a visit is the demand signal the
    // pull model runs on, but the reader shouldn't wait on a stranger's node to find out their
    // name changed. So `refreshing` means "what you're reading may be a moment old" - ask
    // again shortly and the answer is either newer or honestly the same.
    useEffect(() => {
        if (!root) return;
        let live = true;
        let timer = null;
        // `as`: the viewing persona, for the sealed-post rule (a trusted-only post its author
        // does not open for you is not listed, as in the feed).
        const params = [via && `via=${encodeURIComponent(via)}`, viewer && `as=${viewer}`].filter(
            Boolean,
        );
        const url = `/api/id/${root}/profile${params.length ? `?${params.join('&')}` : ''}`;
        // Bounded: a peer that never answers must not leave a page polling forever.
        const look = (tries) => {
            api(url)
                .then((p) => {
                    if (!live) return;
                    setProfile(p);
                    // A peek's posts land behind the answer (PROJECT_PLAN's Peeks, ruling 9): keep asking
                    // while the node says they are still arriving, a little longer than a
                    // plain revalidation warrants.
                    if (p.refreshing && tries > 0)
                        timer = setTimeout(() => look(tries - 1), p.peek ? 1000 : 1500);
                })
                .catch(() => live && setProfile(null));
        };
        look(12);
        return () => {
            live = false;
            if (timer) clearTimeout(timer);
        };
    }, [root, via, viewer, retry]);

    // Their page wears their colourway (Curtis, 2026-09-30), a public field of their profile - and
    // until it arrives, whatever their page's head already put on (colorway.js).
    const theirColorway = ((profile && profile.fields) || []).find((f) => f.field === 'colorway');
    usePageColorway(profile ? (theirColorway ? theirColorway.value : null) : undefined);

    // Your nickname for them, live off the contacts mirror - first of the three names a
    // person wears (nickname / self-name / speakable words).
    const ledgerRow = useLive(
        () => (current && root ? openMirror(current.root).contacts.get(root) : null),
        [current && current.root, root],
    );
    const nickname = (ledgerRow && ledgerRow.facts && ledgerRow.facts.nickname) || '';
    // Whether you blocked them, privately or on your public list: a blocked person's page that
    // can't be reached says so, with the way to unblock (blockmodal.js).
    const myList = useModeration(current && current.root).mine || [];
    const facts = (ledgerRow && ledgerRow.facts) || {};
    const listed = myList.find((m) => m.kind === 'persona' && m.target === root);
    const standing = blockState(facts, listed);
    const blocked = standing === 'private' || standing === 'public-block';
    // Unblocked from the blocked card: look for them again, now that they may be fetched.
    const wasBlocked = useRef(blocked);
    useEffect(() => {
        if (wasBlocked.current && !blocked) {
            setProfile(undefined);
            setRetry((n) => n + 1);
        }
        wasBlocked.current = blocked;
    }, [blocked]);

    // The shell's header band shows whose page this is: the words immediately (always
    // derivable), the better names the moment the mirror and shelf answer. Cleared on the
    // way out so the next tenant of the band never inherits a stale name.
    useEffect(() => {
        if (!onTitle || hidden) return;
        if (!root) {
            onTitle('');
            return () => onTitle(null);
        }
        const words = speakable(root).split('-').slice(0, 2).join('-');
        const name = profile && (profile.fields || []).find((f) => f.field === 'name');
        onTitle(nickname || (name && name.value) || words);
        return () => onTitle(null);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [root, profile, nickname, hidden]);

    // Its shortest address in the address bar (plans/WEB_ADDRESSES.md, section 4; Curtis,
    // 2026-10-18), as a post's page says its own: reached by their real address, a person this
    // node gave a short name is at `/@cube-drone`, and a folder of theirs under it. Through the
    // router, so going back to the page kept under a post (keptpage.js) lands where it was.
    const slug = useSlugOf(root, !!root && !hidden);
    useEffect(() => {
        if (hidden || !slug || siteSeg()) return;
        const under = /^\/ringtome\/user\/[^/]+/.exec(loc.path);
        if (!under) return;
        const rest = loc.path.slice(under[0].length).replace(/^\/+|\/+$/g, '');
        if (rest && !folder) return;
        const query = loc.url.includes('?') ? loc.url.slice(loc.url.indexOf('?')) : '';
        loc.route(`/@${slug}${rest ? `/${rest}` : ''}${query}`, true);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [slug, hidden, loc.path]);

    if (!parsed) {
        return html`<${Card}>
            <h1 class="persona-page-title">${t('idpage.thats-not-an-address', "that's not an address")}</h1>
            <p>
                ${tNodes(
                    'idpage.the-path-after-should-be',
                    "The path after {path} should be a persona's address, which is two words and a key, like {example}",
                    { path: html`<code>/ringtome/user/</code>`, example: html`<code>AwTy…</code>` },
                )}
            </p>
        <//>`;
    }

    if (!parsed.ok) {
        const key = seg.split('-').pop();
        return html`<${Card}>
            <h1 class="persona-page-title">${t('idpage.this-address-arrived-mangled', 'this address arrived mangled')}</h1>
            <p>${t('idpage.the-words-on-this-address', 'This address is damaged.')}</p>
            <p>
                ${tNodes('idpage.did-you-mean', 'Did you mean {suggestion}?', {
                    suggestion: html`<a href="/ringtome/user/${parsed.expected}-${key}"
                        ><code>${parsed.expected}-${key.slice(0, 8)}…</code></a
                    >`,
                })}
            </p>
        <//>`;
    }

    const speak = speakable(root);
    const words = speak.split('-').slice(0, 2).join('-');

    if (profile === undefined) {
        return html`<${Card}><p class="id-quiet id-sync-now"><span class="status-spin"><${Icons.spinner} /></span> ${t('idpage.looking-around', 'looking around…')}</p><//>`;
    }

    if (profile === null && current && blocked) {
        return html`<${Card}>
            <${BlockedCard}
                myRoot=${current.root}
                theirRoot=${root}
                facts=${facts}
                listed=${listed}
                name=${nickname || words}
            />
        <//>`;
    }

    if (profile === null) {
        return html`<${Card}>
            <h1 class="persona-page-title">
                <span class="persona-chip" style="background: hsl(${personaHue(root)}, 60%, 55%)"></span>
                ${words}
            </h1>
            <p>${
                // Whole sentences, never two halves joined: the markup drops the space between
                // them ("andits"), and a translation can't reorder halves.
                via
                    ? t(
                          'idpage.couldnt-reach-none-answered',
                          "This persona couldn't be reached just now, because it isn't carried on your node and none of the computers its address points at answered.",
                      )
                    : t(
                          'idpage.couldnt-reach-no-hints',
                          "This persona couldn't be reached just now, because it isn't carried on your node and its address carries no hints about where to find it.",
                      )
            }</p>
            <p class="id-address"><code>/ringtome/user/${speak}</code></p>
        <//>`;
    }

    // The whole person, in the widget family's largest shape, and then what they have said in
    // public. The profile rides down as a prop: this page had to fetch it to tell reachable
    // from unreachable, and neither the card nor the posts must fetch it twice.
    // The banner across the top (2026-09-28): theirs, or their identicon tiled until they choose one.
    const banner = ((profile.fields || []).find((f) => f.field === 'banner') || {}).value || '';
    // Words in the header's search, and the page is the search (Curtis, 2026-10-10: the card,
    // their address, bio and heartbeat stood between the box and the posts being searched, so it
    // wasn't clear anything was happening): the person steps aside until the box is empty.
    const searching = !!searchQuery && searchQuery.trim().length > 0;
    // This place's administrator is shown the way to the account managing a persona hosted here
    // (account.js, Curtis 2026-10-20) - a persona found elsewhere has none here to show.
    const admin = ((session && session.account && session.account.tags) || []).includes(
        'node_admin',
    );
    const accountLink = admin && !profile.foreign && html`<${AccountLink} root=${root} />`;
    // The card's top right corner, ahead of the RSS and QR: your reach on your own page, and the
    // administrator's account button.
    const reach = viewer && viewer === root && html`<${ReachPill} root=${root} />`;
    const beside = html`${reach}${accountLink}`;
    return html`<${Card}>
        ${
            !searching &&
            html`<${PersonCard}
            root=${root}
            banner=${bannerStyle(root, banner)}
            current=${current}
            profile=${profile}
            you=${persona && session && html`<${PersonaMenu} persona=${persona} session=${session} />`}
            beside=${beside}
            after=${viewer && viewer !== root ? html`<${KnownBy} viewer=${viewer} subject=${root} current=${current} />` : null}
        >
            ${
                profile.foreign &&
                !profile.peek &&
                html`<p class="id-words">${t('idpage.reached-across-the-network--', 'found elsewhere')}</p>`
            }
            ${
                profile.peek &&
                !profile.peek_full &&
                html`<p class="id-words">${t('idpage.a-look-at-their-newest', 'this is a look at their newest posts, so follow them to keep up')}</p>`
            }
            ${
                profile.peek_full &&
                html`<p class="id-words">${t('idpage.this-look-is-full', 'this look is full, so follow them to keep everything')}</p>`
            }
            ${
                profile.foreign &&
                html`<${SyncLine} syncedMs=${profile.synced_ms} refreshing=${profile.refreshing} peek=${profile.peek} />`
            }
        <//>`
        }
        ${
            /* A rule between the person - their card, settings and address - and what they
            said (Curtis, 2026-09-08). */ ''
        }
        ${!searching && html`<hr class="id-rule" />`}
        <${PublicPosts}
            root=${root}
            posts=${profile.posts}
            pinned=${profile.pinned}
            fields=${profile.fields}
            more=${profile.posts_more}
            current=${current}
            searchQuery=${searchQuery}
            folder=${folder}
            home=${folder ? loc.path.replace(/\/[^/]+\/?$/, '') : null}
        />
    <//>`;
};
