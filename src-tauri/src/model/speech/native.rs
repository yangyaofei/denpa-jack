// 内置引擎 v2: transcribe.cpp 进程内推理(零 Python, 2026-11-22 拍板)。
//
// 选型依据(四路 spike + Gemini 流式机制文档交叉论证, spike 产物在
// ~/workspace/spike-{llamacpp,swiftmlx,pbs,cpp-stream,prefix,kvcache,behavior}):
// - 引擎 = handy-computer/transcribe.cpp(Rust crate `transcribe-cpp` 静态链 C++)
//   + Handy 家 Qwen3-ASR GGUF(运行时资产, 不进安装包)。闪电说同款引擎, 生产验证。
// - 流式 = 真流式会话(stream_begin/feed, 2026-11-23 B1): vendored 补丁给
//   qwen3_asr 家族实现了官方流式配方(C++ 对齐 mlx streaming.py)——encoder 块级
//   缓存(8s 注意力窗互不跨看, 块输出即最终)+decoder KV 跨拍复用(稳定前缀
//   永不重算, 回滚尾 5 token)+30s 窗静音提交。L3 实测(M2 Max, 1.7B-Q8_0):
//   5 分钟录音 631 拍 p50=195ms 恒定(与 12 秒时同级), 内存全程 +2.8MB;
//   与官方 Python 流式 300s 全程逐字锁步。数学等价已验证(增量 vs 整窗
//   重算 argmax 全等)。
// - 热词经 vocabulary(system 位)注入, 与 mlx 版 context 通道同构(spike 实测有效)。
// - 官方试过的死路已排除: 纯增量追加 KV(训练未见形态)错误率 56%, 不做。
//
// 资源模型:
// - 模型进程级常驻(once 加载, 冷启 ~4.5s / mmap 热启 ~0.2s)——App 启动后台
//   预热(lib.rs setup), 会话循环只复用。同模型全局单计算锁(crate per-model
//   mutex), 两段连按时 B 段循环自然排队。
// - 模型路径: config.builtin_engine.model——".gguf" 相对名拼 data_dir/models/,
//   绝对路径直用; 文件缺失=引擎 Error(不 panic, 可切其他 ASR 档案)。
//
// 会话生命线(契约同其他引擎): Feed* → Finish → 恰好一次结算; Abort 打断
// 在飞计算(CancelToken)且不结算。PCM: Feed 载荷 i16le → f32[-1,1] 增量推流。

use super::contract::{AsrEvent, Cmd};
use super::{settle, AsrEngine, EngineCtx};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 模型句柄常驻(进程级资源, 同 MIC_CACHE 判例: 域内机制而非会话状态)。
/// 加载失败保留 Err 文本供会话结算报错(每次会话重试加载——文件可能后补)。
static MODEL: OnceLock<Mutex<Option<Result<transcribe_cpp::Model, String>>>> = OnceLock::new();
/// 重转槽(B3): 独立 Model 实例——后台整段重转不再占住 live 的 per-model
/// 计算锁(E5 实测: 交替零惩罚, 双实例 mmap 共享只 +28MB RSS; 真并发 GPU
/// 互拖 1.6-2.3×, rerun 慢点无妨)。懒加载(重转低频, 不预热)。
static RERUN_MODEL: OnceLock<Mutex<Option<Result<transcribe_cpp::Model, String>>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Result<transcribe_cpp::Model, String>>> {
    MODEL.get_or_init(|| Mutex::new(None))
}

fn rerun_slot() -> &'static Mutex<Option<Result<transcribe_cpp::Model, String>>> {
    RERUN_MODEL.get_or_init(|| Mutex::new(None))
}

/// 默认模型文件名(Handy 家 GGUF, 量化红线: Audio Tower 不低于 8bit,
/// 故全模型 Q8_0; 1.7B 与 0.6B 在 Metal 下几乎同速, 默认上 1.7B)
pub const DEFAULT_MODEL_FILE: &str = "Qwen3-ASR-1.7B-Q8_0.gguf";

