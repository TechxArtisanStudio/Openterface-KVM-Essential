// Objective-C AVFoundation capture backend for openterface-video.
//
// The exported C ABI keeps all Objective-C types on this side of the FFI:
// Rust receives plain descriptors and copies frame bytes from owned buffers.
//
// Every entry point that can touch AVFoundation is wrapped in @try/@catch:
// an Objective-C NSException must never unwind into Rust (that aborts the
// process with "foreign exception"). Exceptions are converted to
// OP_AVF_ERR_BACKEND with the exception name/reason in the error buffer.

#import <Foundation/Foundation.h>
#import <AVFoundation/AVFoundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>

#include <fcntl.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "avf_capture.h"

static char kOpAvfDeliveryQueueKey;
static char kOpAvfLogPath[1024];

void op_avf_set_log_path(const char *path) {
    if (path && path[0] != '\0') {
        strlcpy(kOpAvfLogPath, path, sizeof(kOpAvfLogPath));
    } else {
        kOpAvfLogPath[0] = '\0';
    }
}

// Appends one timestamped line with a single O_APPEND write so concurrent
// callers cannot interleave partial lines. Silently does nothing when no log
// path is configured.
static void op_avf_log_line(NSString *message) {
    if (kOpAvfLogPath[0] == '\0' || !message) {
        return;
    }
    NSString *line = [NSString
        stringWithFormat:@"%.3f avf: %@\n", [NSDate date].timeIntervalSince1970, message];
    const char *utf8 = line.UTF8String;
    if (!utf8) {
        return;
    }
    int fd = open(kOpAvfLogPath, O_WRONLY | O_CREAT | O_APPEND, 0644);
    if (fd < 0) {
        return;
    }
    size_t remaining = strlen(utf8);
    while (remaining > 0) {
        ssize_t written = write(fd, utf8, remaining);
        if (written <= 0) {
            break;
        }
        utf8 += written;
        remaining -= (size_t)written;
    }
    close(fd);
}

static void op_avf_set_error(char *buffer, size_t length, NSString *message) {
    if (!buffer || length == 0) {
        return;
    }
    const char *utf8 = message ? message.UTF8String : NULL;
    if (!utf8) {
        utf8 = "AVFoundation error";
    }
    strlcpy(buffer, utf8, length);
}

static void op_avf_set_error_code(int *out_code, char *buffer, size_t length, int code,
                                  NSString *message) {
    if (out_code) {
        *out_code = code;
    }
    op_avf_set_error(buffer, length, message);
    op_avf_log_line([NSString stringWithFormat:@"error code=%d: %@", code, message ?: @"?"]);
}

static void op_avf_log_exception(NSString *where, NSException *exception) {
    const char *name = exception.name.UTF8String ?: "NSException";
    const char *reason = exception.reason.UTF8String ?: "unknown reason";
    fprintf(stderr, "openterface-avf: caught %s in %s: %s\n", name,
            where.UTF8String ?: "?", reason);
    op_avf_log_line([NSString stringWithFormat:@"exception in %@: %s: %s",
                                               where ?: @"?", name, reason]);
}

static void op_avf_set_exception_error(int *out_code, char *buffer, size_t length, NSString *where,
                                       NSException *exception) {
    NSString *name = exception.name ?: @"NSException";
    NSString *reason = exception.reason ?: @"unknown reason";
    op_avf_set_error_code(out_code, buffer, length, OP_AVF_ERR_BACKEND,
                          [NSString stringWithFormat:@"AVFoundation exception in %@: %@: %@", where,
                                                     name, reason]);
}

static NSArray<AVCaptureDevice *> *op_avf_discover_devices(void) {
    NSMutableArray<AVCaptureDeviceType> *types =
        [NSMutableArray arrayWithObject:AVCaptureDeviceTypeBuiltInWideAngleCamera];
    if (@available(macOS 14.0, *)) {
        [types addObject:AVCaptureDeviceTypeExternal];
    } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        [types addObject:AVCaptureDeviceTypeExternalUnknown];
#pragma clang diagnostic pop
    }
    AVCaptureDeviceDiscoverySession *session = [AVCaptureDeviceDiscoverySession
        discoverySessionWithDeviceTypes:types
                              mediaType:AVMediaTypeVideo
                               position:AVCaptureDevicePositionUnspecified];
    return session.devices ?: @[];
}

