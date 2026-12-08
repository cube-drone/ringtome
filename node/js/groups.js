// Groups (plans/GROUPS.md, section 7): a tab in People, and a group's own page under it. The
// tab lists the current persona's groups and the invites waiting on them, and founds new ones.
// The page is shaped like a persona's - the group's details and membership on top, its posts
// beneath - and only a member, or someone it has invited, sees any of it. Everything is the
// node's answer from the group's routes (node/src/roster.rs); nothing here is mirrored, since a
// group's lanes are the node's memo, never the persona's ledger.
import { h } from 'preact';
import { useState, useEffect, useCallback } from 'preact/hooks';
import htm from 'htm';
import { useLocation } from 'preact-iso';

import { api } from './net.js';
import {
    appHref,
    groupChatHref,
    groupComposeHref,
    groupHref,
    groupsHref,
    roomHref,
} from './links.js';
import { openMirror, useLive } from './mirror.js';
import { PersonChip, PersonInline, PersonRow, bannerStyle } from './person.js';
import { ImagePickModal } from './doc/imagepick.js';
import { Modal } from './modal.js';
import { DrawingThumb } from './doc/drawing.js';
import { avatarBytes } from './pickbytes.js';
import { GroupHeroMark, GroupMark, GroupTabHead, forgetGroupFace } from './groupface.js';
import { PostEntry, useOwnPostEditing } from './postentry.js';
import { GroupThread, ParentContexts } from './postpage.js';
import { BookReader } from './doc/bookreader.js';
import { GroupFeed, PublicGroupPage } from './publicgroup.js';
import { LabelFacets, useLabels, usePicks } from './facets.js';
import { narrowParams, useSearch } from './postsearch.js';
import { SearchResults, roomsNamed, useRoomSearch } from './apps/chat.js';
import { PostList } from './postlist.js';
import { filterContacts } from './pure/people.js';
import {
    groupsInOrder,
    inviteCandidates,
    isInvite,
    membersAtAGlance,
    membersInOrder,
    pinnedFirst,
} from './pure/groups.js';
import { speakable } from './speakable.js';
import { Icons } from './icons.js';
import { t } from './i18n.js';
import { useShowsAPost } from './postshowing.js';

const html = htm.bind(h);

/// People's two tabs: the people you know, and your groups.
export const PeopleTabs = ({ tab }) => {
    const tabLink = (to, href, icon, words) =>
        html`<a class=${tab === to ? 'tab active' : 'tab'} href=${href}><${icon} /> ${words}</a>`;
    return html`<nav class="welcome-tabs people-tabs">
        ${tabLink('people', appHref('people'), Icons.people, t('apps.groups.tab-people', 'people'))}
        ${tabLink('groups', groupsHref(), Icons.group, t('apps.groups.tab-groups', 'groups'))}
    </nav>`;
};

/// A route's answer, re-read on demand: `[value, error, reload]`.
const useAnswer = (path) => {
    const [value, setValue] = useState(null);
    const [error, setError] = useState(null);
    const [turn, setTurn] = useState(0);
    useEffect(() => {
        if (!path) return undefined;
        let live = true;
        api(path)
            .then((v) => {
                if (!live) return;
                setValue(v);
                setError(null);
            })
            .catch((e) => live && setError(e));
        return () => {
            live = false;
        };
    }, [path, turn]);
    return [value, error, useCallback(() => setTurn((n) => n + 1), [])];
};

const post = (path, body = {}) => api(path, { method: 'POST', body: JSON.stringify(body) });

// ---------------------------------------------------------------------------------------------
// The Groups tab

const STANDING_WORDS = {
    invite: () => t('apps.groups.standing-invite', 'invited you'),
    invited: () => t('apps.groups.standing-invited', 'invited'),
    owner: () => t('apps.groups.standing-owner', 'owner'),
    member: () => t('apps.groups.standing-member', 'member'),
};

/// A group page's tabs, in words.
const TAB_WORDS = {
    public: () => t('exportpage.part-public', 'public posts'),
    private: () => t('apps.groups.private-posts', 'private posts'),
    chats: () => t('apps.groups.tab-chats', 'chats'),
};

