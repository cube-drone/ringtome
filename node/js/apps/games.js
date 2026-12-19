// hrseGames (Curtis, 2026-11-13): games to play. The app is a list of them, laid out as Settings
// lists its pages (persona.js `SettingsList`), and each game is a page of its own beneath it:
// `/ringtome/games/<game>`. One game so far, Wordaga, whose rules are pure/wordagagame.js.
import { h } from 'preact';
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import htm from 'htm';

import { Icons } from '../icons.js';
import { gamesHref } from '../links.js';
import { t } from '../i18n.js';
import { playSound, preloadSounds, setSoundOn, useSoundOn } from '../sound.js';
import { api } from '../net.js';
import { toast } from '../toasts.js';
import { useAbolished, useUnlocked } from '../unlocks.js';
import { publishTo } from '../doc/publish.js';
import { noteWordagaWon, streakTimes, wordagaDate, WON_CLASS } from '../doc/wordagacard.js';
import { FEED_STYLE } from '../pure/feed.js';
import { formatHorseBucks } from '../pure/horsebucks.js';
import {
    wordOfDay,
    wordagaDay,
    wordagaPays,
    wordagaPrize,
    wordagaRecord,
    wordagaStreak,
    wordagaRecords,
    wordagaShareSource,
    untilNextWord,
} from '../pure/wordaga.js';
import {
    abilitiesOf,
    dailySpecials,
    passPays,
    GAMBLE_PAYS,
    MOST_HAND,
    FEWEST_DICE,
    VOWEL_TOTAL,
    LETTERS,
    UNLIKELY,
    can,
    guess,
    guessing,
    pass,
    SKIPPED,
    standing,
    newGame,
    play,
    priceOf,
    reveal,
    shown,
    targets,
} from '../pure/wordagagame.js';
import { WORDS } from '../pure/words.js';

const html = htm.bind(h);

/// The games, in the order the list shows them: the page's name under `/ringtome/games/`, the
/// glyph, and what the row says. Functions, so the words are read in the reader's language.
const GAMES = [
    {
        id: 'wordaga',
        icon: Icons.wordaga,
        name: () => t('games.wordaga', 'Wordaga'),
        blurb: () => t('games.wordaga-blurb', "guess today's word, with dice!"),
    },
];

export const GamesApp = () => html`<div class="persona-page">
    <div class="persona-page-head">
        <h1 class="persona-page-title">${t('games.title', 'games')}</h1>
    </div>
    <nav class="persona-menu">
        ${GAMES.map(
            (game) => html`<a key=${game.id} class="persona-menu-item" href=${gamesHref(game.id)}>
                <span class="persona-menu-icon"><${game.icon} /></span>
                <span class="persona-menu-label">
                    <strong>${game.name()}</strong>
                    <small>${game.blurb()}</small>
                </span>
            </a>`,
        )}
    </nav>
</div>`;

/// The day's number (pure/wordaga.js), kept current: a page left open over @000 turns to the next
/// word by itself.
const useWordagaDay = () => {
    const [day, setDay] = useState(() => wordagaDay(Date.now()));
    useEffect(() => {
        // A hair past the turn, so a timer that fires early still lands in the new day.
        const timer = setTimeout(
            () => setDay(wordagaDay(Date.now())),
            untilNextWord(Date.now()) + 50,
        );
        return () => clearTimeout(timer);
    }, [day]);
    return day;
};

/// What each ability is called, and what it asks for, in the order pure/wordagagame.js lists them.
const ABILITY_WORDS = {
    earn: () => [
        t('games.ability-earn', 'take money'),
        t('games.needs-earn', 'any dice: a 1-2 pays one, a 3-4 pays two, a 5-6 pays three'),
    ],
    reroll: () => [
        t('games.ability-reroll-many', 'roll other dice again'),
        t('games.needs-die-many', 'any die, spent to roll as many of the others as you like'),
    ],
    'rule-out': () => [
        t('games.ability-rule-out', 'rule out a letter'),
        t('games.needs-one', 'a 1'),
    ],
    seven: () => [
        t('games.ability-seven-paid', 'roll these again'),
        t('games.needs-seven-paid', 'dice that total 7: the dice are not spent'),
    ],
    unlikely: () => [
        t('games.ability-unlikely', 'test an unlikely consonant'),
        t('games.needs-pair-unlikely', 'a pair: {letters}', {
            letters: [...UNLIKELY].join(' ').toUpperCase(),
        }),
    ],
    'buy-die': () => [
        t('games.ability-buy-die', 'buy another die'),
        t('games.needs-pair-paid', 'a pair'),
    ],
    'consonant-run': () => [
        t('games.ability-consonant', 'test a consonant'),
        t('games.needs-run-paid', 'a run of three'),
    ],
    'consonant-pair': () => [
        t('games.ability-consonant', 'test a consonant'),
        t('games.needs-pair-paid', 'a pair'),
    ],
    'reveal-one': () => [
        t('games.ability-reveal-one', 'reveal a blank of your choosing'),
        t('games.needs-four', 'four of a kind'),
    ],
    'reveal-three': () => [
        t('games.ability-reveal-three', 'reveal three blanks of your choosing'),
        t('games.needs-five', 'five of a kind'),
    ],
    win: () => [t('games.ability-win', 'win'), t('games.needs-six', 'six of a kind')],
    'test-vowel': () => [
        t('games.ability-test-vowel', 'test a vowel'),
        t('games.needs-three', 'three of a kind'),
    ],
    'vowel-paid': () => [
        t('games.ability-test-vowel', 'test a vowel'),
        t('games.needs-paid-only', 'no dice'),
    ],
    // The daily specials (pure/wordagagame.js `SPECIALS`).
    'run-die': () => [
        t('games.ability-run-die', 'add a die'),
        t('games.needs-run-four', 'a run of four'),
    ],
    'temp-dice': () => [
        t('games.ability-temp-dice', 'two more dice, for this round'),
        t('games.needs-two-temp', 'a 2: up to {most} dice in a round', { most: MOST_HAND }),
    ],
    'pass-bonus': () => [
        t('games.ability-pass-bonus', 'skipping pays one more'),
        t('games.needs-three-die', 'a 3: for the rest of the game'),
    ],
    gamble: () => [
        t('games.ability-gamble', 'win {n}, or nothing', { n: GAMBLE_PAYS }),
        t('games.needs-three', 'three of a kind'),
    ],
    'name-one': () => [
        t('games.ability-name', 'test {letters}', { letters: 'O, N or E' }),
        t('games.needs-snake-eyes', 'snake eyes'),
    ],
    'name-two': () => [
        t('games.ability-name', 'test {letters}', { letters: 'T, W or O' }),
        t('games.needs-pair-of-twos', 'a pair of twos'),
    ],
    'name-three': () => [
        t('games.ability-name', 'test {letters}', { letters: 'T, H, R or E' }),
        t('games.needs-pair-of-threes', 'a pair of threes'),
    ],
    'name-four': () => [
        t('games.ability-name', 'test {letters}', { letters: 'F, O, U or R' }),
        t('games.needs-pair-of-fours', 'a pair of fours'),
    ],
    'name-five': () => [
        t('games.ability-name', 'test {letters}', { letters: 'F, I, V or E' }),
        t('games.needs-pair-of-fives', 'a pair of fives'),
    ],
    'name-six': () => [
        t('games.ability-name', 'test {letters}', { letters: 'S, I or X' }),
        t('games.needs-boxcars', 'boxcars'),
    ],
    'consonant-ten': () => [
        t('games.ability-consonant', 'test a consonant'),
        t('games.needs-ten', 'dice that total exactly 10'),
    ],
    'vowel-total': () => [
        t('games.ability-test-vowel', 'test a vowel'),
        t('games.needs-total', 'dice that total {n} or more', { n: VOWEL_TOTAL }),
    ],
    'all-sixes': () => [
        t('games.ability-all-sixes', 'turn every other die to a six'),
        t('games.needs-pair-of-twos', 'a pair of twos'),
    ],
    'count-vowels': () => [
        t('games.ability-count-vowels', 'learn how many vowels the word has'),
        t('games.needs-five-die', 'a 5'),
    ],
    'has-repeats': () => [
        t('games.ability-has-repeats', 'learn whether any letter repeats'),
        t('games.needs-four-die', 'a 4'),
    ],
    nudge: () => [
        t('games.ability-nudge', 'nudge another die up or down by one'),
        t('games.needs-two-die', 'a 2'),
    ],
    split: () => [
        t('games.ability-split', 'split it into two 3s'),
        t('games.needs-six-split', 'a 6: the second 3 is for this round only'),
    ],
    'destroy-die': () => [
        t('games.ability-destroy-rule-out', 'destroy this die to rule out a vowel'),
        t('games.needs-destroy', 'any die of your own, gone for good: you keep at least {n}', {
            n: FEWEST_DICE,
        }),
    ],
};

