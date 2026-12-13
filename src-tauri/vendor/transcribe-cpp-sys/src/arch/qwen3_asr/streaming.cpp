// arch/qwen3_asr/streaming.cpp - true streaming session implementation.
//
// SPIKE (KV-cache streaming). Semantics mirror mlx_qwen3_asr/streaming.py
// (itself a port of the official qwen_asr streaming recipe); see streaming.h
// for the architecture overview. The three caches that make per-chunk cost
// constant in the stream length:
//
//   1. Encoder block cache: output of every complete 8 s attention window
//      (block_feats), keyed on the window's normalized-mel maximum.
//   2. Decoder KV rows [0, kv_positions) = prompt head + cached windows'
//      audio tokens (the same kv_cache tensor offline run() uses; the rows
//      beyond the boundary are free space the next prefill overwrites).
//   3. Committed text: windows flushed at the 30 s boundary never re-decode.
//
// Everything per chunk is O(new audio): mel over the window (cheap CPU,
// Python-identical), conv+encoder over uncached frames only, prefill of
// [new audio | prompt tail | rolled-back text prefix], step-decode of the
// new tail only.

#include "streaming.h"

#include "causal_lm/causal_lm.h"
#include "decoder.h"
#include "encoder.h"
#include "ggml.h"
#include "ggml-backend.h"
#include "qwen3_asr.h"
#include "transcribe/qwen3_asr.h"  // public ext surface (same basename, different dir)
#include "transcribe-backend.h"
#include "transcribe-batch-util.h"
#include "transcribe-decode-budget.h"
#include "transcribe-env.h"
#include "transcribe-log.h"
#include "transcribe-prompting.h"
#include "transcribe-repetition-guard.h"
#include "weights.h"

#include <algorithm>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <string>
#include <vector>