export const GroupsTab = ({ current, searchQuery = '' }) => {
    const root = current && current.root;
    const loc = useLocation();
    const [rows, error, reload] = useAnswer(root ? `/api/identity/${root}/groups` : null);
    const [name, setName] = useState('');
    const [founding, setFounding] = useState(false);
    const [foundError, setFoundError] = useState(null);
    // Public or private, chosen now and for good (plans/PUBLIC_GROUPS.md, ruling 1): which button
    // founds it.
    const found = async (isPublic) => {
        if (!name.trim()) return;
        setFounding(true);
        setFoundError(null);
        try {
            const made = await post(`/api/identity/${root}/groups`, {
                name: name.trim(),
                public: isPublic,
            });
            setName('');
            reload();
            loc.route(groupHref(made.group));
        } catch (err) {
            setFoundError(err.message);
        } finally {
            setFounding(false);
        }
    };
    // No thanks to an invite: it leaves the list and the bell, on every computer of yours.
    const decline = async (group) => {
        try {
            await post(`/api/identity/${root}/groups/${group}/decline`);
        } catch {
            // The list stays as it was; the next try says the same.
        }
        reload();
    };
    if (!root) return null;
    // The header's words filter the groups by name, as they filter the people (2026-10-18).
    const words = searchQuery.trim().toLowerCase();
    const all = groupsInOrder(rows || []);
    const list = words ? all.filter((g) => (g.name || '').toLowerCase().includes(words)) : all;
    const mine = list.filter((g) => !isInvite(g));
    const invites = list.filter(isInvite);
    return html`<div class="groups">
        ${
            /* Founding folds into a box of its own, as a group's members do (Curtis, 2026-10-18),
            the name above a button for each kind in place of a checkbox, each saying what its kind
            means. */ ''
        }
        <details class="contact-ledger group-members-box groups-found-box">
            <summary class="ledger-head">
                <span class="group-members-title">${t('apps.groups.new-group', 'new group')}</span>
            </summary>
            <form class="groups-found" onSubmit=${(e) => e.preventDefault()}>
                <input
                    class="groups-found-name jag-field"
                    value=${name}
                    maxlength="100"
                    placeholder=${t('apps.groups.a-new-groups-name', "a new group's name")}
                    onInput=${(e) => setName(e.currentTarget.value)}
                />
                <span class="groups-found-kinds">
                    <button
                        type="button"
                        class="groups-found-go jag-line"
                        disabled=${founding || !name.trim()}
                        title=${t('publicgroup.a-public-group', "a public group: anybody can see who's in it")}
                        onClick=${() => found(true)}
                    >
                        <${Icons.groupPublic} /> ${t('apps.groups.found-a-public-group', 'found a new public group')}
                    </button>
                    <button
                        type="button"
                        class="groups-found-go jag-line"
                        disabled=${founding || !name.trim()}
                        title=${t('publicgroup.a-private-group', "a private group: only its members can see who's in it")}
                        onClick=${() => found(false)}
                    >
                        <${Icons.groupPrivate} /> ${t('apps.groups.found-a-private-group', 'found a new private group')}
                    </button>
                </span>
            </form>
            ${foundError && html`<p class="groups-error">${foundError}</p>`}
        </details>

        ${error && html`<p class="groups-error">${error.message}</p>`}
        ${
            /* Three shelves (Curtis, 2026-11-29: "groups you're in should display in a separate list,
            above groups you're merely aware of"): your groups, then the invites waiting on you, then
            the public groups you've come across. */ ''
        }
        <section class="groups-shelf">
            <div class="people-shelf-head">
                <span class="people-shelf-title">${t('audience.your-groups', 'your groups')}</span>
            </div>
            ${
                rows &&
                mine.length === 0 &&
                html`<p class="people-empty">
                    ${words ? t('apps.groups.no-group-matches', 'no group of yours is called that.') : t('apps.groups.no-groups-yet', "there are no groups yet, so found one or wait for someone's invite.")}
                </p>`
            }
            <div class="groups-list">${mine.map((g) => html`<${GroupRow} key=${g.group} g=${g} />`)}</div>
        </section>
        ${
            invites.length > 0 &&
            html`<section class="groups-shelf">
                <div class="people-shelf-head">
                    <span class="people-shelf-title">${t('apps.groups.invitations', 'invitations')}</span>
                </div>
                <div class="groups-list">
                    ${invites.map(
                        (g) => html`<div class="group-row-wrap" key=${g.group}>
                            <${GroupRow} g=${g} />
                            ${
                                /* An invite can be turned down from the list, unopened (Curtis,
                                2026-10-19). */ ''
                            }
                            <button
                                class="group-decline jag-line"
                                title=${t('apps.groups.no-thanks-title', 'no thanks, clear this invite')}
                                onClick=${() => decline(g.group)}
                            >
                                ${t('apps.groups.no-thanks', 'no thanks')}
                            </button>
                        </div>`,
                    )}
                </div>
            </section>`
        }
        <${HeardOf} root=${root} words=${words} />
    </div>`;
};

/// One of your groups, or an invite to one, as the Groups tab lists it.
const GroupRow = ({ g }) => html`<a
    class=${isInvite(g) ? 'group-row group-row-invite jag-line-2' : 'group-row jag-line-2'}
    href=${groupHref(g.group)}
>
    <span class="group-row-name">
        <${GroupMark} group=${g.group} picture=${g.picture && `${g.picture}/thumb`} />
        ${g.name}
    </span>
    <span class="group-row-standing">${(STANDING_WORDS[g.standing] || (() => g.standing))()}</span>
</a>`;

/// The public groups you've come across (Curtis, 2026-11-29: "in the groups window, show a list of
/// any public groups I've ever heard about"): every public group one of whose posts reached your
/// feed, ever, that you aren't in - newest first, the ones you follow saying so. Each can be hidden
/// from the list, and the hidden ones brought back. Nobody hears about either.
const HeardOf = ({ root, words }) => {
    const [showHidden, setShowHidden] = useState(false);
    const [answer, , reload] = useAnswer(
        `/api/identity/${root}/groups-heard${showHidden ? '?hidden=true' : ''}`,
    );
    const toggle = async (group, hide) => {
        try {
            await api(`/api/identity/${root}/groups-heard/${group}`, {
                method: hide ? 'PUT' : 'DELETE',
            });
        } catch {
            // The list stays as it was; the next try says the same.
        }
        reload();
    };
    if (!answer) return null;
    const all = answer.groups || [];
    const list = words ? all.filter((g) => (g.name || '').toLowerCase().includes(words)) : all;
    if (all.length === 0 && !answer.hidden && !showHidden) return null;
    return html`<section class="groups-heard">
        <div class="people-shelf-head">
            <span class="people-shelf-title">
                ${
                    showHidden
                        ? t('apps.groups.heard-hidden-title', 'public groups you hid')
                        : t('apps.groups.heard-title', "public groups you've come across")
                }
            </span>
            ${
                (answer.hidden > 0 || showHidden) &&
                html`<button class="group-act jag-line" onClick=${() => setShowHidden(!showHidden)}>
                    ${
                        showHidden
                            ? t('player.shrink', 'back to the list')
                            : t('apps.groups.heard-show-hidden', 'hidden ({count})', {
                                  count: answer.hidden,
                              })
                    }
                </button>`
            }
        </div>
        ${
            list.length === 0 &&
            html`<p class="people-empty">
                ${
                    showHidden
                        ? t('apps.groups.heard-none-hidden', 'nothing hidden.')
                        : t('apps.groups.heard-none-match', 'none of them is called that.')
                }
            </p>`
        }
        <div class="groups-list">
            ${list.map(
                (g) => html`<div class="group-row-wrap" key=${g.group}>
                    <a
                        class=${g.openable === false ? 'group-row group-row-closed jag-line-2' : 'group-row jag-line-2'}
                        href=${g.openable === false ? null : groupHref(g.group)}
                        aria-disabled=${g.openable === false ? 'true' : null}
                        title=${
                            g.openable === false
                                ? t(
                                      'apps.groups.heard-not-here',
                                      "its page can't be opened from here yet",
                                  )
                                : g.description || ''
                        }
                    >
                        <span class="group-row-name">
                            <${GroupMark} group=${g.group} picture=${g.picture && `${g.picture}/thumb`} />
                            ${g.name}
                        </span>
                        <span class="group-row-standing">
                            ${
                                g.following
                                    ? t('apps.groups.heard-following', 'following')
                                    : g.members != null &&
                                      t('apps.groups.heard-members', '{count} in it', {
                                          count: g.members,
                                      })
                            }
                        </span>
                    </a>
                    <button
                        class="group-decline jag-line"
                        title=${
                            showHidden
                                ? t('apps.groups.heard-unhide-title', 'put it back on the list')
                                : t(
                                      'apps.groups.heard-hide-title',
                                      'hide it from this list without telling anybody',
                                  )
                        }
                        onClick=${() => toggle(g.group, !showHidden)}
                    >
                        ${showHidden ? t('apps.groups.heard-unhide', 'show') : t('apps.groups.heard-hide', 'hide')}
                    </button>
                </div>`,
            )}
        </div>
    </section>`;
};

