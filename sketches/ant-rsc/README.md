# Ant + Rust/Axum native RSC streaming (sketch)

A concrete starting point for patching React's `react-server` host config so a
Flight (RSC) render streams its bytes straight into an Axum response body, with
the byte work done natively in the Ant Silver engine + Rust instead of JS.

> Status: **design sketch**, not compiled/tested. The copy path uses only Ant
> APIs confirmed present in `include/internal.h`. The borrow path is an opt-in
> optimization and is flagged where it needs embedder glue.

## Why this is fast on Ant specifically

Ant stores strings as **UTF-8 inline** with a precomputed byte length and an
ASCII flag (`ant_flat_string_t`, `include/internal.h:296`), and its string heap
is **non-moving** mark-sweep (`src/gc/strings.c`, `src/gc/ropes.c`). That gives
three properties V8 doesn't hand you for free:

| Operation | On Ant |
| --- | --- |
| `stringToChunk` | identity — strings never get touched until flush |
| "encode" a chunk | `memcpy` of already-UTF-8 bytes, **no transcoding** |
| `byteLengthOfChunk` | read `flat->len`, **O(1), no scan** |
| hold a byte pointer across an async flush | safe — strings don't move |

Because `byteLengthOfChunk` is essentially free, we provide it **non-null**,
which flips Flight into routing large strings (>= 1024 B) out of the
`JSON.stringify` payload as raw length-prefixed text rows
(`ReactFlightServer.js` `serializeLargeTextString` / `emitTextChunk`). That is
the biggest structural win for large Flight payloads.

## Files

- `ReactServerStreamConfigAnt.js` — the `react-server` stream config. `Chunk =
  string`; every byte op is a native call. Drop-in peer of
  `ReactServerStreamConfigNode.js`.
- `ant_flight_native.c` — C glue exposing `ant:flight-native` to JS, using
  `ant_str_flat_ptr` / `str_materialize` / `js_get_native`.
- `flight_sink.rs` — the Rust `FlightSink` (bounded channel + `BytesMut`), the
  `FlightBody` stream for `Body::from_stream`, and the drain→`startFlowing`
  wake.

## Data flow

```
React render ──► completedRegularChunks (JS strings)
   │ flushCompletedChunks: beginWriting → writeChunkAndReturn* → completeWriting
   ▼
ant_flight_native.c  (flat->bytes,len)        single JS thread
   │ small: flight_sink_write_copy  → memcpy into BytesMut
   │ large: flight_sink_write_borrowed → zero-copy Bytes (pinned string)
   ▼
FlightSink: seal BytesMut at 32 KB / completeWriting → Bytes
   │ tokio::mpsc(cap 16).try_send
   ▼  (Tokio worker thread)
FlightBody (ReceiverStream) ── poll_next ──► axum::body::Body::from_stream
   │ on each pull a permit frees → js.schedule_resume()
   ▼
js_call_start_flowing(request, destination)  ── back on JS thread
   └► React startFlowing → next flush
```

## Backpressure

React's protocol (`flushCompletedChunks`): `writeChunkAndReturn` returning
`false` parks the stream (`request.destination = null`) until the host calls
`startFlowing(request, destination)` again — exactly like the Node renderer's
`'drain'` handler (`ReactFlightDOMServerNode.js:216`).

Here the bounded channel *is* the backpressure signal:
- `try_send` Ok → return `true`.
- channel Full → stash the frame, return `false` → React parks.
- Axum pulls a frame → permit frees → `FlightBody::poll_next` calls
  `schedule_resume()` → `startFlowing` → React resumes (it no-ops if already
  flowing, so spurious wakes are harmless).

## Wiring into the React build

1. Add an inlined host config entry mapping the `react-server-dom-*` Ant build
   to `ReactServerStreamConfigAnt` (see `scripts/shared/inlinedHostConfigs.js`
   and how `ReactServerStreamConfig` is forked per renderer).
2. Provide an entrypoint analogous to `renderToReadableStream`
   (`ReactFlightDOMServerNode.js`) that:
   - creates the `FlightSink` + `Receiver` (`FlightSink::new`),
   - builds the Destination object and `js_set_native(dest, sink, FLIGHT_SINK_TAG)`,
   - calls `startWork(request)` then `startFlowing(request, destination)`,
   - returns `Body::from_stream(FlightBody::new(rx, js))` to Axum.
3. Implement the embedder stubs: `js_call_start_flowing`, `flight_pin_string` /
   `flight_release_root` (borrow path only), `js_typedarray_bytes`, and the
   `scheduleWork` / `fastHash` / `base64Encode` exports noted in the C file.

## Recommended rollout

1. Ship the **copy path only** (`flight_sink_write_copy` for everything). It's
   the safe baseline and already removes `TextEncoder`, the 4 KB view buffering,
   and all per-chunk `Uint8Array` allocation.
2. Provide `byteLengthOfChunk` non-null from day one — biggest win for large
   Flight payloads, no extra risk.
3. Add the **borrow path** for `len >= BORROW_MIN` only after profiling, and
   only once the JS-side pin (`flight_pin_string`/`flight_release_root`) is in
   place. It removes the memcpy for the bulk bytes of large payloads.
4. Leave `JSON.stringify` alone — it's native in Ant Silver and structurally
   can't be offloaded (the replacer trampolines back into JS per node).
