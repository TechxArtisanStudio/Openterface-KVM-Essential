#import <Foundation/Foundation.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreAudio/CoreAudio.h>
#import <AudioToolbox/AudioToolbox.h>

#include "audio_capture.h"

#include <fcntl.h>
#include <math.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

/* ── logging / error details ─────────────────────────────────────────── */

static char g_log_path[1024];
static pthread_mutex_t g_log_mutex = PTHREAD_MUTEX_INITIALIZER;

static char g_last_error[512];
static pthread_mutex_t g_error_mutex = PTHREAD_MUTEX_INITIALIZER;

void op_audio_set_log_path(const char *path) {
    pthread_mutex_lock(&g_log_mutex);
    if (path != NULL && path[0] != '\0') {
        strlcpy(g_log_path, path, sizeof(g_log_path));
    } else {
        g_log_path[0] = '\0';
    }
    pthread_mutex_unlock(&g_log_mutex);
}

static void audio_log(NSString *format, ...) {
    if (g_log_path[0] == '\0') {
        return;
    }
    va_list args;
    va_start(args, format);
    NSString *message = [[NSString alloc] initWithFormat:format arguments:args];
    va_end(args);
    char line[2048];
    int written = snprintf(line, sizeof(line), "%.3f audio: %s\n",
                           [[NSDate date] timeIntervalSince1970],
                           [message UTF8String]);
    if (written <= 0) {
        return;
    }
    pthread_mutex_lock(&g_log_mutex);
    if (g_log_path[0] != '\0') {
        int fd = open(g_log_path, O_WRONLY | O_CREAT | O_APPEND, 0644);
        if (fd >= 0) {
            ssize_t ignored = write(fd, line, (size_t)written);
            (void)ignored;
            close(fd);
        }
    }
    pthread_mutex_unlock(&g_log_mutex);
}

static void set_last_error(const char *format, ...) {
    char buffer[512];
    va_list args;
    va_start(args, format);
    vsnprintf(buffer, sizeof(buffer), format, args);
    va_end(args);
    pthread_mutex_lock(&g_error_mutex);
    strlcpy(g_last_error, buffer, sizeof(g_last_error));
    pthread_mutex_unlock(&g_error_mutex);
    audio_log(@"error: %s", buffer);
}

size_t op_audio_last_error(char *buffer, size_t buffer_len) {
    if (buffer == NULL || buffer_len == 0) {
        return 0;
    }
    pthread_mutex_lock(&g_error_mutex);
    strlcpy(buffer, g_last_error, buffer_len);
    pthread_mutex_unlock(&g_error_mutex);
    return strlen(buffer);
}

static uint64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

static void sleep_ms(int ms) {
    if (ms <= 0) {
        return;
    }
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

static void cfstring_to_c(CFStringRef string, char *out, size_t len) {
    if (out == NULL || len == 0) {
        return;
    }
    out[0] = '\0';
    if (string == NULL) {
        return;
    }
    if (!CFStringGetCString(string, out, (CFIndex)len, kCFStringEncodingUTF8)) {
        out[0] = '\0';
    }
}

static void copy_cfstring_property(AudioObjectID object,
                                   AudioObjectPropertySelector selector,
                                   char *out,
                                   size_t len) {
    if (out == NULL || len == 0) {
        return;
    }
    out[0] = '\0';
    AudioObjectPropertyAddress address = {
        selector,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    CFStringRef value = NULL;
    UInt32 size = (UInt32)sizeof(value);
    if (AudioObjectGetPropertyData(object, &address, 0, NULL, &size, &value) == noErr &&
        value != NULL) {
        cfstring_to_c(value, out, len);
        CFRelease(value);
    }
}

/* ── CoreAudio device enumeration ────────────────────────────────────── */

static pthread_mutex_t g_devices_mutex = PTHREAD_MUTEX_INITIALIZER;
static op_audio_device_t g_devices[64];
static int g_device_count = -1;

static AudioDeviceID default_device(AudioObjectPropertySelector selector) {
    AudioObjectPropertyAddress address = {
        selector,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    AudioDeviceID device = kAudioObjectUnknown;
    UInt32 size = (UInt32)sizeof(device);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, NULL, &size,
                                   &device) != noErr) {
        return kAudioObjectUnknown;
    }
    return device;
}

static uint32_t device_channel_count(AudioDeviceID device, AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyStreamConfiguration,
        scope,
        kAudioObjectPropertyElementMain,
    };
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size) != noErr ||
        size == 0) {
        return 0;
    }
    AudioBufferList *list = (AudioBufferList *)calloc(1, size);
    if (list == NULL) {
        return 0;
    }
    uint32_t channels = 0;
    if (AudioObjectGetPropertyData(device, &address, 0, NULL, &size, list) == noErr) {
        for (UInt32 i = 0; i < list->mNumberBuffers; i++) {
            channels += list->mBuffers[i].mNumberChannels;
        }
    }
    free(list);
    return channels;
}