// ---------------------------------------------------------------------------------------------
// A group's page

/// A group's page. It reads the roster; an invite the bell holds but nothing has opened yet
/// answers "no such group here", and is opened - fetched from the node that delivered it - so
/// the invitee sees whom they'd be joining. Each visit also syncs, in the background.
export const GroupPage = ({ group, current, searchQuery = '', onSearch }) => {
    const root = current && current.root;
    const loc = useLocation();
    const base = root && group ? `/api/identity/${root}/groups/${group}` : null;
    const [roster, setRoster] = useState(null);
    const [missing, setMissing] = useState(false);
    // An owner editing the group's face, in place under it.
    const [editing, setEditing] = useState(false);
    const [error, setError] = useState(null);
    const [turn, setTurn] = useState(0);
    const refresh = useCallback(() => setTurn((n) => n + 1), []);
    const [synced, setSynced] = useState(0);
    // The group's posts, the feed narrowed to it: listed beneath, and read by the faces above for
    // who posted last. Re-read when the visit's sync lands, which may bring posts with it.
    const [posts, postsError, reloadPosts] = useAnswer(
        root && group ? `/api/identity/${root}/feed?group=${group}` : null,
    );
    // The feed's filter strip over them (Curtis, 2026-10-16), the group's own picks kept for the
    // tab and in the address as a person's page keeps its own: picked, the list is the feed's
    // narrowed answer, and the faces above still read the whole group's.
    const [picks, setPicks] = usePicks(group ? `group:${group}` : null, false, { inUrl: true });
    const pickQuery = narrowParams('', picks);
    const [found, foundError, reloadFound] = useAnswer(
        root && group && pickQuery
            ? `/api/identity/${root}/feed?group=${group}&${pickQuery}`
            : null,
    );
    useEffect(() => {
        if (synced) {
            reloadPosts();
            reloadFound();
        }
    }, [synced, reloadPosts, reloadFound]);
    const items = (posts && posts.items) || [];
    const labels = useLabels(
        root && group
            ? `/api/identity/${root}/feed/labels?group=${group}${pickQuery ? `&${pickQuery}` : ''}`
            : null,
        items.length,
    );
    useEffect(() => {
        if (!base) return undefined;
        let live = true;
        setMissing(false);
        setError(null);
        api(base)
            .catch((e) => {
                if (e.status !== 404) throw e;
                return post(`${base}/open`);
            })
            .then((r) => live && setRoster(r))
            .catch((e) => {
                if (!live) return;
                // An invite whose group can't be fetched just now is not a group that isn't there
                // (Curtis, 2026-11-29: an invite to a private group showed "there's no public group
                // here by that name"): it says so, and may be tried again.
                if (e.status === 404 && e.key !== 'roster.the-group-cant-be-reached')
                    setMissing(true);
                else setError(e.message);
            });
        return () => {
            live = false;
        };
    }, [base, turn]);
    // Bring the group up to date once a visit: pushes this persona's lane, pulls everyone's.
    useEffect(() => {
        if (!base) return undefined;
        let live = true;
        post(`${base}/sync`)
            .then((r) => {
                if (!live) return;
                if (r && r.members) setRoster(r);
                setSynced((n) => n + 1);
            })
            .catch(() => {});
        return () => {
            live = false;
        };
    }, [base]);
    const act = async (path, body) => {
        setError(null);
        try {
            const r = await post(`${base}/${path}`, body);
            if (r && r.members) setRoster(r);
            else refresh();
            return r;
        } catch (e) {
            setError(e.message);
            return null;
        }
    };

    if (!root) return null;
    // Not in it: a public group's open page, which says "no such group" of a private one.
    if (missing)
        return html`<${PublicGroupPage} group=${group} current=${current} searchQuery=${searchQuery} />`;
    if (!roster) {
        return html`<div class="group-page">
            ${
                error
                    ? html`<p class="groups-error">${error}</p>
                          <button class="group-act jag-line" onClick=${refresh}>
                              ${t('apps.chat.try-again', 'try again')}
                          </button>`
                    : html`<p class="people-empty">${t('apps.groups.fetching', 'fetching the group…')}</p>`
            }
        </div>`;
    }
    const you = roster.you || {};
    const tabs = [roster.public && 'public', you.member && 'private', you.member && 'chats'].filter(
        Boolean,
    );
    const asked = loc.query && loc.query.tab;
    const tab = tabs.includes(asked) ? asked : tabs[0];
    // Words in the header search the whole group at once, and the tabs give way to what they
    // found (Curtis, 2026-10-18): its public posts, its private posts, its chats.
    const searching = searchQuery.trim().length > 0;
    const shown = searching ? null : tab;
    const left = async () => {
        if (await act('leave')) loc.route(groupsHref());
    };
    return html`<div class="group-page">
        <header class="group-head">
            <${GroupHero} group=${group} roster=${roster} onEdit=${you.owner ? () => setEditing(!editing) : null} />
            ${
                editing &&
                html`<${GroupFaceEditor}
                    root=${root}
                    group=${group}
                    roster=${roster}
                    onRoster=${setRoster}
                    onDone=${() => setEditing(false)}
                />`
            }
        </header>
        ${error && html`<p class="groups-error">${error}</p>`}
        ${
            !you.member &&
            html`<div class="group-invite jag-line-2">
                <p>${t('apps.groups.youre-invited', "you're invited. Joining shows everyone in it who you are, and lets you read and post here.")}</p>
                ${
                    roster.public &&
                    html`<p>${t('apps.groups.joining-a-public-group', "It's a public group: your membership will be public, and its members' public posts as the group will reach the people who follow you, through you.")}</p>`
                }
                <div class="group-invite-acts">
                    <button class="group-join jag-line" onClick=${() => act('join')}>
                        <${Icons.plus} /> ${t('apps.groups.join', 'join')}
                    </button>
                    <button
                        class="group-decline jag-line"
                        title=${t('apps.groups.no-thanks-title', 'no thanks, clear this invite')}
                        onClick=${async () => {
                            if (await act('decline')) loc.route(groupsHref());
                        }}
                    >
                        ${t('apps.groups.no-thanks', 'no thanks')}
                    </button>
                </div>
            </div>`
        }
        <${Members}
            roster=${roster}
            current=${current}
            act=${act}
            posts=${items}
            onLeave=${you.member ? left : null}
        />
        ${
            /* Its description in a box below the roster, as a person's bio sits below their panel on
            their page (Curtis, 2026-10-17). */ ''
        }
        ${roster.description && html`<p class="person-card-bio">${roster.description}</p>`}
        ${
            /* Three tabs under the group (Curtis, 2026-10-17): its public posts, its private posts and
            its chats - so a long run of public posts never buries the members' own. Private posts and
            chats only for those who can see them; each tab its own address. */ ''
        }
        ${
            searching &&
            html`<${GroupSearch}
                root=${root}
                group=${group}
                roster=${roster}
                current=${current}
                searchQuery=${searchQuery}
                onSearch=${onSearch}
                picks=${picks}
                facets=${html`<${LabelFacets} labels=${labels} picks=${picks} onPicks=${setPicks} self=${root} />`}
            />`
        }
        ${
            !searching &&
            tabs.length > 1 &&
            html`<nav class="group-tabs">
                ${tabs.map(
                    (name) => html`<button
                        key=${name}
                        class=${name === tab ? 'tab jag-line-top active' : 'tab jag-line-top'}
                        onClick=${() => loc.route(`${loc.path}?tab=${name}`, true)}
                    >${TAB_WORDS[name]()}</button>`,
                )}
            </nav>`
        }
        ${shown === 'chats' && html`<${GroupChats} group=${group} roster=${roster} act=${act} />`}
        ${shown === 'public' && html`<${GroupFeed} group=${group} name=${roster.name} current=${current} member=${!!you.member} owner=${!!you.owner} />`}
        ${
            shown === 'private' &&
            html`<${GroupPosts}
                answer=${pickQuery ? found : posts}
                error=${pickQuery ? foundError : postsError}
                narrowed=${!!pickQuery}
                current=${current}
                group=${group}
                facets=${html`<${LabelFacets} labels=${labels} picks=${picks} onPicks=${setPicks} self=${root} />`}
            />`
        }
    </div>`;
};