/// What a special told of the word as a whole (pure/wordagagame.js `facts`), in a sentence each.
const vowelsWords = (n) =>
    n === 1
        ? t('games.one-vowel', 'the word has 1 vowel.')
        : t('games.n-vowels', 'the word has {n} vowels.', { n });
const repeatsWords = (repeats) =>
    repeats
        ? t('games.a-letter-repeats', 'a letter is in the word more than once.')
        : t('games.no-letter-repeats', 'no letter is in the word twice.');

/// What the last move did, in a sentence.
const lastWords = (last) => {
    if (!last)
        return t(
            'games.wordaga-start',
            'guess the word by picking dice, then choosing what to spend them on.',
        );
    const letter = last.letter?.toUpperCase();
    // A reveal bought and not yet spent: the board says what to do, with how many are owed.
    if (last.ability === 'reveal-one' || last.ability === 'reveal-three') return '';
    if (last.ability === 'gamble')
        return last.gained
            ? t('games.gamble-won', 'it came up: money taken, {n}.', { n: last.gained })
            : t('games.gamble-lost', 'it came up nothing.');
    if (last.ability === 'temp-dice') return t('games.lent-dice', 'more dice, for this round.');
    if (last.ability === 'count-vowels') return vowelsWords(last.count);
    if (last.ability === 'has-repeats') return repeatsWords(last.repeats);
    if (last.ability === 'nudge') return t('games.nudged', 'nudged.');
    if (last.ability === 'split') return t('games.split', 'a 6, split into two 3s.');
    if (last.ability === 'pass-bonus') return t('games.pass-raised', 'skipping pays one more now.');
    if (last.ability === 'all-sixes') return t('games.turned-to-sixes', 'sixes, all of them.');
    if (last.ability === 'run-die') return t('games.bought-die', 'a new die, yours to keep.');
    // Only a wrong guess is spoken of: a won game shows its own page, and not this line.
    if (last.ability === 'guess')
        return t('games.guess-wrong', '"{said}" is not the word.', { said: last.said });
    if (letter)
        return last.hit
            ? t('games.letter-in', '{letter} is in the word.', { letter })
            : t('games.letter-out', '{letter} is not in the word.', { letter });
    if (last.ability === 'earn') return t('games.earned', 'money taken: {n}.', { n: last.gained });
    if (last.ability === 'pass')
        return t('games.passed', 'no guess this time. money taken: {n}.', { n: last.gained });
    if (last.ability === 'buy-die') return t('games.bought-die', 'a new die, yours to keep.');
    return t('games.rolled-again', 'rolled again.');
};

/// A die as a cube: six faces standing in real space, the browser doing the perspective. Where each
/// face stands on the cube, and the turn of the whole cube that brings each to the front.
const FACE_AT = {
    1: '',
    2: 'rotateY(90deg)',
    3: 'rotateX(90deg)',
    4: 'rotateX(-90deg)',
    5: 'rotateY(-90deg)',
    6: 'rotateY(180deg)',
};
const TURN_TO = { 1: [0, 0], 2: [0, -90], 3: [-90, 0], 4: [90, 0], 5: [0, 90], 6: [0, 180] };
const turned = ([x, y]) => `rotateX(${x}deg) rotateY(${y}deg)`;
/// Which of a face's nine places hold a pip, row by row.
const PIPS = {
    1: [4],
    2: [0, 8],
    3: [0, 4, 8],
    4: [0, 2, 6, 8],
    5: [0, 2, 4, 6, 8],
    6: [0, 2, 3, 5, 6, 8],
};
const NINE = [0, 1, 2, 3, 4, 5, 6, 7, 8];

