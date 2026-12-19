// Notifications: one bell, both roads (PROJECT_PLAN, Arrival and Attention). Derived rows
// are facts folded from chains this node already syncs because you follow their author;
// delivered rows arrived at your door by envelope (the inbox path, gates and all) and wear
// the stranger mark. Two kinds today: someone published their relationship with you (a
// public-edge statement), and someone shared one of your posts (a rebroadcast - a murmur,
// which is why it reads quietly).
//
// The rows come from the node's notifications memo over HTTP (the memo collapses one row per
// (author, kind), so this list is your social circle, not your history). Seen-state is a
// single watermark on YOUR private chain - "mark all read" is one write that reaches your
// other computers by sync, per "seen is a user fact that travels".
import { h } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import htm from 'htm';
import { formatHorseBucks } from '../pure/horsebucks.js';
import { contractName } from '../contracts.js';

import { api, apiTextTitled, whileVisible } from '../net.js';
import { t, tNodes } from '../i18n.js';
import { Icons } from '../icons.js';
import { PersonChip, SignalCell, trustStops, interestStops } from '../person.js';
import { MiniPost } from '../postentry.js';
import { PushToggle } from '../push.js';
import { agoUnit, agoWords } from '../pure/ago.js';
import { speakable } from '../speakable.js';
import { groupHref, groupPostHref, quarantineHref, reportHref, roomHref } from '../links.js';

const html = htm.bind(h);

/// The row's words, from what the statement actually publishes. The vouch reading is reserved
/// for the max band because that stop IS the vouch (The Vouch Dissolved into the Ledger).
/// Who the row is about, said out loud.
///
/// Both kinds get a visible name; only the provenance differs, and the quote marks carry it. A
/// followed persona's name came off their own chain when we synced them, so it stands unadorned
/// in the subject position. A stranger's came out of the envelope they sent, so it is quoted -
/// their words about themselves, next to an identicon that is not theirs to choose.
///
/// When neither exists, the speakable form of their key: derived, unforgeable, and the same
/// words the chip shows on hover, so the row and the face agree.
/// The room a mention row leads to, worn as its name: the title the door joined for an
/// open room, else the body door's (a sealed room's travels with its words), else "a room".
const RoomLink = ({ author, doc, title }) => {
    const [name, setName] = useState('');
    useEffect(() => {
        if (!author || !doc || title) return undefined;
        let live = true;
        apiTextTitled(`/id/${author}/docs/${doc}/body`)
            .then(({ title }) => live && setName(title || ''))
            .catch(() => {});
        return () => {
            live = false;
        };
    }, [author, doc, title]);
    if (!author || !doc) return html`<span>${t('attention.a-room', 'a room')}</span>`;
    return html`<a class="notif-room" href=${roomHref(author, doc)}><${Icons.room} /> ${title || name || t('attention.a-room', 'a room')}</a>`;
};

const Subject = ({ row }) => {
    if (row.stranger && row.claimed_name) {
        return html`<q
            class="notif-claimed"
            title=${t('apps.notifications.what-they-call-themselves-unverified', 'unverified name')}
            >${row.claimed_name}</q
        >`;
    }
    const known = !row.stranger && row.author_name;
    return html`<strong class="notif-subject">${known || speakable(row.author)}</strong>`;
};

/// A completed contract's message (bank.rs, 2026-10-04): the node's own news, so the whole sentence,
/// no subject - "You completed the Draw a horse contract! Have H$ 5,000!".
const contractWords = (r) => {
    let said = {};
    try {
        said = JSON.parse(r.detail || '{}');
    } catch {
        said = {};
    }
    // The contract's name in bold (2026-10-04): placed as an element, so `tNodes`.
    return tNodes(
        'apps.notifications.you-completed-the-contract',
        'You completed the {name} contract! Have {money}!',
        {
            name: html`<strong>${contractName(r.doc_id, said.name || '')}</strong>`,
            money: formatHorseBucks(said.pennies || '0'),
        },
    );
};

