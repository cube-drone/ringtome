// The page's own AV1 decoder: av1play/ (Rust, built to WebAssembly by `just ui-wasm`, served by the
// node at /static/<version>/av1play.wasm), and the sound beside it.
//
// For a browser that can't play a node's videos itself - Safari on an Apple chip with no AV1
// decoder (Curtis, 2026-11-28: a post's video blank in Safari on an M1). mediafallback.js decides
// when it's needed and draws the player; this file only decodes:
//
//   - the pictures, frame by frame, as RGBA for a canvas, by the same decoder the node's ingest
//     uses (rav1d), and
//   - the sound, an Opus track, by whichever of three ways this browser has (`decodeSound`).
//
// Nothing here loads until a video needs it: a browser that plays AV1 never fetches the module.

import { opusHeadFacts, opusPacketSamples } from './pure/softvideo.js';
import { muxOggOpus } from '../../video-ingest/src/ogg-opus.js';
import { apiBytes } from './net.js';

// ---- the module ----

/// The calls a wasm32-wasip1 module imports (av1play/Cargo.toml says why that target), none of which
/// the decoder needs to do its work: randomness and a clock that the standard library asks for,
/// stderr for a panic's message, an exit for an abort. Each does the least that is still honest.
function wasiStubs(memory) {
    const view = () => new DataView(memory().buffer);
    return {
        wasi_snapshot_preview1: {
            random_get(pointer, length) {
                // getRandomValues takes at most 64 KiB at a time.
                for (let done = 0; done < length; done += 65536) {
                    const piece = Math.min(65536, length - done);
                    crypto.getRandomValues(new Uint8Array(memory().buffer, pointer + done, piece));
                }
                return 0;
            },
            environ_get: () => 0,
            environ_sizes_get(countPointer, sizePointer) {
                view().setUint32(countPointer, 0, true);
                view().setUint32(sizePointer, 0, true);
                return 0;
            },
            clock_time_get(_clock, _precision, outPointer) {
                const nanoseconds = BigInt(Math.round(performance.now() * 1e6));
                view().setBigUint64(outPointer, nanoseconds, true);
                return 0;
            },
            fd_write(_fd, iovecs, count, writtenPointer) {
                // Written nowhere; the length is reported, so a panic's message doesn't loop.
                let written = 0;
                for (let i = 0; i < count; i++)
                    written += view().getUint32(iovecs + i * 8 + 4, true);
                view().setUint32(writtenPointer, written, true);
                return 0;
            },
            proc_exit(code) {
                throw new Error(`the AV1 player stopped (${code})`);
            },
            sched_yield: () => 0,
        },
    };
}

/// Instantiate the module from its bytes: the decoder's exports, and its memory.
export async function instantiateAv1play(bytes) {
    let memory = null;
    const { instance } = await WebAssembly.instantiate(
        bytes,
        wasiStubs(() => memory),
    );
    memory = instance.exports.memory;
    return instance.exports;
}

let loading = null;

/// The module this node serves, fetched and compiled once per page.
export function loadAv1play() {
    if (!loading) {
        const version =
            document.querySelector('meta[name="app-version"]')?.getAttribute('content') || '0';
        loading = apiBytes(`/static/${version}/av1play.wasm`)
            .then(instantiateAv1play)
            .catch((e) => {
                loading = null; // a later video may try again
                throw e;
            });
    }
    return loading;
}

// ---- a video ----

/// One video, opened in the module: its size and length, its frames one at a time, its sound.
/// `close()` when done - the module's memory is the page's to keep tidy.
export class Av1Video {
    constructor(lib, bytes) {
        this.lib = lib;
        const pointer = lib.av1play_alloc(bytes.length);
        new Uint8Array(lib.memory.buffer, pointer, bytes.length).set(bytes);
        this.handle = lib.av1play_open(pointer, bytes.length);
        lib.av1play_free(pointer, bytes.length);
        if (!this.handle) throw new Error(this.lastError());
        this.width = lib.av1play_width(this.handle);
        this.height = lib.av1play_height(this.handle);
        this.durationMs = lib.av1play_duration_ms(this.handle);
    }

    lastError() {
        const { lib } = this;
        const length = lib.av1play_error_len();
        const bytes = new Uint8Array(lib.memory.buffer, lib.av1play_error(), length);
        return new TextDecoder().decode(bytes.slice()) || 'the AV1 player failed';
    }

    /// The next frame - `{ ms, width, height, rgba }`, its pixels copied out of the module - or
    /// null at the end.
    next() {
        return this.frameFrom(this.lib.av1play_next_frame(this.handle));
    }

