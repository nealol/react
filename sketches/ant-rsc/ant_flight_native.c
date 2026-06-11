/*
 * SKETCH: C glue exposing the Rust FlightSink to JS as the `ant:flight-native`
 * module used by ReactServerStreamConfigAnt.js.
 *
 * Native function convention (observed in Ant):
 *   ant_value_t fn(ant_t *js, ant_value_t this_val, ant_value_t *args, int nargs)
 * registered with ANT_CFUNC / js_mkfun_dyn.
 *
 * The Destination passed from JS is a plain object carrying a pointer to the
 * Rust FlightSink, attached with js_set_native(obj, sink, FLIGHT_SINK_TAG).
 *
 * Key Ant facts this relies on (all from include/internal.h):
 *   - ant_flat_string_t { ant_offset_t len; uint8_t is_ascii; char bytes[]; }
 *     stores UTF-8 bytes inline with a precomputed byte length.   (line 296)
 *   - ant_str_flat_ptr(value) -> flat struct, or NULL for ropes/large strings.
 *   - str_materialize(js, value) / rope_flatten(js, value) flatten to contiguous
 *     UTF-8 (result is cached on the rope).
 *   - The string heap is non-moving (src/gc/strings.c, ropes.c), so a pointer
 *     into flat->bytes is stable while the string stays reachable.
 */

#include "ant.h"
#include "internal.h"
#include "ptr.h"

#define FLIGHT_SINK_TAG 0x464C4754u /* 'FLGT' */

/* ---- Rust FFI (flight_sink.rs) ---- */
extern int    flight_sink_write_copy(void *sink, const char *ptr, size_t len);
extern int    flight_sink_write_borrowed(void *sink, const char *ptr, size_t len, uint64_t token);
extern void   flight_sink_complete_writing(void *sink);
extern void   flight_sink_close(void *sink);

/* Strings >= this go through the zero-copy borrow path (matches Flight's
 * large-text outlining threshold). Tune against your payloads. */
#define BORROW_MIN 1024u

/* Pull the FlightSink out of the Destination object. */
static inline void *sink_of(ant_value_t dest) {
  return js_get_native(dest, FLIGHT_SINK_TAG);
}

/* Resolve any string value to (bytes,len) of contiguous UTF-8. Flattens ropes
 * (cached afterward). Returns NULL on non-string. */
static const char *flat_bytes(ant_t *js, ant_value_t v, size_t *out_len) {
  ant_flat_string_t *flat = ant_str_flat_ptr(v);
  if (flat == NULL) {
    /* rope or large/non-flat: materialize to a contiguous flat string */
    v = str_materialize(js, v);
    flat = ant_str_flat_ptr(v);
    if (flat == NULL) return NULL;
  }
  *out_len = (size_t)flat->len; /* O(1): stored byte length, no scan */
  return flat->bytes;
}

/* writeString(dest, str) -> bool hasCapacity */
static ant_value_t js_write_string(ant_t *js, ant_value_t this_val,
                                   ant_value_t *args, int nargs) {
  (void)this_val;
  if (nargs < 2) return js_false;
  void *sink = sink_of(args[0]);
  if (!sink) return js_false;

  size_t len = 0;
  const char *bytes = flat_bytes(js, args[1], &len);
  if (!bytes) return js_false;

  int has_capacity;
  if (len >= BORROW_MIN) {
    /* OPTIONAL borrow path: pin the JS string so its bytes outlive this call,
     * then let Rust wrap them in a Bytes with zero copy. The pin is released
     * when that Bytes drops (flight_release_root, below). Ant's C roots are
     * stack-disciplined (src/gc/roots.c), so we pin JS-side instead. */
    uint64_t token = flight_pin_string(js, args[0] /*dest*/, args[1] /*str*/);
    has_capacity = flight_sink_write_borrowed(sink, bytes, len, token);
  } else {
    /* default path: memcpy already-UTF-8 bytes into the BytesMut. Safe even if
     * the string is GC'd right after, because Rust copied. */
    has_capacity = flight_sink_write_copy(sink, bytes, len);
  }
  return js_bool(has_capacity);
}