static AVCaptureDevice *op_avf_find_device(NSString *unique_id) {
    NSArray<AVCaptureDevice *> *devices = op_avf_discover_devices();
    if (unique_id.length == 0) {
        return devices.firstObject;
    }
    for (AVCaptureDevice *device in devices) {
        if ([device.uniqueID isEqualToString:unique_id]) {
            return device;
        }
    }
    return nil;
}

static void op_avf_fill_device_info(AVCaptureDevice *device, OpAvfDeviceInfo *info) {
    memset(info, 0, sizeof(*info));
    const char *unique_id = device.uniqueID.UTF8String;
    const char *name = device.localizedName.UTF8String;
    const char *model_id = device.modelID.UTF8String;
    if (unique_id) {
        strlcpy(info->unique_id, unique_id, sizeof(info->unique_id));
    }
    if (name) {
        strlcpy(info->name, name, sizeof(info->name));
    }
    if (model_id) {
        strlcpy(info->model_id, model_id, sizeof(info->model_id));
    }
}

static BOOL op_avf_supported_subtype(FourCharCode subtype) {
    switch ((uint32_t)subtype) {
        case (uint32_t)kCVPixelFormatType_422YpCbCr8_yuvs:
        case (uint32_t)kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
        case (uint32_t)kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
        case (uint32_t)kCVPixelFormatType_32BGRA:
            return YES;
        default:
            return NO;
    }
}

int op_avf_authorization_status(void) {
    @try {
        AVAuthorizationStatus status =
            [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
        switch (status) {
            case AVAuthorizationStatusNotDetermined:
                return 0;
            case AVAuthorizationStatusRestricted:
                return 1;
            case AVAuthorizationStatusDenied:
                return 2;
            case AVAuthorizationStatusAuthorized:
                return 3;
            default:
                return -1;
        }
    } @catch (NSException *exception) {
        op_avf_log_exception(@"authorizationStatus", exception);
        return -1;
    }
}

int op_avf_request_access(int timeout_ms) {
    @autoreleasepool {
        @try {
            if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] ==
                AVAuthorizationStatusAuthorized) {
                return 1;
            }
            dispatch_semaphore_t semaphore = dispatch_semaphore_create(0);
            __block int granted_flag = 0;
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo
                                    completionHandler:^(BOOL granted) {
                                      granted_flag = granted ? 1 : 0;
                                      dispatch_semaphore_signal(semaphore);
                                    }];
            dispatch_time_t timeout =
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeout_ms * NSEC_PER_MSEC);
            if (dispatch_semaphore_wait(semaphore, timeout) != 0) {
                return -1;
            }
            return granted_flag;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"requestAccess", exception);
            return -1;
        }
    }
}

int op_avf_list_devices(OpAvfDeviceInfo *out, int max_count) {
    if (!out || max_count <= 0) {
        return 0;
    }
    @autoreleasepool {
        @try {
            NSArray<AVCaptureDevice *> *devices = op_avf_discover_devices();
            int count = 0;
            for (AVCaptureDevice *device in devices) {
                if (count >= max_count) {
                    break;
                }
                op_avf_fill_device_info(device, &out[count]);
                count++;
            }
            return count;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"listDevices", exception);
            return -1;
        }
    }
}