namespace transcribe::qwen3_asr {

// Shared with model.cpp's anon-namespace helper of the same shape: the
// effective decoder context ceiling (model max, lowered by the session knob).
static int stream_context_ceiling(int32_t n_ctx_knob, const QwenAsrHParams & hp) {
    int ceiling = hp.dec_max_position_embeddings;
    if (n_ctx_knob > 0 && n_ctx_knob < ceiling) {
        ceiling = n_ctx_knob;
    }
    return ceiling;
}

namespace {

constexpr const char * k_tag = "qwen3_asr stream";

// Publisher name -> BCP-47 for the auto-detect envelope (subset of the
// model.cpp table restricted to the no-space-relevant entries plus the
// common ones we report; a full table is unnecessary for the joiner).
struct PubLang {
    const char * pub;
    const char * bcp47;
    bool         no_space;
};
constexpr PubLang k_pub_langs[] = {
    { "Chinese", "zh", true },   { "Cantonese", "yue", true }, { "Japanese", "ja", true },
    { "English", "en", false },  { "German", "de", false },    { "French", "fr", false },
    { "Spanish", "es", false },  { "Korean", "ko", false },    { "Russian", "ru", false },
    { "Arabic", "ar", false },   { "Thai", "th", false },      { "Vietnamese", "vi", false },
    { "Italian", "it", false },  { "Portuguese", "pt", false }
};

const PubLang * find_pub_lang(const std::string & name) {
    for (const auto & e : k_pub_langs) {
        if (name == e.pub) {
            return &e;
        }
    }
    return nullptr;
}

bool lang_is_no_space(const std::string & bcp47) {
    return bcp47 == "zh" || bcp47 == "yue" || bcp47 == "ja";
}

// Language that decides how a committed window is joined to the next text.
// The window only carries a language when it was forced; under auto-detect
// window_language stays empty by design ("the first window keeps
// auto-detecting"), so without a fallback every window boundary would be
// joined with a space - including between two Chinese windows. Fall back to
// the session's detected language (BCP-47, set by the first decode that saw
// an envelope); still empty = unknown, keep the space.
const std::string & stream_join_lang(const QwenAsrSession * cc, const StreamState & st) {
    return st.window_language.empty() ? cc->detected_language : st.window_language;
}

// Diagnostic for a failed graph build: how full the metadata-only ggml
// context was. A build returns null when the context ran out of room, so
// "95% used" names the cause outright.
void log_graph_failure(const char * what, ggml_context * ctx) {
    if (ctx == nullptr) {
        log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: %s: compute context is null", k_tag, what);
        return;
    }
    log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: %s: graph build failed (compute ctx %.1f of %.1f MiB used)", k_tag, what,
            ggml_used_mem(ctx) / (1024.0 * 1024.0), ggml_get_mem_size(ctx) / (1024.0 * 1024.0));
}

std::string join_texts(const std::string & committed, const std::string & window, const std::string & lang) {
    std::string left  = committed;
    std::string right = window;
    // trim
    auto trim = [](std::string & s) {
        size_t b = s.find_first_not_of(" \t\n\r");
        size_t e = s.find_last_not_of(" \t\n\r");
        s        = (b == std::string::npos) ? std::string() : s.substr(b, e - b + 1);
    };
    trim(left);
    trim(right);
    if (left.empty()) {
        return right;
    }
    if (right.empty()) {
        return left;
    }
    const char * j = lang_is_no_space(lang) ? "" : " ";
    return left + j + right;
}

int env_int(const char * name, int fallback) {
    const char * v = std::getenv(name);
    if (v == nullptr || v[0] == '\0') {
        return fallback;
    }
    return std::atoi(v);
}

// ---------- prompt assembly (streaming-local, mirrors model.cpp) ----------

// [im_start system \n (system_ids) im_end \n im_start user \n audio_start]
// returns the ids before the audio-pad run; out_audio_pads appended after.
void build_stream_prompt(const QwenAsrHParams &       hp,
                         const ChatTokens &           ct,
                         int                          n_audio_tokens,
                         const std::vector<int32_t> & system_ids,
                         const std::vector<int32_t> * lang_prefix,
                         const std::vector<int32_t> * text_prefix,
                         std::vector<int32_t> &       out) {
    out.clear();
    out.push_back(ct.im_start);
    out.push_back(ct.role_system);
    out.push_back(ct.newline);
    out.insert(out.end(), system_ids.begin(), system_ids.end());
    out.push_back(ct.im_end);
    out.push_back(ct.newline);
    out.push_back(ct.im_start);
    out.push_back(ct.role_user);
    out.push_back(ct.newline);
    out.push_back(hp.audio_start_token_id);
    for (int i = 0; i < n_audio_tokens; ++i) {
        out.push_back(hp.audio_token_id);
    }
    out.push_back(hp.audio_end_token_id);
    out.push_back(ct.im_end);
    out.push_back(ct.newline);
    out.push_back(ct.im_start);
    out.push_back(ct.role_assistant);
    out.push_back(ct.newline);
    if (lang_prefix != nullptr && !lang_prefix->empty()) {
        out.insert(out.end(), lang_prefix->begin(), lang_prefix->end());
    }
    if (text_prefix != nullptr && !text_prefix->empty()) {
        out.insert(out.end(), text_prefix->begin(), text_prefix->end());
    }
}

// ---------- rollback helpers ----------

// True when the decoded prefix does not end on a complete UTF-8 character
// (a trailing partial multi-byte sequence from a byte-level BPE cut).
bool utf8_tail_incomplete(const std::string & s) {
    if (s.empty()) {
        return false;
    }
    // find start of last character
    size_t i = s.size() - 1;
    int    cont = 0;
    while (i > 0 && (static_cast<unsigned char>(s[i]) & 0xC0u) == 0x80u) {
        --i;
        ++cont;
    }
    const unsigned char lead = static_cast<unsigned char>(s[i]);
    int need = 0;
    if ((lead & 0x80u) == 0) {
        need = 1;
    } else if ((lead & 0xE0u) == 0xC0u) {
        need = 2;
    } else if ((lead & 0xF0u) == 0xE0u) {
        need = 3;
    } else if ((lead & 0xF8u) == 0xF0u) {
        need = 4;
    } else {
        return true;  // invalid lead byte
    }
    return cont + 1 < need;
}

// Python _rollback_prefix_ids: drop the last `unfixed` ids, backing off
// further while the cut splits a character (replacement char / partial
// UTF-8 tail in our byte-level decode).
std::vector<int32_t> rollback_prefix_ids(const transcribe::Tokenizer & tok,
                                         const std::vector<int32_t> & raw_ids,
                                         int                          unfixed) {
    int end = std::max(0, static_cast<int>(raw_ids.size()) - std::max(0, unfixed));
    while (end > 0) {
        const std::string part = tok.decode(raw_ids.data(), end);
        if (part.find("\xEF\xBF\xBD") == std::string::npos && !utf8_tail_incomplete(part)) {
            break;
        }
        --end;
    }
    return std::vector<int32_t>(raw_ids.begin(), raw_ids.begin() + end);
}

// ---------- silence-commit boundary (Python _select_commit_boundary) ----------

std::vector<float> frame_rms(const float * x, size_t n, int frame, int hop) {
    std::vector<float> vals;
    if (n < static_cast<size_t>(frame)) {
        return vals;
    }
    for (size_t start = 0; start + static_cast<size_t>(frame) <= n; start += static_cast<size_t>(hop)) {
        double acc = 0.0;
        for (int i = 0; i < frame; ++i) {
            const double v = x[start + i];
            acc += v * v;
        }
        vals.push_back(static_cast<float>(std::sqrt(acc / frame)));
    }
    return vals;
}

size_t select_commit_boundary(const StreamState & st, const std::vector<float> & pcm, int frame, int hop) {
    const size_t total = pcm.size();
    if (total == 0) {
        return total;
    }
    const size_t lookback    = static_cast<size_t>(st.commit_lookback_samples);
    const size_t search_start = total > lookback ? total - lookback : 0;
    if (total - search_start < static_cast<size_t>(frame)) {
        return total;
    }
    const std::vector<float> seg_rms = frame_rms(pcm.data() + search_start, total - search_start, frame, hop);
    const std::vector<float> ref_rms = frame_rms(pcm.data(), total, frame, hop);
    if (seg_rms.empty() || ref_rms.empty()) {
        return total;
    }
    std::vector<float> sorted = ref_rms;
    std::sort(sorted.begin(), sorted.end());
    const float ref_median = sorted[sorted.size() / 2];
    if (ref_median <= 1e-8f) {
        return total;
    }
    const float thresh = ref_median * st.commit_dip_ratio;
    const int   min_frames =
        std::max(1, static_cast<int>(std::ceil(static_cast<float>(st.commit_min_silence_samples) / hop)));
    // find quietest qualifying run (ties -> latest, Python `<=`)
    bool   best_found = false;
    double best_mean = 0.0;
    int    best_start = 0, best_end = 0;
    int    run_start = -1;
    const int n = static_cast<int>(seg_rms.size());
    for (int i = 0; i <= n; ++i) {
        const bool quiet = i < n && seg_rms[i] <= thresh;
        if (quiet) {
            if (run_start < 0) {
                run_start = i;
            }
            continue;
        }
        if (run_start >= 0) {
            const int run_len = i - run_start;
            if (run_len >= min_frames) {
                double mean = 0.0;
                for (int j = run_start; j < i; ++j) {
                    mean += seg_rms[j];
                }
                mean /= run_len;
                if (!best_found || mean <= best_mean) {
                    best_found = true;
                    best_mean = mean;
                    best_start = run_start;
                    best_end = i;
                }
            }
            run_start = -1;
        }
    }
    if (!best_found) {
        return total;
    }
    const double centre = (best_start + best_end - 1) / 2.0;
    const size_t boundary =
        search_start + static_cast<size_t>(centre * hop) + static_cast<size_t>(frame / 2);
    return std::max<size_t>(0, std::min(total, boundary));
}

// ---------- graph builders (streaming-local) ----------

struct StreamPrefillBuild {
    ggml_tensor * input_ids_in = nullptr;  // [T_seg] i32 (audio pads + suffix + text prefix)
    ggml_tensor * enc_out_in   = nullptr;  // [enc_output_dim, T_new] f32
    ggml_tensor * positions_in = nullptr;  // [T_seg] i32 (RoPE positions, from `split`)
    ggml_tensor * kv_idx_in    = nullptr;  // [T_seg] i64 (KV write rows, from `split`)
    ggml_tensor * mask_in      = nullptr;  // [max_n_kv, T_seg] f16 trapezoid
    ggml_tensor * out          = nullptr;  // [vocab] last-position logits
    ggml_cgraph * graph        = nullptr;
    int           T_seg = 0;
    int           T_new = 0;
};

StreamPrefillBuild build_stream_prefill_graph(ggml_context *                   ctx,
                                              const QwenAsrWeights &           weights,
                                              const QwenAsrHParams &           hp,
                                              transcribe::causal_lm::KvCache & kv_cache,
                                              int                              T_seg,
                                              int                              T_new,
                                              int                              head_in_seg,
                                              int                              max_n_kv,
                                              bool                             use_flash) {
    StreamPrefillBuild pb{};
    pb.T_seg = T_seg;
    pb.T_new = T_new;

    // Audio tokens sit at [head_in_seg, head_in_seg + T_new) inside the
    // segment: head_in_seg = prefix_len - split when the chat head is not yet
    // in the KV cache (first chunk of a window), else 0.
    GGML_ASSERT(head_in_seg >= 0 && head_in_seg + T_new <= T_seg);

    const int64_t hidden = hp.dec_hidden;
    const int64_t vocab  = hp.dec_vocab_size;
    const int     n_layer = hp.dec_n_layers;

    transcribe::causal_lm::BlockParams bp{};
    bp.n_heads = hp.dec_n_heads;
    bp.n_kv_heads = hp.dec_n_kv_heads;
    bp.head_dim = hp.dec_head_dim;
    bp.max_position = hp.dec_max_position_embeddings;
    bp.rms_eps = hp.dec_rms_norm_eps;
    bp.rope_theta = hp.dec_rope_theta;

    auto view = [&weights](int il) {
        const QwenAsrDecBlock & b = weights.dec_blocks[il];
        transcribe::causal_lm::BlockView v{};
        v.norm_attn_w = b.norm_attn_w;
        v.norm_ffn_w = b.norm_ffn_w;
        v.attn_q_w = b.attn_q_w;
        v.attn_k_w = b.attn_k_w;
        v.attn_v_w = b.attn_v_w;
        v.attn_o_w = b.attn_o_w;
        v.attn_q_norm = b.attn_q_norm;
        v.attn_k_norm = b.attn_k_norm;
        v.ffn_gate_up_w = b.ffn_gate_up_w;
        v.ffn_down_w = b.ffn_down_w;
        return v;
    };

    pb.input_ids_in = ggml_new_tensor_1d(ctx, GGML_TYPE_I32, T_seg);
    ggml_set_name(pb.input_ids_in, "stream.prefill.ids");
    ggml_set_input(pb.input_ids_in);

    pb.enc_out_in = ggml_new_tensor_2d(ctx, GGML_TYPE_F32, hp.enc_output_dim, T_new);
    ggml_set_name(pb.enc_out_in, "stream.prefill.enc_out");
    ggml_set_input(pb.enc_out_in);

    pb.positions_in = ggml_new_tensor_1d(ctx, GGML_TYPE_I32, T_seg);
    ggml_set_name(pb.positions_in, "stream.prefill.positions");
    ggml_set_input(pb.positions_in);

    pb.kv_idx_in = ggml_new_tensor_1d(ctx, GGML_TYPE_I64, T_seg);
    ggml_set_name(pb.kv_idx_in, "stream.prefill.kv_idx");
    ggml_set_input(pb.kv_idx_in);

    pb.mask_in = ggml_new_tensor_2d(ctx, GGML_TYPE_F16, max_n_kv, T_seg);
    ggml_set_name(pb.mask_in, "stream.prefill.mask");
    ggml_set_input(pb.mask_in);

    ggml_cgraph * gf = ggml_new_graph_custom(ctx, 16384, false);
    pb.graph = gf;

    // Audio injection: 3-way concat [head_emb | enc_out | suffix_emb] in
    // segment space (head omitted when already resident in the KV cache).
    ggml_tensor * emb = ggml_get_rows(ctx, weights.dec_embed.token_w, pb.input_ids_in);
    const size_t  esz = ggml_element_size(emb);
    ggml_tensor * x   = pb.enc_out_in;
    if (head_in_seg > 0) {
        ggml_tensor * x_head = ggml_view_2d(ctx, emb, hidden, head_in_seg, esz * hidden, 0);
        x_head                = ggml_cont(ctx, x_head);
        x                     = ggml_concat(ctx, x_head, x, 1);
    }
    {
        ggml_tensor * x_suffix = ggml_view_2d(ctx, emb, hidden, T_seg - head_in_seg - T_new, esz * hidden,
                                              esz * hidden * (head_in_seg + T_new));
        x_suffix               = ggml_cont(ctx, x_suffix);
        x                      = ggml_concat(ctx, x, x_suffix, 1);
    }

    for (int il = 0; il < n_layer; ++il) {
        x = transcribe::causal_lm::block_step_n(ctx, gf, x, view(il), bp, kv_cache, il, T_seg, max_n_kv, pb.mask_in,
                                                pb.positions_in, pb.kv_idx_in, use_flash);
    }

    x = ggml_mul(ctx, ggml_rms_norm(ctx, x, hp.dec_rms_norm_eps), weights.dec_final.norm_w);
    ggml_tensor * last_x = ggml_view_2d(ctx, x, hidden, 1, ggml_element_size(x) * hidden,
                                        ggml_element_size(x) * hidden * (T_seg - 1));
    last_x = ggml_cont(ctx, last_x);
    ggml_tensor * logits = ggml_mul_mat(ctx, weights.dec_embed.token_w, last_x);
    logits = ggml_reshape_1d(ctx, logits, vocab);
    pb.out = logits;
    ggml_set_output(pb.out);
    ggml_build_forward_expand(gf, pb.out);
    return pb;
}

// ---------- scheduler plumbing ----------

transcribe_status ensure_sched(QwenAsrSession * cc, QwenAsrModel * cm) {
    if (cc->sched == nullptr) {
        cc->sched = ggml_backend_sched_new(cm->plan.scheduler_list.data(), nullptr,
                                            static_cast<int>(cm->plan.scheduler_list.size()), 16384, false, true);
        if (cc->sched == nullptr) {
            return TRANSCRIBE_ERR_BACKEND;
        }
    }
    return TRANSCRIBE_OK;
}

transcribe_status reset_compute_ctx(QwenAsrSession * cc, size_t mib) {
    if (cc->compute_ctx != nullptr) {
        ggml_free(cc->compute_ctx);
        cc->compute_ctx = nullptr;
    }
    ggml_init_params ip{};
    ip.mem_size = mib * 1024 * 1024;
    ip.no_alloc = true;
    cc->compute_ctx = ggml_init(ip);
    return cc->compute_ctx != nullptr ? TRANSCRIBE_OK : TRANSCRIBE_ERR_OOM;
}

transcribe_status run_graph(QwenAsrSession * cc, QwenAsrModel * cm, ggml_cgraph * gf) {
    ggml_backend_sched_reset(cc->sched);
    if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, gf, k_tag)) {
        return TRANSCRIBE_ERR_OOM;
    }
    transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
    if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, gf); gs != GGML_STATUS_SUCCESS) {
        log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: graph compute failed (%d)", k_tag, static_cast<int>(gs));
        return TRANSCRIBE_ERR_BACKEND;
    }
    return TRANSCRIBE_OK;
}

