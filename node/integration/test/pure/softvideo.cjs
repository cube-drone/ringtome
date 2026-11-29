/*
    The page's own video player (js/av1play.js, js/pure/softvideo.js; Curtis, 2026-11-28): Safari
    on an Apple chip without an AV1 decoder plays a node's videos through av1play/, built to
    WebAssembly. These claims run that very module - the one `just ui-wasm` builds and the node
    serves - against a video the node's own crush made (sample_media/crushed_av1_opus.webm), so a
    broken build or a changed ABI is caught here, not on someone's iPhone.
*/
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const WASM = path.join(__dirname, '../../../js/target/wasm/av1play.wasm');
const FIXTURE = path.join(__dirname, '../../../../sample_media/crushed_av1_opus.webm');

let isNodeVideo, opusPacketSamples, opusHeadFacts, NODE_VIDEO_TYPE;
let instantiateAv1play, Av1Video;
before(async () => {
    ({ isNodeVideo, opusPacketSamples, opusHeadFacts, NODE_VIDEO_TYPE } =
        await import('../../../js/pure/softvideo.js'));
    ({ instantiateAv1play, Av1Video } = await import('../../../js/av1play.js'));
});

describe('the page’s own video player: what it reads', () => {
    it('knows a node’s video by its spelling, wherever it is served from', () => {
        assert.ok(isNodeVideo('/api/identity/r/docs/d/body/media.webm'));
        assert.ok(isNodeVideo('/ringtome/user/s/doc/d/body/media.webm'));
        assert.ok(
            isNodeVideo('https://elsewhere.example/ringtome/user/s/doc/d/body/x-loop.webm?v=1'),
        );
        assert.ok(!isNodeVideo('https://elsewhere.example/clip.mp4'), 'a link’s video is its own');
        assert.ok(!isNodeVideo('/api/identity/r/docs/d/body/song.ogg'));
        assert.ok(!isNodeVideo(''));
        assert.ok(!isNodeVideo(null));
    });

    it('asks the browser about AV1 with Opus, in WebM', () => {
        assert.match(NODE_VIDEO_TYPE, /^video\/webm; codecs="av01\..*, opus"$/);
    });

    it('reads an Opus packet’s length from its first byte (RFC 6716 3.1)', () => {
        // CELT 20 ms, one frame: config 31, code 0.
        assert.equal(opusPacketSamples(new Uint8Array([(31 << 3) | 0, 1, 2])), 960);
        // CELT 10 ms, two frames: config 30, code 1.
        assert.equal(opusPacketSamples(new Uint8Array([(30 << 3) | 1, 1])), 960);
        // SILK 60 ms, one frame: config 3.
        assert.equal(opusPacketSamples(new Uint8Array([3 << 3])), 2880);
        // Hybrid 20 ms, code 3 with 3 frames.
        assert.equal(opusPacketSamples(new Uint8Array([(13 << 3) | 3, 3])), 2880);
        // A packet's 120 ms ceiling, and nothing from nothing.
        assert.equal(opusPacketSamples(new Uint8Array([(3 << 3) | 3, 48])), 5760);
        assert.equal(opusPacketSamples(new Uint8Array([])), 0);
        assert.equal(
            opusPacketSamples(new Uint8Array([(31 << 3) | 3])),
            0,
            'code 3 needs its count',
        );
    });

    it('reads an OpusHead, and refuses what isn’t one', () => {
        const head = new Uint8Array([
            ...Buffer.from('OpusHead'),
            1,
            2,
            0x38,
            0x01,
            0x80,
            0xbb,
            0,
            0,
            0,
            0,
            0,
        ]);
        assert.deepEqual(opusHeadFacts(head), {
            channels: 2,
            preSkip: 312,
            inputSampleRate: 48000,
        });
        assert.equal(opusHeadFacts(new Uint8Array(19)), null);
        assert.equal(opusHeadFacts(null), null);
    });
});

describe('the page’s own video player: the decoder', () => {
    let lib;
    before(async () => {
        lib = await instantiateAv1play(fs.readFileSync(WASM));
    });

    it('plays a node’s video through, frame by frame, as pictures for a canvas', () => {
        const video = new Av1Video(lib, fs.readFileSync(FIXTURE));
        try {
            assert.deepEqual([video.width, video.height], [320, 180]);
            assert.ok(video.durationMs > 19000 && video.durationMs < 21500, `${video.durationMs}`);
            let frames = 0;
            let last = -1;
            let frame;
            while ((frame = video.next())) {
                assert.equal(frame.rgba.length, 320 * 180 * 4);
                assert.ok(frame.ms >= last, 'time runs forward');
                last = frame.ms;
                frames += 1;
            }
            assert.ok(frames > 300, `${frames} frames`);
            // Opaque pictures, not one flat colour.
            const first = video.seek(0);
            assert.ok(first.rgba.every((v, i) => i % 4 !== 3 || v === 255));
            assert.ok(new Set(first.rgba.filter((_, i) => i % 4 === 0)).size > 10);
        } finally {
            video.close();
        }
    });

    it('seeks to the frame at a time, and on from there', () => {
        const video = new Av1Video(lib, fs.readFileSync(FIXTURE));
        try {
            const middle = video.seek(10000);
            assert.ok(middle.ms <= 10000 && middle.ms > 9800, `${middle.ms}`);
            const after = video.next();
            assert.ok(after.ms > middle.ms);
            assert.equal(
                video.seek(video.durationMs + 5000)?.ms > 0,
                true,
                'past the end: the last',
            );
        } finally {
            video.close();
        }
    });

    it('hands the sound over as Opus, ready for an audio decoder', () => {
        const video = new Av1Video(lib, fs.readFileSync(FIXTURE));
        try {
            const sound = video.sound();
            assert.ok(opusHeadFacts(sound.head), 'its OpusHead');
            assert.ok(sound.packets.length > 300);
            assert.ok(
                sound.packets.every((p) => opusPacketSamples(p.data) > 0),
                'real Opus packets',
            );
        } finally {
            video.close();
        }
    });

    it('refuses what isn’t a video, and says why', () => {
        assert.throws(() => new Av1Video(lib, new Uint8Array([1, 2, 3])), /WebM/);
        // And the module still works after.
        const video = new Av1Video(lib, fs.readFileSync(FIXTURE));
        assert.ok(video.next());
        video.close();
    });
});
