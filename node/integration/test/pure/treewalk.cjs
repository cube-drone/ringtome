// Walking a document tree. Seven closures written inline across two modules until 2026-07-30, each
// its own dialect about the two wrinkles in the shape: a STUB section (a second placement, carrying
// no members - recursing into one walks a cycle forever) and a DANGLING leaf (a member whose
// document is gone or belongs to someone else). Gathered, pure, and now pinned.
//
// `dropIndex` is the reason this file matters most: three lines of arithmetic that decide where a
// dragged page lands, counted WITHOUT the dragged member, and previously unexercised.
const assert = require('node:assert');

let flatDocs, pathToDoc, sectionIdsUnder, filedDocIds, docsInsideOnly, dropIndex, parentsOf;
let withMember, withoutMember, memberIn, retitled, sectionsHolding, dropPlan, besideDoc;
before(async () => {
    ({
        flatDocs,
        pathToDoc,
        sectionIdsUnder,
        filedDocIds,
        docsInsideOnly,
        dropIndex,
        parentsOf,
        withMember,
        withoutMember,
        memberIn,
        retitled,
        sectionsHolding,
        dropPlan,
        besideDoc,
    } = await import('../../../js/pure/treewalk.js'));
});

const sec = (id, members, title = id) => ({ taxonomy_id: id, title, members });
const stub = (id, title = id) => ({ taxonomy_id: id, title }); // no members: a second placement
const inTree = (t) => ({ doc_id: t.taxonomy_id, taxonomy: t });
const leaf = (docId, title = docId) => ({ doc_id: docId, doc: { title } });
const dangling = (docId) => ({ doc_id: docId }); // no `doc`: deleted, or another identity's

//        root
//        ├── starters ── d1, cold ── d2
//        ├── mains ── d3, d1 (a diamond: d1's second placement)
//        └── d4
const TREE = sec('root', [
    inTree(sec('starters', [leaf('d1'), inTree(sec('cold', [leaf('d2')]))])),
    inTree(sec('mains', [leaf('d3'), leaf('d1')])),
    leaf('d4'),
]);

describe('flatDocs (the book order)', () => {
    it('reads documents in the order a reader would meet them', () => {
        assert.deepEqual(flatDocs(TREE), ['d1', 'd2', 'd3', 'd4']);
    });

    it('reads a diamond-placed document once, at its first occurrence', () => {
        assert.equal(flatDocs(TREE).filter((id) => id === 'd1').length, 1);
    });

    it('skips a dangling reference - it is not a page you can turn to', () => {
        const t = sec('root', [leaf('a'), dangling('gone'), leaf('b')]);
        assert.deepEqual(flatDocs(t), ['a', 'b']);
    });

    it('does not descend into a stub, and cannot loop on one', () => {
        const t = sec('root', [inTree(stub('starters')), leaf('a')]);
        assert.deepEqual(flatDocs(t), ['a']);
    });

    it('is empty for an empty or absent tree', () => {
        assert.deepEqual(flatDocs(sec('root', [])), []);
        assert.deepEqual(flatDocs(null), []);
        assert.deepEqual(flatDocs({ taxonomy_id: 'root' }), []);
    });
});

describe('pathToDoc', () => {
    it('gives the sections down to the document, outermost first', () => {
        assert.deepEqual(
            pathToDoc(TREE, 'd2').map((t) => t.taxonomy_id),
            ['starters', 'cold'],
        );
    });

    it('gives an empty trail for a direct member of the root', () => {
        assert.deepEqual(pathToDoc(TREE, 'd4'), []);
    });

    it('gives the FIRST occurrence of a diamond', () => {
        assert.deepEqual(
            pathToDoc(TREE, 'd1').map((t) => t.taxonomy_id),
            ['starters'],
        );
    });

    it('is null - not empty - when the tree does not hold it', () => {
        assert.equal(pathToDoc(TREE, 'nobody'), null);
        assert.equal(pathToDoc(null, 'd1'), null);
    });

    it('finds a dangling member by id (the tree still mentions it)', () => {
        const t = sec('root', [inTree(sec('s', [dangling('gone')]))]);
        assert.deepEqual(
            pathToDoc(t, 'gone').map((x) => x.taxonomy_id),
            ['s'],
        );
    });
});

