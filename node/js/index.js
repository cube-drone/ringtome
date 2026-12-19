// The composition root: the front door, the signed-in shell, and the router - wiring, and as little
// else as this can get away with. Everything that used to be implemented here now lives beside its
// own concern: the bucket switcher and its state machine in buckets.js, the corner clock in
// clock.js, Swatch time in pure/swatch.js, the documents-app spine in doc/docapp.js.
//
// Routes are session-relative and identity-free by design (PROJECT_PLAN, The Client Is a Console).
// The whole internal UI lives under /home: `/home` is the console, `/home/<app>[/<doc>]` an app, and
// `/home/persona` jumps to your own /id page (identity management lives there; its
// `/profile` and `/computers` sub-pages stay). Root bounces to /home, which keeps
// the bare paths free for the API and a future public face.
import { h, render } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import { fromAppAddress } from './pure/portable.js';
import htm from 'htm';
import { LocationProvider, Router, useLocation, ErrorBoundary } from 'preact-iso';
import { PushRoutes } from './push.js';

import { useSession, Welcome } from './auth.js';
import { HitCounter } from './census.js';
import {
    usePersona,
    NullState,
    PersonasUnreachable,
    PersonaLook,
    SpareKeyCeremony,
    NamePicker,
    JoinFlow,
    FarewellScreen,
    PersonaHome,
    Profile,
    usePersonaName,
    ContentControl,
    Personas,
    AppSettings,
} from './persona.js';
import { Computers } from './computers.js';
import { ExportPage } from './exportpage.js';
import { DocsApp } from './apps/notes.js';
import { Console } from './console.js';
import { IdPage } from './idpage.js';
import { usePostShowing } from './postshowing.js';
import { KeptLayer, KeptRoute, PERSON_PATH, useKeptUrl } from './keptpage.js';
import { PostPage } from './postpage.js';
import { PersonDemo } from './persondemo.js';
import { PeopleApp, PeopleLookup } from './apps/people.js';
import { GroupPage, GroupPostPage } from './groups.js';
import { PublicGroupPage } from './publicgroup.js';
import { PostHistory } from './posthistory.js';
import { FeedApp } from './apps/feed.js';
import { NotificationsApp } from './apps/notifications.js';
import { ServerSettings } from './serversettings.js';
import { SettingsApp } from './apps/settings.js';
import { BankApp } from './apps/bank.js';
import { AmpApp } from './apps/amp.js';
import { RssApp } from './apps/rss.js';
import { GamesApp, Wordaga } from './apps/games.js';
import { PlayerProvider, MiniPlayer } from './player.js';
import { watchUncarried } from './rights.js';
import { watchUnplayable } from './mediafallback.js';

// A song in a post this server won't carry says why, wherever it's drawn (rights.js).
watchUncarried();
// After the fence's: a song this server won't carry is the fence's to explain (mediafallback.js).
watchUnplayable();
import { ChatApp } from './apps/chat.js';
import { appsFor, appById, appByPath, appLabel, appPath } from './pure/apps.js';
import { nextSearchKind } from './pure/doclist.js';
import { BucketShelf, useBucketChoice } from './buckets.js';
import { Clock } from './clock.js';
import { SyncCloud } from './synccloud.js';
import { CornerBank } from './cornerbank.js';
import { LockedApp, useAbolished, useLedger, useLedgerPoll, unlockedIn } from './unlocks.js';
import { Toasts } from './toasts.js';
import { DeveloperOptions } from './developer.js';
import { Version } from './version.js';
import { openMirror, useLive } from './mirror.js';
import { resolveSlugPath } from './doc/address.js';
import { fromLegacyId, rehome, parseRingtome, parseAtAddress } from './pure/ringtome.js';
import {
    postHref,
    personHref,
    docHref,
    roomHref,
    appHref,
    settingsHref,
    serverHref,
    LAUNCHER,
    webAddress,
    webAddressKnown,
    groupHref,
    groupsHref,
    siteSeg,
} from './links.js';
import { parseSpeakable } from './speakable.js';
import { api } from './net.js';
import { slugify, HEX_ID, BUCKET_PREFIX, docPlacement } from './pure/naming.js';
import { Icons, IconContext, iconFor } from './icons.js';
import { OAuthConsent } from './oauthconsent.js';
import { UploadLink } from './uploadlink.js';
import { isDesktopApp, isDevice, isMacApp } from './net.js';
import { outwardLink } from './pure/outward.js';
import { t, tNodes, setLocale, detectLocale } from './i18n.js';
import { DiffPage } from './doc/diffpage.js';
import { lastRow } from './doc/docapp.js';
import { NodeFeed, RecentPosts, SuperPins } from './nodefeed.js';
import { SuperPinner, useFront, frontName } from './frontdoor.js';
import { setTurbolinkReader } from './doc/turbolinks.js';
import { NodePeople, RecentPeople } from './nodepeople.js';
import { SlugPage } from './slugpage.js';
import { NodePage } from './nodepage.js';
import { PersonOrPath } from './pathpage.js';
import { DomainSite } from './domainsite.js';
import { installTooltips, setTooltipsEnabled } from './tooltip.js';
import { installPictureViewer } from './zoomview.js';
import { usePerson, faceOf } from './person.js';
import { useNarrow } from './panes.js';
import { useOwnColorway, DEFAULT_COLORWAY } from './colorway.js';
import { useWornEffects } from './crtpref.js';
import { usePrefValue, TOOLTIPS_KEY } from './mirror/prefs.js';
import { useRecents } from './mirror/recents.js';
import { newestThings } from './pure/recents.js';
import { RecentDockTile } from './recents.js';

const html = htm.bind(h);

// The app whose heptagon wears the unread badge (an id, not a phrase - hoisted so the
// strings cop does not read it as words shown to a person).
const BELL_APP_ID = 'notifications';
// The chat app's heptagon wears the unseen-messages badge (Curtis, 2026-09-19).
const CHAT_APP_ID = 'chat';
// hrseBank's id: the app Automated Luxury Horse Communism takes away (unlocks.js `COMMUNISM`).
const BANK_APP_ID = 'bank';
// The persona app's id, hoisted for the same reason: its dock tile lights on your own /id page.
const PERSONA_APP_ID = 'persona';

// Nothing lives at this address. Internal URLs are session-relative (no identity in them, so
// they never look shareable - PROJECT_PLAN, The Client Is a Console); an unknown one just
// sends you home.
const NotFound = () => html`
    <div class="console">
        <p class="null-sub">
            ${tNodes(
                'index.theres-nothing-at-this-address',
                "there's nothing at this address. {home}.",
                {
                    home: html`<a href=${LAUNCHER}>${t('index.back-to-your-applications', 'back to your applications')}</a>`,
                },
            )}
        </p>
    </div>
`;

// EVERY document-app path renders here - /home/<app>, /home/<app>/<hex>, /home/<app>/<slug>,
// and the deep cozy forms alike - as the Router's default, so navigating between documents
// (whatever the URL's shape) reconciles ONE mounted component instead of bouncing between
// routes. That's the anti-jitter: the list, tags, tree, and column widths hold still while
// only the document pane changes; per-app routes used to lose the whole structure the moment
// a cozy path picked up a taxonomy segment. App-id + hex (and bare-app) paths resolve
// SYNCHRONOUSLY - no intermediate frame at all; cozy forms resolve async while the PREVIOUS
// view stays painted, so "looking that up" shows only on a cold deep link. The doc apps are
// keyed by app id: same app reconciles (state holds), switching apps remounts (state resets -
// deliberately, the per-app guards assume it).
// The search-options dropdown: a funnel beside the search box holding the extra dials. Today
// exactly one - the kind dial, a button that rotates "all files / only documents / only
// media" - but the dropdown is the socket later options plug into. The funnel tints while any
// dial is off its default, so a filtered list never looks mysteriously short.
/// The search kind dial's words (pure/doclist.js keeps the keys), translatable.
const SEARCH_KIND_WORDS = {
    all: () => t('index.search-kind-all', 'all files'),
    docs: () => t('index.search-kind-docs', 'only documents'),
    media: () => t('index.search-kind-media', 'only media'),
};

const SearchOptions = ({ kind, onKind }) => {
    const [open, setOpen] = useState(false);
    const boxRef = useRef(null);
    // The usual dropdown contract: any press outside closes it (BucketSwitcher's idiom).
    useEffect(() => {
        if (!open) return;
        const onDown = (e) => {
            if (boxRef.current && !boxRef.current.contains(e.target)) setOpen(false);
        };
        document.addEventListener('pointerdown', onDown);
        return () => document.removeEventListener('pointerdown', onDown);
    }, [open]);
    return html`<span class="search-opts" ref=${boxRef}>
        <button
            class=${kind === 'all' ? 'search-opts-btn' : 'search-opts-btn active'}
            title=${t('index.more-search-options', 'more search options')}
            onClick=${() => setOpen((o) => !o)}
        ><${Icons.filter} /></button>
        ${
            open &&
            html`<div class="search-opts-menu">
            <span class="search-opts-label">${t('index.show', 'show')}</span>
            <button
                class="search-opts-kind"
                title=${t('index.rotates-all-files-only-documents', 'rotates: all files / only documents / only media')}
                onClick=${() => onKind(nextSearchKind(kind))}
            >${SEARCH_KIND_WORDS[kind] ? SEARCH_KIND_WORDS[kind]() : ''}</button>
        </div>`
        }
    </span>`;
};