/// The top of a group's page (Curtis, 2026-10-16), shaped like a person's: the banner across it -
/// or the group's pattern, tiled - with the picture and the name resting on its bottom edge. An
/// owner's "edit" sits in its corner.
const GroupHero = ({ group, roster, onEdit }) => html`<div
    class="person-card-hero group-hero"
    style=${roster.banner ? `background-image: url(${roster.banner})` : bannerStyle(group, '')}
>
    <div class="person-card-top">
        <${GroupHeroMark} group=${group} picture=${roster.picture} isPublic=${!!roster.public} />
        ${
            onEdit &&
            html`<span class="person-card-corner">
                <button class="group-edit-face jag-line" onClick=${onEdit}>
                    <${Icons.rename} /> ${t('apps.groups.edit-the-group', 'edit')}
                </button>
            </span>`
        }
    </div>
    <h2 class="person-card-name group-name">${roster.name}</h2>
</div>`;

/// An owner's editor for the group's face (Curtis, 2026-10-16: a picture, a banner and a bio, as a
/// person has; owners only): the picture and banner chosen as your own are - from your drawings
/// and media - and the name and description saved with a button, since each save is an entry on
/// your lane for the group.
const GroupFaceEditor = ({ root, group, roster, onRoster, onDone }) => {
    const base = `/api/identity/${root}/groups/${group}`;
    const [name, setName] = useState(roster.name);
    const [about, setAbout] = useState(roster.description || '');
    // Who may come in (plans/GROUPS.md, section 13, item 3): a public group only.
    const [joinMode, setJoinMode] = useState(
        roster.join_mode === 'trusted' ? 'trusted' : 'invite-only',
    );
    const [choosing, setChoosing] = useState(null); // 'picture' | 'banner' | null
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    const run = async (work) => {
        setBusy(true);
        setError(null);
        try {
            const r = await work();
            if (r && r.members) {
                forgetGroupFace(group);
                onRoster(r);
            }
            return r;
        } catch (e) {
            setError(e.message);
            return null;
        } finally {
            setBusy(false);
        }
    };
    const pick = (which) => async (picked) => {
        setChoosing(null);
        await run(async () => {
            const form = new FormData();
            form.append('image', await avatarBytes(root, picked), `${which}.png`);
            return api(`${base}/face/${which}`, { method: 'POST', body: form });
        });
    };
    const clear = (which) => run(() => api(`${base}/face/${which}`, { method: 'DELETE' }));
    const changed = {
        ...(name.trim() !== roster.name ? { name } : {}),
        ...(about.trim() !== (roster.description || '') ? { description: about } : {}),
        ...(roster.public &&
        joinMode !== (roster.join_mode === 'trusted' ? 'trusted' : 'invite-only')
            ? { join_mode: joinMode }
            : {}),
    };
    const save = async () => {
        const r = await run(() => post(`${base}/settings`, changed));
        if (r) onDone();
    };
    const which = (key, has, words) => html`<div class="group-face-row">
        <span class="group-face-label">${words.label}</span>
        <button class="group-act jag-line" disabled=${busy} onClick=${() => setChoosing(key)}>
            ${has ? words.change : words.add}
        </button>
        ${
            has &&
            html`<button class="group-act jag-line" disabled=${busy} onClick=${() => clear(key)}>
                <${Icons.trash} /> ${words.remove}
            </button>`
        }
    </div>`;
    return html`<div class="group-face-editor jag-line-2">
        ${which('picture', !!roster.picture, {
            label: t('apps.groups.the-picture', 'picture'),
            change: t('apps.groups.change-the-picture', 'change the picture'),
            add: t('persona.add-a-picture', 'add a picture'),
            remove: t('apps.groups.remove-the-banner', 'back to its pattern'),
        })}
        ${which('banner', !!roster.banner, {
            label: t('apps.groups.the-banner', 'banner'),
            change: t('apps.groups.change-the-banner', 'change the banner'),
            add: t('persona.add-a-banner', 'add a banner'),
            remove: t('apps.groups.remove-the-banner', 'back to its pattern'),
        })}
        <label class="profile-field">
            <span class="profile-field-label">${t('apps.groups.the-name', 'name')}</span>
            <input class="name-input jag-field" value=${name} onInput=${(e) => setName(e.currentTarget.value)} />
        </label>
        <label class="profile-field">
            <span class="profile-field-label">${t('apps.groups.about-the-group', 'about the group')}</span>
            <textarea
                class="profile-bio jag-field"
                rows="4"
                value=${about}
                placeholder=${t('apps.groups.what-the-group-is-for', "what the group is for, and who it's for")}
                onInput=${(e) => setAbout(e.currentTarget.value)}
            ></textarea>
        </label>
        ${
            roster.public &&
            html`<fieldset class="group-ban-choice group-join-mode">
                <legend>${t('apps.groups.who-can-join', 'who can join')}</legend>
                <label>
                    <input
                        type="radio"
                        checked=${joinMode === 'invite-only'}
                        onChange=${() => setJoinMode('invite-only')}
                    />
                    ${t('apps.groups.people-an-owner-invites', 'people an owner invites')}
                </label>
                <label>
                    <input type="radio" checked=${joinMode === 'trusted'} onChange=${() => setJoinMode('trusted')} />
                    ${t('apps.groups.anyone-a-member-trusts', 'anyone a member trusts')}
                </label>
            </fieldset>`
        }
        ${error && html`<p class="groups-error">${error}</p>`}
        <div class="group-face-acts">
            <button class="profile-save group-face-cancel" disabled=${busy} onClick=${onDone}>
                ${t('apps.groups.cancel-editing', 'cancel')}
            </button>
            <button
                class="profile-save"
                disabled=${busy || !name.trim() || Object.keys(changed).length === 0}
                onClick=${save}
            >
                ${busy ? t('apps.groups.saving', 'saving…') : t('apps.groups.save', 'save')}
            </button>
        </div>
        ${
            choosing &&
            html`<${ImagePickModal}
                root=${root}
                drawings=${true}
                DrawingThumb=${DrawingThumb}
                heading=${
                    choosing === 'picture'
                        ? t('apps.groups.choose-the-groups-picture', "choose the group's picture")
                        : t('apps.groups.choose-the-groups-banner', "choose the group's banner")
                }
                onPick=${pick(choosing)}
                onClose=${() => setChoosing(null)}
            />`
        }
    </div>`;
};

