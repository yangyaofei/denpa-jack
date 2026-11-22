// arch/qwen3_asr/streaming.h - true streaming session for Qwen3-ASR.
//
// SPIKE (KV-cache streaming): implements the official Qwen3-ASR streaming
// recipe (qwen_asr.inference.qwen3_asr.streaming_transcribe, mirrored by
// mlx_qwen3_asr/streaming.py) on the vendored C++ graphs:
//
//   - Audio is fed in chunk_sec chunks (default 2 s) into a live window
//     bounded by max_context_sec (default 30 s).
//   - Every chunk re-decodes the live window with the window's transcript,
//     minus its last unfixed_token_num tokens, forced into the prompt as a
//     prefix (the model only generates the new tail).
//   - The encoder runs under block-diagonal attention windows of
//     enc_n_window_infer mel frames (8 s / 104 tokens). Windows never attend
//     across each other and the conv stem + PE are per 100-frame chunk, so
//     the encoder output of every COMPLETE window is final: it is cached and
//     only the uncached frames (new complete windows + partial tail) are
//     encoded per chunk. (An append-only incremental KV without the windowed
//     re-decode was measured at 56% primary error vs 9.5% offline on the
//     multilingual lane - see mlx-qwen3-asr benchmarks 2026-09-19; that path
//     is a dead end and deliberately NOT taken here.)
//   - The decoder is causal, so the KV rows for the prompt head + the cached
//     windows' audio tokens are final too. Each chunk prefills only [new
//     audio tokens | prompt tail | text prefix] at KV offset `split`, then
//     step-decodes the new text; afterwards the KV is trimmed back to the new
//     window boundary (kv.n/head = prefix), which keeps per-chunk cost
//     independent of the recorded length.
//   - The log-mel front-end clamps every bin against the window's global
//     maximum, so the block cache is keyed on that maximum and rebuilt when
//     a louder chunk raises it (Python: _WindowPrefixCache.mel_max).
//   - When the window would overflow, the current window's text is committed
//     (frozen, never re-decoded) and a fresh window starts with the
//     overflow chunk. The commit cut is moved back to the latest low-energy
//     frame within commit_lookback_sec (2 s) when one exists, so words are
//     not split across windows; the audio after the cut carries over.
//
// Per-chunk latency is therefore O(chunk) encoder + O(window tail) decode,
// constant in the total stream length; memory is bounded by the window.

#pragma once

#include "transcribe.h"

#include <cstdint>
#include <string>
#include <vector>

struct transcribe_session;
struct transcribe_run_params;
struct transcribe_stream_params;
struct transcribe_stream_update;

namespace transcribe::qwen3_asr {

// Per-stream state. Everything the C hooks need lives here (session-level,
// allocated once at begin, reused across feeds; reset clears the window).
struct StreamState {
    // ---- input buffering ----
    std::vector<float> pending;       // fed PCM not yet consumed by a chunk
    int64_t            total_samples = 0;  // everything fed since begin

    // ---- live window (Python audio_accum + _WindowPrefixCache) ----
    std::vector<float> window_pcm;    // the live window's audio
    float              mel_max    = 0.0f;  // cache key: normalized-mel max
    bool               mel_max_valid = false;
    int                n_blocks_cached = 0;       // complete 8 s windows cached
    std::vector<float> block_feats;   // [n_blocks_cached][tokens_per_block * enc_output_dim]
    int                kv_positions = 0;          // decoder KV rows [0, kv) valid

    // ---- window text ----
    std::vector<int32_t> raw_ids;     // envelope-stripped transcript ids
    int                  window_chunk_id = 0;     // chunks decoded in this window

    // ---- stream text ----
    std::string committed_text;       // frozen windows (never rewritten)
    std::string window_text;          // live window transcript
    std::string stable_text;          // committed + stable window prefix
    std::string window_language;      // BCP-47 carried across windows ("" = unknown)

    // ---- knobs (Python defaults; chunk overridable via env for the bench) ----
    int chunk_samples    = 32000;     // 2 s at 16 kHz
    int max_ctx_samples  = 480000;    // 30 s window
    int unfixed_chunk_num = 2;
    int unfixed_token_num = 5;

    // silence-commit parameters (Python _select_commit_boundary)
    int   commit_lookback_samples = 32000;  // 2 s
    int   commit_min_silence_samples = 1920;  // 120 ms
    int   endpoint_frame_samples = 320;       // 20 ms RMS frame
    float commit_dip_ratio = 0.5f;
    float commit_rollback_tokens_per_sec = 10.0f;

    // scratch reused across feeds (avoids per-feed allocation churn)
    std::vector<float> mel_buf;
    std::vector<float> subsample_host;
    std::vector<float> enc_new_host;  // encoder output for the uncached frames

    // committed token rows snapshot (rows [0, n_committed_rows) spell the
    // committed stable prefix of full_text; consumed by the dispatcher's
    // family-native commit path)
    std::vector<int32_t> committed_row_ids;

    // per-decode timing accumulators (us)
    int64_t t_mel_us = 0;
    int64_t t_enc_us = 0;
    int64_t t_dec_us = 0;
    int     n_decodes = 0;
    int64_t last_decode_wall_us = 0;

    bool active = false;
};

// C API hooks (wired into `arch` by model.cpp).
transcribe_status stream_begin_hook(transcribe_session *             session,
                                    const transcribe_run_params *    run_params,
                                    const transcribe_stream_params * stream_params);
transcribe_status stream_feed_hook(transcribe_session *       session,
                                   const float *              pcm,
                                   int                        n_samples,
                                   transcribe_stream_update * update);
transcribe_status stream_finalize_hook(transcribe_session * session, transcribe_stream_update * update);
void              stream_reset_hook(transcribe_session * session);

}  // namespace transcribe::qwen3_asr
