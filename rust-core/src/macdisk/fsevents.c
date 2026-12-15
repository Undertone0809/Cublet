#include <CoreServices/CoreServices.h>
#include <CoreFoundation/CoreFoundation.h>
#include <dispatch/dispatch.h>

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef void (*CubletFSEventCallback)(void *context, const char *path,
                                      uint64_t event_id, uint32_t flags);

typedef struct {
  FSEventStreamRef stream;
  dispatch_queue_t queue;
  CubletFSEventCallback callback;
  void *context;
} CubletFSEventStream;

static void cublet_fsevents_callback(ConstFSEventStreamRef stream,
                                      void *context, size_t event_count,
                                      void *event_paths,
                                      const FSEventStreamEventFlags *flags,
                                      const FSEventStreamEventId *event_ids) {
  (void)stream;
  CubletFSEventStream *handle = (CubletFSEventStream *)context;
  const char *const *paths = (const char *const *)event_paths;
  for (size_t index = 0; index < event_count; index++) {
    const char *path = (flags[index] & kFSEventStreamEventFlagHistoryDone)
                           ? NULL
                           : paths[index];
    handle->callback(handle->context, path, (uint64_t)event_ids[index],
                     (uint32_t)flags[index]);
  }
}

static void cublet_fsevents_queue_barrier(void *context) { (void)context; }

uint64_t cublet_fsevents_current_event_id(void) {
  return (uint64_t)FSEventsGetCurrentEventId();
}

char *cublet_fsevents_volume_uuid_for_dev(uint64_t raw_dev) {
  dev_t dev = (dev_t)raw_dev;
  if ((uint64_t)dev != raw_dev) {
    return NULL;
  }

  CFUUIDRef uuid = FSEventsCopyUUIDForDevice(dev);
  if (uuid == NULL) {
    return NULL;
  }
  CFStringRef uuid_string = CFUUIDCreateString(kCFAllocatorDefault, uuid);
  CFRelease(uuid);
  if (uuid_string == NULL) {
    return NULL;
  }

  char buffer[64];
  Boolean converted = CFStringGetCString(uuid_string, buffer, sizeof(buffer),
                                         kCFStringEncodingUTF8);
  CFRelease(uuid_string);
  if (!converted) {
    return NULL;
  }
  return strdup(buffer);
}

void cublet_fsevents_free_string(char *value) { free(value); }

void *cublet_fsevents_stream_create(const char *const *paths, size_t path_count,
                                    uint64_t since_event_id, double latency,
                                    void *context,
                                    CubletFSEventCallback callback) {
  if (paths == NULL || path_count == 0 || callback == NULL) {
    return NULL;
  }

  CFMutableArrayRef watched_paths =
      CFArrayCreateMutable(kCFAllocatorDefault, (CFIndex)path_count,
                           &kCFTypeArrayCallBacks);
  if (watched_paths == NULL) {
    return NULL;
  }
  for (size_t index = 0; index < path_count; index++) {
    if (paths[index] == NULL) {
      CFRelease(watched_paths);
      return NULL;
    }
    CFStringRef path = CFStringCreateWithCString(
        kCFAllocatorDefault, paths[index], kCFStringEncodingUTF8);
    if (path == NULL) {
      CFRelease(watched_paths);
      return NULL;
    }
    CFArrayAppendValue(watched_paths, path);
    CFRelease(path);
  }

  CubletFSEventStream *handle = calloc(1, sizeof(*handle));
  if (handle == NULL) {
    CFRelease(watched_paths);
    return NULL;
  }
  handle->callback = callback;
  handle->context = context;
  handle->queue = dispatch_queue_create("cc.zeeland.cublet.fsevents",
                                        DISPATCH_QUEUE_SERIAL);
  if (handle->queue == NULL) {
    CFRelease(watched_paths);
    free(handle);
    return NULL;
  }

  FSEventStreamContext stream_context = {0};
  stream_context.info = handle;
  FSEventStreamCreateFlags create_flags =
      kFSEventStreamCreateFlagNoDefer |
      kFSEventStreamCreateFlagWatchRoot |
      kFSEventStreamCreateFlagFileEvents;
#if defined(__MAC_10_15) && __MAC_OS_X_VERSION_MAX_ALLOWED >= __MAC_10_15
  // FullHistory is an enum constant, not a preprocessor macro. Replay the
  // entire chunk containing a saved cursor, including older invalidations.
  if (since_event_id != kFSEventStreamEventIdSinceNow) {
    if (__builtin_available(macOS 10.15, *)) {
      create_flags |= kFSEventStreamCreateFlagFullHistory;
    }
  }
#endif
  handle->stream = FSEventStreamCreate(
      kCFAllocatorDefault, cublet_fsevents_callback, &stream_context,
      watched_paths, (FSEventStreamEventId)since_event_id, latency,
      create_flags);
  CFRelease(watched_paths);
  if (handle->stream == NULL) {
    goto fail;
  }

  FSEventStreamSetDispatchQueue(handle->stream, handle->queue);
  if (!FSEventStreamStart(handle->stream)) {
    FSEventStreamInvalidate(handle->stream);
    FSEventStreamRelease(handle->stream);
    handle->stream = NULL;
    goto fail;
  }
  return handle;

fail:
#if !OS_OBJECT_USE_OBJC
  dispatch_release(handle->queue);
#endif
  free(handle);
  return NULL;
}

void cublet_fsevents_stream_flush_sync(void *raw_handle) {
  CubletFSEventStream *handle = (CubletFSEventStream *)raw_handle;
  if (handle == NULL || handle->stream == NULL || handle->queue == NULL) {
    return;
  }
  FSEventStreamFlushSync(handle->stream);
  // FSEvents delivers callbacks on this serial queue. This barrier ensures
  // callbacks submitted by FlushSync have finished before Rust snapshots them.
  dispatch_sync_f(handle->queue, NULL, cublet_fsevents_queue_barrier);
}

void cublet_fsevents_stream_destroy(void *raw_handle) {
  CubletFSEventStream *handle = (CubletFSEventStream *)raw_handle;
  if (handle == NULL) {
    return;
  }
  if (handle->stream != NULL) {
    FSEventStreamStop(handle->stream);
    FSEventStreamInvalidate(handle->stream);
    dispatch_sync_f(handle->queue, NULL, cublet_fsevents_queue_barrier);
    FSEventStreamRelease(handle->stream);
  }
#if !OS_OBJECT_USE_OBJC
  if (handle->queue != NULL) {
    dispatch_release(handle->queue);
  }
#endif
  free(handle);
}
