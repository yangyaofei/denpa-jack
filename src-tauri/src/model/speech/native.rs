// 内置引擎 v2: transcribe.cpp 进程内推理(零 Python, 2026-11-22 拍板)。
//
// 选型依据(四路 spike + Gemini 流式机制文档交叉论证, spike 产物在
// ~/workspace/spike-{llamacpp,swiftmlx,pbs,cpp-stream}):
// - 引擎 = handy-computer/transcribe.cpp(Rust crate `transcribe-cpp` 静态链 C++)
//   + Handy 家 Qwen3-ASR GGUF(运行时资产, 不进安装包)。闪电说同款引擎, 生产验证。
// - 流式 = 外层循环伪流式: 录音中每个节拍把"累积全窗 PCM"整段重转写,
//   partial=当前最优全量文本。spike D 实测(M2 Max, 1.7B-Q8_0): 单轮
//   102-398ms, 尾部 1-3 字自然 churn(与官方"去尾5token"同性质), 中段深度
//   回改 0 次, 最终稿与一次性整段转写逐字一致。
// - 不做前缀锁定: spike D 实测 prompt 回喂 partial 会锁死早期错误(看起来
//   更稳实际更差); prefix 通道(PYTHON 流式配方的另一半)在 transcribe.cpp
//   的 Qwen3-ASR 上是未实现的硬错误——都不用, 自由重解码可自纠。
// - 热词经 vocabulary(system 位)注入, 与 mlx 版 context 通道同构(spike 实测有效)。
// - 超长按住(>30s)单轮延迟线性逼近节拍: v0.5 挂账"6-8s 滚动窗+静音 commit"
//   封顶(sherpa #3865: 6s 窗 CER 1.47% 优于全量 2.21%, <4s 文本坍缩)。
//
// 资源模型:
// - 模型进程级常驻(once 加载, 冷启 ~4.5s / mmap 热启 ~0.2s)——App 启动后台
//   预热(lib.rs setup), 会话循环只复用。同模型全局单计算锁(crate per-model
//   mutex), 两段连按时 B 段循环自然排队。
// - 模型路径: config.builtin_engine.model——".gguf" 相对名拼 data_dir/models/,
//   绝对路径直用; 文件缺失=引擎 Error(不 panic, 可切其他 ASR 档案)。
//
// 会话生命线(契约同其他引擎): Feed* → Finish → 恰好一次结算; Abort 打断
// 在飞 run(CancelToken)且不结算。PCM: Feed 载荷 i16le → f32[-1,1] 累积。

use super::contract::{AsrEvent, Cmd};
use super::{settle, AsrEngine, EngineCtx};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 模型句柄常驻(进程级资源, 同 MIC_CACHE 判例: 域内机制而非会话状态)。
/// 加载失败保留 Err 文本供会话结算报错(每次会话重试加载——文件可能后补)。
static MODEL: OnceLock<Mutex<Option<Result<transcribe_cpp::Model, String>>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Result<transcribe_cpp::Model, String>>> {
    MODEL.get_or_init(|| Mutex::new(None))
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
    let mut g = slot().lock().unwrap();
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

/// 内置引擎会话节拍(秒): 外层循环每拍全窗重转写一次。
/// 配置 chunk_size_sec 是 Python 网关时代的 partial 粒度(默认 0.5s),
/// native 的全窗重转写成本高一个量级, 下限 1.0s 保余量(实测 1.7B 单轮
/// max 398ms, 1s 节拍占用 ≤40%)。
fn tick_secs(ctx: &EngineCtx) -> Duration {
    Duration::from_secs_f64(ctx.partial_tick_secs.max(1.0))
}

pub struct Native;

impl<E: Fn(AsrEvent) + Send + 'static> AsrEngine<E> for Native {
    async fn run(self, ctx: EngineCtx, mut rx: tokio::sync::mpsc::Receiver<Cmd>, emit: E) {
        // 模型/会话准备(同步, 专用 runtime 线程——同 zhipu 同步形态判例)
        let path = std::path::PathBuf::from(&ctx.model_path);
        let model = match acquire(&path) {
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
        let token = cancel_token();
        token.reset();
        let _ = session.set_cancel_token(token);

        let mut buf: Vec<f32> = Vec::new();
        let tick = tick_secs(&ctx);
        let t0 = std::time::Instant::now();
        crate::log::elog(&format!("[native] 会话开始 tick={}ms", tick.as_millis()));

        loop {
            // 等到下一节拍(期间消化 Feed / Finish / Abort)
            let deadline = tokio::time::Instant::now() + tick;
            let mut finishing = false;
            loop {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() { break; }
                match tokio::time::timeout(remain, rx.recv()).await {
                    Ok(Some(Cmd::Feed(bytes))) => buf.extend(i16le_to_f32(&bytes)),
                    Ok(Some(Cmd::Finish)) => { finishing = true; break; }
                    Ok(Some(Cmd::Abort)) | Ok(None) => {
                        token.cancel();
                        crate::log::elog("[native] 会话中止(Abort), 在飞计算已打断");
                        return; // 不结算(契约: Abort 丢弃)
                    }
                    Err(_) => break, // 节拍到
                }
            }
            // 空窗(还没声音数据)直接等下一拍, 不空跑推理
            if buf.is_empty() && !finishing {
                continue;
            }
            let pcm_secs = buf.len() as f32 / 16000.0;
            let t1 = std::time::Instant::now();
            let run_opts = transcribe_cpp::RunOptions {
                language: Some("zh".into()),
                vocabulary: ctx.hotwords.clone(),
                ..Default::default()
            };
            match session.run(&buf, &run_opts) {
                Ok(tr) => {
                    let dt = t1.elapsed().as_millis();
                    let text = tr.text.trim().to_string();
                    crate::log::elog(&format!(
                        "[native] 轮转写 pcm={:.1}s 耗时{}ms len={}", pcm_secs, dt, text.len()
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
                Err(e) => {
                    // 被取消(Abort 路径已在上面 return)外的一切失败=结算 Error
                    emit(AsrEvent::Error(format!("转写失败: {e}")));
                    return;
                }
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