/// How many faces the members' closed box shows: about two rows of them.
const GLANCE = 14;

/// The members (Curtis, 2026-10-16), in the disclosure a person's page keeps your relationship in
/// (person.js `ContactLedger`): its heading, and under it who's in it at a glance - a line or two
/// of faces that say who on a point, the founder, the owners, whoever posted last. Open, the whole
/// roster, each name wearing its standing, with the invited and an owner's invite there too, off
/// the group's front page. The box draws its jag behind it (`group-members-box`), so a face's
/// pop-over isn't cut off at its edge.
const Members = ({ roster, current, act, posts, onLeave }) => {
    const [open, setOpen] = useState(false);
    const glance = membersAtAGlance(roster, posts, GLANCE);
    return html`<details class="contact-ledger group-members-box" onToggle=${(e) => setOpen(e.currentTarget.open)}>
        <summary class="ledger-head group-members-head">
            <span class="group-members-title">
                ${t('apps.groups.members', 'members')}
                <span class="group-members-count">(${(roster.members || []).length})</span>
            </span>
            ${
                /* Leaving sits with the roster, at its top right, and only open (Curtis, 2026-10-16):
                in the heading, so its press mustn't fold the box. */ ''
            }
            ${
                open &&
                onLeave &&
                html`<button
                    class="group-leave jag-line"
                    onClick=${(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        onLeave();
                    }}
                >
                    <${Icons.trash} /> ${t('apps.groups.leave-the-group', 'leave the group')}
                </button>`
            }
            ${
                !open &&
                html`<span class="group-glance">
                    ${glance.map((r) => html`<${PersonChip} key=${r} root=${r} current=${current} />`)}
                </span>`
            }
        </summary>
        ${
            open &&
            html`<${Roster} roster=${roster} current=${current} act=${act} />
                ${roster.you && roster.you.owner && html`<${InviteSomeone} roster=${roster} root=${current.root} act=${act} />`}
                <${Gone} roster=${roster} current=${current} act=${act} />`
        }
    </details>`;
};

/// A member's standing beside their name (Curtis, 2026-10-16): a cowboy hat for the founder and the
/// owners, a cow for everyone else, saying which on a point.
const StandingMark = ({ founder, owner }) => {
    const words = founder
        ? t('apps.groups.founder-created-the-group', 'founder: this user created the group')
        : owner
          ? t('apps.groups.owner-can-manage-the-group', 'owner: this user can manage the group')
          : t('apps.groups.member', 'member');
    return html`<span class="group-standing" title=${words} aria-label=${words}>
        <${founder || owner ? Icons.groupOwner : Icons.groupMember} />
    </span>`;
};

/// Who brought a member in (Curtis, 2026-11-29: "find out who invited this user"), under their
/// row: the roster's own answer (proto `Admission`), so every member's node says the same. The
/// founder's row says nothing more - its hat already does.
const AdmittedBy = ({ admitted, current }) => {
    if (!admitted || !admitted.by) return null;
    const who = html`<${PersonInline} root=${admitted.by} current=${current} />`;
    const words =
        admitted.how === 'appointed'
            ? t('apps.groups.made-an-owner-by', 'made an owner by')
            : admitted.how === 'link'
              ? t('apps.groups.came-by-a-link-from', 'came in by a link from')
              : admitted.how === 'open'
                ? t('apps.groups.joined-while-open', 'joined while it was open, opened by')
                : admitted.how === 'vouched'
                  ? t('apps.groups.let-in-by-who-trusts-them', 'let in on the trust of')
                  : t('apps.groups.invited-by', 'invited by');
    return html`<span class="group-member-admitted">${words} ${who}</span>`;
};