/// The dice each ability takes, drawn on its card: a number is a die-shaped hole holding that many
/// faint pips (0 is any die), anything else is a sign set between the holes. `=` between holes says
/// the dice match; the run's pips are one example of three in a row.
const same = (n) => Array.from({ length: n * 2 - 1 }, (_, i) => (i % 2 ? '=' : 0));
const WANTS = {
    earn: [0],
    reroll: [0],
    'rule-out': [1],
    seven: [0, '+', 0, '= 7'],
    unlikely: same(2),
    'buy-die': same(2),
    'consonant-pair': same(2),
    'consonant-run': [2, 3, 4],
    'test-vowel': same(3),
    'reveal-one': same(4),
    'reveal-three': same(5),
    win: same(6),
    // The daily specials: a pair of one number shows its pips; the run's are one example.
    'run-die': [1, 2, 3, 4],
    'temp-dice': [2],
    'pass-bonus': [3],
    gamble: same(3),
    'name-one': [1, '=', 1],
    'name-two': [2, '=', 2],
    'name-three': [3, '=', 3],
    'name-four': [4, '=', 4],
    'name-five': [5, '=', 5],
    'name-six': [6, '=', 6],
    'consonant-ten': [0, '+', 0, '= 10'],
    'vowel-total': [0, '+', 0, `≥ ${VOWEL_TOTAL}`],
    'all-sixes': [2, '=', 2],
    'destroy-die': [0],
    'count-vowels': [5],
    'has-repeats': [4],
    nudge: [2],
    split: [6],
};

/// Whether an ability's dice are too many to draw at full size on half the board's width: more
/// than three holes.
const isWide = (id) =>
    !!WANTS[id] && WANTS[id].filter((want) => typeof want === 'number').length > 3;

/// That picture: for the eye only - the line under it says the same in words.
const Wants = ({ id }) =>
    WANTS[id] &&
    html`<span class="wordaga-wants" aria-hidden="true">
        ${WANTS[id].map((want, i) =>
            typeof want === 'number'
                ? html`<span key=${i} class="wordaga-hole">
                      ${NINE.map((place) =>
                          want && PIPS[want].includes(place)
                              ? html`<i key=${place} class="wordaga-hole-pip"></i>`
                              : html`<i key=${place}></i>`,
                      )}
                  </span>`
                : html`<span key=${i} class="wordaga-sign">${want}</span>`,
        )}
    </span>`;

/// What a throw sounds like (sound.js): several dice at once, or one die alone.
const DICE_SOUNDS = ['dice-throw-1', 'dice-throw-2', 'dice-throw-3'];
const DIE_SOUNDS = ['die-throw-1', 'die-throw-2', 'die-throw-3', 'die-throw-4'];
/// A die picked up, and an ability's card put down.
const GRAB_SOUNDS = ['dice-grab-1', 'dice-grab-2'];
const CARD_SOUNDS = ['card-place-1', 'card-place-2', 'card-place-3', 'card-place-4'];
/// How a move came out: a letter found, the word won, a wrong word guessed, a letter tested and
/// not there.
const FOUND_SOUNDS = ['confirmation_001', 'confirmation_002', 'confirmation_003'];
const WON_SOUNDS = ['confirmation_004'];
const WRONG_WORD_SOUNDS = ['question_001'];
const WRONG_LETTER_SOUNDS = ['question_002'];
/// The sound of what `next` did to `game`, or none: ruling a letter out is no test, and says
/// nothing.
const outcomeSounds = (game, next) => {
    const last = next.last ?? {};
    if (next.won && !game.won) return WON_SOUNDS;
    if (last.ability === 'guess') return last.hit ? null : WRONG_WORD_SOUNDS;
    if (!last.letter || last.ability === 'rule-out' || last.ability === 'destroy-die') return null;
    return last.hit ? FOUND_SOUNDS : WRONG_LETTER_SOUNDS;
};
/// Money changing hands.
const CHIP_SOUNDS = [1, 2, 3, 4, 5, 6].map((n) => `chips-handle-${n}`);
/// How long after a move its money is heard (ms): behind the card's own sound, not on top of it.
const CHIPS_AFTER = 350;
/// A miss as the list writes it: the word guessed, or "skip" for a cycle whose guess was given up
/// (Curtis, 2026-11-21) - one entry a cycle, so the list still says how far in the game is.
const missWord = (miss) => (miss === SKIPPED ? t('games.skipped', 'skip') : miss);

/// A miss's colour by the cycle it was made in, against par (pure/wordagagame.js `standing`):
/// green through the sixth, plain for the two after, red from there (games.css).
const MISS_CLASS = {
    under: 'wordaga-miss-under',
    par: 'wordaga-miss-par',
    over: 'wordaga-miss-over',
};

/// How long a change to the money stays written beside it (ms): the length of its fade in games.css.
const CHANGE_SHOWN = 2600;

