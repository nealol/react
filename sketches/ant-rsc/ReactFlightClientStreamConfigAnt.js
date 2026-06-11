/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 *
 * @flow
 *
 * ----------------------------------------------------------------------------
 * SKETCH: react-client stream config for the Ant runtime.
 *
 * This is the mirror of ReactServerStreamConfigAnt.js for the *read* side: the
 * in-process SSR Flight client that turns the embedded RSC byte payload back
 * into a tree (option (B) in sketches/ant-rsc/README.md — outlining ON, browser
 * gets compact bytes, SSR decodes them here).
 *
 * Why this is cheap on Ant specifically:
 *   The default config (ReactFlightClientStreamConfigNode.js) decodes bytes with
 *   a Web `TextDecoder`, which materializes a fresh UTF-16 string. Ant stores
 *   strings as UTF-8 already, so a UTF-8 byte buffer can be ADOPTED into an Ant
 *   string (js_mkstr) with at most a validating pass + memcpy — no UTF-16
 *   transcode. The only state we keep is a few trailing bytes when a multi-byte
 *   sequence is split across chunk boundaries (TextDecoder's {stream:true}).
 *
 * Used by processBinaryChunk in ReactFlightClient.js (the `T` text rows and any
 * other string-producing rows) via response._stringDecoder.
 * ----------------------------------------------------------------------------
 */

import * as Ant from 'ant:flight-native';

// Opaque native decoder handle. Holds a utf8_dec_t (include/utf8.h) so a
// multi-byte sequence split across two buffers is carried to the next call,
// matching TextDecoder({stream:true}) semantics.
export type StringDecoder = interface {};

export function createStringDecoder(): StringDecoder {
  return Ant.createDecoder();
}

// Streaming decode: validate `buffer` as UTF-8, adopt the complete prefix into
// an Ant string, and stash any trailing partial multi-byte sequence in the
// decoder for the next call. For the common (chunk ends on a code-point
// boundary, valid UTF-8) case this is a single memcpy into a new flat string.
export function readPartialStringChunk(
  decoder: StringDecoder,
  buffer: Uint8Array,
): string {
  return Ant.decodePartial(decoder, buffer);
}

// Final decode: flush any pended bytes (a dangling partial sequence becomes the
// U+FFFD replacement per WHATWG) and adopt the rest.
export function readFinalStringChunk(
  decoder: StringDecoder,
  buffer: Uint8Array,
): string {
  return Ant.decodeFinal(decoder, buffer);
}
