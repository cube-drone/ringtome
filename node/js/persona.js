// Personas: the "who are you here?" layer, one hop above the account. The account never gets
// a noun (you sign in, that's all); the persona is the single taught concept (GLOSSARY,
// Cozyweb language mapping - "identity" is an engine-room word, banned from the UI).
//
// The flow this file owns: an account with personas auto-opens the first one (adding more is
// an inside-the-house action, later); an account with none gets the null state ("Nobody lives
// here yet") and the create flow - which includes the spare-key moment, because creation
// returns the recovery secret exactly once and we are not allowed to lose it politely.
import { h } from 'preact';
import { useState, useEffect, useRef } from 'preact/hooks';
import htm from 'htm';

import { useLocation } from 'preact-iso';
import { api, isDevice, saveFile } from './net.js';
import { mayDevelop } from './developer.js';
import { takeImportIntent } from './auth.js';
import { ImagePickModal } from './doc/imagepick.js';
import { DrawingThumb } from './doc/drawing.js';
import { avatarBytes } from './pickbytes.js';
import { speakable, wordsFor } from './speakable.js';
import { startLiveCache, forgetMirror, openMirror, useLive } from './mirror.js';
import { isDeparted } from './pure/removal.js';
import { PROFILE_LIMITS, profileChars, overProfileLimit } from './pure/profile.js';
import { personaHue, shortcode } from './pure/person.js';
import { PersonHex, bannerStyle, ownDomainAnswered } from './person.js';
import { Icons } from './icons.js';
import { QrCode } from './qr.js';
import { t, tNodes } from './i18n.js';
import { askYes } from './modal.js';
import { FrontMatterLink } from './frontmatter.js';
import { DeleteMe } from './deleteme.js';
import { Version } from './version.js';
import { RELEASES_URL } from './pure/releasename.js';
import {
    COLORWAYS,
    COLORWAY_CLASS,
    COLORWAY_WORDS,
    DEFAULT_COLORWAY,
    colorwayUnlock,
} from './colorway.js';
import { useLedger, unlockedIn } from './unlocks.js';
import { EffectToggles } from './crtpref.js';
import { WarningLists } from './warnings.js';
import { BlocklistTab, ModeratorsTab } from './moderationpage.js';
import { ReportSections } from './reportqueue.js';
import { usePref, TOOLTIPS_KEY, VIM_KEY } from './mirror/prefs.js';
import {
    appHref,
    personHref,
    contentHref,
    settingsHref,
    computersHref,
    importExportHref,
    LAUNCHER,
    shareUrl,
    writeClipboard,
} from './links.js';
import { assistantSetup } from './pure/assistants.js';
import { formatWhen } from './pure/when.js';

const html = htm.bind(h);

export { shortcode };