static int device_is_alive(AudioDeviceID device) {
    if (device == kAudioObjectUnknown) {
        return 0;
    }
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    UInt32 alive = 0;
    UInt32 size = (UInt32)sizeof(alive);
    OSStatus status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &alive);
    return status == noErr && alive != 0;
}

static int copy_device_uid(AudioDeviceID device, char *buffer, size_t buffer_len) {
    if (buffer_len == 0) {
        return 0;
    }
    buffer[0] = '\0';
    CFStringRef cf_uid = NULL;
    UInt32 size = (UInt32)sizeof(cf_uid);
    AudioObjectPropertyAddress address = {
        kAudioDevicePropertyDeviceUID,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    OSStatus status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &cf_uid);
    if (status != noErr || cf_uid == NULL) {
        return 0;
    }
    Boolean ok = CFStringGetCString(cf_uid, buffer, (CFIndex)buffer_len, kCFStringEncodingUTF8);
    CFRelease(cf_uid);
    return ok ? 1 : 0;
}

static AudioDeviceID find_device_by_uid(const char *uid) {
    if (uid == NULL || uid[0] == '\0') {
        return kAudioObjectUnknown;
    }
    // kAudioHardwarePropertyTranslateUIDToDevice is not reliable across all
    // macOS releases (returns an error for USB devices on recent versions), so
    // enumerate the HAL device list and compare kAudioDevicePropertyDeviceUID.
    AudioObjectPropertyAddress list_address = {
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    UInt32 list_size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &list_address, 0, NULL,
                                       &list_size) != noErr ||
        list_size == 0) {
        return kAudioObjectUnknown;
    }
    UInt32 count = list_size / (UInt32)sizeof(AudioDeviceID);
    AudioDeviceID *ids = (AudioDeviceID *)malloc(list_size);
    if (ids == NULL) {
        return kAudioObjectUnknown;
    }
    AudioDeviceID found = kAudioObjectUnknown;
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &list_address, 0, NULL, &list_size,
                                   ids) == noErr) {
        char buffer[256];
        for (UInt32 index = 0; index < count; index++) {
            if (copy_device_uid(ids[index], buffer, sizeof(buffer)) &&
                strcmp(buffer, uid) == 0) {
                found = ids[index];
                break;
            }
        }
    }
    free(ids);
    return found;
}