int op_avf_list_formats(const char *unique_id, OpAvfRawFormat *out, int max_count,
                        int *error_code, char *err_buf, size_t err_len) {
    if (!out || max_count <= 0) {
        return 0;
    }
    @autoreleasepool {
        @try {
            NSString *uid = unique_id ? [NSString stringWithUTF8String:unique_id] : @"";
            AVCaptureDevice *device = op_avf_find_device(uid ?: @"");
            if (!device) {
                NSString *message = uid.length
                                        ? [NSString stringWithFormat:@"video device %@ not found", uid]
                                        : @"no video device found";
                op_avf_set_error_code(error_code, err_buf, err_len, OP_AVF_ERR_NOT_FOUND, message);
                return -1;
            }
            int count = 0;
            for (AVCaptureDeviceFormat *format in device.formats) {
                CMFormatDescriptionRef description = format.formatDescription;
                if (!description) {
                    continue;
                }
                FourCharCode subtype = CMFormatDescriptionGetMediaSubType(description);
                if (!op_avf_supported_subtype(subtype)) {
                    continue;
                }
                CMVideoDimensions dims = CMVideoFormatDescriptionGetDimensions(description);
                for (AVFrameRateRange *range in format.videoSupportedFrameRateRanges) {
                    if (count >= max_count) {
                        return count;
                    }
                    out[count].width = (uint32_t)dims.width;
                    out[count].height = (uint32_t)dims.height;
                    out[count].fourcc = (uint32_t)subtype;
                    out[count].min_fps = range.minFrameRate;
                    out[count].max_fps = range.maxFrameRate;
                    count++;
                }
            }
            return count;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"listFormats", exception);
            op_avf_set_exception_error(error_code, err_buf, err_len, @"listFormats", exception);
            return -1;
        }
    }
}

@interface OpAvfCaptureImpl : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate> {
    AVCaptureSession *_session;
    AVCaptureDeviceInput *_input;
    AVCaptureVideoDataOutput *_output;
    dispatch_queue_t _deliveryQueue;
    NSCondition *_condition;
    BOOL _running;
    BOOL _hasFrame;
    uint8_t *_latestData;
    size_t _latestLen;
    uint32_t _latestWidth;
    uint32_t _latestHeight;
    uint32_t _latestStride;
    uint64_t _sequence;
    NSUInteger _pushedFrames;
    int _errorCode;
    char _errorMessage[256];
    NSString *_deviceUniqueId;
}
- (instancetype)initWithDeviceUniqueId:(NSString *)uniqueId;
- (NSString *)deviceUniqueId;
- (int)startWithWidth:(uint32_t)width
               height:(uint32_t)height
               fourcc:(uint32_t)fourcc
                  fps:(double)fps
            errorCode:(int *)errorCode
          errorBuffer:(char *)errBuf
             errorLen:(size_t)errLen;
- (void)stopInternal;
- (int)nextFrameWithTimeoutMs:(uint32_t)timeoutMs
                        frame:(OpAvfFrame *)out
                    errorCode:(int *)errorCode
                  errorBuffer:(char *)errBuf
                     errorLen:(size_t)errLen;
@end

@implementation OpAvfCaptureImpl

- (instancetype)initWithDeviceUniqueId:(NSString *)uniqueId {
    self = [super init];
    if (self) {
        _deviceUniqueId = [uniqueId copy] ?: @"";
        _deliveryQueue = dispatch_queue_create("com.openterface.avf.delivery",
                                               DISPATCH_QUEUE_SERIAL);
        dispatch_queue_set_specific(_deliveryQueue, &kOpAvfDeliveryQueueKey,
                                    &kOpAvfDeliveryQueueKey, NULL);
        _condition = [[NSCondition alloc] init];
    }
    return self;
}

- (NSString *)deviceUniqueId {
    return _deviceUniqueId;
}

- (int)codeForError:(NSError *)error fallback:(int)fallback {
    if (!error) {
        return fallback;
    }
    if ([error.domain isEqualToString:AVFoundationErrorDomain]) {
        switch (error.code) {
            case AVErrorDeviceAlreadyUsedByAnotherSession:
                return OP_AVF_ERR_BUSY;
            case AVErrorApplicationIsNotAuthorizedToUseDevice:
            case AVErrorApplicationIsNotAuthorized:
                return OP_AVF_ERR_PERMISSION_DENIED;
            case AVErrorDeviceWasDisconnected:
                return OP_AVF_ERR_DISCONNECTED;
            default:
                break;
        }
    }
    return fallback;
}

- (void)failWithCode:(int)code message:(NSString *)message {
    BOOL logged = NO;
    [_condition lock];
    if (_running) {
        _errorCode = code;
        const char *utf8 = message.UTF8String;
        strlcpy(_errorMessage, utf8 ? utf8 : "capture error", sizeof(_errorMessage));
        if (_latestData) {
            free(_latestData);
            _latestData = NULL;
            _latestLen = 0;
        }
        _hasFrame = NO;
        [_condition broadcast];
        logged = YES;
    }
    [_condition unlock];
    if (logged) {
        op_avf_log_line([NSString stringWithFormat:@"capture failed code=%d: %@", code,
                                                   message ?: @"capture error"]);
    }
}