/// The whole roster, each name wearing its standing, with an owner's verbs on each row, and the
/// invited. Seniority
/// is the node's to judge: a junior's act against a senior is refused there, and the refusal shows
/// here.
const Roster = ({ roster, current, act }) => {
    const owner = roster.you && roster.you.owner;
    const me = current && current.root;
    const [banning, setBanning] = useState(null);
    return html`<div class="people-list">
            ${membersInOrder(roster).map(
                (m) => html`<div class="group-member" key=${m.root}>
                    <div class="group-member-who">
                        <${PersonRow}
                            root=${m.root}
                            current=${current}
                            mark=${html`<${StandingMark} founder=${m.root === roster.founder} owner=${m.owner} />`}
                        />
                        <${AdmittedBy} admitted=${m.admitted} current=${current} />
                    </div>
                    ${
                        owner &&
                        m.root !== me &&
                        html`<span class="group-member-acts">
                            ${
                                m.owner
                                    ? html`<button class="group-act jag-line" onClick=${() => act('demote', { target: m.root })}>
                                          ${t('apps.groups.demote', 'demote')}
                                      </button>`
                                    : html`<button class="group-act jag-line" onClick=${() => act('appoint', { target: m.root })}>
                                          ${t('apps.groups.make-owner', 'make owner')}
                                      </button>`
                            }
                            <button
                                class="group-act jag-line"
                                title=${t('apps.groups.remove-title', 'Take them out of the group. What they posted stays, and an owner can invite them back at any time')}
                                onClick=${() => act('remove', { target: m.root })}
                            >
                                ${t('apps.groups.remove', 'remove')}
                            </button>
                            <button
                                class="group-act jag-line"
                                aria-haspopup="dialog"
                                title=${t('apps.groups.ban-title', 'Take them out of the group and keep them out until an owner lifts the ban. You choose whether what they posted stays, and whether to ban everyone who came in through them')}
                                onClick=${() => setBanning(m.root)}
                            >
                                ${t('apps.groups.ban', 'ban')}
                            </button>
                        </span>`
                    }
                </div>`,
            )}
        </div>
        ${
            banning &&
            html`<${BanForm}
                roster=${roster}
                current=${current}
                target=${banning}
                act=${act}
                onDone=${() => setBanning(null)}
            />`
        }
        ${
            (roster.invited || []).length > 0 &&
            html`<div class="people-shelf-head">
                    <span class="people-shelf-title">${t('apps.groups.invited', 'invited')}</span>
                </div>
                <div class="people-list">
                    ${roster.invited.map((r) => html`<${PersonRow} key=${r} root=${r} current=${current} />`)}
                </div>`
        }`;
};

/// An owner's ban, in the house modal (plans/GROUPS.md, section 13, _Banning a branch_;
/// Curtis, 2026-12-05; a modal rather than under the member's row, 2026-12-07). Keep what they posted, or hide it; and ban everyone who came into the
/// group through them too, as the node sees them, sparing whoever the owner unticks.
const BanForm = ({ roster, current, target, act, onDone }) => {
    const [hide, setHide] = useState(false);
    const [branch, setBranch] = useState(false);
    const [reach, setReach] = useState(null);
    const [spare, setSpare] = useState([]);
    useEffect(() => {
        let live = true;
        api(`/api/identity/${current.root}/groups/${roster.group}/branch/${target}`)
            .then((r) => live && setReach((r && r.branch) || []))
            .catch(() => live && setReach([]));
        return () => {
            live = false;
        };
    }, [current.root, roster.group, target]);
    const others = reach || [];
    const toggle = (r) => setSpare((s) => (s.includes(r) ? s.filter((x) => x !== r) : [...s, r]));
    const ban = async () => {
        const whole = branch && others.length > 0;
        const done = await act('remove', {
            target,
            ban: true,
            hide,
            branch: whole,
            spare: whole ? spare : [],
        });
        if (done) onDone();
    };
    return html`<${Modal} title=${t('apps.groups.ban-this-member', 'Ban this member')} onClose=${onDone}>
        <div class="modal-ask group-ban">
        <${PersonInline} root=${target} current=${current} />
        <fieldset class="group-ban-choice">
            <legend>${t('apps.groups.their-posts-here', 'their posts in this group')}</legend>
            <label>
                <input type="radio" checked=${!hide} onChange=${() => setHide(false)} />
                ${t('apps.groups.keep-them', 'keep them')}
            </label>
            <label>
                <input type="radio" checked=${hide} onChange=${() => setHide(true)} />
                ${t('apps.groups.hide-them', 'hide them')}
            </label>
        </fieldset>
        ${hide && html`<p class="group-ban-note">${t('apps.groups.hidden-stays-hidden', "Lifting the ban later won't show them again.")}</p>`}
        ${
            reach === null
                ? null
                : others.length === 0
                  ? html`<p class="group-ban-note">${t('apps.groups.nobody-came-through-them', 'Nobody came into the group through them.')}</p>`
                  : html`<label>
                            <input type="checkbox" checked=${branch} onChange=${(e) => setBranch(e.currentTarget.checked)} />
                            ${t('apps.groups.ban-everyone-they-brought', 'also ban everyone who came in through them ({count})', { count: others.length })}
                        </label>
                        ${
                            branch &&
                            html`<p class="group-ban-note">${t('apps.groups.untick-to-keep', 'Untick anyone you want to keep.')}</p>
                                <div class="people-list">
                                    ${others.map(
                                        (r) => html`<label class="group-ban-person" key=${r}>
                                            <input type="checkbox" checked=${!spare.includes(r)} onChange=${() => toggle(r)} />
                                            <${PersonInline} root=${r} current=${current} />
                                        </label>`,
                                    )}
                                </div>`
                        }`
        }
        <div class="modal-ask-buttons">
            <button type="button" class="copy-bucket" onClick=${onDone}>${t('apps.groups.cancel', 'cancel')}</button>
            <button type="button" class="copy-bucket modal-ask-danger" onClick=${ban}>${t('apps.groups.ban', 'ban')}</button>
        </div>
        </div>
    <//>`;
};

/// Whoever was removed or banned and isn't back (Curtis, 2026-10-16: a banned persona nobody can
/// see is lost for good), at the foot of the roster. An owner may invite someone removed back -
/// the invite readmits the removal - or lift a ban, after which they're removed, and may be
/// invited back in turn.
const Gone = ({ roster, current, act }) => {
    const banned = roster.banned || [];
    const removed = roster.removed || [];
    if (banned.length + removed.length === 0) return null;
    const owner = roster.you && roster.you.owner;
    const row = (r, isBanned) => html`<div class="group-member" key=${r}>
        <${PersonRow}
            root=${r}
            current=${current}
            aside=${isBanned ? t('apps.groups.banned', 'banned') : t('apps.groups.removed', 'removed')}
        />
        ${
            owner &&
            html`<span class="group-member-acts">
                ${
                    isBanned
                        ? html`<button class="group-act jag-line" onClick=${() => act('unban', { target: r })}>
                              ${t('apps.groups.lift-the-ban', 'lift the ban')}
                          </button>`
                        : html`<button class="group-act jag-line" onClick=${() => act('invites', { invitee: r })}>
                              ${t('apps.groups.invite-back', 'invite back')}
                          </button>`
                }
            </span>`
        }
    </div>`;
    return html`<section class="group-gone">
        <div class="people-shelf-head">
            <span class="people-shelf-title">${t('apps.groups.removed-or-banned', 'removed or banned')}</span>
        </div>
        <div class="people-list">
            ${banned.map((r) => row(r, true))}
            ${removed.map((r) => row(r, false))}
        </div>
    </section>`;
};