/// The money in hand, top left. When it changes it shakes, the change is written near it for a
/// few seconds - `+2`, `-4`, a short way off above it at an angle of its own - and chips are heard.
/// A game picked up from storage starts with what it had and says nothing.
const Money = ({ amount }) => {
    const total = useRef(null);
    const before = useRef(amount);
    const timers = useRef(new Set());
    const [changes, setChanges] = useState([]);
    const later = (fn, ms) => {
        const timer = setTimeout(() => {
            timers.current.delete(timer);
            fn();
        }, ms);
        timers.current.add(timer);
    };
    useEffect(() => {
        const pending = timers.current;
        return () => pending.forEach(clearTimeout);
    }, []);
    useEffect(() => {
        const by = amount - before.current;
        before.current = amount;
        if (!by) return;
        // Up and mostly to the right - the total sits against the board's left edge: 25 to 100
        // degrees from the horizontal, 1.7rem out.
        const angle = ((25 + Math.random() * 75) * Math.PI) / 180;
        const change = {
            id: `${Date.now()}-${Math.random()}`,
            by,
            dx: (Math.cos(angle) * 1.7).toFixed(2),
            dy: (-Math.sin(angle) * 1.7).toFixed(2),
        };
        setChanges((now) => [...now, change]);
        later(() => setChanges((now) => now.filter((c) => c.id !== change.id)), CHANGE_SHOWN);
        later(() => playSound(CHIP_SOUNDS), CHIPS_AFTER);
        if (
            total.current?.animate &&
            !window.matchMedia?.('(prefers-reduced-motion: reduce)').matches
        )
            total.current.animate(
                [0, -3, 3, -2, 2, -1, 0].map((x) => ({ transform: `translateX(${x}px)` })),
                { duration: 380, easing: 'ease-out' },
            );
    }, [amount]);
    return html`<span class="wordaga-money-place">
        <span
            ref=${total}
            class="wordaga-money"
            role="img"
            aria-label=${t('games.money-n', 'money: {n}', { n: amount })}
        >
            <${Icons.money} /> ${amount}
        </span>
        ${changes.map(
            (change) =>
                html`<span
                    key=${change.id}
                    class=${change.by > 0 ? 'wordaga-change gain' : 'wordaga-change'}
                    style=${`--dx: ${change.dx}rem; --dy: ${change.dy}rem`}
                    aria-hidden="true"
                >
                    ${change.by > 0 ? `+${change.by}` : `\u2212${-change.by}`}
                </span>`,
        )}
    </span>`;
};

