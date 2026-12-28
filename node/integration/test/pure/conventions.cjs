// The UI's architecture cops, as tests - the sibling of node/tests/conventions.rs, which does the
// same job for the Rust side (STYLE.md: "architecture cops are tests, not runtime machinery").
// Nothing here needs a browser or a node; it reads the source tree and asserts things about it.
//
// Every rule here has already been broken once by hand, which is the only reason it is a rule:
//   - no dead CSS, and no colour literal outside tokens.css (the palette claims to be exhaustive);
//   - index.css imports every partial exactly once - it IS the table of contents;
//   - the import graph is acyclic, no app imports another app, and `fetch`/`Dexie` have one owner
//     each (twelve copies of `api()` and five owners of the prefs table are how we got here);
//   - a documents app's list and its documents are one route, or every click between them remounts it;
//   - the pure core imports only itself, never touches a browser API, and always has vectors.
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const JS_DIR = path.join(__dirname, '..', '..', '..', 'js');
const PURE_TEST_DIR = __dirname;

// Every source file under js/, skipping the build output and dependencies.
function walk(dir, ext, out = []) {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        if (entry.name === 'node_modules' || entry.name === 'target') continue;
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) walk(full, ext, out);
        else if (entry.name.endsWith(ext)) out.push(full);
    }
    return out;
}
const rel = (p) => path.relative(JS_DIR, p);
const read = (p) => fs.readFileSync(p, 'utf8');