/// An owner's invite: anyone from their own contacts, filtered as People's shelf is.
const InviteSomeone = ({ roster, root, act }) => {
    const [filter, setFilter] = useState('');
    const [sent, setSent] = useState([]);
    const contacts = useLive(() => (root ? openMirror(root).contacts.toArray() : []), [root]);
    const rows = filterContacts(
        inviteCandidates(contacts, roster, root)
            .filter((c) => !sent.includes(c.root))
            .map((c) => ({ ...c, words: speakable(c.root) })),
        filter,
    ).slice(0, 8);
    const invite = async (who) => {
        if (await act('invites', { invitee: who })) setSent((s) => [...s, who]);
    };
    return html`<section class="group-invite-someone">
        <div class="people-shelf-head">
            <span class="people-shelf-title">${t('apps.groups.invite-someone', 'invite someone')}</span>
        </div>
        <input
            class="group-invite-filter jag-field"
            value=${filter}
            placeholder=${t('apps.groups.find-someone-you-know', 'find someone you know')}
            onInput=${(e) => setFilter(e.currentTarget.value)}
        />
        ${sent.length > 0 && html`<p class="group-invite-sent">${t('apps.groups.invites-sent', 'invited: {count}. They hear about it in their notifications.', { count: sent.length })}</p>`}
        <div class="people-list">
            ${rows.map(
                (c) => html`<div class="group-member" key=${c.root}>
                    <${PersonRow} root=${c.root} />
                    <span class="group-member-acts">
                        <button class="group-act jag-line" onClick=${() => invite(c.root)}>${t('apps.groups.invite', 'invite')}</button>
                    </span>
                </div>`,
            )}
        </div>
    </section>`;
};

// ---------------------------------------------------------------------------------------------
// A group post just posted, held for its own page until the node's row for it answers - the
// optimistic pattern (pure/optimistic.js, Curtis 2026-10-01: "updating the local state and then
// reconciling it when the server catches up") for a page the browser's mirror doesn't hold. The
// composer holds the card (pure/groups.js `groupPostItem`) before it routes; the page draws it at
// once, keeps asking while the node says it has no such post, and lets it go when the node's own
// card arrives. In this tab's memory only: a reload asks the node, as any page does.
const HOLD_MS = 120_000;
const held = new Map(); // `${group}/${doc}` -> { item, at }

const keyOf = (group, doc) => `${group}/${doc}`;

/// Hold this card for its page.
export function holdGroupPost(item) {
    if (item && item.group) held.set(keyOf(item.group.id, item.doc_id), { item, at: Date.now() });
}

/// The card held for this post, while the hold lasts - else null.
function heldGroupPost(group, doc) {
    const h = held.get(keyOf(group, doc));
    if (!h) return null;
    if (Date.now() - h.at > HOLD_MS) {
        held.delete(keyOf(group, doc));
        return null;
    }
    return h.item;
}

/// The node answered for it: the hold is done.
function releaseGroupPost(group, doc) {
    held.delete(keyOf(group, doc));
}

/// The group's posts, newest first: the feed's own cards, from the feed narrowed to this group
/// (Curtis, 2026-10-16: a persona's page is the bellwether - the same post objects as the feed,
/// under a filter of its own, each one clicking through to a page of its own). Nobody writes here
/// (Curtis, 2026-10-15): a post to the group is written in the feed or in Writer, with the group
/// as where it goes - its "new post" opens the feed so. The page fetches them, since its faces read them too.
/// The group's rooms, at a glance (plans/GROUP_ROOMS.md): its #general, and the way to start
/// another - the chats column holds the rest, in the group's own section. A group founded before
/// every group had a #general offers its owners one.
const GroupChats = ({ group, roster, act }) => {
    const general = roster.room;
    const owner = roster.you && roster.you.owner;
    return html`<section class="group-posts">
        <${GroupTabHead}
            title=${t('apps.groups.chats', 'chats')}
            action=${html`<a class="group-new-post jag-line" href=${groupChatHref(group)}>
                <${Icons.plus} /> ${t('apps.groups.new-chat', 'new chat')}
            </a>`}
        />
        ${
            general
                ? html`<a class="group-general" href=${roomHref(general.author, general.doc_id)}>
                      <${Icons.chat} /> ${t('apps.groups.general', '#general')}
                  </a>`
                : owner &&
                  html`<button class="group-general jag-line" onClick=${() => act('general', {})}>
                      <${Icons.chat} /> ${t('apps.groups.open-general', 'open its #general')}
                  </button>`
        }
    </section>`;
};

