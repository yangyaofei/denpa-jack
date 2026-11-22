/*
 * include/transcribe/qwen3_asr.h - Qwen3-ASR-family public extension surface.
 *
 * Includes transcribe.h; safe to include in C or C++ TUs. Holds the
 * streaming extension struct (denpa-jack vendored patch: windowed
 * re-decode streaming with block cache, see arch/qwen3_asr/streaming.h)
 * and its kind constant and init function.
 *
 * Probe via transcribe_model_accepts_ext_kind on TRANSCRIBE_EXT_SLOT_STREAM
 * before pointing transcribe_stream_params::family at this struct.
 */

#ifndef TRANSCRIBE_QWEN3_ASR_H
#define TRANSCRIBE_QWEN3_ASR_H

#include "transcribe.h"

#ifdef __cplusplus
extern "C" {
#endif

/* 'QNST' little-endian = 0x54534E51 */
#define TRANSCRIBE_EXT_KIND_QWEN3_ASR_STREAM 0x54534E51u

/*
 * Windowed re-decode streaming knob (Qwen3-ASR GGUF variants).
 *
 *   chunk_ms
 *
 *     Audio is consumed in chunk_ms blocks: each completed block
 *     re-decodes the live window with the block cache (see
 *     arch/qwen3_asr/streaming.h). Smaller blocks give finer partial
 *     granularity at the cost of more re-decodes per second of audio.
 *
 *     -1 (default): 2000 ms (library default, matches the upstream
 *                   mlx-qwen3-asr StreamingState default).
 *     0:            caller bug; transcribe_stream_begin returns
 *                   TRANSCRIBE_ERR_INVALID_ARG.
 *     other:        chunk in [100, 30000] ms is accepted; anything
 *                   outside is TRANSCRIBE_ERR_INVALID_ARG.
 */
struct transcribe_qwen3_asr_stream_ext {
    struct transcribe_ext ext;
    int32_t               chunk_ms;
};

/* Fills ext.size/kind and chunk_ms = -1 (library default). */
TRANSCRIBE_API void transcribe_qwen3_asr_stream_ext_init(struct transcribe_qwen3_asr_stream_ext * ext);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif /* TRANSCRIBE_QWEN3_ASR_H */
