#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]

use crate::types::{AppError, ErrorCode};
use std::{
    ffi::{c_char, c_void, CStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr,
    sync::mpsc::Sender,
};

type CFIndex = isize;
type Boolean = u8;
type CFStringEncoding = u32;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type CFTypeRef = *const c_void;
type CFTimeInterval = f64;
type FSEventStreamRef = *mut c_void;
type ConstFSEventStreamRef = *const c_void;
type FSEventStreamEventFlags = u32;
type FSEventStreamEventId = u64;
type FSEventStreamCreateFlags = u32;
type DispatchQueueRef = *mut c_void;
type DispatchFunction = unsafe extern "C" fn(*mut c_void);

type FSEventStreamCallback = unsafe extern "C" fn(
    ConstFSEventStreamRef,
    *mut c_void,
    usize,
    *mut c_void,
    *const FSEventStreamEventFlags,
    *const FSEventStreamEventId,
);

type CFArrayRetainCallBack = unsafe extern "C" fn(CFAllocatorRef, *const c_void) -> *const c_void;
type CFArrayReleaseCallBack = unsafe extern "C" fn(CFAllocatorRef, *const c_void);
type CFArrayCopyDescriptionCallBack = unsafe extern "C" fn(*const c_void) -> CFStringRef;
type CFArrayEqualCallBack = unsafe extern "C" fn(*const c_void, *const c_void) -> Boolean;

#[repr(C)]
struct CFArrayCallBacks {
    version: CFIndex,
    retain: Option<CFArrayRetainCallBack>,
    release: Option<CFArrayReleaseCallBack>,
    copy_description: Option<CFArrayCopyDescriptionCallBack>,
    equal: Option<CFArrayEqualCallBack>,
}

#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *mut FSEventStreamContext,
        paths_to_watch: CFArrayRef,
        since_when: FSEventStreamEventId,
        latency: CFTimeInterval,
        flags: FSEventStreamCreateFlags,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: DispatchQueueRef);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> Boolean;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        allocator: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: CFStringEncoding,
        is_external_representation: Boolean,
    ) -> CFStringRef;
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    fn CFRelease(cf: CFTypeRef);
    #[link_name = "kCFTypeArrayCallBacks"]
    static KCF_TYPE_ARRAY_CALLBACKS: CFArrayCallBacks;
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueRef;
    fn dispatch_sync_f(queue: DispatchQueueRef, context: *mut c_void, work: DispatchFunction);
    fn dispatch_release(object: DispatchQueueRef);
}

const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x08000100;
const K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW: FSEventStreamEventId = u64::MAX;
const K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER: FSEventStreamCreateFlags = 0x00000002;
const K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS: FSEventStreamCreateFlags = 0x00000010;
const LATENCY_SECONDS: CFTimeInterval = 0.1;
const QUEUE_LABEL: &[u8] = b"treering.fsevents\0";

fn unavailable(message: &str) -> AppError {
    AppError::new("", ErrorCode::RepoUnavailable, message, false)
}

pub(super) struct EventStream {
    stream: FSEventStreamRef,
    queue: DispatchQueueRef,
    context: *mut Sender<PathBuf>,
}

// SAFETY: an `EventStream` owns the only references to its stream, dispatch
// queue and boxed sender. The stream and queue are safe to stop/release from a
// thread other than the one that created them, the sender is Send + Sync, and
// mutation is only exposed through `&mut self` or by consuming `self`.
unsafe impl Send for EventStream {}

impl EventStream {
    pub(super) fn start(paths: &[PathBuf], sender: Sender<PathBuf>) -> Result<Self, AppError> {
        if paths.is_empty() {
            return Err(unavailable("没有可监听的仓库路径"));
        }

        let mut strings = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = path.as_os_str().as_bytes();
            let len = match CFIndex::try_from(bytes.len()) {
                Ok(len) => len,
                Err(_) => {
                    release_strings(&strings);
                    return Err(unavailable("监听路径过长"));
                }
            };
            if bytes.contains(&0) {
                release_strings(&strings);
                return Err(unavailable("监听路径包含 NUL"));
            }
            // SAFETY: `bytes` and `len` describe one live path byte slice;
            // CoreFoundation copies the bytes into the new string.
            let string = unsafe {
                CFStringCreateWithBytes(ptr::null(), bytes.as_ptr(), len, K_CF_STRING_ENCODING_UTF8, 0)
            };
            if string.is_null() {
                release_strings(&strings);
                return Err(unavailable("无法创建监听路径字符串"));
            }
            strings.push(string);
        }