static void collect_devices(void) {
    pthread_mutex_lock(&g_devices_mutex);
    g_device_count = 0;
    AudioObjectPropertyAddress list_address = {
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    };
    UInt32 list_size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &list_address, 0, NULL,
                                       &list_size) != noErr ||
        list_size == 0) {
        pthread_mutex_unlock(&g_devices_mutex);
        return;
    }
    UInt32 count = list_size / (UInt32)sizeof(AudioDeviceID);
    AudioDeviceID *ids = (AudioDeviceID *)calloc(count, sizeof(AudioDeviceID));
    if (ids == NULL) {
        pthread_mutex_unlock(&g_devices_mutex);
        return;
    }
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &list_address, 0, NULL,
                                   &list_size, ids) != noErr) {
        free(ids);
        pthread_mutex_unlock(&g_devices_mutex);
        return;
    }
    AudioDeviceID default_input = default_device(kAudioHardwarePropertyDefaultInputDevice);
    AudioDeviceID default_output = default_device(kAudioHardwarePropertyDefaultOutputDevice);

    for (UInt32 i = 0; i < count && g_device_count < 64; i++) {
        AudioDeviceID device = ids[i];
        op_audio_device_t entry;
        memset(&entry, 0, sizeof(entry));
        copy_cfstring_property(device, kAudioObjectPropertyName, entry.name,
                               sizeof(entry.name));
        copy_cfstring_property(device, kAudioDevicePropertyDeviceUID, entry.uid,
                               sizeof(entry.uid));
        copy_cfstring_property(device, kAudioDevicePropertyModelUID, entry.model_uid,
                               sizeof(entry.model_uid));
        copy_cfstring_property(device, kAudioObjectPropertyManufacturer, entry.manufacturer,
                               sizeof(entry.manufacturer));

        AudioObjectPropertyAddress transport_address = {
            kAudioDevicePropertyTransportType,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        UInt32 transport = 0;
        UInt32 transport_size = (UInt32)sizeof(transport);
        if (AudioObjectGetPropertyData(device, &transport_address, 0, NULL, &transport_size,
                                       &transport) == noErr) {
            entry.transport = transport;
        }

        AudioObjectPropertyAddress rate_address = {
            kAudioDevicePropertyNominalSampleRate,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        Float64 rate = 0;
        UInt32 rate_size = (UInt32)sizeof(rate);
        if (AudioObjectGetPropertyData(device, &rate_address, 0, NULL, &rate_size, &rate) ==
                noErr &&
            rate > 0) {
            entry.sample_rate = (uint32_t)llround(rate);
        }

        entry.input_channels =
            device_channel_count(device, kAudioDevicePropertyScopeInput);
        entry.output_channels =
            device_channel_count(device, kAudioDevicePropertyScopeOutput);
        entry.has_input = entry.input_channels > 0 ? 1 : 0;
        entry.has_output = entry.output_channels > 0 ? 1 : 0;
        entry.is_default_input = device == default_input ? 1 : 0;
        entry.is_default_output = device == default_output ? 1 : 0;
        g_devices[g_device_count++] = entry;
    }
    free(ids);
    pthread_mutex_unlock(&g_devices_mutex);
}

int op_audio_device_count(void) {
    collect_devices();
    return g_device_count < 0 ? 0 : g_device_count;
}

int op_audio_device_get(int index, op_audio_device_t *out) {
    if (out == NULL) {
        return OP_AUDIO_ERR_BACKEND;
    }
    if (index < 0 || index >= g_device_count) {
        return OP_AUDIO_ERR_NOT_FOUND;
    }
    *out = g_devices[index];
    return OP_AUDIO_OK;
}

int op_audio_default_output_uid(char *buffer, size_t buffer_len) {
    if (buffer == NULL || buffer_len == 0) {
        return OP_AUDIO_ERR_BACKEND;
    }
    AudioDeviceID device = default_device(kAudioHardwarePropertyDefaultOutputDevice);
    if (device == kAudioObjectUnknown) {
        return OP_AUDIO_ERR_NOT_FOUND;
    }
    copy_cfstring_property(device, kAudioDevicePropertyDeviceUID, buffer, buffer_len);
    if (buffer[0] == '\0') {
        return OP_AUDIO_ERR_NOT_FOUND;
    }
    return OP_AUDIO_OK;
}

/* ── microphone TCC authorization ───────────────────────────────────── */

int op_audio_authorization_status(void) {
    @try {
        AVAuthorizationStatus status =
            [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        return (int)status;
    } @catch (NSException *exception) {
        set_last_error("authorizationStatusForMediaType failed: %s: %s",
                       [[exception name] UTF8String], [[exception reason] UTF8String]);
        return -1;
    }
}

int op_audio_request_permission(int timeout_ms, int *granted) {
    if (granted == NULL) {
        return OP_AUDIO_ERR_BACKEND;
    }
    *granted = 0;
    @try {
        dispatch_semaphore_t semaphore = dispatch_semaphore_create(0);
        __block BOOL result = NO;
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                                 completionHandler:^(BOOL allowed) {
                                     result = allowed;
                                     dispatch_semaphore_signal(semaphore);
                                 }];
        if (timeout_ms < 0) {
            timeout_ms = 0;
        }
        dispatch_time_t deadline =
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeout_ms * NSEC_PER_MSEC);
        long waited = dispatch_semaphore_wait(semaphore, deadline);
        if (waited != 0) {
            set_last_error("timed out waiting %d ms for microphone permission decision",
                           timeout_ms);
            return OP_AUDIO_ERR_TIMEOUT;
        }
        *granted = result ? 1 : 0;
        return OP_AUDIO_OK;
    } @catch (NSException *exception) {
        set_last_error("requestAccessForMediaType failed: %s: %s", [[exception name] UTF8String],
                       [[exception reason] UTF8String]);
        return OP_AUDIO_ERR_BACKEND;
    }
}

/* ── lock-free sample FIFO ──────────────────────────────────────────── */

typedef struct {
    int16_t *buffer;
    uint64_t capacity; /* samples, power of two */
    _Atomic uint64_t read_index;
    _Atomic uint64_t write_index;
} audio_fifo_t;

static int fifo_init(audio_fifo_t *fifo, uint64_t capacity) {
    memset(fifo, 0, sizeof(*fifo));
    fifo->buffer = (int16_t *)calloc((size_t)capacity, sizeof(int16_t));
    if (fifo->buffer == NULL) {
        return 0;
    }
    fifo->capacity = capacity;
    atomic_init(&fifo->read_index, 0);
    atomic_init(&fifo->write_index, 0);
    return 1;
}