describe('sectionIdsUnder', () => {
    it('includes the section itself, then everything beneath it', () => {
        assert.deepEqual(sectionIdsUnder(TREE), ['root', 'starters', 'cold', 'mains']);
    });

    it('is just the section when it has no sub-sections', () => {
        assert.deepEqual(sectionIdsUnder(sec('lonely', [leaf('a')])), ['lonely']);
    });

    it('does not count a stub as a subtree to walk', () => {
        const t = sec('root', [inTree(stub('elsewhere'))]);
        assert.deepEqual(sectionIdsUnder(t), ['root']);
    });

    it('is empty for no section at all', () => {
        assert.deepEqual(sectionIdsUnder(null), []);
    });
});

describe('filedDocIds', () => {
    it('collects every document the tree holds, at any depth', () => {
        assert.deepEqual([...filedDocIds(TREE)].sort(), ['d1', 'd2', 'd3', 'd4']);
    });

    it('counts a DANGLING reference as filed - the tree accounts for it either way', () => {
        // Deliberately unlike flatDocs: the question here is "is this already in the tree?", and
        // an id the tree mentions is, whether or not anything renders for it.
        assert.ok(filedDocIds(sec('root', [dangling('gone')])).has('gone'));
    });

    it('is empty for an empty or absent tree', () => {
        assert.equal(filedDocIds(null).size, 0);
        assert.equal(filedDocIds(sec('root', [])).size, 0);
    });
});

describe('parentsOf (what a move out of the notebook leaves)', () => {
    it('names every section holding the document, a diamond twice over', () => {
        assert.deepEqual(parentsOf(TREE, 'd1'), ['starters', 'mains']);
    });

    it('names the root for a document filed at the top', () => {
        assert.deepEqual(parentsOf(TREE, 'd4'), ['root']);
    });

    it('finds a document deep in the tree, and nothing for one it does not hold', () => {
        assert.deepEqual(parentsOf(TREE, 'd2'), ['cold']);
        assert.deepEqual(parentsOf(TREE, 'nope'), []);
    });

    it('counts a dangling reference, and does not descend into a stub', () => {
        const t = sec('root', [dangling('gone'), inTree(stub('starters'))]);
        assert.deepEqual(parentsOf(t, 'gone'), ['root']);
        assert.deepEqual(parentsOf(t, 'd1'), []);
    });
});

describe('docsInsideOnly (what a delete would orphan)', () => {
    it('lists the documents that live only inside the doomed sections', () => {
        assert.deepEqual([...docsInsideOnly(TREE, ['cold'])], ['d2']);
    });

    it('spares a diamond - its other home keeps it in the tree', () => {
        // d1 is in `starters` AND `mains`; deleting starters does not orphan it.
        assert.deepEqual([...docsInsideOnly(TREE, ['starters'])], ['d2']);
    });

    it('takes sub-sections into account when the whole subtree goes', () => {
        assert.deepEqual([...docsInsideOnly(TREE, ['starters', 'cold'])], ['d2']);
        assert.deepEqual([...docsInsideOnly(TREE, ['mains'])], ['d3']);
    });

    it('is empty when nothing is doomed, or nothing is inside', () => {
        assert.equal(docsInsideOnly(TREE, []).size, 0);
        assert.equal(docsInsideOnly(TREE, ['no-such-section']).size, 0);
        assert.equal(docsInsideOnly(null, ['cold']).size, 0);
    });
});

describe('dropIndex (where a dragged member lands)', () => {
    // Four members, and we drag the first one about.
    const members = [leaf('a'), leaf('b'), leaf('c'), leaf('d')];

    it('counts the position WITHOUT the dragged member', () => {
        // Dragging `a` onto the top half of `c`: with `a` removed the list is [b, c, d], so `c` is
        // at 1. Counting with `a` still in would have said 2 and landed it one place too low.
        assert.equal(dropIndex(members, 'a', 'c', false), 1);
        assert.equal(dropIndex(members, 'a', 'c', true), 2);
    });

    it('puts a before-drop at the reference s index and an after-drop just past it', () => {
        assert.equal(dropIndex(members, 'd', 'b', false), 1);
        assert.equal(dropIndex(members, 'd', 'b', true), 2);
    });

    it('handles a member arriving from ANOTHER section (nothing to exclude)', () => {
        assert.equal(dropIndex(members, 'stranger', 'a', false), 0);
        assert.equal(dropIndex(members, 'stranger', 'd', true), 4);
    });

    it('appends - undefined - when the reference is not in this list', () => {
        assert.equal(dropIndex(members, 'a', 'nobody', false), undefined);
        assert.equal(dropIndex([], 'a', 'b', false), undefined);
        assert.equal(dropIndex(undefined, 'a', 'b', false), undefined);
    });

    it('drops onto the top of the list as index 0', () => {
        assert.equal(dropIndex(members, 'c', 'a', false), 0);
    });
});