        let values: Vec<CFTypeRef> = strings.iter().copied().collect();
        let num_values = CFIndex::try_from(values.len()).unwrap_or(CFIndex::MAX);
        // SAFETY: `values` holds live CFString references and the type callback
        // table retains them in the new array.
        let array = unsafe {
            CFArrayCreate(ptr::null(), values.as_ptr(), num_values, ptr::addr_of!(KCF_TYPE_ARRAY_CALLBACKS))
        };
        if array.is_null() {
            release_strings(&strings);
            return Err(unavailable("无法创建监听路径数组"));
        }
        release_strings(&strings);

        let context = Box::into_raw(Box::new(sender));
        let mut stream_context = FSEventStreamContext {
            version: 0,
            info: context.cast(),
            retain: None,
            release: None,
            copy_description: None,
        };
        // SAFETY: the context is live for this call and its fields are copied
        // into the stream; the array is a live CFArray of CFStrings; the
        // callback and flags match the SDK declaration.
        let stream = unsafe {
            FSEventStreamCreate(
                ptr::null(),
                callback,
                &mut stream_context,
                array,
                K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW,
                LATENCY_SECONDS,
                K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS | K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER,
            )
        };
        // SAFETY: the stream retained the array during creation.
        unsafe { CFRelease(array) };
        if stream.is_null() {
            // SAFETY: `context` came from `Box::into_raw` and was never copied
            // into a live stream because creation failed.
            unsafe { drop(Box::from_raw(context)) };
            return Err(unavailable("无法创建 FSEvents 流"));
        }

        // SAFETY: the label is a static NUL-terminated C string and NULL asks
        // for the SDK's default serial queue attributes.
        let queue = unsafe { dispatch_queue_create(QUEUE_LABEL.as_ptr().cast(), ptr::null()) };
        if queue.is_null() {
            // SAFETY: the stream was created but never scheduled, so it can be
            // released directly; the context was never exposed to a callback.
            unsafe {
                FSEventStreamRelease(stream);
                drop(Box::from_raw(context));
            }
            return Err(unavailable("无法创建监听调度队列"));
        }

        // SAFETY: both references are live and owned by this function.
        unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
        // SAFETY: the stream was scheduled above; the callback context stays
        // valid until `stop` drains the queue.
        if unsafe { FSEventStreamStart(stream) } == 0 {
            // SAFETY: the stream was scheduled, so invalidate before release;
            // no callback can run after the drain-free stop sequence because
            // start failed.
            unsafe {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
                drop(Box::from_raw(context));
            }
            return Err(unavailable("无法启动 FSEvents 流"));
        }

        Ok(Self { stream, queue, context })
    }

    pub(super) fn stop(&mut self) {
        if !self.stream.is_null() {
            // SAFETY: the stream was started and is still owned by `self`.
            // Stop/Invalidate prevent new callbacks, the synchronous barrier
            // waits for every callback already queued on the serial queue, and
            // only then are the stream and its context released.
            unsafe {
                FSEventStreamStop(self.stream);
                FSEventStreamInvalidate(self.stream);
                if !self.queue.is_null() {
                    dispatch_sync_f(self.queue, ptr::null_mut(), drain);
                }
                FSEventStreamRelease(self.stream);
            }
            self.stream = ptr::null_mut();
        }
        if !self.context.is_null() {
            // SAFETY: `context` is the unique `Box::into_raw` allocation and
            // all callbacks have been drained above.
            unsafe { drop(Box::from_raw(self.context)) };
            self.context = ptr::null_mut();
        }
        if !self.queue.is_null() {
            // SAFETY: the stream has released its queue reference and this is
            // the reference created by `dispatch_queue_create`.
            unsafe { dispatch_release(self.queue) };
            self.queue = ptr::null_mut();
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) { self.stop(); }
}

unsafe extern "C" fn drain(_: *mut c_void) {}

unsafe extern "C" fn callback(
    _stream: ConstFSEventStreamRef,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    _flags: *const FSEventStreamEventFlags,
    _event_ids: *const FSEventStreamEventId,
) {
    if info.is_null() || event_paths.is_null() {
        return;
    }
    // SAFETY: `info` points at the boxed sender that `start` keeps alive until
    // all callbacks are drained; without the CF types flag `event_paths` is a
    // C array of `num_events` NUL-terminated strings.
    unsafe {
        let sender = &*(info.cast::<Sender<PathBuf>>());
        let paths = event_paths.cast::<*const c_char>();
        for index in 0..num_events {
            let path = *paths.add(index);
            if path.is_null() {
                continue;
            }
            let bytes = CStr::from_ptr(path).to_bytes();
            let _ = sender.send(PathBuf::from(OsString::from_vec(bytes.to_vec())));
        }
    }
}

fn release_strings(strings: &[CFStringRef]) {
    for string in strings {
        // SAFETY: each pointer came from a successful CFStringCreateWithBytes.
        unsafe { CFRelease(*string) };
    }
}