static void fifo_destroy(audio_fifo_t *fifo) {
    free(fifo->buffer);
    fifo->buffer = NULL;
    fifo->capacity = 0;
}

static size_t fifo_push_partial(audio_fifo_t *fifo, const int16_t *samples, size_t count) {
    if (fifo->capacity == 0 || count == 0) {
        return 0;
    }
    uint64_t read_index = atomic_load_explicit(&fifo->read_index, memory_order_acquire);
    uint64_t write_index = atomic_load_explicit(&fifo->write_index, memory_order_relaxed);
    uint64_t used = write_index - read_index;
    uint64_t available = fifo->capacity - used;
    size_t copied = count <= available ? count : (size_t)available;
    uint64_t mask = fifo->capacity - 1;
    for (size_t i = 0; i < copied; i++) {
        fifo->buffer[(write_index + i) & mask] = samples[i];
    }
    atomic_store_explicit(&fifo->write_index, write_index + copied, memory_order_release);
    return copied;
}

static size_t fifo_pop(audio_fifo_t *fifo, int16_t *out, size_t max_samples) {
    if (fifo->capacity == 0 || max_samples == 0) {
        return 0;
    }
    uint64_t write_index = atomic_load_explicit(&fifo->write_index, memory_order_acquire);
    uint64_t read_index = atomic_load_explicit(&fifo->read_index, memory_order_relaxed);
    uint64_t available = write_index - read_index;
    size_t copied = available < max_samples ? (size_t)available : max_samples;
    uint64_t mask = fifo->capacity - 1;
    for (size_t i = 0; i < copied; i++) {
        out[i] = fifo->buffer[(read_index + i) & mask];
    }
    if (copied > 0) {
        atomic_store_explicit(&fifo->read_index, read_index + copied, memory_order_release);
    }
    return copied;
}

#define AUDIO_SOURCE_FIFO_SAMPLES (1u << 16) /* 65536 samples (~683 ms stereo 48k) */
#define AUDIO_SINK_FIFO_SAMPLES (1u << 15)   /* 32768 samples (~341 ms stereo 48k) */
#define AUDIO_MAX_FRAMES_PER_CALLBACK 16384u

static OSStatus set_hal_format(AudioUnit unit,
                               AudioUnitScope scope,
                               AudioUnitElement element,
                               uint32_t sample_rate,
                               uint32_t channels,
                               const char *label) {
    AudioStreamBasicDescription asbd;
    memset(&asbd, 0, sizeof(asbd));
    asbd.mSampleRate = (Float64)sample_rate;
    asbd.mFormatID = kAudioFormatLinearPCM;
    asbd.mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked;
    asbd.mFramesPerPacket = 1;
    asbd.mChannelsPerFrame = channels;
    asbd.mBitsPerChannel = 16;
    asbd.mBytesPerFrame = channels * (uint32_t)sizeof(int16_t);
    asbd.mBytesPerPacket = asbd.mBytesPerFrame;
    OSStatus status = AudioUnitSetProperty(unit, kAudioUnitProperty_StreamFormat, scope,
                                           element, &asbd, (UInt32)sizeof(asbd));
    if (status != noErr) {
        set_last_error("AudioUnitSetProperty(StreamFormat %s) failed: %d", label,
                       (int)status);
    }
    return status;
}

/* ── capture source (AUHAL input) ───────────────────────────────────── */

struct OpAudioSource {
    AudioUnit unit;
    AudioDeviceID device;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t max_frames;
    int16_t *scratch;
    audio_fifo_t fifo;
    _Atomic int started;
    _Atomic uint64_t frames_captured;
    _Atomic uint64_t overflows;
    _Atomic uint64_t errors;
    char uid[256];
};

