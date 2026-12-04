// The facet strip on the feed and on a person's page (2026-09-07): the buckets and tags
// across the WHOLE set, counted by the node (`/feed/labels`, `/id/<seg>/labels`), each
// list one line of as many as fit, with a "more" that opens the rest (2026-09-30). Picking narrows the page
// through the same door the search uses (postsearch.js): buckets widen among themselves,
// tags each narrow, and the words narrow what survives. Hidden when there is nothing to
// pick from.
import { h } from 'preact';
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import htm from 'htm';

import { useLocation } from 'preact-iso';

import { api } from './net.js';
import { t } from './i18n.js';
import { useOwns } from './unlocks.js';
import { Icons } from './icons.js';
import { KIND_ICON, tagIconRole } from './pure/tagicons.js';
import {
    authorChips,
    bucketChips,
    cycleMe,
    cyclePick,
    facetSlice,
    fitCount,
    LEFT_OUT,
    OPEN_LINES,
    beyondBase,
    keepsBase,
    pickState,
    picksFromQuery,
    queryWithPicks,
    withBase,
    tagFamily,
    tagRows,
    wrapLines,
} from './pure/facets.js';

const html = htm.bind(h);

/// The counts for one listing: `{ buckets, tags }` or null until they land. `refresh`
/// bumps to ask again (a page that just posted).
export function useLabels(url, refresh = 0) {
    const [labels, setLabels] = useState(null);
    useEffect(() => {
        if (!url) return undefined;
        let live = true;
        api(url)
            .then((r) => live && setLabels(r || { buckets: [], tags: [] }))
            .catch(() => live && setLabels({ buckets: [], tags: [] }));
        return () => {
            live = false;
        };
    }, [url, refresh]);
    return labels;
}

/// A chip's hover where the tags only narrow - the files browser, the picture picker: on or off,
/// never the strip's third "left out" state.
export const narrowTitle = (state) =>
    state === 'only'
        ? t('facets.narrow-on', 'showing only what is tagged this, and a click lets it go')
        : t('facets.narrow-off', 'click to show only what is tagged this');

/// The tag rows' labels, beside the kind row's "show" and the bucket row's "in".
const TAG_ROW_LABELS = {
    size: () => t('facets.size', 'size'),
    media: () => t('facets.media', 'media'),
    tags: () => t('facets.tags', 'tagged'),
};

/// The kind row's words (the node speaks in keys).
const KIND_NAMES = {
    post: () => t('facets.kind-posts', 'posts'),
    reply: () => t('facets.kind-replies', 'replies'),
    rebroadcast: () => t('facets.kind-rebroadcasts', 'rebroadcasts'),
    book: () => t('facets.kind-books', 'books'),
    room: () => t('facets.kind-rooms', 'rooms'),
    rss: () => t('facets.kind-feed-items', 'feed items'),
};

/// A chip's look and its words, by where it stands: left alone, "only", or left out - and what the
/// next click does, since a chip that cycles should say where it goes.
const CHIP_CLASS = { only: 'facet-chip facet-chip-on', out: 'facet-chip facet-chip-out' };
const chipClass = (state) => CHIP_CLASS[state] || 'facet-chip';
const chipTitle = (state) =>
    state === 'only'
        ? t('facets.chip-only', 'showing only these, and a click leaves them out instead')
        : state === 'out'
          ? t('facets.chip-out', 'left out, and a click shows them again')
          : t('facets.chip-alone', 'click to show only these; click again to leave them out');