// The persona layer, as a hook. `current` is null while checking, while the account has no
// personas, and during the ceremony; the caller branches on `state`.
export function usePersona(account) {
    // A persona brought from another computer lands on its computers, where its first sync shows
    // (2026-10-19) - the app selector would be empty while everything is still arriving.
    const loc = useLocation();
    // checking | unreachable | none | look | ceremony | naming | join | open | farewell
    const [state, setState] = useState('checking');
    // Bumped to ask for the persona list again, after it failed (`retry`).
    const [attempt, setAttempt] = useState(0);
    const [current, setCurrent] = useState(null); // { root, name, avatar }
    const [look, setLook] = useState(null); // { root, back }: a rolled persona, not yet made
    const [ceremony, setCeremony] = useState(null); // { root, secret }
    const [naming, setNaming] = useState(null); // root awaiting its display name
    const [join, setJoin] = useState(null); // { requestCode } - the outbound half of adoption
    const [farewell, setFarewell] = useState(null); // { root, standing } - no longer this persona
    const [error, setError] = useState(null);
    const [personas, setPersonas] = useState([]); // the account's, as /api/identity lists them
    const live = useRef(null); // the open persona's live-cache handle
    // Which of the account's personas this browser was last using (Curtis, 2026-09-17: an
    // account may carry several): a per-browser convenience, never a fact of the persona.
    const rememberedKey = account ? `ringtome.persona.${account.id}` : null;
    const remembered = () => {
        try {
            return rememberedKey ? localStorage.getItem(rememberedKey) : null;
        } catch {
            return null;
        }
    };
    const remember = (root) => {
        try {
            if (rememberedKey) localStorage.setItem(rememberedKey, root);
        } catch {
            /* a browser without storage forgets; nothing breaks */
        }
    };

    // The spare key, held in this tab while its screen is up, so a reload comes back to it
    // (POLISH_AUDIT item 7, 2026-12-17: a reload on the spare-key screen landed on the launcher,
    // and the key, which exists nowhere else, was gone for good). sessionStorage dies with the
    // tab, and the hold is dropped the moment the person says the key is put away.
    const ceremonyKey = account ? `ringtome.ceremony.${account.id}` : null;
    const holdCeremony = (value) => {
        try {
            if (!ceremonyKey) return;
            if (value) sessionStorage.setItem(ceremonyKey, JSON.stringify(value));
            else sessionStorage.removeItem(ceremonyKey);
        } catch {
            /* without storage the leave-page warning below is the only guard */
        }
    };
    const heldCeremony = () => {
        try {
            return ceremonyKey ? JSON.parse(sessionStorage.getItem(ceremonyKey) || 'null') : null;
        } catch {
            return null;
        }
    };
    // ...and the browser asks before leaving it, for the close or navigation a reload can't undo.
    useEffect(() => {
        if (state !== 'ceremony') return undefined;
        const ask = (e) => {
            e.preventDefault();
            e.returnValue = '';
        };
        window.addEventListener('beforeunload', ask);
        return () => window.removeEventListener('beforeunload', ask);
    }, [state]);

    // Opening a persona = remembering its root, fetching its public name and picture for display,
    // and starting the live cache - from here on, the mirror stays current and every view that
    // reads it is reactive. The name and picture are worn until the mirror's first read answers
    // (person.js usePerson; Curtis, 2026-10-15: a refresh drew the key's words and pattern first).
    const open = async (root) => {
        let name = '';
        let avatar = '';
        try {
            const profile = await api(`/api/identity/${root}/profile`);
            const field = (key) => (profile.find((f) => f.field === key) || {}).value || '';
            name = field('name');
            avatar = field('avatar');
        } catch {
            // A persona with no readable profile still opens; it just renders by shortcode.
        }
        if (live.current) live.current.stop();
        live.current = startLiveCache(root);
        setCurrent({ root, name, avatar });
        setState('open');
    };

    // The way out: stop the stream and drop the mirror ("forget this browser" - PROJECT_PLAN,
    // The Browser Is a View). Called before logout; a signed-out browser keeps nothing.
    const shutdown = async () => {
        holdCeremony(null);
        if (live.current) {
            live.current.stop();
            live.current = null;
        }
        if (current) {
            await forgetMirror(current.root);
        }
    };

    // A closed tab also stops streaming (the mirror persists for next time; only logout
    // forgets it).
    useEffect(() => () => live.current && live.current.stop(), []);

    useEffect(() => {
        if (!account) return;
        api('/api/identity')
            .then((personas) => {
                // Auto-open the first persona this computer is still PART of: sign-in should
                // land you somewhere, not at a menu. A persona whose standing says this
                // computer was locked out (or left) gets the farewell instead - a
                // well-intentioned node discovers its own revocation and lets go, rather
                // than wandering a read-only ghost town (PROJECT_PLAN, Revocation).
                setPersonas(personas);
                // A spare key still on screen when the tab reloaded: back to it, before anything
                // else opens.
                const held = heldCeremony();
                if (held && personas.some((p) => p.root_pubkey === held.root)) {
                    setCeremony(held);
                    setState('ceremony');
                    return;
                }
                const chosen = personas.find(
                    (p) => p.root_pubkey === remembered() && p.standing === 'active',
                );
                if (chosen) return open(chosen.root_pubkey);
                const active = personas.find((p) => p.standing === 'active');
                if (active) return open(active.root_pubkey);
                // The farewell fires only on AFFIRMATIVE removal (isDeparted). "unknown" -
                // an unopenable db, an empty just-rebuilt tree awaiting its journal or a
                // peer - opens anyway: sync heals what it can, and can't-tell is not
                // goodbye (a farewell on absence-of-good-news once told a healthy computer
                // it had left, field-found 2026-08-02).
                const limbo = personas.find((p) => !isDeparted(p.standing));
                if (limbo) return open(limbo.root_pubkey);
                if (personas.length > 0) {
                    setFarewell({
                        root: personas[0].root_pubkey,
                        standing: personas[0].standing,
                    });
                    setState('farewell');
                    return;
                }
                // An account made by "import user" (auth.js): straight to bringing the persona
                // from its other computer.
                if (takeImportIntent()) {
                    startJoin().catch((e) => {
                        setError(e.message);
                        setState('none');
                    });
                    return;
                }
                setState('none');
            })
            .catch((e) => {
                // Not knowing who lives here is not nobody living here (POLISH_AUDIT item 17,
                // 2026-12-17): a failed list used to show "Nobody lives here yet" and offer to make
                // a persona, a duplicate of whoever the list would have named.
                setError(e.message);
                setState('unreachable');
            });
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [account, attempt]);

    // The live half of the same discovery: any surface's write bouncing with "revoked-signer"
    // (net.js announces it) means this computer's key was revoked while the tab was open.
    // Re-ask the node for standing and start the farewell - the moment a write fails is
    // exactly the moment the user needs to know why.
    useEffect(() => {
        const onRevoked = async () => {
            try {
                const personas = await api('/api/identity');
                const mine = current && personas.find((p) => p.root_pubkey === current.root);
                if (mine && isDeparted(mine.standing)) {
                    if (live.current) {
                        live.current.stop();
                        live.current = null;
                    }
                    setFarewell({ root: mine.root_pubkey, standing: mine.standing });
                    setState('farewell');
                }
            } catch {
                // If even the list won't load, the next write will re-announce.
            }
        };
        window.addEventListener('ringtome:revoked-signer', onRevoked);
        return () => window.removeEventListener('ringtome:revoked-signer', onRevoked);
    }, [current]);

    const refreshPersonas = async () => {
        try {
            setPersonas(await api('/api/identity'));
        } catch {
            /* the list is a convenience; the next open refreshes it */
        }
    };

    // Switch this browser to another of the account's personas: the old one's live cache
    // stops, the new one's starts, and the choice is remembered here.
    const switchTo = async (root) => {
        setError(null);
        remember(root);
        await open(root);
        await refreshPersonas();
    };

    // Making a persona starts with a look at one (Curtis, 2026-11-21): the node rolls a
    // candidate - a key it holds in memory and nowhere else - and says its root, from which
    // its colour, picture and words are drawn. Rolling again is another key; nothing exists
    // until one is kept. This comes before the spare key because the spare key is that of the
    // persona kept: shown first, every re-roll would void the one just put away.
    const roll = async () => (await api('/api/identity/roll', { method: 'POST' })).root_pubkey;
    const create = async () => {
        setError(null);
        const root = await roll();
        setLook({ root, back: state });
        setState('look');
    };
    const reroll = async () => {
        const root = await roll();
        setLook((was) => was && { ...was, root });
    };
    const cancelLook = () => {
        setState(look.back);
        setLook(null);
    };
    const keepLook = async () => {
        const made = await api('/api/identity', {
            method: 'POST',
            body: JSON.stringify({ root_pubkey: look.root }),
        });
        setLook(null);
        // The secret exists in this browser tab and nowhere else we can ever show again.
        holdCeremony({ root: made.root_pubkey, secret: made.recovery_secret });
        setCeremony({ root: made.root_pubkey, secret: made.recovery_secret });
        setState('ceremony');
    };

    // The spare key is put away; next stop is the display name (a brand-new persona is
    // otherwise "persona 7db0", which is nobody).
    const ceremonyDone = () => {
        const root = ceremony.root;
        holdCeremony(null);
        setCeremony(null);
        setNaming(root);
        setState('naming');
    };

    // Write the public display name (the profile's `name` field - a mutable self-claim,
    // PROJECT_PLAN: Display Names), then open. Skipping just opens; the shortcode fallback
    // stands until a name is chosen from the profile screens, someday.
    const setDisplayName = async (name) => {
        const root = naming;
        const trimmed = name.trim();
        if (trimmed) {
            await api(`/api/identity/${root}/profile`, {
                method: 'POST',
                body: JSON.stringify({ field: 'name', value: trimmed }),
            });
        }
        setNaming(null);
        remember(root);
        await open(root);
        await refreshPersonas();
    };

    // The join flow - adoption's new-device half. This computer mints its own leaf key and
    // gets a request code; the human carries it to a computer that's already the persona,
    // brings back the grant code, and completion pulls the whole persona here. Private keys
    // never travel - only these signed codes do.
    const startJoin = async () => {
        setError(null);
        const res = await api('/api/identity/adopt/begin', { method: 'POST' });
        setJoin({ requestCode: res.code });
        setState('join');
    };

    const cancelJoin = () => {
        setJoin(null);
        // Back to the persona this browser had, if it had one (2026-09-17).
        setState(current ? 'open' : 'none');
    };

    // While waiting in the join state, watch for the persona to arrive on its own: the granter
    // delivers the grant over the wire when it can (one-trip adoption), and this node completes
    // without anyone pasting anything. Polling the persona list is the humble, sufficient
    // signal - the live cache will replace it with a push someday.
    useEffect(() => {
        if (state !== 'join') return;
        // The persona that ARRIVES is the one to open - not the first on the list, which
        // may be one this account already had (2026-09-17).
        const known = new Set(personas.map((p) => p.root_pubkey));
        const timer = setInterval(async () => {
            try {
                const now = await api('/api/identity');
                const arrived =
                    now.find((p) => !known.has(p.root_pubkey)) ||
                    (known.size === 0 ? now[0] : null);
                if (arrived) {
                    clearInterval(timer);
                    setPersonas(now);
                    remember(arrived.root_pubkey);
                    // Open FIRST, clear the join state after: `open` is async, and a render
                    // between `setJoin(null)` and its final `setState('open')` is still in
                    // the join state - JoinFlow with a null join crashed the whole render
                    // (field-found 2026-07-30: the new computer showed only the quickbar).
                    await open(arrived.root_pubkey);
                    setJoin(null);
                    loc.route(computersHref('all'));
                }
            } catch {
                // Transient fetch trouble just means we check again next tick.
            }
        }, 2000);
        return () => clearInterval(timer);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [state]);

    const completeJoin = async (grantCode) => {
        const identity = await api('/api/identity/adopt/complete', {
            method: 'POST',
            body: JSON.stringify({ code: grantCode.trim() }),
        });
        // Same ordering rule as the arrival watcher above: open, then clear.
        remember(identity.root_pubkey);
        await open(identity.root_pubkey);
        await refreshPersonas();
        setJoin(null);
        loc.route(computersHref('all'));
    };

    // The farewell's acknowledgment: unlink the persona from this node (node-local - the
    // persona goes on existing everywhere else), drop this browser's mirror of it, and go
    // back to being a computer with nobody in it.
    const letGo = async () => {
        const root = farewell.root;
        await api(`/api/identity/${root}/detach`, { method: 'POST' });
        await forgetMirror(root);
        setFarewell(null);
        setCurrent(null);
        setState('none');
    };

    // A persona deleted from this server (deleteme.js): its stream stops and this browser's copy of
    // it goes; the next of the account's personas this computer is still part of opens, or none.
    const deleted = async (root) => {
        if (current && current.root === root && live.current) {
            live.current.stop();
            live.current = null;
        }
        await forgetMirror(root);
        let left = [];
        try {
            left = await api('/api/identity');
        } catch {
            /* nothing to go on to: the empty state, which asks again */
        }
        setPersonas(left);
        const next = left.find((p) => !isDeparted(p.standing));
        if (next) {
            await switchTo(next.root_pubkey);
        } else {
            setCurrent(null);
            setState('none');
        }
    };

    // Ask again for the persona list that failed to load.
    const retry = () => {
        setError(null);
        setState('checking');
        setAttempt((n) => n + 1);
    };

    return {
        state,
        current,
        personas,
        deleted,
        switchTo,
        refreshPersonas,
        retry,
        ceremony,
        join,
        farewell,
        error,
        create,
        look,
        reroll,
        keepLook,
        cancelLook,
        ceremonyDone,
        setDisplayName,
        startJoin,
        cancelJoin,
        completeJoin,
        letGo,
        shutdown,
    };
}

// The farewell: this computer's key was revoked - locked out by a senior computer, or it left
// on its own - and the network no longer accepts anything it signs. The honest posture is a
// plain goodbye and a clean detach, not a read-only ghost town where every save silently
// bounces. Cozy words match the Computers screen's status chips ("locked out" / "left"); the
// one button acknowledges and lets go.
export const FarewellScreen = ({ persona }) => {
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    if (!persona.farewell) return null; // transitional render during the detach
    const lockedOut = persona.farewell.standing === 'repudiated';
    const letGo = async () => {
        setBusy(true);
        setError(null);
        try {
            await persona.letGo();
        } catch (e) {
            setError(e.message);
            setBusy(false);
        }
    };
    return html`
        <div class="null-state">
            <p class="null-title">
                ${
                    lockedOut
                        ? t(
                              'persona.this-computer-has-been-locked-out',
                              'This computer has been locked out.',
                          )
                        : t(
                              'persona.this-computer-has-left-the-persona',
                              'This computer has left the persona.',
                          )
                }
            </p>
            <p class="null-sub">
                ${
                    lockedOut
                        ? `Another of the persona's computers locked this one out - it no longer
                       speaks for the persona, and nothing written here will reach anyone.
                       If that's a surprise, talk to whoever holds the persona's other
                       computers (or its spare key).`
                        : `This computer's key retired. Everything it wrote up to that point still
                       counts; it just isn't part of the persona anymore.`
                }
            </p>
            <p class="null-sub">
                ${t(
                    'persona.the-persona-itself-is-fine',
                    "The persona itself is fine and lives on its other computers. All that's left here is to let it go.",
                )}
            </p>
            ${error && html`<p class="form-error">${error}</p>`}
            <button class="welcome-go" disabled=${busy} onClick=${letGo}>
                ${busy ? '…' : t('persona.okay-let-it-go', 'okay, let it go')}
            </button>
        </div>
    `;
};

// The null state: a signed-in account with nobody in it yet. Two doors: make someone new,
// or bring an existing you from another computer.
// The persona list didn't load: said so, with another try, instead of the empty house (which
// offers to make a persona the list may well already hold).
export const PersonasUnreachable = ({ persona }) => html`
    <div class="null-state">
        <p class="null-title">${t('persona.couldnt-load-title', "We couldn't load your personas.")}</p>
        ${persona.error && html`<p class="form-error">${persona.error}</p>`}
        <button class="welcome-go" onClick=${persona.retry}>
            ${t('persona.try-again', 'try again')}
        </button>
    </div>
`;

export const NullState = ({ persona }) => {
    const [busy, setBusy] = useState(false);
    const run = (fn) => async () => {
        setBusy(true);
        try {
            await fn();
        } finally {
            setBusy(false);
        }
    };
    return html`
        <div class="null-state">
            <p class="null-title">${t('persona.nobody-lives-here-yet', 'Nobody lives here yet.')}</p>
            <p class="null-sub">
                ${t('persona.a-persona-is-who-you', 'A persona is who you are around here, meaning your name, your pages and your stuff. You can have more than one later.')}
            </p>
            ${persona.error && html`<p class="form-error">${persona.error}</p>`}
            <button class="welcome-go" disabled=${busy} onClick=${run(persona.create)}>
                ${busy ? '…' : t('persona.create-a-persona', 'create a persona')}
            </button>
            <p class="null-sub">
                ${t('persona.every-computer-you-bring-the', 'This computer becomes you too, with everything synced, when you')}
            </p>
            <button class="skip-link" disabled=${busy} onClick=${run(persona.startJoin)}>
                ${t('persona.bring-your-persona-from-another', 'bring your persona from another computer.')}
            </button>
        </div>
    `;
};

// The join flow, new-computer side: show the request code to carry away, take the grant code
// back. Both computers must be awake for the handshake - completion dials the inviting
// computer directly to pull the persona across.
export const JoinFlow = ({ persona }) => {
    const [grantCode, setGrantCode] = useState('');
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);

    const finish = async (e) => {
        e.preventDefault();
        setBusy(true);
        setError(null);
        try {
            await persona.completeJoin(grantCode);
        } catch (err) {
            setError(err.message);
            setBusy(false);
        }
    };

    // A transitional render can arrive with the join already cleared (the arrival watcher
    // opening the persona); rendering nothing for a frame beats crashing the whole tree.
    if (!persona.join) return null;

    return html`
        <div class="ceremony">
            <p class="null-title">${t('persona.bring-your-persona-here', 'Bring your persona here.')}</p>
            <p class="null-sub">
                ${tNodes(
                    'persona.on-a-computer-that-is',
                    'On a computer that is already you: open {computers}, choose {invite}, and give it this code:',
                    {
                        computers: html`<strong>${t('persona.your-computers', 'your computers')}</strong>`,
                        invite: html`<strong
                            >${t('persona.invite-another-computer', 'invite another computer')}</strong
                        >`,
                    },
                )}
            </p>
            <code class="spare-key">${persona.join.requestCode}</code>
            <p class="null-sub">
                <span class="waiting-dot"></span> ${t('persona.waiting---when-the-other', "We're waiting for the other computer to accept, and when it does, your persona walks in here on its own. If it can't reach this computer, it will hand you an invite code instead, which you paste below. Keep both computers awake either way.")}
            </p>
            <form class="welcome-form" onSubmit=${finish}>
                <textarea
                    class="spare-paste jag-field"
                    rows="4"
                    placeholder=${t('persona.invite-code-only-needed-if', "invite code (only needed if it doesn't arrive on its own)")}
                    value=${grantCode}
                    onInput=${(e) => setGrantCode(e.currentTarget.value)}
                    required
                ></textarea>
                ${error && html`<p class="form-error">${error}</p>`}
                <button class="welcome-go" type="submit" disabled=${busy}>
                    ${busy ? t('persona.bringing-your-things-across', 'bringing your things across…') : t('persona.become-me-here', 'become me here')}
                </button>
                <button type="button" class="skip-link" onClick=${persona.cancelJoin}>
                    ${t('persona.never-mind', 'never mind')}
                </button>
            </form>
        </div>
    `;
};

// The spare-key moment. Minimal honest version of the eventual photo ceremony: show the
// secret, offer it as a download, and refuse to continue until the human says it's safe.
// The server does not keep this; there is no "show it again."
export const SpareKeyCeremony = ({ persona }) => {
    const { secret, root } = persona.ceremony;
    const [saved, setSaved] = useState(false);
    const [error, setError] = useState(null);

    const download = () => {
        const contents = [
            'HORSE DRAWING TYCOON 2 SPARE KEY - keep this somewhere safe and private.',
            'If you ever lose every computer that is you, this brings you back.',
            '',
            `persona: ${root}`,
            `spare key: ${secret}`,
        ].join('\n');
        setError(null);
        saveFile(
            `horse-drawing-tycoon-2-spare-key-${shortcode(root)}.txt`,
            new Blob([contents], { type: 'text/plain' }),
        ).catch((e) => setError(e.message));
    };

    return html`
        <div class="ceremony">
            <p class="null-title">${t('persona.this-is-your-spare-key', 'This is your spare key.')}</p>
            <p class="null-sub">
                ${tNodes(
                    'persona.if-you-ever-lose-every',
                    "If you ever lose every computer that knows you, only this brings you back, and we don't keep a copy. {warning}",
                    {
                        warning: html`<strong
                            >${t('persona.we-can-never-show-it', "We can't show it again.")}</strong
                        >`,
                    },
                )}
                ${' '}${t('persona.take-a-picture-of-it', 'Take a picture of it on your phone.')}
            </p>
            <code class="spare-key">${secret}</code>
            ${
                /* The same key as a QR code (Curtis, 2026-10-20): a photo of it, or another phone's camera,
                keeps it off this computer. It says the key alone, exactly as written above. */ ''
            }
            <${QrCode} text=${secret} className="qr-code spare-key-qr" />
            <button class="ceremony-download" onClick=${download}>${t('exportpage.download', 'download it')}</button>
            ${error && html`<p class="form-error">${error}</p>`}
            <label class="ceremony-confirm">
                <input
                    type="checkbox"
                    checked=${saved}
                    onInput=${(e) => setSaved(e.currentTarget.checked)}
                />
                ${t('persona.i-put-my-spare-key', 'I put my spare key somewhere safe')}
            </label>
            <button class="welcome-go" disabled=${!saved} onClick=${persona.ceremonyDone}>
                ${t('persona.okay-im-ready', "okay, I'm ready")}
            </button>
        </div>
    `;
};

// The first step of being born (Curtis, 2026-11-21): the colour and the pair of words this
// persona would wear, and another roll for as long as they don't suit. Both are drawn from the
// persona's key and can never be changed afterwards, which is why the choosing is here.
export const PersonaLook = ({ persona }) => {
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    const root = persona.look.root;
    const run = (act) => async () => {
        setBusy(true);
        setError(null);
        try {
            await act();
        } catch (e) {
            setError(e.message);
        }
        setBusy(false);
    };
    return html`
        <div class="ceremony">
            <p class="null-title">${t('persona.look-title', 'This could be you.')}</p>
            <p class="null-sub">
                ${t(
                    'persona.look-sub',
                    'Every persona gets a colour and a pair of words that are theirs for good. A name and a picture come later, and you can change those but not these. Roll again until you like them.',
                )}
            </p>
            <div class="persona-look" style=${bannerStyle(root)}>
                <${PersonHex} person=${{ root, hue: personaHue(root) }} size="hero" />
            </div>
            <p class="persona-look-words">${wordsFor(root).join('-')}</p>
            ${error && html`<p class="form-error">${error}</p>`}
            <button class="ceremony-download" disabled=${busy} onClick=${run(persona.reroll)}>
                ${t('persona.look-reroll', 'roll again')}
            </button>
            <button class="welcome-go" disabled=${busy} onClick=${run(persona.keepLook)}>
                ${busy ? '…' : t('persona.look-keep', "that's me, keep this one")}
            </button>
            <button type="button" class="skip-link" disabled=${busy} onClick=${persona.cancelLook}>
                ${t('persona.never-mind', 'never mind')}
            </button>
        </div>
    `;
};

// Picking the display name: the last step of being born. Pre-filled with the account
// username - the one name this human has already chosen today - but it's a self-claim, not a
// binding: change it whenever, or skip and stay a shortcode for now.
export const NamePicker = ({ persona, account }) => {
    const [name, setName] = useState(account.username);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    // The same cozy cap the profile editor enforces (pure/profile.js) - the first name a
    // persona ever gets must fit the same field every later rename does.
    const over = overProfileLimit('name', name);

    const submit = async (e) => {
        e.preventDefault();
        if (over) return;
        setBusy(true);
        setError(null);
        try {
            await persona.setDisplayName(name);
        } catch (err) {
            setError(err.message);
            setBusy(false);
        }
    };

    return html`
        <div class="ceremony">
            <p class="null-title">${t('persona.what-should-people-call-you', 'What should people call you?')}</p>
            <p class="null-sub">
                ${t('persona.this-is-the-name-people', "This is the name people see next to your stuff. You can change it, and it doesn't have to match your sign-in.")}
            </p>
            <form class="welcome-form" onSubmit=${submit}>
                <input
                    type="text"
                    class="name-input jag-field"
                    value=${name}
                    onInput=${(e) => setName(e.currentTarget.value)}
                    autocapitalize="off"
                />
                ${
                    over &&
                    html`<p class="form-error">
                    <span class="profile-count profile-count-over">
                        ${profileChars(name)}/${PROFILE_LIMITS.name}
                    </span>
                    ${' '}${t('persona.--a-name-this-long', "- a name this long won't fit")}
                </p>`
                }
                ${error && html`<p class="form-error">${error}</p>`}
                <button class="welcome-go" type="submit" disabled=${busy || over}>
                    ${busy ? '…' : t('persona.thats-me', 'that’s me')}
                </button>
                <button
                    type="button"
                    class="skip-link"
                    disabled=${busy}
                    onClick=${() => persona.setDisplayName('')}
                >${t('persona.maybe-later', 'maybe later')}</button>
            </form>
        </div>
    `;
};

// The persona's live display name, or '' if it has none yet. Reads the mirror first so a rename
// on any computer lands within seconds; the fetched-at-open name is the fallback while the mirror
// fills. Safe on a null persona (pre-open) - returns ''. Callers add their own shortcode fallback.
export function usePersonaName(current) {
    const liveName = useLive(
        () => (current ? openMirror(current.root).profile.get('name') : Promise.resolve(null)),
        [current && current.root],
    );
    return (liveName && liveName.value) || (current && current.name) || '';
}

// The persona home: the root of identity management (reached by the dock's persona tile). A small
// menu - profile, your computers, log out - each its own place under /home/persona.
/// The persona app IS your own /id page now (Curtis, 2026-09-05: the two overlapped, so
/// "/home/persona" is abandoned as a place and kept as a jump). The dock tile, the console
/// tile and every sub-page's back button still say /home/persona; this turns them into a
/// visit to your own page, replacing the history entry so back never lands here twice.
export const PersonaHome = ({ persona }) => {
    const loc = useLocation();
    const root = persona.current && persona.current.root;
    useEffect(() => {
        if (root) loc.route(personHref(root), true);
    }, [root]); // eslint-disable-line react-hooks/exhaustive-deps
    return null;
};

// The account tag the node hands its administrators (src/auth.rs) - a key, never a phrase.
const NODE_ADMIN_TAG = 'node_admin';

/// "your settings", on your own page: once a disclosure holding them all (Curtis, 2026-09-05), now
/// the way into the Settings app they outgrew it for (2026-10-09). Only the person in question ever
/// sees it.
export const PersonaMenu =
    () => html`<a class="you-menu ledger-head settings-door" href=${settingsHref()}>
    <span class="persona-menu-icon"><${Icons.settings} /></span>
    ${t('settings.title', 'your settings')}
</a>`;

/// Every setting there is, as the Settings app (apps/settings.js) lists them: profile, how the app
/// behaves, personas, computers, content control, import/export - and log out.
/// One of the server's own pages in your settings: `/help`, `/tos`, `/privacy` - served by the node
/// (frontmatter.rs), outside the app, so a new tab in a browser and a modal in the installed apps.
const ServerPageItem = ({ href, icon, label, note }) =>
    html`<${FrontMatterLink} class="persona-menu-item" href=${href} label=${label}>
        <span class="persona-menu-icon"><${icon} /></span>
        <span class="persona-menu-label">
            <strong>${label}</strong>
            ${note && html`<small>${note}</small>`}
        </span>
    </${FrontMatterLink}>`;

export const SettingsList = ({ persona, session }) => {
    const logout = async () => {
        // Heading out forgets this browser: stream stopped, mirror dropped. Confirm first - it's
        // easy to hit by mistake, and coming back means signing in again.
        if (
            !(await askYes({
                title: t('persona.log-out', 'log out'),
                body: t(
                    'persona.log-out-of-this-browser',
                    'Log out of this browser? You will sign in again to come back.',
                ),
                yes: t('persona.log-out', 'log out'),
            }))
        )
            return;
        await persona.shutdown();
        session.logout();
    };
    return html`
            ${
                /* An administrator is told so (Curtis, 2026-09-16): the account's tags ride
                the session's whoami answer. */ ''
            }
            ${
                session &&
                session.account &&
                (session.account.tags || []).includes(NODE_ADMIN_TAG) &&
                html`<p class="persona-menu-note">${t('persona.you-administer-this-node', 'you administer this node')}</p>`
            }
            <nav class="persona-menu">
                <a class="persona-menu-item" href=${settingsHref('profile')}>
                    <span class="persona-menu-icon"><${Icons.profile} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.profile', 'profile')}</strong>
                        <small>${t('persona.your-name-and-how-you', 'your name and how you appear')}</small>
                    </span>
                </a>
                <a class="persona-menu-item" href=${settingsHref('app')}>
                    <span class="persona-menu-icon"><${Icons.appSettings} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.application-settings', 'application settings')}</strong>
                        <small>${t('persona.how-the-app-behaves', 'how the app behaves for you, on this browser')}</small>
                    </span>
                </a>
                <a class="persona-menu-item" href=${settingsHref('personas')}>
                    <span class="persona-menu-icon"><${Icons.personas} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.your-personas', 'your personas')}</strong>
                        <small>${t('persona.manage-who-you-appear-to-be', 'manage who you appear to be')}</small>
                    </span>
                </a>
                <a class="persona-menu-item" href=${computersHref()}>
                    <span class="persona-menu-icon"><${Icons.computers} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.your-computers', 'your computers')}</strong>
                        <small>${t('persona.the-machines-that-carry-this', "the computers you're signed in on")}</small>
                    </span>
                </a>
                <a class="persona-menu-item" href=${contentHref()}>
                    <span class="persona-menu-icon"><${Icons.biohazard} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.content-control', 'content control')}</strong>
                        <small>${t('persona.what-gets-blurred-or-hidden', 'what gets blurred, and what stays off your pages')}</small>
                    </span>
                </a>
                <a class="persona-menu-item" href=${importExportHref()}>
                    <span class="persona-menu-icon"><${Icons.exportPersona} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.import-export', 'import/export')}</strong>
                        <small>${t('persona.everything-you-are-as-a-zip', 'everything you are here, as one .zip')}</small>
                    </span>
                </a>
                ${
                    mayDevelop(session) &&
                    html`<a class="persona-menu-item" href=${settingsHref('developer')}>
                    <span class="persona-menu-icon"><${Icons.developer} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('developer.title', 'developer options')}</strong>
                        <small>${t('persona.try-the-machinery', "try the app's own machinery: toasts, notifications, money")}</small>
                    </span>
                </a>`
                }
                ${
                    /* The server's own pages (Curtis, 2026-11-28): the help page the App Store
                    links as support, and the two documents everyone here agreed to. Each opens as
                    the sign-up form's links do - a new tab, or a modal in an app (frontmatter.js). */ ''
                }
                <${ServerPageItem}
                    href="/help"
                    icon=${Icons.help}
                    label=${t('persona.help-and-bugs', 'help & bugs')}
                />
                <${ServerPageItem}
                    href="/tos"
                    icon=${Icons.terms}
                    label=${t('persona.terms-of-service', 'terms of service')}
                    note=${t('persona.terms-of-service-note', "see this server's terms of service and code of conduct")}
                />
                <${ServerPageItem}
                    href="/privacy"
                    icon=${Icons.privacy}
                    label=${t('persona.privacy-policy', 'privacy policy')}
                />
                <button class="persona-menu-item persona-menu-danger" onClick=${logout}>
                    <span class="persona-menu-icon"><${Icons.logout} /></span>
                    <span class="persona-menu-label">
                        <strong>${t('persona.log-out', 'log out')}</strong>
                        <small>${t('persona.forget-this-browser-and-head', 'forget this browser and head out')}</small>
                    </span>
                </button>
                <${DeleteMe} persona=${persona} session=${session} />
            </nav>
    `;
};

// One profile field as an explicit DRAFT - not a shadow buffer, deliberately: every profile
// save mints a permanent chain record, so nothing here saves on its own. The draft holds
// your typing; `commit` writes it; a mirror echo (a rename on another computer) is adopted
// only while your draft is clean, exactly the shadow contract minus the autosave.
/// Content control (Curtis, 2026-09-07): its own page under your settings, the biohazard
/// on the door. Tabbed as Your computers is (Curtis, 2026-11-03), each tab its own address: the blur
/// and hide tag lists (warnings.js, the default), your moderators, your blocklist, and reports.
const CONTENT_TABS = ['tags', 'moderators', 'blocklist', 'reports'];

/// `/ringtome/settings/content` and `/ringtome/settings/content/:tab` - a bare or unknown tab lands
/// on `tags`.
export const ContentControl = ({ current, tab }) => {
    const loc = useLocation();
    const known = CONTENT_TABS.includes(tab);
    useEffect(() => {
        if (!known) loc.route(contentHref('tags'), true);
    }, [known, loc]);
    if (!current || !known) return null;
    const tabLink = (to, icon, words) =>
        html`<a class=${tab === to ? 'tab active' : 'tab'} href=${contentHref(to)}>
            <${icon} /> ${words}
        </a>`;
    return html`
        <div class="computers">
            <h2 class="computers-title">${t('persona.content-control', 'content control')}</h2>
            <nav class="welcome-tabs">
                ${tabLink('tags', Icons.tag, t('persona.content-tab-tags', 'tags'))}
                ${tabLink('moderators', Icons.people, t('persona.content-tab-moderators', 'moderators'))}
                ${tabLink('blocklist', Icons.blocklist, t('persona.content-tab-blocklist', 'blocklist'))}
                ${tabLink('reports', Icons.report, t('persona.content-tab-reports', 'reports'))}
            </nav>
            ${tab === 'tags' && html`<${WarningLists} root=${current.root} />`}
            ${tab === 'moderators' && html`<${ModeratorsTab} current=${current} />`}
            ${tab === 'blocklist' && html`<${BlocklistTab} current=${current} />`}
            ${tab === 'reports' && html`<${ReportSections} current=${current} />`}
        </div>
    `;
};

/// Application settings (Curtis, 2026-09-27): how the app behaves for you, a zone of your settings
/// of its own, after the profile - as opposed to what you say about yourself there. Prefs, so kept
/// by this browser alone (mirror/prefs.js).
export const AppSettings = ({ current }) =>
    current && current.root ? html`<${AppSettingsFor} root=${current.root} />` : null;

// The page itself, once there is a persona whose prefs to read.
const AppSettingsFor = ({ root }) => {
    const [tooltips, setTooltips] = usePref(root, TOOLTIPS_KEY, 'on');
    const [vim, setVim] = usePref(root, VIM_KEY, 'off');
    return html`
        <div class="persona-page">
            <div class="persona-page-head">
                <h1 class="persona-page-title">${t('persona.application-settings', 'application settings')}</h1>
            </div>
            <label class="profile-setting">
                <input
                    type="checkbox"
                    checked=${tooltips === 'off'}
                    onChange=${(e) => setTooltips(e.currentTarget.checked ? 'off' : 'on')}
                />
                ${t('persona.disable-tooltips', 'disable tooltips')}
            </label>
            <label class="profile-setting">
                <input
                    type="checkbox"
                    checked=${vim === 'on'}
                    onChange=${(e) => setVim(e.currentTarget.checked ? 'on' : 'off')}
                />
                ${t('persona.vim-keys', 'vim keys in hrseWriter™ (the interactive editor)')}
            </label>
            <p class="null-sub">${t('persona.settings-this-browser', 'these settings are for this browser')}</p>
            <${PublicWeb} root=${root} />
            <${AiAssistants} />
            <${ApiKeys} />
            ${
                /* The running build (Curtis, 2026-09-30: a narrow window's bar has no version, so a phone
                had "no way to see this when you're logged in"): its name, linked to its notes as
                the bar's is, and every release beside it. */ ''
            }
            <p class="settings-version-line">
                ${t('persona.version', 'version')}${' '}<${Version} className="settings-version" />${' '}·${' '}<a href=${RELEASES_URL} target="_blank" rel="noopener">${t('persona.every-release', 'every release')}</a>
            </p>
        </div>
    `;
};

/// This persona on the public web (plans/CRAWLING.md, rulings 2 and 3): whether search engines may
/// index their public posts - their profile's `search` field, `no` to say no, so it's the persona's
/// and every node they're on says it - and whether they're on this node's front page, which search
/// engines follow too. Only on a node with a public URL: anywhere else there's no public web to be
/// found on.
const PublicWeb = ({ root }) => {
    const [state, setState] = useState(null); // { search, listed }
    const [error, setError] = useState('');
    useEffect(() => {
        let live = true;
        (async () => {
            const config = await api('/api/config').catch(() => ({}));
            if (!(config.public_url || '').trim()) return;
            const [fields, listing] = await Promise.all([
                api(`/api/identity/${root}/profile`).catch(() => []),
                api(`/api/identity/${root}/listed`).catch(() => ({ listed: true })),
            ]);
            const field = (fields || []).find((f) => f.field === 'search');
            if (live)
                setState({
                    search: !field || field.value !== 'no',
                    listed: listing.listed !== false,
                });
        })();
        return () => {
            live = false;
        };
    }, [root]);
    if (!state) return null;
    const setSearch = async (on) => {
        setError('');
        try {
            await api(`/api/identity/${root}/profile`, {
                method: 'POST',
                body: JSON.stringify({ field: 'search', value: on ? '' : 'no' }),
            });
            setState((s) => ({ ...s, search: on }));
        } catch (e) {
            setError(e.message);
        }
    };
    const setListed = async (on) => {
        setError('');
        try {
            await api(`/api/identity/${root}/listed`, {
                method: 'PUT',
                body: JSON.stringify({ listed: on }),
            });
            setState((s) => ({ ...s, listed: on }));
        } catch (e) {
            setError(e.message);
        }
    };
    return html`<section class="settings-keys">
        <h2 class="settings-section-title"><${Icons.feed} /> ${t('persona.on-the-public-web', 'On the public web')}</h2>
        <label class="profile-setting">
            <input type="checkbox" checked=${state.search} onChange=${(e) => setSearch(e.currentTarget.checked)} />
            ${t('persona.let-search-engines-find-me', 'let search engines find my public posts')}
        </label>
        <label class="profile-setting">
            <input type="checkbox" checked=${state.listed} onChange=${(e) => setListed(e.currentTarget.checked)} />
            ${t('persona.list-me-on-the-front-page', "list me on this server's front page")}
        </label>
        <p class="null-sub">
            ${t('persona.public-web-why', "Your public posts can be read by anyone with their address either way. Off the front page, search engines aren't pointed at you either.")}
        </p>
        ${error && html`<p class="form-error">${error}</p>`}
    </section>`;
};

/// Using Horse Drawing Tycoon 2 from an AI assistant (plans/MCP.md, Slice 6): the node's `/mcp`
/// address, and how each kind of assistant takes it. Claude and ChatGPT connect by the address alone
/// - they send the person to the consent page (oauthconsent.js) and get a key of their own, listed
/// in the section below - so most people need nothing more than the address. An address only this
/// computer can reach says so, since web assistants connect from their own servers.
const AiAssistants = () => {
    const [setup, setSetup] = useState(null);
    const [copied, setCopied] = useState(null); // which line: 'address' | 'claudeCode'
    useEffect(() => {
        shareUrl('')
            .then((base) => setSetup(assistantSetup(base)))
            .catch(() => setSetup(assistantSetup(window.location.origin)));
    }, []);
    if (!setup) return null;
    const copy = async (which) => {
        try {
            await writeClipboard(setup[which]);
            setCopied(which);
        } catch {
            /* select it by hand */
        }
    };
    const line = (which) => html`<div class="settings-assistants-line">
        <code class="settings-key-value">${setup[which]}</code>
        <button class="profile-save" onClick=${() => copy(which)}>${copied === which ? t('persona.copied', 'copied') : t('persona.copy', 'copy')}</button>
    </div>`;
    return html`<section class="settings-keys">
        <h2 class="settings-section-title"><${Icons.aiAgent} /> ${t('persona.use-with-an-ai-assistant', 'Use with an AI assistant')}</h2>
        <p class="null-sub">
            ${t(
                'persona.assistants-explain',
                'Claude, ChatGPT and other AI assistants can use Horse Drawing Tycoon 2 as you: read your feed, write and post, chat, and trade in the Market. Give one this address:',
            )}
        </p>
        ${line('address')}
        ${
            setup.local &&
            html`<p class="form-error">
            ${t(
                'persona.assistants-only-this-computer',
                "This address only works on this computer, so assistants on the web (claude.ai, ChatGPT) can't reach it. An assistant running here, like Claude Code, can.",
            )}
        </p>`
        }
        <ul class="settings-assistants-steps">
            <li>
                ${t(
                    'persona.assistants-connector',
                    'Claude or ChatGPT, on the web or in their apps: add it as a custom connector. It sends you here to say yes, and gets a key of its own, listed under API keys below.',
                )}
            </li>
            <li>
                ${t('persona.assistants-claude-code', 'Claude Code: run this, then connect it with /mcp.')}
                ${line('claudeCode')}
            </li>
            <li>
                ${t(
                    'persona.assistants-anything-else',
                    'Anything else that speaks MCP: the address, and a key made below, sent as "Authorization: Bearer" and the key.',
                )}
            </li>
        </ul>
        <p class="null-sub">
            ${t(
                'persona.assistants-posts-say-so',
                'What an assistant posts says "ai-agent", so the people who read it know. Revoke its key below and it is disconnected at once.',
            )}
        </p>
    </section>`;
};

/// API keys (Curtis, 2026-09-30: "tokens that I can use to authenticate external clients as me"):
/// the account's on this node - not this browser's like the settings above them, and not any other
/// node's (accounts are per node; a key made here opens nothing elsewhere). A key is shown
/// once, when it is made; after that the node holds only its hash, so it can be revoked but never
/// shown again (node/src/auth/keys.rs).
const ApiKeys = () => {
    const [keys, setKeys] = useState(null);
    const [name, setName] = useState('');
    const [made, setMade] = useState(null); // { name, key }: on screen until put away
    const [copied, setCopied] = useState(false);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState(null);
    const load = () =>
        api('/api/auth/keys')
            .then((r) => setKeys(r.keys || []))
            .catch((e) => setError(e.message || String(e)));
    useEffect(() => {
        load();
    }, []);
    const make = async (e) => {
        e.preventDefault();
        if (!name.trim()) return;
        setBusy(true);
        setError(null);
        try {
            const k = await api('/api/auth/keys', {
                method: 'POST',
                body: JSON.stringify({ name }),
            });
            setMade({ name: k.name, key: k.key });
            setCopied(false);
            setName('');
            load();
        } catch (err) {
            setError(err.message || String(err));
        } finally {
            setBusy(false);
        }
    };
    const revoke = async (k) => {
        if (
            !(await askYes({
                title: t('persona.revoke-key-title', 'revoke the key'),
                body: t(
                    'persona.revoke-key-confirm',
                    'Revoke "{name}"? Anything using it stops working at once.',
                    { name: k.name },
                ),
                yes: t('persona.revoke-it', 'revoke it'),
                danger: true,
            }))
        )
            return;
        try {
            await api(`/api/auth/keys/${k.id}`, { method: 'DELETE' });
            load();
        } catch (err) {
            setError(err.message || String(err));
        }
    };
    const copy = async () => {
        try {
            await writeClipboard(made.key);
            setCopied(true);
        } catch {
            /* select it by hand */
        }
    };
    const when = (ms) => formatWhen(ms);
    return html`<section class="settings-keys">
        <h2 class="settings-section-title">${t('persona.api-keys', 'API keys')}</h2>
        <p class="null-sub">
            ${t(
                'persona.api-keys-explain',
                "A key lets another program use this node as you, except to manage keys or the server. Keep it secret, and revoke one you've lost. Keys belong to your account on this server, not to this browser, and work only here.",
            )}
        </p>
        ${
            made &&
            html`<div class="settings-key-made jag-line">
            <p>${t('persona.new-key-copy-now', 'Here is your new key, "{name}". Copy it now, because it won\'t be shown again.', { name: made.name })}</p>
            <code class="settings-key-value">${made.key}</code>
            <div class="settings-key-acts">
                <button class="profile-save" onClick=${copy}>${copied ? t('persona.copied', 'copied') : t('persona.copy', 'copy')}</button>
                <button class="computer-remove" onClick=${() => setMade(null)}>${t('persona.ive-kept-it', "I've kept it")}</button>
            </div>
        </div>`
        }
        ${
            keys &&
            keys.length > 0 &&
            html`<ul class="settings-keys-list">
            ${keys.map(
                (k) => html`<li class="settings-key-row" key=${k.id}>
                    <button class="chip chip-button chip-worded chip-delete" title=${t('persona.revoke-key', 'revoke this key')} onClick=${() => revoke(k)}><${Icons.trash} /><span class="chip-word">${t('chips.revoke', 'revoke')}</span></button>
                    <span class="settings-key-name">${k.name}</span>
                    <span class="settings-key-when">
                        ${t('persona.key-made', 'made {when}', { when: when(k.created_ms) })}${' · '}${k.last_used_ms ? t('persona.key-last-used', 'last used {when}', { when: when(k.last_used_ms) }) : t('persona.key-never-used', 'never used')}${k.expires_ms ? html`${' · '}${t('persona.key-until', 'works until {when}', { when: when(k.expires_ms) })}` : ''}
                    </span>
                </li>`,
            )}
        </ul>`
        }
        <form class="settings-key-new" onSubmit=${make}>
            <input
                class="settings-key-input jag-field"
                maxlength="80"
                value=${name}
                placeholder=${t('persona.key-name-placeholder', "what it's for, such as my backup script")}
                onInput=${(e) => setName(e.currentTarget.value)}
            />
            <button class="profile-save" disabled=${busy || !name.trim()}>${t('persona.make-a-key', 'make a key')}</button>
        </form>
        ${error && html`<p class="form-error">${error}</p>`}
    </section>`;
};

// The banner's look lives with the person widgets now (person.js), which a People row shares.
export { bannerStyle };

function useProfileDraft(root, field) {
    const live = useLive(() => openMirror(root).profile.get(field), [root, field]);
    const mirror = (live && live.value) || '';
    const [draft, setDraft] = useState(mirror);
    // The value we successfully wrote, standing in for the mirror until its echo lands -
    // without it, the moment after a save reads as "unsaved changes" again.
    const [written, setWritten] = useState(null);
    const adopted = useRef(mirror);
    useEffect(() => {
        if (mirror === adopted.current) return;
        if (draft === adopted.current) setDraft(mirror);
        adopted.current = mirror;
        if (written !== null && mirror === written) setWritten(null);
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [mirror]);

    const baseline = written !== null ? written : mirror;
    return {
        draft,
        setDraft,
        dirty: draft !== baseline,
        chars: profileChars(draft),
        cap: PROFILE_LIMITS[field],
        over: overProfileLimit(field, draft),
        commit: async () => {
            await api(`/api/identity/${root}/profile`, {
                method: 'POST',
                body: JSON.stringify({ field, value: draft }),
            });
            setWritten(draft);
            adopted.current = draft;
        },
    };
}

// A field's label row: the name on the left, the count on the right - characters spent
// against the field's cozy cap (pure/profile.js; the wire's byte cap sits safely beyond it),
// red once it can no longer save.
const FieldLabel = ({ label, field }) => html`
    <span class="profile-field-label">
        ${label}
        <span class=${field.over ? 'profile-count profile-count-over' : 'profile-count'}>
            ${field.chars}/${field.cap}
        </span>
    </span>
`;

// The profile editor: your public self-claims (name, bio). Saving is a BUTTON, not a
// debounce - every change mints a whole permanent record on the profile chain, so the write
// happens when you've committed to the words, not when you pause typing.
export const Profile = ({ current }) => {
    const root = current.root;
    const loc = useLocation();
    const name = useProfileDraft(root, 'name');
    const bio = useProfileDraft(root, 'bio');
    const [busy, setBusy] = useState(false);
    // An error message, or null: only an error ever shows, since a save that lands leaves for your page.
    const [flash, setFlash] = useState(null);
    const dirty = name.dirty || bio.dirty;
    const over = name.over || bio.over;

    const save = async () => {
        setBusy(true);
        setFlash(null);
        try {
            if (name.dirty) await name.commit();
            if (bio.dirty) await bio.commit();
            // Saved: back to your own page, where the words now show (Curtis, 2026-09-27). A
            // failed save stays here, with its error.
            loc.route(personHref(root));
            return;
        } catch (e) {
            setFlash(e.message || 'that save did not take - try again');
        }
        setBusy(false);
    };

    // The avatar: a register holds the pointer, a born-public media document holds the
    // file (PROJECT_PLAN - everything file-shaped is a document). Upload crushes inline
    // and echoes back through the profile stream within a beat.
    const avatarLive = useLive(() => openMirror(root).profile.get('avatar'), [root]);
    const avatarDoc = avatarLive && avatarLive.value;
    const [avatarBusy, setAvatarBusy] = useState(false);
    const [avatarErr, setAvatarErr] = useState(null);
    // The picture is chosen, not uploaded (Curtis, 2026-09-27): the image picker the drawing uses,
    // offering your drawings as well as your media - make your own. (An outside picture comes in
    // through hrseFiles, like any file, and can be chosen from there.)
    const [choosing, setChoosing] = useState(false);
    // The banner (2026-09-28): chosen the same way, a still picture across the top of your page.
    const bannerLive = useLive(() => openMirror(root).profile.get('banner'), [root]);
    const bannerDoc = (bannerLive && bannerLive.value) || '';
    const [bannerBusy, setBannerBusy] = useState(false);
    const [bannerErr, setBannerErr] = useState(null);
    const [choosingBanner, setChoosingBanner] = useState(false);
    const pickBanner = async (pick) => {
        setChoosingBanner(false);
        setBannerBusy(true);
        setBannerErr(null);
        try {
            const form = new FormData();
            form.append('image', await avatarBytes(root, pick), 'banner.png');
            await api(`/api/identity/${root}/banner`, { method: 'POST', body: form });
        } catch (err) {
            setBannerErr(err.message);
        }
        setBannerBusy(false);
    };
    const clearBanner = async () => {
        setBannerBusy(true);
        setBannerErr(null);
        try {
            await api(`/api/identity/${root}/banner`, { method: 'DELETE' });
        } catch (err) {
            setBannerErr(err.message);
        }
        setBannerBusy(false);
    };
    const pickAvatar = async (pick) => {
        setChoosing(false);
        setAvatarBusy(true);
        setAvatarErr(null);
        try {
            const form = new FormData();
            form.append('image', await avatarBytes(root, pick), 'avatar.png');
            await api(`/api/identity/${root}/avatar`, { method: 'POST', body: form });
        } catch (err) {
            setAvatarErr(err.message);
        }
        setAvatarBusy(false);
    };

    return html`
        <div class="persona-page">
            <div class="persona-page-head">
                <h1 class="persona-page-title">${t('persona.profile-2', 'profile')}</h1>
            </div>
            <div class="profile-avatar-row">
                ${
                    avatarDoc
                        ? html`<img
                          class="profile-avatar"
                          src="/id/${root}/docs/${avatarDoc}/thumb"
                          alt=${t('persona.your-avatar', 'your avatar')}
                      />`
                        : html`<span
                          class="profile-avatar profile-avatar-empty"
                          style="background: hsl(${personaHue(root)}, 60%, 55%)"
                      ></span>`
                }
                <button class="profile-avatar-pick" disabled=${avatarBusy} onClick=${() => setChoosing(true)}>
                    ${avatarBusy ? t('persona.working-on-it', 'working on it…') : avatarDoc ? t('persona.change-your-picture', 'change your picture') : t('persona.add-a-picture', 'add a picture')}
                </button>
                ${
                    choosing &&
                    html`<${ImagePickModal}
                    root=${root}
                    drawings=${true}
                    DrawingThumb=${DrawingThumb}
                    heading=${t('persona.choose-your-picture', 'choose your picture')}
                    onPick=${pickAvatar}
                    onClose=${() => setChoosing(false)}
                />`
                }
            </div>
            ${avatarErr && html`<p class="form-error">${avatarErr}</p>`}
            <div class="profile-banner-row">
                <div class="profile-banner" style=${bannerStyle(root, bannerDoc)} aria-label=${t('persona.your-banner', 'your banner')}></div>
                <div class="profile-banner-acts">
                    <button class="profile-avatar-pick" disabled=${bannerBusy} onClick=${() => setChoosingBanner(true)}>
                        ${bannerBusy ? t('persona.working-on-it', 'working on it…') : bannerDoc ? t('persona.change-your-banner', 'change your banner') : t('persona.add-a-banner', 'add a banner')}
                    </button>
                    ${
                        bannerDoc &&
                        html`<button class="profile-avatar-pick" disabled=${bannerBusy} onClick=${clearBanner}>
                        ${t('persona.remove-your-banner', 'back to your pattern')}
                    </button>`
                    }
                </div>
                ${
                    choosingBanner &&
                    html`<${ImagePickModal}
                    root=${root}
                    drawings=${true}
                    DrawingThumb=${DrawingThumb}
                    heading=${t('persona.choose-your-banner', 'choose your banner')}
                    onPick=${pickBanner}
                    onClose=${() => setChoosingBanner(false)}
                />`
                }
            </div>
            ${bannerErr && html`<p class="form-error">${bannerErr}</p>`}
            <label class="profile-field">
                <${FieldLabel} label=${t('persona.name', 'name')} field=${name} />
                <input
                    class="name-input jag-field"
                    value=${name.draft}
                    onInput=${(e) => name.setDraft(e.currentTarget.value)}
                    placeholder=${t('persona.what-people-call-you-here', 'what people call you here')}
                />
            </label>
            ${!isDevice() && html`<${NodeSlug} root=${root} />`}
            <${DomainClaim} root=${root} />
            <label class="profile-field">
                <${FieldLabel} label=${t('persona.bio', 'bio')} field=${bio} />
                <textarea
                    class="profile-bio jag-field"
                    value=${bio.draft}
                    onInput=${(e) => bio.setDraft(e.currentTarget.value)}
                    rows="6"
                    placeholder=${t('persona.a-line-or-two-about', 'a line or two about you (optional)')}
                ></textarea>
            </label>
            <${ColorwayPicker} root=${root} />
            <${EffectToggles} root=${root} />
            <div class="profile-save-row">
                <button
                    class="profile-save"
                    disabled=${!dirty || over || busy}
                    onClick=${save}
                >${t('persona.save', 'Save')}</button>
                <span class="profile-flash profile-flash-err">${flash}</span>
            </div>
        </div>
    `;
};

/// Your colourway for the whole app (Curtis, 2026-09-30), a profile field like your name - but saved
/// the moment you pick it, since trying one on IS picking it. Public: your page wears it for anyone
/// who visits (colorway.js).
///
/// Two are free; the rest are sold in hrseBank's Market (2026-10-05). The picker offers the free
/// ones, the ones owned, and the one worn - a colourway chosen before it was for sale stays on, and
/// stays picked, until something else is - and says where the rest are.
const ColorwayPicker = ({ root }) => {
    const row = useLive(() => openMirror(root).profile.get('colorway'), [root]);
    const current = (row && COLORWAYS.includes(row.value) && row.value) || DEFAULT_COLORWAY;
    const ledger = useLedger(root);
    const offered = COLORWAYS.filter((c) => c === current || unlockedIn(ledger, colorwayUnlock(c)));
    const more = offered.length < COLORWAYS.length;
    const [error, setError] = useState(null);
    const pick = async (colorway) => {
        setError(null);
        try {
            await api(`/api/identity/${root}/profile`, {
                method: 'POST',
                body: JSON.stringify({ field: 'colorway', value: colorway }),
            });
        } catch (e) {
            setError(e.message || String(e));
        }
    };
    return html`<div class="profile-field">
        <span class="profile-field-label">${t('persona.colorway', 'colorway')}</span>
        <div class="colorway-options" role="radiogroup">
            ${offered.map(
                (c) => html`<button
                    key=${c}
                    type="button"
                    role="radio"
                    aria-checked=${c === current}
                    class=${c === current ? 'colorway-option jag-line picked' : 'colorway-option jag-line'}
                    onClick=${() => pick(c)}
                ><span class=${COLORWAY_CLASS[c]}><span></span><span></span><span></span></span>${COLORWAY_WORDS[c]()}</button>`,
            )}
        </div>
        ${
            more &&
            html`<p class="null-sub">${tNodes('persona.more-colorways-in-the-market', 'More colorways are for sale in the {market}.', { market: html`<a href=${appHref('bank')}>${t('persona.hrsebank-market', 'hrseBank™ market')}</a>` })}</p>`
        }
        ${error && html`<p class="form-error">${error}</p>`}
    </div>`;
};

/// Your short name on this node (PROJECT_PLAN's The node's public face, rulings 6 and 7): `@cube-drone`, first come
/// first served here and meaning nothing anywhere else. You keep the one before it too,
/// which sends readers on to the current one; changing again drops the older. Not shown in the
/// desktop app (Curtis, 2026-10-10): nobody else reads that node, so a name on it names nothing.
const NodeSlug = ({ root }) => {
    const [held, setHeld] = useState(null); // { slug, last }
    const [draft, setDraft] = useState('');
    const [busy, setBusy] = useState(false);
    const [note, setNote] = useState(null);
    useEffect(() => {
        if (!root) return undefined;
        let live = true;
        api(`/api/identity/${root}/slug`)
            .then((r) => {
                if (!live) return;
                setHeld(r);
                setDraft(r.slug || '');
            })
            .catch(() => live && setHeld({ slug: null, last: null }));
        return () => {
            live = false;
        };
    }, [root]);
    const claim = async () => {
        setBusy(true);
        setNote(null);
        try {
            const r = await api(`/api/identity/${root}/slug`, {
                method: 'PUT',
                body: JSON.stringify({ slug: draft }),
            });
            setHeld(r);
            setDraft(r.slug || '');
            setNote(
                r.slug
                    ? t('persona.this-node-knows-you-as', 'this node knows you as @{slug}', {
                          slug: r.slug,
                      })
                    : t('persona.name-given-up', 'name given up'),
            );
        } catch (e) {
            setNote(e.message || t('persona.that-name-did-not-take', 'that name did not take'));
        }
        setBusy(false);
    };
    if (!held) return null;
    const same = (draft || '').trim().replace(/^@/, '').toLowerCase() === (held.slug || '');
    return html`
        <label class="profile-field profile-slug">
            <span class="profile-field-label">
                ${t('persona.your-name-on-this-node', 'your name on this node')}
                <small>${t('persona.slug-hint', 'your @name here')}</small>
            </span>
            <span class="profile-slug-row">
                <span class="profile-slug-at">@</span>
                <input
                    class="profile-slug-input jag-field"
                    type="text"
                    maxlength="32"
                    placeholder=${t('persona.a-name', 'a-name')}
                    value=${draft}
                    onInput=${(e) => setDraft(e.currentTarget.value)}
                    onKeyDown=${(e) => e.key === 'Enter' && !same && claim()}
                />
                <button class="profile-save" disabled=${busy || same} onClick=${claim}>
                    ${held.slug ? t('persona.change', 'change') : t('persona.claim', 'claim')}
                </button>
            </span>
            ${
                held.last &&
                html`<small class="profile-slug-last">${t('persona.also-answers-to', 'also @{last}', { last: held.last })}</small>`
            }
            ${note && html`<span class="profile-flash">${note}</span>`}
        </label>
    `;
};

/// Your web address (plans/CUSTOM_DOMAINS.md, slice 1): a domain of your own, claimed in your profile
/// and proved by a TXT record there that names you back. Until it does, nobody is shown it.
/// A proved domain's serving (plans/CUSTOM_DOMAINS.md, slice 3): whether this node answers it, the
/// record that points it here, and whether it has started answering - which is when it becomes the
/// address the posts are shared under (ruling 7).
const DomainServing = ({ held, busy, onCheck, copy }) => {
    if (!held.serving) {
        const why = !held.custom_domains
            ? t('persona.domain-node-serves-none', 'This node doesn’t serve custom domains.')
            : held.proof !== 'txt'
              ? t(
                    'persona.domain-needs-txt',
                    'A file on your site proves it’s you, which is enough for the ✓. For this node to serve {domain}, add the TXT record too.',
                    { domain: held.domain },
                )
              : t(
                    'persona.domain-not-hosted',
                    'This persona lives on another node, so this one doesn’t serve {domain}.',
                    { domain: held.domain },
                );
        return html`<small class="profile-domain-note">${why}</small>`;
    }
    if (held.served_ms)
        return html`<small class="profile-domain-note">${t('persona.domain-served', 'This node serves {domain}, and your posts are shared at it.', { domain: held.domain })}</small>`;
    // Always a name to point at, never "here" (Curtis, 2026-10-18): a person doesn't know where
    // here is. No name at all is a node with no public address, which nothing can point at.
    if (!held.target)
        return html`<small class="profile-domain-note">${t('persona.domain-no-target', 'This node has no public address yet, so there is nothing to point {domain} at.', { domain: held.domain })}</small>`;
    return html`<div class="profile-domain-record">
        <small>
            ${t(
                'persona.domain-point-at',
                'For this node to serve {domain}, add this record where your domain keeps its DNS. Once it answers, your posts are shared at it.',
                { domain: held.domain },
            )}
        </small>
        ${html`<span class="profile-domain-line">
                    <span class="persona-address-label">${t('persona.domain-record-name', 'name')}</span>
                    <code>${held.domain}</code>
                </span>
                <span class="profile-domain-line">
                    <span class="persona-address-label">${t('persona.domain-record-type', 'type')}</span>
                    <code>CNAME</code>
                </span>
                <span class="profile-domain-line">
                    <span class="persona-address-label">${t('persona.domain-record-value', 'value')}</span>
                    <code>${held.target}</code>
                    <button class="persona-address-copy" onClick=${() => copy(held.target)}>${t('person.copy', 'copy')}</button>
                </span>
                <small>${t('persona.domain-flatten', 'A domain with nothing before it, like example.com, needs a DNS provider that can flatten a CNAME.')}</small>
                <small>${t('persona.domain-operator-too', 'Whoever runs this node may need to add {domain} at their end as well.', { domain: held.domain })}</small>`}
        <button class="profile-save" disabled=${busy} onClick=${onCheck}>
            ${busy ? t('persona.checking', 'checking…') : t('persona.check-now', 'check now')}
        </button>
    </div>`;
};

const DomainClaim = ({ root }) => {
    const [held, setHeld] = useState(null); // the door's answer
    const [draft, setDraft] = useState('');
    const [busy, setBusy] = useState(false);
    const [note, setNote] = useState(null);
    const answered = (r) => {
        setHeld(r);
        setDraft(r.domain || '');
        ownDomainAnswered(root, r);
    };
    useEffect(() => {
        if (!root) return undefined;
        let live = true;
        api(`/api/identity/${root}/domain`)
            .then((r) => live && answered(r))
            .catch(() => {});
        return () => {
            live = false;
        };
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [root]);
    // `checked`: say what a check found when it found nothing new, or a press looks like no press.
    const ask = async (path, init, checked) => {
        setBusy(true);
        setNote(null);
        try {
            const r = await api(path, init);
            answered(r);
            if (checked && r.domain && r.state !== 'verified')
                setNote(
                    t(
                        'persona.domain-not-yet',
                        'We checked just now, and {name} has no record naming you yet. A new record can take a while to spread.',
                        { name: r.record_name },
                    ),
                );
            else if (checked && r.serving && !r.served_ms)
                setNote(
                    t(
                        'persona.domain-not-answering',
                        'We checked just now, and {domain} doesn’t answer as this node yet. Its record may still be spreading, or whatever is in front of this node may not know {domain} yet.',
                        { domain: r.domain },
                    ),
                );
        } catch (e) {
            setNote(e.message || t('persona.that-domain-did-not-take', 'that domain did not take'));
        }
        setBusy(false);
    };
    const claim = () =>
        ask(`/api/identity/${root}/domain`, {
            method: 'PUT',
            body: JSON.stringify({ domain: draft }),
        });
    const check = () => ask(`/api/identity/${root}/domain/check`, { method: 'POST' }, true);
    if (!held) return null;
    const same = (draft || '').trim().toLowerCase() === (held.domain || '');
    const copy = (text) => writeClipboard(text).catch(() => {});
    return html`
        <div class="profile-field profile-domain">
            <span class="profile-field-label">
                ${t('persona.your-web-address', 'your web address')}
                <small>${t('persona.domain-hint', 'a domain of your own, like example.com')}</small>
            </span>
            <span class="profile-slug-row">
                <input
                    class="profile-slug-input jag-field"
                    type="text"
                    maxlength="253"
                    placeholder=${t('persona.domain-placeholder', 'example.com')}
                    value=${draft}
                    onInput=${(e) => setDraft(e.currentTarget.value)}
                    onKeyDown=${(e) => e.key === 'Enter' && !same && claim()}
                />
                <button class="profile-save" disabled=${busy || same} onClick=${claim}>
                    ${held.domain && !draft.trim() ? t('persona.remove', 'remove') : t('persona.claim', 'claim')}
                </button>
            </span>
            ${
                !held.domain &&
                html`<small class="profile-domain-note">${t('persona.domain-is-public', 'Your domain is public, so anyone can see that it is yours and look up who registered it.')}</small>`
            }
            ${
                held.state === 'verified' &&
                html`<small class="profile-domain-note">${t('persona.domain-proved', '{domain} says this is you ✓', { domain: held.domain })}</small>`
            }
            ${
                /* A verified domain is anyone's; serving it is the node's administrators' add-on,
                for now (2026-10-20). */ ''
            }
            ${held.state === 'verified' && held.may_serve && html`<${DomainServing} held=${held} busy=${busy} onCheck=${check} copy=${copy} />`}
            ${
                held.domain &&
                held.state !== 'verified' &&
                html`<div class="profile-domain-record">
                    <small>
                        ${
                            held.state === 'lapsed'
                                ? t(
                                      'persona.domain-lapsed',
                                      '{domain} has stopped saying this is you. Its record is gone, or names someone else.',
                                      { domain: held.domain },
                                  )
                                : t(
                                      'persona.domain-add-record',
                                      'Nobody is shown it until {domain} says this is you. Add this record where your domain keeps its DNS, then check:',
                                      { domain: held.domain },
                                  )
                        }
                    </small>
                    <span class="profile-domain-line">
                        <span class="persona-address-label">${t('persona.domain-record-name', 'name')}</span>
                        <code>${held.record_name}</code>
                        <button class="persona-address-copy" onClick=${() => copy(held.record_name)}>${t('person.copy', 'copy')}</button>
                    </span>
                    <span class="profile-domain-line">
                        <span class="persona-address-label">${t('persona.domain-record-type', 'type')}</span>
                        <code>TXT</code>
                    </span>
                    <span class="profile-domain-line">
                        <span class="persona-address-label">${t('persona.domain-record-value', 'value')}</span>
                        <code>${held.record_value}</code>
                        <button class="persona-address-copy" onClick=${() => copy(held.record_value)}>${t('person.copy', 'copy')}</button>
                    </span>
                    <button class="profile-save" disabled=${busy} onClick=${check}>
                        ${busy ? t('persona.checking', 'checking…') : t('persona.check-now', 'check now')}
                    </button>
                </div>`
            }
            ${note && html`<span class="profile-flash">${note}</span>`}
        </div>
    `;
};

/// Your personas (Curtis, 2026-09-17): every persona this account carries on this node, the
/// one this browser is using marked; switch to another, make a new one, or bring one here
/// from another computer. Switching is a per-browser choice; each persona is its own, whole.
export const Personas = ({ persona, current }) => {
    const loc = useLocation();
    const [names, setNames] = useState({});
    const [busy, setBusy] = useState(false);
    const list = persona.personas || [];
    const roots = list.map((p) => p.root_pubkey).join(',');
    useEffect(() => {
        persona.refreshPersonas();
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);
    useEffect(() => {
        let live = true;
        Promise.all(
            list.map(async (p) => {
                try {
                    const profile = await api(`/api/identity/${p.root_pubkey}/profile`);
                    return [
                        p.root_pubkey,
                        (profile.find((f) => f.field === 'name') || {}).value || '',
                    ];
                } catch {
                    return [p.root_pubkey, ''];
                }
            }),
        ).then((pairs) => live && setNames(Object.fromEntries(pairs)));
        return () => {
            live = false;
        };
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [roots]);
    const run = (fn) => async () => {
        setBusy(true);
        try {
            await fn();
        } finally {
            setBusy(false);
        }
    };
    return html`
        <div class="persona-page">
            <div class="persona-page-head">
                <h1 class="persona-page-title">${t('persona.your-personas', 'your personas')}</h1>
                <p class="persona-page-sub">${t('persona.personas-hint', 'each has its own name, pages and people')}</p>
            </div>
            <div class="persona-list">
                ${list.map((p) => {
                    const mine = current && current.root === p.root_pubkey;
                    const words = speakable(p.root_pubkey).split('-').slice(0, 2).join('-');
                    return html`<div class=${mine ? 'persona-row jag-line persona-row-current' : 'persona-row jag-line'} key=${p.root_pubkey}>
                        <span class="persona-chip" style="background: hsl(${personaHue(p.root_pubkey)}, 60%, 55%)"></span>
                        <span class="persona-row-words">
                            <strong>${names[p.root_pubkey] || words}</strong>
                            <small>${words}${p.standing !== 'active' ? ` · ${p.standing}` : ''}</small>
                        </span>
                        ${
                            mine
                                ? html`<span class="persona-row-mark">${t('persona.this-browser', 'this browser')}</span>`
                                : html`<button
                                  class="persona-row-switch jag-line"
                                  disabled=${busy || p.standing !== 'active'}
                                  onClick=${run(() => persona.switchTo(p.root_pubkey).then(() => loc.route(LAUNCHER)))}
                              >${t('persona.switch', 'switch')}</button>`
                        }
                    </div>`;
                })}
            </div>
            <div class="persona-list-actions">
                <button class="welcome-go" disabled=${busy} onClick=${run(persona.create)}>
                    ${t('persona.make-a-new-persona', 'make a new persona')}
                </button>
                <button class="skip-link" disabled=${busy} onClick=${run(persona.startJoin)}>
                    ${t('persona.bring-a-persona-here-from', 'bring a persona here from another computer')}
                </button>
            </div>
            ${persona.error && html`<p class="form-error">${persona.error}</p>`}
        </div>
    `;
};