/// 解析模型绝对路径: 绝对路径直用; 相对名(如默认 .gguf 文件名)拼 data_dir/models/。
/// 旧配置值(HF repo id 形如 "Qwen/Qwen3-ASR-1.7B", 网关时代)由 migrate 归一到新默认。
pub fn model_path(app: &tauri::AppHandle, cfg: &crate::config::Config) -> std::path::PathBuf {
    let raw = cfg.builtin_engine.model.trim();
    if std::path::Path::new(raw).is_absolute() {
        return raw.into();
    }
    let name = if raw.ends_with(".gguf") { raw.to_string() } else { DEFAULT_MODEL_FILE.into() };
    crate::config::data_dir(app).join("models").join(name)
}

/// 语言提示解析: 配置空串=自动检测(None)。E6 实测(spike-behavior): auto 中文
/// 场景全对且与 zh 提示逐字一致, 静音/低噪天然输出空(免"嗯。"幻觉)——默认 auto。
pub fn language_opt(cfg: &crate::config::Config) -> Option<String> {
    let l = cfg.builtin_engine.language.trim();
    if l.is_empty() { None } else { Some(l.to_string()) }
}

/// 启动预热: 后台线程加载模型(冷启 ~4.5s), 让首次按键无需等待。
/// 失败静默(会话侧会重试并结算报错)。
pub fn warmup(app: tauri::AppHandle) {
    let cfg = crate::config::get_config(app.clone()).unwrap_or_else(|_| crate::config::default_config());
    let path = model_path(&app, &cfg);
    std::thread::spawn(move || {
        let path = match path.try_exists() {
            Ok(true) => path,
            _ => {
                crate::log::elog(&format!("[native] 预热跳过: 模型不存在 {}", path.display()));
                return;
            }
        };
        let t0 = std::time::Instant::now();
        match transcribe_cpp::Model::load(&path) {
            Ok(m) => {
                *slot().lock().unwrap() = Some(Ok(m));
                crate::log::elog(&format!("[native] 预热完成 {} 耗时{:.1}s", path.display(), t0.elapsed().as_secs_f32()));
            }
            Err(e) => {
                *slot().lock().unwrap() = Some(Err(format!("模型加载失败: {e}")));
                crate::log::elog(&format!("[native] 预热失败: {e}"));
            }
        }
    });
}

/// 取模型(已加载则复用; 未加载则同步加载——会话首跑兜底, 正常路径已被预热覆盖)。
fn acquire(path: &std::path::Path) -> Result<transcribe_cpp::Model, String> {
    acquire_from(slot(), path)
}

/// 重转槽获取(懒加载; 权重 mmap 与 live 槽共享, 冷代价只有句柄与计算图)。
fn acquire_rerun(path: &std::path::Path) -> Result<transcribe_cpp::Model, String> {
    acquire_from(rerun_slot(), path)
}

fn acquire_from(
    g: &Mutex<Option<Result<transcribe_cpp::Model, String>>>,
    path: &std::path::Path,
) -> Result<transcribe_cpp::Model, String> {
    let mut g = g.lock().unwrap();
    if let Some(m) = g.as_ref() {
        return m.clone().map_err(|e| e.clone());
    }
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Err(format!("模型文件不存在: {} (设置→ASR→模型路径)", path.display()));
    }
    let m = transcribe_cpp::Model::load(path).map_err(|e| format!("模型加载失败: {e}"))?;
    *g = Some(Ok(m.clone()));
    Ok(m)
}

/// 取消令牌: 会话级(Abort 打断在飞 run), 经 session 安装。
static CANCEL: OnceLock<transcribe_cpp::CancelToken> = OnceLock::new();
fn cancel_token() -> &'static transcribe_cpp::CancelToken {
    CANCEL.get_or_init(transcribe_cpp::CancelToken::new)
}

