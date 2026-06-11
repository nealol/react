// SKETCH: Rust side of the Ant <-> React Flight streaming bridge.
//
// One FlightSink per in-flight request. React (running inside the embedded Ant
// engine, single-threaded) calls the C glue (ant_flight_native.c), which calls
// the extern "C" functions at the bottom of this file. Bytes flow out through a
// bounded channel whose receiver becomes the Axum response body.
//
// Threading model: the JS engine runs on one thread ("the JS thread"). The
// channel Sender is used only from that thread. Axum polls the Receiver on a
// Tokio worker; when it takes an item, a permit frees and we must wake the JS
// thread to resume flowing (React's backpressure protocol). We do that by
// hopping back onto the JS thread's loop and calling startFlowing.

use bytes::{BufMut, Bytes, BytesMut};
use std::os::raw::{c_char, c_int};
use tokio::sync::mpsc;

// Tunables.
const CHANNEL_CAP: usize = 16; // frames in flight before we apply backpressure
const FLUSH_THRESHOLD: usize = 32 * 1024; // seal a frame when the buffer grows past this
const BORROW_MIN: usize = 1024; // strings >= this are candidates for zero-copy borrow

/// Owns the write-side state for one request. Boxed and handed to JS as the
/// Destination's native pointer (js_set_native).
pub struct FlightSink {
    tx: mpsc::Sender<Bytes>,
    buf: BytesMut,
    // True if the last send succeeded / a permit is available. Mirrored back to
    // React as the writeChunkAndReturn boolean.
    has_capacity: bool,
    // A handle back into the JS engine so the drain wake can re-enter and call
    // startFlowing(request, destination). Opaque; defined by the embedder.
    js: JsResumeHandle,
}

impl FlightSink {
    /// Create a sink + the Receiver side. The caller turns the Receiver into an
    /// Axum body and the FlightSink pointer into the JS Destination.
    pub fn new(js: JsResumeHandle) -> (Box<FlightSink>, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAP);
        let sink = Box::new(FlightSink {
            tx,
            buf: BytesMut::with_capacity(FLUSH_THRESHOLD),
            has_capacity: true,
            js,
        });
        (sink, rx)
    }

    #[inline]
    fn append(&mut self, bytes: &[u8]) {
        self.buf.put_slice(bytes);
        if self.buf.len() >= FLUSH_THRESHOLD {
            self.seal_and_send();
        }
    }

    /// Seal the current buffer into a Bytes and try to push it. Sets
    /// has_capacity=false if the channel is full (backpressure).
    fn seal_and_send(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let frame = self.buf.split().freeze(); // O(1) handoff, no copy
        self.send_frame(frame);
    }

    fn send_frame(&mut self, frame: Bytes) {
        match self.tx.try_send(frame) {
            Ok(()) => {
                self.has_capacity = true;
            }
            Err(mpsc::error::TrySendError::Full(frame)) => {
                // Park the frame on the front of the buffer-less path: stash it
                // so the next flush (after drain) sends it before anything else.
                self.pending = Some(frame);
                self.has_capacity = false;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                // Receiver (Axum body) was dropped; the client went away.
                self.has_capacity = false;
            }
        }
    }
}

// NOTE: `pending` elided from the struct above for brevity in the field list;
// in the real type it is `pending: Option<Bytes>` and `begin_writing` retries
// it first. Shown here to keep the control flow honest.

// ---------------------------------------------------------------------------
// extern "C" surface called by ant_flight_native.c
// ---------------------------------------------------------------------------

/// Copy path: `ptr/len` point at already-UTF-8 bytes inside an Ant flat string
/// (stable: Ant's string heap is non-moving mark-sweep). We memcpy into the
/// BytesMut, so we do NOT need to keep the JS string alive past this call.
/// Returns 1 if the sink still has capacity, 0 to request backpressure.
#[no_mangle]
pub extern "C" fn flight_sink_write_copy(
    sink: *mut FlightSink,
    ptr: *const c_char,
    len: usize,
) -> c_int {
    let sink = unsafe { &mut *sink };
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    sink.append(bytes);
    sink.has_capacity as c_int
}