/// Source with its comments removed - these cops ask what the CODE does, and this codebase's
/// comments legitimately discuss the very things the code must not touch (keepalive.js's module
/// doc is four paragraphs about `fetch`). Block comments and whole-line `//` only: a conservative
/// pair that cannot mangle a URL or a regex mid-line.
const code = (p) =>
    read(p)
        .replace(/\/\*[\s\S]*?\*\//g, '')
        .replace(/^\s*\/\/.*$/gm, '');

const cssFiles = walk(JS_DIR, '.css');
const jsFiles = walk(JS_DIR, '.js');
const allJs = jsFiles.map(read).join('\n');

describe('css conventions', () => {
    // Class names owned by someone else: marquee's rendering contract, CodeMirror's internals, the
    // Phosphor seating hook, and the highlight registered by name through the CSS Highlight API.
    const FOREIGN = /^(mq-|cm-|ph$|highlight)/;

    it('has no dead classes - every class it dresses is named by some module', () => {
        const dead = [];
        for (const file of cssFiles) {
            for (const line of read(file).split('\n')) {
                // Only class selectors at the start of a selector line; that is where rules are
                // declared, and it keeps the check blunt enough to trust.
                const m = /^\s*\.([a-z][a-z0-9-]*)/.exec(line);
                if (!m) continue;
                const cls = m[1];
                if (FOREIGN.test(cls)) continue;
                // A module names a class as a bare string, inside a class attribute, or via a
                // template expression - so a substring search over all the JS is the honest test.
                // Its one requirement, and the reason doc/chips.js takes FULL class names rather
                // than fragments: a name built as `chip-${tone}` is invisible here, which turns
                // this check off for that rule without telling anyone.
                if (!allJs.includes(cls)) dead.push(`${rel(file)}: .${cls}`);
            }
        }
        assert.deepEqual(
            [...new Set(dead)],
            [],
            'dead CSS rules (nothing in js/ mentions these):\n  ' + [...new Set(dead)].join('\n  '),
        );
    });

    it('keeps every colour literal in tokens.css', () => {
        // tokens.css's own comment promises this: "a literal colour anywhere below is a bug".
        const offenders = [];
        for (const file of cssFiles) {
            if (path.basename(file) === 'tokens.css') continue;
            read(file)
                .split('\n')
                .forEach((line, i) => {
                    if (/^\s*(\/\*|\*)/.test(line)) return; // a comment may discuss a colour
                    if (/#[0-9a-fA-F]{3,8}\b|\brgba?\(|\bhsla?\(/.test(line)) {
                        offenders.push(`${rel(file)}:${i + 1}: ${line.trim()}`);
                    }
                });
        }
        assert.deepEqual(
            offenders,
            [],
            'colour literals outside tokens.css:\n  ' + offenders.join('\n  '),
        );
    });

    // The jagged line (Curtis, 2026-09-30: "this has proven to be kind of a reliable pain"). A clip
    // cuts a border off at the corners, so a jagged box with a line draws the line as a ring and
    // keeps its own border transparent (tokens.css). A box gets its ring from a class in its markup
    // - `jag-line`, `jag-line-2`, `jag-line-top`, or `jag-field` for an input, a textarea or a
    // select, which draw no `::after` and so paint theirs as background - or, the older way, from
    // a ring list in tokens.css. The ways it has gone wrong, each found here:
    //   - a jagged clip over a real, solid border: the corners just vanish;
    //   - a `--line` with no ring to paint it: no border at all;
    //   - a hover or selected state that recolours `border-color` on a ringed box, or paints one
    //     on a jagged box with no ring: the corners vanish in that state;
    //   - a ring list naming a field, where an `::after` never draws;
    //   - a `jag-field` rule with the `background` shorthand, which wipes its painted line away.
    // Dashed and dotted lines stay borders (their corner gap reads as one more gap), as do
    // single-side borders - a divider is a line, not a box.
    it('draws every jagged line as a ring, never as a clipped border', () => {
        const rules = [];
        for (const f of cssFiles) {
            const text = read(f).replace(/\/\*[\s\S]*?\*\//g, '');
            for (const m of text.matchAll(/([^{}]*)\{([^{}]*)\}/g)) {
                const decls = {};
                for (const d of m[2].split(';')) {
                    const i = d.indexOf(':');
                    if (i > 0) decls[d.slice(0, i).trim()] = d.slice(i + 1).trim();
                }
                const line = text.slice(0, m.index).split('\n').length;
                for (const sel of m[1]
                    .split(',')
                    .map((x) => x.trim())
                    .filter(Boolean)) {
                    if (!sel.startsWith('@'))
                        rules.push({ sel, decls, where: `${rel(f)}:${line}` });
                }
            }
        }
        const listed = new Set(
            rules
                .filter(
                    (r) =>
                        r.sel.endsWith('::after') && /var\(--ring/.test(r.decls['clip-path'] || ''),
                )
                .map((r) => r.sel.slice(0, -'::after'.length)),
        );
        const listedNames = [...listed]
            .map((sel) => (sel.match(/^\.([\w-]+)$/) || [])[1])
            .filter(Boolean);
        // Every class a line of markup wears, and every tag that wears it (tags span lines).
        const token = (cls) => new RegExp(`(^|[\\s'"\`])${cls}([\\s'"\`]|$)`);
        const markupLines = allJs.split('\n').filter((l) => /class/.test(l));
        const worn = (cls, withAny) =>
            markupLines.some((l) => token(cls).test(l) && withAny.some((w) => token(w).test(l)));
        const RING_CLASSES = ['jag-line', 'jag-line-2', 'jag-line-top', 'jag-field'];
        const lastClass = (sel) => (sel.match(/\.([\w-]+)(?![\w-])[^.\s]*$/) || [])[1];
        // A state strips to its box: `.note-row.selected` and `.tab:hover` are `.note-row` and `.tab`.
        const box = (sel) =>
            sel
                .replace(/:(hover|focus-visible|focus-within|focus|active|disabled)\b/g, '')
                .replace(/(\.[\w-]+)\.(active|selected|open|picked|current|drop-into)$/, '$1');
        // A modifier named after its box (`chip-diverged` on a `.chip`, applied through a component
        // prop no markup line shows) is that box's.
        const classed = (sel) => {
            const cls = lastClass(sel);
            return (
                !!cls &&
                (RING_CLASSES.includes(cls) ||
                    worn(cls, [...RING_CLASSES, ...listedNames]) ||
                    listedNames.some((n) => cls.startsWith(`${n}-`)))
            );
        };
        // Judged by its box, never by a state's class (`.x.active` is `.x`'s, whatever else wears `active`).
        const ringed = (sel) => listed.has(sel) || listed.has(box(sel)) || classed(box(sel));
        const fieldClassed = (sel) => {
            const cls = lastClass(box(sel));
            return !!cls && (cls === 'jag-field' || worn(cls, ['jag-field']));
        };
        const jagged = (d) => /var\(--jag(-1|-top|-bottom)?\)/.test(d['clip-path'] || '');
        const solid = (v) => !!v && !/transparent|none|dashed|dotted|^0$/.test(v);
        const fieldTag = (cls) =>
            new RegExp(`<(input|textarea|select)\\b[^>]*?[\\s'"\`]${cls}[\\s'"\`]`).test(allJs);
        // Boxes that clip to a jag in their own rules, whatever their border does at rest.
        const jaggedBoxes = new Set(rules.filter((r) => jagged(r.decls)).map((r) => r.sel));
        const dashedBoxes = new Set(
            rules.filter((r) => /dashed|dotted/.test(r.decls.border || '')).map((r) => r.sel),
        );
        const wrong = [];
        for (const r of rules) {
            const d = r.decls;
            if (r.sel.endsWith('::after')) {
                const cls = (r.sel.slice(0, -'::after'.length).match(/^\.([\w-]+)$/) || [])[1];
                if (cls && listed.has(`.${cls}`) && fieldTag(cls))
                    wrong.push(`${r.where} .${cls}: a field draws no ::after - give it .jag-field`);
                continue;
            }
            if (r.sel.endsWith('::before')) continue;
            const state = box(r.sel) !== r.sel;
            if (jagged(d) && solid(d.border) && !ringed(r.sel))
                wrong.push(
                    `${r.where} ${r.sel}: a jagged clip over a solid border cuts its corners - make it a ring`,
                );
            if (d['--line'] && d['--line'] !== 'transparent' && !ringed(r.sel))
                wrong.push(`${r.where} ${r.sel}: --line with no ring to paint it`);
            if (state && solid(d['border-color']) && ringed(r.sel))
                wrong.push(`${r.where} ${r.sel}: recolour the ring with --line, not border-color`);
            if (
                state &&
                solid(d['border-color']) &&
                !ringed(r.sel) &&
                jaggedBoxes.has(box(r.sel)) &&
                !dashedBoxes.has(box(r.sel))
            )
                wrong.push(
                    `${r.where} ${r.sel}: a state paints a real border on a jagged box - make the box a ring and recolour --line`,
                );
            if (d.background && fieldClassed(r.sel) && r.sel !== '.jag-field')
                wrong.push(
                    `${r.where} ${r.sel}: a .jag-field paints its line as background - set background-color, not background`,
                );
        }
        assert.deepEqual(wrong, [], `jagged lines drawn wrong:\n  ${wrong.join('\n  ')}`);
    });

    it('imports every partial from index.css (no orphans, no missing files)', () => {
        const index = read(path.join(JS_DIR, 'index.css'));
        const imported = [...index.matchAll(/@import\s+"\.\/([^"]+)"/g)].map((m) => m[1]);
        const onDisk = cssFiles
            .map(rel)
            .filter((p) => p !== 'index.css')
            .map((p) => p.split(path.sep).join('/'));
        assert.deepEqual(
            imported.slice().sort(),
            onDisk.slice().sort(),
            'index.css is the table of contents: every partial appears exactly once',
        );
    });
});

describe('the routes', () => {
    // The router unmounts everything under a route whose component changes. A documents app's list
    // and its documents under two components meant opening a note, or deleting one, rebuilt the
    // whole app: fixed 2026-07-29, undone by the move to `/ringtome/` addresses (2026-09-28), then
    // patched around twice before anyone saw it was the routes (HISTORY, 2026-12-28).
    it('draws every address of a documents app with one component', () => {
        // `read`, not `code`: a route like `/:page/*` looks like the start of a comment to it.
        const drawnBy = (address) =>
            [...read(path.join(JS_DIR, 'index.js')).matchAll(/<\$\{(\w+)\} path="([^"]+)"[^\n]*/g)]
                .filter(
                    ([line, , at]) => at === address && line.includes('current=${persona.current}'),
                )
                .map(([, component]) => component);
        const addresses = [
            '/ringtome/:app',
            '/ringtome/:app/notebook/:notebook',
            '/ringtome/:app/:doc',
            '/ringtome/user/:seg/doc/:doc',
        ];
        const components = addresses.map(drawnBy);
        assert.deepEqual(
            components.map((c) => c.length),
            addresses.map(() => 1),
            'each of these addresses is one route of the signed-in shell',
        );
        assert.equal(
            new Set(components.flat()).size,
            1,
            `drawn by ${components.flat().join(', ')}`,
        );
    });
});

describe('the import graph', () => {
    // Local imports only; a package or an out-of-tree path (video-ingest) is somebody else's graph.
    function localDeps(file) {
        const dir = path.dirname(file);
        return [...read(file).matchAll(/from\s+'(\.[^']+)'/g)]
            .map((m) => path.resolve(dir, m[1]))
            .filter((t) => t.startsWith(JS_DIR + path.sep) && fs.existsSync(t));
    }

    it('is acyclic', () => {
        // It became acyclic when `rootTitleFor` moved to doc/naming.js, which retired the
        // slugs<->tree cycle that had carried an apologetic comment ("safe: both sides only call
        // the other's functions at runtime"). A cycle is survivable in ES modules and miserable to
        // reason about; now that there are none, keep it that way.
        const seen = new Set();
        const stack = [];
        const cycles = [];
        const visit = (node) => {
            if (stack.includes(node)) {
                cycles.push([...stack.slice(stack.indexOf(node)), node].map(rel).join(' -> '));
                return;
            }
            if (seen.has(node)) return;
            seen.add(node);
            stack.push(node);
            for (const dep of localDeps(node)) visit(dep);
            stack.pop();
        };
        for (const f of jsFiles) visit(f);
        assert.deepEqual([...new Set(cycles)], []);
    });

    it('has no app importing another app', () => {
        // Apps compose what is below them in doc/, never each other. The Wikibook used to import
        // `RightColumn` and `useArrowNav` out of apps/notes.js, which made the dependency graph
        // claim the wiki was downstream of notes - it isn't, they are siblings over one spine.
        const sideways = [];
        for (const f of jsFiles.filter((f) => rel(f).startsWith('apps' + path.sep))) {
            for (const dep of localDeps(f).map(rel)) {
                if (dep.startsWith('apps' + path.sep)) sideways.push(`${rel(f)} -> ${dep}`);
            }
        }
        assert.deepEqual(sideways, []);
    });

    it('has exactly one HTTP client and one mirror owner', () => {
        // net.js owns fetch; mirror.js owns the Dexie handle. Anyone else reaching for either is
        // how twelve copies of `api()` and five owners of the prefs table happened. The one other
        // fetch is the service worker's (2026-09-27, a notification's picture): sw.js is its own
        // script outside the bundle, and cannot import net.js.
        const offenders = { fetch: [], Dexie: [] };
        for (const f of jsFiles) {
            const base = rel(f);
            const src = code(f);
            if (base !== 'net.js' && base !== 'sw.js' && /\bfetch\s*\(/.test(src))
                offenders.fetch.push(base);
            if (base !== 'mirror.js' && /\bDexie\b/.test(src)) offenders.Dexie.push(base);
        }
        assert.deepEqual(offenders, { fetch: [], Dexie: [] });
    });

    it("asks and tells in the house modal, never the browser's", () => {
        // modal.js's askYes / askText / tell (Curtis, 2026-10-12): the browser's alert, confirm
        // and prompt are grey boxes in another app's voice, and fourteen of them had crept in.
        // A method of the same name (`x.confirm(`) is someone else's and passes.
        const offenders = [];
        for (const f of jsFiles) {
            if (/(^|[^\w.$]|\bwindow\.)(alert|confirm|prompt)\s*\(/.test(code(f)))
                offenders.push(rel(f));
        }
        assert.deepEqual(offenders, []);
    });
});

describe('the pure core', () => {
    // The declared pure set is now a DIRECTORY, not a list: `js/pure/` is the UI's conformance
    // boundary, the client-side echo of ringtome-proto, and membership is where a file lives. It
    // mirrors this directory - `js/pure/x.js` is tested by `test/pure/x.cjs` - so both halves of
    // the declaration are self-evident and neither can drift out of a hand-written array.
    const PURE = fs
        .readdirSync(path.join(JS_DIR, 'pure'))
        .filter((f) => f.endsWith('.js'))
        .map((f) => `pure/${f}`);

    it('is not empty (a glob that finds nothing would pass every check below)', () => {
        assert.ok(PURE.length >= 7, `only found ${PURE.length} pure modules`);
    });
    // Patterns that match USE, not mention. A bare word list kept tripping on prose - this
    // codebase's comments legitimately discuss `fetch` (keepalive.js's whole module doc) and
    // documents (everywhere) - and comment-stripping only got the whole-line cases. Asking for
    // `document.` rather than `document` is both stricter about what it catches and blind to
    // English. Importing preact needs no pattern: the imports-only-pure-set rule above covers it.
    const BROWSER = [
        ['fetch', /\bfetch\s*\(/],
        ['document', /\bdocument\s*[.[]/],
        ['window', /\bwindow\s*[.[]/],
        ['localStorage', /\blocalStorage\s*[.[]/],
        ['Dexie', /\bnew\s+Dexie\b|\bDexie\s*\./],
        ['IndexedDB', /\bindexedDB\s*[.[]/],
        // A service worker's world (js/sw.js, 2026-09-25): no window, no document - `self` is
        // the worker's global, and what it reaches through it is as much the browser as `window`.
        ['service worker', /\bself\s*\.\s*(clients|registration|addEventListener|skipWaiting)\b/],
    ];

    for (const name of PURE) {
        describe(name, () => {
            const src = () => code(path.join(JS_DIR, name));

            it('imports only other pure modules', () => {
                // The rule used to be "imports nothing at all", which was simple but excluded the
                // most valuable pure module in the UI: doc/naming.js legitimately needs the app
                // registry. Closing the set under its own imports is the actual firewall - every
                // member's dependencies are members, so the whole closure is checked here - and it
                // is what made apps.js drop its icon import to get in.
                const outside = [...src().matchAll(/^import\s.*?from\s+'([^']+)'/gms)]
                    .map((m) => m[1])
                    .map((spec) =>
                        spec.startsWith('.')
                            ? path
                                  .relative(
                                      JS_DIR,
                                      path.resolve(path.dirname(path.join(JS_DIR, name)), spec),
                                  )
                                  .split(path.sep)
                                  .join('/')
                            : spec,
                    )
                    .filter((dep) => !PURE.includes(dep));
                assert.deepEqual(outside, [], `${name} imports outside the pure set`);
            });

            it('never reaches for the browser', () => {
                const found = BROWSER.filter(([, re]) => re.test(src())).map(([g]) => g);
                assert.deepEqual(found, [], `${name} uses ${found.join(', ')}`);
            });

            it('has vectors in test/pure/', () => {
                // The clause a test glob can never provide: a glob finds the tests that exist, so
                // something has to enumerate the MODULES to catch one nobody tested. That is what
                // js/pure/ now is.
                const tests = fs.readdirSync(PURE_TEST_DIR).filter((f) => f.endsWith('.cjs'));
                const covered = tests.some((t) =>
                    read(path.join(PURE_TEST_DIR, t)).includes(`/js/${name}`),
                );
                assert.ok(covered, `no test in test/pure/ imports js/${name}`);
            });
        });
    }

    it('every api() call names a path under /api/', () => {
        // A 404 the build cannot see. `api()` hands its argument straight to `fetch`, so the
        // prefix is the caller's job - and every one of the ~40 call sites writes `/api/...`
        // except when somebody forgets, at which point the request 404s at runtime with the
        // button silently doing nothing. That is exactly what happened to the share button on
        // 2026-08-11, in a slice that passed ui-check, strings and conventions.
        //
        // `apiText` is deliberately not covered: it is also used for the PUBLIC `/id/...`
        // routes, which take no prefix, so it has no single rule to enforce.
        const offenders = [];
        for (const file of jsFiles) {
            const src = code(file);
            for (const m of src.matchAll(/\bapi\(\s*(['`])([^'`]*)\1/g)) {
                const literal = m[2];
                if (!literal.startsWith('/')) continue; // not a path literal; nothing to judge
                if (literal.startsWith('/api/')) continue;
                offenders.push(`${rel(file)}: api('${literal}')`);
            }
        }
        assert.deepEqual(offenders, [], 'these will 404 - api() paths start with /api/');
    });

    it('holds every module that qualifies - nothing pure hides outside it', () => {
        // A module with no local imports that touches no browser API belongs in pure/. This is the
        // nudge, not a law: it catches the case where someone writes a genuinely pure module in the
        // wrong place, which is how the set got scattered in the first place. Modules that import a
        // package we cannot inspect (icons.js pulls in Phosphor) are exempt, since "that package
        // renders" is not visible from here.
        // Match on `from '...'` rather than the start of an import: this codebase's package
        // imports are often multi-line (icons.js names 45 glyphs before saying where from).
        // `locales/` is generated translation DATA, not a module: it has no imports and touches no
        // browser API because it is a table of words, and pure/ - whose every member owes test
        // vectors - is not where a table of words belongs.
        const strays = jsFiles
            .map(rel)
            .filter((f) => !f.startsWith('pure' + path.sep) && f !== 'index.js')
            .filter((f) => !f.startsWith('locales' + path.sep))
            .filter((f) => {
                const src = code(path.join(JS_DIR, f));
                if (/from\s+'\./.test(src)) return false; // has local imports
                if (/from\s+'[^.']/.test(src)) return false; // leans on a package we cannot judge
                return !BROWSER.some(([, re]) => re.test(src));
            });
        assert.deepEqual(strays, [], 'these look pure and belong in js/pure/');
    });
});