static OSStatus source_input_callback(void *ref_con,
                                      AudioUnitRenderActionFlags *action_flags,
                                      const AudioTimeStamp *timestamp,
                                      UInt32 bus_number,
                                      UInt32 number_frames,
                                      AudioBufferList *io_data) {
    (void)io_data;
    OpAudioSource *source = (OpAudioSource *)ref_con;
    if (source == NULL || source->unit == NULL || number_frames == 0) {
        return noErr;
    }
    UInt32 frames = number_frames;
    if (frames > source->max_frames) {
        atomic_fetch_add(&source->overflows,
                         (uint64_t)(frames - source->max_frames) * source->channels);
        frames = source->max_frames;
    }
    AudioBufferList list;
    list.mNumberBuffers = 1;
    list.mBuffers[0].mNumberChannels = source->channels;
    list.mBuffers[0].mDataByteSize =
        (UInt32)((size_t)frames * source->channels * sizeof(int16_t));
    list.mBuffers[0].mData = source->scratch;
    OSStatus status =
        AudioUnitRender(source->unit, action_flags, timestamp, bus_number, frames, &list);
    if (status != noErr) {
        atomic_fetch_add(&source->errors, 1);
        return noErr;
    }
    size_t samples = (size_t)list.mBuffers[0].mDataByteSize / sizeof(int16_t);
    size_t copied = fifo_push_partial(&source->fifo, (const int16_t *)list.mBuffers[0].mData,
                                      samples);
    atomic_fetch_add(&source->frames_captured, samples / source->channels);
    if (copied < samples) {
        atomic_fetch_add(&source->overflows, samples - copied);
    }
    return noErr;
}

static void source_release_unit(OpAudioSource *source) {
    if (source == NULL) {
        return;
    }
    if (source->unit != NULL) {
        if (atomic_load(&source->started)) {
            AudioOutputUnitStop(source->unit);
            atomic_store(&source->started, 0);
        }
        AudioUnitUninitialize(source->unit);
        AudioComponentInstanceDispose(source->unit);
        source->unit = NULL;
    }
}