/// Borrow path (optimization, opt-in from the C glue for len >= BORROW_MIN):
/// wrap the string's UTF-8 bytes in a Bytes WITHOUT copying. `root_token` is an
/// opaque id the C glue uses to keep the JS string pinned (see ant_flight_native.c
/// — Ant's C roots are stack-disciplined, so the pin is held JS-side and released
/// when this Bytes is dropped via flight_release_root). The string heap is
/// non-moving, so the pointer stays valid for the pin's lifetime.
#[no_mangle]
pub extern "C" fn flight_sink_write_borrowed(
    sink: *mut FlightSink,
    ptr: *const c_char,
    len: usize,
    root_token: u64,
) -> c_int {
    let sink = unsafe { &mut *sink };
    // Flush whatever small stuff is buffered first so ordering is preserved.
    sink.seal_and_send();
    let frame = unsafe { bytes_from_pinned_string(ptr as *const u8, len, root_token) };
    sink.send_frame(frame);
    sink.has_capacity as c_int
}

#[no_mangle]
pub extern "C" fn flight_sink_byte_length(ptr: *const c_char, len: usize) -> usize {
    // Ant gives us len directly from ant_flat_string_t.len; this exists only for
    // the binary/edge cases. No scan.
    let _ = ptr;
    len
}

#[no_mangle]
pub extern "C" fn flight_sink_complete_writing(sink: *mut FlightSink) {
    let sink = unsafe { &mut *sink };
    sink.seal_and_send();
}

#[no_mangle]
pub extern "C" fn flight_sink_close(sink: *mut FlightSink) {
    let sink = unsafe { &mut *sink };
    sink.seal_and_send();
    // Dropping the Sender ends the Receiver stream -> Axum body completes.
    // The Box is freed by flight_sink_free once JS releases the Destination.
}

#[no_mangle]
pub extern "C" fn flight_sink_free(sink: *mut FlightSink) {
    if !sink.is_null() {
        drop(unsafe { Box::from_raw(sink) });
    }
}

// ---------------------------------------------------------------------------
// Drain -> startFlowing wake
// ---------------------------------------------------------------------------
//
// Wrap the Receiver so that every time Axum pulls a frame (freeing a permit) we
// schedule a resume on the JS thread. React's startFlowing is a no-op if it's
// already flowing, so an occasional spurious wake is harmless.

use futures_util::Stream;
use std::pin::Pin;
use std::task::{Context, Poll};

pub struct FlightBody {
    rx: mpsc::Receiver<Bytes>,
    js: JsResumeHandle,
}

impl FlightBody {
    pub fn new(rx: mpsc::Receiver<Bytes>, js: JsResumeHandle) -> Self {
        FlightBody { rx, js }
    }
}

impl Stream for FlightBody {
    type Item = Result<Bytes, std::convert::Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(frame)) => {
                // A permit just freed. Ask the JS thread to resume flowing.
                self.js.schedule_resume();
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

// Build the response: `axum::body::Body::from_stream(FlightBody::new(rx, js))`.

// ---------------------------------------------------------------------------
// Embedder-provided glue (defined wherever you own the Ant engine handle)
// ---------------------------------------------------------------------------

/// A way to re-enter the JS thread and call, on it,
/// `startFlowing(request, destination)`. Typically this posts a task to the
/// same loop that backs scheduleWork in ReactServerStreamConfigAnt.js.
#[derive(Clone)]
pub struct JsResumeHandle {
    /* engine loop handle + the (request, destination) pair, opaque */
}
impl JsResumeHandle {
    pub fn schedule_resume(&self) {
        // post: js_call_start_flowing(request, destination) on the JS thread
        unsafe { js_call_start_flowing(self.request_ptr(), self.destination_ptr()) }
    }
    fn request_ptr(&self) -> *mut core::ffi::c_void { core::ptr::null_mut() }
    fn destination_ptr(&self) -> *mut core::ffi::c_void { core::ptr::null_mut() }
}

extern "C" {
    // Implemented in ant_flight_native.c: invokes the JS startFlowing export.
    fn js_call_start_flowing(request: *mut core::ffi::c_void, destination: *mut core::ffi::c_void);
    // Builds a Bytes that borrows pinned string memory and, on drop, calls back
    // into C to release the JS-side pin. Implemented near ant_flight_native.c.
    fn bytes_from_pinned_string_impl(ptr: *const u8, len: usize, token: u64) -> *mut core::ffi::c_void;
}

unsafe fn bytes_from_pinned_string(ptr: *const u8, len: usize, token: u64) -> Bytes {
    // In practice: use bytes::Bytes with a custom Vtable/owner whose Drop calls
    // flight_release_root(token). Sketched as a helper to keep this file focused.
    let _ = bytes_from_pinned_string_impl(ptr, len, token);
    Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, len)) // placeholder
}