/// One row of chips, one line of them (Curtis, 2026-09-30: the space "isn't really taken into
/// account"): as many as its width holds, then "and n more…", which opens the rest onto the lines
/// below. The chips are measured once per list - every one shown on the line, unseen, before the
/// first paint - and a resize only re-does the arithmetic (pure/facets.js `fitCount`). A picked
/// value shows whatever the fit (`facetSlice`), so what narrows the page is never folded away.
/// `picked` are the row's "only" values, `out` its left-out ones (2026-10-01, three-state chips).
///
/// "More" opens the rest in place only while they fit `OPEN_LINES` lines (Curtis, 2026-10-02: a
/// blog and its toots imported came to some 250 tags); past that it opens a search box over them
/// instead, its matches in a box that scrolls rather than a wall that takes the page. The picked
/// values stay on the row either way. `titleOf(state)` words a chip's hover where the row is not
/// three-state (the files browser's tags only narrow). `icons(value)` names the icon role a value
/// wears before its word, if any (pure/tagicons.js).
export const FacetRow = ({
    label,
    items: counted,
    picked,
    out,
    onToggle,
    names,
    extra = null,
    titleOf = chipTitle,
    icons = null,
}) => {
    const [mode, setMode] = useState('line'); // 'line' | 'open' | 'search'
    const expanded = mode === 'open';
    const searching = mode === 'search';
    const [query, setQuery] = useState('');
    const rowRef = useRef(null);
    const measured = useRef(null); // { sig, widths, fixed, more, gap }
    const [fit, setFit] = useState(null); // { n }: a fresh object, so every reckoning re-renders
    // A picked value always shows, either way, even once nothing is left under it - so it can be
    // clicked on round.
    const chosen = [...(picked || []), ...(out || [])];
    const have = new Set((counted || []).map((f) => f.value));
    const items = [
        ...(counted || []),
        ...chosen.filter((v) => !have.has(v)).map((value) => ({ value, count: 0 })),
    ];
    const word = (v) => (names && names[v] ? names[v]() : v);
    const glyph = (v) => {
        const role = icons && icons(v);
        return role && Icons[role] ? html`<${Icons[role]} />` : null;
    };
    const stateIn = (v) =>
        (picked || []).includes(v) ? 'only' : (out || []).includes(v) ? 'out' : null;
    const sig = `${extra ? 'x' : ''}|${items.map((f) => `${f.value}:${f.count}`).join('|')}|${(picked || []).join('|')}|${(out || []).join('|')}`;
    const measuring = mode === 'line' && (!measured.current || measured.current.sig !== sig);
    const reckon = () => {
        const row = rowRef.current;
        const m = measured.current;
        if (!row || !m) return;
        setFit({ n: fitCount(m.widths, row.clientWidth - m.fixed, m.more, m.gap) });
    };
    useLayoutEffect(() => {
        const row = rowRef.current;
        if (!measuring || !row) return;
        const width = (e) => e.getBoundingClientRect().width;
        const gap = parseFloat(getComputedStyle(row).columnGap) || 0;
        const fixed = [
            ...row.querySelectorAll(':scope > .facet-row-label, :scope > [data-facet-extra]'),
        ].reduce((sum, e) => sum + width(e) + gap, 0);
        const moreButton = row.querySelector(':scope > [data-facet-more]');
        measured.current = {
            sig,
            widths: [...row.querySelectorAll(':scope > [data-facet]')].map(width),
            fixed,
            more: moreButton ? width(moreButton) : 0,
            gap,
        };
        reckon();
    });
    useEffect(() => {
        const row = rowRef.current;
        if (!row || typeof ResizeObserver === 'undefined') return undefined;
        const watch = new ResizeObserver(() => reckon());
        watch.observe(row);
        return () => watch.disconnect();
    }, []);
    if (items.length === 0 && !extra) return null;
    // "More": in place when the rest wraps onto few enough lines, else the search box.
    const more = () => {
        const row = rowRef.current;
        const m = measured.current;
        const lines =
            row && m ? wrapLines(m.widths, row.clientWidth - m.fixed, row.clientWidth, m.gap) : 1;
        setQuery('');
        setMode(lines <= OPEN_LINES ? 'open' : 'search');
    };
    const chip = (f) => html`<button
        key=${f.value}
        data-facet
        class=${chipClass(stateIn(f.value))}
        title=${titleOf(stateIn(f.value))}
        onClick=${() => onToggle(f.value)}
    >${glyph(f.value)}${word(f.value)} <span class="facet-count">${f.count}</span></button>`;
    if (searching) {
        const q = query.trim().toLowerCase();
        const matches = items.filter(
            (f) => !chosen.includes(f.value) && (!q || word(f.value).toLowerCase().includes(q)),
        );
        return html`<div class="facet-search">
            <div class="facet-row facet-row-open" ref=${rowRef}>
                <span class="facet-row-label">${label}</span>
                ${extra && html`<span class="facet-row-extra" data-facet-extra>${extra}</span>`}
                ${items.filter((f) => chosen.includes(f.value)).map(chip)}
                <input
                    class="facet-search-box"
                    type="search"
                    placeholder=${t('facets.find-one-of-n', 'find one of {n}…', { n: items.length })}
                    value=${query}
                    onInput=${(e) => setQuery(e.currentTarget.value)}
                    onKeyDown=${(e) => e.key === 'Escape' && setMode('line')}
                    ref=${(el) => el && !el.dataset.focused && ((el.dataset.focused = '1'), el.focus())}
                />
                <button class="facet-more" onClick=${() => setMode('line')}>${t('facets.fewer', 'fewer')}</button>
            </div>
            <div class="facet-search-results">
                ${matches.map(chip)}
                ${matches.length === 0 && html`<span class="facet-search-none">${t('facets.none-match', 'nothing matches')}</span>`}
            </div>
        </div>`;
    }
    // Measuring: every chip, and the widest "more" the row could need, on the one line.
    const top = expanded || measuring || !fit ? items.length : fit.n;
    const { shown, hidden } = facetSlice(items, chosen, expanded, top);
    const folds = !!fit && fit.n < items.length;
    return html`<div class=${expanded ? 'facet-row facet-row-open' : 'facet-row'} ref=${rowRef}>
        <span class="facet-row-label">${label}</span>
        ${extra && html`<span class="facet-row-extra" data-facet-extra>${extra}</span>`}
        ${shown.map(chip)}
        ${
            measuring &&
            html`<button class="facet-more" data-facet-more tabindex="-1" aria-hidden="true">
            ${t('facets.and-n-more', 'and {n} more…', { n: items.length })}
        </button>`
        }
        ${
            !measuring &&
            hidden > 0 &&
            html`<button class="facet-more" onClick=${more}>
            ${t('facets.and-n-more', 'and {n} more…', { n: hidden })}
        </button>`
        }
        ${expanded && folds && html`<button class="facet-more" onClick=${() => setMode('line')}>${t('facets.fewer', 'fewer')}</button>`}
    </div>`;
};