- (void)handleRuntimeError:(NSNotification *)notification {
    @try {
        NSError *error = notification.userInfo[AVCaptureSessionErrorKey];
        NSString *message = error.localizedDescription ?: @"capture session runtime error";
        int code = [self codeForError:error fallback:OP_AVF_ERR_DISCONNECTED];
        [self failWithCode:code message:message];
    } @catch (NSException *exception) {
        op_avf_log_exception(@"handleRuntimeError", exception);
        [self failWithCode:OP_AVF_ERR_DISCONNECTED message:@"capture session runtime error"];
    }
}

- (void)handleDeviceDisconnected:(NSNotification *)notification {
    (void)notification;
    @try {
        [self failWithCode:OP_AVF_ERR_DISCONNECTED message:@"video device disconnected"];
    } @catch (NSException *exception) {
        op_avf_log_exception(@"handleDeviceDisconnected", exception);
    }
}

- (int)startWithWidth:(uint32_t)width
               height:(uint32_t)height
               fourcc:(uint32_t)fourcc
                  fps:(double)fps
            errorCode:(int *)errorCode
          errorBuffer:(char *)errBuf
             errorLen:(size_t)errLen {
    @autoreleasepool {
        [self stopInternal];
        op_avf_log_line([NSString
            stringWithFormat:@"start device=%@ requested=%ux%u fourcc=0x%08x fps=%.3f",
                             _deviceUniqueId, width, height, fourcc, fps]);
        @try {
            int auth = op_avf_authorization_status();
            if (auth != 3) {
                op_avf_set_error_code(
                    errorCode, errBuf, errLen, OP_AVF_ERR_PERMISSION_DENIED,
                    [NSString stringWithFormat:@"camera access not authorized (status=%d)", auth]);
                return -1;
            }
            AVCaptureDevice *device = op_avf_find_device(_deviceUniqueId);
            if (!device) {
                op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_NOT_FOUND,
                                      @"video device not found");
                return -1;
            }
            if (!isfinite(fps) || fps <= 0.0) {
                op_avf_set_error_code(
                    errorCode, errBuf, errLen, OP_AVF_ERR_UNSUPPORTED_FORMAT,
                    [NSString stringWithFormat:@"invalid frame rate %.3f", fps]);
                return -1;
            }

            AVCaptureDeviceFormat *selected_format = nil;
            AVFrameRateRange *selected_range = nil;
            for (AVCaptureDeviceFormat *candidate in device.formats) {
                CMFormatDescriptionRef description = candidate.formatDescription;
                if (!description) {
                    continue;
                }
                FourCharCode subtype = CMFormatDescriptionGetMediaSubType(description);
                CMVideoDimensions dims = CMVideoFormatDescriptionGetDimensions(description);
                if ((uint32_t)dims.width != width || (uint32_t)dims.height != height ||
                    (uint32_t)subtype != fourcc) {
                    continue;
                }
                for (AVFrameRateRange *range in candidate.videoSupportedFrameRateRanges) {
                    double low = MIN(range.minFrameRate, range.maxFrameRate);
                    double high = MAX(range.minFrameRate, range.maxFrameRate);
                    if (fps >= low - 0.05 && fps <= high + 0.05) {
                        selected_format = candidate;
                        selected_range = range;
                        break;
                    }
                }
                if (selected_format) {
                    break;
                }
            }
            if (!selected_format || !selected_range) {
                op_avf_set_error_code(
                    errorCode, errBuf, errLen, OP_AVF_ERR_UNSUPPORTED_FORMAT,
                    [NSString stringWithFormat:@"format %ux%u fourcc=0x%08x @%.3ffps not supported",
                                               width, height, fourcc, fps]);
                return -1;
            }

            AVCaptureSession *session = [[AVCaptureSession alloc] init];
            session.sessionPreset = AVCaptureSessionPresetHigh;
            [session beginConfiguration];

            NSError *error = nil;
            AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:device
                                                                               error:&error];
            if (!input) {
                [session commitConfiguration];
                op_avf_set_error_code(
                    errorCode, errBuf, errLen, [self codeForError:error fallback:OP_AVF_ERR_BACKEND],
                    error.localizedDescription ?: @"failed to create device input");
                return -1;
            }
            if (![session canAddInput:input]) {
                [session commitConfiguration];
                op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_BACKEND,
                                      @"capture session rejected device input");
                return -1;
            }
            [session addInput:input];

            AVCaptureVideoDataOutput *output = [[AVCaptureVideoDataOutput alloc] init];
            output.alwaysDiscardsLateVideoFrames = YES;
            BOOL supports_bgra = NO;
            for (NSNumber *number in output.availableVideoCVPixelFormatTypes) {
                if (number.unsignedIntValue == (uint32_t)kCVPixelFormatType_32BGRA) {
                    supports_bgra = YES;
                    break;
                }
            }
            if (!supports_bgra) {
                [session commitConfiguration];
                op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_UNSUPPORTED_FORMAT,
                                      @"video output does not support BGRA");
                return -1;
            }
            output.videoSettings = @{
                (id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_32BGRA)
            };
            if (![session canAddOutput:output]) {
                [session commitConfiguration];
                op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_BACKEND,
                                      @"capture session rejected video output");
                return -1;
            }
            [session addOutput:output];
            [output setSampleBufferDelegate:self queue:_deliveryQueue];

            if (![device lockForConfiguration:&error]) {
                [session commitConfiguration];
                op_avf_set_error_code(
                    errorCode, errBuf, errLen, [self codeForError:error fallback:OP_AVF_ERR_BUSY],
                    error.localizedDescription ?: @"failed to lock video device");
                return -1;
            }
            @try {
                device.activeFormat = selected_format;
                double low = MIN(selected_range.minFrameRate, selected_range.maxFrameRate);
                double high = MAX(selected_range.minFrameRate, selected_range.maxFrameRate);
                double clamped = MAX(low, MIN(fps, high));
                double rounded = round(clamped);
                CMTime duration;
                if (fabs(clamped - rounded) < 0.001 && rounded >= 1.0) {
                    duration = CMTimeMake(1, (int32_t)rounded);
                } else {
                    long long milli = llround(clamped * 1000.0);
                    duration = milli > 0 ? CMTimeMake(1000, (int32_t)milli) : CMTimeMake(0, 0);
                }
                if (duration.value <= 0 || duration.timescale <= 0) {
                    duration = selected_range.minFrameDuration;
                }
                // AVFoundation raises NSInvalidArgumentException when the
                // requested frame duration is outside the active format's
                // supported range (for example 29.97fps ranges snapped from a
                // rounded 30fps negotiation), so clamp to the exact bounds.
                CMTime min_duration = selected_range.minFrameDuration;
                CMTime max_duration = selected_range.maxFrameDuration;
                if (CMTIME_IS_VALID(min_duration) && CMTIME_IS_VALID(max_duration)) {
                    if (CMTimeCompare(min_duration, max_duration) > 0) {
                        CMTime tmp = min_duration;
                        min_duration = max_duration;
                        max_duration = tmp;
                    }
                    if (CMTimeCompare(duration, min_duration) < 0) {
                        duration = min_duration;
                    }
                    if (CMTimeCompare(duration, max_duration) > 0) {
                        duration = max_duration;
                    }
                }
                device.activeVideoMinFrameDuration = duration;
                device.activeVideoMaxFrameDuration = duration;
            } @finally {
                [device unlockForConfiguration];
            }

            [session commitConfiguration];

            _input = input;
            _output = output;
            _session = session;

            [_condition lock];
            _running = YES;
            _hasFrame = NO;
            _sequence = 0;
            _pushedFrames = 0;
            _errorCode = 0;
            _errorMessage[0] = '\0';
            if (_latestData) {
                free(_latestData);
                _latestData = NULL;
                _latestLen = 0;
            }
            [_condition unlock];

            NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
            [center addObserver:self
                       selector:@selector(handleRuntimeError:)
                           name:AVCaptureSessionRuntimeErrorNotification
                         object:session];
            [center addObserver:self
                       selector:@selector(handleDeviceDisconnected:)
                           name:AVCaptureDeviceWasDisconnectedNotification
                         object:device];

            [session startRunning];
            if (!session.isRunning) {
                [self stopInternal];
                op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_BACKEND,
                                      @"capture session failed to start");
                return -1;
            }
            CMVideoDimensions active_dims =
                CMVideoFormatDescriptionGetDimensions(device.activeFormat.formatDescription);
            FourCharCode active_subtype =
                CMFormatDescriptionGetMediaSubType(device.activeFormat.formatDescription);
            op_avf_log_line([NSString
                stringWithFormat:@"session running format=%ux%u fourcc=0x%08x minFps=%.3f "
                                 @"maxFps=%.3f running=%d",
                                 (uint32_t)active_dims.width, (uint32_t)active_dims.height,
                                 (uint32_t)active_subtype,
                                 1.0 / CMTimeGetSeconds(device.activeVideoMinFrameDuration),
                                 1.0 / CMTimeGetSeconds(device.activeVideoMaxFrameDuration),
                                 session.isRunning ? 1 : 0]);
            return 0;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"start", exception);
            [self stopInternal];
            op_avf_set_exception_error(errorCode, errBuf, errLen, @"start", exception);
            return -1;
        }
    }
}