// ---------- the per-chunk decode ----------

static int32_t argmax_vec(const std::vector<float> & v) {
    int32_t best = 0;
    float   bv   = v.empty() ? 0.0f : v[0];
    for (size_t i = 1; i < v.size(); ++i) {
        if (v[i] > bv) {
            bv   = v[i];
            best = static_cast<int32_t>(i);
        }
    }
    return best;
}

struct DecodeScratch {
    std::vector<int32_t> prompt_ids;
    std::vector<int32_t> positions;
    std::vector<int64_t> kv_idx;
    std::vector<ggml_fp16_t> mask;
    std::vector<float> mel_packed;
    std::vector<float> logits;
};

// Encode the uncached frames, refresh the block cache, prefill the prompt
// tail + text prefix at the KV split, step-decode the new text, adopt the
// newly-complete blocks' KV. Returns the window text (envelope stripped).
struct DecodeOut {
    std::string text;          // window transcript after envelope parse
    std::string language;      // detected language name ("" if none)
};

transcribe_status decode_window(QwenAsrSession * cc, QwenAsrModel * cm, StreamState & st, int extra_rollback,
                                DecodeScratch & sc, DecodeOut & out) {
    const QwenAsrHParams & hp = cm->hparams;
    const int sr = hp.fe_sample_rate > 0 ? hp.fe_sample_rate : 16000;
    const int chunk_frames = hp.enc_n_window * 2;           // 100
    const int window_frames = hp.enc_n_window_infer;        // 800
    const int tokens_per_chunk = aftercnn_len(chunk_frames); // 13
    const int tokens_per_block = (window_frames / chunk_frames) * tokens_per_chunk;  // 104

    // ---- mel over the whole window (Python re-encodes the same way; the
    // per_utterance normalization makes the window max a cache key) ----
    const int64_t t0 = ggml_time_us();
    int n_mels = 0, n_frames = 0;
    if (const transcribe_status mst = cm->mel->compute(st.window_pcm.data(), st.window_pcm.size(), st.mel_buf, n_mels,
                                                       n_frames, cc->n_threads);
        mst != TRANSCRIBE_OK) {
        return mst;
    }
    float mel_max = -std::numeric_limits<float>::infinity();
    for (float v : st.mel_buf) {
        mel_max = std::max(mel_max, v);
    }
    const int64_t t_mel = ggml_time_us() - t0;

    if (!st.mel_max_valid || mel_max != st.mel_max) {
        // Louder (or first) chunk under a new maximum: every cached value
        // was computed under a different normalization - drop both caches.
        st.mel_max = mel_max;
        st.mel_max_valid = true;
        st.n_blocks_cached = 0;
        st.block_feats.clear();
        st.kv_positions = 0;
    }

    const int n_complete = std::max(0, (n_frames - 1) / window_frames);
    int b0 = st.n_blocks_cached;  // first uncached block
    if (b0 > n_complete) {
        // The window shrank past a cached block. Happens when a commit cuts the
        // window back to a silence boundary that lies inside the last cached
        // block (possible with large steps: the window can be well under 30 s
        // when it overflows, so the 2 s lookback can reach below the 24 s block
        // line; with 0.3 s chunks the window is always > 29.7 s at overflow).
        // Blocks at/after the cut encoded audio that is no longer in the
        // window: drop them (and the decoder KV rows they adopted), else the
        // encoder would be asked for frames [2400, 23xx) = nothing.
        const int dropped = b0 - n_complete;
        st.block_feats.resize(static_cast<size_t>(n_complete) * tokens_per_block * hp.enc_output_dim);
        st.n_blocks_cached = n_complete;
        st.kv_positions = std::max(0, st.kv_positions - dropped * tokens_per_block);
        b0 = n_complete;
    }

    // ---- encode frames [b0*window_frames, n_frames) ----
    const int64_t t1 = ggml_time_us();
    const int     frame0 = b0 * window_frames;
    const int     n_new_frames = n_frames - frame0;

    EncoderTiming timing = compute_encoder_timing(n_new_frames, hp);
    if (timing.n_chunks <= 0) {
        log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: nothing to encode (n_frames=%d frame0=%d n_new_frames=%d)", k_tag,
                n_frames, frame0, n_new_frames);
        return TRANSCRIBE_ERR_GGUF;
    }

    // pack mel chunks [chunk_frames, n_mels, 1, n_chunks] (tail zero-pad)
    {
        const size_t per_chunk = static_cast<size_t>(timing.mel_per_chunk) * n_mels;
        sc.mel_packed.assign(per_chunk * timing.n_chunks, 0.0f);
        for (int c = 0; c < timing.n_chunks; ++c) {
            const int tail = (c == timing.n_chunks - 1) ? timing.last_chunk_real_mel : timing.mel_per_chunk;
            for (int m = 0; m < n_mels; ++m) {
                const float * src = st.mel_buf.data() + static_cast<size_t>(m) * n_frames + frame0 + c * timing.mel_per_chunk;
                float * dst = sc.mel_packed.data() + static_cast<size_t>(c) * per_chunk +
                              static_cast<size_t>(m) * timing.mel_per_chunk;
                std::memcpy(dst, src, static_cast<size_t>(tail) * sizeof(float));
            }
        }
    }

    if (const transcribe_status stt = reset_compute_ctx(cc, 24); stt != TRANSCRIBE_OK) {
        return stt;
    }
    if (const transcribe_status stt = ensure_sched(cc, cm); stt != TRANSCRIBE_OK) {
        return stt;
    }

    // subsample (single pass: window <= 30 s => <= 24 chunks << kConvPassChunks)
    {
        SubsampleBuild sb = build_subsample_graph(cc->compute_ctx, cm->weights, cm->hparams, timing.n_chunks);
        if (sb.graph == nullptr || sb.out == nullptr) {
            log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: subsample graph: n_chunks=%d (%.1fs of frames)", k_tag, timing.n_chunks,
                    n_new_frames / 100.0);
            log_graph_failure("subsample", cc->compute_ctx);
            return TRANSCRIBE_ERR_GGUF;
        }
        ggml_backend_sched_reset(cc->sched);
        if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, sb.graph, k_tag)) {
            return TRANSCRIBE_ERR_OOM;
        }
        // Upload the packed mel chunks — the graph's input is an empty backend
        // tensor until this set (matches offline run_subsample).
        ggml_backend_tensor_set(sb.mel_in, sc.mel_packed.data(), 0, ggml_nbytes(sb.mel_in));
        transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
        if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, sb.graph); gs != GGML_STATUS_SUCCESS) {
            return TRANSCRIBE_ERR_BACKEND;
        }
        const size_t out_chunk = static_cast<size_t>(hp.enc_d_model) * tokens_per_chunk;
        st.subsample_host.resize(out_chunk * timing.n_chunks);
        ggml_backend_tensor_get(sb.out, st.subsample_host.data(), 0, ggml_nbytes(sb.out));
    }

    // windowed encoder graph
    EncoderBuildWindowed eb = build_encoder_graph_windowed(cc->compute_ctx, cm->weights, cm->hparams, timing,
                                                           cc->encoder_use_flash);
    if (eb.graph == nullptr || eb.out == nullptr) {
        log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: encoder graph: n_chunks=%d (%.1fs of frames)", k_tag, timing.n_chunks,
                n_new_frames / 100.0);
        log_graph_failure("encoder", cc->compute_ctx);
        return TRANSCRIBE_ERR_GGUF;
    }
    {
        ggml_backend_sched_reset(cc->sched);
        if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, eb.graph, k_tag)) {
            return TRANSCRIBE_ERR_OOM;
        }
        ggml_backend_tensor_set(eb.subsample_in, st.subsample_host.data(), 0, st.subsample_host.size() * sizeof(float));
        {
            const std::vector<float> pe = build_sinusoid_pe(hp.enc_d_model, timing.per_chunk_aftercnn);
            ggml_backend_tensor_set(eb.pos_emb_in, pe.data(), 0, pe.size() * sizeof(float));
        }
        {
            const int T = timing.T_enc;
            sc.mask.assign(static_cast<size_t>(T) * T, ggml_fp32_to_fp16(-INFINITY));
            const ggml_fp16_t zero = ggml_fp32_to_fp16(0.0f);
            for (int q = 0; q < T; ++q) {
                for (int k = 0; k < T; ++k) {
                    if (q / tokens_per_block == k / tokens_per_block) {
                        sc.mask[static_cast<size_t>(q) * T + k] = zero;
                    }
                }
            }
            ggml_backend_tensor_set(eb.mask_in, sc.mask.data(), 0, sc.mask.size() * sizeof(ggml_fp16_t));
        }
        transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
        if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, eb.graph); gs != GGML_STATUS_SUCCESS) {
            return TRANSCRIBE_ERR_BACKEND;
        }
    }
    const int d_enc = hp.enc_output_dim;
    const int T_new = timing.T_enc;
    st.enc_new_host.resize(static_cast<size_t>(d_enc) * T_new);
    ggml_backend_tensor_get(eb.out, st.enc_new_host.data(), 0, st.enc_new_host.size() * sizeof(float));
    const int64_t t_enc = ggml_time_us() - t1;

    // ---- parity probe (TRANSCRIBE_QWEN3_STREAM_PARITY=1): when the new
    // tokens fit one 8 s window, windowed attention == full attention, so the
    // offline (known-good) encoder must reproduce this output bit-for-bit
    // modulo fp reduction order. Big diff => bug in the windowed graph.
    if (transcribe::env::flag("TRANSCRIBE_QWEN3_STREAM_PARITY") && T_new <= tokens_per_block) {
        if (const transcribe_status stt = reset_compute_ctx(cc, 24); stt != TRANSCRIBE_OK) {
            return stt;
        }
        EncoderBuild ref = build_encoder_graph(cc->compute_ctx, cm->weights, cm->hparams, timing,
                                               /*use_flash=*/cc->encoder_use_flash);
        if (ref.graph == nullptr || ref.out == nullptr) {
            return TRANSCRIBE_ERR_GGUF;
        }
        ggml_backend_sched_reset(cc->sched);
        if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, ref.graph, k_tag)) {
            return TRANSCRIBE_ERR_OOM;
        }
        ggml_backend_tensor_set(ref.subsample_in, st.subsample_host.data(), 0, st.subsample_host.size() * sizeof(float));
        {
            const std::vector<float> pe = build_sinusoid_pe(hp.enc_d_model, timing.per_chunk_aftercnn);
            ggml_backend_tensor_set(ref.pos_emb_in, pe.data(), 0, pe.size() * sizeof(float));
        }
        transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
        if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, ref.graph); gs != GGML_STATUS_SUCCESS) {
            return TRANSCRIBE_ERR_BACKEND;
        }
        std::vector<float> ref_out(st.enc_new_host.size());
        ggml_backend_tensor_get(ref.out, ref_out.data(), 0, ref_out.size() * sizeof(float));
        float  max_diff = 0.0f;
        size_t worst    = 0;
        for (size_t i = 0; i < ref_out.size(); ++i) {
            const float d = std::fabs(ref_out[i] - st.enc_new_host[i]);
            if (d > max_diff) {
                max_diff = d;
                worst    = i;
            }
        }
        log_msg(TRANSCRIBE_LOG_LEVEL_INFO,
                "%s: encoder parity (T_new=%d): max|diff|=%.6f at flat %zu (tok %zu dim %zu) ref=%+.4f win=%+.4f",
                k_tag, T_new, max_diff, worst, worst / d_enc, worst % d_enc, ref_out[worst], st.enc_new_host[worst]);
    }

    // append newly-complete blocks to the cache
    const int n_new_blocks = n_complete - b0;
    if (n_new_blocks > 0) {
        st.block_feats.reserve(static_cast<size_t>(n_complete) * tokens_per_block * d_enc);
        for (int j = 0; j < n_new_blocks; ++j) {
            const float * src = st.enc_new_host.data() + static_cast<size_t>(j) * tokens_per_block * d_enc;
            st.block_feats.insert(st.block_feats.end(), src, src + static_cast<size_t>(tokens_per_block) * d_enc);
        }
        st.n_blocks_cached = n_complete;
    }

    // ---- decoder ----
    const int64_t t2 = ggml_time_us();

    // text prefix (rolled back), empty for the window's first chunks
    std::vector<int32_t> prefix_ids;
    if (st.window_chunk_id >= st.unfixed_chunk_num) {
        prefix_ids = rollback_prefix_ids(cm->tok, st.raw_ids, st.unfixed_token_num + extra_rollback);
    }

    const int cached_tokens = b0 * tokens_per_block;
    const int n_audio_tokens = cached_tokens + T_new;

    std::vector<int32_t> lang_prefix_ids;
    const std::vector<int32_t> * lang_ptr = nullptr;
    if (!st.window_language.empty()) {
        if (const transcribe_status stt = encode_language_prefix(cm->tok, st.window_language.c_str(), lang_prefix_ids);
            stt != TRANSCRIBE_OK) {
            return stt;
        }
        lang_ptr = &lang_prefix_ids;
    }

    // system ids resolved at begin live on the session StreamState wrapper
    // (passed through st via a small holder on the session struct)
    const std::vector<int32_t> & system_ids = cc->stream_system_ids;

    build_stream_prompt(hp, cm->chat_tokens, n_audio_tokens, system_ids, lang_ptr, &prefix_ids, sc.prompt_ids);
    const int prefix_len = 9 + static_cast<int>(system_ids.size());  // tokens before the audio run
    const int split = st.kv_positions;  // == prefix_len + cached_tokens when a cache exists
    const int T_seg = static_cast<int>(sc.prompt_ids.size()) - split;
    const int max_n_kv = cc->kv_cache.n_ctx;
    // The window is bounded by max_ctx_samples, so prompt + audio + text
    // prefix of one window stays well inside k_stream_kv_ctx and this never
    // trips. It exists so that a would-be overflow (a prefill whose rows run
    // past the cache = out-of-bounds mask/KV writes) surfaces as a clean
    // error instead - whatever the chunking that fed it.
    if (split + T_seg + 1 > max_n_kv) {
        log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: decoder context overflow (split=%d T_seg=%d n_ctx=%d)", k_tag, split,
                T_seg, max_n_kv);
        return TRANSCRIBE_ERR_INPUT_TOO_LONG;
    }

    StreamPrefillBuild pb = build_stream_prefill_graph(cc->compute_ctx, cm->weights, cm->hparams, cc->kv_cache, T_seg,
                                                       T_new, std::max(0, prefix_len - split), max_n_kv, cc->decoder_use_flash);
    if (pb.graph == nullptr || pb.out == nullptr) {
        log_msg(TRANSCRIBE_LOG_LEVEL_ERROR, "%s: prefill graph: T_seg=%d T_new=%d split=%d", k_tag, T_seg, T_new, split);
        log_graph_failure("prefill", cc->compute_ctx);
        return TRANSCRIBE_ERR_GGUF;
    }

    StepBuild sbd = build_step_graph(cc->compute_ctx, cm->weights, cm->hparams, cc->kv_cache, max_n_kv,
                                     cc->decoder_use_flash);
    if (sbd.graph == nullptr || sbd.out == nullptr) {
        log_graph_failure("step", cc->compute_ctx);
        return TRANSCRIBE_ERR_GGUF;
    }

    // ---- prefill ----
    {
        ggml_backend_sched_reset(cc->sched);
        if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, pb.graph, k_tag)) {
            return TRANSCRIBE_ERR_OOM;
        }
        ggml_backend_tensor_set(pb.input_ids_in, sc.prompt_ids.data() + split, static_cast<size_t>(T_seg) * sizeof(int32_t) * 0 + 0,
                                static_cast<size_t>(T_seg) * sizeof(int32_t));
        ggml_backend_tensor_set(pb.enc_out_in, st.enc_new_host.data(), 0, st.enc_new_host.size() * sizeof(float));
        sc.positions.resize(T_seg);
        sc.kv_idx.resize(T_seg);
        for (int i = 0; i < T_seg; ++i) {
            sc.positions[i] = split + i;
            sc.kv_idx[i] = split + i;
        }
        ggml_backend_tensor_set(pb.positions_in, sc.positions.data(), 0, sc.positions.size() * sizeof(int32_t));
        ggml_backend_tensor_set(pb.kv_idx_in, sc.kv_idx.data(), 0, sc.kv_idx.size() * sizeof(int64_t));
        sc.mask.assign(static_cast<size_t>(max_n_kv) * T_seg, ggml_fp32_to_fp16(-INFINITY));
        transcribe::causal_lm::fill_prefill_chunk_mask(sc.mask.data(), max_n_kv, T_seg, split);
        ggml_backend_tensor_set(pb.mask_in, sc.mask.data(), 0, sc.mask.size() * sizeof(ggml_fp16_t));
        transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
        if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, pb.graph); gs != GGML_STATUS_SUCCESS) {
            return TRANSCRIBE_ERR_BACKEND;
        }
    }

    sc.logits.resize(hp.dec_vocab_size);
    ggml_backend_tensor_get(pb.out, sc.logits.data(), 0, sc.logits.size() * sizeof(float));

    // ---- prefill parity probe: rerun the same prompt through the offline
    // (known-good) prefill graph and compare last-position logits ----
    if (transcribe::env::flag("TRANSCRIBE_QWEN3_STREAM_PARITY")) {
        // NOTE: probe graphs live in their own ggml context — resetting
        // cc->compute_ctx here would dangle the step graph built above.
        ggml_init_params pip{};
        pip.mem_size = 48 * 1024 * 1024;
        pip.no_alloc = true;
        ggml_context * pctx = ggml_init(pip);
        if (pctx == nullptr) {
            return TRANSCRIBE_ERR_OOM;
        }
        struct PctxGuard {
            ggml_context * c;
            ~PctxGuard() {
                if (c != nullptr) {
                    ggml_free(c);
                }
            }
        } pctx_guard{pctx};
        // Mode B bisect: my concat + suffix view + block_prefill blocks.
        // Only valid from split == 0 (block_prefill writes rows [0, T_seg)).
        if (split == 0 && transcribe::env::flag("TRANSCRIBE_QWEN3_STREAM_PARITY_B")) {
            ggml_context * ctx_b = pctx;
            ggml_tensor *  ids_b = ggml_new_tensor_1d(ctx_b, GGML_TYPE_I32, T_seg);
            ggml_set_input(ids_b);
            ggml_tensor * enc_b = ggml_new_tensor_2d(ctx_b, GGML_TYPE_F32, hp.enc_output_dim, T_new);
            ggml_set_input(enc_b);
            ggml_tensor * pos_b_t = ggml_new_tensor_1d(ctx_b, GGML_TYPE_I32, T_seg);
            ggml_set_input(pos_b_t);
            ggml_tensor * mask_b = ggml_new_tensor_2d(ctx_b, GGML_TYPE_F16, T_seg, T_seg);
            ggml_set_input(mask_b);
            ggml_tensor * emb_b  = ggml_get_rows(ctx_b, cm->weights.dec_embed.token_w, ids_b);
            const int64_t hidden_b = hp.dec_hidden;
            const size_t  esz      = ggml_element_size(emb_b);
            ggml_tensor * x_suf_b  = ggml_cont(ctx_b, ggml_view_2d(ctx_b, emb_b, hidden_b, T_seg - T_new, esz * hidden_b,
                                                                   esz * hidden_b * T_new));
            ggml_tensor * x_b      = ggml_concat(ctx_b, enc_b, x_suf_b, 1);
            ggml_cgraph * gf_b = ggml_new_graph_custom(ctx_b, 16384, false);
            transcribe::causal_lm::BlockParams bp_b{};
            bp_b.n_heads = hp.dec_n_heads;
            bp_b.n_kv_heads = hp.dec_n_kv_heads;
            bp_b.head_dim = hp.dec_head_dim;
            bp_b.max_position = hp.dec_max_position_embeddings;
            bp_b.rms_eps = hp.dec_rms_norm_eps;
            bp_b.rope_theta = hp.dec_rope_theta;
            transcribe::causal_lm::BlockOpts opts_b{};
            opts_b.use_flash = cc->decoder_use_flash;
            for (int il = 0; il < hp.dec_n_layers; ++il) {
                const QwenAsrDecBlock & blk = cm->weights.dec_blocks[il];
                transcribe::causal_lm::BlockView v{};
                v.norm_attn_w = blk.norm_attn_w;
                v.norm_ffn_w = blk.norm_ffn_w;
                v.attn_q_w = blk.attn_q_w;
                v.attn_k_w = blk.attn_k_w;
                v.attn_v_w = blk.attn_v_w;
                v.attn_o_w = blk.attn_o_w;
                v.attn_q_norm = blk.attn_q_norm;
                v.attn_k_norm = blk.attn_k_norm;
                v.ffn_gate_up_w = blk.ffn_gate_up_w;
                v.ffn_down_w = blk.ffn_down_w;
                x_b = transcribe::causal_lm::block_prefill(ctx_b, gf_b, x_b, v, bp_b, cc->kv_cache, il,
                                                           T_seg, mask_b, pos_b_t, opts_b);
            }
            x_b                   = ggml_mul(ctx_b, ggml_rms_norm(ctx_b, x_b, hp.dec_rms_norm_eps),
                                             cm->weights.dec_final.norm_w);
            ggml_tensor * last_b  = ggml_cont(ctx_b,
                                              ggml_view_2d(ctx_b, x_b, hidden_b, 1, esz * hidden_b,
                                                           esz * hidden_b * (T_seg - 1)));
            ggml_tensor * logits_b = ggml_reshape_1d(
                ctx_b, ggml_mul_mat(ctx_b, cm->weights.dec_embed.token_w, last_b), hp.dec_vocab_size);
            ggml_set_output(logits_b);
            ggml_build_forward_expand(gf_b, logits_b);
            ggml_backend_sched_reset(cc->sched);
            if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, gf_b, k_tag)) {
                return TRANSCRIBE_ERR_OOM;
            }
            ggml_backend_tensor_set(ids_b, sc.prompt_ids.data(), 0, sc.prompt_ids.size() * sizeof(int32_t));
            ggml_backend_tensor_set(enc_b, st.enc_new_host.data(), 0, st.enc_new_host.size() * sizeof(float));
            {
                std::vector<int32_t> pos_b(T_seg);
                for (int i = 0; i < T_seg; ++i) {
                    pos_b[i] = split + i;
                }
                ggml_backend_tensor_set(pos_b_t, pos_b.data(), 0, pos_b.size() * sizeof(int32_t));
            }
            {
                const ggml_fp16_t        mz = ggml_fp32_to_fp16(0.0f);
                const ggml_fp16_t        mn = ggml_fp32_to_fp16(-INFINITY);
                std::vector<ggml_fp16_t> m(static_cast<size_t>(T_seg) * T_seg, mn);
                for (int r = 0; r < T_seg; ++r) {
                    for (int c = 0; c <= r; ++c) {
                        m[static_cast<size_t>(r) * T_seg + c] = mz;
                    }
                }
                ggml_backend_tensor_set(mask_b, m.data(), 0, m.size() * sizeof(ggml_fp16_t));
            }
            transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
            if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, gf_b); gs != GGML_STATUS_SUCCESS) {
                return TRANSCRIBE_ERR_BACKEND;
            }
            std::vector<float> logits_b_host(hp.dec_vocab_size);
            ggml_backend_tensor_get(logits_b, logits_b_host.data(), 0, logits_b_host.size() * sizeof(float));
            float  max_db = 0.0f;
            size_t worst_b = 0;
            for (size_t i = 0; i < logits_b_host.size(); ++i) {
                const float d = std::fabs(logits_b_host[i] - sc.logits[i]);
                if (d > max_db) {
                    max_db  = d;
                    worst_b = i;
                }
            }
            log_msg(TRANSCRIBE_LOG_LEVEL_INFO,
                    "%s: prefill MODE-B parity chunk=%d: max|B-mine|=%.6f at id %zu B=%.4f mine=%.4f (B argmax=%d)",
                    k_tag, st.window_chunk_id, max_db, worst_b, logits_b_host[worst_b], sc.logits[worst_b],
                    argmax_vec(logits_b_host));
        }
        const int     T_prompt   = static_cast<int>(sc.prompt_ids.size());
        const int     off_prefix = 9 + static_cast<int>(system_ids.size());
        const int     off_suffix = off_prefix + n_audio_tokens;
        PrefillBuild ref = build_prefill_graph(pctx, cm->weights, cm->hparams, cc->kv_cache, T_prompt,
                                               n_audio_tokens, off_prefix, T_prompt - off_suffix,
                                               /*use_flash=*/cc->decoder_use_flash, /*slice_last=*/true);
        if (ref.graph == nullptr || ref.out == nullptr) {
            return TRANSCRIBE_ERR_GGUF;
        }
        ggml_backend_sched_reset(cc->sched);
        if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, ref.graph, k_tag)) {
            return TRANSCRIBE_ERR_OOM;
        }
        ggml_backend_tensor_set(ref.input_ids_in, sc.prompt_ids.data(), 0, sc.prompt_ids.size() * sizeof(int32_t));
        std::vector<float> enc_full(st.block_feats.begin(),
                                    st.block_feats.begin() + static_cast<size_t>(b0) * tokens_per_block * d_enc);
        enc_full.insert(enc_full.end(), st.enc_new_host.begin(), st.enc_new_host.end());
        ggml_backend_tensor_set(ref.enc_out_in, enc_full.data(), 0, enc_full.size() * sizeof(float));
        {
            std::vector<int32_t> positions(T_prompt);
            for (int i = 0; i < T_prompt; ++i) {
                positions[i] = i;
            }
            ggml_backend_tensor_set(ref.positions_in, positions.data(), 0, positions.size() * sizeof(int32_t));
        }
        {
            const ggml_fp16_t        mz = ggml_fp32_to_fp16(0.0f);
            const ggml_fp16_t        mn = ggml_fp32_to_fp16(-INFINITY);
            std::vector<ggml_fp16_t> m(static_cast<size_t>(T_prompt) * T_prompt, mn);
            for (int r = 0; r < T_prompt; ++r) {
                for (int c = 0; c <= r; ++c) {
                    m[static_cast<size_t>(r) * T_prompt + c] = mz;
                }
            }
            ggml_backend_tensor_set(ref.mask_in, m.data(), 0, m.size() * sizeof(ggml_fp16_t));
        }
        transcribe::configure_sched_n_threads(cc->sched, cc->n_threads);
        if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, ref.graph); gs != GGML_STATUS_SUCCESS) {
            return TRANSCRIBE_ERR_BACKEND;
        }
        std::vector<float> ref_logits(hp.dec_vocab_size);
        ggml_backend_tensor_get(ref.out, ref_logits.data(), 0, ref_logits.size() * sizeof(float));
        float  max_diff = 0.0f;
        size_t worst    = 0;
        for (size_t i = 0; i < ref_logits.size(); ++i) {
            const float d = std::fabs(ref_logits[i] - sc.logits[i]);
            if (d > max_diff) {
                max_diff = d;
                worst    = i;
            }
        }
        log_msg(TRANSCRIBE_LOG_LEVEL_INFO,
                "%s: prefill parity chunk=%d split=%d T_seg=%d: max|diff|=%.6f at id %zu ref=%.4f mine=%.4f "
                "(ref argmax=%d mine argmax=%d)",
                k_tag, st.window_chunk_id, split, T_seg, max_diff, worst, ref_logits[worst], sc.logits[worst],
                argmax_vec(ref_logits), argmax_vec(sc.logits));
        sc.logits = std::move(ref_logits);  // continue with the known-good logits
    }

    auto argmax = [](const std::vector<float> & v) -> int32_t {
        int32_t best = 0;
        float bv = v[0];
        for (size_t i = 1; i < v.size(); ++i) {
            if (v[i] > bv) {
                bv = v[i];
                best = static_cast<int32_t>(i);
            }
        }
        return best;
    };

    std::vector<int32_t> generated;
    int32_t next_tok = argmax(sc.logits);
    generated.push_back(next_tok);

    // ---- budget + step loop ----
    const int ceiling = stream_context_ceiling(cc->n_ctx, hp);
    const int T_prompt = static_cast<int>(sc.prompt_ids.size());
    const int max_new = transcribe::pick_decode_budget(
        transcribe::predict_transcript_tokens(n_audio_tokens, 8.0 * hp.fe_hop_length * 1000.0 / sr), 256, T_prompt,
        ceiling);
    const int32_t eos_id = hp.eos_token_id;

    {
        ggml_backend_sched_reset(cc->sched);
        if (!TRANSCRIBE_ALLOC_SCHED_GRAPH(cc->sched, sbd.graph, k_tag)) {
            return TRANSCRIBE_ERR_OOM;
        }
        const ggml_fp16_t mz = ggml_fp32_to_fp16(0.0f);
        const ggml_fp16_t mn = ggml_fp32_to_fp16(-INFINITY);
        sc.mask.assign(max_n_kv, mn);
        int cur_past = split + T_seg;
        std::fill(sc.mask.begin(), sc.mask.begin() + cur_past + 1, mz);
        while (next_tok != eos_id && static_cast<int>(generated.size()) < max_new && cur_past + 1 <= max_n_kv) {
            if (cc->poll_abort()) {
                return TRANSCRIBE_ERR_ABORTED;
            }
            ggml_backend_tensor_set(sbd.input_id_in, &next_tok, 0, sizeof(int32_t));
            const int32_t pos_val = cur_past;
            ggml_backend_tensor_set(sbd.position_in, &pos_val, 0, sizeof(int32_t));
            const int64_t kv_val = cur_past;
            ggml_backend_tensor_set(sbd.kv_idx_in, &kv_val, 0, sizeof(int64_t));
            ggml_backend_tensor_set(sbd.mask_in, sc.mask.data(), 0, static_cast<size_t>(max_n_kv) * sizeof(ggml_fp16_t));
            if (const ggml_status gs = ggml_backend_sched_graph_compute(cc->sched, sbd.graph);
                gs != GGML_STATUS_SUCCESS) {
                return TRANSCRIBE_ERR_BACKEND;
            }
            int32_t am = 0;
            ggml_backend_tensor_get(sbd.out, &am, 0, sizeof(int32_t));
            next_tok = am;
            generated.push_back(next_tok);
            cur_past += 1;
            sc.mask[std::min(cur_past, max_n_kv - 1)] = mz;
            if (next_tok != eos_id && transcribe::stop_on_repetition(generated, k_tag)) {
                break;
            }
        }
    }

    // adopt: KV rows [0, prefix_len + cached_tokens) are final (causal +
    // complete blocks only); rows beyond are free space for the next chunk.
    st.kv_positions = prefix_len + st.n_blocks_cached * tokens_per_block;

    // ---- envelope parse ----
    if (transcribe::env::flag("TRANSCRIBE_QWEN3_STREAM_PARITY")) {
        std::string ids;
        for (int32_t id : generated) {
            ids += std::to_string(id) + ",";
        }
        const std::string prefix_txt =
            prefix_ids.empty() ? std::string()
                               : cm->tok.decode(prefix_ids.data(), static_cast<int>(prefix_ids.size()));
        log_msg(TRANSCRIBE_LOG_LEVEL_INFO,
                "%s: decode_window chunk=%d split=%d T_seg=%d prefix_ids=%zu gen=[%s]\n  prefix_txt=[%.*s]",
                k_tag, st.window_chunk_id, split, T_seg, prefix_ids.size(), ids.c_str(),
                static_cast<int>(std::min<size_t>(prefix_txt.size(), 90)), prefix_txt.c_str());
    }
    if (!generated.empty() && generated.back() == eos_id) {
        generated.pop_back();
    }
    std::vector<int32_t> all_ids = prefix_ids;
    all_ids.insert(all_ids.end(), generated.begin(), generated.end());

    const std::string raw_text = cm->tok.decode(all_ids.data(), static_cast<int>(all_ids.size()));
    std::string transcript = raw_text;
    if (const size_t sep = raw_text.find("<asr_text>"); sep != std::string::npos) {
        constexpr char k_lang[] = "language ";
        const size_t ns = raw_text.find(k_lang);
        if (ns != std::string::npos && ns < sep) {
            out.language = raw_text.substr(ns + sizeof(k_lang) - 1, sep - (ns + sizeof(k_lang) - 1));
            while (!out.language.empty() && (out.language.back() == ' ' || out.language.back() == '\n')) {
                out.language.pop_back();
            }
        }
        transcript = raw_text.substr(sep + 10);
    }

    // raw ids for the next rollback: strip the envelope ids (they are not
    // transcript content and must not seed the next prefix).
    {
        std::vector<int32_t> stripped;
        stripped.reserve(all_ids.size());
        std::string acc;
        for (int32_t id : all_ids) {
            acc += cm->tok.decode(&id, 1);
            if (acc.find("<asr_text>") != std::string::npos) {
                stripped.clear();
                acc.clear();
                continue;
            }
            stripped.push_back(id);
        }
        st.raw_ids = std::move(stripped);
    }

    st.window_chunk_id += 1;
    out.text = transcript;

    st.t_mel_us += t_mel;
    st.t_enc_us += t_enc;
    st.t_dec_us += ggml_time_us() - t2;
    st.n_decodes += 1;
    return TRANSCRIBE_OK;
}