// The tree pane's edits (2026-10-13): what a drag, a new page or an unfile shows before the node has
// answered, applied to whatever tree it last sent - so each is pure, and each is idempotent.
describe('tree edits, shown ahead of the node', () => {
    const ids = (node) => node.members.map((m) => m.doc_id);
    const section = (tree, id) => pathToDoc(tree, id);

    it('places a member at an index counted without itself, or appends', () => {
        const t = withMember(TREE, 'mains', leaf('d4'), 1);
        assert.deepEqual(ids(memberIn(t, 'root', 'mains').taxonomy), ['d3', 'd4', 'd1']);
        const appended = withMember(TREE, 'mains', leaf('d9'));
        assert.deepEqual(ids(memberIn(appended, 'root', 'mains').taxonomy), ['d3', 'd1', 'd9']);
        const past = withMember(TREE, 'mains', leaf('d9'), 40);
        assert.deepEqual(ids(memberIn(past, 'root', 'mains').taxonomy), ['d3', 'd1', 'd9']);
    });

    it('placed again, a member moves: never a second copy in one section', () => {
        const t = withMember(TREE, 'mains', leaf('d1'), 0);
        assert.deepEqual(ids(memberIn(t, 'root', 'mains').taxonomy), ['d1', 'd3']);
    });

    it('is idempotent: a fetch that already holds the edit gets it again, unchanged', () => {
        const once = withMember(TREE, 'cold', leaf('d4'));
        assert.deepEqual(withMember(once, 'cold', leaf('d4')), once);
        const gone = withoutMember(TREE, 'root', 'd4');
        assert.deepEqual(withoutMember(gone, 'root', 'd4'), gone);
    });

    it('edits a nested section, and the root itself', () => {
        const t = withoutMember(withMember(TREE, 'cold', leaf('d4')), 'root', 'd4');
        assert.deepEqual(
            section(t, 'd4').map((s) => s.taxonomy_id),
            ['starters', 'cold'],
        );
        assert.deepEqual(ids(t), ['starters', 'mains']);
    });

    it('leaves the tree it was given alone', () => {
        const before = JSON.stringify(TREE);
        withMember(TREE, 'cold', leaf('d9'), 0);
        withoutMember(TREE, 'mains', 'd1');
        retitled(TREE, 'cold', 'chilled');
        assert.equal(JSON.stringify(TREE), before);
    });

    it('a section it does not hold, or holds only as a stub, is no edit at all', () => {
        assert.equal(withMember(TREE, 'nowhere', leaf('d9')), TREE);
        const withStub = sec('root', [inTree(sec('a', [leaf('d1')])), inTree(stub('a'))]);
        const t = withMember(withStub, 'a', leaf('d2'));
        assert.deepEqual(ids(t.members[0].taxonomy), ['d1', 'd2'], 'the expansion is edited');
        assert.equal(t.members[1].taxonomy.members, undefined, 'the stub stays a stub');
    });

    it('renames a section wherever it appears, its stubs included', () => {
        const withStub = sec('root', [inTree(sec('a', [])), inTree(stub('a'))]);
        const t = retitled(withStub, 'a', 'renamed');
        assert.deepEqual(
            t.members.map((m) => m.taxonomy.title),
            ['renamed', 'renamed'],
        );
    });
});