/// A row of tags to narrow by - a `FacetRow`, shown once tags are owned (plans/UNLOCKS.md).
export const TagFacetRow = (props) => (useOwns('tags') ? html`<${FacetRow} ...${props} />` : null);

/// A group's chip words: its name, from the groups the reader is in.
const groupNamer = (groups) => {
    const names = {};
    for (const g of groups || []) names[g.group || g.value] = () => g.name || '…';
    return names;
};
const groupIcon = () => 'group';

/// An author's chip words: the name the node knows, else the start of their root.
const authorNamer = (authors) => {
    const names = {};
    for (const a of authors || []) names[a.value] = () => a.name || `${a.value.slice(0, 8)}…`;
    return names;
};

/// The strip: `labels` from `useLabels`, `picks` as `{ kinds, buckets, tags, authors }` (each row's
/// "only" values) with `notKinds`, `notBuckets`, `notTags`, `notAuthors` (its left-out ones) and
/// `me`, and `onPicks` with the next picks. `self` is the reader's own root, whose chip is "me". Every chip cycles the same way (Curtis, 2026-10-01): left alone, only,
/// left out - "only" picks in one row widen to either, the rows narrow together.
export const LabelFacets = ({
    labels,
    picks,
    onPicks,
    meChip = false,
    note = null,
    free = false,
    self = null,
    groups = [],
}) => {
    // Filters are bought with tags (plans/UNLOCKS.md, "Reactions, tags & filters") - by a persona.
    // Someone who isn't signed in has none to buy them with, and reads a person's page or the
    // node's feed narrowed all the same (Curtis, 2026-10-11: "just my books", "just my
    // rebroadcasts"): `free` there.
    const owned = useOwns('tags');
    if (!owned && !free) return null;
    if (
        !meChip &&
        (!labels ||
            ((labels.kinds || []).length === 0 &&
                (labels.buckets || []).length === 0 &&
                (labels.tags || []).length === 0))
    )
        return null;
    const toggle = (row) => (value) => onPicks(cyclePick(picks, row, value));
    // "me" (Curtis, 2026-09-27), the reader's own feed only: your own posts, cycling like every
    // other chip - among the rest, only yours, or left out (`picks.me`: undefined, 'only', false).
    const meState = picks.me === 'only' ? 'only' : picks.me === false ? 'out' : null;
    const me = meChip
        ? html`<button
              class=${chipClass(meState)}
              title=${chipTitle(meState)}
              onClick=${() => onPicks({ ...picks, me: cycleMe(picks.me) })}
          ><${Icons.me} />${t('facets.me', 'me')}</button>`
        : null;
    return html`<div class="facets">
        ${
            /* The kind row (Curtis, 2026-09-08): posts, replies, rebroadcasts, books - the
            same semantics as the rows below it: nothing picked shows everything, a pick
            narrows to just those. "posts" is what is none of the other kinds. */ ''
        }
        <${FacetRow} label=${t('facets.kinds', 'show')} items=${(labels && labels.kinds) || []} picked=${picks.kinds} out=${picks[LEFT_OUT.kinds]} onToggle=${toggle('kinds')} names=${KIND_NAMES} icons=${(v) => KIND_ICON[v]} />
        <${FacetRow} label=${t('facets.buckets', 'in')} items=${bucketChips(labels && labels.buckets)} picked=${picks.buckets} out=${picks[LEFT_OUT.buckets]} onToggle=${toggle('buckets')} />
        ${
            /* Who wrote it (Curtis, 2026-10-11), the most prolific first - when there is a choice:
            two authors, or one already picked. On the reader's own feed "me" leads it, where it had
            sat in the kind row (Curtis, the same day: "now there's definitely a location for 'me'"),
            and the row is always there to hold it. */ ''
        }
        ${(() => {
            const authors = authorChips(labels && labels.authors, self);
            const chosen = [...(picks.authors || []), ...(picks[LEFT_OUT.authors] || [])];
            if (!me && authors.length < 2 && !chosen.length) return null;
            return html`<${FacetRow} label=${t('facets.authors', 'by')} items=${authors} picked=${picks.authors} out=${picks[LEFT_OUT.authors]} onToggle=${toggle('authors')} names=${authorNamer(labels && labels.authors)} extra=${me} />`;
        })()}
        ${
            /* Your groups (Curtis, 2026-10-16), a row of their own and only when you're in any:
            every group you're in, by name, with how many of its posts the feed holds - picked,
            the feed is that group's posts, and every other row counts within it. */ ''
        }
        ${(() => {
            if (!groups.length) return null;
            const counted = Object.fromEntries(
                ((labels && labels.groups) || []).map((g) => [g.value, g.count]),
            );
            const items = groups.map((g) => ({ value: g.group, count: counted[g.group] || 0 }));
            return html`<${FacetRow} label=${t('facets.groups', 'groups')} items=${items} picked=${picks.groups} out=${picks[LEFT_OUT.groups]} onToggle=${toggle('groups')} names=${groupNamer(groups)} icons=${groupIcon} />`;
        })()}
        ${
            /* The tag row split three ways (Curtis, 2026-10-02): a post's size, its media, and every
            other tag - each row only when it has something to pick, and each a row like the
            others (the node narrows across them). All three are the `tags` picks underneath. */ ''
        }
        ${['size', 'media', 'tags'].map((family) => {
            const items = tagRows(labels && labels.tags)[family];
            const picked = (picks.tags || []).filter((v) => tagFamily(v) === family);
            const out = (picks[LEFT_OUT.tags] || []).filter((v) => tagFamily(v) === family);
            if (!items.length && !picked.length && !out.length) return null;
            return html`<${FacetRow} key=${family} label=${TAG_ROW_LABELS[family]()} items=${items} picked=${picked} out=${out} onToggle=${toggle('tags')} icons=${tagIconRole} />`;
        })}
        ${note && html`<p class="facets-note">${note}</p>`}
    </div>`;
};