/// A first segment that starts with `@` is a node slug (PROJECT_PLAN's The node's public face, ruling 6): the
/// router cannot say `/@:slug` - a parameter is a whole segment - so this route takes the
/// segment and dispatches, handing anything else to the shell's own default.
const AtRoute = ({ at, fallback: Fallback, ...props }) => {
    const loc = useLocation();
    if (!at || !at.startsWith('@')) return html`<${Fallback} ...${props} />`;
    // A post's web address or a folder under the name (plans/WEB_ADDRESSES.md): `/@name/<path>`.
    const rest = loc.path.slice(at.length + 1).replace(/^\/+|\/+$/g, '');
    // The person's own page is drawn beside the router, kept under a post opened from it.
    if (!rest) return null;
    // `props` first: the router's own `rest` (with its leading slash) must not win over ours.
    return html`<${SlugPage} ...${props} slug=${at.slice(1)} rest=${rest} />`;
};

// The signed-in shell: which persona is loaded decides everything past the session bar. Once a
// persona is open, routing takes over. The whole internal UI lives under /ringtome (since
// 2026-09-28; /home and /in before it, which now only redirect): `/ringtome` is the console,
// `/ringtome/notes` the notes app, a document at its own `/ringtome/user/…/doc/…` address, and
// `/ringtome/persona` jumps to your own person page (reached by the dock's persona tile), and
// `/ringtome/settings` is the Settings app - profile, computers and the rest beneath it, which
// lived under `/ringtome/persona/` until 2026-10-09 and redirect from there.
/// Does an element's content run past its right edge? `[ref, over]`, measured after every render
/// and whenever the element's size changes: its last child's right edge against its own.
function useOverflowing() {
    const ref = useRef(null);
    const [over, setOver] = useState(false);
    const measure = () => {
        const el = ref.current;
        const last = el && el.lastElementChild;
        if (!last) return setOver(false);
        setOver(last.getBoundingClientRect().right > el.getBoundingClientRect().right + 1);
    };
    useEffect(measure);
    useEffect(() => {
        const el = ref.current;
        if (!el || typeof ResizeObserver === 'undefined') return undefined;
        const watch = new ResizeObserver(measure);
        watch.observe(el);
        return () => watch.disconnect();
    }, [ref.current]); // eslint-disable-line react-hooks/exhaustive-deps
    return [ref, over];
}

/// One of the account's other personas, stacked above the dock's persona tile (Curtis, 2026-09-30:
/// switching is "something I'm doing a lot of"): their face in their colour, their name on hover,
/// a click to be them.
const SiblingTile = ({ root, current, onPick }) => {
    const person = usePerson(root, { current });
    const face = faceOf(person);
    return html`<button
        class="quickbar-hex quickbar-hex-lead quickbar-hex-me"
        style=${face ? `--me-ring: ${face.ring}` : undefined}
        title=${person.primary}
        aria-label=${person.primary}
        onClick=${() => onPick(root)}
    ><span class="quickbar-hex-face">${face && html`<img class="quickbar-hex-img" src=${face.src} alt="" />`}</span></button>`;
};