/// A report for the moderation queue (reports.rs, notifications.rs `KIND_REPORT`): what it is
/// about - never what it says - as a link to its place in the queue.
const reportWords = (r) => {
    const about =
        r.detail === 'post'
            ? t('apps.notifications.a-report-about-a-post', 'a report about a post')
            : r.detail === 'node'
              ? t('apps.notifications.a-report-about-a-server', 'a report about a server')
              : r.detail === 'user'
                ? t('apps.notifications.a-report-about-a-person', 'a report about a person')
                : t('apps.notifications.a-report', 'a report');
    return tNodes('apps.notifications.sent-you-report', 'sent you {report}', {
        report: html`<a class="notif-report" href=${reportHref(r.doc_id)}>${about}</a>`,
    });
};

/// A report that sealed a file on this server (notifications.rs `KIND_QUARANTINE`), as a link to
/// the file's place in the quarantine.
const quarantineWords = (r) =>
    tNodes(
        'apps.notifications.sent-report-that-quarantined',
        'sent a report that quarantined {file}',
        {
            file: html`<a class="notif-report" href=${quarantineHref(r.doc_id)}>
            ${t('apps.notifications.a-file-on-this-server', 'a file on this server')}
        </a>`,
        },
    );

const sentence = (r) => {
    if (r.kind === 'report') return reportWords(r);
    if (r.kind === 'quarantine') return quarantineWords(r);
    // The share kind first: it carries no bands, and the public-edge ladder below would
    // otherwise dress it as "publishes their trust in you" - the exact miscopy that hid
    // share notifications in plain sight (2026-08-25: the row rendered, wearing the wrong
    // words). Derived rows name the document; a delivered murmur cannot (the pool
    // collapses per sender), and the words stay honest about that difference.
    // A comment is conversation, first-class by ruling (PROJECT_PLAN's Replies slice 4): the verb,
    // and the mini-card - YOUR post, whose permalink is where the thread assembles - as
    // the object. Same sentence shape as the share, different weight by tier.
    // A label on your post (PROJECT_PLAN's Public annotations, slice 4): a murmur, the verb and the card.
    if (r.kind === 'tagged') {
        if (r.detail) {
            // The words themselves - "labelled" without the label is half the news.
            return r.doc_id
                ? t('apps.notifications.labelled-words', 'labelled "{words}"', { words: r.detail })
                : t('attention.labelled-a-post-words', 'labelled one of your posts "{words}"', {
                      words: r.detail,
                  });
        }
        return r.doc_id
            ? t('apps.notifications.labelled', 'labelled')
            : t('attention.labelled-a-post', 'labelled one of your posts');
    }
    // A user card naming you in THEIR post (2026-09-06): the verb, and the card is their
    // post - the one row whose mini-card points away from your own shelf.
    if (r.kind === 'mentioned') {
        return r.doc_id
            ? t('apps.notifications.mentioned-you-in', 'mentioned you in')
            : t('attention.mentioned-you-in-a-post', 'mentioned you in a post');
    }
    // The same two in a group (plans/GROUPS.md, section 7): the group's name says where.
    if (r.kind === 'group-mentioned') {
        return t('apps.notifications.mentioned-you-in-group', 'mentioned you in {group}', {
            group: r.group_name || t('apps.notifications.a-group', 'a group'),
        });
    }
    if (r.kind === 'group-tagged') {
        const group = r.group_name || t('apps.notifications.a-group', 'a group');
        return r.detail
            ? t('attention.labelled-group-post-words', 'labelled your post in {group} "{words}"', {
                  group,
                  words: r.detail,
              })
            : t('attention.labelled-group-post', 'labelled your post in {group}', { group });
    }
    if (r.kind === 'group-comment') {
        return t('attention.replied-to-group-post', 'replied to your post in {group}', {
            group: r.group_name || t('apps.notifications.a-group', 'a group'),
        });
    }
    // A message in a room naming you (CHAT.md, slice 6): the verb, and the room itself as
    // the object - a link into the room, worn as its name.
    if (r.kind === 'room-mention') {
        return html`${t('apps.notifications.mentioned-you-in', 'mentioned you in')} <${RoomLink} author=${r.detail} doc=${r.doc_id} title=${r.doc_title} />`;
    }
    // An invite to a group (plans/GROUPS.md, section 5): the group's name, as founded, as a
    // link to its page - where opening it fetches the group, and joining is one button.
    if (r.kind === 'group-invite') {
        return html`${t('apps.notifications.invited-you-to', 'invited you to')} <a class="notif-group" href=${groupHref(r.doc_id)}>${r.detail || t('apps.notifications.a-group', 'a group')}</a>`;
    }
    if (r.kind === 'comment') {
        return r.doc_id
            ? t('apps.notifications.replied-on', 'replied on')
            : t('attention.replied-to-one-of-your-posts', 'replied to one of your posts');
    }
    if (r.kind === 'rebroadcast') {
        // With the mini-card right there, "one of your posts" restated the card - the
        // sentence is just the verb, and the card is the object. The wordier form
        // survives only for a row that names no post to show.
        return r.doc_id
            ? t('apps.notifications.shared', 'shared')
            : t('attention.shared-something-of-yours', 'shared something of yours');
    }
    // The band ladder below is the public edge's alone: a kind this function doesn't know says
    // only that something happened, never another kind's news (2026-10-07: a contract read as
    // trust on the alert road - the same miscopy as the share's above).
    if (r.kind !== 'public-edge') return t('attention.has-news-for-you', 'has news for you');
    const follows = !!r.interest;
    const vouches = r.trust === 'max';
    if (follows && vouches) return t('attention.follows-and-vouches', 'follows and trusts you');
    if (follows && r.trust)
        return t(
            'attention.follows-and-trusts',
            'follows you publicly, and publishes their trust in you',
        );
    if (follows) return t('attention.follows-you', 'follows you, publicly');
    if (vouches)
        return t(
            'apps.notifications.vouches-for-you-publicly',
            'trusts you publicly and says you two have met',
        );
    return t('attention.trusts-you', 'publishes their trust in you');
};