/// What the strip has picked, said in one line where the strip itself is folded away (the feed's
/// options closed - Curtis, 2026-10-08): `lead`, any words the host puts first (the feed's curiosity
/// and order), then every chip that isn't left alone, in the strip's order - me, kinds, buckets,
/// tags - each in its strip look, and a press cycles it as the strip would. Nothing to say, nothing
/// drawn.
export const PickedFacets = ({
    picks,
    onPicks,
    lead = null,
    labels = null,
    free = false,
    groups = [],
}) => {
    const owned = useOwns('tags') || free;
    const chips = [];
    const chip = (key, state, glyph, word, onClick) =>
        chips.push(
            html`<button key=${key} class=${chipClass(state)} title=${chipTitle(state)} onClick=${onClick}>${glyph}${word}</button>`,
        );
    if (owned) {
        const meState = picks.me === 'only' ? 'only' : picks.me === false ? 'out' : null;
        if (meState)
            chip('me', meState, html`<${Icons.me} />`, t('facets.me', 'me'), () =>
                onPicks({ ...picks, me: cycleMe(picks.me) }),
            );
        const icon = (role) => (role && Icons[role] ? html`<${Icons[role]} />` : null);
        const names = authorNamer(labels && labels.authors);
        const groupNames = groupNamer([...((labels && labels.groups) || []), ...groups]);
        const rows = [
            ['kinds', (v) => icon(KIND_ICON[v]), (v) => (KIND_NAMES[v] ? KIND_NAMES[v]() : v)],
            ['buckets', () => null, (v) => v],
            ['authors', () => null, (v) => (names[v] ? names[v]() : `${v.slice(0, 8)}…`)],
            ['tags', (v) => icon(tagIconRole(v)), (v) => v],
            [
                'groups',
                () => icon('group'),
                (v) => (groupNames[v] ? groupNames[v]() : `${v.slice(0, 8)}…`),
            ],
        ];
        for (const [row, glyph, word] of rows) {
            for (const v of [...(picks[row] || []), ...(picks[LEFT_OUT[row]] || [])]) {
                chip(`${row}:${v}`, pickState(picks, row, v), glyph(v), word(v), () =>
                    onPicks(cyclePick(picks, row, v)),
                );
            }
        }
    }
    if (!lead && chips.length === 0) return null;
    return html`<div class="facets-picked">${lead}${chips}</div>`;
};