describe('sectionsHolding (a narrowed tree shows only the way to a match, 2026-10-22)', () => {
    it('holds every section above a matching page, the root among them, and no other', () => {
        const only =
            (...ids) =>
            (id) =>
                ids.includes(id);
        assert.deepEqual([...sectionsHolding(TREE, only('d2'))].sort(), [
            'cold',
            'root',
            'starters',
        ]);
        assert.deepEqual([...sectionsHolding(TREE, only('d3'))].sort(), ['mains', 'root']);
        assert.deepEqual([...sectionsHolding(TREE, only('d4'))], ['root'], 'a page at the top');
        assert.deepEqual([...sectionsHolding(TREE, only())], [], 'nothing matches');
    });

    it('a diamond holds both placements; a stub and a dangling reference hold nothing', () => {
        const held = sectionsHolding(TREE, (id) => id === 'd1');
        assert.ok(held.has('starters') && held.has('mains'), 'd1 is in both');
        const odd = sec('root', [inTree(stub('starters')), dangling('gone')]);
        assert.deepEqual([...sectionsHolding(odd, () => true)], []);
        assert.equal(sectionsHolding(null, () => true).size, 0);
    });
});

describe('dropPlan (several pages dragged together, 2026-10-22)', () => {
    // Apply the plan as the node would: one member PUT at a time, each index counted without
    // that member - which is exactly what withMember does.
    const land = (members, plan) => {
        let tree = sec('root', members);
        for (const { id, index } of plan) tree = withMember(tree, 'root', leaf(id), index);
        return tree.members.map((m) => m.doc_id);
    };
    const row = (...ids) => ids.map((id) => leaf(id));

    it('lands them side by side at the drop line, in the order given', () => {
        const members = row('a', 'b', 'c', 'd');
        assert.deepEqual(land(members, dropPlan(members, ['x', 'y', 'z'], 'b', true)), [
            'a',
            'b',
            'x',
            'y',
            'z',
            'c',
            'd',
        ]);
        assert.deepEqual(land(members, dropPlan(members, ['x', 'y'], 'a', false)), [
            'x',
            'y',
            'a',
            'b',
            'c',
            'd',
        ]);
    });

    it('moves pages already in the section, wherever they were, around the ones staying', () => {
        const members = row('a', 'b', 'c', 'd', 'e');
        // d and a dragged after c: a was above the line and d below it.
        assert.deepEqual(land(members, dropPlan(members, ['a', 'd'], 'c', true)), [
            'b',
            'c',
            'a',
            'd',
            'e',
        ]);
        // ...and before b, with e from the bottom.
        assert.deepEqual(land(members, dropPlan(members, ['e', 'd'], 'b', false)), [
            'a',
            'e',
            'd',
            'b',
            'c',
        ]);
    });

    it('appends in order with no row to drop beside; nothing beside one of its own', () => {
        const members = row('a', 'b');
        assert.deepEqual(land(members, dropPlan(members, ['x', 'a'], undefined, false)), [
            'b',
            'x',
            'a',
        ]);
        assert.deepEqual(dropPlan(members, ['a', 'x'], 'a', true), [], 'dropped on itself');
        assert.deepEqual(dropPlan(members, ['x'], 'gone', true), [], 'beside a row not here');
    });
});

describe('besideDoc (where a new note goes, after the open one)', () => {
    it('places it right after the open note, in the section that holds it', () => {
        assert.deepEqual(besideDoc(TREE, 'd2'), { parentId: 'cold', index: 1 });
        assert.deepEqual(besideDoc(TREE, 'd3'), { parentId: 'mains', index: 1 });
        assert.deepEqual(besideDoc(TREE, 'd4'), { parentId: 'root', index: 3 });
    });

    it('takes a diamond-placed note at its first placement in reading order', () => {
        assert.deepEqual(besideDoc(TREE, 'd1'), { parentId: 'starters', index: 1 });
    });

    it('answers nothing for a note the tree does not hold, or no tree', () => {
        assert.equal(besideDoc(TREE, 'nowhere'), null);
        assert.equal(besideDoc(null, 'd1'), null);
    });

    it('lands where withMember puts it', () => {
        const at = besideDoc(TREE, 'd3');
        const after = withMember(TREE, at.parentId, leaf('new'), at.index);
        assert.deepEqual(flatDocs(after), ['d1', 'd2', 'd3', 'new', 'd4']);
    });
});
