#ifndef OPENTERFACE_AVF_CAPTURE_H
#define OPENTERFACE_AVF_CAPTURE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Error codes shared with Rust (crates/video/src/avf.rs). */
#define OP_AVF_OK 0
#define OP_AVF_ERR_NOT_FOUND 1
#define OP_AVF_ERR_PERMISSION_DENIED 2
#define OP_AVF_ERR_BUSY 3
#define OP_AVF_ERR_UNSUPPORTED_FORMAT 4
#define OP_AVF_ERR_DISCONNECTED 5
#define OP_AVF_ERR_BACKEND 6

typedef void *OpAvfCaptureHandle;

typedef struct {
    char unique_id[128];
    char name[256];
    char model_id[256];
} OpAvfDeviceInfo;

/* One AVFrameRateRange of an AVCaptureDeviceFormat, filtered to pixel
 * formats understood by the Rust side. */
typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t fourcc;
    double min_fps;
    double max_fps;
} OpAvfRawFormat;

/* A BGRA frame with owned memory; release with op_avf_frame_free. */
typedef struct {
    uint8_t *data;
    size_t len;
    uint32_t width;
    uint32_t height;
    uint32_t bytes_per_row;
    uint64_t sequence;
} OpAvfFrame;

/* 0 not determined, 1 restricted, 2 denied, 3 authorized, -1 unknown. */
int op_avf_authorization_status(void);

/* Append-only diagnostic log file for the AVFoundation shim (exceptions,
 * error codes, session lifecycle and frame-push counters). Pass NULL or an
 * empty string to disable. Must be called before the first capture starts. */
void op_avf_set_log_path(const char *path);

/* Blocks up to timeout_ms for the TCC prompt/decision.
 * Returns 1 granted, 0 denied/restricted, -1 timed out. */
int op_avf_request_access(int timeout_ms);

/* Returns the number of video devices written to out (may be 0), or -1. */
int op_avf_list_devices(OpAvfDeviceInfo *out, int max_count);

/* Lists supported raw format rows for a device (empty unique_id = first
 * device). Returns count (>= 0; count == max_count may be truncated) or -1
 * with error_code/err_buf filled. */
int op_avf_list_formats(const char *unique_id, OpAvfRawFormat *out, int max_count,
                        int *error_code, char *err_buf, size_t err_len);

/* Creates a capture object for authorized access to the device. Returns NULL
 * with error_code/err_buf filled on failure. */
OpAvfCaptureHandle op_avf_capture_create(const char *unique_id, int *error_code,
                                         char *err_buf, size_t err_len);
void op_avf_capture_destroy(OpAvfCaptureHandle handle);

/* Fills device info for an opened capture object. Returns 0 on success. */
int op_avf_capture_device_info(OpAvfCaptureHandle handle, OpAvfDeviceInfo *out);

/* Configures the device format/frame rate and starts streaming BGRA frames.
 * Returns 0 on success, -1 on failure with error_code/err_buf filled. */
int op_avf_capture_start(OpAvfCaptureHandle handle, uint32_t width, uint32_t height,
                         uint32_t fourcc, double fps, int *error_code, char *err_buf,
                         size_t err_len);
void op_avf_capture_stop(OpAvfCaptureHandle handle);

/* Waits up to timeout_ms for the newest frame.
 * Returns 0 frame written to out, 1 timeout, -1 error (error_code/err_buf
 * filled). The frame buffer is owned by the caller until op_avf_frame_free. */
int op_avf_capture_next_frame(OpAvfCaptureHandle handle, uint32_t timeout_ms, OpAvfFrame *out,
                              int *error_code, char *err_buf, size_t err_len);
void op_avf_frame_free(OpAvfFrame *frame);

#ifdef __cplusplus
}
#endif

#endif /* OPENTERFACE_AVF_CAPTURE_H */