- (void)stopInternal {
    @autoreleasepool {
        BOOL was_active = _session != nil || _running;
        @try {
            [[NSNotificationCenter defaultCenter] removeObserver:self];
        } @catch (NSException *exception) {
            op_avf_log_exception(@"removeObserver", exception);
        }
        AVCaptureSession *session = _session;
        AVCaptureVideoDataOutput *output = _output;
        AVCaptureDeviceInput *input = _input;
        _session = nil;
        _output = nil;
        _input = nil;

        if (output) {
            @try {
                // Keep the serial delivery queue (never NULL) while clearing
                // the delegate; some AVFoundation versions reject a NULL queue.
                [output setSampleBufferDelegate:nil queue:_deliveryQueue];
            } @catch (NSException *exception) {
                op_avf_log_exception(@"clearSampleBufferDelegate", exception);
            }
        }

        [_condition lock];
        _running = NO;
        _hasFrame = NO;
        _pushedFrames = 0;
        _errorCode = 0;
        _errorMessage[0] = '\0';
        if (_latestData) {
            free(_latestData);
            _latestData = NULL;
            _latestLen = 0;
        }
        [_condition broadcast];
        [_condition unlock];

        if (session) {
            @try {
                if (session.isRunning) {
                    [session stopRunning];
                }
            } @catch (NSException *exception) {
                op_avf_log_exception(@"stopRunning", exception);
            }
            @try {
                if (output) {
                    [session removeOutput:output];
                }
            } @catch (NSException *exception) {
                op_avf_log_exception(@"removeOutput", exception);
            }
            @try {
                if (input) {
                    [session removeInput:input];
                }
            } @catch (NSException *exception) {
                op_avf_log_exception(@"removeInput", exception);
            }
        }
        // Drain any callback already executing on the delivery queue, unless
        // we are already on that queue (dispatch_sync would deadlock).
        dispatch_queue_t queue = _deliveryQueue;
        if (queue &&
            dispatch_get_specific(&kOpAvfDeliveryQueueKey) != &kOpAvfDeliveryQueueKey) {
            dispatch_sync(queue, ^{
            });
        }
        if (was_active) {
            op_avf_log_line(@"stopped");
        }
    }
}

