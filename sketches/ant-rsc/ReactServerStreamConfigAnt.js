/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 *
 * @flow
 *
 * ----------------------------------------------------------------------------
 * SKETCH: react-server stream config for the Ant runtime (Ant Silver engine).
 *
 * Drop-in replacement for ReactServerStreamConfigNode / ...Browser, designed
 * so that Flight (and Fizz) output is shoveled to a Rust/Axum response body
 * with the absolute minimum of work on the JS side:
 *
 *   - Chunk = string. `stringToChunk` is the identity. The thousands of small
 *     JSON rows React emits never touch bytes until the native flush.
 *   - All byte work (UTF-8 copy, length) is a native call. Ant stores strings
 *     as UTF-8 already (`ant_flat_string_t.bytes`), so the "encode" is a memcpy
 *     with zero transcoding, and `byteLengthOfChunk` is an O(1) field read.
 *   - `byteLengthOfChunk` is provided (non-null) on purpose: it flips Flight
 *     into routing large strings out of the JSON.stringify payload as raw
 *     length-prefixed text rows (see ReactFlightServer.js emitTextChunk).
 *
 * The native side lives in ant_flight_native.c (C glue) + flight_sink.rs
 * (the Axum Destination, the channel, and the drain->startFlowing wake).
 * ----------------------------------------------------------------------------
 */

// These are host functions installed by the Ant runtime. In the real build
// they would be provided the same way Ant exposes any other native module
// (a built-in `ant:` module or a global). Signatures mirror ant_flight_native.c.
import * as Ant from 'ant:flight-native';

// A Destination is an opaque JS object that carries a native pointer to the
// Rust sink (attached on the C side via js_set_native). It is created by the
// renderToAntStream entrypoint, not here.
export type Destination = interface {};

export opaque type PrecomputedChunk = string;
export opaque type Chunk = string;
export type BinaryChunk = Uint8Array;

// --- scheduling ------------------------------------------------------------
// Flight uses scheduleWork for the render/serialize macrotask loop and
// scheduleMicrotask for collapsing flushes. Back both with Ant's event loop.
export function scheduleWork(callback: () => void) {
  Ant.scheduleWork(callback);
}

export const scheduleMicrotask: (callback: () => void) => void = queueMicrotask;

// --- writing ---------------------------------------------------------------
export function flushBuffered(destination: Destination) {
  // Hint to the sink that no more bytes are coming right now. For a channel
  // sink this can seal the current BytesMut and make it available to Axum
  // immediately rather than waiting for the next chunk to fill a frame.
  Ant.flushBuffered(destination);
}

export function beginWriting(destination: Destination) {
  // Grab/clear the per-destination BytesMut for this flush window.
  Ant.beginWriting(destination);
}

export function writeChunk(destination: Destination, chunk: Chunk): void {
  // Fire-and-forget variant; capacity is ignored.
  if (typeof chunk === 'string') {
    Ant.writeString(destination, chunk);
  } else {
    Ant.writeBinary(destination, chunk);
  }
}

// Returns false when the sink (bounded channel) is full. React then parks the
// stream (sets request.destination = null) and waits for the drain wake, which
// calls startFlowing(request, destination) again. See flight_sink.rs.
export function writeChunkAndReturn(
  destination: Destination,
  chunk: Chunk,
): boolean {
  if (typeof chunk === 'string') {
    // Native: ensure-flat (rope_flatten if needed) -> memcpy flat->bytes into
    // the BytesMut. Large chunks may take the borrow path (see C glue).
    return Ant.writeString(destination, chunk);
  }
  return Ant.writeBinary(destination, chunk);
}

export function completeWriting(destination: Destination) {
  // Seal the BytesMut into a Bytes and try_send it to the channel.
  Ant.completeWriting(destination);
}

export function close(destination: Destination) {
  Ant.close(destination);
}

// --- chunk construction ----------------------------------------------------
export function stringToChunk(content: string): Chunk {
  // Identity. No bytes touched here. This is the whole point.
  return content;
}

export function stringToPrecomputedChunk(content: string): PrecomputedChunk {
  // Precomputed chunks are string literals (tags, framing). In Ant a literal
  // is already a flat UTF-8 string, so the write fast-path (ant_str_flat_ptr)
  // hits with no flatten. We keep them as plain strings; no eager encode.
  return content;
}

export function typedArrayToBinaryChunk(
  content: $ArrayBufferView,
): BinaryChunk {
  return new Uint8Array(content.buffer, content.byteOffset, content.byteLength);
}

// --- sizing ----------------------------------------------------------------
// O(1): reads ant_flat_string_t.len (rope length is tracked on the builder).
// Provided non-null so Flight outlines large text rows out of JSON.stringify.
export function byteLengthOfChunk(chunk: Chunk | PrecomputedChunk): number {
  return Ant.byteLength(chunk);
}

export function byteLengthOfBinaryChunk(chunk: BinaryChunk): number {
  return chunk.byteLength;
}

// --- lifecycle / misc ------------------------------------------------------
export function closeWithError(destination: Destination, error: mixed): void {
  Ant.closeWithError(destination, error);
}

// Native non-cryptographic hash (murmur/xxhash) for useActionState key paths.
// Falls back to the JS murmur if the runtime doesn't expose one.
export function createFastHash(input: string): string | number {
  return Ant.fastHash(input);
}

export function readAsDataURL(blob: Blob): Promise<string> {
  return blob.arrayBuffer().then(arrayBuffer => {
    const mimeType = blob.type || 'application/octet-stream';
    return 'data:' + mimeType + ';base64,' + Ant.base64Encode(arrayBuffer);
  });
}