// ---------- stable split + publishing ----------

// Python _split_stable_unstable at the text level: drop the last
// unfixed_token_num units (words for spaced languages, characters for CJK).
std::string compute_stable_text(const StreamState & st, const std::string & full_text) {
    const bool spaced = full_text.find(' ') != std::string::npos || full_text.find('\t') != std::string::npos;
    std::vector<std::string> units;
    if (spaced) {
        size_t i = 0;
        while (i < full_text.size()) {
            while (i < full_text.size() && std::isspace(static_cast<unsigned char>(full_text[i]))) {
                ++i;
            }
            size_t j = i;
            while (j < full_text.size() && !std::isspace(static_cast<unsigned char>(full_text[j]))) {
                ++j;
            }
            if (j > i) {
                units.push_back(full_text.substr(i, j - i));
            }
            i = j;
        }
    } else {
        // UTF-8 characters
        size_t i = 0;
        while (i < full_text.size()) {
            size_t j = i + 1;
            while (j < full_text.size() && (static_cast<unsigned char>(full_text[j]) & 0xC0u) == 0x80u) {
                ++j;
            }
            units.push_back(full_text.substr(i, j - i));
            i = j;
        }
    }
    if (static_cast<int>(units.size()) <= st.unfixed_token_num) {
        return st.stable_text;
    }
    std::string stable;
    for (size_t i = 0; i + st.unfixed_token_num < units.size(); ++i) {
        if (i > 0 && spaced) {
            stable += " ";
        }
        stable += units[i];
    }
    if (stable.size() < st.stable_text.size()) {
        return st.stable_text;  // monotone
    }
    return stable;
}