const Inside = ({ session }) => {
    const persona = usePersona(session.account);
    // The node's operator: the only one who presses a room's full-sync (CHAT.md, ruling 6).
    const nodeAdmin = ((session.account && session.account.tags) || []).includes('node_admin');
    const loc = useLocation();
    const open = persona.state === 'open';
    const inApp = loc.path !== LAUNCHER;
    // The feed stays alive under a post opened from it (Curtis, 2026-10-02: deep in a filtered
    // feed, open a post, come back - "which takes me back... to the top of my feed, losing my
    // scroll position and all of my progress. All of the images slowly reload"), and so does a
    // person's page (2026-10-09, "fix this everywhere"): both are drawn beside the router
    // (keptpage.js), and under a post they are there but unseen and inert.
    const kept = useKeptUrl(loc, (path) => path === FEED_PATH || PERSON_PATH.test(path));
    // A person or a post handed to the Android app (plans/QR.md): a scanned `ringtome://` code, or a
    // web page's "open in the app". The app holds it until the page takes it - now, as the page
    // starts, and again whenever the app says another arrived. Only an address of ours goes anywhere.
    const route = useRef(loc.route);
    route.current = loc.route;
    useEffect(() => {
        const take = () => {
            const bridge = typeof window !== 'undefined' && window.__ringtomeLink;
            const path = bridge ? fromAppAddress(bridge.take() || '') : null;
            if (path) route.current(path);
        };
        window.__ringtomeLinkArrived = take;
        take();
        return () => {
            if (window.__ringtomeLinkArrived === take) delete window.__ringtomeLinkArrived;
        };
    }, []);
    // The /id lens page: not an app off the registry - People (/home/people) is the app,
    // and id pages are the shareable places it navigates out to - but the frame looks wrong
    // headless, so it gets the band with the viewed persona's name, reported upward by the
    // page once it knows it. (The structural question from 2026-08-01, settled by building
    // the rolodex.)
    // An address under /ringtome/user/ (pure/ringtome.js): a person's or a post's page wears the
    // person header; a room and your own document are apps, placed below.
    const ref = parseRingtome(loc.url);
    const inId =
        (!!ref && (ref.kind === null || ref.kind === 'post' || ref.kind === 'path')) ||
        loc.path.startsWith('/@');
    const [idTitle, setIdTitle] = useState(null);

    // Which app the shell is showing (from `/home/<app>/<doc?>`), and whether a document is open
    // inside it - the two facts the unified app header needs. Null for persona/not-found routes,
    // which keep their own heads and so get no app header. A first segment that isn't an app id
    // may be a BUCKET's slug - a cozy address at rest (pure/naming.js) - resolved off the live roster:
    // the app is the bucket's rail, and the URL itself names the bucket.
    const root = persona.current && persona.current.root;
    // What's unlocked (plans/UNLOCKS.md): the shell's one poll of the ledger feeds the corner's
    // balance and every gate, and the dock, launcher and app routes ask `owns` here.
    // The poll lives in a leaf of its own (`LedgerPoll` below) - every save wakes it.
    const ledger = useLedger(root);
    const owns = (id) => unlockedIn(ledger, id);
    // The house tooltips follow this persona's "disable tooltips" (the profile's application
    // settings); signed out, or before a persona opens, they are on.
    // Room cards are read as the persona that is open (doc/turbolinks.js).
    setTurbolinkReader(root);
    const tooltips = usePrefValue(root, TOOLTIPS_KEY);
    useEffect(() => {
        setTooltipsEnabled(tooltips !== 'off');
        return () => setTooltipsEnabled(true);
    }, [tooltips]);
    const roster = useLive(() => (root ? openMirror(root).buckets.toArray() : []), [root]);
    // Where the address puts us (PROJECT_PLAN's "`/ringtome/` replaces `/home`, `/in` and `/id`",
    // slice 2, 2026-09-28): `/ringtome/<app>` is an app, `/ringtome/<app>/notebook/<slug>` one of
    // its notebooks, `/ringtome/<app>/<doc>` a document in the everything-view (which is no
    // notebook's); a room's address is Chat; your own document's address is the app of the notebook
    // it opens in - the one its `?bucket=` names when it is filed there, else its first
    // (pure/naming.js `docPlacement`), read off the live mirror.
    const pathParts = loc.path.split('/'); // ['', 'ringtome', '<app>'|'user', ...]
    const underApps = pathParts[1] === 'ringtome' && pathParts[2] && pathParts[2] !== 'user';
    const appDirect = underApps
        ? appByPath(pathParts[2])
        : ref && ref.kind === 'room'
          ? appById('chat')
          : null;
    const notebookSlug = underApps && pathParts[3] === 'notebook' ? pathParts[4] || '' : null;
    const ownDoc =
        ref && ref.kind === 'doc' && root && (parseSpeakable(ref.seg) || {}).root === root
            ? ref.doc
            : null;
    const ownDocLive = useLive(
        () => (ownDoc ? openMirror(root).docs.get(ownDoc) : null),
        [root, ownDoc],
    );
    // Until the query answers for a document just opened from a list, the row that list held
    // (doc/docapp.js `lastRow`) places it.
    const ownDocRow = ownDocLive || (ownDoc ? lastRow(root, ownDoc) : null);
    const placed = ownDoc && ownDocRow ? docPlacement(ownDocRow, roster, ref.bucket) : null;
    const cozyBucketRow = notebookSlug
        ? (roster || []).find((b) => slugify(b.name) === notebookSlug) || null
        : placed && placed.bucket
          ? (roster || []).find((b) => b.name === placed.bucket) || { name: placed.bucket }
          : null;
    const appHere = placed ? placed.app : appDirect;
    // An app not owned yet shows what opens it instead (LockedApp). A room reached by its address
    // opens whatever is owned: it was addressed to you, or handed to you, and reading what's
    // addressed to you is never for sale (UNLOCKS.md, "Never gated").
    const lockedBy =
        appHere && appHere.unlock && !(ref && ref.kind === 'room') && !owns(appHere.unlock)
            ? appHere.unlock
            : null;
    const inDoc = !!(
        appHere &&
        (ownDoc || (underApps && pathParts[3] && pathParts[3] !== 'notebook'))
    );
    // Groups nest under People (Curtis, 2026-10-16), and back walks the nesting there as it does on
    // a post's page: a group post backs out to its group, a group to the Groups tab.
    const inGroup = pathParts[2] === 'people' && pathParts[3] === 'groups' && !!pathParts[4];
    const inGroupPost = inGroup && pathParts[5] === 'posts';
    const groupBack = inGroup ? (inGroupPost ? groupHref(pathParts[4]) : groupsHref()) : null;

    // The Persona app wears the current persona's name (live), everywhere its label shows - the
    // console tile and the app header. '' until a persona is open or named, and then `appLabel`
    // falls the Persona tile back to "Persona".
    const personaName = usePersonaName(persona.current);
    // The persona's own face (Curtis, 2026-09-27): its tile in the dock and the launcher wears
    // their picture and colour rather than a generic person glyph.
    const me = faceOf(usePerson(root, { current: persona.current }));
    // Your colourway (colorway.js), live off your profile: the app wears it, but on another person's page.
    // Three answers, not two (2026-10-04: switching to a persona that never chose a colourway kept
    // the last persona's): the colourway chosen; none chosen - the profile has arrived, holding
    // other fields (every active persona's daily heartbeat is one) but no colourway, so the
    // default; or not known yet - no profile here at all - which keeps what's worn (colorway.js).
    // A primitive, so a profile write that doesn't move it re-renders nothing (2026-10-08): the
    // colourway's name, '' for none chosen, '?' for no profile here yet.
    const ownColorway = useLive(() => {
        if (!root) return '?';
        const profile = openMirror(root).profile;
        return Promise.all([profile.get('colorway'), profile.count()]).then(([row, held]) =>
            row && row.value ? row.value : held > 0 ? '' : '?',
        );
    }, [root]);
    // Signed in and never chose: the app's own, said outright - none at all is what a stranger
    // has, and a stranger wears the server's (colorway.js).
    useOwnColorway(
        ownColorway === undefined || ownColorway === '?'
            ? undefined
            : ownColorway || DEFAULT_COLORWAY,
    );
    // The CRT screen (crt.css), on unless the persona turned it off - on any of its computers -
    // and the snow (snow.css), off unless they turned it on.
    useWornEffects(root);

    // Search is a top-level, consistent feature: its box lives in the app header (not buried in a
    // column), the same place across every app that offers it. The query is lifted here so the
    // header owns the input and the app reads it; it clears when you switch apps. Only document
    // apps (those with a `style`) offer search - and one of those opts out, because a box that
    // reaches a component which never reads the query is a control that lies.
    // Nor on a single post (Curtis, 2026-10-19) - a group's, or one opened under an @name by its
    // path: the post's page says it is showing (postshowing.js), and the box goes.
    const onAPost = usePostShowing();
    const showSearch = !!(
        !onAPost &&
        appHere &&
        (appHere.style || appHere.everything || appHere.searchable === true) &&
        appHere.searchable !== false
    );
    const [query, setQuery] = useState('');
    // The kind dial rides the search state's lifecycle: chosen beside the box, cleared with
    // it on app switch - a filter you set in one app shouldn't silently empty another.
    const [searchKind, setSearchKind] = useState('all');
    const appHereId = appHere ? appHere.id : null;
    const recents = useRecents(root);
    // The bank destroyed (Automated Luxury Horse Communism): hrseBank leaves the dock.
    const abolished = useAbolished();
    // A person's page filters too (2026-09-07), from the same slot; the query is the
    // page's, so walking to another person - or another app - starts it blank.
    const idSeg = inId ? (ref ? ref.seg : loc.path.split('/')[1] || '') : null;
    // So does each of People's places (2026-10-18): the people, the groups, and each group's
    // page, whose search is that group's.
    const peopleAt = (loc.path.match(/^\/ringtome\/people(\/groups(\/[^/]+)?)?\/?$/) || [])[0];
    useEffect(() => {
        setQuery('');
        setSearchKind('all');
    }, [appHereId, idSeg, peopleAt]);

    // The bucket in view, and the way to change it (buckets.js owns the state machine: the
    // last-open memory, cozy addresses outranking it, and the deep-link correction).
    const { bucket, switchBucket } = useBucketChoice({
        root,
        appHere,
        roster,
        cozyBucketRow,
        // The everything-view's document: the one route where the notebook is not in the address.
        docSegment: underApps && pathParts[3] !== 'notebook' ? pathParts[3] : null,
    });

    // The Quickbar: the persistent bottom bar, now purely the app dock - a heptagon per app (icon
    // only, the console glyphs without their names), a fast switch between apps. The tiles run
    // TALLER than the bar and bottom-align, so their teal rim pokes up above it; within the bar
    // that rim is the same teal as the backdrop and vanishes, so it only reads on the part above.
    // The user's own tile (Persona, first) runs a little bigger. Persona being the first tile is
    // why there's no name or gear on the right - the persona tile IS both.
    // The bell's unread count, off the mirror's kv - the stream keeps it current (the
    // dock badge, Curtis 2026-08-28: "if we receive a new notification that could update
    // right away"), so a badge is a live query and never a poll.
    const unreadRow = useLive(
        () => (root ? openMirror(root).kv.get('unread_notifications') : null),
        [root],
    );
    const unread = unreadRow && typeof unreadRow.value === 'number' ? unreadRow.value : 0;
    const unreadChatRow = useLive(
        () => (root ? openMirror(root).kv.get('unread_chat') : null),
        [root],
    );
    const unreadChat =
        unreadChatRow && typeof unreadChatRow.value === 'number' ? unreadChatRow.value : 0;
    // The account's other personas, for the switcher over the persona tile.
    const siblings = (persona.personas || [])
        .filter((p) => p.standing === 'active' && p.root_pubkey !== root)
        .map((p) => p.root_pubkey);
    // Become another of them where you stand: your own page follows you to theirs, and a document
    // of the one you were goes back to its app's list, since it isn't the new persona's.
    const becomeSibling = async (next) => {
        const onMyPage = !!root && loc.path === personHref(root);
        if (document.activeElement) document.activeElement.blur();
        await persona.switchTo(next);
        if (onMyPage) loc.route(personHref(next));
        else if (inDoc && appHere) loc.route(appHref(appHere.id));
    };
    // A narrow window (under 900px, where the columns become tabs): three tiles, centred - home, the
    // larger, between Nags and hrseChat (Curtis, 2026-09-30: "without the taskbar's badges, we have
    // no way of knowing that we have incoming messages to deal with"). The two keep their badges and
    // their dock behaviour - the app you're in closes to the launcher.
    const narrow = useNarrow();
    // The dock's apps run out of room before the clock (Curtis, 2026-10-31): what doesn't fit is cut
    // off under a fade into the bar - the registry's last, since the dock is in its order.
    const [dockRef, dockOver] = useOverflowing();
    const narrowSlot = (id, badge) => {
        const app = appById(id);
        const isActive = !!(appHere && appHere.id === id);
        return html`<span class="quickbar-slot" key=${id}>
            <button
                class=${isActive ? 'quickbar-hex active' : 'quickbar-hex'}
                title=${appLabel(app, personaName, isDevice())}
                aria-label=${appLabel(app, personaName, isDevice())}
                onClick=${() => loc.route(isActive ? LAUNCHER : appHref(id))}
            ><span class="quickbar-hex-face"><${iconFor(app, isDevice())} /></span></button>
            ${badge > 0 && html`<span class="quickbar-badge">${badge > 99 ? '99+' : badge}</span>`}
        </span>`;
    };
    const narrowBar = html`<footer class="quickbar quickbar-narrow">
        <span class="quickbar-apps">
            ${
                open &&
                html`${narrowSlot(BELL_APP_ID, unread)}
                <span class="quickbar-slot">
                    <button
                        class=${inApp ? 'quickbar-hex quickbar-hex-home' : 'quickbar-hex quickbar-hex-home active'}
                        title=${t('index.home', 'home')}
                        aria-label=${t('index.home', 'home')}
                        onClick=${() => loc.route(LAUNCHER)}
                    ><span class="quickbar-hex-face"><${Icons.home} /></span></button>
                </span>
                ${owns('chat') && narrowSlot(CHAT_APP_ID, unreadChat)}`
            }
        </span>
        ${/* The corner cloud, the phone bar's last place (plans/SYNC_STATUS.md, piece 3). */ ''}
        ${open && html`<${SyncCloud} root=${root} narrow=${true} />`}
    </footer>`;
    // The dock in registry order, always (Curtis, 2026-11-11): persona first, home second, and your
    // three newest things after them in tiles of their own (plans/RECENTS.md) - only things of apps
    // you may open.
    const dockApps = appsFor(nodeAdmin, owns).filter((a) => !(abolished && a.id === BANK_APP_ID));
    const recentThings = newestThings(recents.things, (id) => dockApps.some((a) => a.id === id));
    // Home, second, always (Curtis, 2026-10-31): the phone bar's home tile, at the dock's size -
    // the launcher, from wherever you are.
    const homeTile = html`<span class="quickbar-slot" key="home">
        <button
            class=${inApp ? 'quickbar-hex' : 'quickbar-hex active'}
            title=${t('index.home', 'home')}
            aria-label=${t('index.home', 'home')}
            onClick=${() => loc.route(LAUNCHER)}
        ><span class="quickbar-hex-face"><${Icons.home} /></span></button>
    </span>`;
    const recentTiles = recentThings.map(
        (thing) =>
            html`<${RecentDockTile} key=${thing.key} root=${root} current=${persona.current} thing=${thing} />`,
    );
    const bar = narrow
        ? narrowBar
        : html`
        <footer class="quickbar">
            <span class=${dockOver ? 'quickbar-apps quickbar-apps-over' : 'quickbar-apps'} ref=${dockRef}>
                ${
                    open &&
                    dockApps.map((app, i) => {
                        // Your own /id page is the persona app's home now: the lead tile lights there.
                        const isActive =
                            app.id === PERSONA_APP_ID
                                ? !!root && loc.path === personHref(root)
                                : !!(appHere && appHere.id === app.id);
                        const badge =
                            app.id === BELL_APP_ID
                                ? unread
                                : app.id === CHAT_APP_ID
                                  ? unreadChat
                                  : 0;
                        // Clicking the app you're already in closes it (back to the launcher).
                        const lead = app.id === PERSONA_APP_ID;
                        return html`<span class=${lead ? 'quickbar-slot quickbar-slot-persona' : 'quickbar-slot'} key=${app.id}>
                        <button
                            class=${[
                                'quickbar-hex',
                                app.id === PERSONA_APP_ID ? 'quickbar-hex-lead' : '',
                                app.id === PERSONA_APP_ID && me ? 'quickbar-hex-me' : '',
                                isActive ? 'active' : '',
                            ]
                                .filter(Boolean)
                                .join(' ')}
                            style=${app.id === PERSONA_APP_ID && me ? `--me-ring: ${me.ring}` : undefined}
                            title=${lead && siblings.length > 0 ? undefined : appLabel(app, personaName, isDevice())}
                            aria-label=${appLabel(app, personaName, isDevice())}
                            onClick=${() => loc.route(isActive ? LAUNCHER : appHref(app.id))}
                        ><span class="quickbar-hex-face">${
                            app.id === PERSONA_APP_ID && me
                                ? html`<img class="quickbar-hex-img" src=${me.src} alt="" />`
                                : html`<${iconFor(app, isDevice())} />`
                        }</span></button>
                        ${
                            /* A santa hat on your own tile while a holiday colourway is on the
                            page (Curtis, 2026-11-23) - drawn always, shown by the colourway
                            (quickbar.css), so it needs no word from here. */
                            lead &&
                            html`<span class="quickbar-hat" aria-hidden="true">
                                <svg viewBox="0 0 32 24">
                                    <path class="quickbar-hat-cone" d="M5 18 Q8 3 20 4 Q27 5 28 13 L24 12.5 Q22 8.5 18.5 8.5 Q22 12 23 18 Z" />
                                    <rect class="quickbar-hat-fur" x="2.5" y="15.5" width="23" height="6.5" rx="3.25" />
                                    <circle class="quickbar-hat-fur" cx="27.5" cy="14" r="3" />
                                </svg>
                            </span>`
                        }
                        ${
                            /* Outside the heptagon, not inside it: the hex is clip-pathed,
                            and a badge within it would be cut to the shape. */ ''
                        }
                        ${
                            badge > 0 &&
                            html`<span class="quickbar-badge">${badge > 99 ? '99+' : badge}</span>`
                        }
                        ${/* The other personas, stacked above on hover in place of the name. */ ''}
                        ${
                            lead &&
                            siblings.length > 0 &&
                            html`<span class="quickbar-switcher">
                            ${siblings.map((r) => html`<${SiblingTile} key=${r} root=${r} current=${persona.current} onPick=${becomeSibling} />`)}
                        </span>`
                        }
                    </span>${i === 0 && html`${homeTile}${recentTiles}`}`;
                    })
                }
            </span>
            <${Version} />
            ${
                /* HorseBucks in the clock's own box, after the time (Curtis, 2026-09-29): a click
                opens hrseBank. */ ''
            }
            <${Clock}><${CornerBank} root=${root} /><//>
            ${/* The corner cloud: always here, always the way to the sync page (plans/SYNC_STATUS.md). */ ''}
            <${SyncCloud} root=${root} />
        </footer>
    `;

    // The unified app header: a solid ink band (the frame colour) atop every app - its title on
    // the left, back/close on the right - so no app draws its own top bar. Back appears only
    // inside a document (return to the app's list); close leaves the app for the launcher. Absent
    // for persona/not-found (appHere null), which carry their own heads.
    // On a post's page, back climbs ONE level - to the post's author - not all the way out
    // to People: the id namespace nests (/id/:seg/post/:doc), and back walks the nesting.
    const idBack = (() => {
        const m = loc.path.match(/^(\/ringtome\/user\/[^/]+)\/post\//);
        return m ? m[1] : appHref('people');
    })();
    const idHeader =
        inId &&
        html`<header class="app-header">
            <span class="app-header-lead">
                <span class="app-header-title">${idTitle || ''}</span>
            </span>
            ${
                /* The person's page filters their posts from the header's search slot, the
                place a search bar sits everywhere else (2026-09-07). A post's page has
                nothing to narrow, so the slot stays empty there - by its /post/ address at
                once, and by any other once the page says it is a post. */ ''
            }
            ${
                !loc.path.includes('/post/') &&
                !onAPost &&
                html`<span class="app-header-search-box">
                <input
                    class="app-header-search"
                    type="search"
                    placeholder=${t('index.filter-their-posts', 'filter their posts…')}
                    value=${query}
                    onInput=${(e) => setQuery(e.currentTarget.value)}
                />
            </span>`
            }
            <span class="app-header-actions">
                <button
                    class="app-header-btn"
                    title=${
                        idBack === appHref('people')
                            ? t('index.back-to-people', 'back to hrseNeighbors™')
                            : t('index.back-to-their-page', 'back to their page')
                    }
                    onClick=${() => loc.route(idBack)}
                ><${Icons.back} /></button>
                <button
                    class="app-header-btn app-header-btn-square"
                    title=${t('index.close', 'close')}
                    onClick=${() => loc.route(LAUNCHER)}
                ><${Icons.close} /></button>
            </span>
        </header>`;

    const appHeader =
        (appHere &&
            html`<header class="app-header">
            <span class="app-header-lead">
                <span class="app-header-title">${appLabel(appHere, personaName, isDevice())}</span>
            </span>
            ${appHere.lookup && !onAPost && html`<${PeopleLookup} query=${query} onQuery=${setQuery} />`}
            ${
                showSearch &&
                html`<span class="app-header-search-box">
                <input
                    class="app-header-search"
                    type="search"
                    placeholder=${t('index.search', 'search…')}
                    value=${query}
                    onInput=${(e) => setQuery(e.currentTarget.value)}
                />
                ${
                    !appHere.plainSearch &&
                    html`<${SearchOptions} kind=${searchKind} onKind=${setSearchKind} />`
                }
            </span>`
            }
            <span class="app-header-actions">
                ${
                    /* Back, where a page stands in for its app's list: a group, a game, a new
                    room. Not over a document in the documents app (Writer, Drawing, Lost & Found,
                    the feed's drafts; Curtis, 2026-11-25: "I'm not sure if the 'back' button makes
                    sense to include in hrseWriter at all"): there the list is a column beside the
                    document - or a tab, in a narrow window - so "back to the list" went somewhere
                    already on screen, and only closed the document, under a name that sounded
                    like the browser's own back. */ ''
                }
                ${
                    inDoc &&
                    !(appHere.style || appHere.everything) &&
                    html`<button
                    class="app-header-btn"
                    title=${
                        groupBack
                            ? inGroupPost
                                ? t('index.back-to-the-group', 'back to the group')
                                : t('index.back-to-your-groups', 'back to your groups')
                            : t('player.shrink', 'back to the list')
                    }
                    onClick=${() => loc.route(groupBack || appHref(appHere.id))}
                ><${Icons.back} /></button>`
                }
                <button
                    class="app-header-btn app-header-btn-square"
                    title=${t('index.close-this-app', 'close this app')}
                    onClick=${() => loc.route(LAUNCHER)}
                ><${Icons.close} /></button>
            </span>
        </header>`) ||
        idHeader;

    // Two wrappers over the same footer. `shell` is the bordered app frame (an app is open): the
    // ink header band, then the surface content. `stage` is the bare desktop - the app selector
    // and pre-persona flows, which aren't apps and so get no shell. Either way the footer (`bar`)
    // renders after, and the flex column in `.app-main` stacks the region above it.
    // The ledger's poll rides beside the bar, whichever bar it is: inside the wide one, a narrow
    // window never mounted it, and its unlocks never loaded (2026-10-08). The toasts (toasts.js)
    // ride there too, for the same reason, and are fixed above the bar. The compact player comes
    // just before the bar: floating in a wide window, and in a narrow one a band of the column itself,
    // between the app and the bar (amp.css; Curtis, 2026-10-30).
    const shell = (content) =>
        html`<div class="app-frame">
            ${appHeader}
            <div class="app-frame-inner">${content}</div>
        </div><${MiniPlayer} />${bar}<${LedgerPoll} root=${root} /><${Toasts} />`;
    const stage = (content) =>
        html`<div class="app-stage">${content}</div><${MiniPlayer} />${bar}<${LedgerPoll} root=${root} /><${Toasts} />`;

    // The persona lifecycle preempts routing - you can't reach any app without an open persona,
    // whatever the URL says. These onboarding flows aren't apps either, so they ride the stage.
    if (persona.state === 'checking') {
        return stage(
            html`<div class="loading-shell"><p>${t('index.loading', 'Loading…')}</p></div>`,
        );
    }
    if (persona.state === 'look') {
        return stage(html`<${PersonaLook} persona=${persona} />`);
    }
    if (persona.state === 'ceremony') {
        return stage(html`<${SpareKeyCeremony} persona=${persona} />`);
    }
    if (persona.state === 'naming') {
        return stage(html`<${NamePicker} persona=${persona} account=${session.account} />`);
    }
    if (persona.state === 'join') {
        return stage(html`<${JoinFlow} persona=${persona} />`);
    }
    if (persona.state === 'farewell') {
        return stage(html`<${FarewellScreen} persona=${persona} />`);
    }
    if (persona.state === 'unreachable') {
        return stage(html`<${PersonasUnreachable} persona=${persona} />`);
    }
    if (persona.state === 'none') {
        return stage(html`<${NullState} persona=${persona} />`);
    }

    // Every child of <Router> must BE a route (it reads `props.path` off each one) - a
    // stray comment-expression renders as a string child and crashes the render, which is
    // why the notes about ordering live out here (field-found 2026-08-03).
    // Once open, the URL is honored (a deep link survives the flow). The console lives at `/home`
    // on the bare stage; an open app (any deeper route) gets the shell. `inApp` is that line.
    const keptPath = kept.url && kept.url.split('?')[0];
    const keptPerson = keptPath && PERSON_PATH.exec(keptPath);
    const keptPage =
        keptPath === FEED_PATH
            ? owns('social') &&
              html`<${KeptLayer} key=${kept.url} visible=${kept.visible} fill=${true}>
                  <${FeedApp} current=${persona.current} searchQuery=${query} onSearch=${setQuery} />
              </${KeptLayer}>`
            : keptPerson &&
              html`<${KeptLayer} key=${kept.url} visible=${kept.visible}>
                  ${
                      keptPerson[2]
                          ? html`<${SlugPage} slug=${decodeURIComponent(keptPerson[2])} current=${persona.current} persona=${persona} session=${session} onTitle=${setIdTitle} hidden=${!kept.visible} searchQuery=${query} />`
                          : html`<${IdPage} seg=${decodeURIComponent(keptPerson[1])} current=${persona.current} persona=${persona} session=${session} onTitle=${setIdTitle} hidden=${!kept.visible} searchQuery=${query} />`
                  }
              </${KeptLayer}>`;
    const routed = html`${keptPage}
        <${Router}>
            <${HomeBounce} path="/" />
            <${HomeBounce} path="/feed" />
            <${Console}
                path="/ringtome"
                current=${persona.current}
                onLaunch=${(id) => loc.route(appHref(id))}
                personaName=${personaName}
                me=${me}
                admin=${nodeAdmin}
            />
            <${PersonaHome} path="/ringtome/persona" persona=${persona} />
            <${SettingsApp} path="/ringtome/settings" persona=${persona} session=${session} admin=${nodeAdmin} />
            <${Profile} path="/ringtome/settings/profile" current=${persona.current} />
            <${Computers} path="/ringtome/settings/computers" current=${persona.current} />
            <${Computers} path="/ringtome/settings/computers/:tab" current=${persona.current} />
            <${Computers} path="/ringtome/settings/computers/all/report" tab="report" current=${persona.current} />
            <${ContentControl} path="/ringtome/settings/content" current=${persona.current} />
            <${ContentControl} path="/ringtome/settings/content/:tab" current=${persona.current} />
            <${ExportPage} path="/ringtome/settings/import-export" current=${persona.current} />
            <${ExportPage} path="/ringtome/settings/import-export/:tab" current=${persona.current} />
            <${AppSettings} path="/ringtome/settings/app" current=${persona.current} />
            <${DeveloperOptions} path="/ringtome/settings/developer" current=${persona.current} session=${session} />
            <${Personas} path="/ringtome/settings/personas" persona=${persona} current=${persona.current} />
            <${SettingsMoved} path="/ringtome/persona/:page" />
            <${SettingsMoved} path="/ringtome/persona/:page/*" />
            <${NodePage} path="/ringtome/node/:endpoint" current=${persona.current} />
            <${PeopleApp} path="/ringtome/people" current=${persona.current} admin=${nodeAdmin} searchQuery=${query} />
            <${PeopleApp} path="/ringtome/people/groups" tab="groups" current=${persona.current} searchQuery=${query} />
            <${GroupPage} path="/ringtome/people/groups/:group" current=${persona.current} searchQuery=${query} onSearch=${setQuery} />
            <${ToGroup} path="/ringtome/groups/:group" />
            <${GroupPostPage} path="/ringtome/people/groups/:group/posts/:doc" current=${persona.current} />
            <${GroupPostPage} path="/ringtome/people/groups/:group/posts/:doc/page/:page" current=${persona.current} />
            <${KeptRoute} path=${FEED_PATH} />
            <${NotificationsApp} path="/ringtome/notifications" current=${persona.current} />
            <${BankApp} path="/ringtome/bank" current=${persona.current} />
            <${RssApp} path="/ringtome/rss" current=${persona.current} searchQuery=${query} onSearch=${setQuery} />
            <${GamesApp} path="/ringtome/games" />
            <${Wordaga} path="/ringtome/games/wordaga" current=${persona.current} />
            <${AmpApp} path="/ringtome/amp" current=${persona.current} searchQuery=${query} onSearch=${setQuery} />
            <${ServerSettings} path="/ringtome/settings/server" admin=${nodeAdmin} current=${persona.current} />
            <${ServerSettings} path="/ringtome/settings/server/:page" admin=${nodeAdmin} current=${persona.current} />
            <${ServerSettings} path="/ringtome/settings/server/account/:account" page="account" admin=${nodeAdmin} current=${persona.current} />
            <${ServerSettings} path="/ringtome/settings/server/moderation/:tab" page="moderation" admin=${nodeAdmin} current=${persona.current} />
            <${ServerMoved} path="/ringtome/device" />
            <${ServerMoved} path="/ringtome/device/*" />
            <${ChatApp} path="/ringtome/chat" current=${persona.current} admin=${nodeAdmin} searchQuery=${query} onSearch=${setQuery} />
            <${ChatApp} path="/ringtome/chat/new" mode="new" current=${persona.current} admin=${nodeAdmin} searchQuery=${query} onSearch=${setQuery} />
            <${ChatApp} path="/ringtome/chat/new-im" mode="new-im" current=${persona.current} admin=${nodeAdmin} searchQuery=${query} onSearch=${setQuery} />
            <${RoomRoute} path="/ringtome/user/:seg/room/:doc" current=${persona.current} admin=${nodeAdmin} searchQuery=${query} onSearch=${setQuery} />
            <${RoomRoute} path="/ringtome/user/:seg/room/:doc/line/:line" current=${persona.current} admin=${nodeAdmin} searchQuery=${query} onSearch=${setQuery} />
            <${PersonDemo} path="/ringtome/user/:seg/ui-demo" current=${persona.current} />
            <${DiffPage} path="/ringtome/user/:seg/doc/:doc/diff" current=${persona.current} />
            <${PostPage} path="/ringtome/user/:seg/post/:doc/page/:page" current=${persona.current} onTitle=${setIdTitle} />
            <${PostPage} path="/ringtome/user/:seg/post/:doc" current=${persona.current} onTitle=${setIdTitle} />
            <${PostHistory} path="/ringtome/user/:seg/post/:doc/history" />
            <${DocRoute} path="/ringtome/user/:seg/doc/:doc" current=${persona.current} appHere=${appHere} searchQuery=${query} searchKind=${searchKind} bucket=${bucket} />
            <${KeptRoute} path="/ringtome/user/:seg" />
            <${PersonOrPath} path="/ringtome/user/:seg/*" current=${persona.current} persona=${persona} session=${session} onTitle=${setIdTitle} searchQuery=${query} />
            <${AppRoute} path="/ringtome/:app" current=${persona.current} searchQuery=${query} searchKind=${searchKind} bucket=${bucket} />
            <${AppRoute} path="/ringtome/:app/notebook/:notebook" current=${persona.current} searchQuery=${query} searchKind=${searchKind} bucket=${bucket} />
            <${AppRoute} path="/ringtome/:app/:doc" current=${persona.current} searchQuery=${query} searchKind=${searchKind} bucket=${bucket} />
            <${OAuthConsent} path="/oauth/authorize" />
            <${LegacyId} path="/id/:seg" />
            <${LegacyId} path="/id/:seg/*" />
            <${LegacyHome} path="/home" current=${persona.current} />
            <${LegacyHome} path="/home/*" current=${persona.current} />
            <${LegacyHome} path="/in/*" current=${persona.current} />
            <${AtRoute} path="/:at" fallback=${NotFound} current=${persona.current} persona=${persona} session=${session} onTitle=${setIdTitle} searchQuery=${query} searchKind=${searchKind} bucket=${bucket} />
            <${AtRoute} path="/:at/*" fallback=${NotFound} current=${persona.current} persona=${persona} session=${session} onTitle=${setIdTitle} searchQuery=${query} searchKind=${searchKind} bucket=${bucket} />
            <${NotFound} default />
        </${Router}>
    `;
    // A node administrator on a server may super-pin posts to its front page (frontdoor.js).
    // The notebook shelf, for the switcher heading an app's list column (buckets.js).
    // The player (player.js) wraps every app, so the music keeps going from one to the next
    // (plans/AUDIO.md, ruling 1).
    return html`<${PlayerProvider} me=${root}><${SuperPinner.Provider} value=${nodeAdmin && !isDevice()}><${BucketShelf.Provider} value=${{ roster, onSwitch: switchBucket }}
        >${inApp ? shell(lockedBy ? html`<${LockedApp} id=${lockedBy} known=${ledger.known} />` : routed) : stage(routed)}</${BucketShelf.Provider}
    ></${SuperPinner.Provider}></${PlayerProvider}>`;
};

/// The feed's address: a kept page (`Inside`, keptpage.js).
const FEED_PATH = '/ringtome/feed';

/// The address before `/ringtome/` (2026-09-28): `/id/<seg>[/…]` goes on to its `/ringtome/user/`
/// form, the hints kept - what the node's own redirect does for a page load, done here for a link
/// followed inside the app.
const LegacyId = () => {
    const loc = useLocation();
    useEffect(() => {
        const query = loc.url.includes('?') ? loc.url.slice(loc.url.indexOf('?')) : '';
        const mapped =
            fromLegacyId(loc.path + query) ||
            loc.path.replace(/^\/id\//, '/ringtome/user/') + query;
        loc.route(mapped, true);
    }, [loc]);
    return null;
};

/// "(THIS DOCUMENT IS PRIVATE)": what a document address says to anyone it is not theirs to read,
/// and - the same words - for one that never existed (PROJECT_PLAN, "`/ringtome/` replaces …").
const PrivateDoc = () => html`<div class="null-state">
    <p class="null-title">${t('index.this-document-is-private', '(THIS DOCUMENT IS PRIVATE)')}</p>
</div>`;

/// `/ringtome/user/<root>/doc/<doc>`: any document, one resolver. Your own opens where it lives; a
/// public post opens as the post; anything else is private. (The published-from map, slice 3,
/// turns a private note's address into its post once it is published.)
const DocResolve = ({ seg, doc, current }) => {
    const loc = useLocation();
    const [privateHere, setPrivateHere] = useState(false);
    const me = current && current.root;
    useEffect(() => {
        setPrivateHere(false);
        const parsed = parseSpeakable(seg);
        const root = parsed && parsed.ok ? parsed.root : null;
        if (!root) {
            setPrivateHere(true);
            return undefined;
        }
        let live = true;
        (async () => {
            await api(`/api/id/${seg}/profile`).catch(() => null); // a peek, for someone not carried here
            try {
                await api(`/api/id/${seg}/posts/${doc}`);
                if (live) loc.route(postHref(root, doc), true);
                return;
            } catch {
                /* not a post: perhaps a note that became one */
            }
            try {
                // Slice 3 (2026-09-28): the author's `published_from` label names the post a
                // private note became; until it is published, the note stays private.
                const { post } = await api(`/api/id/${seg}/from/${doc}`);
                if (live) loc.route(postHref(root, post), true);
            } catch {
                if (live) setPrivateHere(true);
            }
        })();
        return () => {
            live = false;
        };
    }, [seg, doc, me, loc]);
    return privateHere ? html`<${PrivateDoc} />` : null;
};

/// The settings' old addresses (2026-10-09): `/ringtome/persona/<page>` - and anything beneath it -
/// is `/ringtome/settings/<page>` now, application settings `settings/app` (links.js `settingsHref`).
const SettingsMoved = () => {
    const loc = useLocation();
    useEffect(() => {
        const rest = loc.path.replace(/^\/ringtome\/persona\/?/, '');
        const [page, ...deeper] = rest.split('/');
        const query = loc.url.includes('?') ? loc.url.slice(loc.url.indexOf('?')) : '';
        loc.route(settingsHref([page, ...deeper].join('/')) + query, true);
    }, [loc]);
    return null;
};

/// Root, signed in: the console lives at /home (PROJECT_PLAN's The node's public face, 2026-09-15 - root is the
/// stranger's front page, and a reader who lands there goes on to their own).
const HomeBounce = () => {
    const loc = useLocation();
    useEffect(() => {
        loc.route(LAUNCHER, true);
    }, [loc]);
    return null;
};

/// A document app at its `/ringtome/` address (2026-09-28): the app's own list at `/ringtome/<app>`,
/// one of its notebooks at `…/notebook/<slug>` (the shell reads the notebook off the address), and -
/// the everything-view alone, which is no notebook's - a document at `/ringtome/<app>/<doc>`.
const AppRoute = ({ app: seg, doc, current, searchQuery, searchKind, bucket }) => {
    const app = appByPath(seg);
    const loc = useLocation();
    // An older address - an app by its id where it now has a path of its own (/ringtome/lost-found,
    // hrseFiles' until 2026-11-01) - goes on to the same place at the new one.
    const moved = app && appPath(app) !== seg;
    useEffect(() => {
        if (!moved) return;
        const rest = loc.url.slice(`/ringtome/${seg}`.length);
        loc.route(`${appHref(app.id)}${rest}`, true);
    }, [moved, seg]); // eslint-disable-line react-hooks/exhaustive-deps
    if (moved) return null;
    if (!app || !(app.style || app.everything)) return html`<${NotFound} />`;
    return html`<${DocsApp}
        key=${app.id}
        app=${app}
        current=${current}
        docId=${doc && HEX_ID.test(doc) ? doc : null}
        searchQuery=${searchQuery}
        searchKind=${searchKind}
        bucket=${bucket}
    />`;
};

/// The ledger's poll (unlocks.js `useLedgerPoll`), in a component that renders nothing: it wakes on
/// every save of the persona's documents, and in the shell that woke the whole app (2026-10-08).
const LedgerPoll = ({ root }) => {
    useLedgerPoll(root);
    return null;
};

/// Where this page last opened one of your documents - the app and the notebook - so an address whose
/// document isn't there says so in that notebook, beside its list (2026-10-03), not on a bare page.
let lastPlace = null; // { root, app, bucket }

/// A document's own address (2026-09-28). Yours opens in the app of the notebook the shell placed
/// it in (`appHere`); anyone else's goes to the resolver - a public post, or private.
const DocRoute = ({ seg, doc, current, appHere, searchQuery, searchKind, bucket }) => {
    const parsed = parseSpeakable(seg);
    const mine = !!(current && parsed && parsed.ok && parsed.root === current.root);
    // The row, null once the mirror holds documents and this isn't among them (deleted, or not on
    // this computer yet) - a missing row used to read as still loading, forever (2026-10-01).
    // An empty mirror is still filling, so there it keeps looking.
    // Here, as a primitive (2026-10-08, the frontend audit): `true`, null or undefined. The row
    // itself is a fresh object on every save of the open document, which re-rendered this route and
    // the whole app under it every few seconds while you typed; presence is all this route asks.
    const asked = useLive(() => {
        if (!mine) return null;
        const docs = openMirror(current.root).docs;
        return Promise.all([docs.get(doc), docs.count()]).then(([r, held]) =>
            r ? true : held > 0 ? null : undefined,
        );
    }, [mine, current && current.root, doc]);
    // Coming from the notebook's list - a different route, so this one is freshly mounted and its
    // query hasn't answered - the list that was just on screen held the document (doc/docapp.js
    // `lastRow`): it is there, with no "looking that up…" over the app in between (Curtis,
    // 2026-11-12).
    const row = asked === undefined && mine && lastRow(current.root, doc) ? true : asked;
    // The mirror not holding it is not the document not existing (Curtis, 2026-10-03: a flash of
    // "that isn't here", then the whole page): a mirror carried over from the last visit holds the
    // documents it held then, and one made since arrives with the stream a moment later. So the node
    // is asked, and only its 404 - or its word that the document is deleted - says "isn't here";
    // anything else waits for the row.
    const [gone, setGone] = useState(false);
    useEffect(() => {
        setGone(false);
        if (!mine || row !== null) return undefined;
        let live = true;
        // A deleted document still reads (delete hides, it never erases), and says so.
        api(`/api/identity/${current.root}/docs/${doc}`)
            .then((d) => live && d && d.deleted && setGone(true))
            .catch((e) => live && e && e.status === 404 && setGone(true));
        return () => {
            live = false;
        };
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [mine, current && current.root, doc, row === null]);
    if (!mine) return html`<${DocResolve} seg=${seg} doc=${doc} current=${current} />`;
    if (row === null && gone) {
        const place = lastPlace && lastPlace.root === current.root ? lastPlace : null;
        if (place)
            return html`<${DocsApp}
                key=${place.app.id}
                app=${place.app}
                current=${current}
                docId=${null}
                missing=${true}
                searchQuery=${searchQuery}
                searchKind=${searchKind}
                bucket=${place.bucket}
            />`;
        return html`<div class="null-state">
            <p class="null-title">${t('index.not-here', "that isn't here, because it was deleted or hasn't reached this computer yet.")}</p>
        </div>`;
    }
    if (!row)
        return html`<div class="console"><p class="null-sub"><span class="status-spin"><${Icons.spinner} /></span> ${t('index.looking-that-up', 'looking that up…')}</p></div>`;
    if (!row || !appHere) return html`<${PrivateDoc} />`;
    lastPlace = { root: current.root, app: appHere, bucket };
    return html`<${DocsApp}
        key=${appHere.id}
        app=${appHere}
        current=${current}
        docId=${doc}
        searchQuery=${searchQuery}
        searchKind=${searchKind}
        bucket=${bucket}
    />`;
};

/// A room at its address (2026-09-28): Chat, open on it.
const RoomRoute = ({ seg, doc, line, ...props }) => {
    const parsed = parseSpeakable(seg);
    if (!parsed || !parsed.ok) return html`<${NotFound} />`;
    return html`<${ChatApp} author=${parsed.root} doc=${doc} line=${line || null} ...${props} />`;
};

/// The place's settings' old addresses (2026-11-11): `/ringtome/device/<page>`, when they were an app
/// of their own, is `/ringtome/settings/server/<page>` now (links.js `serverHref`).
const ServerMoved = () => {
    const loc = useLocation();
    useEffect(() => {
        const rest = loc.path.replace(/^\/ringtome\/device\/?/, '');
        const query = loc.url.includes('?') ? loc.url.slice(loc.url.indexOf('?')) : '';
        loc.route(serverHref(rest) + query, true);
    }, [loc]);
    return null;
};

/// The addresses before `/ringtome/` (2026-09-08's cozy floors: `/home/<app>/…`, `/in/<bucket>/…`),
/// which documents written before 2026-09-28 still hold in their bodies (a crosslink dragged in,
/// signed and synced - never rewritten in place). Read once, with the old resolver, and sent on to
/// the `/ringtome/` address - so nothing mints them and nothing that holds one breaks.
const LegacyHome = ({ current }) => {
    const loc = useLocation();
    const [lost, setLost] = useState(false);
    const root = current && current.root;
    useEffect(() => {
        setLost(false);
        const parts = loc.path.split('/').filter(Boolean); // ['home'|'in', ...]
        const cozy = parts[0] === BUCKET_PREFIX;
        const segs = parts.slice(1);
        const go = (to) => loc.route(to, true);
        if (!cozy) {
            const [first, second, third, fourth] = segs;
            if (!first) return go(LAUNCHER);
            if (first === 'persona') return go(second ? settingsHref(second) : appHref('persona'));
            if (first === 'device') return go(serverHref(second));
            if (first === 'chat') {
                if (!second || second === 'new')
                    return go(second ? `${appHref('chat')}/new` : appHref('chat'));
                if (HEX_ID64.test(second) && third)
                    return go(roomHref(second, third, fourth || null));
            }
            const app = appByPath(first);
            if (app && !second) return go(appHref(app.id));
            if (app && second && HEX_ID.test(second) && root)
                return go(`${docHref(root, second)}${third === 'diff' ? '/diff' : ''}`);
        }
        if (!root) return undefined;
        let live = true;
        resolveSlugPath(root, segs, { cozy })
            .then((hit) => {
                if (!live) return;
                if (!hit) return setLost(true);
                if (hit.docId)
                    return go(
                        docHref(root, hit.docId) + (cozy && segs[0] ? `?bucket=${segs[0]}` : ''),
                    );
                go(
                    cozy && segs[0]
                        ? `${appHref(hit.appId)}/notebook/${segs[0]}`
                        : appHref(hit.appId),
                );
            })
            .catch(() => live && setLost(true));
        return () => {
            live = false;
        };
    }, [loc, root]);
    return lost ? html`<${NotFound} />` : null;
};
const HEX_ID64 = /^[0-9a-f]{64}$/;

/// The front door (Curtis, 2026-09-28): the sign-in, then who posted lately and what they
/// posted, each with the way on to the rest - and between them, what the server's administrators
/// super-pinned (2026-09-30).
const FrontDoor = ({ session }) => html`<div class="front-door">
    <${Welcome} session=${session} />
    <${HitCounter} />
    <${RecentPeople} limit=${20} />
    <hr class="front-rule" />
    <${SuperPins} />
    <${RecentPosts} limit=${10} />
</div>`;

/// The stranger's shell: the app's header with the search box and a sign-in button, and
/// the public routes. Everything session-bound stays out; the persona pages take a null
/// viewer and answer as they do for anyone.
const Outside = ({ session }) => {
    const loc = useLocation();
    // Nobody's in: the server's colourway, but on a person's page, theirs (colorway.js).
    useOwnColorway(null);
    // ...and the CRT screen on, the default: the choice to turn it off is a persona's.
    useWornEffects(null);
    const [query, setQuery] = useState('');
    const [idTitle, setIdTitle] = useState(null);
    // A single post has nothing to search (postshowing.js; Curtis, 2026-10-19).
    const onAPost = usePostShowing();
    // The front page is the sign-in (Curtis, 2026-09-28); the node's public feed is at /feed. The
    // addresses that were the sign-in page are the front page too (2026-09-30: "the sign in page
    // doesn't need to exist any more at all"), and not redirected: a deep link opened signed-out
    // signs in there and goes on to where it was going.
    const signingIn =
        loc.path === '/' ||
        loc.path === '/home' ||
        loc.path.startsWith('/home/') ||
        loc.path.startsWith('/in/') ||
        loc.path === LAUNCHER ||
        (loc.path.startsWith(`${LAUNCHER}/`) && !loc.path.startsWith(`${LAUNCHER}/user/`));
    const onPeople = loc.path === '/people';
    const onFeed = loc.path === '/feed';
    const kept = useKeptUrl(loc, (path) => path === '/feed' || PERSON_PATH.test(path));
    // The place's own name on the front page (2026-09-30: Horse Drawing Tycoon 2 unless its
    // administrators chose one); each other page says what it is.
    const front = useFront();
    const title =
        loc.path.startsWith('/ringtome/user/') || loc.path.startsWith('/@')
            ? idTitle || ''
            : onPeople
              ? t('index.people', 'people')
              : onFeed
                ? t('index.feed', 'feed')
                : frontName(front);
    // One button, home (Curtis, 2026-09-30: on a phone the four overlapped the title and the search,
    // and "the whole site works fine with just a home button"), and not on the front page, which is
    // home - where the feed and people are instead (the same day: "it immediately feels a little
    // harder to navigate without them"); the front page has no search, so the band has the room.
    // Under 900px the title leaves the band for the top of the page (`.outside-page-title`).
    const header = html`<header class="app-header">
        <span class="app-header-lead">
            <span class="app-header-title outside-band-title">${title}</span>
        </span>
        ${
            !signingIn &&
            !onAPost &&
            html`<span class="app-header-search-box">
            <input
                class="app-header-search"
                type="search"
                placeholder=${t('index.search-this-node', 'search this node…')}
                value=${query}
                onInput=${(e) => setQuery(e.currentTarget.value)}
            />
        </span>`
        }
        <span class="app-header-actions">
            ${
                signingIn
                    ? html`<button
                          class="app-header-btn"
                          title=${t('index.feed', 'feed')}
                          onClick=${() => loc.route('/feed')}
                      ><${Icons.feed} /></button>
                      <button
                          class="app-header-btn"
                          title=${t('index.people', 'people')}
                          onClick=${() => loc.route('/people')}
                      ><${Icons.people} /></button>`
                    : html`<button
                      class="app-header-btn"
                      title=${t('index.home', 'home')}
                      onClick=${() => loc.route('/')}
                  ><${Icons.home} /></button>`
            }
        </span>
    </header>`;
    // The public feed and a person's page stay alive under a post opened from them, as inside
    // (keptpage.js; 2026-10-09).
    const keptPath = kept.url && kept.url.split('?')[0];
    const keptPerson = keptPath && PERSON_PATH.exec(keptPath);
    const keptPage =
        keptPath === '/feed'
            ? html`<${KeptLayer} key=${kept.url} visible=${kept.visible} fill=${true}>
                  <${NodeFeed} current=${null} searchQuery=${query} />
              </${KeptLayer}>`
            : keptPerson &&
              html`<${KeptLayer} key=${kept.url} visible=${kept.visible}>
                  ${
                      keptPerson[2]
                          ? html`<${SlugPage} slug=${decodeURIComponent(keptPerson[2])} current=${null} persona=${null} session=${null} onTitle=${setIdTitle} hidden=${!kept.visible} searchQuery=${query} />`
                          : html`<${IdPage} seg=${decodeURIComponent(keptPerson[1])} current=${null} persona=${null} session=${null} onTitle=${setIdTitle} hidden=${!kept.visible} searchQuery=${query} />`
                  }
              </${KeptLayer}>`;
    return html`<div class="app-frame">
        ${header}
        <div class="app-frame-inner">
            ${title && html`<h1 class="outside-page-title">${title}</h1>`}
            ${keptPage}
            <${Router}>
                <${FrontDoor} path="/" session=${session} />
                <${KeptRoute} path="/feed" />
                <${NodePeople} path="/people" current=${null} searchQuery=${query} />
                <${PostPage} path="/ringtome/user/:seg/post/:doc/page/:page" current=${null} onTitle=${setIdTitle} />
                <${PostPage} path="/ringtome/user/:seg/post/:doc" current=${null} onTitle=${setIdTitle} />
                <${PostHistory} path="/ringtome/user/:seg/post/:doc/history" />
                <${DocResolve} path="/ringtome/user/:seg/doc/:doc" current=${null} />
                <${PrivateDoc} path="/ringtome/user/:seg/room/:doc" />
                <${PrivateDoc} path="/ringtome/user/:seg/room/:doc/line/:line" />
                <${KeptRoute} path="/ringtome/user/:seg" />
                <${PersonOrPath} path="/ringtome/user/:seg/*" current=${null} persona=${null} session=${null} onTitle=${setIdTitle} searchQuery=${query} />
                <${PublicGroupPage} path="/ringtome/people/groups/:group" current=${null} onTitle=${setIdTitle} searchQuery=${query} />
                <${ToGroup} path="/ringtome/groups/:group" />
                <${LegacyId} path="/id/:seg" />
                <${LegacyId} path="/id/:seg/*" />
                <${AtRoute} path="/:at" fallback=${Welcome} current=${null} persona=${null} session=${session} onTitle=${setIdTitle} searchQuery=${query} />
                <${AtRoute} path="/:at/*" fallback=${Welcome} current=${null} persona=${null} session=${session} onTitle=${setIdTitle} searchQuery=${query} />
                <${FrontDoor} default session=${session} />
            </${Router}>
        </div>
    </div>`;
};

/// The public group page's first address (2026-10-17), now its address in People.
const ToGroup = ({ group }) => {
    const loc = useLocation();
    useEffect(() => loc.route(groupHref(group), true), [loc, group]);
    return null;
};

const App = () => {
    const session = useSession();

    // A person's own domain (domainsite.js): their reading site, signed in or out - no one signs
    // in there.
    const site = siteSeg();
    if (site) {
        return html`
            <${LocationProvider}>
                <${ErrorBoundary} onError=${(error) => console.error(error)}>
                    <div class="app-main"><${DomainSite} seg=${site} /></div>
                </${ErrorBoundary}>
            </${LocationProvider}>
        `;
    }

    // An upload link (uploadlink.js) is the same page signed in or out: the address is the permission.
    const uploading = /^\/upload\/([0-9a-f]{64})$/.exec(window.location.pathname);
    if (uploading) {
        return html`<div class="app-main"><${UploadLink} token=${uploading[1]} /></div>`;
    }

    // First paint: don't flash the front door at someone who's already in.
    if (session.checking) {
        return html`<div class="app-main"><div class="loading-shell"><p>${t('index.loading-2', 'Loading…')}</p></div></div>`;
    }

    // No session: the node's public face (PROJECT_PLAN's The node's public face, ruling 8) - the front page, the
    // people page and every persona's page, with a sign-in affordance where the persona
    // menu sits; the sign-in itself lives at /home, where every app URL lands a stranger.
    if (!session.account) {
        return html`
            <${LocationProvider}>
                <${ErrorBoundary} onError=${(error) => console.error(error)}>
                    <div class="app-main">
                        <${Outside} session=${session} />
                    </div>
                </${ErrorBoundary}>
            </${LocationProvider}>
        `;
    }

    return html`
        <${LocationProvider} scope=${/^\/(home|in|ringtome)(\/|$)|^\/@[^/]/}>
            <${ErrorBoundary} onError=${(error) => console.error(error)}>
                <${PushRoutes} />
                <div class="app-main">
                    <${Inside} session=${session} />
                </div>
            </${ErrorBoundary}>
        </${LocationProvider}>
    `;
};

/// A link to a `/ringtome/` address at ANOTHER origin - pasted from a friend's node, or from a desktop
/// app's localhost - is this node's own address for the same thing (pure/ringtome.js; 2026-09-28).
/// Pointed at, focused or clicked, it takes the local path, before the router reads it: so following
/// it stays here, and so does opening it in a new tab. Anything that is not an address is untouched.
///
/// Another node's `@name` address too (plans/WEB_ADDRESSES.md, slice 3; Curtis, 2026-10-11: people
/// should "pull links from horsedrawingtycoon and comment on them from their own apps"): that node is
/// asked what it names, on the first point or focus, and the link takes the local address once it
/// answers. A plain click before then waits for the answer - and follows the link as written if
/// there is none. A link that opens in a new tab, or with a modifier held, is left as it is.
function rehomeLink(e) {
    const a = e.target && e.target.closest ? e.target.closest('a[href]') : null;
    if (!a) return;
    const href = a.getAttribute('href');
    if (!href || href.startsWith('/')) return;
    const local = rehome(href);
    if (local) {
        a.setAttribute('href', local);
        return;
    }
    const at = parseAtAddress(href);
    if (!at || at.origin === window.location.origin.toLowerCase()) return;
    const known = webAddressKnown(href);
    const inApp = (to) => {
        a.setAttribute('href', to);
        a.removeAttribute('target'); // it opens here now, like any address of ours
    };
    if (known) {
        inApp(known);
        return;
    }
    if (known === null) return; // that node named nothing: the link stays the web's
    const asked = webAddress(href);
    if (e.type !== 'click') return;
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey)
        return;
    e.preventDefault();
    e.stopPropagation();
    asked.then((to) => {
        if (to) {
            inApp(to);
            a.click();
        } else {
            window.location.assign(href);
        }
    });
}

/// A link to the web or to mail, clicked in the desktop app, opens in the system's browser or mail
/// app by the shell's hand (pure/outward.js; shell.rs `open_link_handler`). The webview on the Mac
/// never made these clicks a navigation the shell is asked about (2026-10-22: run from a terminal,
/// the app logged nothing for the version label or the update notice), so no rewrite of the link
/// could reach it. Bubbling, after the router and `rehomeLink` have had their say. Desktop only:
/// a phone's shell takes no requests, and there a plain link opens as it always has. A refusal
/// (an old shell) leaves the click to the webview, as before.
function handOutLink(e) {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey)
        return;
    const a = e.target && e.target.closest ? e.target.closest('a[href]') : null;
    if (!a || a.hasAttribute('download')) return;
    const url = outwardLink(a.getAttribute('href'), window.location.href);
    if (!url) return;
    e.preventDefault();
    api('/api/shell/open-link', { method: 'POST', body: JSON.stringify({ url }) }).catch((err) =>
        console.warn('the app could not open that link', err),
    );
}

function main() {
    let app = document.getElementById('app');
    console.log('Horse Drawing Tycoon 2 UI loaded!');
    // Before the first render: `t` reads the active catalog at call time, so a locale chosen after
    // paint would leave the first screen in English. This also stamps `<html lang>`, which is where
    // a screen reader takes its pronunciation from.
    setLocale(detectLocale());
    // Every `title` in the app becomes the house tooltip - quicker than the browser's (tooltip.js).
    installTooltips();
    // A picture shown smaller than it is opens full size, to pinch and pan (zoomview.js).
    installPictureViewer();
    for (const kind of ['pointerover', 'focusin', 'click'])
        document.addEventListener(kind, rehomeLink, true);
    if (isDesktopApp()) document.addEventListener('click', handOutLink);
    // The Mac app's window leaves full screen on an Escape the page didn't claim (Curtis,
    // 2026-10-19: vim's normal mode, pressed once too often): the webview hands an unclaimed key
    // up to the window, and AppKit takes Escape as "cancel" - out of full screen. Escape is the
    // page's here (vim, every modal, every menu), so each one is claimed last, on its way out of
    // the page, after everything in it has had it; full screen still leaves by the green button
    // or its keys.
    if (isMacApp())
        window.addEventListener('keydown', (e) => {
            if (e.key === 'Escape') e.preventDefault();
        });
    // One provider at the root sets the house icon style: Phosphor, DUOTONE, sized to the font
    // (1em, so the containers' existing font-size rules size the glyphs), in currentColor. The
    // provider value REPLACES Phosphor's defaults rather than merging, so size lives here too; the
    // `ph` class is the hook the stylesheet uses to seat the glyphs on the text baseline.
    // The page's reading copy (plans/CRAWLING.md) is for crawlers and readers without scripts; the
    // app shows the same thing, so the copy goes before the app draws - one copy of the words in
    // the page, never a hidden second.
    for (const copy of document.querySelectorAll('.reading-copy')) copy.remove();
    render(
        html`<${IconContext.Provider}
            value=${{ weight: 'duotone', size: '1em', className: 'ph' }}
        ><${App} /></${IconContext.Provider}>`,
        app,
    );
}

main();