- (int)nextFrameWithTimeoutMs:(uint32_t)timeoutMs
                        frame:(OpAvfFrame *)out
                    errorCode:(int *)errorCode
                  errorBuffer:(char *)errBuf
                     errorLen:(size_t)errLen {
    if (!out) {
        op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_BACKEND,
                              @"missing frame output");
        return -1;
    }
    [_condition lock];
    if (!_running) {
        op_avf_set_error_code(errorCode, errBuf, errLen, OP_AVF_ERR_BACKEND,
                              @"capture is not running");
        [_condition unlock];
        return -1;
    }
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:(NSTimeInterval)timeoutMs / 1000.0];
    while (_running && !_hasFrame && _errorCode == 0) {
        if (![_condition waitUntilDate:deadline]) {
            break;
        }
    }
    if (_hasFrame) {
        out->data = _latestData;
        out->len = _latestLen;
        out->width = _latestWidth;
        out->height = _latestHeight;
        out->bytes_per_row = _latestStride;
        out->sequence = _sequence;
        _latestData = NULL;
        _latestLen = 0;
        _hasFrame = NO;
        [_condition unlock];
        return 0;
    }
    if (_errorCode != 0) {
        int code = _errorCode;
        NSString *message = [NSString stringWithUTF8String:_errorMessage];
        op_avf_set_error_code(errorCode, errBuf, errLen, code, message ?: @"capture error");
        [_condition unlock];
        return -1;
    }
    [_condition unlock];
    return 1;
}

