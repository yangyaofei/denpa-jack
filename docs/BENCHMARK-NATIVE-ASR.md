# 内置引擎(native)基准与对比

2026-11-23 · M2 Max(12C CPU/38C GPU) · 数据来自 B1-B4 落地前的 spike 实验
(~/workspace/spike-kvcache, spike-behavior, spike-prefix)与装机后实测,
全部同机可复现。对照组=旧 Python 网关(mlx-qwen3-asr 1.7B bf16)。

## 一句话结论

进程内 transcribe.cpp(vendored 双补丁: 前缀注入+流式 KV 复用)在**同量化
同级模型**下输出与官方 Python 流式逐字锁步, 流式每拍恒定 ~200ms(5 分钟
音频不衰减), 内存 1/6, 整段快 8-11×, 且修复了 Python 版 60s+ 失控复读
缺陷。

## 流式性能(核心)

| 场景 | native | Python 网关 |
|---|---|---|
| 315s 音频 631 拍 | p50=195ms 恒定(10 个 30s 桶 180-242ms 平坦) | 60s 处失控无限复读, 300s 挂死 |
| 12.2s 音频 24 拍 | 125-247ms(计算拍, chunk 2s 满触发) | 首拍 0.80-1.60s, 后续拍 0.61s+ |
| 首 partial | 0.59-0.73s | 0.80-1.60s |
| 流式内存增量 | +2.8MB/315s | —(KV 全量重算) |
| 峰值 RSS(整 App/进程) | 193-412MB | 2.4GB(整段模式峰值) |

与官方 Python 流式 300s 逐字锁步(唯一分歧=首窗接缝双方各一句号)；
增量 vs 整窗 argmax 全等(max diff 0.0086=flash attention 归约顺序)。

## 整段与量化

- 整段转写快 **8-11×**(同量化 BF16 对照)。
- **Q8_0 与 BF16 输出逐字一致(6/6 条)**——量化零代价, 故默认 1.7B-Q8_0。
- E1 同量化 15 条: native 9 全同 + 3 严优(Python 有"流式输出丢失""KV
  缓存口吃拆字 V O X T R A L"等病灶), Python 无一处严优。
- 0.6B 与 1.7B 在 Metal 下同速(解码瓶颈在内存带宽, 非 GPU 算力)。

## 窗口与长音频

- 流式 API 内建 30s 窗+静音截断: 50s 音频 234 字只差 1 字+1 断句号,
  全程单拍 ≤1.11s, 切窗后回落 223ms。
- 6-8s 小窗每拍 ≤0.4s, 但 <4s 文本坍缩(sherpa-onnx #3865: 6s 窗
  CER 1.47% 优于全量 2.21%)——现用 30s。

## 语言与静音

- language=None(自动检测): 中文场景全对且与 zh 提示逐字一致, 开销
  0-16%(短音频 210→244ms)——**默认 auto**。
- 静音: zh 提示有界幻觉「嗯。」; auto 输出空——天然门控, 故删
  VAD/首片 RMS 门控(native 无 Python 版病灶)。

## 双 Model(B3)

- 双实例权重 mmap 共享: RSS 仅 +28MB; 第二实例热加载 139ms。
- live/rerun 分槽后前台录音永不被后台重转卡住; 真并发 GPU 互拖
  1.6-2.3×(可接受, rerun 慢点无妨)。

## 实现注记(给后来者)

- 官方纯增量追加 KV 是死路(56% 错误率, 官方 benchmark 存档): 块缓存
  才是精确等价——encoder 8s 注意力窗互不跨看 + mel 归一化按窗口全局
  max 键控。
- prompt 回喂 partial 会锁死早期错误(Spike D 实测)——不做。
- 量化红线: Audio Tower <8bit 特征漂移(cstr 实测空输出/死循环),
  预设目录全部整档量化。
- vendored: src-tauri/vendor/transcribe-cpp-sys(= crates.io 0.4.2 +
  qwen3_prefix.patch + qwen3_streaming.patch, 1903 行), 升级要重放补丁。

## 模型目录(预设 10 项)

handy-computer/Qwen3-ASR-{0.6B,1.7B}-gguf · Q4_K_M/Q5_K_M/Q6_K/Q8_0/BF16
· 推荐 1.7B-Q8_0(2.2GB) · 轻量 0.6B-Q8_0(850MB) · 下载走 App 内一键
(HF resolve→CDN, .part 原子落盘)。