/* writeBinary(dest, u8) -> bool hasCapacity */
static ant_value_t js_write_binary(ant_t *js, ant_value_t this_val,
                                   ant_value_t *args, int nargs) {
  (void)this_val;
  if (nargs < 2) return js_false;
  void *sink = sink_of(args[0]);
  if (!sink) return js_false;

  size_t len = 0;
  /* Ant typed-array accessor; returns the backing bytes + byteLength. */
  const char *bytes = (const char *)js_typedarray_bytes(js, args[1], &len);
  if (!bytes) return js_false;
  /* Binary chunks are always copied: the ArrayBuffer may be transferable. */
  return js_bool(flight_sink_write_copy(sink, bytes, len));
}

/* byteLength(str) -> number. O(1) field read; this is what makes Flight outline
 * large strings out of JSON.stringify. */
static ant_value_t js_byte_length(ant_t *js, ant_value_t this_val,
                                  ant_value_t *args, int nargs) {
  (void)this_val;
  if (nargs < 1) return js_mknum(0);
  ant_flat_string_t *flat = ant_str_flat_ptr(args[0]);
  if (flat) return js_mknum((double)flat->len);
  /* rope: its total byte length is tracked without flattening */
  return js_mknum((double)str_len_fast(js, args[0]));
}

/* beginWriting / flushBuffered / completeWriting / close */
static ant_value_t js_begin_writing(ant_t *js, ant_value_t t, ant_value_t *a, int n) {
  (void)js; (void)t; (void)n;
  /* The Rust side keeps a persistent BytesMut per sink; nothing to reset here
   * beyond retrying any parked frame, which completeWriting/write handle. */
  return js_undefined;
}
static ant_value_t js_flush_buffered(ant_t *js, ant_value_t t, ant_value_t *a, int n) {
  (void)js; (void)t;
  if (n >= 1) { void *s = sink_of(a[0]); if (s) flight_sink_complete_writing(s); }
  return js_undefined;
}
static ant_value_t js_complete_writing(ant_t *js, ant_value_t t, ant_value_t *a, int n) {
  (void)js; (void)t;
  if (n >= 1) { void *s = sink_of(a[0]); if (s) flight_sink_complete_writing(s); }
  return js_undefined;
}
static ant_value_t js_close(ant_t *js, ant_value_t t, ant_value_t *a, int n) {
  (void)js; (void)t;
  if (n >= 1) { void *s = sink_of(a[0]); if (s) flight_sink_close(s); }
  return js_undefined;
}

/* Called by flight_sink.rs (js_call_start_flowing) on the JS thread after a
 * drain, to resume React's flush. Looks up the JS startFlowing export and the
 * (request, destination) pair, then calls it. Wiring is embedder-specific. */
void js_call_start_flowing(void *request, void *destination) {
  /* js_call(js, start_flowing_fn, undefined, {request, destination}, 2); */
  (void)request; (void)destination;
}

/* ---- borrow-path pin table (only needed if BORROW_MIN path is enabled) ----
 * flight_pin_string stores `str` in a JS array hung off `dest` (a normal GC
 * root) and returns its index as the token. flight_release_root (called from
 * the Bytes drop via the Rust side) clears that slot so the string can be
 * collected. Using a JS array sidesteps the lack of an arbitrary-lifetime C
 * root unregister API in Ant. */
uint64_t flight_pin_string(ant_t *js, ant_value_t dest, ant_value_t str);
void     flight_release_root(uint64_t token); /* clears the pin slot */

/* Module install: expose the functions above as `ant:flight-native`. */
void ant_flight_native_install(ant_t *js, ant_value_t exports) {
  js_mkprop_fast(js, exports, "writeString", 11, js_mkfun_dyn(js_write_string));
  js_mkprop_fast(js, exports, "writeBinary", 11, js_mkfun_dyn(js_write_binary));
  js_mkprop_fast(js, exports, "byteLength", 10, js_mkfun_dyn(js_byte_length));
  js_mkprop_fast(js, exports, "beginWriting", 12, js_mkfun_dyn(js_begin_writing));
  js_mkprop_fast(js, exports, "flushBuffered", 13, js_mkfun_dyn(js_flush_buffered));
  js_mkprop_fast(js, exports, "completeWriting", 15, js_mkfun_dyn(js_complete_writing));
  js_mkprop_fast(js, exports, "close", 5, js_mkfun_dyn(js_close));
  /* scheduleWork, fastHash, base64Encode, closeWithError omitted for brevity:
   * scheduleWork -> post to the engine loop; fastHash -> xxhash; base64Encode ->
   * include/base64.h; closeWithError -> flight_sink_close + record the error. */
}