/// 内置引擎会话节拍(秒): 每 tick 把新增 PCM 推流一次(KV 缓存增量计算)。
/// tick 同时经家族扩展(transcribe_qwen3_asr_stream_ext.chunk_ms)成为引擎
/// 出字块——python 网关同语义(DENPA_ASR_CHUNK_SEC 既控推流也透传
/// init_streaming(chunk_size_sec)); B1 曾丢此配置落回库默认 2s(一股一股
/// 的根因)。下限 0.25s(实测甜点 0.25-0.3: 出字间隔≈块长, 再细无收益)。
fn tick_secs(ctx: &EngineCtx) -> Duration {
    Duration::from_secs_f64(ctx.partial_tick_secs.max(0.25))
}

pub struct Native;

impl<E: Fn(AsrEvent) + Send + 'static> AsrEngine<E> for Native {
    async fn run(self, ctx: EngineCtx, mut rx: tokio::sync::mpsc::Receiver<Cmd>, emit: E) {
        // 模型/会话准备(同步, 专用 runtime 线程——同 zhipu 同步形态判例)
        let path = std::path::PathBuf::from(&ctx.model_path);
        let model = match if ctx.rerun { acquire_rerun(&path) } else { acquire(&path) } {
            Ok(m) => m,
            Err(e) => {
                emit(AsrEvent::Error(e));
                return;
            }
        };
        let mut session = match model.session() {
            Ok(s) => s,
            Err(e) => {
                emit(AsrEvent::Error(format!("引擎会话创建失败: {e}")));
                return;
            }
        };
        // 重转: 手里已有完整 wav, 走整段一次性推理(run)——E1 实测比流式喂入快
        // 8-11×(26s 音频 ~1.5s vs 流式 ~7s), 且终态与流式逐字一致。
        if ctx.rerun {
            let mut pcm: Vec<f32> = Vec::new();
            loop {
                match rx.recv().await {
                    Some(Cmd::Feed(bytes)) => pcm.extend(i16le_to_f32(&bytes)),
                    Some(Cmd::Finish) => break,
                    Some(Cmd::Abort) | None => {
                        crate::log::elog("[native] 重转中止(Abort)");
                        return; // 不结算(契约: Abort 丢弃)
                    }
                }
            }
            let run_opts = transcribe_cpp::RunOptions {
                language: ctx.language.clone(),
                vocabulary: ctx.hotwords.clone(),
                ..Default::default()
            };
            let t0 = std::time::Instant::now();
            match session.run(&pcm, &run_opts) {
                Ok(t) => {
                    let text = t.text.trim().to_string();
                    crate::log::elog(&format!(
                        "[native] 重转整段 {}s 音频 耗时{}ms 字数{}",
                        pcm.len() as f32 / 16000.0,
                        t0.elapsed().as_millis(),
                        text.chars().count()
                    ));
                    settle(&emit, &text);
                }
                Err(e) => emit(AsrEvent::Error(format!("重转整段转写失败: {e}"))),
            }
            return;
        }
        let token = cancel_token();
        token.reset();
        let _ = session.set_cancel_token(token);
        // 真流式会话: encoder 块缓存 + decoder KV 跨拍复用(见文件头)。
        // token 先装 session 再开流——流借用 session 期间 token 持续有效。
        let run_opts = transcribe_cpp::RunOptions {
            language: ctx.language.clone(),
            vocabulary: ctx.hotwords.clone(),
            ..Default::default()
        };
        let tick = tick_secs(&ctx);
        // 家族扩展: 出字块=推流节拍(库默认 2000ms, 这里按配置覆盖——见 tick_secs 注释)
        let stream_opts = transcribe_cpp::StreamOptions {
            family: Some(transcribe_cpp::StreamExtension::Qwen3AsrStream(
                transcribe_cpp::Qwen3AsrStreamOptions {
                    chunk_ms: Some((tick.as_secs_f64() * 1000.0) as i32),
                },
            )),
            ..Default::default()
        };
        let mut stream = match session.stream(&run_opts, &stream_opts) {
            Ok(s) => s,
            Err(e) => {
                emit(AsrEvent::Error(format!("流式会话开启失败: {e}")));
                return;
            }
        };

        let mut pending: Vec<f32> = Vec::new(); // 自上拍起新增 PCM(增量推流)
        let mut fed_secs: f32 = 0.0;
        let t0 = std::time::Instant::now();
        crate::log::elog(&format!("[native] 流式会话开始 tick={}ms", tick.as_millis()));

        loop {
            // 等到下一节拍(期间消化 Feed / Finish / Abort)
            let deadline = tokio::time::Instant::now() + tick;
            let mut finishing = false;
            loop {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() { break; }
                match tokio::time::timeout(remain, rx.recv()).await {
                    Ok(Some(Cmd::Feed(bytes))) => pending.extend(i16le_to_f32(&bytes)),
                    Ok(Some(Cmd::Finish)) => { finishing = true; break; }
                    Ok(Some(Cmd::Abort)) | Ok(None) => {
                        token.cancel();
                        drop(stream);
                        crate::log::elog("[native] 会话中止(Abort), 在飞计算已打断");
                        return; // 不结算(契约: Abort 丢弃)
                    }
                    Err(_) => break, // 节拍到
                }
            }
            // 空窗(还没声音数据)直接等下一拍, 不空推
            if pending.is_empty() && !finishing {
                continue;
            }
            let seg_secs = pending.len() as f32 / 16000.0;
            let t1 = std::time::Instant::now();
            // finishing 拍先喂尾巴再收尾: 背压喂入下 Feed 常与 Finish 同拍到达
            // (曾直接 finalize 丢掉全部积压音频→"转写为空"; live 松手同样丢尾 ≤1s)
            let res = if finishing {
                let feed = if pending.is_empty() {
                    Ok(())
                } else {
                    stream.feed(&pending).map(|_| ())
                };
                feed.and_then(|_| stream.finalize().map(|_| ()))
            } else {
                stream.feed(&pending).map(|_| ())
            };
            let text = match res {
                // full=当前最优全量(权威); display=committed+tentative 防闪烁渲染,
                // finalize 时 tentative 收走只剩滞后晋升的 committed——曾致丢内容(B1)。
                Ok(()) => stream.text().full.trim().to_string(),
                Err(e) => {
                    // 被取消(Abort 路径已在上面 return)外的一切失败=结算 Error
                    emit(AsrEvent::Error(format!("流式转写失败: {e}")));
                    return;
                }
            };
            pending.clear();
            fed_secs += seg_secs;
            let dt = t1.elapsed().as_millis();
            crate::log::elog(&format!(
                "[native] 推流 seg={:.1}s fed={:.1}s 耗时{}ms len={}", seg_secs, fed_secs, dt, text.len()
            ));
            if finishing {
                crate::log::elog(&format!(
                    "[native] 会话结束 总时长{:.1}s", t0.elapsed().as_secs_f32()
                ));
                settle(&emit, &text);
                return;
            }
            if !text.is_empty() {
                emit(AsrEvent::Partial(text));
            }
        }
    }
}

/// Feed 载荷(i16le 双字节小端)转 f32[-1,1]——录音链路 200ms 分片。
fn i16le_to_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::i16le_to_f32;

    #[test]
    fn i16le_conversion_range() {
        assert_eq!(i16le_to_f32(&[0, 0]), vec![0.0]);
        assert_eq!(i16le_to_f32(&[0, 128]), vec![-1.0]); // i16::MIN
        assert!((i16le_to_f32(&[255, 127])[0] - 32767.0 / 32768.0).abs() < 1e-9);
        // 奇数字节尾部丢弃(chunks_exact 语义, 防错位): [1,2] → 1+2*256=513
        assert_eq!(i16le_to_f32(&[1, 2, 3]), vec![513.0 / 32768.0]);
    }
}