OpAudioSource *op_audio_source_open(const char *uid,
                                    uint32_t sample_rate,
                                    uint32_t channels,
                                    int *error_code) {
    if (error_code != NULL) {
        *error_code = OP_AUDIO_OK;
    }
    if (uid == NULL || uid[0] == '\0' || sample_rate == 0 || channels == 0 ||
        channels > 8) {
        set_last_error("invalid audio source parameters (uid/channels/rate)");
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_UNSUPPORTED_FORMAT;
        }
        return NULL;
    }
    AudioDeviceID device = find_device_by_uid(uid);
    if (device == kAudioObjectUnknown || !device_is_alive(device)) {
        set_last_error("audio input device not found or not alive: %s", uid);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_NOT_FOUND;
        }
        return NULL;
    }

    OpAudioSource *source = (OpAudioSource *)calloc(1, sizeof(OpAudioSource));
    if (source == NULL) {
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        return NULL;
    }
    source->device = device;
    source->sample_rate = sample_rate;
    source->channels = channels;
    source->max_frames = AUDIO_MAX_FRAMES_PER_CALLBACK;
    strlcpy(source->uid, uid, sizeof(source->uid));
    atomic_init(&source->started, 0);
    atomic_init(&source->frames_captured, 0);
    atomic_init(&source->overflows, 0);
    atomic_init(&source->errors, 0);
    source->scratch = (int16_t *)calloc((size_t)source->max_frames * channels,
                                        sizeof(int16_t));
    if (source->scratch == NULL || !fifo_init(&source->fifo, AUDIO_SOURCE_FIFO_SAMPLES)) {
        set_last_error("failed to allocate audio source buffers");
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }

    AudioComponentDescription description = {
        .componentType = kAudioUnitType_Output,
        .componentSubType = kAudioUnitSubType_HALOutput,
        .componentManufacturer = kAudioUnitManufacturer_Apple,
        .componentFlags = 0,
        .componentFlagsMask = 0,
    };
    AudioComponent component = AudioComponentFindNext(NULL, &description);
    if (component == NULL) {
        set_last_error("AUHAL output component not found");
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    OSStatus status = AudioComponentInstanceNew(component, &source->unit);
    if (status != noErr || source->unit == NULL) {
        set_last_error("AudioComponentInstanceNew(HALOutput) failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }

    UInt32 enable = 1;
    status = AudioUnitSetProperty(source->unit, kAudioOutputUnitProperty_EnableIO,
                                  kAudioUnitScope_Input, 1, &enable, sizeof(enable));
    if (status != noErr) {
        set_last_error("enable input IO failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    UInt32 disable = 0;
    status = AudioUnitSetProperty(source->unit, kAudioOutputUnitProperty_EnableIO,
                                  kAudioUnitScope_Output, 0, &disable, sizeof(disable));
    if (status != noErr) {
        set_last_error("disable output IO failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    status = AudioUnitSetProperty(source->unit, kAudioOutputUnitProperty_CurrentDevice,
                                  kAudioUnitScope_Global, 0, &device, sizeof(device));
    if (status != noErr) {
        set_last_error("set input device failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = status == kAudioHardwareBadDeviceError ? OP_AUDIO_ERR_DISCONNECTED
                                                                 : OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    status = set_hal_format(source->unit, kAudioUnitScope_Output, 1, sample_rate, channels,
                            "input");
    if (status != noErr) {
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_UNSUPPORTED_FORMAT;
        }
        op_audio_source_close(source);
        return NULL;
    }
    AURenderCallbackStruct callback = {
        .inputProc = source_input_callback,
        .inputProcRefCon = source,
    };
    status = AudioUnitSetProperty(source->unit, kAudioOutputUnitProperty_SetInputCallback,
                                  kAudioUnitScope_Global, 0, &callback, sizeof(callback));
    if (status != noErr) {
        set_last_error("set input callback failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    status = AudioUnitInitialize(source->unit);
    if (status != noErr) {
        set_last_error("AudioUnitInitialize(input) failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = (status == kAudioUnitErr_InvalidPropertyValue ||
                           status == kAudioUnitErr_FormatNotSupported)
                              ? OP_AUDIO_ERR_UNSUPPORTED_FORMAT
                              : OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    status = AudioOutputUnitStart(source->unit);
    if (status != noErr) {
        set_last_error("AudioOutputUnitStart(input) failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = status == kAudioHardwareIllegalOperationError ? OP_AUDIO_ERR_PERMISSION
                                                                        : OP_AUDIO_ERR_BACKEND;
        }
        op_audio_source_close(source);
        return NULL;
    }
    atomic_store(&source->started, 1);
    audio_log(@"source started uid=%@ rate=%u channels=%u",
              [NSString stringWithUTF8String:uid], sample_rate, channels);
    return source;
}

void op_audio_source_close(OpAudioSource *source) {
    if (source == NULL) {
        return;
    }
    int was_started = atomic_load(&source->started);
    source_release_unit(source);
    fifo_destroy(&source->fifo);
    free(source->scratch);
    source->scratch = NULL;
    if (was_started) {
        audio_log(@"source stopped uid=%@", [NSString stringWithUTF8String:source->uid]);
    }
    free(source);
}

int op_audio_source_read(OpAudioSource *source,
                         int16_t *out,
                         size_t max_samples,
                         int timeout_ms,
                         size_t *out_samples) {
    if (out_samples != NULL) {
        *out_samples = 0;
    }
    if (source == NULL || out == NULL || out_samples == NULL) {
        return OP_AUDIO_ERR_BACKEND;
    }
    if (!atomic_load(&source->started)) {
        return OP_AUDIO_ERR_NOT_STARTED;
    }
    if (!device_is_alive(source->device)) {
        return OP_AUDIO_ERR_DISCONNECTED;
    }
    if (max_samples == 0) {
        return OP_AUDIO_OK;
    }
    if (timeout_ms < 0) {
        timeout_ms = 0;
    }
    uint64_t start = now_ms();
    size_t total = 0;
    while (total < max_samples) {
        size_t copied = fifo_pop(&source->fifo, out + total, max_samples - total);
        total += copied;
        if (total >= max_samples) {
            break;
        }
        if (!device_is_alive(source->device)) {
            if (total == 0) {
                return OP_AUDIO_ERR_DISCONNECTED;
            }
            break;
        }
        if (now_ms() - start >= (uint64_t)timeout_ms) {
            break;
        }
        sleep_ms(1);
    }
    *out_samples = total;
    if (total == 0) {
        return OP_AUDIO_ERR_TIMEOUT;
    }
    return OP_AUDIO_OK;
}

int op_audio_source_stats(OpAudioSource *source,
                          uint64_t *frames_captured,
                          uint64_t *overflows,
                          uint64_t *errors) {
    if (source == NULL) {
        return OP_AUDIO_ERR_BACKEND;
    }
    if (frames_captured != NULL) {
        *frames_captured = atomic_load(&source->frames_captured);
    }
    if (overflows != NULL) {
        *overflows = atomic_load(&source->overflows);
    }
    if (errors != NULL) {
        *errors = atomic_load(&source->errors);
    }
    return OP_AUDIO_OK;
}

int op_audio_source_is_alive(OpAudioSource *source) {
    if (source == NULL || !atomic_load(&source->started)) {
        return 0;
    }
    return device_is_alive(source->device);
}

/* ── playback sink (AUHAL default output) ───────────────────────────── */

struct OpAudioSink {
    AudioUnit unit;
    AudioDeviceID device;
    uint32_t sample_rate;
    uint32_t channels;
    audio_fifo_t fifo;
    _Atomic int started;
    _Atomic uint64_t frames_played;
    _Atomic uint64_t underruns;
    _Atomic uint64_t dropped;
    _Atomic uint64_t errors;
    char uid[256];
};

static OSStatus sink_render_callback(void *ref_con,
                                     AudioUnitRenderActionFlags *action_flags,
                                     const AudioTimeStamp *timestamp,
                                     UInt32 bus_number,
                                     UInt32 number_frames,
                                     AudioBufferList *io_data) {
    (void)action_flags;
    (void)timestamp;
    (void)bus_number;
    OpAudioSink *sink = (OpAudioSink *)ref_con;
    if (sink == NULL || io_data == NULL) {
        return noErr;
    }
    uint32_t channels = sink->channels;
    for (UInt32 buffer_index = 0; buffer_index < io_data->mNumberBuffers; buffer_index++) {
        AudioBuffer *buffer = &io_data->mBuffers[buffer_index];
        if (buffer->mData == NULL) {
            continue;
        }
        if (buffer_index == 0) {
            size_t wanted = (size_t)number_frames * channels;
            size_t capacity_samples = buffer->mDataByteSize / sizeof(int16_t);
            if (capacity_samples < wanted) {
                memset(buffer->mData, 0, buffer->mDataByteSize);
                atomic_fetch_add(&sink->underruns, 1);
                continue;
            }
            size_t got = fifo_pop(&sink->fifo, (int16_t *)buffer->mData, wanted);
            if (got < wanted) {
                memset((int16_t *)buffer->mData + got, 0,
                       (wanted - got) * sizeof(int16_t));
                atomic_fetch_add(&sink->underruns, 1);
            }
            buffer->mDataByteSize = (UInt32)(wanted * sizeof(int16_t));
            atomic_fetch_add(&sink->frames_played, number_frames);
        } else {
            memset(buffer->mData, 0, buffer->mDataByteSize);
        }
    }
    return noErr;
}

static void sink_release_unit(OpAudioSink *sink) {
    if (sink == NULL) {
        return;
    }
    if (sink->unit != NULL) {
        if (atomic_load(&sink->started)) {
            AudioOutputUnitStop(sink->unit);
            atomic_store(&sink->started, 0);
        }
        AudioUnitUninitialize(sink->unit);
        AudioComponentInstanceDispose(sink->unit);
        sink->unit = NULL;
    }
}

OpAudioSink *op_audio_sink_open(const char *uid,
                                uint32_t sample_rate,
                                uint32_t channels,
                                int *error_code) {
    if (error_code != NULL) {
        *error_code = OP_AUDIO_OK;
    }
    if (uid == NULL || uid[0] == '\0' || sample_rate == 0 || channels == 0 ||
        channels > 8) {
        set_last_error("invalid audio sink parameters (uid/channels/rate)");
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_UNSUPPORTED_FORMAT;
        }
        return NULL;
    }
    AudioDeviceID device = find_device_by_uid(uid);
    if (device == kAudioObjectUnknown || !device_is_alive(device)) {
        set_last_error("audio output device not found or not alive: %s", uid);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_NOT_FOUND;
        }
        return NULL;
    }
    OpAudioSink *sink = (OpAudioSink *)calloc(1, sizeof(OpAudioSink));
    if (sink == NULL) {
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        return NULL;
    }
    sink->device = device;
    sink->sample_rate = sample_rate;
    sink->channels = channels;
    strlcpy(sink->uid, uid, sizeof(sink->uid));
    atomic_init(&sink->started, 0);
    atomic_init(&sink->frames_played, 0);
    atomic_init(&sink->underruns, 0);
    atomic_init(&sink->dropped, 0);
    atomic_init(&sink->errors, 0);
    if (!fifo_init(&sink->fifo, AUDIO_SINK_FIFO_SAMPLES)) {
        set_last_error("failed to allocate audio sink FIFO");
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }

    AudioComponentDescription description = {
        .componentType = kAudioUnitType_Output,
        .componentSubType = kAudioUnitSubType_HALOutput,
        .componentManufacturer = kAudioUnitManufacturer_Apple,
        .componentFlags = 0,
        .componentFlagsMask = 0,
    };
    AudioComponent component = AudioComponentFindNext(NULL, &description);
    if (component == NULL) {
        set_last_error("AUHAL output component not found");
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    OSStatus status = AudioComponentInstanceNew(component, &sink->unit);
    if (status != noErr || sink->unit == NULL) {
        set_last_error("AudioComponentInstanceNew(HALOutput) failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    UInt32 enable = 1;
    status = AudioUnitSetProperty(sink->unit, kAudioOutputUnitProperty_EnableIO,
                                  kAudioUnitScope_Output, 0, &enable, sizeof(enable));
    if (status != noErr) {
        set_last_error("enable output IO failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    UInt32 disable = 0;
    status = AudioUnitSetProperty(sink->unit, kAudioOutputUnitProperty_EnableIO,
                                  kAudioUnitScope_Input, 1, &disable, sizeof(disable));
    if (status != noErr) {
        set_last_error("disable input IO failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    status = AudioUnitSetProperty(sink->unit, kAudioOutputUnitProperty_CurrentDevice,
                                  kAudioUnitScope_Global, 0, &device, sizeof(device));
    if (status != noErr) {
        set_last_error("set output device failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    status = set_hal_format(sink->unit, kAudioUnitScope_Input, 0, sample_rate, channels,
                            "output");
    if (status != noErr) {
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_UNSUPPORTED_FORMAT;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    AURenderCallbackStruct callback = {
        .inputProc = sink_render_callback,
        .inputProcRefCon = sink,
    };
    status = AudioUnitSetProperty(sink->unit, kAudioUnitProperty_SetRenderCallback,
                                  kAudioUnitScope_Input, 0, &callback, sizeof(callback));
    if (status != noErr) {
        set_last_error("set render callback failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    status = AudioUnitInitialize(sink->unit);
    if (status != noErr) {
        set_last_error("AudioUnitInitialize(output) failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = (status == kAudioUnitErr_InvalidPropertyValue ||
                           status == kAudioUnitErr_FormatNotSupported)
                              ? OP_AUDIO_ERR_UNSUPPORTED_FORMAT
                              : OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    status = AudioOutputUnitStart(sink->unit);
    if (status != noErr) {
        set_last_error("AudioOutputUnitStart(output) failed: %d", (int)status);
        if (error_code != NULL) {
            *error_code = OP_AUDIO_ERR_BACKEND;
        }
        op_audio_sink_close(sink);
        return NULL;
    }
    atomic_store(&sink->started, 1);
    audio_log(@"sink started uid=%@ rate=%u channels=%u", [NSString stringWithUTF8String:uid],
              sample_rate, channels);
    return sink;
}

void op_audio_sink_close(OpAudioSink *sink) {
    if (sink == NULL) {
        return;
    }
    int was_started = atomic_load(&sink->started);
    sink_release_unit(sink);
    fifo_destroy(&sink->fifo);
    if (was_started) {
        audio_log(@"sink stopped uid=%@", [NSString stringWithUTF8String:sink->uid]);
    }
    free(sink);
}

int op_audio_sink_write(OpAudioSink *sink, const int16_t *samples, size_t count) {
    if (sink == NULL || (samples == NULL && count > 0)) {
        return OP_AUDIO_ERR_BACKEND;
    }
    if (!atomic_load(&sink->started)) {
        return OP_AUDIO_ERR_NOT_STARTED;
    }
    if (!device_is_alive(sink->device)) {
        return OP_AUDIO_ERR_DISCONNECTED;
    }
    if (count == 0) {
        return OP_AUDIO_OK;
    }
    uint64_t start = now_ms();
    size_t written = 0;
    while (written < count) {
        size_t copied = fifo_push_partial(&sink->fifo, samples + written, count - written);
        written += copied;
        if (written >= count) {
            break;
        }
        if (!device_is_alive(sink->device)) {
            atomic_fetch_add(&sink->dropped, count - written);
            audio_log(@"sink device disappeared uid=%@",
                      [NSString stringWithUTF8String:sink->uid]);
            return OP_AUDIO_ERR_DISCONNECTED;
        }
        if (now_ms() - start >= 200) {
            atomic_fetch_add(&sink->dropped, count - written);
            break;
        }
        sleep_ms(1);
    }
    return OP_AUDIO_OK;
}

int op_audio_sink_stats(OpAudioSink *sink,
                        uint64_t *frames_played,
                        uint64_t *underruns,
                        uint64_t *dropped_samples,
                        uint64_t *errors) {
    if (sink == NULL) {
        return OP_AUDIO_ERR_BACKEND;
    }
    if (frames_played != NULL) {
        *frames_played = atomic_load(&sink->frames_played);
    }
    if (underruns != NULL) {
        *underruns = atomic_load(&sink->underruns);
    }
    if (dropped_samples != NULL) {
        *dropped_samples = atomic_load(&sink->dropped);
    }
    if (errors != NULL) {
        *errors = atomic_load(&sink->errors);
    }
    return OP_AUDIO_OK;
}

int op_audio_sink_is_alive(OpAudioSink *sink) {
    if (sink == NULL || !atomic_load(&sink->started)) {
        return 0;
    }
    return device_is_alive(sink->device);
}