void publish_text(QwenAsrSession * cc, QwenAsrModel * cm, StreamState & st, int64_t total_audio_ms) {
    const std::string joined = join_texts(st.committed_text, st.window_text, stream_join_lang(cc, st));
    cc->full_text = joined;
    cc->result_kind = TRANSCRIBE_TIMESTAMPS_NONE;
    cc->has_result = true;
    cc->segments.clear();
    transcribe_session::SegmentEntry seg{};
    seg.text = joined;
    seg.t0_ms = 0;
    seg.t1_ms = total_audio_ms;
    cc->segments.push_back(std::move(seg));
    cc->t_mel_us = st.t_mel_us;
    cc->t_encode_us = st.t_enc_us;
    cc->t_decode_us = st.t_dec_us;

    // token rows: committed windows + live window; the committed boundary
    // walks rows until the stable prefix's byte count is reached.
    st.stable_text = compute_stable_text(st, joined);
    cc->tokens.clear();
    auto push_row = [&](int32_t id) {
        transcribe_session::TokenEntry te{};
        te.id = id;
        te.text = cm->tok.decode(&id, 1);
        te.seg_index = 0;
        cc->tokens.push_back(std::move(te));
    };
    for (int32_t id : st.committed_row_ids) {
        push_row(id);
    }
    const int committed_rows = static_cast<int>(st.committed_row_ids.size());
    int stable_rows = 0;
    if (st.stable_text.size() <= joined.size() && joined.compare(0, st.stable_text.size(), st.stable_text) == 0) {
        size_t acc = 0;
        for (int32_t id : st.raw_ids) {
            const std::string t = cm->tok.decode(&id, 1);
            if (acc + t.size() > st.stable_text.size()) {
                break;
            }
            acc += t.size();
            ++stable_rows;
            push_row(id);
        }
    } else {
        for (int32_t id : st.raw_ids) {
            push_row(id);
        }
        stable_rows = static_cast<int>(st.raw_ids.size());
    }
    cc->n_committed_tokens = committed_rows + stable_rows;
}

}  // namespace

