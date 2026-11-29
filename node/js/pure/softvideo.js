// The pure half of the page's own video player (js/av1play.js, js/mediafallback.js): the facts it
// reads out of Opus, and which videos are a node's own. Everything here is arithmetic on bytes and
// strings, so it is tested without a browser
// (integration/test/pure/softvideo.cjs).
//
// Why the page has its own player at all (Curtis, 2026-11-28): every video a node keeps is AV1 in
// WebM, and Safari plays AV1 only on an Apple chip with an AV1 decoder (an A17 Pro or later, an M3
// or later). Before those - most Apple devices in use - a node's video was an empty box.

import { ownMediaKind } from './mediakind.js';

/// The type a browser must say it can play for a node's videos to play natively: AV1 (8-bit main
/// profile, the node's encoder's) with Opus, in WebM.
export const NODE_VIDEO_TYPE = 'video/webm; codecs="av01.0.05M.08, opus"';

/// Whether a `<video>`'s source is a node's own video - which is AV1, whatever its name says - and
/// so one the page's player can play. By its spelling (`.webm`, js/pure/mediakind.js), as the
/// renderer decided it was a video in the first place.
export function isNodeVideo(src) {
    if (!src) return false;
    let path = String(src);
    try {
        path = new URL(path, 'http://x').pathname;
    } catch {
        /* not a URL: read as a path */
    }
    return ownMediaKind(path) === 'video';
}

/// How many samples (at 48 kHz, Opus's clock) one Opus packet decodes to, from its first byte -
/// the TOC (RFC 6716, section 3.1): its configuration says each frame's length, its code how many
/// frames there are. 0 for an empty or malformed packet.
export function opusPacketSamples(packet) {
    if (!packet || packet.length === 0) return 0;
    const toc = packet[0];
    const config = toc >> 3;
    // A frame's length in tenths of a millisecond, by configuration: SILK (0-11), hybrid (12-15),
    // CELT (16-31).
    let tenths;
    if (config < 12) tenths = [100, 200, 400, 600][config % 4];
    else if (config < 16) tenths = [100, 200][config % 2];
    else tenths = [25, 50, 100, 200][config % 4];
    const code = toc & 3;
    let frames;
    if (code === 0) frames = 1;
    else if (code === 1 || code === 2) frames = 2;
    else {
        if (packet.length < 2) return 0;
        frames = packet[1] & 0x3f;
    }
    // 48 samples a millisecond; a packet is at most 120 ms (RFC 6716, 3.2.5).
    return Math.min((frames * tenths * 48) / 10, 5760);
}

/// The facts an `OpusHead` (RFC 7845, section 5.1) gives: channels, the samples to drop from the
/// start (pre-skip), and the original sample rate. Null if it isn't one.
export function opusHeadFacts(head) {
    if (!head || head.length < 19) return null;
    const magic = String.fromCharCode(...head.subarray(0, 8));
    if (magic !== 'OpusHead') return null;
    return {
        channels: head[9],
        preSkip: head[10] | (head[11] << 8),
        inputSampleRate: (head[12] | (head[13] << 8) | (head[14] << 16) | (head[15] << 24)) >>> 0,
    };
}