/// What the header's words find in a group, everywhere it keeps things at once: its public posts
/// (a public group's), its private posts and its chats' lines (a member's) - each under its own
/// heading, in the tabs' order, and the private posts under the private tab's picks.
const GroupSearch = ({ root, group, roster, current, searchQuery, onSearch, picks, facets }) => {
    const loc = useLocation();
    const you = roster.you || {};
    const found = useSearch(
        you.member ? `/api/identity/${root}/feed?group=${group}` : null,
        searchQuery,
        picks,
    );
    // A chat line wants two letters, as the chat app's search does.
    const needle = searchQuery.trim();
    const hits = useRoomSearch(you.member ? root : null, needle, group);
    // Its rooms by name, out of the persona's own rooms listing - which holds a room before
    // anyone has said a word in it, where the lines' search can't see it.
    const [rooms, setRooms] = useState([]);
    useEffect(() => {
        if (!you.member) return undefined;
        let live = true;
        api(`/api/identity/${root}/rooms`)
            .then((page) => live && setRooms((page.items || []).filter((r) => r.group === group)))
            .catch(() => {});
        return () => {
            live = false;
        };
    }, [root, group, you.member]);
    const named = roomsNamed(rooms, needle);
    const open = (href) => {
        if (onSearch) onSearch('');
        loc.route(href);
    };
    // Rooms are the chats' to show here, so the private posts leave theirs out.
    const posts = found.results && found.results.filter((p) => p.format !== 'room');
    return html`<div class="group-search">
        ${
            roster.public &&
            html`<${GroupFeed}
                group=${group}
                name=${roster.name}
                current=${current}
                searchQuery=${searchQuery}
                member=${!!you.member}
                owner=${!!you.owner}
            />`
        }
        ${
            you.member &&
            html`<${GroupPosts}
                items=${posts}
                search=${found}
                query=${searchQuery}
                current=${current}
                group=${group}
                facets=${facets}
            />`
        }
        ${
            you.member &&
            html`<section class="group-posts">
                <${GroupTabHead} title=${t('apps.groups.chats', 'chats')} />
                ${
                    needle.length < 2
                        ? html`<p class="people-empty">${t('apps.groups.chats-want-two-letters', 'a chat search wants two letters or more.')}</p>`
                        : html`<${SearchResults}
                              current=${current}
                              needle=${needle}
                              hits=${hits}
                              rooms=${named}
                              onRoom=${(r) => open(roomHref(r.author, r.doc_id))}
                              empty=${t('apps.groups.nothing-said-in-its-chats', 'nothing said in its chats says that.')}
                              onOpen=${(h) => open(roomHref(h.author, h.doc_id, h.hash))}
                          />`
                }
            </section>`
        }
    </div>`;
};

/// A group's private posts: the private tab's listing (`answer`, narrowed by its picks or not), or
/// - with `search`, the group's search - what the header's words found (`items`).
const GroupPosts = ({
    answer,
    error,
    narrowed,
    current,
    group,
    facets,
    search = null,
    query = '',
    items: found = null,
}) => {
    const searching = !!(search && search.active);
    const items = (searching ? found : answer && answer.items) || [];
    const { pinned, rest } = searching ? { pinned: [], rest: items } : pinnedFirst(items);
    // Your own posts here edit from their cards, as in the feed.
    const editingFor = useOwnPostEditing(current);
    const card = (item, words = null) => html`<${PostEntry}
        key=${item.doc_id}
        item=${item}
        current=${current}
        found=${words}
        editing=${item.mine ? editingFor(item.doc_id, item) : null}
    />`;
    return html`<section class="group-posts">
        ${
            /* A heading with the members' weight, and beside it the way to write here (Curtis,
            2026-10-16): the feed, opened on this group with its composer's "only show to" on it. */ ''
        }
        <${GroupTabHead}
            title=${t('apps.groups.private-posts', 'private posts')}
            action=${html`<a class="group-new-post jag-line" href=${groupComposeHref(group)}>
                <${Icons.plus} /> ${t('apps.groups.new-post', 'new post')}
            </a>`}
        />
        ${facets}
        ${/* Pinned to the top (slice 4d): owners' pins, then members'. */ ''}
        ${
            pinned.length > 0 &&
            html`<div class="group-pinned">
                <div class="people-shelf-head">
                    <span class="people-shelf-title"><${Icons.pin} /> ${t('apps.groups.pinned', 'pinned')}</span>
                </div>
                ${pinned.map((item) => card(item))}
            </div>`
        }
        <${PostList}
            items=${rest}
            card=${card}
            search=${search}
            query=${query}
            nothingFound=${t('apps.groups.no-private-post-says-that', 'no private post here says that.')}
            empty=${
                answer &&
                pinned.length === 0 &&
                html`<p class="people-empty">
                    ${narrowed ? t('facets.none-match', 'nothing matches') : t('apps.groups.nothing-posted-yet', 'nothing posted here yet.')}
                </p>`
            }
            error=${error && error.message}
        />
    </section>`;
};

/// A group post's own page, inside its group: the feed's card, alone. There to the group's members
/// only, and not to one it's hidden from - the node answers no such post to anyone else.
export const GroupPostPage = ({ group, doc, page, current }) => {
    const root = current && current.root;
    useShowsAPost(); // the header's search has nothing to narrow here (postshowing.js)
    const [answer, error, reload] = useAnswer(
        root && group && doc ? `/api/identity/${root}/groups/${group}/posts/${doc}` : null,
    );
    // Just posted from this tab: its card, drawn at once (the hold above). While the hold lasts, the
    // node saying "no such post" means "not yet", and it is asked again; its own card ends the hold.
    const held = heldGroupPost(group, doc);
    const [tries, setTries] = useState(0);
    const notYet = !!held && !!error && error.status === 404 && tries < HELD_TRIES;
    useEffect(() => {
        if (!notYet) return undefined;
        const again = setTimeout(() => {
            setTries((n) => n + 1);
            reload();
        }, 1000);
        return () => clearTimeout(again);
    }, [notYet, tries, reload]);
    useEffect(() => {
        if (answer && answer.item) releaseGroupPost(group, doc);
    }, [answer, group, doc]);
    if (!root) return null;
    const item = (answer && answer.item) || held;
    // Chosen out here: inside the template, a quoted format reads to the strings cop as copy.
    const isBook = !!item && item.format === 'book';
    return html`<div class="group-page">
        ${
            error &&
            !item &&
            (error.status === 404
                ? html`<p class="people-empty">
                      ${t('apps.groups.post-not-here', "this post isn't here. It may have been taken down or hidden, or you may not be in its group.")}
                  </p>`
                : html`<p class="groups-error">${error.message}</p>`)
        }
        ${!item && !error && html`<p class="people-empty">${t('apps.groups.fetching-the-post', 'fetching the post…')}</p>`}
        ${item && html`<${ParentContexts} post=${item} group=${group} />`}
        ${
            /* A book in the group opens as its reader (plans/GROUPS.md, books in groups), as a
            public book's page does: the tree beside the page, through the group's door. */ ''
        }
        ${
            isBook &&
            html`<${BookReader} root=${item.author} book=${item.doc_id} page=${page || null} title=${item.title} group=${group} />`
        }
        ${
            item &&
            !isBook &&
            html`<${PostEntry}
                key=${item.doc_id}
                item=${item}
                current=${current}
                editing=${null}
                quote=${false}
                standalone=${true}
            />`
        }
        ${answer && answer.item && html`<${GroupThread} group=${group} item=${answer.item} current=${current} />`}
    </div>`;
};

/// How many times a held post's page asks again, a second apart, before "no such post" stands.
const HELD_TRIES = 10;