    /// The frame showing at `ms`, the decoder standing just after it; null past the end.
    seek(ms) {
        return this.frameFrom(this.lib.av1play_seek(this.handle, ms));
    }

    frameFrom(result) {
        if (result < 0) throw new Error(this.lastError());
        if (result === 0) return null;
        const { lib, handle } = this;
        const width = lib.av1play_frame_width(handle);
        const height = lib.av1play_frame_height(handle);
        const pointer = lib.av1play_frame_rgba(handle);
        // A view of the module's memory is good only until its next call, which may grow it: copy.
        const rgba = new Uint8ClampedArray(lib.memory.buffer, pointer, width * height * 4).slice();
        return { ms: lib.av1play_frame_ms(handle), width, height, rgba };
    }

    /// The sound as the file has it - `{ head, packets: [{ ms, data }] }`, Opus - or null for a
    /// silent video.
    sound() {
        const { lib, handle } = this;
        const count = lib.av1play_audio_count(handle);
        if (count === 0) return null;
        const copy = (pointer, length) =>
            new Uint8Array(lib.memory.buffer, pointer, length).slice();
        const head = copy(lib.av1play_opus_head(handle), lib.av1play_opus_head_len(handle));
        const packets = [];
        for (let i = 0; i < count; i++) {
            packets.push({
                ms: lib.av1play_audio_packet_ms(handle, i),
                data: copy(
                    lib.av1play_audio_packet(handle, i),
                    lib.av1play_audio_packet_len(handle, i),
                ),
            });
        }
        return { head, packets };
    }

    close() {
        if (this.handle) this.lib.av1play_close(this.handle);
        this.handle = 0;
    }
}

// ---- the sound ----

/// The video's sound as an AudioBuffer for `context`, or null if this browser has no way to decode
/// Opus. Three ways, the first that works:
///
///   1. WebCodecs' AudioDecoder, given the packets as they are;
///   2. the packets wrapped in Ogg (the upload path's own muxer, video-ingest/src/ogg-opus.js) and
///      handed to `decodeAudioData` - the container a node keeps sounds in;
///   3. the whole file handed to `decodeAudioData`, which some browsers read for its sound alone.
///
/// Which of these Safari has depends on its version, so it isn't guessed: each is tried.
export async function decodeSound(context, sound, wholeFile) {
    const facts = opusHeadFacts(sound.head);
    if (!facts) return null;
    const ways = [
        () => decodeWithWebCodecs(context, sound, facts),
        () => {
            const packets = sound.packets.map((p) => ({
                data: p.data,
                samples: opusPacketSamples(p.data),
            }));
            return muxOggOpus(packets, facts)
                .arrayBuffer()
                .then((bytes) => context.decodeAudioData(bytes));
        },
        () => context.decodeAudioData(wholeFile.slice().buffer),
    ];
    for (const way of ways) {
        try {
            const buffer = await way();
            if (buffer && buffer.length > 0) return buffer;
        } catch {
            /* this browser doesn't do it this way: the next */
        }
    }
    return null;
}

async function decodeWithWebCodecs(context, sound, facts) {
    if (typeof AudioDecoder === 'undefined') return null;
    const config = {
        codec: 'opus',
        sampleRate: 48000,
        numberOfChannels: facts.channels,
        description: sound.head,
    };
    if (!(await AudioDecoder.isConfigSupported(config)).supported) return null;
    const pieces = [];
    let failure = null;
    const decoder = new AudioDecoder({
        output: (data) => pieces.push(data),
        error: (e) => {
            failure = e;
        },
    });
    decoder.configure(config);
    for (const packet of sound.packets) {
        decoder.decode(
            new EncodedAudioChunk({
                type: 'key',
                timestamp: Math.round(packet.ms * 1000),
                data: packet.data,
            }),
        );
    }
    await decoder.flush();
    decoder.close();
    if (failure || pieces.length === 0) {
        pieces.forEach((p) => p.close());
        throw failure || new Error('no sound came out');
    }
    const total = pieces.reduce((n, p) => n + p.numberOfFrames, 0);
    const channels = pieces[0].numberOfChannels;
    const buffer = context.createBuffer(channels, total, pieces[0].sampleRate);
    let at = 0;
    for (const piece of pieces) {
        const samples = new Float32Array(piece.numberOfFrames);
        for (let channel = 0; channel < channels; channel++) {
            piece.copyTo(samples, { planeIndex: channel, format: 'f32-planar' });
            buffer.copyToChannel(samples, channel, at);
        }
        at += piece.numberOfFrames;
        piece.close();
    }
    return buffer;
}