// ===========================================================================
// C API hooks
// ===========================================================================

static int chunk_ms_from_params(const transcribe_stream_params * stream_params) {
    if (stream_params == nullptr || stream_params->family == nullptr) {
        return -1;  // library default (2000)
    }
    if (stream_params->family->kind != TRANSCRIBE_EXT_KIND_QWEN3_ASR_STREAM) {
        return -1;  // dispatcher already probed acceptance; other kinds not for us
    }
    const auto * ext = reinterpret_cast<const transcribe_qwen3_asr_stream_ext *>(stream_params->family);
    return ext->chunk_ms;
}

transcribe_status stream_begin_hook(transcribe_session *             session,
                                    const transcribe_run_params *    run_params,
                                    const transcribe_stream_params * stream_params) {
    auto * cc = static_cast<QwenAsrSession *>(session);
    auto * cm = static_cast<QwenAsrModel *>(cc->model);
    if (cm == nullptr || cm->plan.scheduler_list.empty() || !cm->mel.has_value()) {
        return TRANSCRIBE_ERR_INVALID_ARG;
    }
    StreamState & st = cc->stream;

    st = StreamState{};  // fresh defaults
    const int chunk_ms = chunk_ms_from_params(stream_params);
    if (chunk_ms == 0 || chunk_ms < -1 || (chunk_ms > 0 && (chunk_ms < 100 || chunk_ms > 30000))) {
        return TRANSCRIBE_ERR_INVALID_ARG;
    }
    st.chunk_samples = (chunk_ms > 0 ? chunk_ms : 2000) * std::max(1, cm->hparams.fe_sample_rate) / 1000;
    if (st.chunk_samples <= 0) {
        st.chunk_samples = 32000;
    }

    // system context from generic prompting (vocabulary + prompt)
    cc->stream_system_ids.clear();
    {
        const std::vector<std::string> terms = transcribe::prompting::terms(run_params);
        std::string ctx = (run_params != nullptr && run_params->prompt != nullptr) ? run_params->prompt : "";
        if (!terms.empty() && !ctx.empty()) {
            ctx = " " + ctx;
        }
        transcribe::prompting::FittedPrompt fit;
        if (const transcribe_status s = transcribe::prompting::fit_terms_and_context(
                cm->tok, terms, { "", " ", "" }, ctx, 256, k_tag, fit);
            s != TRANSCRIBE_OK) {
            return s;
        }
        cc->stream_system_ids = fit.term_ids;
        cc->stream_system_ids.insert(cc->stream_system_ids.end(), fit.ctx_ids.begin(), fit.ctx_ids.end());
    }

    // forced language ("" = auto-detect)
    if (run_params != nullptr && run_params->language != nullptr && run_params->language[0] != '\0') {
        std::vector<int32_t> probe;
        if (const transcribe_status s = encode_language_prefix(cm->tok, run_params->language, probe); s != TRANSCRIBE_OK) {
            return s;
        }
        st.window_language = run_params->language;
    }

    // decoder KV: fixed window capacity. 30 s audio (375 tokens) + prompt +
    // text prefix + generation fits 1024 with room; pow2 for Metal kernels.
    constexpr int k_stream_kv_ctx = 1024;
    if (cc->kv_cache.ctx != nullptr && cc->kv_cache.n_ctx < k_stream_kv_ctx) {
        cc->kv_cache.free();
    }
    if (cc->kv_cache.ctx == nullptr) {
        const ggml_type kt = (cc->kv_type == TRANSCRIBE_KV_TYPE_F32) ? GGML_TYPE_F32 : GGML_TYPE_F16;
        if (!transcribe::causal_lm::kv_init(cc->kv_cache, cm->plan.primary, k_stream_kv_ctx, cm->hparams.dec_n_kv_heads,
                                            cm->hparams.dec_head_dim, cm->hparams.dec_n_layers, kt)) {
            return TRANSCRIBE_ERR_OOM;
        }
    }
    if (cc->kv_cache.buffer != nullptr) {
        ggml_backend_buffer_clear(cc->kv_cache.buffer, 0);
    }
    cc->kv_cache.n = 0;
    cc->kv_cache.head = 0;

    if (const transcribe_status s = ensure_sched(cc, cm); s != TRANSCRIBE_OK) {
        return s;
    }
    st.active = true;
    return TRANSCRIBE_OK;
}