- (void)pushFrameData:(uint8_t *)data
               length:(size_t)length
                width:(uint32_t)width
               height:(uint32_t)height
              stride:(uint32_t)stride {
    [_condition lock];
    if (!_running || _errorCode != 0) {
        [_condition unlock];
        free(data);
        return;
    }
    if (_latestData) {
        free(_latestData);
    }
    _latestData = data;
    _latestLen = length;
    _latestWidth = width;
    _latestHeight = height;
    _latestStride = stride;
    _sequence += 1;
    _pushedFrames += 1;
    uint64_t sequence = _sequence;
    NSUInteger pushed = _pushedFrames;
    BOOL log_frame = (pushed == 1) || (pushed % 30 == 0);
    _hasFrame = YES;
    [_condition signal];
    [_condition unlock];
    if (log_frame) {
        op_avf_log_line([NSString stringWithFormat:@"frame pushed count=%lu seq=%llu %ux%u "
                                                   @"stride=%u bytes=%zu",
                                                   (unsigned long)pushed, sequence, width, height,
                                                   stride, length]);
    }
}

- (void)captureOutput:(AVCaptureOutput *)output
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
           fromConnection:(AVCaptureConnection *)connection {
    (void)output;
    (void)connection;
    @autoreleasepool {
        uint8_t *copy = NULL;
        @try {
            [_condition lock];
            BOOL active = _running && _errorCode == 0;
            [_condition unlock];
            if (!active) {
                return;
            }
            CVImageBufferRef image_buffer = CMSampleBufferGetImageBuffer(sampleBuffer);
            if (!image_buffer) {
                return;
            }
            if (CVPixelBufferLockBaseAddress(image_buffer, kCVPixelBufferLock_ReadOnly) !=
                kCVReturnSuccess) {
                return;
            }
            size_t width = 0;
            size_t height = 0;
            size_t stride = 0;
            size_t length = 0;
            @try {
                width = CVPixelBufferGetWidth(image_buffer);
                height = CVPixelBufferGetHeight(image_buffer);
                stride = CVPixelBufferGetBytesPerRow(image_buffer);
                const uint8_t *base =
                    (const uint8_t *)CVPixelBufferGetBaseAddress(image_buffer);
                if (base && width > 0 && height > 0 && stride >= width * 4) {
                    length = stride * height;
                    copy = (uint8_t *)malloc(length);
                    if (copy) {
                        memcpy(copy, base, length);
                    }
                }
            } @finally {
                CVPixelBufferUnlockBaseAddress(image_buffer, kCVPixelBufferLock_ReadOnly);
            }
            if (!copy) {
                return;
            }
            [self pushFrameData:copy
                         length:length
                          width:(uint32_t)width
                         height:(uint32_t)height
                         stride:(uint32_t)stride];
            copy = NULL;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureOutput", exception);
            if (copy) {
                free(copy);
            }
        }
    }
}

@end