export const NO_PICKS = {
    kinds: [],
    buckets: [],
    tags: [],
    authors: [],
    groups: [],
    notKinds: [],
    notBuckets: [],
    notTags: [],
    notAuthors: [],
    notGroups: [],
};

/// The picks, kept for the browser session (Curtis, 2026-09-08): a refresh of the feed
/// or of a person's page finds the same kinds, buckets and tags picked. Keyed by the
/// page - the feed per persona, a person's page per person - in sessionStorage, so it
/// stays in this tab and never crosses a server. Storage may be absent or full; the picks
/// then live for the page alone.
const PICKS_PREFIX = 'picks:';
const readPicks = (key) => {
    try {
        const raw = sessionStorage.getItem(PICKS_PREFIX + key);
        const p = raw ? JSON.parse(raw) : null;
        return p && typeof p === 'object' ? { ...NO_PICKS, ...p } : NO_PICKS;
    } catch {
        return NO_PICKS;
    }
};
const writePicks = (key, picks) => {
    try {
        if (anyPicks(picks)) sessionStorage.setItem(PICKS_PREFIX + key, JSON.stringify(picks));
        else sessionStorage.removeItem(PICKS_PREFIX + key);
    } catch {
        /* no storage: the picks live for the page */
    }
};
/// `free` as `LabelFacets`' own: someone not signed in narrows without owning filters.
///
/// `inUrl` (Curtis, 2026-10-11): the picks live in the page's address too, so a narrowed page is
/// a link to hand on - "just my books" is `?kind=book`. Only on pages anyone may open (a person's
/// page, the node's feed); the reader's own feed keeps its picks to itself, and keeps them in its
/// saved feeds. An address that names picks outranks the tab's memory, and a pick replaces the
/// address rather than pushing one, so the back button leaves the page rather than unpicking.
///
/// `base` and `home` (plans/WEB_ADDRESSES.md, ruling 7): a notebook's folder is the person's page
/// narrowed to it - `base` the picks the folder stands for, which the address doesn't spell out,
/// and `home` the person's own address, where unpicking the folder's notebook goes. A folder's
/// picks aren't the tab's memory of the person's page, so they're never kept as it.
export function usePicks(key, free = false, { inUrl = false, base = null, home = null } = {}) {
    const loc = useLocation();
    const search = inUrl ? (loc.url.split('?')[1] ?? '') : '';
    const baseKey = base ? JSON.stringify(base) : '';
    const initial = () => {
        const named = inUrl && picksFromQuery(search);
        if (base) return { ...NO_PICKS, ...withBase(base, named || NO_PICKS) };
        if (named) return { ...NO_PICKS, ...named };
        return key ? readPicks(key) : NO_PICKS;
    };
    const [picks, setPicksState] = useState(initial);
    useEffect(() => {
        setPicksState(initial());
        // A link followed to this same page with other picks in it.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [key, search, baseKey]);
    const setPicks = (next) => {
        setPicksState(next);
        if (key && !base) writePicks(key, next);
        if (inUrl) {
            if (base && home && !keepsBase(base, next)) {
                // The folder's notebook unpicked: the person's page, with whatever else is picked.
                loc.route(`${home}${queryWithPicks('', next)}`);
                return;
            }
            const path = loc.url.split('?')[0];
            const query = queryWithPicks(search, base ? beyondBase(base, next) : next);
            if (`${path}${query}` !== loc.url) loc.route(`${path}${query}`, true);
        }
    };
    // No filters owned, no filter in force: a pick kept from before can't narrow a list unseen.
    const owned = useOwns('tags') || free;
    return [owned ? picks : NO_PICKS, setPicks];
}
export const anyPicks = (picks) =>
    !!(
        picks &&
        (picks.me === false ||
            picks.me === 'only' ||
            // Every row LEFT_OUT names - the groups row too (2026-10-16: a group picked alone left
            // "all" lit, and wasn't kept for the tab).
            Object.keys(LEFT_OUT).some(
                (row) => (picks[row] || []).length || (picks[LEFT_OUT[row]] || []).length,
            ))
    );