namespace {

// One decode cycle over the live window (after appending a chunk).
transcribe_status decode_and_update(QwenAsrSession * cc, QwenAsrModel * cm, StreamState & st, DecodeScratch & sc,
                                    int extra_rollback, int64_t audio_ms) {
    DecodeOut dout;
    if (const transcribe_status s = decode_window(cc, cm, st, extra_rollback, sc, dout); s != TRANSCRIBE_OK) {
        return s;
    }
    if (!dout.language.empty()) {
        if (cc->detected_language.empty()) {
            if (const PubLang * pl = find_pub_lang(dout.language); pl != nullptr) {
                cc->detected_language = pl->bcp47;
            }
        }
        // Python carries the detected language into later windows on commit;
        // the first window keeps auto-detecting (no forced prefix).
    }
    st.window_text = dout.text;
    publish_text(cc, cm, st, audio_ms);
    return TRANSCRIBE_OK;
}

// Commit the live window (freeze text, restart caches). Called with the
// window already truncated at the commit boundary.
void commit_window(QwenAsrSession * cc, StreamState & st) {
    st.committed_text = join_texts(st.committed_text, st.window_text, stream_join_lang(cc, st));
    for (int32_t id : st.raw_ids) {
        st.committed_row_ids.push_back(id);
    }
    st.window_text.clear();
    st.raw_ids.clear();
    st.window_pcm.clear();
    st.block_feats.clear();
    st.n_blocks_cached = 0;
    st.kv_positions = 0;
    st.mel_max_valid = false;
    st.window_chunk_id = 0;
    st.stable_text = st.committed_text;
    cc->kv_cache.n = 0;
    cc->kv_cache.head = 0;
}

// Python _extend_window: append the chunk, committing the window first if
// it would overflow (cut moved back to a low-energy frame when possible).
transcribe_status extend_window(QwenAsrSession * cc, QwenAsrModel * cm, StreamState & st, DecodeScratch & sc,
                                const float * chunk, size_t n, int64_t audio_ms_after) {
    const bool overflow = st.window_pcm.size() + n > static_cast<size_t>(st.max_ctx_samples);
    std::vector<float> carry;
    if (!st.window_pcm.empty() && overflow) {
        const int frame = 320;
        const int hop = 160;
        size_t cut = select_commit_boundary(st, st.window_pcm, frame, hop);
        if (0 < cut && cut < st.window_pcm.size()) {
            carry.assign(st.window_pcm.begin() + cut, st.window_pcm.end());
            st.window_pcm.resize(cut);
            const int extra = static_cast<int>(
                std::ceil(static_cast<double>(carry.size()) / std::max(1, cm->hparams.fe_sample_rate) *
                          st.commit_rollback_tokens_per_sec));
            if (const transcribe_status s = decode_and_update(cc, cm, st, sc, extra, audio_ms_after); s != TRANSCRIBE_OK) {
                return s;
            }
        }
        commit_window(cc, st);
    }
    st.window_pcm.insert(st.window_pcm.end(), chunk, chunk + n);
    if (!carry.empty()) {
        st.window_pcm.insert(st.window_pcm.begin(), carry.begin(), carry.end());
    }
    return TRANSCRIBE_OK;
}

// Largest slice of queued audio consumed by one decode cycle.
//
// While the stream keeps up, a feed carries one chunk (chunk_samples) and
// take == chunk_samples: partials still appear once per chunk. Once audio
// piles up (a slow host, or the whole tail arriving at once after release)
// the backlog is consumed in half-window steps instead of chunk_samples
// slices. Slicing a backlog into 0.3 s pieces re-paid the per-decode fixed
// cost once per piece - more decodes than the backlog had seconds - so any
// decode slower than its chunk spiralled: a 13 s backlog took 43 decodes
// and 30 s on a loaded host (2026-12-13). Never more than the window itself.
size_t stream_max_step(const StreamState & st) {
    const size_t chunk = static_cast<size_t>(std::max(1, st.chunk_samples));
    const size_t ctx   = static_cast<size_t>(std::max(1, st.max_ctx_samples));
    return std::min(std::max(chunk, ctx / 2), ctx);
}

// Consume queued audio in <= stream_max_step slices, one decode per slice,
// committing the window at the max_ctx_samples boundary exactly as
// chunk-sized feeds do (extend_window never lets window_pcm grow past
// max_ctx_samples, which is what keeps the decoder inside k_stream_kv_ctx).
// flush_tail: also decode a final partial chunk (finalize) - the tail a
// plain feed leaves buffered.
transcribe_status drain_pending(QwenAsrSession * cc, QwenAsrModel * cm, StreamState & st, DecodeScratch & sc,
                                bool flush_tail, bool & changed, int & steps) {
    const int    sr      = std::max(1, cm->hparams.fe_sample_rate);
    const size_t chunk_n = static_cast<size_t>(std::max(1, st.chunk_samples));
    const size_t max_step = stream_max_step(st);
    for (;;) {
        if (cc->poll_abort()) {
            return TRANSCRIBE_ERR_ABORTED;
        }
        const size_t left = st.pending.size();
        if (left < chunk_n && !(flush_tail && left > 0)) {
            break;
        }
        const size_t take = std::min(left, max_step);
        std::vector<float> chunk(st.pending.begin(), st.pending.begin() + take);
        st.pending.erase(st.pending.begin(), st.pending.begin() + take);
        const int64_t audio_ms = st.total_samples * 1000 / sr - st.pending.size() * 1000 / sr;
        if (const transcribe_status s = extend_window(cc, cm, st, sc, chunk.data(), chunk.size(), audio_ms);
            s != TRANSCRIBE_OK) {
            return s;
        }
        if (st.window_pcm.empty()) {
            continue;
        }
        if (const transcribe_status s = decode_and_update(cc, cm, st, sc, 0, audio_ms); s != TRANSCRIBE_OK) {
            return s;
        }
        changed = true;
        steps += 1;
    }
    return TRANSCRIBE_OK;
}

}  // namespace