/// One die in the bar. It rests with its number to the front; when a throw newer than `quiet` puts
/// it there it tumbles to that number - the number was settled before it moved, the tumble is only
/// the telling. A whole hand thrown spills in from the left, one die after another; a die thrown
/// again where it lies (`lone`) hops. The turns and the pace vary from die to die, by the throw's
/// number and the die's place, so a game drawn again tumbles the same.
const Die = ({ die, index, lone, quiet, state, disabled, pressed, onClick }) => {
    const button = useRef(null);
    const cube = useRef(null);
    useLayoutEffect(() => {
        if (!(die.thrown > quiet) || !cube.current?.animate) return;
        if (window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) return;
        const [x, y] = TURN_TO[die.pips];
        const mix = (die.thrown * 7 + index * 13) % 6;
        const from = [x + 360 * (1 + (mix % 2)), y - 360 * (1 + ((mix >> 1) % 3))];
        const timing = {
            duration: 620 + mix * 40,
            delay: lone ? 0 : index * 55,
            easing: 'cubic-bezier(0.15, 0.6, 0.25, 1)',
            fill: 'backwards',
        };
        cube.current.animate([{ transform: turned(from) }, { transform: turned([x, y]) }], timing);
        button.current.animate(
            lone
                ? [
                      { transform: 'translateY(0)' },
                      { transform: 'translateY(-0.45rem)', offset: 0.35 },
                      { transform: 'translateY(0)' },
                  ]
                : [
                      { transform: 'translateX(-24rem)' },
                      { transform: 'translateX(0.4rem)', offset: 0.75 },
                      { transform: 'translateX(0)' },
                  ],
            timing,
        );
        // Only a new throw tumbles: the pips, the place and the rest are read as they stand then.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [die.thrown]);
    return html`<button
        ref=${button}
        type="button"
        class=${state ? `wordaga-die ${state}` : 'wordaga-die'}
        disabled=${disabled}
        aria-pressed=${pressed}
        aria-label=${t('games.die-showing', 'a die showing {n}', { n: die.pips })}
        onClick=${onClick}
    >
        <span class="wordaga-die-seat" aria-hidden="true">
            <span ref=${cube} class="wordaga-cube" style=${`transform: ${turned(TURN_TO[die.pips])}`}>
                ${[1, 2, 3, 4, 5, 6].map(
                    (face) =>
                        html`<span
                            key=${face}
                            class="wordaga-face"
                            style=${`transform: ${FACE_AT[face]} translateZ(var(--half))`}
                        >
                            ${NINE.map((place) =>
                                PIPS[face].includes(place)
                                    ? html`<i key=${place} class="wordaga-pip"></i>`
                                    : html`<i key=${place}></i>`,
                            )}
                        </span>`,
                )}
            </span>
        </span>
    </button>`;
};

/// The one line that tells the player things: what the last move did, and what to do next. It
/// jiggles whenever `mark` changes, so a new instruction is seen. `children` is a button the
/// instruction needs (the roll).
const Telling = ({ words, mark, children }) => {
    const line = useRef(null);
    const first = useRef(true);
    useEffect(() => {
        if (first.current) {
            first.current = false;
            return;
        }
        if (
            line.current?.animate &&
            !window.matchMedia?.('(prefers-reduced-motion: reduce)').matches
        )
            line.current.animate(
                [0, -1.5, 1.5, -1, 1, 0].map((deg) => ({ transform: `rotate(${deg}deg)` })),
                { duration: 420, easing: 'ease-out' },
            );
    }, [mark]);
    return html`<p ref=${line} class="wordaga-last" role="status">${words} ${children}</p>`;
};

/// Today's game, kept on this device so a refresh picks it up where it was, and so the day's game
/// is played once. A kept game for another day, or another word, is nobody's. Kept per persona
/// (POLISH_AUDIT item 15, 2026-12-17: one browser's second persona opened the first one's board):
/// `{ day, games: { [root]: game } }` under the key it always had. A game kept before that, as
/// `{ day, game }`, is whoever opens it first today; the next keep writes the new shape.
const KEPT = 'wordaga-today';
const readKept = () => {
    try {
        return JSON.parse(localStorage.getItem(KEPT));
    } catch {
        return null;
    }
};
const keptGame = (day, word, root) => {
    const kept = readKept();
    if (!kept || kept.day !== day) return null;
    const game = kept.games ? kept.games[root || ''] : kept.game;
    return game?.word === word ? game : null;
};
const keepGame = (day, game, root) => {
    const kept = readKept();
    const games = kept && kept.day === day && kept.games ? kept.games : {};
    try {
        localStorage.setItem(
            KEPT,
            JSON.stringify({ day, games: { ...games, [root || '']: game } }),
        );
    } catch {
        /* no storage, or full: the game lives for the page */
    }
};

/// The private register that remembers which days' scores were shared: the day's number -> the
/// post. Its own register, not a field of the day's record: writing that again would stamp it
/// anew, and the bank reads the stamp (bank.rs `wordaga_won`).
const SHARES = 'wordaga-shares';
/// What every shared score is tagged, and so how the feed finds games posts.
const SHARE_TAGS = ['gaming', 'wordaga'];

/// "share": today's score, published to this persona's public feed as a post like any other -
/// followers see it, anyone may reply. What goes is the score's card (doc/wordagacard.js): the
/// attempts, the streak, the earnings and the word's length, never the word or the guesses.
/// Once shared the button stays, spent: "Shared!". Public posting is an unlock (`social`); a
/// persona without it has no button.
const Share = ({ root, day, score, streak, earned, length }) => {
    const social = useUnlocked(root, 'social');
    // null until the register has been read: a score is not offered twice on a guess.
    const [shared, setShared] = useState(null);
    const [busy, setBusy] = useState(false);
    useEffect(() => {
        setShared(null);
        if (!root) return undefined;
        let live = true;
        api(`/api/identity/${root}/private/kv/${SHARES}`)
            .then((r) => live && setShared((r.values || []).some((v) => Number(v.key) === day)))
            .catch(() => {
                /* unread: the button stays shut this visit */
            });
        return () => {
            live = false;
        };
    }, [root, day]);
    if (!root || !social) return null;
    const onShare = async () => {
        setBusy(true);
        try {
            const won =
                score === 1
                    ? t('games.share-in-one', 'Wordaga: got it in one attempt.')
                    : t('games.share-in-n', 'Wordaga: got it in {n} attempts.', { n: score });
            const line =
                streak > 0
                    ? t('games.share-streak', '{won} {n} day streak!', { won, n: streak })
                    : won;
            const made = await api(`/api/identity/${root}/docs`, {
                method: 'POST',
                body: JSON.stringify({
                    title: '',
                    body: wordagaShareSource(
                        { day, attempts: score, streak, earned, length },
                        line,
                    ),
                    format: 'marquee',
                }),
            });
            await api(
                `/api/identity/${root}/docs/${made.doc_id}/buckets/${encodeURIComponent(FEED_STYLE)}`,
                { method: 'PUT' },
            );
            // Tagged before it goes out: publishing restates the draft's tags on the post, and the
            // tags are how a games post is found, since it is an ordinary post by format.
            for (const tag of SHARE_TAGS) {
                await api(
                    `/api/identity/${root}/docs/${made.doc_id}/annotations/tags/${encodeURIComponent(tag)}`,
                    { method: 'PUT' },
                );
            }
            // One publish (doc/publish.js), as the draft stands: public, open to replies.
            const posted = await publishTo(root, made.doc_id, { words: true }, { choice: null });
            setShared(true);
            // Remembered after it is out: a post nobody remembers can be shared twice, which is
            // better than a day marked shared that never was.
            await api(`/api/identity/${root}/private/kv/${SHARES}/${day}`, {
                method: 'PUT',
                body: JSON.stringify({ value: JSON.stringify({ post_id: posted.post_id }) }),
            }).catch(() => {});
        } catch (e) {
            toast(
                t('games.couldnt-share', "couldn't share it: {message}", { message: e.message }),
                { kind: 'error' },
            );
        } finally {
            setBusy(false);
        }
    };
    return html`<button
        class="wordaga-go wordaga-share"
        type="button"
        disabled=${shared !== false || busy}
        onClick=${onShare}
    >
        ${shared ? t('games.shared', 'Shared!') : t('games.share', 'share')}
    </button>`;
};

/// A game that is over: "You got it in 3 attempts!" as its heading, what the day's game earned
/// under that in small print, then the wrong guesses and the word. Nothing to play with is left on
/// it. `paid` is whether this was the day's game; what it earned is not said where the bank is
/// gone (unlocks.js `COMMUNISM`) - there are no HorseBucks to speak of.
const Won = ({ word, misses, score, paid, date, streak = 0, share }) => {
    const abolished = useAbolished();
    const times = streakTimes(streak);
    const earns = paid && !abolished;
    // In the history (a `date`): the day it was in place of the confetti, one heading lower.
    return html`<div class=${`wordaga-victory ${WON_CLASS[standing(score)]}`}><div class="wordaga wordaga-victory-in">
        ${
            date
                ? html`<p class="wordaga-date">${date}</p>`
                : html`<span class="wordaga-confetti" aria-hidden="true"
                      ><${Icons.confetti}
                  /></span>`
        }
        <${date ? 'h3' : 'h2'} class="wordaga-won">
            ${
                score === 1
                    ? t('games.won-in-one', 'You got it in one attempt!')
                    : t('games.won-in-n', 'You got it in {n} attempts!', { n: score })
            }
        <//>
        ${
            streak > 0 &&
            html`<p class="wordaga-streak">
                ${t('games.n-day-streak', '{n} day streak!', { n: streak })}
            </p>`
        }
        ${
            earns &&
            html`<p class="wordaga-earned">
                ${
                    streak > 0
                        ? t(
                              'games.you-earned-streak',
                              'You earned {amount}: {prize} × {times} streak bonus',
                              {
                                  amount: formatHorseBucks(wordagaPays(score, streak)),
                                  prize: formatHorseBucks(wordagaPrize(score) * 100),
                                  times,
                              },
                          )
                        : t('games.you-earned', 'You earned {amount}', {
                              amount: formatHorseBucks(wordagaPrize(score) * 100),
                          })
                }
            </p>`
        }
        ${
            misses.length > 0 &&
            html`<ul class="wordaga-misses" aria-label=${t('games.guessed-wrong', 'not the word')}>
                ${misses.map((miss, i) => html`<li key=${i} class=${MISS_CLASS[standing(i + 1)]}><s>${missWord(miss)}</s></li>`)}
            </ul>`
        }
        <p class="wordaga-word" aria-label=${t('games.the-word', 'the word')}>
            ${[...word].map((letter, i) => html`<span key=${i} class="wordaga-slot">${letter}</span>`)}
        </p>
        ${
            share &&
            html`<${Share}
                root=${share.root}
                day=${share.day}
                score=${score}
                streak=${streak}
                earned=${earns ? wordagaPays(score, streak) : 0}
                length=${word.length}
            />`
        }
    </div></div>`;
};

/// One game on the table. `day` is set for the day's own game, which is kept; a pick-up game has
/// none and lives for the page. `onWon(day, game)` hears of the day's game being won - at the
/// winning move, and again whenever a won game is drawn, so a record that failed to be written
/// gets another go.
const Board = ({ word, seed, day, specials = [], onWon, streak, root }) => {
    // A game picked up from storage lies as it was left: only throws after `quiet` tumble. One
    // kept from before the daily specials is dealt today's as it is picked up.
    const [start] = useState(() => {
        const kept = day !== undefined && keptGame(day, word, root);
        return {
            game: kept ? { specials, ...kept } : newGame(word, seed, specials),
            quiet: kept ? (kept.throws ?? 0) : 0,
        };
    });
    const [game, setGame] = useState(start.game);
    // The specials can arrive after the deal - whether this persona has played before is read off
    // their private chain - and a game without any takes them up then. They only add cards.
    const dealt = specials.join(',');
    useEffect(() => {
        if (!dealt || (game.specials ?? []).length > 0 || game.won) return;
        const next = { ...game, specials: dealt.split(',') };
        setGame(next);
        if (day !== undefined) keepGame(day, next, root);
        // Only when the day's specials are learned: the game is read as it stands then.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [dealt]);
    // The dice picked to spend, and the ability waiting to be pointed at something.
    const [picked, setPicked] = useState([]);
    const [pending, setPending] = useState(null);
    // The dice marked to be rolled again, while 'reroll' is pending.
    const [marked, setMarked] = useState([]);
    const [said, setSaid] = useState('');
    // How many moves this page has seen: the same words said twice are still news.
    const [moves, setMoves] = useState(0);
    const sound = useSoundOn();

    useEffect(
        () =>
            preloadSounds([
                ...DICE_SOUNDS,
                ...DIE_SOUNDS,
                ...GRAB_SOUNDS,
                ...CARD_SOUNDS,
                ...CHIP_SOUNDS,
                ...FOUND_SOUNDS,
                ...WON_SOUNDS,
                ...WRONG_WORD_SOUNDS,
                ...WRONG_LETTER_SOUNDS,
            ]),
        [],
    );
    // A throw is heard as it is seen: only one newer than `quiet`, and by how many dice it threw.
    useEffect(() => {
        if (!(game.throws > start.quiet)) return;
        const thrown = game.hand.filter((die) => die.thrown === game.throws).length;
        playSound(thrown > 1 ? DICE_SOUNDS : DIE_SOUNDS);
        // Only a new throw sounds: the hand is read as it stands then.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [game.throws]);

    useEffect(() => {
        if (game.won && day !== undefined && onWon) onWon(day, game);
        // Only the winning: the game is read as it stands then.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [game.won]);

    const move = (next) => {
        if (!next) return;
        const heard = outcomeSounds(game, next);
        if (heard) playSound(heard);
        setGame(next);
        setMoves((n) => n + 1);
        if (day !== undefined) keepGame(day, next, root);
        setPicked([]);
        setMarked([]);
        setPending(null);
    };
    // A card waiting to be pointed at dice, not at a letter: the reroll, and the nudge.
    const marking = pending === 'reroll' || pending === 'nudge';
    const onDie = (i) => {
        // A die taken up is heard; one put back is not.
        if (!(marking ? marked : picked).includes(i)) playSound(GRAB_SOUNDS);
        // While a die is paying for a reroll, a tap marks another to be rolled again.
        if (pending === 'reroll')
            return setMarked((now) => (now.includes(i) ? now.filter((m) => m !== i) : [...now, i]));
        // While a 2 is paying for a nudge, a tap marks the one die to be nudged.
        if (pending === 'nudge') return setMarked((now) => (now.includes(i) ? [] : [i]));
        setPending(null);
        setPicked((now) => (now.includes(i) ? now.filter((p) => p !== i) : [...now, i]));
    };
    const onAbility = (a) => {
        setMarked([]);
        const next = a.target ? null : play(game, a.id, picked);
        // The card is heard, unless it throws dice: then the throw is the sound.
        if (a.target || (next && next.throws === game.throws)) playSound(CARD_SOUNDS);
        if (a.target) setPending(pending === a.id ? null : a.id);
        else move(next);
    };
    const onGuess = (e) => {
        e.preventDefault();
        const next = guess(game, said);
        if (next) setSaid('');
        move(next);
    };

    const open = pending && !marking ? targets(game, pending) : [];
    // The die a nudge is pointed at, and which ways it may go.
    const nudged = pending === 'nudge' && marked.length === 1 ? game.hand[marked[0]] : null;
    const told = game.facts ?? {};
    const atGuess = guessing(game);
    if (game.won)
        return html`<${Won}
            word=${game.word}
            misses=${game.misses}
            score=${game.cycle}
            paid=${day !== undefined}
            streak=${day !== undefined ? streak : 0}
            share=${day !== undefined && root ? { root, day } : null}
        />`;
    const owed = game.reveals ?? 0;
    // What to do next, where a move is half made: a card waiting to be pointed at something, or
    // reveals still to be spent. It follows what the last move did, except while a card waits -
    // then the last move is old news.
    const todo =
        pending === 'reroll'
            ? t('games.pick-dice', 'now pick the dice to roll again.')
            : pending === 'nudge'
              ? t('games.pick-a-die', 'now pick a die, and which way to nudge it.')
              : pending
                ? t('games.pick-a-letter', 'now pick a letter.')
                : owed > 0
                  ? t('games.reveals-owed', 'pick a blank in the word to reveal ({n} to pick).', {
                        n: owed,
                    })
                  : '';
    const telling = pending ? todo : [lastWords(game.last), todo].filter(Boolean).join(' ');
    return html`<div class="wordaga">
        <p class="wordaga-stats">
            <${Money} amount=${game.apostrophes} />
            <button
                type="button"
                class="wordaga-sound"
                aria-pressed=${sound}
                aria-label=${t('games.sound', 'sound')}
                title=${sound ? t('games.sound-is-on', 'sound is on') : t('games.sound-is-off', 'sound is off')}
                onClick=${() => setSoundOn(!sound)}
            >
                <${sound ? Icons.speaker : Icons.speakerOff} />
            </button>
        </p>
        ${
            game.misses.length > 0 &&
            html`<ul class="wordaga-misses" aria-label=${t('games.guessed-wrong', 'not the word')}>
                ${game.misses.map((miss, i) => html`<li key=${i} class=${MISS_CLASS[standing(i + 1)]}><s>${missWord(miss)}</s></li>`)}
            </ul>`
        }
        <p class="wordaga-word" aria-label=${t('games.the-word', 'the word')}>
            ${shown(game).map((letter, i) =>
                letter === null && owed > 0
                    ? html`<button
                              key=${i}
                              type="button"
                              class="wordaga-slot open"
                              aria-label=${t('games.reveal-this', 'reveal this letter')}
                              onClick=${() => move(reveal(game, i))}
                          ></button>`
                    : html`<span key=${i} class="wordaga-slot">${letter ?? ''}</span>`,
            )}
        </p>
        ${
            /* What a special told of the word as a whole, kept in view once it is known. */
            (told.vowels !== undefined || told.repeats !== undefined) &&
            html`<p class="wordaga-facts">
                ${told.vowels !== undefined && html`<span>${vowelsWords(told.vowels)}</span>`}
                ${told.repeats !== undefined && html`<span>${repeatsWords(told.repeats)}</span>`}
            </p>`
        }
        <div class="wordaga-letters">
            ${[...LETTERS].map(
                (letter) =>
                    html`<button
                        key=${letter}
                        type="button"
                        class=${`wordaga-letter ${game.known[letter] ?? ''}`.trim()}
                        disabled=${!open.includes(letter)}
                        onClick=${() => move(play(game, pending, picked, letter))}
                    >
                        ${letter}
                    </button>`,
            )}
        </div>
        <${Telling} words=${telling} mark=${`${moves} ${telling}`}>
            ${
                pending === 'reroll' &&
                html`<button
                    class="wordaga-go"
                    type="button"
                    disabled=${marked.length === 0}
                    onClick=${() => move(play(game, 'reroll', picked, marked))}
                >
                    ${t('games.roll-them', 'roll')}
                </button>`
            }
            ${
                pending === 'nudge' &&
                html`<button
                        class="wordaga-go"
                        type="button"
                        aria-label=${t('games.nudge-down', 'one lower')}
                        disabled=${!nudged || nudged.pips <= 1}
                        onClick=${() => move(play(game, 'nudge', picked, { die: marked[0], by: -1 }))}
                    >
                        −1
                    </button>
                    <button
                        class="wordaga-go"
                        type="button"
                        aria-label=${t('games.nudge-up', 'one higher')}
                        disabled=${!nudged || nudged.pips >= 6}
                        onClick=${() => move(play(game, 'nudge', picked, { die: marked[0], by: 1 }))}
                    >
                        +1
                    </button>`
            }
        <//>
        <div class="wordaga-dice">
                          ${game.hand.map(
                              (die, i) =>
                                  html`<${Die}
                                      key=${i}
                                      die=${die}
                                      index=${i}
                                      lone=${game.hand.some((other) => other.thrown !== die.thrown)}
                                      quiet=${start.quiet}
                                      state=${picked.includes(i) ? 'picked' : marked.includes(i) ? 'marked' : ''}
                                      disabled=${die.spent || (marking && picked.includes(i))}
                                      pressed=${picked.includes(i) || marked.includes(i)}
                                      onClick=${() => onDie(i)}
                                  />`,
                          )}
                      </div>
                      ${
                          atGuess &&
                          html`<form class="wordaga-guess" onSubmit=${onGuess}>
                              <input
                                  class="wordaga-guess-input"
                                  type="text"
                                  autocomplete="off"
                                  autocapitalize="none"
                                  spellcheck=${false}
                                  aria-label=${t('games.your-guess', 'your guess')}
                                  placeholder=${t('games.your-guess', 'your guess')}
                                  value=${said}
                                  onInput=${(e) => setSaid(e.target.value)}
                              />
                              <button class="wordaga-go" type="submit" disabled=${!said.trim()}>
                                  ${t('games.guess', 'guess')}
                              </button>
                              ${
                                  /* Or give the guess up for money (Curtis, 2026-11-21): an early
                                  guess is mostly worthless, with nothing yet to go on. */ ''
                              }
                              <button
                                  class="wordaga-pass"
                                  type="button"
                                  title=${t('games.pass-title', 'give up this guess and earn {n} money instead, but it still counts as an attempt', { n: passPays(game) })}
                                  onClick=${() => {
                                      setSaid('');
                                      move(pass(game));
                                  }}
                              >
                                  ${t('games.pass', 'skip to earn')} <${Icons.money} /> +${passPays(game)}
                              </button>
                          </form>`
                      }
                      <div class="wordaga-abilities">
                          ${abilitiesOf(game).map((a) => {
                              const [name, needs] = ABILITY_WORDS[a.id]();
                              const price = priceOf(game, a.id);
                              const daily = (game.specials ?? []).includes(a.id);
                              return html`<button
                                  key=${a.id}
                                  type="button"
                                  class=${[
                                      'wordaga-ability',
                                      daily && 'special',
                                      isWide(a.id) && 'wide',
                                      pending === a.id && 'picked',
                                  ]
                                      .filter(Boolean)
                                      .join(' ')}
                                  disabled=${!can(game, a.id, picked)}
                                  onClick=${() => onAbility(a)}
                              >
                                  ${
                                      price > 0 &&
                                      html`<span
                                          class=${
                                              game.apostrophes >= price
                                                  ? 'wordaga-price lit'
                                                  : 'wordaga-price'
                                          }
                                          role="img"
                                          aria-label=${t('games.costs-n', 'costs {n}', { n: price })}
                                      >
                                          <${Icons.money} /> ${price}
                                      </span>`
                                  }
                                  ${daily && html`<span class="wordaga-special-flag">${t('games.daily-special', 'daily special')}</span>`}
                                  <${Wants} id=${a.id} />
                                  <strong>${name}</strong>
                                  <small>${needs}</small>
                              </button>`;
                          })}
                      </div>
    </div>`;
};

/// The private register a persona's finished games are recorded in (bank.rs `WORDAGA_KV`, which
/// pays the prize from it): the day's number -> the record as JSON.
const RECORDS = 'wordaga';

/// A day's game already won - on another computer, or before this browser forgot it: the word,
/// the guesses that missed, and how it went.
const Finished = ({ record, date, paid = true, streak, share }) =>
    html`<${Won}
        word=${record.word}
        misses=${record.guesses.filter((g) => g !== record.word)}
        score=${record.score}
        paid=${paid}
        streak=${streak}
        date=${date}
        share=${share}
    />`;

/// Wordaga: the day's game, the same word and the same dice for everyone, and for now a pick-up
/// game beside it - any word, any dice, counted nowhere - to try the rules on. A day's game, once
/// won, is recorded on the persona's private chain - the word, the guesses, the score - and the
/// bank pays its prize from that record.
export const Wordaga = ({ current }) => {
    const root = current && current.root;
    const day = useWordagaDay();
    const [pickup, setPickup] = useState(null);
    // The records, newest first: null until the private chain has been read.
    const [records, setRecords] = useState(null);
    // The day's game as it was won on this page, waiting to be recorded.
    const [won, setWon] = useState(null);
    const writing = useRef(new Set());
    useEffect(() => {
        setRecords(null);
        // A game won on this page was the persona's who won it: another persona switched to must
        // not have it recorded as theirs (POLISH_AUDIT item 15).
        setWon(null);
        writing.current = new Set();
        if (!root) return undefined;
        let live = true;
        api(`/api/identity/${root}/private/kv/${RECORDS}`)
            .then((r) => live && setRecords(wordagaRecords(r.values)))
            .catch(() => {
                /* unread: nothing is recorded this visit, and the next one tries again */
            });
        return () => {
            live = false;
        };
    }, [root]);
    useEffect(() => {
        if (!root || !records || !won) return;
        if (records.some((r) => r.day === won.day) || writing.current.has(won.day)) return;
        writing.current.add(won.day);
        const record = wordagaRecord(won.game);
        api(`/api/identity/${root}/private/kv/${RECORDS}/${won.day}`, {
            method: 'PUT',
            body: JSON.stringify({ value: JSON.stringify(record) }),
        })
            .then(() =>
                setRecords((now) =>
                    [{ day: won.day, ...record, timely: true }, ...(now || [])].sort(
                        (a, b) => b.day - a.day,
                    ),
                ),
            )
            .catch(() => writing.current.delete(won.day));
    }, [root, records, won]);
    const onWon = (wonDay, game) => {
        setWon({ day: wonDay, game });
        // Score cards in the feed stop offering this persona its turn (doc/wordagacard.js).
        noteWordagaWon(root, wonDay);
    };

    const word = wordOfDay(Date.now());
    // The day's two specials (Curtis, 2026-11-23): dealt into every game today, a pick-up game too -
    // but only for a persona who has played before: a first game is the plain game, with nothing
    // extra to learn. "Played" is a game finished, which is what the chain records.
    const played = !!records && records.length > 0;
    const specials = useMemo(() => (played ? dailySpecials(day) : []), [played, day]);
    const today = records && records.find((r) => r.day === day);
    // Won elsewhere, and not on the table here: shown as it went, not dealt again.
    const elsewhere = today && !keptGame(day, word, root) ? today : null;
    // The history: every earlier day's game, newest first, shown once today's is done - until
    // then the page is today's game and nothing else.
    // The streak today's game is on: the days won straight before it.
    const streak = wordagaStreak(records, day);
    const done = !!today || (!!won && won.day === day);
    const past = done ? (records || []).filter((r) => r.day !== day) : [];
    const deal = () =>
        setPickup({
            word: WORDS[Math.floor(Math.random() * WORDS.length)],
            seed: Math.floor(Math.random() * 0x100000000),
        });
    return html`<div class="persona-page">
        <div class="persona-page-head">
            <h1 class="persona-page-title">${t('games.wordaga', 'Wordaga')}</h1>
        </div>
        ${
            pickup
                ? html`<${Board} key=${`pickup-${pickup.seed}`} word=${pickup.word} seed=${pickup.seed} specials=${specials} />`
                : elsewhere
                  ? html`<${Finished}
                        record=${elsewhere}
                        streak=${streak}
                        share=${root ? { root, day } : null}
                    />`
                  : html`<${Board}
                        key=${`day-${root}-${day}`}
                        word=${word}
                        seed=${day}
                        day=${day}
                        specials=${specials}
                        onWon=${onWon}
                        streak=${streak}
                        root=${root}
                    />`
        }
        <p class="wordaga-note">
            ${
                pickup
                    ? t('games.pickup-note', "a pick-up game: any word, and it doesn't count.")
                    : t('games.changes-at-0', 'a new word every day at @000')
            }
        </p>
        ${
            /* A pick-up game is there once today's game is done (Curtis, 2026-11-23), and not
            before: the day's game comes first. */ ''
        }
        ${
            (done || pickup) &&
            html`<p class="wordaga-more">
            <button class="wordaga-go" type="button" onClick=${deal}>
                ${
                    pickup
                        ? t('games.another-pickup', 'another pick-up game')
                        : t('games.play-pickup', 'play a pick-up game')
                }
            </button>
            ${
                pickup &&
                html`<button class="wordaga-go" type="button" onClick=${() => setPickup(null)}>
                    ${t('games.back-to-today', "back to today's game")}
                </button>`
            }
        </p>`
        }
        ${
            past.length > 0 &&
            html`<hr class="wordaga-rule" />
                <h2 class="wordaga-history-title">${t('games.history', 'history')}</h2>
                <div class="wordaga-history">
                    ${past.map(
                        (r) =>
                            html`<${Finished}
                                key=${r.day}
                                record=${r}
                                date=${wordagaDate(r.day)}
                                paid=${r.timely}
                                streak=${wordagaStreak(records, r.day)}
                            />`,
                    )}
                </div>`
        }
    </div>`;
};