const whenWords = (ms) => {
    const ago = agoUnit(ms, Date.now());
    return ago ? agoWords(ago.value, ago.unit) : t('device.just-now', 'just now');
};

export const NotificationsApp = ({ current }) => {
    const root = current && current.root;
    // { root, items, watermark } - null until first load. Whose it is rides along: after a
    // persona switch, the last persona's list (or a slow answer for them) is nobody's here, and
    // "mark all read" must not stamp its rows' times on the new persona (POLISH_AUDIT,
    // 2026-12-19).
    const [held, setPage] = useState(null);
    const page = held && held.root === root ? held : null;
    const rootNow = useRef(root);
    rootNow.current = root;

    const load = () => {
        if (!root) return;
        api(`/api/identity/${root}/notifications`)
            .then((p) => rootNow.current === root && setPage({ ...p, root }))
            .catch(() => {}); // a failed poll keeps the last page; the next one retries
    };
    useEffect(load, [root]);
    useEffect(() => {
        const interval = setInterval(whileVisible(load), 30_000);
        window.addEventListener('focus', load);
        return () => {
            clearInterval(interval);
            window.removeEventListener('focus', load);
        };
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [root]);

    const items = (page && page.items) || [];
    const unseen = items.filter((i) => !i.seen).length;

    // The watermark is the newest row's stamp: everything on screen becomes seen, and rows
    // arriving later sit above it. One private register - it syncs to your other computers.
    const markAllRead = async () => {
        const top = Math.max(0, ...items.map((i) => i.updated_ms));
        try {
            await api(`/api/identity/${root}/private/kv/notifications_seen/watermark`, {
                method: 'PUT',
                body: JSON.stringify({ value: String(top) }),
            });
        } catch {
            return; // the button stays; the next click retries
        }
        setPage((p) =>
            p && p.root === root ? { ...p, items: p.items.map((i) => ({ ...i, seen: true })) } : p,
        );
    };

    return html`
        <div class="notif-app">
            <div class="notif-bar">
                <${PushToggle} root=${root} />
                ${
                    unseen > 0 &&
                    html`<button class="notif-mark-read jag-line" onClick=${markAllRead}>
                    ${t('apps.notifications.mark-all-read', 'mark all read')}
                </button>`
                }
            </div>
            ${
                page && items.length === 0
                    ? html`<p class="notif-empty">
                      <${Icons.notifications} />
                      ${t('moderation.nothing-taken', 'nothing yet')}
                  </p>`
                    : html`<div class="notif-list">
                      ${items.map(
                          (r) => html`
                              <div
                                  class=${r.seen ? 'notif-row' : 'notif-row notif-unseen'}
                                  key=${`${r.stranger ? 'x' : 'd'}:${r.author}:${r.kind}:${r.doc_id || ''}`}
                              >
                                  ${
                                      /* Passing a profile - even an EMPTY one, which is what a
                                      stranger's row carries - is what stops usePerson fetching
                                      their page. That rule is about FAN-OUT and stays: a flood
                                      of stranger notices must not become a flood of syncs.
                                      Follow them and they become a derived row with a byline.

                                      What the rule is NOT is an impersonation defence, and
                                      pretending otherwise cost clarity for nothing (2026-08-11):
                                      hiding the name never stopped anyone from BEING "Bank
                                      Support", it only made honest strangers unreadable. So the
                                      claim is shown - beside the identicon and speakable words
                                      derived from their root, which nobody can choose, and
                                      never in the identity's place. */ ''
                                  }
                                  <${PersonChip}
                                      root=${r.author}
                                      current=${current}
                                      profile=${{
                                          fields: [
                                              r.author_name && {
                                                  field: 'name',
                                                  value: r.author_name,
                                              },
                                              r.author_avatar && {
                                                  field: 'avatar',
                                                  value: r.author_avatar,
                                              },
                                          ].filter(Boolean),
                                          via: [],
                                      }}
                                  />
                                  <span class="notif-text">
                                      ${
                                          /* Every row names its subject. The chip is a FACE - its
                                          label is a hover tooltip - so a row without this reads
                                          "follows you, publicly" with nobody doing it. Adding a
                                          visible name to strangers only (2026-08-11) made the
                                          unverified claim MORE prominent than a real name, which
                                          is the exact inversion this design is trying to avoid. */ ''
                                      }
                                      ${r.kind === 'contract' ? contractWords(r) : html`<${Subject} row=${r} /> ${sentence(r)}`}
                                      ${
                                          /* The mini-card: the referenced post as a dressed
                                          link to its own page - title joined server-side
                                          (the reader's own post), degrading to a bare
                                          "link" when the post has left the shelf. */ ''
                                      }
                                      ${
                                          (r.kind === 'rebroadcast' ||
                                              r.kind === 'comment' ||
                                              r.kind === 'tagged' ||
                                              r.kind === 'mentioned' ||
                                              r.kind === 'group-mentioned' ||
                                              r.kind === 'group-tagged' ||
                                              r.kind === 'group-comment') &&
                                          r.doc_id &&
                                          html`<${MiniPost}
                                          author=${r.kind === 'mentioned' || r.kind === 'group-mentioned' ? r.author : root}
                                          doc_id=${r.doc_id}
                                          title=${r.doc_title}
                                          published_ms=${r.doc_published_ms}
                                          href=${r.group && groupPostHref(r.group, r.doc_id)}
                                      />`
                                      }
                                      ${
                                          r.stranger &&
                                          html`<span
                                          class="notif-stranger jag-line"
                                          title=${t('apps.notifications.you-dont-follow-them-so', "someone you don't follow")}
                                      >${t('reports.a-stranger', 'a stranger')}</span>`
                                      }
                                  </span>
                                  <span class="notif-cells">
                                      ${
                                          r.trust &&
                                          html`<${SignalCell}
                                          stops=${trustStops()}
                                          value=${r.trust}
                                          label=${t('apps.notifications.dial-trust', 'trust')}
                                      />`
                                      }
                                      ${
                                          r.interest &&
                                          html`<${SignalCell}
                                          stops=${interestStops()}
                                          value=${r.interest}
                                          label=${t('apps.notifications.dial-interest', 'interest')}
                                      />`
                                      }
                                  </span>
                                  <span class="notif-when" title=${new Date(r.updated_ms).toLocaleString()}>
                                      ${whenWords(r.updated_ms)}
                                      ${
                                          !r.seen &&
                                          html`<span
                                          class="notif-new"
                                          title=${t('apps.notifications.you-havent-seen-this-yet', "you haven't seen this yet")}
                                      ></span>`
                                      }
                                  </span>
                              </div>
                          `,
                      )}
                  </div>`
            }
        </div>
    `;
};