transcribe_status stream_feed_hook(transcribe_session *       session,
                                   const float *              pcm,
                                   int                        n_samples,
                                   transcribe_stream_update * update) {
    auto * cc = static_cast<QwenAsrSession *>(session);
    auto * cm = static_cast<QwenAsrModel *>(cc->model);
    if (cm == nullptr || !cc->stream.active) {
        return TRANSCRIBE_ERR_INVALID_ARG;
    }
    StreamState & st = cc->stream;
    if (cc->poll_abort()) {
        return TRANSCRIBE_ERR_ABORTED;
    }
    const int sr = std::max(1, cm->hparams.fe_sample_rate);
    if (n_samples > 0 && pcm != nullptr) {
        st.pending.insert(st.pending.end(), pcm, pcm + n_samples);
        st.total_samples += n_samples;
    }

    DecodeScratch sc;
    bool changed = false;
    int  steps   = 0;
    if (const transcribe_status s = drain_pending(cc, cm, st, sc, /*flush_tail=*/false, changed, steps);
        s != TRANSCRIBE_OK) {
        return s;
    }
    if (steps > 0 && transcribe::env::flag("TRANSCRIBE_QWEN3_STREAM_TRACE")) {
        log_msg(TRANSCRIBE_LOG_LEVEL_INFO, "%s: fed %.1fs in %d decode steps, window %.1fs, buffered %.2fs", k_tag,
                n_samples / static_cast<double>(sr), steps, st.window_pcm.size() / static_cast<double>(sr),
                st.pending.size() / static_cast<double>(sr));
    }

    if (update != nullptr) {
        update->result_changed = changed;
        update->input_received_ms = st.total_samples * 1000 / std::max(1, cm->hparams.fe_sample_rate);
        update->buffered_ms = static_cast<int64_t>(st.pending.size()) * 1000 / std::max(1, cm->hparams.fe_sample_rate);
    }
    return TRANSCRIBE_OK;
}

transcribe_status stream_finalize_hook(transcribe_session * session, transcribe_stream_update * update) {
    auto * cc = static_cast<QwenAsrSession *>(session);
    auto * cm = static_cast<QwenAsrModel *>(cc->model);
    if (cm == nullptr || !cc->stream.active) {
        return TRANSCRIBE_ERR_INVALID_ARG;
    }
    StreamState & st = cc->stream;
    if (cc->poll_abort()) {
        return TRANSCRIBE_ERR_ABORTED;
    }

    DecodeScratch sc;
    const int sr = std::max(1, cm->hparams.fe_sample_rate);
    bool changed = false;
    int  steps   = 0;
    if (const transcribe_status s = drain_pending(cc, cm, st, sc, /*flush_tail=*/true, changed, steps);
        s != TRANSCRIBE_OK) {
        return s;
    }

    // freeze: everything decoded is stable now
    st.stable_text = join_texts(st.committed_text, st.window_text, stream_join_lang(cc, st));
    if (!st.window_text.empty()) {
        commit_window(cc, st);  // folds window into committed for the final snapshot
    }
    publish_text(cc, cm, st, st.total_samples * 1000 / sr);
    cc->n_committed_tokens = static_cast<int>(cc->tokens.size());
    st.active = false;

    if (update != nullptr) {
        update->result_changed = true;
        update->input_received_ms = st.total_samples * 1000 / sr;
        update->audio_committed_ms = st.total_samples * 1000 / sr;
        update->buffered_ms = 0;
    }
    return TRANSCRIBE_OK;
}

void stream_reset_hook(transcribe_session * session) {
    auto * cc = static_cast<QwenAsrSession *>(session);
    cc->stream = StreamState{};
    cc->kv_cache.n = 0;
    cc->kv_cache.head = 0;
}

}  // namespace transcribe::qwen3_asr

// ---------------------------------------------------------------------------
// Public qwen3_asr extension init (global scope, C linkage), mirroring
// parakeet's pattern: stamps the transcribe_ext header + field defaults.
// ---------------------------------------------------------------------------

extern "C" void transcribe_qwen3_asr_stream_ext_init(struct transcribe_qwen3_asr_stream_ext * p) {
    if (p == nullptr) {
        return;
    }
    std::memset(p, 0, sizeof(*p));
    p->ext.size   = sizeof(*p);
    p->ext.kind   = TRANSCRIBE_EXT_KIND_QWEN3_ASR_STREAM;
    p->chunk_ms   = -1;  // library default (2000 ms)
}