OpAvfCaptureHandle op_avf_capture_create(const char *unique_id, int *error_code, char *err_buf,
                                         size_t err_len) {
    @autoreleasepool {
        @try {
            int auth = op_avf_authorization_status();
            if (auth != 3) {
                op_avf_set_error_code(
                    error_code, err_buf, err_len, OP_AVF_ERR_PERMISSION_DENIED,
                    [NSString stringWithFormat:@"camera access not authorized (status=%d)", auth]);
                return NULL;
            }
            NSString *uid = unique_id ? [NSString stringWithUTF8String:unique_id] : @"";
            AVCaptureDevice *device = op_avf_find_device(uid ?: @"");
            if (!device) {
                NSString *message = uid.length
                                        ? [NSString stringWithFormat:@"video device %@ not found", uid]
                                        : @"no video device found";
                op_avf_set_error_code(error_code, err_buf, err_len, OP_AVF_ERR_NOT_FOUND,
                                      message);
                return NULL;
            }
            OpAvfCaptureImpl *impl =
                [[OpAvfCaptureImpl alloc] initWithDeviceUniqueId:device.uniqueID];
            return (__bridge_retained void *)impl;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureCreate", exception);
            op_avf_set_exception_error(error_code, err_buf, err_len, @"create", exception);
            return NULL;
        }
    }
}

void op_avf_capture_destroy(OpAvfCaptureHandle handle) {
    if (!handle) {
        return;
    }
    @autoreleasepool {
        @try {
            OpAvfCaptureImpl *impl = (__bridge_transfer OpAvfCaptureImpl *)handle;
            @try {
                [impl stopInternal];
            } @catch (NSException *exception) {
                op_avf_log_exception(@"captureDestroy", exception);
            }
            impl = nil;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureDestroy", exception);
        }
    }
}

int op_avf_capture_device_info(OpAvfCaptureHandle handle, OpAvfDeviceInfo *out) {
    if (!handle || !out) {
        return -1;
    }
    @autoreleasepool {
        @try {
            OpAvfCaptureImpl *impl = (__bridge OpAvfCaptureImpl *)handle;
            AVCaptureDevice *device = op_avf_find_device([impl deviceUniqueId]);
            if (!device) {
                return -1;
            }
            op_avf_fill_device_info(device, out);
            return 0;
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureDeviceInfo", exception);
            return -1;
        }
    }
}

int op_avf_capture_start(OpAvfCaptureHandle handle, uint32_t width, uint32_t height,
                         uint32_t fourcc, double fps, int *error_code, char *err_buf,
                         size_t err_len) {
    if (!handle) {
        op_avf_set_error_code(error_code, err_buf, err_len, OP_AVF_ERR_BACKEND,
                              @"capture handle is null");
        return -1;
    }
    @autoreleasepool {
        @try {
            OpAvfCaptureImpl *impl = (__bridge OpAvfCaptureImpl *)handle;
            return [impl startWithWidth:width
                                 height:height
                                 fourcc:fourcc
                                    fps:fps
                              errorCode:error_code
                            errorBuffer:err_buf
                               errorLen:err_len];
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureStart", exception);
            op_avf_set_exception_error(error_code, err_buf, err_len, @"start", exception);
            return -1;
        }
    }
}

void op_avf_capture_stop(OpAvfCaptureHandle handle) {
    if (!handle) {
        return;
    }
    @autoreleasepool {
        @try {
            OpAvfCaptureImpl *impl = (__bridge OpAvfCaptureImpl *)handle;
            [impl stopInternal];
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureStop", exception);
        }
    }
}

int op_avf_capture_next_frame(OpAvfCaptureHandle handle, uint32_t timeout_ms, OpAvfFrame *out,
                              int *error_code, char *err_buf, size_t err_len) {
    if (!handle) {
        op_avf_set_error_code(error_code, err_buf, err_len, OP_AVF_ERR_BACKEND,
                              @"capture handle is null");
        return -1;
    }
    @autoreleasepool {
        @try {
            OpAvfCaptureImpl *impl = (__bridge OpAvfCaptureImpl *)handle;
            return [impl nextFrameWithTimeoutMs:timeout_ms
                                          frame:out
                                      errorCode:error_code
                                    errorBuffer:err_buf
                                       errorLen:err_len];
        } @catch (NSException *exception) {
            op_avf_log_exception(@"captureNextFrame", exception);
            op_avf_set_exception_error(error_code, err_buf, err_len, @"nextFrame", exception);
            return -1;
        }
    }
}

void op_avf_frame_free(OpAvfFrame *frame) {
    if (!frame || !frame->data) {
        return;
    }
    free(frame->data);
    frame->data = NULL;
    frame->len = 0;
}
