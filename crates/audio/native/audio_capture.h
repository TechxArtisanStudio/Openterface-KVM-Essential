/*
 * CoreAudio HAL / AudioUnit shim for Openterface audio loopback (macOS).
 *
 * Provides:
 *   - CoreAudio device enumeration (name/uid/model-uid/manufacturer/
 *     transport/channels/sample-rate/default flags) for pure Rust matching;
 *   - microphone TCC authorization status + request (AVFoundation);
 *   - lock-free FIFO backed capture source (AUHAL input) and playback sink
 *     (AUHAL default output) whose real-time callbacks only copy samples.
 *
 * All functions return 0 (OP_AUDIO_OK) on success or one of the
 * OP_AUDIO_ERR_* codes mapped to openterface_audio::AudioError in Rust.
 */
#ifndef OP_AUDIO_CAPTURE_H
#define OP_AUDIO_CAPTURE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    OP_AUDIO_OK = 0,
    OP_AUDIO_ERR_NOT_FOUND = 1,
    OP_AUDIO_ERR_PERMISSION = 2,
    OP_AUDIO_ERR_BUSY = 3,
    OP_AUDIO_ERR_DISCONNECTED = 4,
    OP_AUDIO_ERR_TIMEOUT = 5,
    OP_AUDIO_ERR_UNSUPPORTED_FORMAT = 6,
    OP_AUDIO_ERR_NOT_STARTED = 7,
    OP_AUDIO_ERR_BACKEND = 8,
};

typedef struct {
    char uid[256];
    char name[128];
    char model_uid[128];
    char manufacturer[128];
    uint32_t transport;
    uint32_t input_channels;
    uint32_t output_channels;
    uint32_t sample_rate;
    uint8_t is_default_input;
    uint8_t is_default_output;
    uint8_t has_input;
    uint8_t has_output;
} op_audio_device_t;

/* Append-only diagnostic log file (audio shim events/errors). */
void op_audio_set_log_path(const char *path);

/* Human readable detail for the most recent backend error. Returns bytes written. */
size_t op_audio_last_error(char *buffer, size_t buffer_len);

/* Device enumeration. `op_audio_device_count` refreshes the snapshot; `_get`
 * copies one entry by index. */
int op_audio_device_count(void);
int op_audio_device_get(int index, op_audio_device_t *out);
int op_audio_default_output_uid(char *buffer, size_t buffer_len);

/* Microphone TCC authorization: 0 not-determined, 1 restricted, 2 denied,
 * 3 authorized (AVAuthorizationStatus), negative on error. */
int op_audio_authorization_status(void);
/* Request microphone access; *granted = 1/0. Returns OK or ERR_TIMEOUT. */
int op_audio_request_permission(int timeout_ms, int *granted);

typedef struct OpAudioSource OpAudioSource;

OpAudioSource *op_audio_source_open(const char *uid,
                                    uint32_t sample_rate,
                                    uint32_t channels,
                                    int *error_code);
void op_audio_source_close(OpAudioSource *source);
int op_audio_source_read(OpAudioSource *source,
                         int16_t *out,
                         size_t max_samples,
                         int timeout_ms,
                         size_t *out_samples);
int op_audio_source_stats(OpAudioSource *source,
                          uint64_t *frames_captured,
                          uint64_t *overflows,
                          uint64_t *errors);
int op_audio_source_is_alive(OpAudioSource *source);

typedef struct OpAudioSink OpAudioSink;

OpAudioSink *op_audio_sink_open(const char *uid,
                                uint32_t sample_rate,
                                uint32_t channels,
                                int *error_code);
void op_audio_sink_close(OpAudioSink *sink);
int op_audio_sink_write(OpAudioSink *sink, const int16_t *samples, size_t count);
int op_audio_sink_stats(OpAudioSink *sink,
                        uint64_t *frames_played,
                        uint64_t *underruns,
                        uint64_t *dropped_samples,
                        uint64_t *errors);
int op_audio_sink_is_alive(OpAudioSink *sink);

#ifdef __cplusplus
}
#endif

#endif /* OP_AUDIO_CAPTURE_H */
